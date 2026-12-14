/**
 * Chiron Desktop — 配置持久化
 *
 * 存放在 Electron 的 userData 目录（Windows: %APPDATA%/Chiron，
 * macOS: ~/Library/Application Support/Chiron，Linux: ~/.config/Chiron），
 * 不放仓库、不进安装包。
 *
 * 双模式（local / cloud）的设备级设置只在这里落盘：`config.json` 是唯一真相，
 * 渲染进程的 localStorage 只是镜像（见 docs/desktop-local/contracts.md）。
 *
 * 纯 Node 环境（electron/tests 下的单测）没有 Electron 运行时：
 * 那里 `require('electron')` 返回的是二进制路径（甚至直接抛错），所以本文件
 * 对 app 做了容错，并允许用 `CHIRON_DESKTOP_USER_DATA` 指定配置目录。
 */
const fs = require('node:fs')
const path = require('node:path')
const apiUrlPolicy = require('./api-url-policy.cjs')
// 快捷键的出厂值住在 global-shortcut.cjs（那个模块负责 accelerator 的语法），
// 两边各写一份的话，改默认键位时只会改到一边。
const { DEFAULT_BINDING, normalizeBinding } = require('./global-shortcut.cjs')

let electronApp = null
try {
  const electron = require('electron')
  if (electron && typeof electron === 'object' && electron.app) electronApp = electron.app
} catch {
  /* 非 Electron 进程（单测 / 脚本）：走 CHIRON_DESKTOP_USER_DATA */
}

/**
 * 运行模式：本地模式（随包内置后端）与远程模式（连接指定 Chiron 服务）。
 *
 * 远程模式下桌面端只负责界面：不启动 PG/Redis/引擎，所有请求打 `apiUrl`；
 * 身份走账号密码或 API Key（见登录页）。模式与地址都持久化在 config.json。
 */
const MODES = ['local', 'cloud']
const MODE_LABELS = { local: '本地模式', cloud: '云端模式' }
/** 新装默认（也是唯一）模式 */
const NEW_INSTALL_MODE = 'local'

const DEFAULT_DEVICE_SETTINGS = {
  mode: NEW_INSTALL_MODE,
  apiUrl: '',
  /**
   * 是否允许明文（非回环 http）服务地址，且允许向它发送凭据。
   *
   * 默认 false：保存时安全策略会拒绝明文非回环地址。只有用户在连接设置页
   * **显式勾选**「允许不安全连接」才写 true —— 这是自建内网环境的逃生口，不是默认值。
   */
  allowInsecure: false,
  local: { dataDir: '', lastStartedAt: '' },
  ui: { locale: 'zh-CN', theme: 'system' },
  migration: { legacyCloudDetected: false, modeChosenAt: '' },
  /** 跨重启、只用一次：切进云端模式后，进主界面之前必须先确认服务地址 */
  setup: { pendingApiUrl: false },
  /**
   * 可配置的全局快捷键。
   *
   * `quickAsk` 是「快速提问」的 accelerator。空串是**合法且有意义**的取值：
   * 用户主动关掉了这个快捷键（`disabled`），不能被当成"没配过"再回落到默认值
   * —— 那样用户关一次、重启一次，它自己又回来了。
   */
  shortcuts: { quickAsk: DEFAULT_BINDING },
}

/** 只认字符串：配置文件是用户可手改的，任何字段都可能是 null / 数字 / 对象 */
function asString(value) {
  return typeof value === 'string' ? value : ''
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value)
}

/** 服务地址的合法性：只接受 http(s)，去掉末尾斜杠；拒绝空串以外的怪东西 */
function normalizeApiUrl(raw) {
  const trimmed = String(raw || '').trim().replace(/\/+$/, '')
  if (!trimmed) return ''
  let parsed
  try {
    parsed = new URL(trimmed)
  } catch {
    throw new Error('地址格式不正确，需要形如 http://127.0.0.1:8080')
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new Error('只支持 http:// 或 https://')
  }
  return trimmed
}

/** 模式校验：写盘前必须过这一关，避免把拼错的模式写进 config.json */
function normalizeMode(raw) {
  const mode = String(raw ?? '').trim().toLowerCase()
  if (!MODES.includes(mode)) {
    throw new Error(`运行模式只能是 ${MODES.join(' / ')}，收到 ${JSON.stringify(raw)}`)
  }
  return mode
}

function userDataDir() {
  const override = String(process.env.CHIRON_DESKTOP_USER_DATA || '').trim()
  if (override) return override
  if (!electronApp || typeof electronApp.getPath !== 'function') {
    throw new Error('Electron app 不可用，且未设置 CHIRON_DESKTOP_USER_DATA')
  }
  return electronApp.getPath('userData')
}

function configPath() {
  return path.join(userDataDir(), 'config.json')
}

/**
 * 读磁盘：区分「文件不存在」（全新安装）与「存在但没写 mode」（老配置待迁移）。
 * 契约 §1 的迁移提示只针对后者，混为一谈会让新装也弹一次迁移框。
 */
function readConfigFile() {
  try {
    const text = fs.readFileSync(configPath(), 'utf8')
    return { exists: true, data: JSON.parse(text) }
  } catch (err) {
    if (err && err.code === 'ENOENT') return { exists: false, data: {} }
    // 文件存在但 JSON 坏了：仍按「已存在配置」处理，宁可多问一次也不静默覆盖用户的选择
    if (err instanceof SyntaxError || (err && err.name === 'SyntaxError')) return { exists: true, data: {} }
    // 权限等其它错误：当成读不到，退回默认（配置目录不可写时后续写盘会报错）
    return { exists: false, data: {} }
  }
}

function readConfig() {
  return readConfigFile().data
}

function writeConfig(data) {
  const file = configPath()
  fs.mkdirSync(path.dirname(file), { recursive: true })
  fs.writeFileSync(file, JSON.stringify(data, null, 2), 'utf8')
}

/**
 * 把磁盘上的任意形状收敛成契约 §1 的 DeviceSettings。
 *
 * 额外返回三个**派生字段**（不落盘，供主进程判断流程用）：
 *   needsMigration  磁盘上还没有 mode 但**已有配置文件**（老配置），需要弹一次迁移提示
 *   needsModeChoice 用户还没选过模式（**含全新安装**），启动时必须询问
 *   modeChosen      用户是否显式选过模式
 *
 * 为什么把 needsModeChoice 与 needsMigration 分开：全新安装时 `configExists=false`，
 * 旧定义 `configExists && !modeChosen` 会得出 false —— 于是首启**一声不响**地按
 * 默认值起步，用户从未做过选择。契约要求「首启让用户选本地或云服务、确认后再继续」，
 * 因此"要不要问"只取决于 `modeChosen`；而"是不是老配置迁移"才需要 configExists。
 */
function shapeDeviceSettings(raw, options = {}) {
  const configExists = options.configExists !== false
  const src = isPlainObject(raw) ? raw : {}
  const declaredMode = MODES.includes(src.mode) ? src.mode : ''
  const apiUrl = asString(src.apiUrl)
  const local = isPlainObject(src.local) ? src.local : {}
  const ui = isPlainObject(src.ui) ? src.ui : {}
  const migration = isPlainObject(src.migration) ? src.migration : {}
  const setup = isPlainObject(src.setup) ? src.setup : {}
  const shortcuts = isPlainObject(src.shortcuts) ? src.shortcuts : {}

  const modeChosen = Boolean(declaredMode)
  const needsMigration = configExists && !modeChosen
  // 全新安装也属于"用户还没选过"，所以只看 modeChosen，不看 configExists。
  const needsModeChoice = !modeChosen
  // 契约 §1：「老用户已有 apiUrl 且无 mode」才提示迁移；这里把这个判断固化成一处理
  const legacyCloudDetected =
    Boolean(migration.legacyCloudDetected) || (needsMigration && Boolean(apiUrl))

  return {
    // 没选过模式时先给新装默认值：主进程会先用迁移 dialog 让用户确认
    mode: declaredMode || NEW_INSTALL_MODE,
    apiUrl,
    allowInsecure: src.allowInsecure === true,
    local: {
      dataDir: asString(local.dataDir),
      lastStartedAt: asString(local.lastStartedAt),
    },
    ui: {
      locale: asString(ui.locale) || DEFAULT_DEVICE_SETTINGS.ui.locale,
      theme: asString(ui.theme) || DEFAULT_DEVICE_SETTINGS.ui.theme,
    },
    migration: {
      legacyCloudDetected,
      modeChosenAt: asString(migration.modeChosenAt),
    },
    setup: { pendingApiUrl: Boolean(setup.pendingApiUrl) },
    shortcuts: { quickAsk: asString(shortcuts.quickAsk) },
    needsMigration,
    needsModeChoice,
    modeChosen,
  }
}

function readDeviceSettings() {
  const { exists, data } = readConfigFile()
  return shapeDeviceSettings(data, { configExists: exists })
}

/** 逐层合并：patch 里没出现的键保留原值（undefined 视为没出现） */
function mergeDeep(base, patch) {
  const out = { ...(isPlainObject(base) ? base : {}) }
  for (const [key, value] of Object.entries(isPlainObject(patch) ? patch : {})) {
    if (value === undefined) continue
    if (isPlainObject(value)) out[key] = mergeDeep(out[key], value)
    else out[key] = value
  }
  return out
}

/** 只保留契约里的已知字段，且逐个校验类型；不认识的键一律丢弃 */
function sanitizePatch(patch) {
  const src = isPlainObject(patch) ? patch : {}
  const out = {}
  if (src.mode !== undefined) out.mode = normalizeMode(src.mode)
  if (src.apiUrl !== undefined) out.apiUrl = normalizeApiUrl(src.apiUrl)
  if (src.allowInsecure !== undefined) out.allowInsecure = src.allowInsecure === true
  if (src.local !== undefined) {
    const local = isPlainObject(src.local) ? src.local : {}
    out.local = {}
    for (const key of ['dataDir', 'lastStartedAt']) {
      if (local[key] !== undefined) out.local[key] = asString(local[key])
    }
  }
  if (src.ui !== undefined) {
    const ui = isPlainObject(src.ui) ? src.ui : {}
    out.ui = {}
    for (const key of ['locale', 'theme']) {
      if (ui[key] !== undefined) out.ui[key] = asString(ui[key])
    }
  }
  if (src.migration !== undefined) {
    const migration = isPlainObject(src.migration) ? src.migration : {}
    out.migration = {}
    if (migration.legacyCloudDetected !== undefined) {
      out.migration.legacyCloudDetected = Boolean(migration.legacyCloudDetected)
    }
    if (migration.modeChosenAt !== undefined) {
      out.migration.modeChosenAt = asString(migration.modeChosenAt)
    }
  }
  if (src.setup !== undefined) {
    const setup = isPlainObject(src.setup) ? src.setup : {}
    out.setup = {}
    if (setup.pendingApiUrl !== undefined) out.setup.pendingApiUrl = Boolean(setup.pendingApiUrl)
  }
  if (src.shortcuts !== undefined) {
    const shortcuts = isPlainObject(src.shortcuts) ? src.shortcuts : {}
    out.shortcuts = {}
    if (shortcuts.quickAsk !== undefined) {
      // 只认语法合法的 accelerator；不合法就整项丢弃（保留盘上的旧值），
      // 而不是把一份注册不上的字符串写进去 —— 那会让下次启动静默失去快捷键。
      const verdict = normalizeBinding(shortcuts.quickAsk)
      if (verdict.ok) out.shortcuts.quickAsk = verdict.binding
    }
  }
  return out
}

/** 落盘形状：契约 §1 的五个顶层键，派生字段不写 */
function toDiskShape(settings) {
  const local = isPlainObject(settings.local) ? settings.local : {}
  const ui = isPlainObject(settings.ui) ? settings.ui : {}
  const migration = isPlainObject(settings.migration) ? settings.migration : {}
  const setup = isPlainObject(settings.setup) ? settings.setup : {}
  const shortcuts = isPlainObject(settings.shortcuts) ? settings.shortcuts : {}
  return {
    mode: normalizeMode(settings.mode),
    apiUrl: asString(settings.apiUrl),
    allowInsecure: settings.allowInsecure === true,
    local: { dataDir: asString(local.dataDir), lastStartedAt: asString(local.lastStartedAt) },
    ui: {
      locale: asString(ui.locale) || DEFAULT_DEVICE_SETTINGS.ui.locale,
      theme: asString(ui.theme) || DEFAULT_DEVICE_SETTINGS.ui.theme,
    },
    migration: {
      legacyCloudDetected: Boolean(migration.legacyCloudDetected),
      modeChosenAt: asString(migration.modeChosenAt),
    },
    setup: { pendingApiUrl: Boolean(setup.pendingApiUrl) },
    shortcuts: { quickAsk: asString(shortcuts.quickAsk) },
  }
}

const KNOWN_KEYS = [
  'mode',
  'apiUrl',
  'allowInsecure',
  'local',
  'ui',
  'migration',
  'setup',
  'shortcuts',
  'needsMigration',
  'modeChosen',
]

/**
 * 保存设备设置（局部更新）。
 * 未知顶层键（将来别的模块往 config.json 里加的）原样保留，避免互相踩踏。
 */
function saveDeviceSettings(patch = {}) {
  const { data } = readConfigFile()
  const current = shapeDeviceSettings(data, { configExists: true })
  const cleaned = sanitizePatch(patch)
  const next = mergeDeep(current, cleaned)
  const disk = {}
  for (const [key, value] of Object.entries(isPlainObject(data) ? data : {})) {
    if (!KNOWN_KEYS.includes(key)) disk[key] = value
  }
  const shape = toDiskShape(next)
  // 用户还没选过模式、这次也没写模式：不要把「新装默认值」固化进磁盘。
  // 固化会悄悄清掉 needsMigration，让老配置的迁移提示再也不会出现。
  if (!next.modeChosen && cleaned.mode === undefined) delete shape.mode
  Object.assign(disk, shape)
  writeConfig(disk)
  return shapeDeviceSettings(disk, { configExists: true })
}

/**
 * 写入模式选择。只动 mode 与 migration：apiUrl 等既有设置必须原样保留
 * （契约 §1：切模式不能丢掉用户填过的云端地址）。
 */
function saveMode(mode) {
  const nextMode = normalizeMode(mode)
  const settings = saveDeviceSettings({
    mode: nextMode,
    migration: { legacyCloudDetected: false, modeChosenAt: new Date().toISOString() },
  })
  return settings.mode
}

/**
 * 撤销模式选择：删掉 mode 字段，回到「老配置待迁移」状态。
 * 只给模式切换失败时的回滚用 —— 正常流程不该把用户的选择清掉。
 */
function clearMode() {
  const { data } = readConfigFile()
  const disk = { ...(isPlainObject(data) ? data : {}) }
  delete disk.mode
  const migration = isPlainObject(disk.migration) ? { ...disk.migration } : {}
  migration.modeChosenAt = ''
  disk.migration = migration
  writeConfig(disk)
  return readDeviceSettings()
}

/**
 * 模式解析：环境变量优先（开发与排障用），否则取设备设置。
 *
 * 取值域已收窄到 `local`：老配置文件里残留的 `mode: "cloud"` 会在读取时被
 * `readDeviceSettings` 归一为本地（见 normalizeMode 的调用点），
 * 而不是让应用在一个已废除的模式下启动。
 */
function resolveMode(settings = readDeviceSettings()) {
  // 环境变量优先（开发/排障）；否则以设备设置为准。
  // 老配置里残留的未知值由 normalizeMode 拒绝，这里回落到 local。
  const fromEnv = String(process.env.CHIRON_DESKTOP_MODE || '').trim().toLowerCase()
  if (MODES.includes(fromEnv)) return fromEnv
  try {
    return normalizeMode(settings.mode)
  } catch {
    return NEW_INSTALL_MODE
  }
}

/**
 * 交给**渲染进程**的设备设置快照（`desktop:get-device-settings`）。
 *
 * 与 `readDeviceSettings()` 的唯一差别：`mode` 换成**运行模式**（`resolveMode`）。
 *
 * 为什么必须分成两个函数 —— 这里踩过一条完整的故障链：
 *   · `resolveMode()` 恒返回 `local`（云端模式已废除），进程确实按本地跑；
 *   · 但 `readDeviceSettings()` 会把磁盘上残留的 `mode: "cloud"` **原样**返回；
 *   · 渲染层 `loadSettings()` 拿它覆盖运行模式，于是前端以为自己在云端：
 *     「退出登录」走云端分支真实登出、清掉会话，然后按云端的 401 处理跳回首页；
 *   · 而云端登录页早已随模式删除 —— 用户被永久留在首页，只剩一句
 *     「登录已过期，请重新登录」，无任何可点的登录入口（用户实测报告）。
 *
 * 所以「应用以什么模式跑」只能有一个出口：`resolveMode`。设置快照是给界面看的，
 * 不能让一个已废除的历史值把运行模式顶掉。磁盘上的 `mode` 仍按原样保留
 * （`saveMode` / 迁移 / 回滚要靠它走完），只有**过 IPC 这一份**做收敛。
 */
function readRuntimeDeviceSettings() {
  const settings = readDeviceSettings()
  return { ...settings, mode: resolveMode(settings) }
}

/**
 * 服务地址的来源优先级：环境变量 > 配置文件 > 空（触发首次配置页）。
 * 只有云端模式才用云端地址；本地模式的 baseUrl 由本地后端启动回调给出
 * （main.cjs 注入给渲染进程），这里返回空串表示「不要连远程服务」。
 */
function resolveApiUrl(settings = readDeviceSettings()) {
  if (resolveMode(settings) !== 'cloud') return ''
  const fromEnv = String(process.env.CHIRON_API_URL || '').trim()
  try {
    if (fromEnv) return normalizeApiUrl(fromEnv)
    return normalizeApiUrl(settings.apiUrl)
  } catch {
    return ''
  }
}

function saveApiUrl(raw, options = {}) {
  // H50：保存时校验传输安全 —— 非 loopback 的明文地址默认拒绝。
  // 只在"连接建立前"校验是不够的：配置一旦落盘，后续每次启动都会用它发 token。
  const verdict = apiUrlPolicy.classifyApiUrl(raw, {
    allowInsecure: options.allowInsecure === true,
  })
  if (!verdict.ok) {
    const err = new Error(verdict.message || verdict.reason)
    err.reason = verdict.reason
    throw err
  }
  // 勾选状态一起落盘：下次启动建窗时要把它注入渲染进程（凭据策略用），
  // 否则用户这次能保存、重启后又变成"明文地址但不带 token"，表现为登录后立刻 401。
  return saveDeviceSettings({
    apiUrl: verdict.url,
    allowInsecure: options.allowInsecure === true,
  }).apiUrl
}

/**
 * 标记「切进云端模式后还没确认过服务地址」。
 *
 * 传 false 是"这一局用不到它"（切回本地模式时顺手清掉），不是"用户已经确认过了"。
 *
 * 为什么要有这个标记，而不是继续用"地址非空就算已配置"：切模式的契约是保留 apiUrl
 * （见 saveMode），于是上一个时代留下的地址 —— 已经关掉的自托管端口、写错的域名 ——
 * 会被当成"已配置"直接进主界面，而配置页只在地址为空时出现。用户在主界面里既登不了
 * 录（后端不可达）也没有改地址的入口（设置页在登录之后），等于把自己锁在门外。
 */
function markApiUrlPending(pending = true) {
  return saveDeviceSettings({ setup: { pendingApiUrl: Boolean(pending) } }).setup.pendingApiUrl
}

/**
 * 读取并立即清掉标记（建窗时消费，一次启动只用得上一次）。
 *
 * 只在真为 true 时写盘：否则每次正常启动都要重写一遍 config.json，
 * 把"这台机器从没切过模式"的文件时间戳也搅浑了。
 */
function consumeApiUrlPending() {
  if (!readDeviceSettings().setup.pendingApiUrl) return false
  saveDeviceSettings({ setup: { pendingApiUrl: false } })
  return true
}

/** 连通性探测：打后端的 /health（它只回存活，不查依赖，适合做客户端握手） */
async function probe(apiUrl) {
  const base = normalizeApiUrl(apiUrl)
  if (!base) throw new Error('请先填写服务地址')
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), 5000)
  try {
    const res = await fetch(`${base}/health`, { signal: controller.signal })
    if (!res.ok) throw new Error(`服务返回 ${res.status}`)
    return true
  } catch (err) {
    if (err.name === 'AbortError') throw new Error('连接超时（5 秒）')
    throw new Error(err.message || '连接失败')
  } finally {
    clearTimeout(timer)
  }
}

module.exports = {
  MODES,
  MODE_LABELS,
  NEW_INSTALL_MODE,
  DEFAULT_DEVICE_SETTINGS,
  normalizeApiUrl,
  normalizeMode,
  userDataDir,
  configPath,
  readConfigFile,
  readConfig,
  readDeviceSettings,
  readRuntimeDeviceSettings,
  saveDeviceSettings,
  saveMode,
  clearMode,
  resolveMode,
  resolveApiUrl,
  saveApiUrl,
  markApiUrlPending,
  consumeApiUrlPending,
  probe,
}
