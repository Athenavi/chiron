'use strict'
/**
 * 本地数据栈编排：**引导器（PG + Redis）→ Go 网关**。
 *
 * 为什么本地模式要多一个进程而不是"直接 spawn 网关"：
 *   网关对 PG 与 Redis 都是**硬依赖**（`FATAL: PostgreSQL is required but unavailable`、
 *   `Redis is required but unavailable`），而它自己没有任何拉起数据库的能力。
 *   把 embedded PG 的 initdb、端口挑选、迁移这些脏活放进 Go 意味着把已经做实的
 *   Python 侧实现重写一遍；反过来让 Python 只做脏活、Go 只做业务，两边职责都干净。
 *   实测：引导器给出 DSN/端口后，网关能完整启动并通过 `/health`、`/ready`。
 *
 * 三件必须做对的事：
 *   1. **先引导器，后网关**。顺序反了网关会因为 PG 不可用直接退出，且报错点远离真因。
 *   2. **只认 JSON 行**。引导器的 stdout 混有 alembic 的 `[Alembic] ...` 日志，
 *      按 `event === 'launcher-ready'` 精确匹配，不做"包含某字符串"的模糊判断。
 *   3. **停的顺序与启动相反**。先停网关再停数据栈：反了会让网关拿着已死的连接报一堆
 *      噪声日志，把真正的关闭动作埋掉。
 */

const childProcess = require('node:child_process')
const crypto = require('node:crypto')
const fs = require('node:fs')
const net = require('node:net')
const path = require('node:path')
const components = require('./components.cjs')
const runtimeState = require('./runtime-state.cjs')
const engineEnvSettings = require('./engine-env.cjs')
const { createSupervisor } = require('./supervisor.cjs')
const DEFAULTS = components.DEFAULTS

/**
 * 本地模式的数据路径表（相对 `<dataDir>` 的子目录名）。
 *
 * **为什么必须由壳层显式下发**：网关与引擎的这几项默认值都是**相对 cwd** 的
 * （`./data/skills`、`./data/media`、`./data/plugins`、`data`、`logs/`…），而打包态的 cwd 是
 * `D:\Program Files\Chiron\resources\python-engine` —— 只读目录。于是：
 *   - 引擎导入期 `mkdir('data')` 直接抛 `PermissionError: [WinError 5]`，界面表现成
 *     "依赖装完了但 AI 引擎仍无法导入"（真机事故，与缺包毫无关系）；
 *   - 审计日志四处 mkdir 失败后被各自的 try/except 吞掉 ⇒ 审计**静默全丢**。
 *
 * 同一条思路在 `docker-compose.yml` 里已经写过一遍（`sandbox-service` 那段的注释就点着
 * `app/tools/skill.py:33`、`app/skill/store.py:182,296`）：容器里靠 env 把相对路径顶成绝对路径。
 * 桌面端此前**一个都没下发**，所以打包态必然踩这个坑。
 *
 * 键名是两侧真正读的名字，不能改：`SKILL_STORE_PATH` / `MEDIA_STORE_PATH` /
 * `KNOWLEDGE_LOCAL_PATH` / `PLUGIN_DATA_DIR` / `SANDBOX_ROOT`（引擎），
 * `CHIRON_DATA_DIR` / `STORAGE_ROOT`（网关）。
 */
const LOCAL_DATA_SUBDIRS = {
  SKILL_STORE_PATH: 'skills',
  MEDIA_STORE_PATH: 'media',
  KNOWLEDGE_LOCAL_PATH: 'knowledge',
  /** pageindex 的索引产物根（`KNOWLEDGE_SELFHOSTED_ROOT`），与原文分开存 */
  KNOWLEDGE_SELFHOSTED_ROOT: 'knowledge_index',
  PLUGIN_DATA_DIR: 'plugins',
  SANDBOX_ROOT: 'sandbox',
  /**
   * 本地语音转写的模型缓存（`SPEECH_LOCAL_MODEL_DIR` → faster-whisper 的
   * `download_root`）。与上面几项同因：默认缓存落在用户 home 或相对 cwd，而打包态
   * 的 cwd 是只读的 `resources/python-engine`，模型下不下来、也读不回来。
   */
  SPEECH_LOCAL_MODEL_DIR: 'models',
  /** 审计日志根：四处 `*_audit.py` 读 `Settings.log_dir`（env 名 `LOG_DIR`） */
  LOG_DIR: 'logs',
}

/**
 * 把 `<dataDir>` 展开成一组**绝对**数据路径（引擎与网关共用）。
 *
 * `dataDir` 为空时返回空对象：调用方拿不到数据目录时宁可让子进程用自己的默认值并报
 * 自己的错，也不要塞一堆相对路径假装配好了。
 */
function localDataPaths(dataDir) {
  const root = String(dataDir || '').trim()
  if (!root) return {}
  const paths = {}
  for (const [name, sub] of Object.entries(LOCAL_DATA_SUBDIRS)) {
    paths[name] = path.join(root, sub)
  }
  return paths
}

/** 审计落盘目录：四处 `*_audit.py` 都读 `Settings.log_dir`（`LOG_DIR`） */
const AUDIT_DIR_ENV = 'LOG_DIR'

/**
 * 随包资产根：打包态是 `process.resourcesPath`（`<安装根>/resources`）。
 *
 * 显式 `options.resourcesDir` 优先，便于单测/运维把路径钉到临时目录。
 * 空串 = 拿不到（纯 Node 单测环境），调用方据此跳过一切"随包资产"推断。
 */
function resolveResourcesDir(options = {}) {
  return String(options.resourcesDir || process.resourcesPath || '').trim()
}

/**
 * 前端产物目录（含 index.html）—— 壳层与网关 spawn 环境的**唯一**实现。
 *
 * 两种布局：
 *   - 打包态：`<resources>/app.asar.unpacked/dist`。electron-builder.yml 的
 *     `asarUnpack: dist/**` 把前端产物解包成真实文件（Go 子进程用普通文件 API
 *     打不开 asar 内路径）；主窗口仍读 asar 内 copy，网关托管这份未打包目录。
 *     不再用 extraResources 额外复制一份 `resources/web`（白涨 ~157MB）。
 *   - 开发态：源码目录的 `frontend-vue/dist`（`devDist` 由壳层传入）。
 *
 * 以前这段逻辑在 main.cjs 里另写了一份，`buildGatewayEnv` 只接收算好的字符串；
 * 两处各拼一次路径就有两套口径（改了一处、另一处静默失效）。现在统一走这里：
 * 找不到返回空串 = 不托管，本地栈照常启动（配错路径不该阻断栈）。
 */
function resolveWebRoot(options = {}) {
  const resourcesDir = resolveResourcesDir(options)
  const candidates = []
    if (resourcesDir) candidates.push(path.join(resourcesDir, 'app.asar.unpacked', 'dist'))
  if (options.devDist) candidates.push(String(options.devDist))
  for (const candidate of candidates) {
    try {
      if (fs.existsSync(path.join(candidate, 'index.html'))) return candidate
    } catch {
      // 读不到的候选（权限/坏链接）直接跳过，继续看下一个。
    }
  }
  return ''
}

/** 引导器就绪事件（与 `desktop-local/app/launcher.py::READY_EVENT` 一致） */
const LAUNCHER_READY_EVENT = 'launcher-ready'
/** 引导器失败事件（与 launcher.py::ERROR_EVENT 一致） */
const LAUNCHER_ERROR_EVENT = 'launcher-error'

/**
 * 首启 initdb 在慢盘上实测能到 20s+，再叠加迁移；给足余量但不无限等。
 * 之所以不用 `pg_start_timeout`（60s）：那是单次 PG 起的超时，这里还包含 Redis 与迁移。
 */
const LAUNCHER_TIMEOUT_MS = 180_000

/**
 * 网关启动超时。网关自身只做连接与校验（实测 <1s），但冷启动时磁盘io/杀软扫描
 * 会让 exe 被拖慢，90s 足够且不会让 UI 长时间无反馈。
 */
const GATEWAY_TIMEOUT_MS = 90_000

/** 网关健康探针路径。**不是** `/healthz`：网关用的是 `/health` 与 `/ready`。 */
const GATEWAY_HEALTH_PATH = '/health'
const GATEWAY_READY_PATH = '/ready'

/**
 * schema 漂移诊断路径（`cmd/chiron/schema_mismatch.go`）。
 *
 * 网关在"数据库迁移版本 ≠ 本构建期望的 head"时**不退出**，只挂这条最小服务：
 * `/healthz` 回 200 + `{status:"schema_mismatch", expected, actual, fix}`，其余路径 503。
 *
 * 为什么就绪探测必须多问一条：漂移态下 `/health` 与 `/ready` 都是 503，只看它们的
 * 唯一结果是**等满 90s 超时**再报"网关未就绪"，然后落到通用错误页 —— 而真正的原因
 * （迁移没跑）就在 `/healthz` 里。提前发现它，主窗口照常打开，前端会自己跳到
 * `/schema-mismatch` 把 expected/actual 与修复命令摆给用户看。
 */
const GATEWAY_SCHEMA_PATH = '/healthz'

/** APP_SECRET 的最短长度要求（`config/config.go` 强制 32+） */
const APP_SECRET_MIN_LENGTH = 32

/**
 * 子密钥的域标签。**必须与 Go / Python 两侧逐字一致**
 * （`config/config.go::deriveSubsecret`、`python-engine/app/config.py::_validate_security_defaults`），
 * 改了任何一处而没同步另两处，表现是本地模式全线 401。
 * 跨语言口径由同一组黄金向量锁住，见 `__tests__/local-stack.test.cjs`。
 */
const SECRET_DOMAIN_JWT = 'chiron-jwt'
const SECRET_DOMAIN_INTERNAL = 'chiron-internal'

/** HMAC-SHA256(APP_SECRET, domain) → base64url 无 padding（Node 的 `base64url` 编码即无 padding） */
function deriveSubsecret(appSecret, domain) {
  return crypto.createHmac('sha256', String(appSecret)).update(String(domain), 'utf8').digest('base64url')
}

/** 端口是否可直接使用（这三条链路上的端口都必须是实数，NaN 传下去会在子进程里变成怪错误） */
function isValidPort(value) {
  const port = Number(value)
  return Number.isInteger(port) && port > 0 && port <= 65535
}

/**
 * 把本地模式的两个身份密钥**显式**写进子进程环境。
 *
 * 为什么不能只传 APP_SECRET、让两侧各自派生：三边读配置的口径不一样。
 * 网关 `config/config.go::loadDotEnv` 用 `findFileUpward` 从 **cwd 一路往上找到文件系统根**，
 * 命中任何一层 `.env` 就把 `JWT_SECRET` / `INTERNAL_TOKEN` 当成显式配置（env 优先级高于派生）；
 * 引擎 `app/config.py::_find_env_file` 只从自己的包目录往上找 **3 层**，打包态必然找不到，
 * 于是老实按 APP_SECRET 派生。装到开发机上（包目录就在仓库树里，往上第一层就是开发用
 * `.env`）实测：
 * 网关认 `.env` 里的开发 token、拒绝派生 token，引擎正相反 ——
 * 网关→引擎的每一跳都被 401 顶回来，界面表现为"python engine error / 获取技能列表失败 / internal error"，
 * 而引擎又会把网关铸的 JWT 判为无效。
 *
 * 显式下发把这条不对称消掉：两侧的值来自**同一个表达式**，环境文件、`config.json`、
 * 乃至继承自 shell 的同名变量都无法让它们不一致（这里在 `{...process.env}` 展开**之后**赋值，
 * 所以本地模式的口径只由持久化的 APP_SECRET 决定）。
 */
function applyLocalModeSecrets(env, appSecret) {
  env.JWT_SECRET = deriveSubsecret(appSecret, SECRET_DOMAIN_JWT)
  env.INTERNAL_TOKEN = deriveSubsecret(appSecret, SECRET_DOMAIN_INTERNAL)
}

/**
 * 本地模式免口令会话引导的开关（`config/config.go` 里的 `LOCAL_BOOTSTRAP`）。
 * 名字只在这里出现一次，`buildGatewayEnv` 与回归用例都引用这个常量。
 */
const LOCAL_BOOTSTRAP_ENV = 'LOCAL_BOOTSTRAP'

/**
 * 关闭 `POST /v1/auth/register` 的开关（`config/config.go` 的 `DISABLE_REGISTRATION`）。
 *
 * 本地模式**永远**不需要注册：应用用户由 OS 账户决定（一个 Windows 用户对一个
 * 应用用户），身份走免口令会话引导，没有任何"新账号"可注册。留着这个端点等于
 * 给本机留一条能凭空造出第二个账号的路，直接把它关死。
 */
const DISABLE_REGISTRATION_ENV = 'DISABLE_REGISTRATION'

/** 引擎活跃探针。**不是** `/readyz`：只要进程在监听就够，依赖问题由降级模式兜住。 */
const ENGINE_HEALTH_PATH = '/healthz'

/**
 * 引擎启动超时。uvicorn 冷导入 pydantic-ai 等重依赖实测约 5-15s，
 * 杀软扫描会更慢；给 120s，但不参与"整栈失败"判定（见 startLocalStack）。
 */
const ENGINE_TIMEOUT_MS = 120_000
/** 池副本空闲自停的退出码（与 python-engine/app/idle_shutdown.py 一致）。 */
const IDLE_EXIT_CODE = 75

/**
 * 知识库检索服务（pageindex-service）的健康检查路径与启动超时。
 *
 * 超时比引擎短得多：它只 import fastapi/uvicorn/pageindex，没有引擎那串重依赖；
 * 120s 内起不来说明是环境问题，多等没有意义（3.14 + 杀软扫描冷启动实测可达数十秒）。
 */
const KNOWLEDGE_SERVICE_HEALTH_PATH = '/healthz'
const KNOWLEDGE_SERVICE_TIMEOUT_MS = 120_000

/**
 * 复用"已经在跑的 pageindex"时的**身份判据**（只读，来自它的 `/healthz`）。
 *
 * 为什么必须有判据：端口是跨启动固定的（引擎的 `KNOWLEDGE_SERVICE_URL` 在 spawn 时
 * 写死），上一轮异常退出后 pageindex 常常还活着并占着那个端口。此时若直接 spawn，
 * uvicorn 只会回一句 `bind: address already in use`；若不加判断就把端口让给任何
 * 应答者，则可能把**无关程序**当成知识库服务去用（请求全错、数据写错地方）。
 *
 *   - `service`：服务身份，必须是 `pageindex-search`；
 *   - `engine`：SDK 版本（`pageindex==0.4.4`）。身份对但没有版本说明它自己也没装好；
 *   - `schema`：索引产物布局版本。**只认相同值**，版本不同就不复用（见下）。
 *
 * `schema` 是 pageindex-service `/healthz` 新增的只读字段。老版本没有该字段时按
 * "同一组件、未标版本"放行：它的身份字段已经足够窄（`pageindex-search` 是本仓库
 * 独有的字符串），这条温和处理换来的是"升级后第一次重启仍能被复用"。
 */
const KNOWLEDGE_SERVICE_IDENTITY = 'pageindex-search'
const KNOWLEDGE_SERVICE_SCHEMA = '1'
/** 复用探测的等待上限：占端口的若是无关服务，可能根本不回 HTTP */
const KNOWLEDGE_SERVICE_PROBE_TIMEOUT_MS = 1500

/**
 * 端口冲突时最多尝试几次（含首次）。与 `components.cjs` 的 `CORE_PORT_ATTEMPTS` 一致。
 *
 * 为什么必须重试：`pickFreePort()` / `find_free_port()` 都只是**借号**——它们 listen 到
 * 0 端口拿到号后立刻 close，到目标进程真正 bind 之间存在无法消除的竞态。Windows 上
 * `127.0.0.1` 还会撞 Hyper-V 保留段与 TIME_WAIT，所以"挑到空闲端口"永远不等于
 * "这个端口一定用得上"。只挑一次就 spawn，等于把一次毫秒级的竞态直接升级成
 * "本地模式起不来"，而这恰恰是用户最不容易自查的那类失败。
 */
const PORT_ATTEMPTS = DEFAULTS.CORE_PORT_ATTEMPTS

let injected = null

/**
 * 诊断日志出口。由宿主通过 `_setDeps({ log })` 注入（main.cjs 传 `logMain`）。
 *
 * 不直接 `console.*`：Electron 主进程的 stdout 在打包态没有接收方，写进去等于丢掉；
 * 而这几条日志（重启第几次、为什么放弃）正是事后唯一能定位"为什么它没自愈"的证据。
 */
let logSink = null

function log(msg) {
  if (typeof logSink === 'function') logSink(`[local-stack] ${msg}`)
}

/** 只设日志出口。与 `_setDeps` 分开，避免"注入日志"顺手把 spawn 替身清掉。 */
function _setLog(fn) {
  logSink = typeof fn === 'function' ? fn : null
}

const state = {
  /** 引导器进程记录（含它给出的连接信息） */
  launcher: null,
  /** python-engine 进程记录 */
  engine: null,
  /** 池里的额外引擎记录（CHIRON_ENGINE_POOL_SIZE>1 时；不含 primary） */
  extraEngines: [],
  /** 正在停止：退出期间禁止额外引擎的自愈重拉 */
  stopping: false,
  /** 知识库检索服务（pageindex-service）进程记录；可为空（组件未装） */
  knowledge: null,
  /** Xerj 只读检索节点；可为空（未随包/未装） */
  xerj: null,
    /** MCP Broker（危险 MCP server 的独立连接/凭据代理）；可为空 */
    mcpBroker: null,
    /**
     * 可选组件非预期退出的回调（由主进程的组件控制器注册；见 component-control.cjs）。
     *
     * 只有「非主动停止」的退出才通知：controller 据此记错误、做有限自愈与熔断。
     */
    componentExitHandler: null,
    /**
     * 可选组件最近一次启动失败（`{code, message, stderrTail, at}`）。
     * 由 startLocalStack / startManagedComponent 写入；快照里作为 lastError 暴露，
     * 让「自愈不了」的组件在页面上有可读原因，而不是只剩一个 stopped。
     */
    componentErrors: {},
  /** Go 网关进程记录 */
  gateway: null,
  /**
   * 接管到的既有栈（不是本进程拉起的）。
   *
   * 有值意味着 `stopLocalStack` **不该**去停任何进程——那套 PG/Redis/网关属于
   * 别的实例，停了会让对方崩掉。只有在接管方自己退出时才清状态文件。
   */
  attached: null,
  /**
   * 崩溃自愈监督器（见 supervisor.cjs）。
   *
   * 只在**本进程拉起**的栈上挂：接管来的栈不属于我们，重启别人的进程会让对方崩掉。
   */
  supervisor: null,
  /** 重建进程所需的现场：重启必须在**同一端口**上重建，见 `restartProcess`。 */
  restartCtx: null,
    /** 降级运行现场（数据栈起不来时最小网关服务）：`{reason, message, port, baseUrl}` 或 null。 */
    degraded: null,
}

function runtime() {
  if (injected) return { spawn: childProcess.spawn, ...injected }
  return { spawn: childProcess.spawn }
}

function _setDeps(deps = {}) {
  injected = deps
}

function _resetDeps() {
  injected = null
}

function _resetState() {
  // 先把旧监督器停掉再清引用。只置 null 的话，已经排在退避定时器里的重启会在
  // 下一个 tick 照常拉起进程 —— 关停之后又被"自愈"复活，正是监督器要防的事。
  if (state.supervisor && typeof state.supervisor.stop === 'function') {
    try {
      state.supervisor.stop()
    } catch {
      /* 停用失败不该阻断清理 */
    }
  }
  state.launcher = null
  state.engine = null
  state.extraEngines = []
  state.stopping = false
  state.engineFailure = null
  state.knowledge = null
    state.xerj = null
    state.mcpBroker = null
    state.componentExitHandler = null
    state.componentErrors = {}
  state.gateway = null
  state.attached = null
  state.ownedDataDir = ''
  state.supervisor = null
  state.restartCtx = null
    state.degraded = null
}

/** 按行切分流式输出（与 components.cjs 同一套做法，那个未导出故自备一份） */
function createLineReader(onLine) {
  let buffer = ''
  return chunk => {
    buffer += chunk
    let index = buffer.indexOf('\n')
    while (index >= 0) {
      const line = buffer.slice(0, index).replace(/\r$/, '')
      buffer = buffer.slice(index + 1)
      if (line.trim()) onLine(line)
      index = buffer.indexOf('\n')
    }
    if (buffer.length > 64 * 1024) buffer = buffer.slice(-4096)
  }
}

/**
 * 解析引导器的一行 stdout。
 *
 * 只返回**认识的事件**，其余（alembic 日志、警告、traceback）一律 null ——
 * 引导器的 stdout 是混合流，把非 JSON 行当错误会让正常启动失败。
 */
function parseLauncherLine(line) {
  const text = String(line || '').trim()
  if (!text.startsWith('{')) return null
  let parsed
  try {
    parsed = JSON.parse(text)
  } catch {
    return null
  }
  if (!parsed || typeof parsed !== 'object') return null

  if (parsed.event === LAUNCHER_ERROR_EVENT) {
    return { event: LAUNCHER_ERROR_EVENT, error: String(parsed.error || '未知错误') }
  }
  if (parsed.event !== LAUNCHER_READY_EVENT) return null

  const pgDsn = typeof parsed.pg_dsn === 'string' ? parsed.pg_dsn.trim() : ''
  const redisAddr = typeof parsed.redis_addr === 'string' ? parsed.redis_addr.trim() : ''
  return {
    event: LAUNCHER_READY_EVENT,
    pgDsn,
    redisAddr,
    dataDir: typeof parsed.data_dir === 'string' ? parsed.data_dir : '',
    pgBackend: typeof parsed.pg_backend === 'string' ? parsed.pg_backend : '',
    pgPort: Number(parsed.pg_port) || 0,
    redisBackend: typeof parsed.redis_backend === 'string' ? parsed.redis_backend : '',
    redisPort: Number(parsed.redis_port) || 0,
    migration: parsed.migration && typeof parsed.migration === 'object' ? parsed.migration : null,
    startupMs: Number(parsed.startup_ms) || 0,
  }
}

/**
 * 组装网关的环境变量。
 *
 * `APP_SECRET` 是网关的部署级主密钥（`JWT_SECRET`、`INTERNAL_TOKEN` 都由它派生），
 * 缺失或不足 32 字符网关会**直接拒绝启动**——所以这里必须显式校验，而不是传下去等它报。
 *
 * 注意：本函数不生成密钥；密钥要跨重启保持稳定（否则每次重启 JWT 全失效、用户被踢下线），
 * 持久化是调用方的事。但它会把由这个密钥派生出的 `JWT_SECRET` / `INTERNAL_TOKEN` 显式写进环境
 * （见 `applyLocalModeSecrets`）—— 少写一侧就重现"网关与引擎各信各的 token"的事故。
 */
function buildGatewayEnv(info, options = {}) {
    const degraded = options.degraded === true
    const source = info && typeof info === 'object' ? info : {}
    const pgDsn = String(source.pgDsn || '').trim()
    if (!pgDsn && !degraded) {
        if (!info || typeof info !== 'object') throw new Error('缺少引导器连接信息，无法启动网关')
    // 网关没有 DSN 会在自己的日志里报 FATAL 然后退出，报错点离这里很远；
    // 在交接处直接拦住，错误信息才指向真正的原因。
    throw new Error('引导器未提供 PostgreSQL DSN，网关无法启动')
  }

  const appSecret = String(options.appSecret || '').trim()
  if (appSecret.length < APP_SECRET_MIN_LENGTH) {
    throw new Error(
      `APP_SECRET 至少需要 ${APP_SECRET_MIN_LENGTH} 个字符（网关会拒绝启动），当前 ${appSecret.length} 个`,
    )
  }

  const port = Number(options.port)
  if (!Number.isInteger(port) || port <= 0 || port > 65535) {
    throw new Error(`网关端口非法：${options.port}`)
  }

  const env = { ...process.env, ...(options.env || {}) }
    if (degraded) {
        // 强制网关进入最小降级服务：不尝试连 PG/Redis（否则可能等满连接超时），
        // 只提供健康/就绪原因、loopback 诊断与组件管理、静态前端托管。
        delete env.POSTGRES_DSN
        delete env.DATABASE_DSN
        delete env.REDIS_ADDR
        env.DEGRADED_MODE = 'true'
        env.CHIRON_FORCE_DEGRADED = '1'
        env.CHIRON_DEGRADED_REASON =
            String(options.degradedReason || '').trim() || 'local stack failed to start (degraded startup)'
    } else {
        env.POSTGRES_DSN = pgDsn
    }
  env.PORT = String(port)
  env.APP_SECRET = appSecret
  // 桌面模式默认只监听回环。网关自身的历史默认是空 BIND_HOST = 全部网卡，
  // 不在这里收紧的话，同一局域网的其他机器可以直接访问登录页、分享页与 API，
  // 而桌面用户对此没有任何感知。需要局域网/团队访问时必须显式设置 BIND_HOST。
  if ((options.env || {}).BIND_HOST === undefined) {
    env.BIND_HOST = '127.0.0.1'
  }
    // 桌面本地模式默认允许依赖降级：Redis 不可用时网关继续以内存限流运行；PostgreSQL 不可用时
    // 网关进入最小降级服务（健康/诊断/组件管理仍可访问，其它接口 503 带原因），不再直接把
    // 整个界面挡在错误页上。调用方显式设置 DEGRADED_MODE 时尊重调用方。
    if ((options.env || {}).DEGRADED_MODE === undefined) env.DEGRADED_MODE = 'true'
  applyLocalModeSecrets(env, appSecret)

  // 网关的数据根：`CHIRON_DATA_DIR` 是它自己认的名字（`config/config.go:282`），
  // `STORAGE_ROOT`（媒体/文件落地）与 `PLUGIN_DATA_DIR` 也挂在同一个根下。
  // **不能只靠 `--data-dir` 参数**：网关的 `cmd/chiron/main.go` 根本没解析这个 flag，
  // 它之前的实际效果只有"引导器把 PG/Redis 放在哪"，网关侧的插件目录、worker.id、
  // 存储根一直在按 `~/.chiron` 兜底 —— 于是本地模式的数据散在两个根上。
  //
  // 网关的 StorageRoot 是"本地存储根"，媒体落 `<StorageRoot>/media`（`gateway_router.go:354`），
  // 所以这两项给的是数据根本身，而不是引擎那份 media 子目录。
  const gatewayDataDir = String(options.dataDir || '').trim()

  // H54：把"这次部署是谁"注入网关，`/ready` 会原样回显。
  //
  // 没有它，外壳判断"本机栈还在跑"只能看 loopback `/ready` 是否 200 + 依赖 up ——
  // 于是端口被另一个 data dir 的实例（或任何恰好连了 PG/Redis 的服务）占着时，
  // 外壳会接管一个不属于本次部署的后端，用户的本地数据就写进了别人的库。
  //
  // 三项一起给：实例 ID（本次启动唯一）、协议版本（语义变更时升）、
  // data dir 指纹（绑定"这个目录的栈"，`/ready` 无鉴权所以只给哈希）。
  const instanceId = String(options.instanceId || '').trim()
  if (instanceId) {
    env.CHIRON_INSTANCE_ID = instanceId
    env.CHIRON_INSTANCE_PROTOCOL = String(options.instanceProtocol || 1)
    const dataDirKey = String(options.dataDirKey || '').trim()
    if (dataDirKey) env.CHIRON_DATA_DIR_KEY = dataDirKey
  }

  const dataPaths = localDataPaths(gatewayDataDir)
  if (dataPaths.PLUGIN_DATA_DIR) {
    env.CHIRON_DATA_DIR = gatewayDataDir
    env.STORAGE_ROOT = gatewayDataDir
    env.PLUGIN_DATA_DIR = dataPaths.PLUGIN_DATA_DIR
  }

  // Redis 缺失时不写这一项：网关会用它自己的默认值，并且在 Redis 不可用时
  // 明确报 `Redis is required but unavailable`，比我们塞一个空串更可诊断。
  const redisAddr = String(info.redisAddr || '').trim()
  if (redisAddr) env.REDIS_ADDR = redisAddr

  const engineAddr = String(options.pythonEngineAddress || '').trim()
  if (engineAddr) env.PYTHON_ENGINE_ADDRESS = engineAddr

  // 单轮 / 整条续跑链的时间预算。
  //
  // 网关默认单轮 5 分钟。桌面端跑的是**长任务**（读文件 → 改 → 跑测试 → 修，
  // 中间还要等模型），5 分钟经常在"正在验证"时被掐断，用户看到
  // "truncated: the turn hit the per-turn deadline" 并被迫整轮重来。
  // 15 分钟覆盖绝大多数单轮；整链上限同步放宽到 72h —— 200 轮 × 15 分钟 = 50h，
  // 必须装得下，否则轮数闸门还没用完就先被墙钟掐死。
  // 显式传了同名环境变量时尊重调用方（单测 / ops 会钉死值）。
  if ((options.env || {}).AGENT_SUBMIT_TIMEOUT === undefined) {
    env.AGENT_SUBMIT_TIMEOUT = '15m'
  }
  if ((options.env || {}).AGENT_GOAL_TIMEOUT === undefined) {
    env.AGENT_GOAL_TIMEOUT = '72h'
  }

  // 迁移目录：网管的「Schema 版本」自检要自己解析 `migrations/versions/*.py`。
  //
  // 打包态 exe 就在 resources 根，理论上能按 `<exe>/migrations/versions` 兜底找到；
  // 但开发态、便携布局或换号重试后 cwd 不定的场景下，兜底会失败并以"未知"呈现。
  // 资产根存在时显式下发，与引擎侧同一口径（引擎已经注入了 CHIRON_RESOURCES_DIR）。
  // 只在目录真实存在时写，避免把一个残缺的资源根塞给网关、反而遮住正确的候选。
  const resourcesDir = resolveResourcesDir(options)
  const migrationsVersions = resourcesDir
    ? path.join(resourcesDir, 'migrations', 'versions')
    : ''
  if (resourcesDir && fs.existsSync(migrationsVersions)) {
    if (!env.CHIRON_RESOURCES_DIR) env.CHIRON_RESOURCES_DIR = resourcesDir
    if (!env.MIGRATIONS_DIR) env.MIGRATIONS_DIR = migrationsVersions
  }

  // 前端产物目录：让网关托管同一套 SPA，分享链接才有**别人也能打开**的宿主。
  //
  // 不注入的话，网关只提供 JSON 接口，`/share/<token>` 在任何 host 上都不存在 ——
  // 桌面端的分享链接只能是 `file://`，换台机器就是「找不到文件」。
  //
    // 路径由 `resolveWebRoot()` 统一算：打包态是 `resources/app.asar.unpacked/dist`
    // （见 electron-builder.yml 的 `asarUnpack: dist/**` —— **不能**用 asar 内路径，
  // Go 进程读不了归档），开发态是 `frontend-vue/dist`。
  // 调用方（壳层）已算好时尊重它；否则这里从资产根探测，**不再各自拼路径**。
  // 空串 = 不托管，网关行为与引入前一致（配错路径不该阻断本地栈）。
  const webRoot =
    String(options.webRoot || '').trim() || resolveWebRoot(options)
  if (webRoot) env.CHIRON_WEB_ROOT = webRoot

  // 本地模式身份：打开网关的免口令会话引导（`POST /v1/auth/session`）。
  //
  // 必须由这里显式打开：网关侧默认关（那是给云端多租户部署定的口径），而本地模式
  // 没有注册/登录页 —— 那些是云专属路由。开关不打开，前端就拿不到任何身份，
  // `requiresAuth` / `requiresAdmin` 与网关 RBAC 全部落空，本地模式退化成
  // "只能看首页"。
  //
  // 安全边界不在这里，而在网关处理链上：只有 loopback 来源能免口令换到 owner，
  // 局域网里的其它设备必须用口令走 `POST /v1/auth/login`
  //（见 internal/api/auth_local_session.go）。显式传值（含 '0'）保留调用方的口径。
  if (!env[LOCAL_BOOTSTRAP_ENV]) env[LOCAL_BOOTSTRAP_ENV] = '1'

  // 与 LOCAL_BOOTSTRAP 不同，这一项**无条件覆盖**：本地模式不存在合法注册场景，
  // 不保留"调用方显式传 0 就能打开"的口径（那正是要堵的口子）。
  env[DISABLE_REGISTRATION_ENV] = '1'

    // 组件管理控制通道（仅网关持有）：网关 /v1/admin/components* 通过它代理到主进程；
    // 只接受 loopback + 随机 token。**不进入引擎/组件 env**（令牌不应扩散给子进程）。
    const componentControl =
        options.componentControl && typeof options.componentControl === 'object' ? options.componentControl : null
    if (componentControl && componentControl.url && componentControl.token) {
        env.CHIRON_COMPONENT_CONTROL_URL = String(componentControl.url)
        env.CHIRON_COMPONENT_CONTROL_TOKEN = String(componentControl.token)
    }

  return env
}

/**
 * 起引导器，等 `launcher-ready`。
 *
 * 成功返回 `{child, info, stderrTail}`；失败抛错（带 stderr 尾部，便于直接看出是
 * "PG 起不来"还是"Redis 二进制缺失"）。
 */
function startLauncher(options = {}) {
  const { spawn: spawnImpl } = runtime()
  const launcher = options.launcher
  if (!launcher || !launcher.command) throw new Error('缺少引导器启动信息（command）')

  const args = ['-m', 'app.launcher']
  if (options.dataDir) args.push('--data-dir', String(options.dataDir))

  let child
  try {
    child = spawnImpl(launcher.command, args, {
      // stdin 保持 pipe：父进程退出时管道关闭，引导器据此自行停掉 PG/Redis（见 launcher.py）
      stdio: ['pipe', 'pipe', 'pipe'],
      cwd: launcher.cwd || process.cwd(),
      windowsHide: true,
      env: {
        ...process.env,
        // 引导器是 Python 进程，embedded_postgres 的 get_server() 在它里面跑。
        // Windows 中文系统的默认编码是 gbk，而上游读 PG 启动日志用的是不带
        // encoding 的 `read_text()`；日志一大（实测 3.9MB）gbk 解码 UTF-8 必然抛
        // UnicodeDecodeError。致命的是那段代码只在**启动失败分支**里执行 ——
        // 于是真因（postmaster.pid 被占用）被编码异常整个盖掉，界面只剩一句看不懂的
        // UnicodeDecodeError。强制 UTF-8 才能让真因透出来。
        PYTHONUTF8: '1',
        PYTHONIOENCODING: 'utf-8',
        ...(options.env || {}),
      },
    })
  } catch (err) {
    throw new Error(`引导器启动失败：${(err && err.message) || 'spawn 出错'}`)
  }

  const record = {
    child,
    dataDir: options.dataDir || '',
    info: null,
    stderrTail: '',
    exited: false,
    exitCode: null,
    startedAt: new Date().toISOString(),
  }
  state.launcher = record

  return new Promise((resolve, reject) => {
    let settled = false

    const finish = (error, value) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      if (error) reject(error)
      else resolve(value)
    }

    const timer = setTimeout(() => {
      finish(
        makeLauncherError(
          `引导器在 ${Math.round(LAUNCHER_TIMEOUT_MS / 1000)}s 内没有就绪`,
          record,
        ),
      )
    }, options.timeoutMs || LAUNCHER_TIMEOUT_MS)
    if (typeof timer.unref === 'function') timer.unref()

    if (child.stdout) {
      const feed = createLineReader(line => {
        const parsed = parseLauncherLine(line)
        if (!parsed) return
        if (parsed.event === LAUNCHER_ERROR_EVENT) {
          const err = makeLauncherError(`引导器内部错误：${parsed.error}`, record)
          // 迁移失败分类（desktop-local/app/migration.py 的 MigrationError.code）：
          // 原样带上，`main.cjs` 会把它当 localBackend.reason 写进错误页的 code，
          // 用户据此看到"该装 alembic / 该查数据库 / 该看迁移日志"。
          if (parsed.code) err.reason = String(parsed.code)
          if (parsed.log) err.logPath = String(parsed.log)
          finish(err)
          return
        }
        record.info = parsed
        finish(null, { child, info: parsed, stderrTail: record.stderrTail })
      })
      child.stdout.on('data', chunk => feed(chunk.toString('utf8')))
    }

    if (child.stderr) {
      child.stderr.on('data', chunk => {
        record.stderrTail = tailOf(`${record.stderrTail}${chunk.toString('utf8')}`, 8192)
      })
    }

    child.once('error', err => {
      record.exited = true
      finish(makeLauncherError(`引导器进程错误：${(err && err.message) || err}`, record))
    })

    child.once('exit', code => {
      record.exited = true
      record.exitCode = code
      // 正常路径下这里不会走到（就绪后才会退出）；走到这里说明没等到就绪就死了
      finish(makeLauncherError(`引导器未就绪即退出（退出码 ${code}）`, record))
    })
  })
}

function tailOf(text, max) {
  const value = String(text || '')
  return value.length <= max ? value : value.slice(-max)
}

/** 把子进程 stderr 尾部拼成错误消息的一段；没有输出就返回空串（不编造"（无输出）"） */
function withStderr(stderrTail, title = '输出') {
  const tail = String(stderrTail || '').trim()
  return tail ? `\n\n${title}（尾部）：\n${tail}` : ''
}

function makeLauncherError(message, record) {
  const err = new Error(`${message}${describeRecord(record)}`)
  err.stderrTail = record ? record.stderrTail : ''
  return err
}

/** 把 stderr 尾部拼进错误消息：引导器的诊断信息几乎全在这里 */
function describeRecord(record) {
  const tail = record && record.stderrTail ? String(record.stderrTail).trim() : ''
  return tail ? `\n\n引导器输出（尾部）：\n${tail}` : ''
}

/**
 * 停引导器的宽限期：引导器自己收尾要停 Redis、再 `pg_ctl -m fast` 停 PG，
 * 崩溃恢复时还会更久一点。给短了就会走到树杀那条路 —— 而 PG 不在进程树里，
 * 树杀等于把 PG 留在原地。
 */
const LAUNCHER_EXIT_GRACE_MS = 20000

/**
 * 停引导器。先礼后兵：正常退出优先，超时再按进程树收。
 *
 * 返回值只在**引导器自己走完收尾**时才是 true。树杀那一条必须返回 false：
 * PG 是 `pg_ctl` 拉起来的**非子进程**，`killProcessTree` 收不到它，只有引导器自己的
 * `finally` 里那句 `pg.stop()` 才会放掉 data dir。过去这里无论怎么走都 `return true`，
 * 于是退出日志写着「launcher=true」，postmaster 却还活着 —— 谎报的正是最需要知道的事。
 */
async function stopLauncher(graceMs = LAUNCHER_EXIT_GRACE_MS) {
  const record = state.launcher
  if (!record) return false
  state.launcher = null
  if (!record.child || record.exited) return true

  const child = record.child
  // 关 stdin 是最"客气"的停止信号：引导器在 _watch_stdin_eof 里等 EOF 后自行收尾。
  try {
    if (child.stdin && !child.stdin.destroyed) child.stdin.end()
  } catch {
    /* stdin 可能已随进程关闭，忽略 */
  }

  if (await waitExit(child, graceMs)) return true

  // 没能在宽限期内退出：整棵树一起收。
  // **必须收树**：引导器下面挂着 redis-server（PG 不在树里，见上面），只杀父进程会
  // 留下孤儿占着端口，下次启动 redis 就会撞端口，且日志里看不出是谁占的。
  try {
    components.killProcessTree(child)
  } catch {
    try {
      child.kill('SIGKILL')
    } catch {
      /* 进程已消失 */
    }
  }
  await waitExit(child, 5000)
  return false
}

function waitExit(child, timeoutMs) {
  // `exitCode` 为 null 有两种情况：进程还在跑，或者**被信号杀掉**——后者 exitCode 仍是
  // null，真正的痕迹在 signalCode 上。只看 exitCode 会把"已经死了"当成"还活着"，
  // 于是等满整个超时。stopLauncher 用 taskkill /F 收尾时正是这个形状。
  if (!child || child.exitCode !== null || child.signalCode) return Promise.resolve(true)
  return new Promise(resolve => {
    let done = false
    const finish = value => {
      if (done) return
      done = true
      clearTimeout(timer)
      resolve(value)
    }
    const timer = setTimeout(() => finish(false), timeoutMs)
    // **不能 unref**：这里 waitExit 的调用方全是"退出前必须做完"的收尾（停引导器 →
    // 树杀 → 放掉 PG 的 data dir）。unref 之后等待期间没有任何保活句柄，Node 会判定
    // 事件循环已空而直接退出，收尾被截断；测试里同一个症状表现为 Promise 永远悬着
    // （`cancelledByParent`）。超时本身有 ms 上限，不会无限挂着。
    child.once('exit', () => finish(true))
  })
}

/**
 * 起 Go 网关并等它就绪。
 *
 * 卫生说明：网关启动后 `POSTGRES_DSN` 里的密码会出现在**子进程环境**里。
 * 这是不可避免的（网关需要它），边界在于：不写日志、不经渲染进程、不落盘。
 *
 * 端口冲突会**换号重试**（见 `PORT_ATTEMPTS`）：调用方给的端口是 `pickFreePort()`
 * 借来的，从它 close 到网关真正 bind 之间随时可能被别的进程抢走。只试一次就把一次
 * 毫秒级竞态升级成"本地模式起不来"，代价与概率完全不成比例。
 */
async function startGateway(info, options = {}) {
  const exe = options.exe
  if (!exe) throw new Error('未找到 Go 网关可执行文件')

  // 显式钉死端口时不做换号重试：那时换号等于让已经知道地址的一方连不上，
  // 如实报冲突比"起来了但没人连得到"更有用。
  const attempts = options.retryPortConflict === false ? 1 : PORT_ATTEMPTS
  const tried = []

  for (let index = 0; index < attempts; index += 1) {
    const port = index === 0 ? Number(options.port) : await components.pickFreePort()
    try {
      return await spawnGatewayOnce(info, { ...options, port })
    } catch (err) {
      const text = `${(err && err.stderrTail) || ''}\n${(err && err.message) || ''}`
      const portConflict = DEFAULTS.isPortConflict(text)
      // 每次失败都先收干净：残留的网关进程会继续占着端口，下一轮更没机会
      await stopGateway()
      tried.push({
        attempt: index + 1,
        port,
        portConflict,
        message: (err && err.message) || String(err),
      })
      // 不可恢复的 spawn 错误（ENOENT/EACCES）与普通启动失败换号也没用
      if (!portConflict) break
    }
  }

  const last = tried[tried.length - 1]
  const err = new Error(last ? last.message : '网关启动失败')
  err.attempts = tried
  err.portConflict = Boolean(last && last.portConflict)
  throw err
}

/**
 * data dir 指纹（H54）：与服务端 `internal/api/instance_identity.go` 的
 * `localDataDirKey` **同口径**（小写、正斜杠、sha256 前 8 字节十六进制）。
 *
 * 为什么要这么绑：`/ready` 无鉴权，只能给哈希；而"同一个 data dir"才是
 * "该接管的那套栈"的准确定义 —— 同一台机器上可能有多个部署目录。
 */
function dataDirKeyOf(dataDir) {
  const text = String(dataDir || '').trim()
  if (!text) return ''
  const normalized = text.replace(/\\/g, '/').toLowerCase()
  return require('node:crypto').createHash('sha256').update(normalized).digest('hex').slice(0, 16)
}

/** 单次尝试：端口冲突的判定与换号重试由 `startGateway` 负责。 */
async function spawnGatewayOnce(info, options = {}) {
  const { spawn: spawnImpl } = runtime()
  const port = Number(options.port)
  const env = buildGatewayEnv(info, { ...options, port })

  const child = spawnImpl(options.exe, [], {
    stdio: ['ignore', 'pipe', 'pipe'],
    cwd: options.cwd || process.cwd(),
    windowsHide: true,
    env,
  })

  const record = {
    child,
    port,
    baseUrl: `http://${DEFAULTS.DEFAULT_HOST}:${port}`,
    stderrTail: '',
    stdoutTail: '',
    exited: false,
    exitCode: null,
    startedAt: new Date().toISOString(),
  }
  state.gateway = record

  if (child.stdout) {
    child.stdout.on('data', chunk => {
      record.stdoutTail = tailOf(`${record.stdoutTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  if (child.stderr) {
    child.stderr.on('data', chunk => {
      record.stderrTail = tailOf(`${record.stderrTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  child.once('error', err => {
    record.exited = true
    record.spawnError = (err && err.message) || String(err)
  })
  child.once('exit', code => {
    record.exited = true
    record.exitCode = code
  })

  const deadline = Date.now() + (options.timeoutMs || GATEWAY_TIMEOUT_MS)
  while (Date.now() < deadline) {
    if (record.exited) {
      throw gatewayError(`网关启动后立即退出（退出码 ${record.exitCode}）`, record)
    }
    // 漂移优先于"就绪"：漂移态下 `/health`、`/ready` 都是 503，先问 `/healthz` 才能
    // 在 1s 内拿到真因，而不是等满 90s 再报一句"未就绪"。
    const schemaMismatch = await probeSchemaMismatchInfo(record.baseUrl)
    if (schemaMismatch) {
      log(
        `网关 schema 漂移：expected=${schemaMismatch.expected} actual=${schemaMismatch.actual}` +
          `（由前端 /schema-mismatch 页展示修复命令）`,
      )
      return {
        child,
        record,
        baseUrl: record.baseUrl,
        port,
        // 依赖状态未知：业务路径此刻全是 503，报 up 就是撒谎
        ready: { postgres: 'unknown', redis: 'unknown', schemaMismatch: true },
        schemaMismatch,
        stderrTail: record.stderrTail,
      }
    }
      // 降级模式：`/healthz` 的 status=degraded 表示网关活着但核心依赖不可用。它和
      // schema 漂移一样必须优先识别 —— 此时 `/ready` 是 503，继续等只会等到超时。
      const degradedInfo = await probeDegradedInfo(record.baseUrl)
      if (degradedInfo) {
          log(`网关以降级模式运行（${degradedInfo.summary}）`)
          return {
              child,
              record,
              baseUrl: record.baseUrl,
              port,
              ready: {postgres: degradedInfo.postgres, redis: degradedInfo.redis, degraded: true},
              degraded: true,
              degradedInfo,
              stderrTail: record.stderrTail,
      }
    }
    if (await probeHttp(record.baseUrl, GATEWAY_HEALTH_PATH)) {
      // `/health` 只证明进程活着（不查依赖）；`/ready` 才证明 PG/Redis 都通了。
      // 本地模式的"可用"必须以 `/ready` 为准，否则会把"启动了但连不上库"报成成功。
      const ready = await probeReadyJson(record.baseUrl)
      if (ready.ok) {
        // 带上 record：与 `startEngine` 同一理由 —— 调用方（崩溃自愈）要能在进程退出
        // 那一刻拿到 `stopping` 标志与 stderr 尾部，而不是只有一个 child。
        return { child, record, baseUrl: record.baseUrl, port, ready, stderrTail: record.stderrTail }
      }
    }
    await sleep(options.intervalMs || 500)
  }

  throw gatewayError(
    `网关在 ${Math.round((options.timeoutMs || GATEWAY_TIMEOUT_MS) / 1000)}s 内未就绪`,
    record,
  )
}

function gatewayError(message, record) {
  const err = new Error(`${message}${describeRecord(record)}`)
  err.stderrTail = record ? record.stderrTail : ''
  err.stdoutTail = record ? record.stdoutTail : ''
  return err
}

/**
 * 问一次 `/healthz`：网关是不是处在 schema 漂移态。不是就返回 null。
 *
 * 只认 `status === 'schema_mismatch'`：正常网关这条路径是 404（它注册的是 `/health`
 * 与 `/ready`），把 404/超时/解析失败当成漂移会让每一次启动都跳到诊断页。
 */
async function probeSchemaMismatchInfo(baseUrl) {
  try {
    const res = await fetch(`${baseUrl}${GATEWAY_SCHEMA_PATH}`, { method: 'GET' })
    if (!res.ok) return null
    const body = await res.json()
    if (!body || body.status !== 'schema_mismatch') return null
    return {
      expected: String(body.expected || ''),
      actual: String(body.actual || ''),
      reason: String(body.reason || ''),
      missing: Array.isArray(body.missing_tables) ? body.missing_tables.map(String) : [],
      fix: String(body.fix || 'run alembic upgrade head'),
    }
  } catch {
    // 还没开始监听 / 非 JSON：都只是"没漂移"，不能据此下结论
    return null
  }
}

/**
 * 问一次 `/healthz`：网关是否处在降级模式（status=degraded）。
 *
 * 正常网关的 `/healthz` 是 404；schema 漂移是 status=schema_mismatch（由上面的探针处理）。
 * 这里只认 status==='degraded'，其它一律返回 null。
 */
async function probeDegradedInfo(baseUrl) {
    try {
        const res = await fetch(`${baseUrl}${GATEWAY_SCHEMA_PATH}`, {method: 'GET'})
        if (!res.ok) return null
        const body = await res.json()
        if (!body || body.status !== 'degraded') return null
        const rawReasons = body.reasons && typeof body.reasons === 'object' ? body.reasons : {}
        const reasons = {}
        for (const [key, value] of Object.entries(rawReasons)) {
            reasons[String(key)] = String(value)
        }
        const postgres = String(body.postgres || 'unknown')
        const redis = String(body.redis || 'unknown')
        return {
            postgres,
            redis,
            reasons,
            summary: String(reasons.postgres || reasons.redis || 'dependencies unavailable'),
        }
    } catch {
        return null
    }
}

async function probeHttp(baseUrl, pathname) {
  try {
    const res = await fetch(`${baseUrl}${pathname}`, { method: 'GET' })
    return res.ok
  } catch {
    // 连接被拒 = 还没监听；这里不做区分，交给外层超时与退出码判断
    return false
  }
}

/** `/ready` 返回 `{success:true, data:{postgres:'up', redis:'up'}}` */
async function probeReadyJson(baseUrl) {
  try {
    const res = await fetch(`${baseUrl}${GATEWAY_READY_PATH}`, { method: 'GET' })
    if (!res.ok) return { ok: false, status: res.status }
    const body = await res.json()
    const data = (body && body.data) || {}
    return {
      ok: data.postgres === 'up' && data.redis === 'up',
      postgres: data.postgres || '',
      redis: data.redis || '',
    }
  } catch (err) {
    return { ok: false, reason: (err && err.message) || String(err) }
  }
}

function sleep(ms) {
  return new Promise(resolve => setTimeout(resolve, ms))
}

/**
 * 判定一个 `/healthz` 响应体是否"可信的 pageindex"。
 *
 * 返回 `{trusted, reason, detail}`：`reason` 只用于日志与可行动提示，不参与控制流。
 * 判据见 `KNOWLEDGE_SERVICE_IDENTITY` 的注释 —— 身份、版本、schema 三项。
 */
function evaluateKnowledgeHealth(body) {
  if (!body || typeof body !== 'object' || Array.isArray(body)) {
    return { trusted: false, reason: 'not-pageindex', detail: '响应不是 JSON 对象' }
  }
  const service = String(body.service || '').trim()
  if (service !== KNOWLEDGE_SERVICE_IDENTITY) {
    return {
      trusted: false,
      reason: 'not-pageindex',
      detail: service ? `占用方自报服务名 ${service}` : '响应里没有服务身份字段',
    }
  }
  const engine = String(body.engine || '').trim()
  // 身份对但版本为空 / unknown：进程可能起着，但它自己都没装上 SDK，复用它只会把
  // "检索不可用"伪装成"已就绪"。
  if (!engine || engine === 'pageindex==unknown') {
    return { trusted: false, reason: 'unknown-version', detail: '服务身份相符但没有可用版本' }
  }
  const rawSchema = body.schema
  if (rawSchema !== undefined && rawSchema !== null && rawSchema !== '') {
    if (String(rawSchema) !== KNOWLEDGE_SERVICE_SCHEMA) {
      return {
        trusted: false,
        reason: 'schema-mismatch',
        detail: `索引布局版本 ${rawSchema} ≠ ${KNOWLEDGE_SERVICE_SCHEMA}`,
      }
    }
  }
  return { trusted: true, service, engine, schema: rawSchema === undefined ? '' : String(rawSchema) }
}

/**
 * 探测固定在 `<port>` 上的知识库检索服务。三种结论：
 *   - `free`：没有进程在监听 —— 正常 spawn；
 *   - `trusted`：已有的就是**我们自己的** pageindex（身份/版本/schema 都对）—— 复用，
 *     不重复 spawn，也不去动它；
 *   - `foreign`：端口被别的程序占着，或占用方自报不是本服务 / schema 不兼容 ——
 *     返回可行动错误，**绝不终止**对方进程（可能是用户自己的服务或另一个产品）。
 *
 * 先用 `isPortListening` 判空再发 HTTP：空闲端口上不必打一次注定失败的请求，也让
 * 单测（没有真实监听）能稳定走到 spawn 分支。
 */
async function probeKnowledgeEndpoint(port) {
  const candidate = Number(port)
  const baseUrl = `http://${DEFAULTS.DEFAULT_HOST}:${candidate}`
  if (!isValidPort(candidate)) return { state: 'free', port: candidate, baseUrl }
  if (!(await components.isPortListening(candidate))) {
    return { state: 'free', port: candidate, baseUrl }
  }

  let res = null
  try {
    const signal = typeof AbortSignal !== 'undefined' && typeof AbortSignal.timeout === 'function'
      ? AbortSignal.timeout(KNOWLEDGE_SERVICE_PROBE_TIMEOUT_MS)
      : undefined
    res = await fetch(`${baseUrl}${KNOWLEDGE_SERVICE_HEALTH_PATH}`, { method: 'GET', signal })
  } catch (err) {
    return {
      state: 'foreign',
      port: candidate,
      baseUrl,
      reason: 'not-http',
      detail: `端口已监听但 /healthz 无响应（${(err && err.message) || '连接失败'}）`,
    }
  }

  let body = null
  try {
    body = await res.json()
  } catch {
    body = null
  }
  const verdict = evaluateKnowledgeHealth(body)
  if (verdict.trusted) {
    return { state: 'trusted', port: candidate, baseUrl, ...verdict, health: body }
  }
  return {
    state: 'foreign',
    port: candidate,
    baseUrl,
    httpStatus: res && res.status,
    ...verdict,
  }
}

/** 端口被占用时的**可行动**错误：说清是谁、为什么不杀、用户该做什么。 */
function knowledgePortOccupiedMessage(port, probe) {
  const detail = probe && probe.detail ? `（${probe.detail}）` : ''
  // 占用方自报不是本服务 / 根本不回 HTTP ⇒ 别人的程序；自报是本服务但版本或
  // schema 不兼容 ⇒ 我们自己的旧进程。两者都不可复用，但用户该知道区别。
  const foreign = !probe || probe.reason === 'not-pageindex' || probe.reason === 'not-http'
  const headline = foreign
    ? `知识库服务端口 ${port} 已被其它程序占用${detail}，它不是本应用的知识库索引服务`
    : `端口 ${port} 上的知识库服务无法复用${detail}（需要重启它才能与新版本协同）`
  return (
    `${headline}。为避免打断那个程序，没有终止它。请结束占用该端口的进程后点「重启」；` +
    `引擎仍指向 http://${DEFAULTS.DEFAULT_HOST}:${port}，换端口不会自动同步。`
  )
}

/** 停网关。先 SIGTERM，超时再收树（网关是单进程，但仍按树收以防它派生）。 */
async function stopGateway() {
  const record = state.gateway
  if (!record) return false
  // 必须先于 kill 立标志：`watchGatewayExit` 靠它区分"我们让它退的"与"它自己崩的"。
  record.stopping = true
  state.gateway = null
  if (!record.child || record.exited) return true
  const child = record.child
  try {
    child.kill('SIGTERM')
  } catch {
    /* 已消失 */
  }
  if (await waitExit(child, 5000)) return true
  try {
    components.killProcessTree(child)
  } catch {
    try {
      child.kill('SIGKILL')
    } catch {
      /* 已消失 */
    }
  }
  await waitExit(child, 5000)
  return true
}

/**
 * 组装 python-engine 的环境变量。
 *
 * 与网关的差异（都是从两侧代码里读出来的，不是猜的）：
 *   - Redis 用 `REDIS_URL`（`redis://host:port`），网关用 `REDIS_ADDR`（`host:port`）；
 *   - 监听地址用 `HTTP_HOST` / `HTTP_PORT`（uvicorn），网关用 `PORT`；
 *   - 需要 `DEGRADED_MODE=true` 才能在单机启动：`verify_sandbox_backend()` 在
 *     没有 `SANDBOX_SERVICE_URL` 时会拒绝启动，降级模式是唯一放行路径（见阶段三实测）。
 *
 * 仍然校验 DSN 与 APP_SECRET：引擎拿它们连库，两个身份密钥也由它派生后显式下发，
 * 缺了会在引擎自己的日志深处报错，不如在这里拦住。
 */
function buildEngineEnv(info, options = {}) {
  if (!info || typeof info !== 'object') throw new Error('缺少引导器连接信息，无法启动引擎')

  const pgDsn = String(info.pgDsn || '').trim()
  if (!pgDsn) throw new Error('引导器未提供 PostgreSQL DSN，引擎无法启动')

  const appSecret = String(options.appSecret || '').trim()
  if (appSecret.length < APP_SECRET_MIN_LENGTH) {
    throw new Error(
      `APP_SECRET 至少需要 ${APP_SECRET_MIN_LENGTH} 个字符（引擎会拒绝启动），当前 ${appSecret.length} 个`,
    )
  }

  const port = Number(options.port)
  if (!Number.isInteger(port) || port <= 0 || port > 65535) {
    throw new Error(`引擎端口非法：${options.port}`)
  }

  // 用户配置的**功能开关**（`engine-env.json`）。必须压在 `process.env` 之上：
  // 用户在界面上明确点过，比"从这里继承来的变量"更能代表意图。但仍低于
  // `options.env` —— 单测与 ops 用它把值钉死，那些场景下"壳层说了算"是错的。
  //
  // 这里是**白名单**而不是"用户随便填 KEY=VALUE"：`APP_SECRET`、`SANDBOX_BACKEND`
  // 这类键一旦可写，整个进程的安全边界就交出去了（详见 engine-env.cjs 的文档）。
  //
  // 不加这一句的后果是实打实的：打包态从开始菜单启动，没有 shell 可以设
  // `SUPERAGENT_TAKEOVER_ENABLED`，引擎恒用默认 `false` ⇒ 巡检永不启动，
  // 用户在界面上配的定时接管一条也不会被执行。
  const engineToggles =
    options.engineToggles !== undefined
      ? options.engineToggles
      : engineEnvSettings.readEngineEnvSettings(options.dataDir)

  const env = {
    ...process.env,
    ...engineEnvSettings.togglesToEnv(engineToggles),
    ...(options.env || {}),
  }
  env.APP_SECRET = appSecret
  env.POSTGRES_DSN = pgDsn
  applyLocalModeSecrets(env, appSecret)
  env.HTTP_HOST = '127.0.0.1'
  env.HTTP_PORT = String(port)
  // 多实例发现：引擎把自己可达地址写进 Redis `engine:instance:*`，网关每 15s 扫描。
  // 单实例也写（网关据此拿到 run 归属所需的实例地址）；ops 可用 options.env 覆盖。
  if ((options.env || {}).ENGINE_ADVERTISE_URL === undefined) {
    env.ENGINE_ADVERTISE_URL = String(options.advertiseUrl || `http://127.0.0.1:${port}`)
  }
  // 单机模式：放行沙箱门禁，并让 Redis 从"必需"降为"可选"
  env.DEGRADED_MODE = 'true'

    // 本地桌面引擎：cua-driver 只能由用户自己的桌面直接拉起。远程/云端服务端
    // 引擎没有这个标记，内置插件启动时会跳过 cua-driver，改由设备桥转发。
    if ((options.env || {}).CHIRON_DESKTOP_LOCAL === undefined) {
        env.CHIRON_DESKTOP_LOCAL = '1'
    }

  // 桌面端跑的是 **Windows 原生隔离层**（`python-engine/app/isolation`：Job Object /
  // Low IL / 受限令牌 + 独立桌面），不跑容器。引擎侧 `SANDBOX_BACKEND` 默认 `service`，
  // 而安装包里并没有 `SANDBOX_SERVICE_URL`。不显式声明 `local`，每次启动的日志都会写
  // "service but SANDBOX_SERVICE_URL is not set ⇒ 进程内执行"，把真正生效的隔离层
  // 描述成"没有隔离" —— 用户据此判断安全性时会得出相反的结论。
  if ((options.env || {}).SANDBOX_BACKEND === undefined) env.SANDBOX_BACKEND = 'local'

  // **必须显式放行隔离档位降级**，否则安装包必然起不来。
  //
  // 引擎缺省请求 `restricted`（`isolation.DEFAULT_LEVEL`），它要求
  // `SeIncreaseQuotaPrivilege` —— 安装包以普通账户启动，`CreateProcessAsUserW`
  // 恒返回 err=5。于是每次启动都会判定"降级到 low_il"，而
  // `sandbox_isolation_allow_downgrade` 默认 false ⇒ `deps.verify_isolation_level`
  // 直接抛错，引擎退出码 3，界面停在"引擎启动失败"（真机事故）。
  //
  // 这里放行的只是**降到 low_il**（仍在硬底线 `FLOOR_LEVEL` 之上，仍能挡写用户目录）。
  // 降到 `job` / `none` 照样会被拒绝启动 —— 那个判断刻意不看这个开关，
  // 因为它的语义是"接受稍弱"，不是"接受没有"。
  if ((options.env || {}).SANDBOX_ISOLATION_ALLOW_DOWNGRADE === undefined) {
    env.SANDBOX_ISOLATION_ALLOW_DOWNGRADE = 'true'
  }

  // 安装包内置的 Playwright Chromium：布局与 `desktop-local/scripts/prepare_browsers.py`
  // 的产物一致 —— `<dest>/<key>/chromium-*`，打包后即
  // `resources/playwright-browsers/<key>/chromium-*`。
  //
  // **必须带平台键**：uv / CPython / Xerj 全都按 `resources/<area>/<key>/` 布局，这里同
  // 口径；少了这一层，prepare 脚本的幂等检查与 CI 产物断言都找不到它（历史上正是如此，
  // 于是每次打包都重下约 150 MB，出包校验还会失败）。
  // 开发态没有该目录时**不注入**，让 Playwright 走默认缓存/系统浏览器回退。
  if ((options.env || {}).PLAYWRIGHT_BROWSERS_PATH === undefined) {
    // 与 CHIRON_RESOURCES_DIR 同一份口径：options.resourcesDir 优先，其次
    // process.resourcesPath。两处各拼一次就会有"单测/运维钉了 resourcesDir、
    // 浏览器却仍按另一处找"的分叉。
    const resourcesPath = resolveResourcesDir(options)
    if (resourcesPath) {
      const bundledBrowsers = path.join(resourcesPath, 'playwright-browsers', resourcePlatformKey())
      if (fs.existsSync(bundledBrowsers)) env.PLAYWRIGHT_BROWSERS_PATH = bundledBrowsers
    }
  }

  // 引擎的全部落盘路径：**必须给绝对路径**，理由见 `LOCAL_DATA_SUBDIRS` 上方那段。
  // 这几项之前一个都没下发，于是打包态下引擎的默认值全部相对 cwd（只读的
  // `resources/python-engine`）：导入期 `SkillStore()` 的 mkdir 直接把 import 打挂，
  // 审计日志则被 try/except 吞掉后静默全丢。
  //
  // `options.env` 已经显式给了同名的项时不覆盖：单测与 ops 会用它把路径钉到临时目录，
  // 那些场景下"壳层说了算"反而是错的。
  const dataPaths = localDataPaths(options.dataDir)
  for (const name of [
    'SKILL_STORE_PATH',
    'MEDIA_STORE_PATH',
    'KNOWLEDGE_LOCAL_PATH',
    'PLUGIN_DATA_DIR',
    'SANDBOX_ROOT',
    // 语音模型缓存（faster-whisper 的 download_root）。不给的话模型会下到
    // 用户 home 或相对 cwd，而打包态 cwd 只读 —— 表现是"语音永远转不出来"。
    'SPEECH_LOCAL_MODEL_DIR',
  ]) {
    if (dataPaths[name] && (options.env || {})[name] === undefined) env[name] = dataPaths[name]
  }

  // 引擎要找的**随包资产根**：打包态是 `<安装根>/resources`（`process.resourcesPath`），
  // 依赖管理页要用的 uv 就在 `resources/uv/<platform>/uv.exe`。
  //
  // 为什么必须注入：桌面运行时 venv 实测**没有 pip**（`python -m pip` →
  // `No module named pip`），而 `pip list` 因此以 1 退出、依赖页整页 502
  // `pip list exited with code 1`。uv 是那种环境里唯一能装包的工具，但引擎
  // 猜不到安装目录（venv 在 userData 下、uv 在 Program Files 下），只能由壳层给。
  // 开发态（`process.resourcesPath` 不存在）不写这一项：引擎会退回 PATH 上的 uv。
  const resourcesDir = resolveResourcesDir(options)
    // 引擎的内置插件/可选后端也按同一份资源根查找：`ripgrep/<平台键>/rg[.exe]`
    // （RIPGREP_ENABLED）、`xerj/<平台键>/xerj[.exe]`（内置 MCP 插件）与
    // `cua-driver/<平台键>/cua-driver[.exe]`（内置 MCP 插件，同目录带 uia 配套）。
    // 目录布局由 desktop-local/scripts/prepare_{ripgrep,cuadriver}.py 决定，引擎侧不再另配 env。
  if (resourcesDir && (options.env || {}).CHIRON_RESOURCES_DIR === undefined) {
    env.CHIRON_RESOURCES_DIR = resourcesDir
  }
  // 审计目录走 Settings 的 `log_dir` 字段（`LOG_DIR`）。显式给绝对路径，是因为
  // `Settings` 里 `extra="ignore"`、四个 `*_audit.py` 又都写死 `getattr(settings,"log_dir","")
  // or "logs"` —— 不改字段名就只能改四个模块，改字段名一处即可。
  if (dataPaths[AUDIT_DIR_ENV] && (options.env || {})[AUDIT_DIR_ENV] === undefined) {
    env[AUDIT_DIR_ENV] = dataPaths[AUDIT_DIR_ENV]
  }
  // 引擎侧内置技能源：打包态 `market/skills` **不在** resources 里（见 electron-builder.yml），
  // 引擎会去找 `<resources>/market/skills` 并在缺失时告警"不含内置技能"。这是**告警**不是
  // 启动失败，所以这里不替它编一个路径：静默指向不存在的目录比保留那条告警更难查。
  //
  // ZCode 插件包是另一条源：electron-builder 把 `bundled/zcode-plugins` 拷到
  // `resources/zcode-plugins`，引擎按 CHIRON_ZCODE_PLUGINS_PATH 加载其中的 skills。
  // 开发态不设该变量，引擎会回落到仓库根 `bundled/zcode-plugins`。
  if (resourcesDir && (options.env || {}).CHIRON_ZCODE_PLUGINS_PATH === undefined) {
    env.CHIRON_ZCODE_PLUGINS_PATH = path.join(resourcesDir, 'zcode-plugins')
  }

  // 引擎要回调网关（工具 broker、媒体资产、agent-followup、webhook-event、系统设置下发）。
  // 引擎侧默认值是 `http://127.0.0.1:8080`：本地网关几乎不可能在这个端口，而这台机器上
  // 8080 往往**另有其人**（开发网关就在那儿）——于是打包态的引擎会安静地去问一个
  // 不属于它的服务，拿到就配、拿不到就 fail-open，界面表现为"设置里没有 provider"。
  // 端口由 `startLocalStack` 预先定好（引擎先于网关起，URL 只能在 spawn 时给全）。
  const gatewayPort = Number(options.gatewayPort)
  if (isValidPort(gatewayPort)) {
    env.GATEWAY_INTERNAL_URL = `http://${DEFAULTS.DEFAULT_HOST}:${gatewayPort}`
  }

  // **知识库检索服务**（pageindex-service）的地址。
  //
  // 缺了它，引擎侧的 `RemoteProvider` 会在每次检索时抛
  // "KNOWLEDGE_SERVICE_URL 未配置" —— 知识库页面能建库、能上传，
  // 但一建索引就失败。地址由 `startLocalStack` 先起服务再拿到端口，所以只能在这里注入。
  const kbServicePort = Number(options.knowledgeServicePort)
  if (isValidPort(kbServicePort)) {
    env.KNOWLEDGE_SERVICE_URL = `http://${DEFAULTS.DEFAULT_HOST}:${kbServicePort}`
  }

    // MCP Broker（独立进程，持有危险 MCP server 的连接与凭据）。端口在引擎 spawn 前
    // 已由 startLocalStack 预留/启动；引擎只拿到地址，绝不拿到 MCP 凭据。
    const mcpBrokerPort = Number(options.mcpBrokerPort)
    if (isValidPort(mcpBrokerPort)) {
        env.MCP_BROKER_URL = `http://${DEFAULTS.DEFAULT_HOST}:${mcpBrokerPort}`
    }

  const redisAddr = String(info.redisAddr || '').trim()
  if (redisAddr) {
    // 引导器给的是 host:port，引擎要的是 URI。已经带 scheme 时原样用，避免拼成
    // `redis://redis://...`。
    env.REDIS_URL = redisAddr.includes('://') ? redisAddr : `redis://${redisAddr}`
  }

  return env
}

/**
 * 知识库检索服务（pageindex-service）的环境变量。
 *
 * 与引擎的差异只有三处，其余同口径：
 *   - 库/缓存沿用 `POSTGRES_DSN` / `REDIS_URL`（worker 要读原文与队列）；
 *   - `KNOWLEDGE_SELFHOSTED_ROOT` 是**索引产物**目录，必须与原文的
 *     `KNOWLEDGE_LOCAL_PATH` 分开 —— 混在一处后原文清理会顺手删掉索引；
 *   - `INTERNAL_TOKEN` 必须与引擎派生值一致，否则引擎每次调用都被 401 顶回来
 *     （表现是"知识库检索不可用"，而不是一眼能看出的鉴权问题）。
 */
function buildKnowledgeServiceEnv(info, options = {}) {
  const env = { ...process.env, ...(options.env || {}) }

  const appSecret = String(options.appSecret || '').trim()
  if (appSecret) {
    env.APP_SECRET = appSecret
    applyLocalModeSecrets(env, appSecret)
  }

  const pgDsn = String((info && info.pgDsn) || '').trim()
  if (pgDsn) env.POSTGRES_DSN = pgDsn

  const redisAddr = String((info && info.redisAddr) || '').trim()
  if (redisAddr) {
    env.REDIS_URL = redisAddr.includes('://') ? redisAddr : `redis://${redisAddr}`
  }

  const port = Number(options.port)
  if (isValidPort(port)) env.PAGEINDEX_PORT = String(port)

  // **网关地址必须给检索服务**：它自己会在 env 里找不到模型时回查
  // `GET /v1/internal/knowledge-model`（权威源 = PG 的 llm_models）。
  //
  // 为什么不是"启动器直接把模型 env 注入好就完事"：本进程的启动顺序是
  // 「检索服务 → 引擎 → 网关」（引擎的 KNOWLEDGE_SERVICE_URL 只能在 spawn 时给全），
  // 也就是**检索服务起来时网关还没起**。只靠启动期注入，用户首次启动必然拿到空模型
  // （正是 /healthz 报"未配置自托管模型"的那条路径）。给了地址之后，检索服务在
  // 首次真正需要模型时（healthz / 第一个检索请求）自己会拿到配置 —— 那时网关已经就绪。
  const gatewayPort = Number(options.gatewayPort)
  if (isValidPort(gatewayPort)) {
    env.GATEWAY_INTERNAL_URL = `http://${DEFAULTS.DEFAULT_HOST}:${gatewayPort}`
  }

  const dataPaths = localDataPaths(options.dataDir)
  for (const name of ['KNOWLEDGE_LOCAL_PATH', 'KNOWLEDGE_SELFHOSTED_ROOT']) {
    if (dataPaths[name] && (options.env || {})[name] === undefined) env[name] = dataPaths[name]
  }

  // **桌面端的模型配置不在环境变量里**。
  //
  // 打包态用户的 model/baseUrl/apiKey 存在 safeStorage 加密的 `secrets.bin`
  // （见 secrets.cjs），由主进程解密后以 `knowledgeSecrets` 传进来。只从 env 读的
  // 后果是实测过的：pageindex-search 进程起来了、端口也通，但 `/healthz` 回
  // `{"ok":false,"status":"disabled","detail":"未配置自托管模型"}` ——
  // `Config.selfhosted_ready()` 要求 index/chat 两个模型名都非空，缺一个就判不可用，
  // 于是知识库建索引全部失败，而界面上只看到"服务不可用"。
  //
  // 优先级：显式 KNOWLEDGE_SELFHOSTED_*（env）> 界面里选的模型 > OPENAI_MODEL 继承值。
  // 放在 pickEnv 那一段**之前**，是因为下面几行都写了 `if (!env.X)` —— 顺序就是优先级。
  const kbSecrets = options.knowledgeSecrets && typeof options.knowledgeSecrets === 'object'
    ? options.knowledgeSecrets
    : null
  if (kbSecrets) {
    const kbModel = String(kbSecrets.model || '').trim()
    if (kbModel) {
      if (!env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL) env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL = kbModel
      if (!env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL) env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL = kbModel
    }
    const kbBaseUrl = String(kbSecrets.baseUrl || '').trim()
    if (kbBaseUrl && !env.KNOWLEDGE_SELFHOSTED_LLM_BASE_URL) {
      env.KNOWLEDGE_SELFHOSTED_LLM_BASE_URL = kbBaseUrl
    }
    const kbApiKey = String(kbSecrets.apiKey || '').trim()
    if (kbApiKey && !env.KNOWLEDGE_SELFHOSTED_LLM_API_KEY) {
      env.KNOWLEDGE_SELFHOSTED_LLM_API_KEY = kbApiKey
    }
  }

  // **模型与 LLM 连接**：`Config.selfhosted_ready()` 要求 `index_model` 与 `chat_model`
  // 同时非空，缺一个 `/healthz` 就回 `ok:false` —— 进程起来了、端口也通，但引擎侧的
  // `RemoteProvider.probe()` 会判"知识库服务不可用"，于是建索引全部失败。
  //
  // 桌面本地模式只有**一份**模型配置（用户没理由为索引单独再配一遍），所以从引擎那套
  // 变量映射过来；引擎自己也是这条口径（`config.py` 的 LLM_* 回退到 OPENAI_*）。
  // 显式给了 `KNOWLEDGE_SELFHOSTED_*` 的一律不覆盖。
  const pickEnv = (...names) => {
    for (const name of names) {
      const value = String((options.env || {})[name] ?? process.env[name] ?? '').trim()
      if (value) return value
    }
    return ''
  }
  const chatModel = pickEnv('OPENAI_MODEL', 'LLM_MODEL')
  if (chatModel) {
    if (!env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL) env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL = chatModel
    if (!env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL) env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL = chatModel
  }
  const llmBaseUrl = pickEnv('LLM_BASE_URL', 'OPENAI_BASE_URL')
  if (llmBaseUrl && !env.KNOWLEDGE_SELFHOSTED_LLM_BASE_URL) {
    env.KNOWLEDGE_SELFHOSTED_LLM_BASE_URL = llmBaseUrl
  }
  const llmApiKey = pickEnv('LLM_API_KEY', 'OPENAI_API_KEY')
  if (llmApiKey && !env.KNOWLEDGE_SELFHOSTED_LLM_API_KEY) {
    env.KNOWLEDGE_SELFHOSTED_LLM_API_KEY = llmApiKey
  }
  return env
}

/** 起一个子进程并把 stdout/stderr 尾部攒进记录：失败时唯一能定位原因的证据 */
function spawnTracked(command, args, options = {}) {
  const { spawn: spawnImpl } = runtime()
  const child = spawnImpl(command, args, {
    stdio: ['ignore', 'pipe', 'pipe'],
    cwd: options.cwd || process.cwd(),
    windowsHide: true,
    env: options.env,
  })
  const record = {
    child,
    stderrTail: '',
    stdoutTail: '',
    exited: false,
    exitCode: null,
    stopping: false,
    startedAt: new Date().toISOString(),
  }
  if (child.stdout) {
    child.stdout.on('data', chunk => {
      record.stdoutTail = tailOf(`${record.stdoutTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  if (child.stderr) {
    child.stderr.on('data', chunk => {
      record.stderrTail = tailOf(`${record.stderrTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  child.once('error', err => {
    record.exited = true
    record.spawnError = (err && err.message) || String(err)
  })
  child.once('exit', code => {
    record.exited = true
    record.exitCode = code
  })
  return record
}

/**
 * 起知识库检索服务（uvicorn）+ 索引 worker。
 *
 * **它是可选组件**：装不上、起不来都**不能**让本地模式整体失败 —— 聊天、记忆、
 * 技能与知识库的"建库/上传"都不依赖它，只有"建索引/检索"依赖。所以这里一律返回
 * `{ok:false, reason}` 而不抛，由 `startLocalStack` 决定怎么降级。
 *
 * 两个进程缺一不可：服务负责应答引擎的检索请求，worker 消费 `engine:tasks:kb`
 * 把文档真正切开入树。只起服务时界面上传成功、状态永远停在 `indexing`。
 */
async function startKnowledgeService(info, options = {}) {
  const launch = options.knowledge
  if (!launch || !launch.command) {
    return { ok: false, reason: 'not-installed', message: '知识库检索服务未安装' }
  }

  const attempts = options.retryPortConflict === false ? 1 : PORT_ATTEMPTS
  let last = null

  for (let index = 0; index < attempts; index += 1) {
    let port = index === 0 ? Number(options.port) : await components.pickFreePort()

    // **重启前先探测固定端口**（三条路径共用这里：应用重启、崩溃自愈、手动重启）。
    // 上一轮异常退出的 pageindex 往往还活着并占着这个端口，直接 spawn 只能拿到
    // `bind: address already in use`；而它恰恰是最该被复用的那个进程。
    // 判据与处置见 probeKnowledgeEndpoint / knowledgePortOccupiedMessage。
    if (index === 0 && options.reuseExisting !== false && isValidPort(port)) {
      const probe = await probeKnowledgeEndpoint(port)
      if (probe.state === 'trusted') {
        return adoptKnowledgeService(info, { ...options, port }, probe)
      }
      if (probe.state === 'foreign') {
        // 运行中重启（retryPortConflict:false）= 引擎已按这个端口写死 endpoint。
        // 迁就一个无关进程只会让业务继续打到错误地址，必须如实失败。
        if (options.retryPortConflict === false) {
          return {
            ok: false,
            reason: 'port-occupied',
            message: knowledgePortOccupiedMessage(port, probe),
            port,
            baseUrl: probe.baseUrl,
          }
        }
        // 首次启动还没对外承诺过 endpoint（引擎尚未 spawn），换号仍安全；
        // 但不在已知被占的端口上 spawn 一次、只为换一句 bind 报错。
        log(`知识库端口 ${port} 已被占用（${probe.detail || probe.reason}），首次启动改用其它端口`)
        port = await components.pickFreePort()
      }
    }

    const result = await spawnKnowledgeServiceOnce(info, { ...options, port })
    if (result.ok) return result

    last = result
    // **失败必先收干净**：超时那条路径里进程还活着，端口被自己占着，
    // 不杀就换号重试也白搭，而且会在 state 里留一个没人管的活进程。
    // 对已退出的记录它是幂等的（只看 `exited`），所以这里无条件调。
    await stopKnowledgeService()
    if (!DEFAULTS.isPortConflict(`${result.stderrTail || ''}\n${result.message || ''}`)) break
  }
  return last
}

/**
 * 认领一个**已经在跑**的可信 pageindex（不 spawn、不重启它）。
 *
 * `service` 留空是刻意的：`stopKnowledgeService` 只遍历 `record.service`/`record.worker`，
 * 于是关停时只会清状态、不会去杀一个不是本实例拉起的进程（与 `state.attached` 同一条
 * 原则：不是自己起的就不该替别人做生死决定）。worker 例外 —— 它决定索引队列有没有
 * 消费者，缺了界面会永远停在"索引中"，所以按需补一个（见下方 worker_alive 判断）。
 */
function adoptKnowledgeService(info, options, probe) {
  const port = Number(options.port)
  const baseUrl = probe.baseUrl || `http://${DEFAULTS.DEFAULT_HOST}:${port}`
  const health = probe.health || null
  const workerAlive = Boolean(health && health.worker_alive === true)

  state.knowledge = {
    service: null,
    worker: null,
    port,
    baseUrl,
    ready: true,
    adopted: true,
    health,
  }
  if (!workerAlive) {
    superviseKnowledgeWorker(options.knowledge, buildKnowledgeServiceEnv(info, { ...options, port }))
  }
  log(
    `复用已在运行的 pageindex（:${port}，${probe.engine || '版本未知'}）：` +
      `${workerAlive ? '索引 worker 也在，不重复拉起' : '补齐索引 worker'}`,
  )
  return {
    ok: true,
    reused: true,
    port,
    baseUrl,
    address: `${DEFAULTS.DEFAULT_HOST}:${port}`,
    health,
  }
}


/** 单次尝试：换号重试与最终判定由 `startKnowledgeService` 负责。 */
async function spawnKnowledgeServiceOnce(info, options = {}) {
  const launch = options.knowledge
  const port = Number(options.port)
  const env = buildKnowledgeServiceEnv(info, { ...options, port })
  const baseUrl = `http://${DEFAULTS.DEFAULT_HOST}:${port}`

  let service
  try {
    service = spawnTracked(launch.command, [...(launch.args || []), '--port', String(port)], {
      cwd: launch.cwd,
      env,
    })
  } catch (err) {
    return {
      ok: false,
      reason: 'spawn-failed',
      message: (err && err.message) || 'spawn 出错',
      port,
      baseUrl,
    }
  }
  state.knowledge = { service, worker: null, port, baseUrl, ready: false }
  const record = state.knowledge
  // 检索服务自身也要监护：它死了以后搜索/索引全部不可用，而旧实现只把退出写进
  // record（无人消费），界面表现为"一直索引中"。只做有限重启，避免崩溃循环。
  // 启动阶段的退出由 startKnowledgeService 的换号重试负责；这里再拉一次会与它抢端口。
  service.child.once('exit', code => {
    if (!record.ready || service.stopping || state.knowledge !== record) return
    const tail = String(service.stderrTail || '').trim().slice(-400)
    console.warn(`[knowledge] 检索服务退出（code ${code}）${tail ? `
${tail}` : ''}`)
    void restartKnowledgeService(info, options, 1)
  })
    // 组件管理：同一退出再通知主进程控制器一次（只记事件/错误原因，knowledge 的
    // 自动重启仍由上面的有限重启负责，不重复拉起）。
    attachManagedExit('knowledge-service', service, service)

  const deadline = Date.now() + (options.timeoutMs || KNOWLEDGE_SERVICE_TIMEOUT_MS)
  while (Date.now() < deadline) {
    if (service.exited) {
      return {
        ok: false,
        reason: 'exited',
        message: `知识库服务启动后立即退出（退出码 ${service.exitCode}）`,
        stderrTail: service.stderrTail,
        port,
        baseUrl,
      }
    }
    if (await probeHttp(baseUrl, KNOWLEDGE_SERVICE_HEALTH_PATH)) {
      // 端口冲突时，应答可能来自占用该端口的其它进程；自己的 child 已退出就不能认领成功。
      if (service.exited) {
        return {
          ok: false,
          reason: 'exited',
          message: `知识库服务启动后立即退出（退出码 ${service.exitCode}）`,
          stderrTail: service.stderrTail,
          port,
          baseUrl,
        }
      }
      record.ready = true
      // worker 失败**不算**服务失败：检索仍可用，界面会显示"索引未完成"，
      // 这比整个知识库 503 更接近事实。
      //
      // 但 worker 必须**有监护**：它负责消费 engine:tasks:kb，一旦启动即退出（依赖/
      // 连接问题）或运行中被杀，队列就再没有人消费 —— 界面表现为「索引一直中」。
      // 此前只 spawn 一次、退出无人知晓；这里做有限重启，并把最后一次失败原因留在
      // state.knowledge 上供健康面板/日志定位。
      superviseKnowledgeWorker(launch, env)
      return { ok: true, port, baseUrl, address: `${DEFAULTS.DEFAULT_HOST}:${port}` }
    }
    await sleep(options.intervalMs || 500)
  }

  return {
    ok: false,
    reason: 'timeout',
    message: `知识库服务在 ${Math.round((options.timeoutMs || KNOWLEDGE_SERVICE_TIMEOUT_MS) / 1000)}s 内未开始监听`,
    stderrTail: service.stderrTail,
    port,
    baseUrl,
  }
}

/** 知识库检索服务的有限自动重启（服务死了，worker 也没有意义）。 */
const KNOWLEDGE_SERVICE_MAX_RESTARTS = 3

async function restartKnowledgeService(info, options, attempt) {
    if (attempt > KNOWLEDGE_SERVICE_MAX_RESTARTS) {
        const previous = (state.componentErrors && state.componentErrors['knowledge-service']) || null
        const detail = previous && previous.message ? `：${previous.message}` : ''
        const message = `知识库检索服务连续重启 ${KNOWLEDGE_SERVICE_MAX_RESTARTS} 次仍未恢复${detail}`
        recordComponentError('knowledge-service', {code: 'gave_up', message, at: new Date().toISOString()})
        notifyComponentExit('knowledge-service', {
            event: 'self-heal-gave-up',
            message,
            at: new Date().toISOString(),
        })
        return
    }
  await stopKnowledgeService()
  // 退避可注入：单测要覆盖"崩溃 → 复用/失败"的判定，不该为此真等 3 秒。
  await sleep(Number(options.knowledgeRestartDelayMs) >= 0 ? Number(options.knowledgeRestartDelayMs) : 3000)
  // 引擎的 KNOWLEDGE_SERVICE_URL 已在启动时按这个端口写死。运行中重启若再换号，
  // 健康检查可能通过，但业务仍会访问旧端口；因此冲突必须如实失败，不能偷偷迁移。
  const result = await startKnowledgeService(info, { ...options, retryPortConflict: false })
    if (result.ok) {
        recordComponentError('knowledge-service', null)
        notifyComponentExit('knowledge-service', {
            event: 'self-heal-restarted',
            attempt,
            at: new Date().toISOString(),
        })
        return
    }
    recordComponentError('knowledge-service', componentErrorFromResult(result, '知识库检索服务重启失败'))
  const tail = String(result.stderrTail || '').trim().slice(-400)
  console.warn(
    `[knowledge] 重启失败（${attempt}/${KNOWLEDGE_SERVICE_MAX_RESTARTS}）：` +
      `${result.message || result.reason || 'unknown'}${tail ? `
${tail}` : ''}`,
  )
  // 端口被无关进程占着：重试只会重复探测同一个结果，还会把"端口被占"淹没在
  // 三次同样的告警里。如实留一条，等用户处理完再手动重启。
    if (result.reason === 'port-occupied') {
        const message = `知识库检索服务无法重启（端口被占用）：${result.message || 'port occupied'}`
        recordComponentError('knowledge-service', {code: 'port_occupied', message, at: new Date().toISOString()})
        notifyComponentExit('knowledge-service', {
            event: 'self-heal-gave-up',
            message,
            at: new Date().toISOString(),
        })
        return
    }
  await restartKnowledgeService(info, options, attempt + 1)
}

/** 知识库 worker 的有限自动重启：它的存活直接决定索引队列有没有消费者。 */
const KNOWLEDGE_WORKER_MAX_RESTARTS = 3
const KNOWLEDGE_WORKER_RESTART_DELAY_MS = 5000

function superviseKnowledgeWorker(launch, env, attempt = 0) {
  const record = state.knowledge
  if (!record) return
  let worker
  try {
    worker = spawnTracked(launch.command, ['-m', 'app.index_worker'], { cwd: launch.cwd, env })
  } catch (err) {
    record.worker = null
    record.workerError = (err && err.message) || 'worker spawn failed'
    return
  }
  record.worker = worker
  record.workerRestarts = attempt
  worker.child.once('exit', (code) => {
    // 停止流程 / 服务重建后不重启：只认"同一个 record 里、同一个 worker"的退出。
    if (worker.stopping || state.knowledge !== record || record.worker !== worker) return
    const tail = String(worker.stderrTail || '').trim()
    record.workerError = `worker exited (code ${code})${tail ? ': ' + tail.slice(-400) : ''}`
    record.worker = null
    if (attempt >= KNOWLEDGE_WORKER_MAX_RESTARTS) return
    setTimeout(() => {
      if (state.knowledge !== record || record.worker !== null) return
      superviseKnowledgeWorker(launch, env, attempt + 1)
    }, KNOWLEDGE_WORKER_RESTART_DELAY_MS)
  })
}

/** 停知识库服务与 worker。调用方通常在停引擎**之后**调它（引擎还在用时不能先断）。 */
async function stopKnowledgeService() {
  const record = state.knowledge
  if (!record) return false
  state.knowledge = null

  for (const proc of [record.worker, record.service]) {
    if (!proc) continue
    proc.stopping = true
    if (!proc.child || proc.exited) continue
    try {
      proc.child.kill('SIGTERM')
    } catch {
      /* 已消失 */
    }
    if (await waitExit(proc.child, 5000)) continue
    try {
      components.killProcessTree(proc.child)
    } catch {
      try {
        proc.child.kill('SIGKILL')
      } catch {
        /* 已消失 */
      }
    }
    await waitExit(proc.child, 3000)
  }
  return true
}

/**
 * 起 python-engine 并等它开始监听。
 *
 * 引擎是**强依赖**（与 PG、Redis 同级）：起不来就没有可用的本地模式。这里仍按
 * `{ok:false, reason}` 返回而不是直接抛，是为了让 `startLocalStack` 能在回滚前
 * 把失败原因（含 stderr 尾部）完整带进错误消息里，恢复对话框才有东西可显示。
 *
 * 端口冲突会**换号重试**（见 `PORT_ATTEMPTS`），理由与 `startGateway` 相同。
 */
async function startEngine(info, options = {}) {
  const launch = options.engine
  if (!launch || !launch.command) {
    return { ok: false, reason: 'no-launch', message: '未找到 python-engine 启动信息' }
  }

  const attempts = options.retryPortConflict === false ? 1 : PORT_ATTEMPTS
  const tried = []
  let last = null

  for (let index = 0; index < attempts; index += 1) {
    const port = index === 0 ? Number(options.port) : await components.pickFreePort()
    const result = await spawnEngineOnce(info, { ...options, port })
    if (result.ok) return result

    tried.push({ attempt: index + 1, port, reason: result.reason, message: result.message })
    last = result
    // 只有端口冲突值得换号；其它失败（缺依赖、配置错）换多少个端口都一样
    if (!DEFAULTS.isPortConflict(`${result.stderrTail || ''}\n${result.message || ''}`)) break
    await stopEngine()
  }

  return { ...last, attempts: tried }
}

/**
 * 引擎池规模：`CHIRON_ENGINE_POOL_SIZE`（默认 1，上限 4）。
 *
 * 多实例由**引擎自注册 + 网关发现**完成（engine:instance:*），启动器只负责多起进程；
 * 会话亲和/故障漂移在网关侧（WithSession 一致性哈希 + run 归属）。
 */
function enginePoolSize() {
  const n = Number.parseInt(String(process.env.CHIRON_ENGINE_POOL_SIZE || '1'), 10)
  if (!Number.isFinite(n)) return 1
  return Math.max(1, Math.min(4, n))
}

/** 起额外引擎（后台，不阻塞启动）。单个失败只记日志：primary 仍可用。 */
function startExtraEngines(info, options, ports) {
  if (!ports.length) return
  state.extraEngines = []
  for (const port of ports) {
    void spawnExtraEngine(info, options, port)
  }
}

async function spawnExtraEngine(info, options, port) {
  const idleSeconds = Math.max(
    60,
    Number.parseInt(String(process.env.CHIRON_ENGINE_IDLE_SECONDS || '1800'), 10) || 1800,
  )
  const record = await startEngine(info, {
    ...options,
    port,
    advertiseUrl: `http://127.0.0.1:${port}`,
    trackAsPrimary: false,
    retryPortConflict: false,
    env: {
      ...(options.env || {}),
      ENGINE_REPLICA: 'true',
      ENGINE_IDLE_SHUTDOWN_SECONDS: String(idleSeconds),
    },
  })
  if (!record.ok) {
    console.warn(`[engine-pool] 额外引擎 :${port} 启动失败（${record.reason || 'unknown'}）：${record.message || ''}`)
    return
  }
  state.extraEngines = [...(state.extraEngines || []), record]
  const child = record.child
  if (!child) return
  child.once('exit', code => {
    if (record.stopping || state.stopping) return
    if (code === IDLE_EXIT_CODE) {
      // 空闲缩容：从池里摘掉，不重拉；后续请求由网关一致性哈希落回存活实例。
      state.extraEngines = (state.extraEngines || []).filter(r => r !== record)
      return
    }
    if (!state.extraEngines) return
    // 与 primary 的自愈不同，这里不共享监督器退避预算：池实例是幂等副本，
    // 2s 后原端口重拉；反复失败只会在日志里刷，不影响主对话。
    setTimeout(() => {
      if (state.stopping || !state.extraEngines) return
      void spawnExtraEngine(info, options, port)
    }, 2000)
  })
}

async function stopExtraEngines() {
  const records = state.extraEngines || []
  state.extraEngines = []
  for (const record of records) {
    if (!record || !record.child || record.exited) continue
    record.stopping = true
    try {
      record.child.kill('SIGTERM')
    } catch {
      /* 已消失 */
    }
    await waitExit(record.child, 5000)
  }
}

/** 单次尝试：换号重试与最终判定由 `startEngine` 负责。 */
async function spawnEngineOnce(info, options = {}) {  const { spawn: spawnImpl } = runtime()
  const launch = options.engine
  const port = Number(options.port)
  const env = buildEngineEnv(info, { ...options, port })

  let child
  try {
    child = spawnImpl(launch.command, launch.args || ['-m', 'app.main'], {
      stdio: ['ignore', 'pipe', 'pipe'],
      cwd: launch.cwd || process.cwd(),
      windowsHide: true,
      env,
    })
  } catch (err) {
    return { ok: false, reason: 'spawn-failed', message: (err && err.message) || 'spawn 出错' }
  }

  const record = {
    child,
    port,
    address: `127.0.0.1:${port}`,
    baseUrl: `http://127.0.0.1:${port}`,
    stderrTail: '',
    stdoutTail: '',
    exited: false,
    exitCode: null,
    startedAt: new Date().toISOString(),
  }
  // 池里的额外实例不覆盖 primary record（stopEngine/状态上报都以它为准）。
  if (options.trackAsPrimary !== false) {
    state.engine = record
  }

  if (child.stdout) {
    child.stdout.on('data', chunk => {
      record.stdoutTail = tailOf(`${record.stdoutTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  if (child.stderr) {
    child.stderr.on('data', chunk => {
      record.stderrTail = tailOf(`${record.stderrTail}${chunk.toString('utf8')}`, 8192)
    })
  }
  child.once('error', err => {
    record.exited = true
    record.spawnError = (err && err.message) || String(err)
  })
  child.once('exit', code => {
    record.exited = true
    record.exitCode = code
  })

  const deadline = Date.now() + (options.timeoutMs || ENGINE_TIMEOUT_MS)
  while (Date.now() < deadline) {
    if (record.exited) {
      return {
        ok: false,
        reason: 'exited',
        message: `引擎启动后立即退出（退出码 ${record.exitCode}）`,
        stderrTail: record.stderrTail,
      }
    }
    if (await probeHttp(record.baseUrl, ENGINE_HEALTH_PATH)) {
      // 带上 record：就绪**之后**引擎自己挂掉是用户能直接感知的事故（聊天报服务不可用），
      // 调用方要能在进程退出那一刻拿到退出码，而不是等下一次请求失败再猜。
      // 带着 record 而不是 child 是为了让 `stopping` 标志可见 —— 主动关停不该报故障。
      return { ok: true, record, child, address: record.address, port, baseUrl: record.baseUrl }
    }
    await sleep(options.intervalMs || 500)
  }

  return {
    ok: false,
    reason: 'timeout',
    message: `引擎在 ${Math.round((options.timeoutMs || ENGINE_TIMEOUT_MS) / 1000)}s 内未开始监听`,
    stderrTail: record.stderrTail,
  }
}

/**
 * 挂上"引擎就绪之后自己退出"的通知。
 *
 * 为什么必须单独一条通道：网关对引擎是**按请求解析地址**、不探活也不熔断，所以引擎崩了
 * 之后网关还是 200/500 混着返回，聊天会变成"SSE 报服务暂时不可用、这一轮被标成 failed"。
 * 那些都是**症状**；原因只有子进程的退出码知道。没有这条通知，用户界面上永远不会出现
 * "引擎挂了"四个字，日志里也只有一堆代理 500。
 *
 * 只挂一次（`once`）且主动关停不通知：见 `stopEngine` 里的 `record.stopping`。
 */
function watchEngineExit(engineRecord, onExit) {
  const child = engineRecord && engineRecord.child
  if (!child || typeof onExit !== 'function') return
  child.once('exit', (code, signal) => {
    if (engineRecord.stopping) return
    onExit({
      code: code === null || code === undefined ? null : code,
      signal: signal || '',
      address: engineRecord.address || '',
      stderrTail: engineRecord.stderrTail || '',
      at: new Date().toISOString(),
    })
  })
}

/**
 * 在**原端口**上重建一个已崩溃的本地组件。
 *
 * 端口是硬的，不是偏好：网关起着的时候，引擎的 `GATEWAY_INTERNAL_URL` 已经按当时那个
 * 网关端口写死在环境里；引擎起着的时候，网关的 `PYTHON_ENGINE_ADDRESS` 也同理。任何一方
 * 换了端口，存活的那一方就会一直往失效地址上发请求 —— 表现为工具/媒体/设置静默失灵，
 * 比一次明确的启动失败难查得多（`startLocalStack` 里对 gateway-port-drift 的判断同一理由）。
 * 所以重启一律 `retryPortConflict: false`：宁可在原端口上失败并如实报告，也不偷换端口。
 */
async function restartProcess(role) {
  const ctx = state.restartCtx
  if (!ctx) return { ok: false, reason: 'no-context' }

  if (role === 'engine') {
    const result = await startEngine(ctx.info, {
      ...ctx.options,
      port: ctx.enginePort,
      gatewayPort: ctx.gatewayPort,
      knowledgeServicePort: ctx.knowledgeServicePort,
        mcpBrokerPort: ctx.mcpBrokerPort,
      retryPortConflict: false,
    })
    if (!result.ok) {
      return { ok: false, reason: result.reason || 'engine-failed', message: result.message }
    }
    // 重建之后必须**两个**监听都重挂：`once` 监听已随旧 child 一起消失，而重启后的
    // 进程还会再崩 —— 只重启一次而不盯下一次，等于把"能自愈"降级成"能自愈一次"。
    // 两条各司其职：watchEngineExit 通知用户，watchEngineRestart 负责再修一次。
    if (ctx.onEngineExit) watchEngineExit(result.record, ctx.onEngineExit)
    watchEngineRestart(result.record, state.supervisor)
    return { ok: true, address: result.address, port: result.port }
  }

  if (role === 'gateway') {
    try {
      const result = await startGateway(ctx.info, {
        ...ctx.options,
        port: ctx.gatewayPort,
        pythonEngineAddress: ctx.engineAddress,
        retryPortConflict: false,
      })
      // 同上：网关重启后也要重新盯住下一次崩溃。
      watchGatewayExit(result.record, state.supervisor)
      return { ok: true, baseUrl: result.baseUrl, port: result.port }
    } catch (err) {
      return {
        ok: false,
        reason: err && err.reason ? err.reason : 'gateway-failed',
        message: (err && err.message) || String(err),
      }
    }
  }

  // 知识库检索服务（pageindex-service）：可选组件，用户可以在健康面板里单独重启它。
  // 它不参与崩溃自愈（起不来只降级知识库检索，不该触发整栈重启循环），
  // 所以这里只重建进程本身。
  if (role === 'knowledge') {
    const port = Number(ctx.knowledgeServicePort)
    if (!isValidPort(port)) {
      return {
        ok: false,
        reason: 'no-endpoint',
        message: '启动时未预留知识库服务端口，请重启本地后端',
      }
    }
    await stopKnowledgeService()
    const result = await startKnowledgeService(ctx.info, {
      ...ctx.options,
      port,
      retryPortConflict: false,
    })
    if (!result.ok) {
      return {
        ok: false,
        reason: result.reason || 'knowledge-failed',
        message: `${result.message || '知识库服务重启失败'}（保持引擎 endpoint :${port}，未切换端口）`,
      }
    }
    // 正常路径上端口不会变；显式回写守住后续重启契约。
    ctx.knowledgeServicePort = result.port
    return { ok: true, port: result.port, baseUrl: result.baseUrl, reused: Boolean(result.reused) }
  }

  return { ok: false, reason: 'not-supervised' }
}

/** 挂上"引擎运行中崩溃"的自愈监听。
 *
 *  与 `watchEngineExit`（用户通知）并存：两者职责不同 —— 一个告诉用户出了事，一个负责
 *  把事修好。用一个 `once('exit')` 各挂一次，`EventEmitter` 允许多个监听器。
 */
function watchEngineRestart(engineRecord, supervisor) {
  const child = engineRecord && engineRecord.child
  if (!child || !supervisor) return
  child.once('exit', (code, signal) => {
    // `stopping` 由 `stopEngine` 在发信号**之前**立起：主动关停不是崩溃，
    // 拿去重启会让用户退出应用后仍留下一个后台引擎。
    if (engineRecord.stopping) return
    supervisor.handleExit('engine', {
      code: code === null || code === undefined ? null : code,
      signal: signal || '',
      stderrTail: engineRecord.stderrTail || '',
      at: new Date().toISOString(),
    })
  })
}

/** 挂上"运行中崩溃"的监听：非预期退出才交给监督器，主动关停由各 stop 里的 stopping 挡住。 */
function watchGatewayExit(gatewayRecord, supervisor) {
  const child = gatewayRecord && gatewayRecord.child
  if (!child) return
  child.once('exit', (code, signal) => {
    if (gatewayRecord.stopping) return
    supervisor.handleExit('gateway', {
      code: code === null || code === undefined ? null : code,
      signal: signal || '',
      at: new Date().toISOString(),
    })
  })
}

/**
 * 崩溃日志发现：把 Python 侧写下的现场文件交给上层。
 *
 * 引擎自己落两份文件（见 `python-engine/app/crash_forensics.py`）：
 *   - `engine-crash-<ts>.log`：Python 层异常的结构化报告（退出类型/活跃 run/最近事件）；
 *   - `engine-faulthandler.log`：`faulthandler` 的原生崩溃 dump（栈溢出、段错误），
 *     也就是 Electron 只看到「退出码 1073807364」时**唯一**可能有栈的地方。
 * 两份都取最新且非空的那一个：硬崩只有 faulthandler 有内容，软崩只有 ts 文件有内容。
 */
const ENGINE_CRASH_LOG_PATTERN = /^engine-crash-.*\.log$/
const ENGINE_FAULTHANDLER_LOG = 'engine-faulthandler.log'
/** 只读文件尾部：崩溃报告可能带长 traceback，没必要整份读进内存 */
const CRASH_LOG_TAIL_BYTES = 16 * 1024

/**
 * `faulthandler` dump 的特征串。
 *
 * 这个文件**每次启动都会存在**（写入一行 boot 头），所以"文件在"不等于"崩过"：
 * 只认真的 dump（`Fatal Python error` / Windows 的 `Windows fatal exception`）。
 * 少了这道过滤，任何一次"引擎被外力杀掉"都会把一行 boot 头当成"最后一行错误"报给用户。
 */
const FAULTHANDLER_FATAL_MARKERS = [
  'Fatal Python error',
  'Windows fatal exception',
  'Current thread 0x',
]

/** 报告尾标记对排障没有信息量，取"最后一行错误"时跳过它 */
const CRASH_REPORT_END_MARK = '=== end ==='

function readLastNonEmptyLine(file) {
  let fd = null
  try {
    const size = fs.statSync(file).size
    const start = Math.max(0, size - CRASH_LOG_TAIL_BYTES)
    fd = fs.openSync(file, 'r')
    const buf = Buffer.alloc(size - start)
    fs.readSync(fd, buf, 0, buf.length, start)
    const lines = buf
      .toString('utf8')
      .split(/\r?\n/)
      .map(line => line.trim())
      .filter(Boolean)
    for (let i = lines.length - 1; i >= 0; i -= 1) {
      if (lines[i] !== CRASH_REPORT_END_MARK) return lines[i].slice(0, 300)
    }
    return ''
  } catch {
    return ''
  } finally {
    if (fd !== null) {
      try {
        fs.closeSync(fd)
      } catch {
        /* 关闭失败不影响已读到的内容 */
      }
    }
  }
}

/** `faulthandler.log` 里是否真有 dump（而不只是启动时写的那行 boot 头）。 */
function hasFaulthandlerDump(file) {
  let text = ''
  try {
    const size = fs.statSync(file).size
    const start = Math.max(0, size - CRASH_LOG_TAIL_BYTES)
    const fd = fs.openSync(file, 'r')
    try {
      const buf = Buffer.alloc(size - start)
      fs.readSync(fd, buf, 0, buf.length, start)
      text = buf.toString('utf8')
    } finally {
      fs.closeSync(fd)
    }
  } catch {
    return false
  }
  return FAULTHANDLER_FATAL_MARKERS.some(marker => text.includes(marker))
}

/**
 * 在 `logDir` 里找最近的崩溃日志。
 *
 * @returns {{path: string, lastLine: string, at: string, size: number}|null}
 *   目录不存在、没有候选、候选全是空文件时返回 null（"没有证据"与"证据是空"必须分开）。
 */
function engineCrashLogInfo(logDir) {
  const dir = String(logDir || '').trim()
  if (!dir) return null
  let entries = []
  try {
    entries = fs.readdirSync(dir, { withFileTypes: true })
  } catch {
    return null
  }
  let best = null
  for (const entry of entries) {
    if (!entry.isFile()) continue
    const isFaulthandler = entry.name === ENGINE_FAULTHANDLER_LOG
    if (!isFaulthandler && !ENGINE_CRASH_LOG_PATTERN.test(entry.name)) continue
    const full = path.join(dir, entry.name)
    let stat
    try {
      stat = fs.statSync(full)
    } catch {
      continue
    }
    if (!stat.size) continue
    // boot 头不是证据（见 FAULTHANDLER_FATAL_MARKERS 的说明）
    if (isFaulthandler && !hasFaulthandlerDump(full)) continue
    if (!best || stat.mtimeMs >= best.mtimeMs) {
      best = { path: full, size: stat.size, mtimeMs: stat.mtimeMs }
    }
  }
  if (!best) return null
  return {
    path: best.path,
    lastLine: readLastNonEmptyLine(best.path),
    at: new Date(best.mtimeMs).toISOString(),
    size: best.size,
  }
}

/** 引擎日志目录：与 `buildEngineEnv` 下发的 `LOG_DIR` 同一来源（测试可注入 env 覆盖）。 */
function engineLogDir() {
  const ctx = state.restartCtx
  if (!ctx) return ''
  const envLog = ctx.options && ctx.options.env && ctx.options.env.LOG_DIR
  if (envLog) return String(envLog)
  const paths = localDataPaths(ctx.options ? ctx.options.dataDir : '')
  return paths.LOG_DIR || ''
}

/**
 * 装上崩溃自愈。
 *
 * 为什么必须有：网关与引擎都是长驻进程，而此前任何一方在运行中退出都**没有任何恢复**
 * —— 引擎挂了只弹一次"引擎已停止"，网关挂了连提示都没有。用户开着窗口过夜、中途一次
 * OOM 或一次未捕获异常，第二天回来看到的是一个只有外壳的界面，而且不会自己好。
 *
 * 反过来也不能无限重启：反复崩说明环境坏了，无限重建只会烧 CPU 并让用户永远等不到结论。
 * 所以走 `supervisor.cjs` 的预算 + 退避 + 放弃通知（放弃才是可接受的终局）。
 */
function installSupervisor(options = {}) {
  if (state.supervisor) return state.supervisor

  const onGiveUp = options.onSupervisorGiveUp
  // 退避/预算可注入：打包态用默认值，用例里把退避压到 0 才能在一次测试里跑完
  // "崩溃 → 重启 → 再崩 → 放弃" 的整条链，而不是真的等 1+2+4 秒。
  const overrides = options.supervisorOptions || {}
  const sup = createSupervisor({
    restart: role => restartProcess(role),
    onGiveUp: (role, info) => {
      // 放弃时必须让用户知道：这是"再也起不来了"，不是一次会自动好的抖动。
      // 引擎崩溃还要把取证文件一起交上去：`info.stderrTail` 只覆盖"进程输出"，
      // 而真机上引擎往往一个字节都没来得及写（退出码 1073807364 就是这种）。
      const crashLog = role === 'engine' ? engineCrashLogInfo(engineLogDir()) : null
      if (crashLog) {
        log(`engine crash log: ${crashLog.path} | last: ${crashLog.lastLine || '(empty)'}`)
      }
      if (typeof onGiveUp === 'function') onGiveUp(role, crashLog ? { ...info, crashLog } : info)
      log(`supervisor gave up on ${role}`)
    },
    log: msg => log(msg),
    ...overrides,
  })
  state.supervisor = sup
  return sup
}

/** 停引擎。引擎是单进程（uvicorn 不分叉），SIGTERM 足够；超时再收树。 */
async function stopEngine() {
  const record = state.engine
  if (!record) return false
  // 必须先于 `child.kill` 立标志：`watchEngineExit` 靠它区分"我们让它退的"和"它自己崩的"。
  // 晚一步（哪怕只晚到 kill 之后一行）就会先收到 exit 事件，用户在正常退出应用时
  // 看到一条引擎崩溃告警。
  record.stopping = true
  state.engine = null
  if (!record.child || record.exited) return true
  const child = record.child
  try {
    child.kill('SIGTERM')
  } catch {
    /* 已消失 */
  }
  if (await waitExit(child, 8000)) return true
  try {
    components.killProcessTree(child)
  } catch {
    try {
      child.kill('SIGKILL')
    } catch {
      /* 已消失 */
    }
  }
  await waitExit(child, 5000)
  return true
}

/**
 * 一次性起本地整条链：引导器 → 引擎 → 网关。
 *
 * 失败时**回滚已启动的部分**：引导器起来了但引擎/网关失败，必须把已启动的进程
 * （连同 PG/Redis）一起停掉，否则下次启动会撞上残留 postmaster。
 *
 * 三者都是**强依赖**：PG、Redis、python-engine 缺任何一个都不算本地模式可用。
 * 引擎的失败原因会被完整带进抛出的错误里，恢复对话框才有东西可显示。
 */
/**
 * 本地栈降级启动：引导器/数据栈起不来时，仍然把网关以最小降级服务拉起来。
 *
 * 网关提供静态前端、`/healthz`、`/ready` 原因与 loopback 组件管理（见
 * internal/api/degraded_handler.go）；前端路由守卫据此跳到「启动中心」。
 */
async function startDegradedLocalStack(options = {}, cause = {}) {
    const requestedPort = isValidPort(options.port) ? Number(options.port) : 0
    const port = requestedPort || (await components.pickFreePort())
    const reason = String(cause.message || cause.reason || 'local stack failed to start').trim()
    try {
        const result = await startGateway(
            {pgDsn: '', redisAddr: ''},
            {
                ...options,
                port,
                degraded: true,
                degradedReason: reason,
                pythonEngineAddress: '',
            },
        )
        state.degraded = {
            reason: String(cause.reason || 'stack-unavailable'),
            message: reason,
            port: Number(result.port) || port,
            baseUrl: result.baseUrl || '',
        }
        log(`网关以降级模式运行：${state.degraded.baseUrl}（${reason}）`)
        return {
            baseUrl: state.degraded.baseUrl,
            port: state.degraded.port,
            ready: result.ready || {postgres: 'down', redis: 'unknown', degraded: true},
            launcher: null,
            engine: {ok: false, address: '', port: 0},
            degraded: true,
            reason: 'degraded',
            message: reason,
        }
    } catch (err) {
        const error = new Error(
            `本地数据栈启动失败（${reason}），最小降级服务也未能启动：${(err && err.message) || err}`,
        )
        error.reason = 'degraded-unavailable'
        error.degradedCause = cause
        error.gatewayFailure = err
        throw error
    }
}

async function startLocalStack(options = {}) {
  const dataDir = String(options.dataDir || '')
  state.stopping = false
    // 组件控制面持久化的用户意图（stopped/absent 的组件不在启动时拉起）。
    const desired =
        options.componentDesired && typeof options.componentDesired === 'object' ? options.componentDesired : {}
    const componentDisabled = id => desired[id] === 'stopped' || desired[id] === 'absent'
    const componentEnv = options.componentEnv && typeof options.componentEnv === 'object' ? options.componentEnv : {}

  // **接管已有实例**：同一用户、同一 dataDir 下若已有一套健康栈在跑，就直接复用它。
  // 这条路径覆盖 Electron 单实例锁管不到的情况：手动起的 CLI 引导器、上次被强杀后
  // 仍活着的网关。判活不只看状态文件——那个文件在进程被强杀时来不及删，所以还要
  // 实际打一次 /ready，确认 PG 与 Redis 都 up 才算数（见 runtime-state.cjs）。
  // H54：本次启动的实例身份。既有状态文件里也有一个 —— 探测时逐项比对，
  // 只有"同一个实例"才允许接管（见 runtime-state.probeExistingStack）。
  const instanceId = runtimeState.newInstanceId()
  const dataDirKey = dataDirKeyOf(dataDir)

  if (dataDir && options.reuseExisting !== false) {
    const existing = runtimeState.readRuntimeState(dataDir)
    const probe = await runtimeState.probeExistingStack(existing, { fetch: options.fetch })
    if (probe.alive) {
      // 记下来，但**不拥有**这些进程：stopLocalStack 不该去停别人拉起的栈
      state.attached = { dataDir, baseUrl: probe.baseUrl, port: probe.port }
      return {
        baseUrl: probe.baseUrl,
        port: probe.port,
        ready: { postgres: 'up', redis: 'up' },
        reused: true,
        launcher: existing.launcher || null,
        engine: existing.engine || { ok: true },
      }
    }
  }

    let launcherResult
    try {
        launcherResult = await startLauncher(options)
    } catch (launchErr) {
        // 数据栈（PG/Redis）起不来时不再直接失败：默认改起最小降级网关。
        // 这样应用仍能打开「启动中心」看到原因、重试，并使用组件管理（loopback）。
        if (options.degradedOnFailure === false) throw launchErr
        const cause = {
            reason: (launchErr && launchErr.reason) || 'launcher-failed',
            message: (launchErr && launchErr.message) || String(launchErr || 'launcher failed'),
        }
        log(`本地数据栈启动失败，改以最小降级服务启动网关：${cause.message}`)
        return await startDegradedLocalStack(options, cause)
    }
  try {
    // Xerj 必须在引擎之前：引擎启动时就会尝试连接内置插件（`xerj mcp` 连 9200），
    // 晚起只会让首次连接失败且不会自动重试。失败不阻断整栈。
      const xerjResult = componentDisabled('xerj')
          ? {ok: false, reason: 'disabled'}
          : await startXerj({...options, dataDir})
      if (xerjResult.ok || xerjResult.reason === 'disabled') {
          recordComponentError('xerj', null)
      } else {
          recordComponentError('xerj', componentErrorFromResult(xerjResult, 'Xerj 未启动'))
      log(`Xerj 未启动（${xerjResult.reason}）：编码检索降级，其余功能不受影响`)
    }
    // 引擎先于网关：网关启动时会读 PYTHON_ENGINE_ADDRESS 建客户端，地址得在它起来前就定好。
    // 没有引擎启动信息时不必挑端口（挑端口会真的 listen 一次）。
    const enginePort = options.engine ? options.enginePort || (await components.pickFreePort()) : 0
    // 引擎池：额外实例由引擎自注册到 Redis，网关发现后按会话一致性哈希分流。
    const extraEnginePorts = []
    if (options.engine) {
      for (let i = 1; i < enginePoolSize(); i += 1) {
        extraEnginePorts.push(await components.pickFreePort())
      }
    }
    // 反方向同理，而且更硬：引擎回调网关用的 `GATEWAY_INTERNAL_URL` 只能在 spawn 时给全，
    // 所以网关端口必须在这里就定下来，不能等 `startGateway` 自己去挑。
    const gatewayPort = isValidPort(options.port) ? Number(options.port) : await components.pickFreePort()
    // 知识库检索服务必须先于引擎：`KNOWLEDGE_SERVICE_URL` 只能在 spawn 时给全，
    // 而引擎起来之后改不了（与 GATEWAY_INTERNAL_URL 同理）。它只是**可选组件**，
    // 起不来不阻断整栈，但仍预留本次选定的端口给引擎；后续同端口恢复时无需改 endpoint。
    const knowledgePort = options.knowledge
      ? options.knowledgePort || (await components.pickFreePort())
      : 0
      const knowledgeResult = !options.knowledge
          ? {ok: false, reason: 'not-installed'}
          : componentDisabled('knowledge-service')
              ? {ok: false, reason: 'disabled'}
              : await startKnowledgeService(launcherResult.info, {
                  ...options,
                  port: knowledgePort,
                  env: {...(options.env || {}), ...(componentEnv['knowledge-service'] || {})},
                  // 检索服务回查模型配置要用（见 buildKnowledgeServiceEnv 的说明）：
                  // 这一刻网关还没起，但地址已经定了（gatewayPort 在下面 startGateway 用同一值）。
                  gatewayPort,
              })
    // 初次启动允许换号，但换号后的端口（或最后一次尝试的端口）从此就是稳定契约。
    // 即使可选组件启动失败，也把已选端口预置给引擎，避免"后来重启成功却仍连空地址"。
    const knowledgeServicePort = knowledgeResult.ok
      ? knowledgeResult.port
      : (isValidPort(knowledgeResult.port) ? knowledgeResult.port : knowledgePort)
      if (
          knowledgeResult.ok ||
          knowledgeResult.reason === 'disabled' ||
          knowledgeResult.reason === 'not-installed'
      ) {
          recordComponentError('knowledge-service', null)
      } else {
          recordComponentError(
              'knowledge-service',
              componentErrorFromResult(knowledgeResult, '知识库检索服务未启动'),
          )
      }
    if (!knowledgeResult.ok) {
      // 可选组件：不阻断本地栈，但**必须留痕** —— 否则"索引一直中"只能靠猜。
      // stderr 尾部是区分"依赖没装好 / 端口冲突 / 导入就崩"的唯一证据。
      const tail = String(knowledgeResult.stderrTail || '').trim().slice(-600)
      console.warn(
        `[knowledge] 检索服务未启动（${knowledgeResult.reason || 'unknown'}）：` +
          `${knowledgeResult.message || ''}${tail ? `
${tail}` : ''}`,
      )
    }
      // MCP Broker（危险 MCP server 的连接/凭据代理）：独立端口、可选组件，必须在引擎
      // 之前启动，端口经 MCP_BROKER_URL 注入引擎环境。失败只降级，不阻断整栈。
      let mcpBrokerPort = Number(options.mcpBrokerPort) || 0
      const mcpBrokerLaunchable = Boolean(
          options.engine &&
          options.engine.cwd &&
          fs.existsSync(path.join(String(options.engine.cwd), 'mcp_broker.py')),
      )
      if (options.mcpBroker === false) {
          mcpBrokerPort = 0
      } else if (!mcpBrokerPort && mcpBrokerLaunchable) {
          mcpBrokerPort = await components.pickFreePort()
      }
      if (mcpBrokerPort && mcpBrokerLaunchable && !componentDisabled('mcp-broker')) {
          const mcpResult = await startMcpBroker(launcherResult.info, {
              ...options,
              port: mcpBrokerPort,
              enginePort,
              env: {...(options.env || {}), ...(componentEnv['mcp-broker'] || {})},
          })
          if (mcpResult.ok) {
              recordComponentError('mcp-broker', null)
          } else {
              recordComponentError('mcp-broker', componentErrorFromResult(mcpResult, 'MCP Broker 未启动'))
              const tail = String(mcpResult.stderrTail || mcpResult.message || '').trim().slice(-400)
              log(
                  `MCP Broker 未启动（${mcpResult.reason || 'unknown'}）：${tail ? tail : '无输出'}；` +
                  'MCP 能力会降级，其余功能不受影响',
              )
          }
      }

    const engineResult = await startEngine(launcherResult.info, {
      ...options,
      port: enginePort,
      gatewayPort,
      knowledgeServicePort,
        mcpBrokerPort,
    })
    if (!engineResult.ok) {
      // 强依赖：没有引擎就没有可用的本地模式（聊天/知识库/记忆全在引擎侧）
      //
      // stderr 尾部必须拼进消息：引擎起不来时**唯一**能区分"缺依赖"（ModuleNotFoundError，
      // 该重装引擎环境）与"配置错"（该改 env）的证据就在里面。丢掉它等于让用户和
      // 反馈渠道一起面对一句"引擎未能启动"。
      const err = new Error(
        `python-engine 未能启动（${engineResult.reason || 'unknown'}）：${engineResult.message || '原因未知'}` +
          withStderr(engineResult.stderrTail),
      )
      err.reason = engineResult.reason || 'engine-failed'
      err.engineFailure = engineResult
      state.engineFailure = engineResult
      throw err
    }
    state.engineFailure = null

    // 崩溃自愈的现场：重启必须能在**原端口**上重建，所以把这次启动的全部入参留下来。
    // 不留在闭包里是因为重启发生在很久之后（甚至另一轮 event loop），那时启动栈已经退出了。
    state.restartCtx = {
      info: launcherResult.info,
      options,
      enginePort,
      gatewayPort,
      knowledgeServicePort,
        mcpBrokerPort,
        dataDir,
        xerjPort: Number(xerjResult && xerjResult.port) || Number(options.xerjPort) || 9200,
        componentEnv,
      engineAddress: engineResult.address,
      onEngineExit: options.onEngineExit,
    }
    const supervisor = installSupervisor(options)

    // 就绪之后才挂这个监听：启动阶段的退出由上面的失败分支负责，两处都通知会把
    // 一次故障说成两次。
    watchEngineExit(engineResult.record, options.onEngineExit)
    // 引擎起好了 ⇒ 稳定期开始。退避预算靠这个时间点判断"是启动即崩还是偶发崩溃"。
    supervisor.markAlive('engine')
    watchEngineRestart(engineResult.record, supervisor)

    const gatewayResult = await startGateway(launcherResult.info, {
      ...options,
      port: gatewayPort,
      pythonEngineAddress: engineResult.address,
      // H54：网关把这些原样回显在 /ready 上，外壳据此确认"这是我的栈"。
      instanceId,
      instanceProtocol: runtimeState.INSTANCE_PROTOCOL,
      dataDirKey,
    })

    // 网关也挂自愈：它崩了比引擎崩了更彻底 —— 界面所有 API 一起失效，而此前
    // 连一条提示都没有（引擎至少还有 onEngineExit）。
    watchGatewayExit(gatewayResult.record, supervisor)
    supervisor.markAlive('gateway')

    // 网关换了端口 ⇒ 引擎环境里那个 URL 就指向别处了，而引擎已经起来了、改不了。
    // 这里不"将就用"：半残状态表现为工具/媒体/系统设置静默失灵，比一次明确的启动失败难查得多。
    if (Number(gatewayResult.port) !== gatewayPort) {
      const err = new Error(
        `网关没能落在预定端口 ${gatewayPort}（实际 ${gatewayResult.port}）：` +
          `引擎已按前者配置 GATEWAY_INTERNAL_URL，换号会让它回调到不存在的地址`,
      )
      err.reason = 'gateway-port-drift'
      throw err
    }

    // 记录本次运行占用的端口，供下一个实例接管（见 runtime-state.cjs）。
    // 不写 DSN：里面有密码，接管方只要有端口就能重建。
    // 额外引擎后台拉起：不阻塞首窗；单实例失败只影响并发容量，不影响可用性。
    startExtraEngines(launcherResult.info, {
      ...options,
      gatewayPort,
      knowledgeServicePort,
        mcpBrokerPort,
    }, extraEnginePorts)
    if (dataDir) {
      runtimeState.writeRuntimeState(dataDir, {
        // H54：身份必须写进状态文件，否则下次启动无法证明"这端口上的栈是我的"。
        instanceId,
        instanceProtocol: runtimeState.INSTANCE_PROTOCOL,
        dataDirKey,
        gatewayPort: gatewayResult.port,
        enginePort: engineResult.port,
        enginePorts: [engineResult.port, ...extraEnginePorts],
        pgPort: launcherResult.info && launcherResult.info.pgPort,
        redisPort: launcherResult.info && launcherResult.info.redisPort,
        pgBackend: launcherResult.info && launcherResult.info.pgBackend,
        redisBackend: launcherResult.info && launcherResult.info.redisBackend,
        launcher: {
          pgPort: launcherResult.info && launcherResult.info.pgPort,
          redisPort: launcherResult.info && launcherResult.info.redisPort,
          pgBackend: launcherResult.info && launcherResult.info.pgBackend,
          redisBackend: launcherResult.info && launcherResult.info.redisBackend,
        },
        engine: { ok: true, address: engineResult.address, port: engineResult.port },
      })
    }
    state.ownedDataDir = dataDir

    return {
      baseUrl: gatewayResult.baseUrl,
      port: gatewayResult.port,
      ready: gatewayResult.ready,
      // 非空表示"网关起着但 schema 漂移"：前端会据此跳到 /schema-mismatch。
      // 这里**不抛**：抛出去只会变成"本地后端未就绪"的通用错误页，用户看不到
      // expected/actual 与修复命令，等于把可诊断的失败又变回白屏。
      schemaMismatch: gatewayResult.schemaMismatch || null,
      launcher: launcherResult.info,
      engine: { ok: true, address: engineResult.address, port: engineResult.port },
    }
  } catch (err) {
      // 回滚顺序与启动相反：先可选组件与引擎，再引导器（连同 PG/Redis）。
      // 可选组件的清理不能抛错盖住原始异常（那会把真因换成一句清理失败）。
      await stopMcpBroker().catch(() => false)
      await stopXerj().catch(() => false)
      await stopKnowledgeService().catch(() => false)
    await stopEngine()
    await stopLauncher()
    throw err
  }
}

// ── Xerj 只读检索节点 ──────────────────────────────────────────────────────
//
// 它是编码模式的**检索增强**，不是主链前提：起不来只降级（插件页显示不可用），
// 绝不能阻断引擎/网关。端口固定沿用 xerj.toml 的 9200（ES-compat），与
// python-engine 的 `xerj_mcp_url` 默认值一致。

function resourcePlatformKey() {
  if (process.platform === 'win32') return 'win32-x64'
  if (process.platform === 'darwin') return process.arch === 'arm64' ? 'darwin-arm64' : 'darwin-x64'
  return 'linux-x64'
}

function resolveXerjExe(options = {}) {
  const resources = resolveResourcesDir(options)
  if (!resources) return ''
  const exe = process.platform === 'win32' ? 'xerj.exe' : 'xerj'
  const bundled = path.join(resources, 'xerj', resourcePlatformKey(), exe)
  return fs.existsSync(bundled) ? bundled : ''
}

function resolveXerjConfig(options = {}) {
  const resources = resolveResourcesDir(options)
  if (resources) {
    const bundled = path.join(resources, 'xerj.toml')
    if (fs.existsSync(bundled)) return bundled
  }
  const dev = path.resolve(__dirname, '..', '..', 'xerj.toml')
  return fs.existsSync(dev) ? dev : ''
}

function waitForTcp(port, host, timeoutMs, shouldAbort) {
  return new Promise(resolve => {
    const deadline = Date.now() + timeoutMs
    const attempt = () => {
        if (typeof shouldAbort === 'function' && shouldAbort()) {
            resolve(false)
            return
        }
      const socket = net.connect({ port, host })
      const finish = ok => {
        socket.removeAllListeners()
        socket.destroy()
        if (ok) resolve(true)
        else if (Date.now() >= deadline) resolve(false)
        else setTimeout(attempt, 250)
      }
      socket.once('connect', () => finish(true))
      socket.once('error', () => finish(false))
      socket.setTimeout(1000, () => finish(false))
    }
    attempt()
  })
}

async function startXerj(options = {}) {
  if (options.xerj === false) return { ok: false, reason: 'disabled' }
  const exe = resolveXerjExe(options)
  if (!exe) return { ok: false, reason: 'not-installed' }
  const dataDir = path.join(String(options.dataDir || ''), 'xerj')
  try {
    fs.mkdirSync(dataDir, { recursive: true })
  } catch (err) {
    return { ok: false, reason: 'data-dir', message: err && err.message }
  }
    // 端口可由调用方覆盖：单测用空闲端口隔离本机可能正在运行的 xerj 节点，
    // 否则 9200 已被真实节点监听时，假子进程刚退出也会被误判为就绪。
    const port =
        Number.isInteger(options.xerjPort) && options.xerjPort > 0 ? options.xerjPort : 9200
  const args = ['--insecure', '--bind', '127.0.0.1', '--data-dir', dataDir]
  const config = resolveXerjConfig(options)
  if (config) args.push('--config', config)
  let child
  try {
      child = runtime().spawn(exe, args, {
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
      env: { ...process.env },
    })
  } catch (err) {
    return { ok: false, reason: 'spawn-failed', message: (err && err.message) || 'spawn 出错' }
  }
    const record = {child, exe, args, dataDir, port, stopping: false, stdoutTail: '', stderrTail: '', exited: false}
  const append = (key, chunk) => {
    record[key] = (record[key] + chunk.toString()).slice(-4000)
  }
  if (child.stdout) child.stdout.on('data', chunk => append('stdoutTail', chunk))
  if (child.stderr) child.stderr.on('data', chunk => append('stderrTail', chunk))
  child.once('error', err => {
    record.exited = true
    record.error = err && err.message
  })
  child.once('exit', code => {
    record.exited = true
    record.exitCode = code
      if (!record.stopping) {
          notifyComponentExit('xerj', {
              exitCode: code === null || code === undefined ? null : code,
              stderrTail: tailOf(String(record.stderrTail || ''), 600),
              at: new Date().toISOString(),
          })
      }
  })
  state.xerj = record
    // 进程已退出（如 data-dir 格式版本高于当前二进制支持的上限）就别空等 8 秒；
    // 失败时把 stderr 尾部写进 main.log，否则只剩一句“8s 内未监听”无法定位。
    const up = await waitForTcp(port, '127.0.0.1', 8000, () => record.exited)
  if (!up) {
      const tail = String(record.stderrTail || record.stdoutTail || '')
          .replace(/\s+/g, ' ')
          .trim()
          .slice(-600)
      const why = record.exited
          ? `进程已退出（${record.error || `code=${record.exitCode ?? '?'}`}）`
          : `8s 内未监听 ${port}`
      const message = `Xerj 未就绪：${why}（${exe}）${tail ? `：${tail}` : ''}；编码检索会降级；插件页会显示不可用`
      log(message)
      return {
          ok: false,
          reason: 'not-listening',
          port,
          up: false,
          pid: child.pid,
          message,
          stderrTail: record.stderrTail,
      }
  }
    log(`Xerj 已就绪：http://127.0.0.1:${port}`)
    return {ok: true, port, up: true, pid: child.pid}
}

async function stopXerj() {
  const record = state.xerj
  state.xerj = null
  if (!record || !record.child || record.exited) return false
    // 主动停止不是崩溃：立起 stopping 让退出监听/组件控制器不要当异常去自愈。
    record.stopping = true
    try {
        record.child.kill()
    } catch {
        return false
    }
    return true
}

// ── 可选组件管理（控制面 / 状态机由 component-control.cjs 负责）────────────────
//
// 这里只做**执行**：启动/停止/重启 knowledge-service、xerj、mcp-broker，并给出
// 可读的运行快照。进程生命周期仍归 local-stack（端口预留、env 注入、退出通知），
// 避免 controller 与栈各拿一份端口/进程真相。

/** 组件非预期退出时通知主进程组件控制器；未注册时什么都不做。 */
function notifyComponentExit(id, info) {
    const handler = state.componentExitHandler
    if (typeof handler !== 'function') return
    try {
        handler(String(id), info || {})
    } catch {
        /* 回调异常不能影响进程监督 */
    }
}

/** 注册/清除组件退出回调（controller 创建时注册；_resetState 清空）。 */
function setComponentExitHandler(handler) {
    state.componentExitHandler = typeof handler === 'function' ? handler : null
}

/** 记录/清除组件最近一次启动失败（快照里作为 lastError 暴露）。 */
function recordComponentError(id, error) {
    if (!state.componentErrors || typeof state.componentErrors !== 'object') state.componentErrors = {}
    if (error) state.componentErrors[String(id)] = error
    else delete state.componentErrors[String(id)]
}

/** 把 local-stack 的启动失败结果规整成统一的 lastError 形状。 */
function componentErrorFromResult(result, fallbackMessage) {
    const reason = String((result && result.reason) || 'start_failed')
    const codeMap = {
        'not-listening': 'start_timeout',
        'port-occupied': 'port_occupied',
        timeout: 'start_timeout',
        'spawn-failed': 'spawn_failed',
        'not-installed': 'not_installed',
        'no-engine': 'missing_runtime',
        'env-failed': 'config_invalid',
    }
    return {
        code: codeMap[reason] || reason,
        message: String((result && result.message) || fallbackMessage || reason),
        stderrTail: tailOf(String((result && result.stderrTail) || ''), 600),
        at: new Date().toISOString(),
    }
}

/** 给已 spawn 的进程挂非预期退出通知（主动 stop 已经立了 stopping 标记）。 */
function attachManagedExit(id, record) {
    if (!record || !record.child) return
    record.child.once('exit', code => {
        if (record.stopping) return
        notifyComponentExit(id, {
            exitCode: code === null || code === undefined ? null : code,
            stderrTail: tailOf(String(record.stderrTail || ''), 600),
            at: new Date().toISOString(),
        })
    })
}

/**
 * 组件运行快照（供控制面读取，不抛）。
 * 只返回事实：是否安装/运行、端口、pid、最后一个可读的运行错误。
 */
function managedComponentSnapshot(id) {
    const key = String(id || '')
    const ctx = state.restartCtx
    if (key === 'knowledge-service') {
        const rec = state.knowledge
        const svc = rec && rec.service
        const running = Boolean(rec && rec.ready && (rec.adopted ? true : svc && !svc.exited))
        const installed = Boolean(ctx && ctx.options && ctx.options.knowledge)
        const port = rec && Number(rec.port) ? Number(rec.port) : Number(ctx && ctx.knowledgeServicePort) || 0
        let lastError = (state.componentErrors && state.componentErrors[key]) || null
        if (!lastError && !running && rec && rec.workerError) {
            lastError = {code: 'worker_failed', message: String(rec.workerError)}
        }
        const pid = svc && svc.child ? svc.child.pid : null
        return {
            id: key,
            running,
            installed,
            port,
            pid,
            baseUrl: rec && rec.baseUrl ? rec.baseUrl : '',
            adopted: Boolean(rec && rec.adopted),
            lastError,
        }
    }
    if (key === 'xerj') {
        const rec = state.xerj
        const running = Boolean(rec && !rec.exited)
        const installed = Boolean(resolveXerjExe(ctx ? ctx.options : {}))
        const port = rec && rec.port ? Number(rec.port) : Number(ctx && ctx.xerjPort) || 9200
        let lastError = (state.componentErrors && state.componentErrors[key]) || null
        if (!lastError && rec && rec.exited && !rec.stopping) {
            lastError = {
                code: 'exited',
                message: `进程已退出（${rec.error || `code=${rec.exitCode ?? '?'}`}）`,
                stderrTail: tailOf(String(rec.stderrTail || ''), 600),
            }
        }
        const pid = rec && rec.child ? rec.child.pid : null
        return {
            id: key,
            running,
            installed,
            port,
            pid,
            baseUrl: running ? `http://${DEFAULTS.DEFAULT_HOST}:${port}` : '',
            lastError,
        }
    }
    if (key === 'mcp-broker') {
        const rec = state.mcpBroker
        const running = Boolean(rec && !rec.exited)
        const engineDir =
            ctx && ctx.options && ctx.options.engine && ctx.options.engine.cwd ? String(ctx.options.engine.cwd) : ''
        const installed = Boolean(engineDir && fs.existsSync(path.join(engineDir, 'mcp_broker.py')))
        const port = rec && rec.port ? Number(rec.port) : Number(ctx && ctx.mcpBrokerPort) || 0
        let lastError = (state.componentErrors && state.componentErrors[key]) || null
        if (!lastError && rec && rec.exited && !rec.stopping) {
            lastError = {
                code: 'exited',
                message: `进程已退出（${rec.error || `code=${rec.exitCode ?? '?'}`}）`,
                stderrTail: tailOf(String(rec.stderrTail || ''), 600),
            }
        }
        const pid = rec && rec.child ? rec.child.pid : null
        return {
            id: key,
            running,
            installed,
            port,
            pid,
            baseUrl: running ? `http://${DEFAULTS.DEFAULT_HOST}:${port}` : '',
            lastError,
        }
    }
    return null
}

/** MCP Broker 子进程环境：复用引擎环境（DSN/Redis/密钥/数据目录），只加监听与 PYTHONPATH。 */
function buildMcpBrokerEnv(info, options = {}) {
    const port = Number(options.port)
    const enginePort = Number(options.enginePort) || 1
    const env = buildEngineEnv(info, {...options, port: enginePort})
    env.MCP_BROKER_HOST = DEFAULTS.DEFAULT_HOST
    env.MCP_BROKER_PORT = String(port)
    const engineDir = options.engine && options.engine.cwd ? String(options.engine.cwd) : ''
    if (engineDir) {
        env.PYTHONPATH = env.PYTHONPATH ? `${engineDir}${path.delimiter}${env.PYTHONPATH}` : engineDir
    }
    return env
}

const MCP_BROKER_TIMEOUT_MS = 8000

/** 起 MCP Broker（独立端口）；失败返回 ok:false，不阻断本地栈。 */
async function startMcpBroker(info, options = {}) {
    const launch = options.engine
    if (!launch || !launch.command || !launch.cwd) {
        return {ok: false, reason: 'no-engine', message: '缺少引擎解释器/目录，无法启动 MCP Broker'}
    }
    const port = Number(options.port)
    if (!isValidPort(port)) {
        return {ok: false, reason: 'invalid-port', message: `MCP Broker 端口无效：${options.port}`}
    }
    const script = path.join(String(launch.cwd), 'mcp_broker.py')
    if (!fs.existsSync(script)) {
        return {ok: false, reason: 'not-installed', message: `未找到 mcp_broker.py：${script}`}
    }
    let env
    try {
        env = buildMcpBrokerEnv(info, {...options, port})
    } catch (err) {
        return {
            ok: false,
            reason: 'env-failed',
            message: `构建 MCP Broker 环境失败：${err && err.message ? err.message : err}`,
        }
    }
    let child
    try {
        child = runtime().spawn(launch.command, [script], {
            stdio: ['ignore', 'pipe', 'pipe'],
            cwd: String(launch.cwd),
            windowsHide: true,
            env,
        })
    } catch (err) {
        return {ok: false, reason: 'spawn-failed', message: (err && err.message) || 'spawn 出错'}
    }
    const record = {
        child,
        port,
        baseUrl: `http://${DEFAULTS.DEFAULT_HOST}:${port}`,
        stdoutTail: '',
        stderrTail: '',
        exited: false,
        stopping: false,
        startedAt: new Date().toISOString(),
    }
    const append = (key, chunk) => {
        record[key] = tailOf(`${record[key]}${chunk.toString('utf8')}`, 8192)
    }
    if (child.stdout) child.stdout.on('data', chunk => append('stdoutTail', chunk))
    if (child.stderr) child.stderr.on('data', chunk => append('stderrTail', chunk))
    child.once('error', err => {
        record.exited = true
        record.error = (err && err.message) || String(err)
    })
    child.once('exit', code => {
        record.exited = true
        record.exitCode = code
        if (!record.stopping) {
            notifyComponentExit('mcp-broker', {
                exitCode: code === null || code === undefined ? null : code,
                stderrTail: tailOf(String(record.stderrTail || ''), 600),
                at: new Date().toISOString(),
            })
        }
    })
    state.mcpBroker = record
    const up = await waitForTcp(
        port,
        DEFAULTS.DEFAULT_HOST,
        Number(options.timeoutMs) || MCP_BROKER_TIMEOUT_MS,
        () => record.exited,
    )
    if (!up) {
        const tail = String(record.stderrTail || record.stdoutTail || '')
            .replace(/\s+/g, ' ')
            .trim()
            .slice(-600)
        const why = record.exited
            ? `进程已退出（${record.error || `code=${record.exitCode ?? '?'}`}）`
            : `${MCP_BROKER_TIMEOUT_MS}ms 内未监听 ${port}`
        return {
            ok: false,
            reason: record.exited ? 'exited' : 'not-listening',
            port,
            pid: child.pid,
            message: `MCP Broker 未就绪：${why}${tail ? `：${tail}` : ''}`,
            stderrTail: record.stderrTail,
        }
    }
    log(`MCP Broker 已就绪：${record.baseUrl}`)
    return {ok: true, port, baseUrl: record.baseUrl, pid: child.pid}
}

async function stopMcpBroker() {
    const record = state.mcpBroker
    state.mcpBroker = null
    if (!record || !record.child || record.exited) return false
    // 主动停止不是崩溃：立起 stopping 让退出监听/组件控制器不要当异常去自愈。
    record.stopping = true
  try {
    record.child.kill()
  } catch {
    return false
  }
  return true
}

/** 启动一个受管可选组件（供组件管理控制面调用）。 */
async function startManagedComponent(id, opts = {}) {
    const key = String(id || '')
    const ctx = state.restartCtx
    if (!ctx) {
        return {ok: false, reason: 'no-context', message: '本地栈尚未就绪，请稍后重试'}
    }
    const existing = managedComponentSnapshot(key)
    if (existing && existing.running) return {ok: true, alreadyRunning: true, ...existing}
    const extraEnv = opts.env && typeof opts.env === 'object' ? opts.env : {}
    const mergedEnv = {...(ctx.options.env || {}), ...((ctx.componentEnv || {})[key] || {}), ...extraEnv}
    if (key === 'knowledge-service') {
        const port = Number(ctx.knowledgeServicePort) || (await components.pickFreePort())
        ctx.knowledgeServicePort = port
        const result = await startKnowledgeService(ctx.info, {
            ...ctx.options,
            env: mergedEnv,
            port,
            gatewayPort: ctx.gatewayPort,
            retryPortConflict: false,
        })
        if (result && result.ok) {
            recordComponentError(key, null)
            log(`知识库检索服务已启动（:${result.port || port}）`)
        } else {
            recordComponentError(key, componentErrorFromResult(result, '知识库检索服务启动失败'))
        }
        return result
    }
    if (key === 'xerj') {
        const port = Number(ctx.xerjPort) || 9200
        const result = await startXerj({...ctx.options, dataDir: ctx.dataDir, xerjPort: port})
        if (result && result.ok) {
            ctx.xerjPort = Number(result.port) || port
            recordComponentError(key, null)
            log(`Xerj 已启动（:${ctx.xerjPort}）`)
        } else {
            recordComponentError(key, componentErrorFromResult(result, 'Xerj 启动失败'))
        }
        return result
    }
    if (key === 'mcp-broker') {
        const port = Number(ctx.mcpBrokerPort) || (await components.pickFreePort())
        ctx.mcpBrokerPort = port
        const result = await startMcpBroker(ctx.info, {
            ...ctx.options,
            env: mergedEnv,
            port,
            enginePort: ctx.enginePort,
        })
        if (result && result.ok) recordComponentError(key, null)
        else recordComponentError(key, componentErrorFromResult(result, 'MCP Broker 启动失败'))
        return result
    }
    return {ok: false, reason: 'unknown-component', message: `未知组件：${id}`}
}

/** 停止一个受管可选组件（主动停止不会触发退出自愈）。 */
async function stopManagedComponent(id) {
    const key = String(id || '')
    if (key === 'knowledge-service') {
        const stopped = await stopKnowledgeService()
        recordComponentError(key, null)
        return {ok: true, stopped: Boolean(stopped)}
    }
    if (key === 'xerj') {
        const stopped = await stopXerj()
        recordComponentError(key, null)
        return {ok: true, stopped: Boolean(stopped)}
    }
    if (key === 'mcp-broker') {
        const stopped = await stopMcpBroker()
        recordComponentError(key, null)
        return {ok: true, stopped: Boolean(stopped)}
    }
    return {ok: false, reason: 'unknown-component', message: `未知组件：${id}`}
}

/** 同端口重启一个受管可选组件（先停后起；端口不变，调用方地址不漂移）。 */
async function restartManagedComponent(id, opts = {}) {
    const stopped = await stopManagedComponent(id)
    if (!stopped.ok) return stopped
    const delay = Number.isFinite(Number(opts.restartDelayMs)) ? Number(opts.restartDelayMs) : 300
    if (delay > 0) await sleep(delay)
    return startManagedComponent(id, opts)
}

async function stopLocalStack() {
  // 接管来的栈不属于本进程：停掉会让那个正在用它实例崩掉。
  // 这里只放松手，并把状态文件留着——还在跑的实例仍然需要它。
  if (state.attached) {
    state.attached = null
    return { gatewayStopped: false, engineStopped: false, launcherStopped: false, detached: true }
  }

  // **先拆自愈**：否则下面逐个 kill 子进程时会被监督器当成崩溃，一边关一边重启。
  if (state.supervisor) {
    state.supervisor.stop()
    state.supervisor = null
  }
  state.restartCtx = null
    state.degraded = null
  state.stopping = true
  await stopExtraEngines()

  // 与启动相反：先网关，再引擎（它还在用知识库服务），最后数据栈
  const gatewayStopped = await stopGateway()
  const engineStopped = await stopEngine()
    const mcpBrokerStopped = await stopMcpBroker()
  const knowledgeStopped = await stopKnowledgeService()
  await stopXerj()
  const launcherStopped = await stopLauncher()
  // 自己拉起的栈已经停了，状态文件必须删掉：留着会让下一个实例去连一堆死端口，
  // 白白多等一轮探测超时。
  if (state.ownedDataDir) {
    runtimeState.clearRuntimeState(state.ownedDataDir)
    state.ownedDataDir = ''
  }
    return {gatewayStopped, engineStopped, mcpBrokerStopped, knowledgeStopped, launcherStopped}
}

function getStackState() {
  return {
    launcher: state.launcher
      ? { pid: state.launcher.child && state.launcher.child.pid, info: state.launcher.info }
      : null,
    engine: state.engine
      ? {
          pid: state.engine.child && state.engine.child.pid,
          port: state.engine.port,
          address: state.engine.address,
        }
      : null,
    engineFailure: state.engineFailure || null,
      degraded: state.degraded || null,
    gateway: state.gateway
      ? { pid: state.gateway.child && state.gateway.child.pid, port: state.gateway.port, baseUrl: state.gateway.baseUrl }
      : null,
    // `adopted:true` = 复用了上一轮残留的 pageindex（不是本实例拉起的）：
    // 健康面板/日志据此解释"为什么没看到它的 pid"。
    knowledge: state.knowledge
      ? {
          pid: state.knowledge.service && state.knowledge.service.child ? state.knowledge.service.child.pid : null,
          port: state.knowledge.port,
          baseUrl: state.knowledge.baseUrl,
          adopted: Boolean(state.knowledge.adopted),
        }
      : null,
      mcpBroker: state.mcpBroker
          ? {
              pid: state.mcpBroker.child && state.mcpBroker.child.pid,
              port: state.mcpBroker.port,
              baseUrl: state.mcpBroker.baseUrl,
          }
          : null,
  }
}

module.exports = {
  LAUNCHER_READY_EVENT,
  LAUNCHER_ERROR_EVENT,
  GATEWAY_HEALTH_PATH,
  GATEWAY_READY_PATH,
  GATEWAY_SCHEMA_PATH,
  probeSchemaMismatchInfo,
  ENGINE_HEALTH_PATH,
  KNOWLEDGE_SERVICE_HEALTH_PATH,
  KNOWLEDGE_SERVICE_TIMEOUT_MS,
  KNOWLEDGE_SERVICE_IDENTITY,
  KNOWLEDGE_SERVICE_SCHEMA,
  /** 复用/占用判定：`/healthz` 身份评估与端口探测（导出给回归用例） */
  evaluateKnowledgeHealth,
  probeKnowledgeEndpoint,
  LAUNCHER_TIMEOUT_MS,
  LAUNCHER_EXIT_GRACE_MS,
  GATEWAY_TIMEOUT_MS,
  ENGINE_TIMEOUT_MS,
  APP_SECRET_MIN_LENGTH,
  SECRET_DOMAIN_JWT,
  SECRET_DOMAIN_INTERNAL,
  deriveSubsecret,
  LOCAL_BOOTSTRAP_ENV,
  DISABLE_REGISTRATION_ENV,
  /** 随包资产根 / 前端产物目录：壳层与 spawn 环境共用同一实现 */
  resolveResourcesDir,
  resolveWebRoot,
  parseLauncherLine,
  buildGatewayEnv,
    probeDegradedInfo,
    startDegradedLocalStack,
  buildEngineEnv,
  startLauncher,
  stopLauncher,
  startEngine,
  stopEngine,
    /** xerj 只读检索节点：启动失败时返回 ok:false + 真实原因（stderr 尾部） */
    startXerj,
    stopXerj,
    /** MCP Broker：独立进程（危险 MCP server 的连接/凭据代理） */
    startMcpBroker,
    stopMcpBroker,
    buildMcpBrokerEnv,
    /** 可选组件控制面（component-control.cjs 用）：退出回调、快照与启停 */
    setComponentExitHandler,
    managedComponentSnapshot,
    startManagedComponent,
    stopManagedComponent,
    restartManagedComponent,
  /** 知识库检索服务（pageindex-service）：可选组件，失败不阻断本地栈 */
  startKnowledgeService,
  stopKnowledgeService,
  buildKnowledgeServiceEnv,
  startGateway,
  stopGateway,
  startLocalStack,
  stopLocalStack,
  getStackState,
  /**
   * 单个子进程的重建入口（'engine' | 'gateway' | 'knowledge'）。
   *
   * 健康面板的「重启」按钮走这里：它复用崩溃自愈同一条路径（同端口重建、
   * 重挂 exit 监听），所以手动重启与自动恢复的行为不会各说一套。
   */
  restartProcess,
  /**
   * 最近的引擎崩溃取证文件（路径 + 最后一行错误）。
   *
   * 导出给主进程与用例：真机上"引擎无声退出"时，用户手里唯一能贴出来的证据就是它。
   */
  engineCrashLogInfo,
  _setDeps,
  _setLog,
  _resetDeps,
  _resetState,
}
