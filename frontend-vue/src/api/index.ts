import axios from 'axios'
import { describeApiError, serverErrorDetail } from '../utils/apiError'
import { toToolList, type ToolInfo } from '../utils/toolList'
import {
  canAutoRetry,
  isUploadPayload,
  readHeader,
  readRetryable,
  replayVerdict,
  resolveResponseWaitMs,
  shouldRetryResponse,
  IDEMPOTENCY_KEY_HEADER,
  type ReplayVerdict,
} from '../utils/rateLimitBackoff'
import { isNewerStreamId } from '../utils/streamId'
import type { WorkstationType } from '../types/workstation'

import { t } from '../i18n'
import { currentDeviceMode, isDevAuthBypassEnabled, type ChironMode } from '../stores/device'
import { sanitizeAttachmentUrl } from '../utils/safeAttachmentUrl'
import { redactText, summarizeApiError } from '../utils/redact'
import { canSendCredentials, classifyApiUrl } from '../utils/apiUrlPolicy'
import {
  MEDIA_CACHE_EXPIRY_MARGIN_MS,
  MediaUrlCache,
  canRenderFileUrlDirectly,
} from '../utils/mediaUrlCache'
/** 桌面壳（Electron）在 preload 里注入 chironDesktop.apiUrl；Web 端回落到构建期变量 */
type DesktopHost = {
  apiUrl?: string
  isDesktop?: boolean
  /**
   * 用户是否显式勾选了「允许不安全连接」（主进程从 config.json 注入）。
   *
   * 只影响**凭据策略**：地址能否保存由主进程 `saveApiUrl` 在写入时决定；
   * 这里决定明文非回环地址上要不要附 Authorization。
   */
  allowInsecure?: boolean
  /** local 模式由主进程注入的本地 core 设备 token；cloud 模式恒为空串 */
  deviceToken?: string
  getToken?: () => Promise<string>
  saveToken?: (token: string) => Promise<unknown>
  clearToken?: () => Promise<unknown>
}
const desktopHost = (globalThis as { chironDesktop?: DesktopHost }).chironDesktop
export const API_URL = desktopHost?.apiUrl || import.meta.env.VITE_API_URL || ''
const isDesktop = Boolean(desktopHost?.isDesktop)

/**
 * 本地模式 503（组件未就绪）的重试策略。
 *
 * 与云端限流的指数退避**故意分开**：本地后端的 503 主要是启动竞态 ——
 * `desktop-local/app/main.py::lifespan` 把 PG/Redis 的 bootstrap 放进后台 task，
 * 起来之前 `/readyz` 与依赖存储的路由都会如实回 503。这时短间隔等它一会儿是对的。
 * 但组件真没起来时（例如 PG 崩溃循环），再等也没用 —— 次数用完就如实报原因，
 * 而不是像云端那样退避到十几秒后还包装成"服务繁忙"。
 */
/**
 * 本地模式 503（组件未就绪）的重试节奏：**递增间隔**，累计约 20s。
 *
 * 为什么是这个量级：本机实测 `/healthz` 1.6s 就 200，但业务端点 4.18s 才可用；
 * 首次安装还要跑 initdb + 迁移，窗口更大（数秒到十几秒）。原先 3×1s = 3s
 * 盖不住实测窗口，首屏必然撞上"未就绪"。
 *
 * 为什么与壳层 `CORE_READY_TIMEOUT_MS` 同为 20s：两者分工不同 —— 壳层负责
 * 把 core 等到业务可用才放行（`electron/components.cjs::waitForReady`），
 * 前端负责覆盖"壳层已放行、后端仍在收尾"的残余窗口。两者同一量级，
 * 避免出现"壳层等了 20s 放弃、前端只肯再等 3s"的错配。
 *
 * 为什么递增而非等间隔：多数情况第 1-2 次就恢复，递增让常见路径快速返回，
 * 只有真慢的情况才等到底；也避免高频重试给正在 initdb 的机器添压。
 */
const LOCAL_NOT_READY_RETRY_DELAYS_MS = [1000, 2000, 3000, 4000, 5000, 5000] as const

/**
 * 当前运行模式（`local` | `cloud`）。
 *
 * 真相在 preload（主进程 `config.json`），此处是**同步快照**：只要 preload 已注入
 * `mode`，任何调用点（含非组件上下文）都能立刻判断自己该不该走云端接口。
 * 需要响应式时用 `useDeviceStore()`（`src/stores/device.ts`）。
 */
export function getDeviceMode(): ChironMode {
  return currentDeviceMode()
}

export type { ChironMode }

/**
 * 桌面壳鉴权：file:// 页面访问 http(s):// API 属于跨站请求，后端 SameSite=Lax
 * 的 httpOnly cookie 不会被带上 ⇒ 登录后的每个请求都会 401。
 * 登录响应体里本来就有 token，桌面端改用它走 Authorization: Bearer
 * （后端 AuthMiddleware 同时支持 cookie 与 Bearer）。
 *
 * token 由主进程用 safeStorage（系统凭据库）加密保存，preload 启动时同步读取一次；
 * Web 端完全不走这条路径。
 */
const DESKTOP_TOKEN_KEY = 'chiron_desktop_token' // 仅用于迁移上一版明文 token
let bearerToken = ''
/**
 * 本地会话 token（`POST /v1/auth/session` 换到的 JWT / 设备 token）。
 *
 * 与 `bearerToken` **分桶**，不是出于语义洁癖而是为了钉住一条不变量：
 * **云端登录 token 永远不该被发给本机后端**（两边密钥不同 ⇒ 必然 401，
 * 而且报错点离真因极远）。切换模式时 `getDeviceMode()` 立刻变新值、进程却要
 * 稍后才重启，中间这个窗口里如果共用一个变量，云端 token 就会被当成"本地会话"
 * 发出去。分桶之后这条路径不存在。
 */
let localBearerToken = ''

/** Bearer token 的归属：云端登录态，还是本地会话。 */
export type TokenScope = 'cloud' | 'local'

/**
 * 本地 core 的**设备 token**（只读，preload 在 local 模式注入）。
 *
 * 它不是云端凭据，只是"这是本机主人"的标识（desktop-local/app/api/auth.py），所以：
 * 不写 safeStorage、不写 localStorage —— 切回云端模式时不该被当成登录 token 用。
 * 老外壳可能没暴露这个字段 ⇒ 空串，调用方据此退化为"不带 Authorization"。
 */
export function desktopDeviceToken(): string {
  const raw = desktopHost?.deviceToken
  return typeof raw === 'string' ? raw.trim() : ''
}

/**
 * 本次请求该带哪个 Bearer token。
 *
 * - 本地模式：**设备 token 优先，其次本地会话 token**。
 *   · 桌面 core（desktop-local）链路：core 只认 preload 注入的设备 token；
 *   · 本地网关链路（打包后跑 Go 网关）：没有设备 token 这回事，身份是
 *     `POST /v1/auth/session` 换到的真实 JWT（见 internal/api/auth_local_session.go），
 *     必须带出去，否则网关全场 401、`requiresAdmin` 也永远判不过。
 *   两者都没有就不设头 —— core 默认关鉴权时本就无需任何 token。
 *   **绝不**回退到云端登录 token：那份凭据属于另一个后端（见 localBearerToken）。
 * - 云端模式：沿用登录/SSO 拿到的 token（桌面端持久化在 safeStorage）。
 */
function requestToken(): string {
  if (getDeviceMode() === 'local') return desktopDeviceToken() || localBearerToken
  return bearerToken
}

// ── 认证代次（generation）围栏 — PRD 9.10 / H68 ────────────────────────────
//
// 缺陷形态（三处，都是"迟到的旧账号回调"）：A 登出后 B 登录，A 那条还在飞的请求
// 401 回来 → 拦截器把**B 的**登录态清掉并跳登录页；A 的 `/v1/auth/profile` 晚到 →
// 把 B 的 `user` 覆盖成 A；一次延迟重试会把 B 的 token 附到 A 发出的请求上。
//
// 治法：给"认证状态"一个单调递增的代次。**每次切换（登录/登出/换账号/API Key 换绑/
// 会话失效）递增**；请求发出时把代次与所用 token 一起记在 `config` 上；所有迟到的
// 写回（401 处理、重试、profile、守卫）先比对，不一致就**整条丢弃**。
//
// 递增同时做两件必要的收尾：
//   · 取消在途请求 —— 它们属于旧账号的上下文，继续跑只会把旧数据混进新账号；
//   · 清掉账号域缓存 —— SSE 续传点位、媒体签名 URL 都是"某个账号看过的数据"。
let authGeneration = 0

/** 当前认证代次。守卫/调用方在等待异步身份之前抓一份，写回前比对。 */
export function currentAuthGeneration(): number {
  return authGeneration
}

/**
 * 取消所有在途请求（认证切换时用，见 `bumpAuthGeneration`）。
 *
 * 为什么是**动态** import：`utils/requestOptimizer` 在模块加载时会起一个周期清理定时器；
 * 静态引入等于让每个只用到 `api` 的地方（含大量单测）都吃下这个副作用 ——
 * 已经实际踩到过：SSE 用例用假时钟推进重连，"顺手"被那个定时器带成无限循环。
 */
let cancelInFlightLoader: Promise<{ requestManager: { cancelAll: () => void } } | null> | null = null

function cancelInFlightRequests(): void {
  cancelInFlightLoader ??= import('../utils/requestOptimizer').catch(() => null)
  void cancelInFlightLoader.then((mod) => {
    try {
      mod?.requestManager.cancelAll()
    } catch {
      /* 请求管理器不可用时只是少了"取消"这一步，代次比对仍然拦得住迟到回调 */
    }
  })
}

/**
 * 认证切换时要一并清掉的**账号域状态**（由视图层登记）。
 *
 * 为什么需要这个钩子：断线续传游标（`Last-Event-ID`）这类状态由视图层持有，
 * api 层看不到也无法直接清；但它和 token 一样"只对原账号有意义"——
 * 账号切换后拿旧游标去续传，等于把新账号的流接到旧账号的位置上。
 * 视图层在挂载时登记、卸载时注销，`bumpAuthGeneration` 负责统一触发。
 */
const authScopedResetHooks = new Set<() => void>()

/** 登记一个"认证切换时清空"的钩子，返回注销函数。 */
export function registerAuthScopedReset(hook: () => void): () => void {
  authScopedResetHooks.add(hook)
  return () => {
    authScopedResetHooks.delete(hook)
  }
}

/**
 * 认证切换：递增代次 + 取消在途请求 + 清账号域缓存。
 *
 * 返回新的代次，便于调用方在同一次切换里继续使用（例如 `login` 用它校验自己的响应）。
 */
export function bumpAuthGeneration(reason = 'auth-switch'): number {
  authGeneration += 1
  // 在途请求属于旧账号：取消掉，它们的迟到回调会被下面的代次比对拦下。
  cancelInFlightRequests()
  try {
    // 账号域缓存：断线续传点位与签名 URL 都只对原账号有意义。
    for (const hook of authScopedResetHooks) {
      try {
        hook()
      } catch {
        /* 单个钩子失败不应阻止其它清理（清理是尽力而为，代次比对才是硬门） */
      }
    }
    signedMediaCache.clear()
  } catch {
    /* 同上 */
  }
  // 401 提示闸门随账号重置：新账号第一次失效必须能提示出来。
  lastAuthExpiredAt = 0
  if (reason) {
    // 只留痕不抛出：切换本身必须成功，日志是排查用的旁证。
    void reason
  }
  return authGeneration
}

/** 这次失败请求是否来自**上一个**认证代次（或另一份凭据）—— 是则任何写回都必须放弃。 */
function isStaleAuthRequest(config: unknown): boolean {
  const cfg = (config ?? {}) as { __authGeneration?: number; __authToken?: string }
  if (typeof cfg.__authGeneration === 'number' && cfg.__authGeneration !== authGeneration) return true
  // 同一代次内 token 变了（改密重签等）：把旧凭据的失败当成新凭据的失败会误伤。
  if (typeof cfg.__authToken === 'string' && cfg.__authToken !== requestToken()) return true
  return false
}

/**
 * 写入本次请求使用的 Bearer token；`scope` 标明这份凭据属于哪一侧。
 *
 * - `'cloud'`（默认）：登录/SSO 的云端凭据，桌面端交给主进程加密持久化；
 *   **在本地模式下不写 safeStorage**（那里存的是云端凭据，切回 cloud 模式会被
 *   当成登录 token 发出去 —— 必然 401 且看不出原因）。
 * - `'local'`：本地会话 token，只进内存里的本地桶，一律不落 safeStorage。
 */
export function setAuthToken(token: string, scope: TokenScope = 'cloud') {
  if (scope === 'local') {
    localBearerToken = token || ''
    return
  }
  bearerToken = token || ''
  if (!isDesktop || getDeviceMode() === 'local') return
  try {
    if (bearerToken) void desktopHost?.saveToken?.(bearerToken)
    else void desktopHost?.clearToken?.()
    // 升级迁移：上一版把 token 明文放在 localStorage，现在一律清掉
    localStorage.removeItem(DESKTOP_TOKEN_KEY)
  } catch {
    /* 主进程存储不可用时仅保留内存态，至少本次会话仍可用 */
  }
}

/** 桌面端启动时恢复上次登录的 token；Web 端始终返回空串 */
export async function loadDesktopToken(): Promise<string> {
  if (!isDesktop) return ''
  try {
    const stored = (await desktopHost?.getToken?.()) || ''
    if (stored) return stored
    // 从上一版 localStorage 迁移一次，随后交给主进程加密保存
    const legacy = localStorage.getItem(DESKTOP_TOKEN_KEY) || ''
    if (legacy) {
      void desktopHost?.saveToken?.(legacy)
      localStorage.removeItem(DESKTOP_TOKEN_KEY)
    }
    return legacy
  } catch {
    return ''
  }
}

// 注意：不要在这里设置默认 Content-Type！
// - 对 JSON 对象 axios 的 transformRequest 会自动设置 application/json
// - 对 FormData，显式 Content-Type 会阻止浏览器自动附加 multipart boundary，
//   导致后端 ParseMultipartForm 报 "invalid form"（上传 400）
export const api = axios.create({
  baseURL: API_URL,
  timeout: 30000,
  // Web 同源请求靠 httpOnly cookie；桌面端 file:// 是跨站，改为 Bearer，
  // 关掉 credentials 也避免响应侧 ACAO 与 credentials 的组合限制。
  withCredentials: !isDesktop,
})

/**
 * H50：判断当前服务地址能否携带凭据。
 *
 * **不抛错**，只回答"能不能带凭据"。理由：
 *   · 拦截器抛错会让每一次请求都变成"服务地址不安全"，而首启时 base URL 本来就是空的
 *     （地址在配置页才填），那时所有请求都会被这条守卫打死 —— 守卫把可用性问题
 *     变成了不可用；
 *   · 真正该抛错的是**保存配置**那一侧（主进程 `config.cjs`），那里才是用户输入的时刻。
 *
 * 结论只有三态：
 *   · 无法判定（空/不可解析）→ 允许（请求本来也发不出去，axios 会给出准确错误）；
 *   · https / 回环 → 允许；
 *   · 明文 + 非回环 → **不允许携带凭据**（请求照发，token/Cookie 一概不带）。
 */
function assertTransportSafe(url: string): { sendCredentials: boolean } {
  const verdict = classifyApiUrl(url, { allowInsecure: true })
  if (!verdict.ok) return { sendCredentials: true }
  return {
    sendCredentials: canSendCredentials(url, {
      allowInsecure: desktopHost?.allowInsecure === true,
    }).ok,
  }
}

api.interceptors.request.use((config) => {
  // 本地模式带设备 token（preload 注入），云端模式带登录 token；都没有就不设头
  const token = requestToken()
  if (token) {
    // H50：**连接建立前**再校验服务地址。
    //
    // 配置保存时已经校验过一次（`electron/config.cjs`），但 `config.json` 是用户可
    // 手改的，进程启动时也可能带着旧地址 —— 所以两个出口各校验一次：
    //   · 明文 + 非回环 ⇒ 允许请求但**不带任何凭据**（明文下再"允许"等于主动泄漏）；
    //   · 其它（https / 回环）⇒ 正常携带。
    const transport = assertTransportSafe(String(config.baseURL || API_URL || ''))
    if (transport.sendCredentials) {
      config.headers.set('Authorization', `Bearer ${token}`)
    } else {
      // 让调用方知道"这次是匿名请求"，否则 401 会被误读成登录过期。
      ;(config as { __anonymous?: boolean }).__anonymous = true
    }
  }
  // H68：把"这一笔请求属于哪个账号 / 哪一份凭据"钉在 config 上。
  // 之后无论是 401、重放还是 profile 写回，都先拿它和当前代次比对。
  config.__authGeneration = authGeneration
  config.__authToken = token
  return config
})

/**
 * 手动修复卡住的会话（网关 `POST /v1/agent/sessions/{id}/recover`）。
 *
 * 严格模式：只有**确实停滞**的 run 才会被收口 —— Redis 运行锁仍在、或该行最后更新
 * 距今不足 6 分钟时，后端返回 409（`session_busy`）并在 `params.retry_after_seconds`
 * 里给出"最坏还要等多久"。
 */
export async function recoverSession(sessionId: string) {
  return api.post(`/v1/agent/sessions/${encodeURIComponent(sessionId)}/recover`)
}

// 工具确认（S 安全修复：三态栅栏“确认”态 — 前端确认卡片回调）
export async function submitApproval(params: {
  session_id: string
  tool_call_id: string
  approved: boolean
  /**
   * C5：审批三态。省略时由 `approved` 推导 —— 因此旧调用方行为不变。
   * `edit` = “编辑后批准”，此时必须带 `arguments`。
   */
  decision?: 'approve' | 'reject' | 'edit'
  /**
   * C5：`decision=edit` 时必填 —— **编辑后的完整参数对象**（JSON 字符串，整份替换）。
   * 引擎会用它重跑工具分级：若动作级别升高（如 write→delete），则**不执行**并给出原因。
   */
  arguments?: string
  reason?: string
}): Promise<boolean> {
  const { data } = await api.post('/v1/agent/approval', params)
  return !!(data?.data?.ok ?? data?.ok)
}

// 结构化提问：把用户答案回填给等待中的 ask_user 工具调用（Python 侧 /v1/agent/answer）
export async function submitAnswer(params: {
  session_id: string
  tool_call_id: string
  answer: string
  /** 显式拒绝回答：与"超时/没看见"是不同的答复，后端据此回填哨兵值给模型。 */
  declined?: boolean
}): Promise<boolean> {
  const { data } = await api.post('/v1/agent/answer', params)
  return !!(data?.data?.ok ?? data?.ok)
}

/**
 * 运行中补充指令（P0-3 的 steer 通道）：把一段话送进**正在跑**的回合，不终止它。
 *
 * 与 `sendMessage` 的分工：那个是"打断当前回合（或新开一轮）并重新提问"，
 * 这个是"让模型接着当前工作，但改一下方向"。差别对用户是实打实的 ——
 * 长任务跑到一半发现要补充约束时，打断等于丢掉已经跑了十几分钟的那一轮。
 *
 * `session_id` 必填；`run_token` 由网关自己从 run 亲和路由里取（前端不该持有它）。
 * 拒绝是**抛错**而不是返回 false：网关把引擎的 `ok:false` 翻成了 4xx/429 等状态码
 * （`submit_handler.go` 的 `steerStatus`），调用方据此区分"重试有用"与"没用"。
 */
export async function steerRun(params: { session_id: string; text: string }): Promise<boolean> {
  const { data } = await api.post('/v1/agent/steer', params)
  return !!(data?.data?.ok ?? data?.ok ?? data?.success)
}

// ── 会话操作（重命名 / 置顶）──
export async function updateConversation(id: string, patch: { title?: string; pinned?: boolean; tag?: string; alias?: string }) {
  const { data } = await api.put(`/v1/conversations/${encodeURIComponent(id)}`, patch)
  return data?.data
}

// ── 工具授权模式（ask/auto/yolo）不再是服务端状态 ──
// 它是前端的实时状态，随每次提交经 `llm_config.tools_mode` 携带（见 ChatView 的
// buildLlmConfig），由引擎在任务开始时采用并用于工具裁决（python-engine/app/agent/guards.py）。
// 曾有的 `GET/POST /v1/mode`（状态存 Redis）与 `session:mode:*` 键已删除 ——
// 同一份状态散落三处时，任一处不一致就表现为"设置存了却不生效"。

// ── Agents（DB 驱动：CRUD + 运行会话） ──
export interface Agent {
  id: string
  name: string
  description?: string
  system_prompt?: string
  tools?: unknown[]
  llm_config?: Record<string, unknown>
  max_turns: number
  timeout_seconds: number
  enabled: boolean
  /** 工作台绑定：默认知识库（派发时用于 RAG 检索） */
  kb_id?: string
  /** 工作台绑定：技能名数组（派发时只启用这些技能） */
  skills?: string[]
  /** 工作台绑定：插件名（MCP server）数组（派发时只放这些插件提供的工具） */
  plugins?: string[]
  /** 工作台绑定：工作流 id 数组（派发时按选择顺序执行，多选即流水线） */
  workflows?: string[]
  /**
   * 归属人。列表接口会同时返回本租户内别人共享（visibility='tenant'）的 Agent，
   * 靠这个字段区分「我的」与「团队共享的」—— 只有所有者能改/删（后端 update、
   * delete 都带 user_id 条件，非属主一律 403）。
   */
  user_id?: string
  /** 可见性：'private' 仅自己 / 'tenant' 本租户共享 */
  visibility?: 'private' | 'tenant'
  created_at: string
  updated_at: string
}

export interface AgentSession {
  id: string
  agent_id?: string
  agent_name?: string
  task: string
  status: 'pending' | 'running' | 'completed' | 'failed'
  result?: string
  created_at: string
  updated_at: string
}

export async function listAgents(): Promise<Agent[]> {
  const { data } = await api.get('/v1/agents')
  return data?.data ?? []
}

export async function createAgent(body: Partial<Agent>): Promise<Agent> {
  // H66：建 Agent 是一次**不可去重**的写（服务端没有按请求键去重）。
  // 显式禁止自动重放，避免 503 时凭空多出一个同名 Agent。
  const { data } = await api.post('/v1/agents', body, { __noRetry: true })
  return data?.data
}

export async function updateAgent(id: string, body: Partial<Agent>): Promise<Agent> {
  const { data } = await api.put(`/v1/agents/${encodeURIComponent(id)}`, body)
  return data?.data
}

export async function deleteAgent(id: string): Promise<void> {
  await api.delete(`/v1/agents/${encodeURIComponent(id)}`)
}

export async function runAgent(id: string, task: string): Promise<AgentSession> {
  // H66：一次派发 = 服务端建一个 AgentSession 并启动执行（`internal/api/agents.go`），
  // 响应还没回来时副作用就已经落库。限流自动重放会让同一条任务跑两遍（并计费两次），
  // 因此这里显式拒绝自动重试 —— 由用户决定要不要再发一次。
  const { data } = await api.post(`/v1/agents/${encodeURIComponent(id)}/run`, { task }, { __noRetry: true })
  return data?.data
}

export async function listAgentSessions(): Promise<AgentSession[]> {
  const { data } = await api.get('/v1/agents/sessions')
  return data?.data ?? []
}

export async function getAgentSession(id: string): Promise<AgentSession> {
  const { data } = await api.get(`/v1/agents/sessions/${encodeURIComponent(id)}`)
  return data?.data
}

// ── 六大工作台统一入口（quick-execute = chat/submit 的语义别名）──
export interface QuickExecuteResult {
  success: boolean
  session_id?: string
  trace_id?: string
  output?: string
  error?: string
  metadata?: {
    task_id?: string
    duration_ms?: number
    subtasks_completed?: number
  }
}

/** 快捷执行：自然语言任务 → TaskRouter 跨工作台自动编排 */
export async function quickExecute(body: {
  message: string
  session_id?: string
  mode?: 'auto' | 'agent' | 'workflow'
}): Promise<QuickExecuteResult> {
  const { data } = await api.post('/v1/quick-execute', body)
  return data
}

/** 获取统一会话消息历史（含跨工作台共享上下文） */
export async function getChatSessionMessages(sessionId: string) {
  const { data } = await api.get(`/v1/chat/sessions/${encodeURIComponent(sessionId)}/messages`)
  return data
}

/**
 * 工作区回滚的结果（`POST /v1/conversations/{id}/rewind` 的 `workspace` 字段）。
 *
 * `applied` 与 `degraded` 必须分开看：前者说"代码真的回去了"，后者说"用户要回滚
 * 但没找到可用还原点，于是只截断了对话"。把 degraded 当成成功显示，用户会以为
 * 代码也回去了，接着就在被污染的代码上继续下一轮。
 */
export interface RewindWorkspace {
  requested: boolean
  checkpoint_id?: string
  applied: boolean
  degraded: boolean
  reason?: string
}

/** 一次对话回退的产出。 */
export interface RewindResult {
  session_id: string
  /** 回退后保留的消息条数 */
  kept: number
  /** 实际删除的消息条数；`already_at_or_after` 时为 0 */
  deleted: number
  removed_turns: number
  removed_tool_calls: number
  removed_folds: number
  workspace: RewindWorkspace
  /** 落点已在末尾：没有可删的（幂等成功，不刷新会话时间戳） */
  already_at_or_after?: boolean
}

/** `POST /v1/conversations/{id}/rewind` 的请求体。 */
export interface RewindRequest {
  /**
   * 首选落点：保留到这条消息（含），由后端换算成序号。
   *
   * 前端应当永远传它而不是 `keep`：聊天条目与后端消息行数**不同构**（assistant 被
   * 拆成思考+正文、空内容被过滤），且首屏只加载最近一页，前端数不出全局序号。
   * 传 id 才能让长会话与历史数据都不错位。
   */
  up_to_message_id?: string
  /** 1 基、保留到第 keep 条（含）。仅在没有消息 id 时作为退路使用。 */
  keep?: number
  /** 打开时才回滚工作区代码；默认只截断对话（写磁盘不可逆，必须是显式选择）。 */
  rollback_checkpoint?: boolean
  /** 显式指定回滚到哪个还原点；留空则由后端按待删回合自动挑选。 */
  checkpoint_id?: string
  /** 以下三项原样透传给检查点回滚（语义见 `CheckpointRestoreHandler`）。 */
  force?: boolean
  mode?: string
  stash_dirty?: boolean
}

/**
 * 把会话原地截断到某个落点，可选地先把工作区回滚到对应检查点。
 *
 * 顺序由后端保证：停 run → （可选）回滚代码 → 截断对话。回滚失败时整体中止，
 * 对话原样保留 —— 所以调用方在失败时**不要**在本地清空消息。
 */
export async function rewindConversation(
  sessionId: string,
  body: RewindRequest,
): Promise<RewindResult> {
  const { data } = await api.post(
    `/v1/conversations/${encodeURIComponent(sessionId)}/rewind`,
    body,
  )
  return (data?.data ?? data) as RewindResult
}

/** 工具调用 output 的一段原文（列表接口只给预览，全文按 offset 分段取） */
export interface ToolOutputChunk {
  content: string
  /** 库中 output 的完整字节数，用于判断还剩多少未加载 */
  total_bytes: number
  /** 完整**字符（码点）**数，与 offset / next_offset 同口径 */
  total_chars: number
  offset: number
  /** 服务端实际采用的上限，可能小于请求值（服务端强制夹取） */
  limit: number
  /**
   * 下一段的起始偏移，**由服务端算好**。
   *
   * 不要自己用「已收内容的 `.length`」推进：服务端按 Unicode 码点切，
   * 而 JS 的 `string.length` 数 UTF-16 码元 —— 含 emoji 时相差一倍，
   * 据此计算会跳过若干字符。`next_offset >= total_chars` 即已读完。
   */
  next_offset: number
}

/**
 * 按需读取一条工具调用的完整 output。
 *
 * limit 不要传超过 64KB：服务端会静默夹取，传大了只是白填。
 */
export async function getToolCallOutput(
  sessionId: string,
  toolCallId: string,
  offset = 0,
  limit = 8192,
): Promise<ToolOutputChunk> {
  const { data } = await api.get(
    `/v1/chat/sessions/${encodeURIComponent(sessionId)}/tool-calls/${encodeURIComponent(toolCallId)}/output`,
    { params: { offset, limit } },
  )
  return data?.data
}

// ── 会话分享（chat.deepseek.com/share/{id} 风格）──
export interface ShareInfo {
  share_id: string
  created_at?: string
  /** 本次创建是否设了访问密码（幂等返回旧链接时为服务端已存的状态） */
  has_password?: boolean
  /** 访问次数上限；null / 缺省 = 不限次 */
  max_views?: number | null
}

/**
 * 创建分享（body 为选中的消息 id；已有活跃分享时幂等返回）。
 *
 * 可选保护参数：
 * - `password`：访问密码（4-72 字节，服务端只存 bcrypt 摘要）；
 * - `maxViews`：访问次数上限（达到后链接返回 410）。
 * 都不传时是原来的行为（任何人都能打开、30 天有效）。
 */
export async function createShare(
  sessionId: string,
  messageIds: string[],
  protection?: { password?: string; maxViews?: number },
): Promise<ShareInfo> {
  const body: Record<string, unknown> = { message_ids: messageIds }
  if (protection?.password) body.password = protection.password
  if (typeof protection?.maxViews === 'number') body.max_views = protection.maxViews
  const { data } = await api.post(`/v1/conversations/${encodeURIComponent(sessionId)}/share`, body)
  return data?.data
}

/** 查询会话的活跃分享（无则抛 404） */
export async function getActiveShare(sessionId: string): Promise<ShareInfo> {
  const { data } = await api.get(`/v1/conversations/${encodeURIComponent(sessionId)}/share`)
  return data?.data
}

/** 撤销分享（公开链接随即失效） */
export async function revokeShare(sessionId: string): Promise<void> {
  await api.delete(`/v1/conversations/${encodeURIComponent(sessionId)}/share`)
}

export interface SharedMessage {
  role: 'user' | 'assistant'
  content: string
  created_at: string
}

export interface PublicShare {
  id: string
  title: string
  created_at: string
  messages: SharedMessage[]
}

/**
 * 公开分享读取的**硬超时**。
 *
 * 为什么必须比全局 30s 短得多：分享落地页是匿名访客的第一屏，没有任何其它内容可看 ——
 * 转圈 30 秒与"永远转圈"对用户是同一种体验（他们会关掉标签页）。10s 之后必须给出
 * 明确结论（成功 / 已失效 / 网络错误可重试），见 views/ShareView.vue 的 `loadShare`。
 *
 * 与 axios 的 `timeout` 是**两道**保障：这一道管"浏览器/代理把连接挂住"，
 * 视图里的 `withDeadline` 再兜一层（连适配器都不回包时也能收口）。
 */
export const PUBLIC_SHARE_TIMEOUT_MS = 10_000

/**
 * 公开分享读取（无鉴权；已撤销返回 410、已过期返回 410+`share_expired`、
 * 达到访问上限返回 410+`share_view_limit`、需要密码返回 401+`share_password_required`、
 * 密码连续错误触发短锁返回 429+`share_locked`）。
 * 走 /v1/share/{id} 与 SPA /s/:token 路由分离（S 修复 路径冲突）。
 *
 * 两个刻意的请求选项：
 * - `timeout`：匿名首屏不能等满全局 30s（见 PUBLIC_SHARE_TIMEOUT_MS）。
 * - `__silent`：**不参与任何全局错误处理**。分享页是独立公开页面，而拦截器在 401 时
 *   会清登录态并 `location.href='/'` —— 对一个匿名访客，那等于"链接打开后被弹走"，
 *   页面自己永远拿不到终态。同理也不该为一个匿名页面弹全局 toast：它有自己的
 *   错误态与重试按钮。
 *
 * 非 JSON / 空 body 一律**抛错**：`data?.data` 为空时若静默返回 undefined，调用方会
 * 渲染出一页既不是骨架也不是错误提示的空白（曾经就是"看着在加载"的来源之一）。
 */
export async function getPublicShare(shareId: string, password?: string): Promise<PublicShare> {
  // 密码走请求头而不是查询串：URL 会进访问日志 / Referer / 浏览器历史，
  // 而一条链接的密码往往被多次访问复用，泄露一次等于长期泄露。
  const headers = password ? { 'X-Share-Password': password } : undefined
  const { data } = await api.get(`/v1/share/${encodeURIComponent(shareId)}`, {
    timeout: PUBLIC_SHARE_TIMEOUT_MS,
    __silent: true,
    headers,
  })
  const payload = data?.data
  if (!payload || typeof payload !== 'object') {
    throw new Error('share: empty payload')
  }
  return payload as PublicShare
}

// 鉴权凭 httpOnly cookie 自动携带（withCredentials），无需请求拦截器设置 Authorization。

/**
 * 静默请求标记：后台轮询的失败不该弹成全局 toast。
 *
 * 有些请求是**用户没在等**的后台探测（接管段轮询、健康检查）。它们的失败调用方
 * 自己已经 `.catch()` 兜住并按"维持现状"处理了，拦截器再派发一次 `api:error`，
 * 用户看到的是一串与当前操作毫无关系的提示 —— 接管轮询每 5 秒一条。
 */
declare module 'axios' {
  export interface AxiosRequestConfig {
    /** 置 true 时拦截器不派发 `api:error`（错误仍原样 reject 给调用方） */
    __silent?: boolean
    /**
     * 置 true 时**禁止**自动重放（H66）。用于调用方已知「这次副作用无法靠幂等键去重」的写请求
     * —— 例如 `POST /v1/agents/{id}/run`（一个请求建一个 AgentSession）。
     */
    __noRetry?: boolean
    /**
     * 请求发出时的认证代次（H68）。拦截器自动写入，调用方不要手改：
     * 迟到的响应拿它与当前代次比对，不一致即说明账号已经换过，写回必须放弃。
     */
    __authGeneration?: number
    /** 本次请求实际使用的 Bearer token（H68）；重放前比对，避免把 B 的凭据发给 A 的请求。 */
    __authToken?: string
  }
}

/**
 * 这个失败请求能不能安全地自动重发（H66）。判据在 `replayVerdict`（纯函数，可单测）。
 *
 * 这里只做 `config → ReplayInput` 的搬运：方法、`Idempotency-Key` 头、是否上传、
 * 以及调用方的 `__noRetry`。
 */
function requestReplayVerdict(config: unknown): ReplayVerdict {
  const cfg = (config ?? {}) as {
    method?: string
    headers?: unknown
    data?: unknown
    __noRetry?: boolean
  }
  return replayVerdict({
    method: cfg.method,
    idempotencyKey: readHeader(cfg.headers, IDEMPOTENCY_KEY_HEADER),
    isUpload: isUploadPayload(cfg.data, readHeader(cfg.headers, 'content-type')),
    retryDisabled: cfg.__noRetry === true,
  })
}

/**
 * 401 的「已处理」闸门：同一时间窗内只提示 / 清理 / 跳转一次。
 *
 * 为什么必须有：一次凭据失效会引发**雪崩**。下面 cloud 分支的动作是
 * 「清 token → 弹提示 → 跳回首页」，而跳转会重新挂载页面、重新发请求、
 * 又 401 —— 于是跳转与弹窗互相驱动，再加上全局轮询持续打同一个 401，
 * 用户看到的是一秒钟几十条同样提示加页面反复跳。
 *
 * 收敛不等于忽略：窗口内仍把错误 reject 给调用方（页面各处的 catch 照常生效），
 * 只是不再重复弹出同一句话、不再反复清 token 与跳转。
 */
const AUTH_EXPIRED_NOTICE_MS = 10_000
let lastAuthExpiredAt = 0

// 响应拦截器：处理错误
api.interceptors.response.use(
  (response) => response,
  async (error) => {
    // 静默请求：原样 reject，不进任何全局提示分支
    if (error.config?.__silent === true) return Promise.reject(error)
    // 取消的请求不是失败：调用方主动放弃（如 `@` 输入框里的旧搜索、页面卸载），
    // 目标已经不存在，任何提示都是噪音。
    //
    // **必须放在最前面**：取消错误没有 `error.response`（请求根本没回来），
    // 会落进末尾的 `!error.response` 分支并被报成"网络连接失败，请检查网络"——
    // 用户每敲一个字就弹一次，且指向一个根本不存在的问题。
    if (axios.isCancel(error) || error.code === 'ERR_CANCELED') {
      return Promise.reject(error)
    }
    const status: number | undefined = error.response?.status
    // 服务端显式结论（`APIResponse.retryable`）：有就听它的，没有（undefined）才回退到状态码。
    const retryable = readRetryable(error.response?.data?.retryable)

    // 本地模式的 503 不是"限流"。desktop-local 在存储/推理未就绪时按契约如实回 503
    //（见 desktop-local/app/api/chat.py::_http_error、health.py::readyz）。
    // 云端 429/503 的语义是"请求太多，退避重试有用"；本地这条是"组件还没起来"。
    //
    // **必须放在 `shouldRetryResponse` 之前**：`shouldRetryResponse(503, undefined)`
    // 恒为 true（后向兼容的状态码回退），一旦让限流分支先接走，用户要白等 5+10+20 秒，
    // 最后还被报成"服务繁忙"，后端 detail 里的真实原因（"本地 PostgreSQL 未启动"）
    // 从未显示 —— 本地模式下每个依赖存储的页面都变成这样。
    //
    // 例外：服务端显式说 `retryable === true` 时仍交给下面的限流分支（服务端结论优先）。
    if (status === 503 && getDeviceMode() === 'local' && retryable !== true) {
      const localConfig = error.config as (typeof error.config & { __localReadyRetry?: number }) | undefined
      const localAttempt = (localConfig?.__localReadyRetry ?? 0) + 1
      // 本地后端的 503 多半是启动竞态（PG/Redis 的 bootstrap 在后台 task 里跑，
      // 首次安装还要 initdb + 迁移）：用递增间隔把这段窗口盖过去，而不是像云端那样
      // 从 5s 起指数退避到几十秒。次数用完仍不就绪，就如实报原因 ——
      // 组件真没起来时，前端再怎么等也没用。
      const delayMs = LOCAL_NOT_READY_RETRY_DELAYS_MS[localAttempt - 1]
      // H66：只有**可重放**的请求才走这段等待。本地 503 表示"组件还没起来"，
      // 读请求重试是纯收益；但一条 `POST /submit`/派发/上传重放会真的再建一次
      // session 或再传一遍文件 —— 宁可立刻把"No ready"如实报出来让用户自己重发。
      const localReplay = requestReplayVerdict(error.config)
      // H68：等这段间隔的时候账号可能已经换了（登出 → 另一个账号登录），
      // 此时重放等于把新账号的凭据接到旧账号的请求上，直接放弃。
      if (localConfig && localReplay.safe && delayMs !== undefined && !isStaleAuthRequest(error.config)) {
        localConfig.__localReadyRetry = localAttempt
        await new Promise(resolve => setTimeout(resolve, delayMs))
        if (isStaleAuthRequest(error.config)) return Promise.reject(error)
        return api.request(localConfig)
      }
      const base = t('errors.local_service_not_ready')
      // 后端原文是定位问题的唯一线索，必须带出（本地后端用 FastAPI 的 detail 字段）
      const detail = serverErrorDetail(error, '')
      // H62：`detail` 是服务端/宿主的原文（可能带路径、URL 凭据、甚至 key），
      // 它会进用户可见提示、`api:error` 事件与日志 —— 出口前统一脱敏。
      const safeDetail = redactText(detail)
      const message = safeDetail ? `${base}（${safeDetail}）` : base
      error.message = message
      // 便于上报：只留 status/code/request-id 与脱敏后的正文。
      const summary = summarizeApiError(error)
      if (summary.requestId) {
        ;(error as { __requestId?: string }).__requestId = summary.requestId
      }
      const payload = error.response?.data
      if (payload && typeof payload === 'object') {
        // 注入稳定 code：describeApiError 优先按 code 取本地化文案（与 501 分支同款）
        payload.code = 'local_service_not_ready'
      }
      window.dispatchEvent(new CustomEvent('api:error', { detail: { message } }))
      return Promise.reject(error)
    }

    // 重试决策的分层（CDS v1/06 §6.7 的退避公式不变）：
    //   `retryable === true`  → 服务端说重试有用（如 409 session_busy），就重试，不管状态码；
    //   `retryable === false` → 服务端说重试无用（如参数非法），就**不**重试；
    //   `retryable` 缺失       → 调用方自判，用旧的 429/503 判断（后向兼容）。
    // 无限重试只会把账号打进更深的限流，所以 3 次上限仍是硬约束。
    if (shouldRetryResponse(status, retryable)) {
      const config = error.config as (typeof error.config & { __rateLimitRetry?: number }) | undefined
      const attempt = (config?.__rateLimitRetry ?? 0) + 1
      // H66：`retryable`/状态码只说"再发一次**可能有用**"，不证明"再发一次**没有副作用**"。
      // 只有 GET/HEAD/OPTIONS 或带 `Idempotency-Key` 的非上传请求才真去重放；
      // 其余写请求一律不重放，直接把错误交回调用方（提示仍是"服务繁忙，请稍后再试"，
      // 但**没有**替用户偷偷再派发一次 Agent / 再建一个 session / 再传一遍文件）。
      const replay = requestReplayVerdict(error.config)
      // H68：退避期间若发生认证切换，同样不得重放（旧账号的请求不能带着新账号的 token 出去）。
      if (config && replay.safe && canAutoRetry(attempt) && !isStaleAuthRequest(error.config)) {
        config.__rateLimitRetry = attempt
        const waitMs = resolveResponseWaitMs(
          attempt,
          error.response?.headers?.['retry-after'],
          error.response?.data,
        )
        // 只第一次提示：退避可能长达几十秒，静默会让用户以为界面卡死；
        // 每次重试都弹则是在刷屏。
        if (attempt === 1) {
          window.dispatchEvent(new CustomEvent('api:error', {
            detail: { message: t('errors.server_busy_retrying_automatically_in_n_seconds', { n: Math.ceil(waitMs / 1000) }) },
          }))
        }
        await new Promise(resolve => setTimeout(resolve, waitMs))
        // H68：退避结束后再比对一次 —— 这段等待正是"账号被换掉"最可能的窗口。
        if (isStaleAuthRequest(error.config)) return Promise.reject(error)
        return api.request(config)
      }
      window.dispatchEvent(new CustomEvent('api:error', {
        detail: { message: t('errors.server_busy_please_try_again_later') },
      }))
      return Promise.reject(error)
    }

    // 本地模式：本地后端（desktop-local）第一批只实现 health / auth / models，
    // 其余端点回 501。不给明确提示的话，界面只显示"请求失败"——用户无从知道
    // 这个功能在本地模式下还没做，反而会怀疑是装坏了。
    if (status === 501 && getDeviceMode() === 'local') {
      const message = t('errors.local_mode_feature_unavailable')
      error.message = message
      const detail = error.response?.data
      if (detail && typeof detail === 'object') {
        // 注入稳定 code：describeApiError 优先按 code 取本地化文案（随界面语言切换）
        detail.code = 'local_mode_feature_unavailable'
      }
      window.dispatchEvent(new CustomEvent('api:error', { detail: { message } }))
      return Promise.reject(error)
    }

    if (status === 401) {
      // H68：这是**上一代**凭据的迟到 401（A 已登出、B 已登录）。它的结论只对 A 成立：
      // 既不能清掉 B 的登录态，也不能把 B 送进登录页；连提示都要吞掉 ——
      // 用户刚登录成功却看到"登录已过期"，只会以为自己没登上。
      if (isStaleAuthRequest(error.config)) return Promise.reject(error)
      // 开发环境登录绕过：`?devAuthBypass=1` 会尝试用开发凭据真登录（见 auth.ts
      // initToken）。真的登录失败时这里**保持静默** —— 绕过模式下守卫已放宽、不会
      // 跳转，再弹"登录已失效"只会在一个页面并发十几个请求时刷出十几条同样的提示，
      // 把真实错误盖掉。需要排查时看控制台（initToken 会 warn）。
      if (isDevAuthBypassEnabled()) {
        return Promise.reject(error)
      }

      // 闸门：窗口内已经提示过就不再重复。见 `AUTH_EXPIRED_NOTICE_MS` 上方那段。
      const now = Date.now()
      const alreadyNoticed = now - lastAuthExpiredAt < AUTH_EXPIRED_NOTICE_MS
      lastAuthExpiredAt = now

      // 本地模式没有登录页：token 失效只提示，不清本地会话也不跳 /login
      // （跳过去只会落到本地模式下被拦截的云专属路由）。
      if (getDeviceMode() === 'local') {
        if (!alreadyNoticed) {
          window.dispatchEvent(new CustomEvent('api:error', {
            detail: { message: t('errors.auth_required') },
          }))
        }
        return Promise.reject(error)
      }
      if (alreadyNoticed) return Promise.reject(error)
      // Cookie/token 过期：清本地登录态并跳登录页（团队 Web 模式）。
      //
      // H68：会话失效本身就是一次认证切换 —— 递增代次，让仍在途的请求连同它们的
      // 回调一起作废（否则清完 token 又被一堆并发 401 重复清、重复跳）。
      const expiredGeneration = bumpAuthGeneration('session-expired')
      localStorage.removeItem('user')
      setAuthToken('')
      window.dispatchEvent(new CustomEvent('api:error', {
        detail: { message: t('auth.session_expired_please_sign_in_again') }
      }))
      // 短延迟让 toast 显示后再跳转。
      // 桌面壳是 file:// + hash 路由：写 '/' 会变成 file:///X:/，整页导航会丢 SPA
      // 上下文。Hash 路由必须改 hash。
      setTimeout(() => {
        // 这 500ms 里用户可能已经重新登录：那就不能再把他甩到登录页。
        if (authGeneration !== expiredGeneration) return
        if (window.location.protocol === 'file:') {
          window.location.hash = '#/'
          return
        }
        // 已经在登录页就不再跳，避免多个并发请求各跳一次造成循环。
        if (window.location.pathname === '/login') return
        const redirect = window.location.pathname + window.location.search
        window.location.href = `/login?redirect=${encodeURIComponent(redirect)}`
      }, 500)
    } else if (error.response?.status >= 500) {
      // 触发全局错误事件，App.vue 中的监听器会显示提示。
      // 文案走统一翻译：把后端给出的具体原因一并带出 —— 只显示"服务器错误"会让用户
      // 与运维都无从定位（充值接口的 500 就属于这种）。
      window.dispatchEvent(new CustomEvent('api:error', {
        detail: { message: describeApiError(error) }
      }))
    } else if (error.code === 'ECONNABORTED' || !error.response) {
      // 网络超时或无法连接
      window.dispatchEvent(new CustomEvent('api:error', {
        detail: { message: t('errors.network_connection_failed_please_check_your_network_and_retry') }
      }))
    }
    return Promise.reject(error)
  }
)

// P1-2 文件上传：调用后端 POST /v1/media/upload（multipart）
// 后端返回 { id, name, type, file_url, size }，这里归一化为 ChatAttachment 所需结构
//
// 大文件分流：/v1/media/upload 是单请求流式上传，服务端上限 50MB
//（internal/api/media_upload.go maxInlineUpload）。超过阈值改走 /v1/uploads 分片上传，
// 由服务端合并后落 media_assets，避免超大文件被拒。
const INLINE_UPLOAD_LIMIT = 50 * 1024 * 1024

/**
 * 上传响应里的 `file_url` 必须过**来源与协议**校验（H65）。
 *
 * 这个字段是服务端给的**字符串**，随后会被当成 `<img src>` / `<a href>`。
 * 缺了这一步，"上传成功"就能换来一个 `javascript:` 或指向内网的地址 ——
 * 服务端被攻破/被误配时，前端不该替它兜这个底。
 */
function assertTrustedUploadUrl(raw: unknown): string {
  const url = typeof raw === 'string' ? raw.trim() : ''
  const safe = sanitizeAttachmentUrl(url, {
    selfOrigin: typeof window !== 'undefined' ? window.location?.origin : '',
    trustedOrigins: String(import.meta.env.VITE_MEDIA_TRUSTED_ORIGINS || '')
      .split(',')
      .map(o => o.trim())
      .filter(Boolean),
  })
  if (!safe) {
    throw new Error('invalid media upload response')
  }
  return safe
}

export async function uploadFile(file: File): Promise<{
  id: string
  url: string
  name: string
  size: number
  mimeType: string
}> {
  if (file.size > INLINE_UPLOAD_LIMIT) {
    const { createChunkUpload } = await import('../utils/uploader')
    const handle = await createChunkUpload(file, { purpose: 'media' })
    const done = await handle.done
    if (!done || typeof done.asset_id !== 'string' || !done.asset_id
      || typeof done.file_url !== 'string' || !done.file_url) {
      throw new Error('invalid chunk upload response')
    }
    // H65：分片路径与单请求路径**同一套契约**。两条路各自校验一次，
    // 是因为它们的响应体来自不同 handler，谁也不能替对方背书。
    const chunkUrl = assertTrustedUploadUrl(done.file_url)
    return {
      id: done.asset_id,
      url: chunkUrl,
      name: file.name,
      size: done.size || file.size,
      mimeType: file.type,
    }
  }

  const form = new FormData()
  form.append('file', file)
  // S 修复：不要手动设 multipart Content-Type（会丢 boundary 致 "invalid form"），
  // 让浏览器/axios 自动生成带 boundary 的正确头。
  // H66：上传**不自动重放**。既不用 `__noRetry` 兜底（FormData 本身也会被判为不可重放），
  // 也让"限流时悄悄再传一遍 50MB"这条路径彻底不存在。
  const resp = await api.post('/v1/media/upload', form, { __noRetry: true })
  const envelope = resp.data as { success?: boolean; data?: Record<string, unknown> }
  const d = envelope?.success === true ? envelope.data : undefined
  const id = typeof d?.id === 'string' ? d.id : ''
  const url = typeof d?.file_url === 'string' ? d.file_url : ''
  if (!d || !id || !url) throw new Error('invalid media upload response')
  // H65：缺 ID / file_url 立即失败（**不伪造** ID），且 URL 还要过来源校验。
  const safeUrl = assertTrustedUploadUrl(url)
  const name = typeof d.name === 'string' && d.name
    ? d.name
    : typeof d.filename === 'string' && d.filename ? d.filename : file.name
  const mimeType = typeof d.mime_type === 'string' && d.mime_type
    ? d.mime_type
    : typeof d.contentType === 'string' && d.contentType ? d.contentType : file.type
  return {
    id,
    url: safeUrl,
    name,
    size: Number(d.size) || file.size,
    mimeType,
  }
}

// ── 本地语音转写（POST /v1/audio/transcribe） ──
//
// 为什么不再用浏览器的 Web Speech API：`webkitSpeechRecognition` 的构造器在 Chromium
// 里存在，但**识别后端是 Google 的在线语音服务**，Electron 官方构建不含该服务密钥 ——
// 桌面包里 `start()` 看似成功，随后 `onerror` 报 `network` / `service-not-allowed`，
// 用户看到的是"进入录音态然后失败"。
//
// 现在改成：渲染进程 `MediaRecorder` 录一段音频 → 经网关 `POST /v1/audio/transcribe`
// → 引擎用本机 faster-whisper 离线转写。音频不出这台机器（云端模式下网关也只在
// 本机部署时才有该引擎，见 internal/api/routes_audio.go）。

/** 转写可用性（`GET /v1/audio/availability`，只查依赖与开关，不加载模型）。 */
export interface AudioAvailability {
  available: boolean
  /** 不可用原因（面向用户的中文/后端原文），可用时为空串 */
  reason: string
  /** 将要使用的模型规格（如 `small`） */
  model: string
  /** 模型是否已加载进内存 */
  loaded: boolean
}

/**
 * 探测本机能否做本地语音转写。
 *
 * 失败**不抛**：这是"按钮该不该可点"的前置探测，探测本身失败（网关老版本没有该端点、
 * 离线）与"本机不支持"在界面上应给出同样的结论 —— 按钮不可点，理由写清楚。
 */
export async function getAudioAvailability(): Promise<AudioAvailability> {
  try {
    const resp = await api.get('/v1/audio/availability')
    const d = (resp.data ?? {}) as Partial<AudioAvailability>
    return {
      available: Boolean(d.available),
      reason: typeof d.reason === 'string' ? d.reason : '',
      model: typeof d.model === 'string' ? d.model : '',
      loaded: Boolean(d.loaded),
    }
  } catch (error) {
    return {
      available: false,
      reason: serverErrorDetail(error, ''),
      model: '',
      loaded: false,
    }
  }
}

/**
 * 上传一段录音并取回转写文本。
 *
 * 超时单独放宽到 120s：首次调用要下载/加载模型（数百 MB、数秒到数十秒），加上 CPU
 * 转写本身，默认的 30s 会在"第一次用语音"时**必然**超时 —— 而这个失败看起来像
 * "语音坏了"，实际只是模型还没下完。
 */
export async function transcribeAudio(blob: Blob, language: string): Promise<{
  text: string
  language: string
  duration: number
}> {
  const form = new FormData()
  // 文件名只用于服务端的 MIME 推断；faster-whisper 走容器内解码，扩展名影响很小，
  // 但给一个有意义的默认值便于引擎日志排查（**不含用户输入**）。
  form.append('file', blob, 'voice-input.webm')
  // 空串 = 让模型自动判定语种
  form.append('language', language || '')
  const resp = await api.post('/v1/audio/transcribe', form, { timeout: 120000 })
  const d = (resp.data ?? {}) as { text?: unknown; language?: unknown; duration?: unknown }
  return {
    text: typeof d.text === 'string' ? d.text : '',
    language: typeof d.language === 'string' ? d.language : '',
    duration: Number(d.duration) || 0,
  }
}

// SSE 连接
//
// 为什么是 fetch + ReadableStream 而不是 EventSource：**EventSource 不能设置请求头**，
// 于是这条通道永远带不出 Authorization。打包桌面态的身份是 `POST /v1/auth/session` 换到的
// 本地 JWT（见 internal/api/auth_local_session.go），订阅 `/events` 不带它就是 401/403 ——
// 而 EventSource 的 onerror 在浏览器自动重连之前不会告诉我们原因，前端于是停在「思考中」：
// 既不报错，也不出字。现在 header 带 Bearer、非 2xx 立即失败（`loading` 一定能被清掉）、
// 断线按 Last-Event-ID 续传（网关 header 优先于 query，见 internal/api/events.go:49）。
//
// 遗留：session_id 仍在 URL 查询参数里（服务端有所有权校验，见 events.go）；它会出现在浏览器
// 历史与访问日志里，改 WebSocket 才能消除，本批次不动。
//
// last-event-id 续传（服务端见 internal/broadcast/hub.go + internal/api/events.go）：
//   - 带 session_id 的会话事件先写入 Redis 缓冲流（sse:events:{session}，MAXLEN 200 + 滑动 TTL），
//     SSE 帧带 id: 行；收到即记录，重连时放进 Last-Event-ID 头；
//   - 缺口补发由服务端 XRANGE 完成（hub.ReplayAfter），前端只负责带回"我最后看到哪一条"；
//   - 旧的"交给浏览器原生重连"没有了：fetch 流不会自动重连，retry 由下面自己实现，
//     所以 autoReconnect 的语义不变（连续失败上限到了才 onError）。
export interface SSEConnectionOptions {
  /** 重建连接时携带的最后事件 id（服务端补发该 id 之后缓冲的事件） */
  initialLastEventId?: string
  /** 断线后自动重连（重连携带 Last-Event-ID）；默认 false = 断线立即报错关闭（兼容旧行为） */
  autoReconnect?: boolean
  /** 自动重连的最大连续失败次数，超过后回调 onError 并关闭；默认 3 */
  maxAutoReconnects?: number
  /** 收到带 id 的事件时回调最新 last event id（供调用方持久化以跨轮续传） */
  onLastEventId?: (id: string) => void
  /**
   * 非 message 的命名事件回调（data 原样字符串，已排除 `heartbeat`）。
   *
   * 此前命名事件除心跳外全部静默丢弃，于是服务端排空发出的 `event: server_shutdown`
   * 到不了调用方，重启与普通断网无法区分；不传则维持旧行为。
   */
  onNamedEvent?: (event: string, data: string) => void
    /**
   * 静默看门狗（H69）：超过这么久**一个字节都没收到**（含 `:` 心跳注释）就判定链路已死并重连。
   *
   * 为什么必须有：半开连接（NAT 超时、代理掐长连接、笔记本合盖唤醒）**不会抛错、也不会 EOF** ——
   * `reader.read()` 就那么一直挂着，界面停在"思考中"且没有任何提示。此前只有 EOF/异常会重连，
   * 心跳帧又被 `parseSSEFrame` 当注释丢掉，所以"这段流其实早死了"无从发现。
   * `0`（默认）= 关闭；网关每 15s 发一次 `: ping`（internal/api/events.go），
   * 会话流取 3× 心跳（`SSE_SILENT_TIMEOUT_MS`）即可容忍一次丢包。
   */
  heartbeatTimeoutMs?: number
  /** 后台回来 / 网络恢复时，若已静默超过阈值就**立刻**重连（默认 true，仅看门狗开启时生效） */
  reconnectOnResume?: boolean
}

/**
 * 网关心跳间隔（`internal/api/events.go` 的 pingTimer：15s）。
 *
 * 前端不自己发明节奏：静默阈值是它的整数倍，网关一改这里跟着改。
 */
export const SSE_HEARTBEAT_MS = 15_000

/**
 * 会话流的静默上限：3× 心跳。
 *
 * 2× 就够发现半开连接，但留 1× 余量给"客户端刚好在处理一帧"的那一刻 ——
 * 阈值调得太紧会在健康链路上重连，而每次重连都意味着一次补发与一次 loading 抖动。
 */
export const SSE_SILENT_TIMEOUT_MS = SSE_HEARTBEAT_MS * 3

/** `createSSEConnection` 的返回句柄：调用方只需要 `close()`，且可重复调用。 */
export interface SSEHandle {
  close(): void
}

/**
 * 一帧的传输层元信息（**不影响业务载荷**）。
 *
 * 为什么把它交给 `onMessage`：同一条 `/events` 端点会被**两条**连接订阅（一轮的流 + 会话级
 * 子 Agent 流），两者各有各的续传游标（`Last-Event-ID`）。此前游标只有 `onLastEventId`
 * 一个出口，而它属于"opts"，接入它就得改 opts 的形状 —— 对于只有一条连接的调用方是噪声。
 * 现在帧 id 随帧一起交出去：需要的调用方自己记，不需要的照旧忽略第二个参数。
 */
export interface SSEFrameMeta {
  /** 这一帧的 `id:` 行（空串 = 该帧没有 id，不可用于去重/续传） */
  id: string
}

/** 重连退避：首连失败 0.8s 起，指数增长到 15s，带 ±20% 抖动。 */
const SSE_RECONNECT_BASE_MS = 800
const SSE_RECONNECT_MAX_MS = 15_000

/**
 * 第 n 次重连的等待时间（n 从 1 起）。
 *
 * 固定 1s × 3 次的问题：合盖/隧道里十几秒就把重试耗尽，所有流在 3 秒内被 close，
 * 而服务端仍在跑 —— 用户回来只看到"停在断线前"。退避 + 抖动既给网关重启留时间，
 * 也避免多标签同时重连形成尖峰。
 */
function reconnectDelay(attempt: number): number {
  const base = Math.min(SSE_RECONNECT_BASE_MS * 2 ** Math.max(0, attempt - 1), SSE_RECONNECT_MAX_MS)
  const jitter = base * 0.2
  return Math.round(base - jitter + Math.random() * jitter * 2)
}

/** 解析一帧（`\n\n` 分隔的一段文本）；字段语义按 SSE 规范，与 EventSource 对齐。 */
function parseSSEFrame(frame: string): { data: string; event: string; id: string } {
  let event = ''
  let id = ''
  const dataLines: string[] = []
  for (const line of frame.split('\n')) {
    if (!line || line.startsWith(':')) continue // 空行与 `: comment` 心跳
    const sep = line.indexOf(':')
    const field = sep === -1 ? line : line.slice(0, sep)
    let value = sep === -1 ? '' : line.slice(sep + 1)
    if (value.startsWith(' ')) value = value.slice(1) // 冒号后的那一个空格属于协议
    if (field === 'data') dataLines.push(value)
    else if (field === 'event') event = value
    else if (field === 'id') id = value
    // retry: 与未知字段：忽略（EventSource 也不把它们交给业务）
  }
  return { data: dataLines.join('\n'), event, id }
}

/**
 * 打开通用事件流（`fetch` + `ReadableStream`）。
 *
 * 为什么抽出来：`/events`（会话）与 `/v1/agent/interactions/stream`（跨会话待办）**都**在网关的
 * `authMW` 之后（internal/api/routes_agent.go:106），同一条"带不出 Authorization 就静默 401"的
 * 规则。两边共用一套身份/帧解析/重连/关闭语义，才不会一处修好、另一处继续烂。
 */
export function openEventStream(
  url: string,
  onMessage: (data: unknown, meta: SSEFrameMeta) => void,
  onError?: () => void,
  opts: SSEConnectionOptions = {},
): SSEHandle {
  const {
    initialLastEventId = '', autoReconnect = false, maxAutoReconnects = 8,
    heartbeatTimeoutMs = 0, reconnectOnResume = true,
  } = opts
  const onLastEventId = opts.onLastEventId

  let lastEventId = initialLastEventId
  let closed = false
  let controller: AbortController | null = null
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let failedReconnects = 0
  /** 最近一次**收到字节**的时刻（心跳注释也算）—— 看门狗的唯一依据 */
  let lastActivityAt = Date.now()
  let watchdogTimer: ReturnType<typeof setInterval> | null = null
  /** 看门狗节拍：阈值的三分之一（至少 500ms、至多 5s），既不漏判也不空转 */
  const WATCHDOG_TICK_MS = heartbeatTimeoutMs > 0
    ? Math.max(500, Math.min(Math.floor(heartbeatTimeoutMs / 3), 5000))
    : 0

  /** 静默超时：期间一个字节都没到（半开连接的典型形态） */
  const isSilent = () => heartbeatTimeoutMs > 0 && Date.now() - lastActivityAt >= heartbeatTimeoutMs

  const stopWatchdog = () => {
    if (watchdogTimer !== null) {
      clearInterval(watchdogTimer)
      watchdogTimer = null
    }
  }

  const startWatchdog = () => {
    if (heartbeatTimeoutMs <= 0 || watchdogTimer !== null) return
    watchdogTimer = setInterval(() => {
      if (closed || !isSilent()) return
      // 半开连接不会抛错、也不会 EOF —— 只有"一直收不到字节"能发现它。
      // 走 retry()：重连带 Last-Event-ID，次数上限与既有语义完全一致。
      controller?.abort()
      controller = null
      retry()
    }, WATCHDOG_TICK_MS)
  }

  const requestHeaders = (): Record<string, string> => {
    const headers: Record<string, string> = { Accept: 'text/event-stream' }
    const token = requestToken()
    if (token) headers.Authorization = `Bearer ${token}`
    if (lastEventId) headers['Last-Event-ID'] = lastEventId
    return headers
  }

  const stop = () => {
    closed = true
    stopWatchdog()
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
    if (reconnectOnResume && heartbeatTimeoutMs > 0 && typeof window !== 'undefined') {
      window.removeEventListener('online', onResume)
      if (typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', onVisibility)
      }
    }
    controller?.abort()
    controller = null
  }

  // 真失败只有这一条路径：先关掉（之后的回调一律静默），再通知调用方 ——
  // 调用方的 onError 负责收掉 loading/计时器，所以它**必须**被调到一次。
  const fail = () => {
    if (closed) return
    stop()
    onError?.()
  }

  const retry = () => {
    if (closed) return
    stopWatchdog() // 这条连接的活性探测到此为止；下一次 connect 会重新开
    if (autoReconnect && failedReconnects < maxAutoReconnects) {
      failedReconnects++
      controller = null
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null
        void connect()
      }, reconnectDelay(failedReconnects))
      return
    }
    fail()
  }

  const handleFrame = (frame: string) => {
    const parsed = parseSSEFrame(frame)
    if (parsed.id) {
      // 幂等去重：**同一条逻辑事件会被送达不止一次** —— 多实例下 `RelayEvent` 既写本实例
      // 会话流、又经 Redis 扇出（internal/broadcast/hub.go），每条连接各收一份；断线重连
      // 按 `Last-Event-ID` 补发时，补发窗口与实时推送也天然重叠。服务端只能保证"补发不越界"，
      // "这条我已经处理过"只有客户端知道 —— 判据就是 id 不晚于看过的最后一条。
      // 不去重的后果看得见：正文被拼接两次（`streamBuf += content`）、同一张工具卡/同一条
      // 提示行出现两遍；`tool_result` 还会因为 id 相同而互相覆盖。
      if (!isNewerStreamId(parsed.id, lastEventId)) return
      lastEventId = parsed.id
      onLastEventId?.(parsed.id)
    }
    // 空 data 不派发（规范如此）；**命名事件也不进 onMessage** —— 本地 core 兜底通道发的是
    // `event: heartbeat`（desktop-local/app/api/events.py），旧 EventSource 的 onmessage 同样
    // 收不到它。这里保持一致，否则心跳会变成对话里的幽灵消息。
      if (!parsed.data) return
      if (parsed.event && parsed.event !== 'message') {
          // 服务端排空（`event: server_shutdown`，internal/api/events.go）是主动结束而非故障：
          // 清掉连续失败计数，让随后的 EOF 重连走首连退避；并交给需要感知重启的调用方。
          if (parsed.event === 'server_shutdown') {
              failedReconnects = 0
              opts.onNamedEvent?.(parsed.event, parsed.data)
          }
          return
      }
    try {
      onMessage(JSON.parse(parsed.data), { id: parsed.id })
    } catch {
      // 单帧解析失败不断流（旧实现也是这样吞掉的）
    }
  }

  const connect = async () => {
    if (closed) return
    // 新连接从现在开始计时：刚连上不该被判定为"静默太久"
    lastActivityAt = Date.now()
    controller = new AbortController()
    const active = controller
    let response: Response
    try {
      response = await fetch(url, {
        headers: requestHeaders(),
        signal: active.signal,
        // Web 同源靠 httpOnly cookie；桌面端 file:// 是跨站，cookie 带不过去，身份全在上面那个头
        credentials: isDesktop ? 'same-origin' : 'include',
      })
    } catch {
      if (closed || active.signal.aborted) return // 我们自己关的，不是故障
      retry()
      return
    }
    if (closed) return
    // 非 2xx（401/403/404…）不会自己好：立即失败，别把它拖成「思考中」
    if (!response.ok || !response.body) {
      fail()
      return
    }

    const reader = response.body.getReader()
    const decoder = new TextDecoder()
    let buffer = ''
    // 连上了才开始看门狗：连接阶段的失败由 fetch 自己的错误路径处理
    startWatchdog()
    try {
      for (;;) {
        const { done, value } = await reader.read()
        if (done) break
        // 连上**并且真的收到过字节**才算成功：只看响应头的话，一个"接受连接就立刻收尾、
        // 什么都不发"的端点会把重连上限每次清零 ⇒ 无限重连，而 loading 一直挂着
        // （2026-11-01 写用例时暴露；旧 EventSource 靠浏览器原生重连，同样没有上限）。
        if (value && value.byteLength > 0) {
          failedReconnects = 0
          // 心跳帧（`: ping`）也是"链路还活着"的证据 —— 它在 parseSSEFrame 里被当注释丢掉，
          // 所以活性判定必须做在**字节**这一层（H69）。
          lastActivityAt = Date.now()
        }
        // 在**累计缓冲**上归一 CRLF：跨块的 `\r` + `\n` 也能拼回正确的帧边界
        buffer = (buffer + decoder.decode(value, { stream: true })).replace(/\r\n/g, '\n')
        for (;;) {
          const idx = buffer.indexOf('\n\n')
          if (idx === -1) break
          handleFrame(buffer.slice(0, idx))
          buffer = buffer.slice(idx + 2)
          if (closed) return // 回调里可能已经 close()
        }
      }
    } catch {
      if (closed || active.signal.aborted) return
      retry()
      return
    }
    if (closed) return
    retry() // 服务端收尾/流断开：与 EventSource 的 onerror 同语义（要么续上，要么报错）
  }

  /**
   * 后台回来 / 网络恢复时**立刻**重连。
   *
   * 为什么不能只靠看门狗的那一拍：笔记本合盖 30 分钟后回来，看门狗要等到下一拍才发现；
   * 而 `online` 事件本来就告诉我们"链路换过了"，此刻立刻重连能把这段空窗压到一个往返。
   * 判据仍然是**静默时长**，不是事件本身 —— 健康链路被切前台不该无谓重连（会丢一帧的补发）。
   */
  const onResume = () => {
    if (closed || heartbeatTimeoutMs <= 0) return
    if (!isSilent()) return
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer)
      reconnectTimer = null
    }
    stopWatchdog()
    controller?.abort()
    controller = null
    void connect()
  }
  const onVisibility = () => {
    if (typeof document === 'undefined') return
    if (document.visibilityState === 'visible') onResume()
  }

  if (heartbeatTimeoutMs > 0 && reconnectOnResume && typeof window !== 'undefined') {
    window.addEventListener('online', onResume)
    if (typeof document !== 'undefined') document.addEventListener('visibilitychange', onVisibility)
  }

  void connect()

  return { close: stop }
}

/** 会话事件流：`/events?session_id=…`（身份在 header，见上面那段注释）。 */
export function createSSEConnection(
  sessionId: string,
  onMessage: (data: unknown, meta: SSEFrameMeta) => void,
  onError?: () => void,
  opts: SSEConnectionOptions = {},
): SSEHandle {
  return openEventStream(
    `${API_URL}/events?session_id=${encodeURIComponent(sessionId)}`,
    onMessage,
    onError,
    opts,
  )
}

export default api


// ─────────────────────────────────────────────────────────────
// 六大工作台互联互通 · 市场与媒体签名（2026-08-22）
// ─────────────────────────────────────────────────────────────

// ── 媒体签名 URL（短时效，防裸公开猜测）──
// H67：缓存必须**按身份作用域**隔离（user/tenant/mode/origin）。旧实现只有
// `Map<assetId, {url,exp}>`：换账号后仍然命中上一个身份的签名 URL（签名里带着那个
// 身份的授权主体），登出也不清 —— 已经无权访问的资产会"看起来还能看"。
const signedMediaCache = new MediaUrlCache()
const SIGNED_URL_EXPIRY_MARGIN_MS = MEDIA_CACHE_EXPIRY_MARGIN_MS

/** 刷新缓存作用域：登出/换账号会立刻改变它，从而整体作废缓存。 */
function refreshMediaCacheScope(): void {
  let userId = ''
  let tenantId = ''
  try {
    const stored = JSON.parse(localStorage.getItem('user') || '{}') as {
      id?: unknown
      tenant_id?: unknown
      tenantId?: unknown
    }
    if (typeof stored.id === 'string') userId = stored.id
    const tenant = stored.tenant_id ?? stored.tenantId
    if (typeof tenant === 'string') tenantId = tenant
    else if (typeof tenant === 'number') tenantId = String(tenant)
  } catch {
    // 解析失败 = 没有可信身份：作用域留空，缓存随之清空（宁可重签）。
  }
  signedMediaCache.setScope({
    userId,
    tenantId,
    mode: String((globalThis as { __chironDeviceMode?: string }).__chironDeviceMode || ''),
    origin: API_URL,
  })
}

// 登出/切账号：与 H68 的认证代次围栏共用同一个重置钩子（缓存必须一起作废）。
registerAuthScopedReset(() => {
  signedMediaCache.clear()
})

function signedUrlExpiry(url: string): number {
  try {
    const exp = Number(new URL(url, window.location.origin).searchParams.get('exp'))
    return Number.isFinite(exp) && exp > 0 ? exp * 1000 : 0
  } catch {
    return 0
  }
}

export function invalidateMediaUrl(id: string): void {
  signedMediaCache.invalidate(id)
}

export function isMediaUrlExpired(url: string): boolean {
  const expiry = signedUrlExpiry(url)
  return expiry > 0 && expiry - SIGNED_URL_EXPIRY_MARGIN_MS <= Date.now()
}

export async function signMediaUrl(id: string): Promise<string> {
  const resp = await api.post(`/v1/media/${id}/sign`)
  // 后端返回格式: { success: true, data: { url: "..." } }
  return resp.data?.data?.url || resp.data?.url || ''
}

/**
 * 解析媒体资源为可访问 URL：非 /media/ 前缀(绝对/签名/data:)直接返回；
 * /media/ 公开路径统一改走签名 URL（带 12 分钟本地缓存）。
 */
/**
 * 解析媒体资源为可访问 URL。
 *
 * H67 之后的口径是**默认拒绝**：
 *   1. 站内相对路径（`/media/…`、`/v1/…`）、同源或显式受信任 origin 的 https、
 *      `blob:`、图片类 `data:` —— 可以直接渲染；
 *   2. 其它绝对 URL（典型：**裸 S3 对象 URL**）—— 一律**不交给 renderer**：
 *      私桶里它加载不出来，公开桶里它绕过授权语义（对象地址泄漏即永久可读）。
 *      有资产 id 就走服务端 owner-bound 签名；没有 id 就返回空串（界面按不可用处理）。
 *
 * 签名结果还要过与附件相同的来源校验；缓存按身份作用域隔离（见 utils/mediaUrlCache.ts）。
 */
export async function resolveMediaUrl(
  asset: { id?: string; file_url?: string },
  force = false,
): Promise<string> {
  const f = String(asset?.file_url || '')
  const id = String(asset?.id || '')
  refreshMediaCacheScope()

  const trustedOrigins = String(import.meta.env.VITE_MEDIA_TRUSTED_ORIGINS || '')
    .split(',')
    .map(o => o.trim())
    .filter(Boolean)
  const selfOrigin = typeof window !== 'undefined' ? window.location?.origin : ''
  const renderDirectly = canRenderFileUrlDirectly(f, { selfOrigin, trustedOrigins })

  // 可直接渲染、且不是"需要签名的 /media/ 公开路径" ⇒ 原样返回。
  if (renderDirectly && !f.startsWith('/media/')) return f
  if (!id) {
    // 没有资产 id 就无法兑换签名：给空串，别把裸对象地址发出去。
    return ''
  }

  signedMediaCache.prune()

  const cached = force ? null : signedMediaCache.get(id)
  if (cached) return cached.url

  try {
    const url = await signMediaUrl(id)
    if (!url) throw new Error('empty signed media URL')
    const safe = sanitizeAttachmentUrl(url, { selfOrigin, trustedOrigins })
    if (!safe) throw new Error('untrusted signed media URL')
    const expiry = signedUrlExpiry(safe) || Date.now() + 12 * 60 * 1000
    signedMediaCache.set(id, safe, expiry)
    return safe
  } catch (error) {
    invalidateMediaUrl(id)
    if (force) throw error
    return renderDirectly ? f : ''
  }
}


// ── 模型路由 / 定时自动化（2026-08-23）──
export interface LlmModel {
  provider: string
  name: string
  display_name: string
  context_window: number
}

export async function listModels(): Promise<LlmModel[]> {
  const resp = await api.get('/v1/models')
  // 后端走 OK() 包装：{success, data:{models:[…]}}。此前这里取 `resp.data?.models`
  // **少了一层 .data** → 拿到 undefined → 静默返回空数组 → 对话页的模型下拉永远显示
  // "暂无数据"（而此前后端恰好也是空的，症状完全一致，所以这个 bug 一直被掩盖）。
  // 这里同时兼容「已包装 / 未包装」两种形态，避免再出现"路径取错 = 静默空列表"。
  const d = resp.data?.data ?? resp.data
  return Array.isArray(d?.models) ? d.models : []
}

/** 工作台资源的统一形态（首页"带着工作台能力开对话"用） */
export interface WorkbenchResource {
  id: string
  name: string
}

/** 三个接口的返回外壳不一致（data.knowledge_bases / data.skills / data），且字段命名未必统一：
 *  这里宽松映射，拿不到 id 的条目直接丢弃，避免首页因个别脏数据整块渲染失败。 */
function toWorkbenchResources(raw: unknown): WorkbenchResource[] {
  if (!Array.isArray(raw)) return []
  const out: WorkbenchResource[] = []
  for (const item of raw) {
    const record = item as Record<string, unknown> | null
    const id = typeof record?.id === 'string' && record.id
      ? record.id
      : typeof record?.kb_id === 'string' ? record.kb_id : ''
    if (!id) continue
    const name = typeof record?.name === 'string' && record.name ? record.name : id
    out.push({ id, name })
  }
  return out
}

export async function listKnowledgeBases(): Promise<WorkbenchResource[]> {
  const resp = await api.get('/v1/kb')
  return toWorkbenchResources(resp.data?.data?.knowledge_bases)
}

export async function listSkillResources(): Promise<WorkbenchResource[]> {
  const resp = await api.get('/v1/skills')
  return toWorkbenchResources(resp.data?.data?.skills)
}

/** 发现结果里的一条技能（`GET /v1/skills/discover` 的 local[] / remote[] 元素） */
export interface DiscoveredSkill {
  name: string
  description: string
  version: string
  author: string
  /**
   * **安装地址**（单个技能定义的 JSON 地址）。
   *
   * 注意不是"这条来自哪份目录" —— 目录是数组，`POST /v1/skills/install {url}` 要求
   * 目标是单个技能对象。目录条目没给出地址时这里是空串，前端据此禁用安装按钮，
   * 避免"点了安装、后端回 must be a JSON object"这种假入口。
   */
  source: string
  /** 条目所属目录地址（仅用于展示出处；本地已安装条目没有这个字段） */
  catalogUrl: string
  installed: boolean
}

export interface SkillDiscovery {
  /** 已安装的技能 */
  local: DiscoveredSkill[]
  /** 远端目录里的技能（只有传了 catalogUrl 才非空） */
  remote: DiscoveredSkill[]
}

function toDiscoveredSkills(raw: unknown): DiscoveredSkill[] {
  if (!Array.isArray(raw)) return []
  const out: DiscoveredSkill[] = []
  for (const item of raw) {
    if (!item || typeof item !== 'object') continue
    const rec = item as Record<string, unknown>
    const name = typeof rec.name === 'string' ? rec.name : ''
    if (!name) continue
    out.push({
      name,
      description: typeof rec.description === 'string' ? rec.description : '',
      version: typeof rec.version === 'string' ? rec.version : '',
      author: typeof rec.author === 'string' ? rec.author : '',
      source: typeof rec.source === 'string' ? rec.source : '',
      catalogUrl: typeof rec.catalog_url === 'string' ? rec.catalog_url : '',
      installed: rec.installed === true,
    })
  }
  return out
}

/**
 * 发现技能：不传 `catalogUrl` 只列已安装；传了则额外拉一份远端目录。
 *
 * 两份结果是**并列**的（不是"有远端就没本地"）：前端要靠 `installed` 判断
 * "远端这个我装没装"，这需要同时看到本地列表。
 */
export async function discoverSkills(catalogUrl?: string): Promise<SkillDiscovery> {
  const { data } = await api.get('/v1/skills/discover', {
    params: catalogUrl ? { url: catalogUrl } : undefined,
  })
  const body = data?.data ?? {}
  return {
    local: toDiscoveredSkills(body.local),
    remote: toDiscoveredSkills(body.remote),
  }
}

/**
 * 插件（= MCP server）列表。用于"把插件带进对话"：选中后本次对话只放它提供的
 * 工具（见 python-engine/app/agent/runtime.py 的插件筛选）。
 */
export async function listPlugins(): Promise<WorkbenchResource[]> {
  const resp = await api.get('/v1/plugins')
  return toWorkbenchResources(resp.data?.data)
}

/** 能力注册中心的一条能力（GET /v1/capabilities 的 capabilities[] 元素） */
export interface Capability {
  capability_id: string
  name: string
  description: string
  /** 所属工作台（五大标识的唯一定义见 src/types/workstation.ts） */
  workstation_type: WorkstationType
  /** 能力类型：tool / service / agent / workflow 等 */
  capability_type: string
  tags?: string[]
  status?: string
  version?: string
  stats?: { call_count?: number; success_rate?: number; avg_duration_ms?: number }
}

/**
 * 能力发现（互通的"发现侧"）：五类工作台注册的核心能力。
 *
 * 后端一直挂着真实执行器（app/core/capabilities.py 的 preload_default_capabilities），
 * 但前端此前从未调用 —— 能力注册中心成了死资产。返回体是
 * `{success, count, capabilities: []}`，这里只取数组。
 */
export async function listCapabilities(workstation?: string): Promise<Capability[]> {
  const resp = await api.get('/v1/capabilities', {
    params: workstation ? { workstation } : undefined,
  })
  return Array.isArray(resp.data?.capabilities) ? resp.data.capabilities : []
}

/** 语义搜索能力（按关键词 / 标签 / 描述匹配并排序） */
export async function searchCapabilities(query: string, limit = 20): Promise<Capability[]> {
  const resp = await api.post('/v1/capabilities/search', { query, limit })
  return Array.isArray(resp.data?.capabilities) ? resp.data.capabilities : []
}

/** 引擎当前可用的工具（含插件 / MCP 注入的代理工具），带完整 parameters schema */
export async function listTools(): Promise<ToolInfo[]> {
  const resp = await api.get('/v1/tools')
  return toToolList(resp.data)
}

export async function setAgentVisibility(id: string, visibility: 'private' | 'tenant' | 'public'): Promise<unknown> {
  const resp = await api.put(`/v1/agents/${id}/visibility`, { visibility })
  return resp.data
}

export async function setKBVisibility(id: string, visibility: 'private' | 'tenant' | 'public'): Promise<unknown> {
  const resp = await api.put(`/v1/kb/${id}/visibility`, { visibility })
  return resp.data
}

// ── 工作区 / 网络 / 凭证隔离 ─────────────────────────────────────────────
//
// 三个**独立**属性，不要合并成一个挡位：
//   • workspace_mode：无 / 影子（设备级；影子按项目创建）；
//   • network_policy：default / offline（项目默认 + 会话覆盖）；
//   • credential_policy：standard / isolated（项目默认 + 会话覆盖）。
//
// 这里只定义契约；生效值由网关解析，前端不自行推断。

export type WorkspaceMode = 'none' | 'shadow'
export type NetworkPolicy = 'default' | 'offline'
export type CredentialPolicy = 'standard' | 'isolated'
/**
 * git 自己的网络子命令（clone/fetch/pull/push/…）能不能联网。
 *
 * 独立于 {@link NetworkPolicy}：`offline` 不顺手禁 git，`deny` 也不影响工具外呼。
 * 默认 `allow` —— 历史实现把它硬编码成"永远禁网"，那是缺陷而不是设计。
 */
export type GitNetworkPolicy = 'allow' | 'deny'
export type IsolationInherit = 'inherit'

export interface WorkspaceIsolationSettings {
  workspace_mode: WorkspaceMode
  network_policy: NetworkPolicy
  credential_policy: CredentialPolicy
  /** git 网络命令（独立设置，默认 allow）。 */
  git_network?: GitNetworkPolicy
  /** 管理员配置的影子根目录（D3）；空 = 引擎侧默认。 */
  shadow_root?: string
  /** 换根后留在旧目录里的影子根（不会迁移也不会自动删；UI 提示手动清理）。 */
  previous_shadow_root?: string
}

/** 影子根所在卷的事实（引擎探测；用于告诉管理员"这块盘行不行"）。 */
export interface ShadowVolumeInfo {
  root?: string
  fs?: string
  free_bytes?: number
  total_bytes?: number
  same_volume_as_source?: boolean
  /** none | block-clone | reflink | clonefile */
  cow?: string
  tight_free?: boolean
  notes?: string[]
  config_error?: string
  quota_exceeds_free?: boolean
}

/** 影子根校验结果（保存前调用；不落地任何状态）。 */
export interface ShadowRootCheck {
  ok: boolean
  error?: string
  shadow_root?: string
  volume?: ShadowVolumeInfo
}

/** 影子管理页的一行（`GET /v1/system/workspace-isolation/shadows`）。 */
export interface ShadowUsageItem {
  project_id: string
  real_root: string
  worktree: string
  state: string
  created_at: number
  updated_at: number
  size_bytes: number
  /** 待应用改动数；-1 表示读取失败（不谎报 0）。 */
  changes: number
  busy: boolean
  volume?: ShadowVolumeInfo
}

export interface ShadowUsageList {
  root: string
  volume: ShadowVolumeInfo
  quota_bytes: number
  global_quota_bytes: number
  ttl_seconds: number
  total_bytes: number
  items: ShadowUsageItem[]
}

export interface ShadowSweepResult {
  removed: { project_id: string; reason: string; bytes: number }[]
  freed_bytes: number
}

export interface IsolationEffective {
  workspace_mode: WorkspaceMode
  network_policy: NetworkPolicy
  credential_policy: CredentialPolicy
  git_network?: GitNetworkPolicy
  source_network: string
  source_credentials: string
  source_git_network?: string
  source_workspace: string
}

export interface ProjectIsolation {
  project_id: string
  network_policy: NetworkPolicy | IsolationInherit
  credential_policy: CredentialPolicy | IsolationInherit
  git_network: GitNetworkPolicy | IsolationInherit
  effective: IsolationEffective
}

export interface SessionIsolation {
  session_id: string
  network_policy: NetworkPolicy | null
  credential_policy: CredentialPolicy | null
  git_network: GitNetworkPolicy | null
  effective: IsolationEffective
}

export interface ShadowChange {
  path: string
  kind: 'added' | 'modified' | 'deleted'
  tracked: boolean
  sensitive: boolean
  size: number
}

/** 创建影子时**没进影子**的文件。reason 是后端的机器可读原因，直接展示会读不懂。 */
export interface ShadowSkippedItem {
  path: string
  reason: string
  size: number
}

export interface ShadowStatus {
  state: 'missing' | 'ready' | 'dirty' | 'error' | 'creating'
  project_id: string
  real_root: string
  shadow_root: string
  strategy?: string
  base_commit?: string
  base_head?: string
  base_branch?: string
  credential_policy?: CredentialPolicy
  created_at?: number
  changes: { modified: number; added: number; deleted: number; sensitive: number }
  change_list: ShadowChange[]
  conflicts: string[]
  // 真实仓库的分支/HEAD 与影子基线不一致（逐文件 hash 看不出来的漂移）。
  // 非空时 apply 会被引擎拒绝，需要 force 才算用户显式接受。
  repo_drift?: Record<string, string>
  turn_owner?: string
  // 容量与配额（B2）：bar 上显示占用，超 80% 变色。
  //
  // 两个口径**不能混用**：
  // - `size_bytes` = 逻辑大小（manifest 求和，懒模式下含**未落盘**的 tracked 条目）；
  // - `disk_bytes` = 目录实际占用，与 `usage()`/`list_shadows()`/全局配额同源。
  // 展示"占了我多少盘"必须用 `disk_bytes`：懒模式下两者实测差 80 倍（8.0 MB vs 0.1 MB），
  // 用 `size_bytes` 会让用户以为影子吃满了配额。`over_quota` 也由后端按磁盘口径给出。
  // `disk_bytes` 缺省时（老引擎/老数据）回退到 `size_bytes`。
  size_bytes?: number
  disk_bytes?: number
  quota_bytes?: number
  over_quota?: boolean
  // 创建时**没进影子**的文件：体积超限的 tracked/untracked、符号链接/submodule、读失败。
  // 它们在影子里就是"不存在"，Agent 读不到、构建可能因此失败 —— 必须让用户看见，
  // 否则唯一的现象是"文件莫名其妙不见了"。`items` 最多 200 条（超出只计数）。
  // tracked 的大文件（模型权重、数据集）也走这条：此前它们没有单文件上限，会被计入
  // 配额估算并在超限时让**整个项目**建不了影子。
  // 老引擎/老影子没有这个字段，按"没有跳过"处理。
  skipped?: { total: number; truncated: boolean; items: ShadowSkippedItem[] }
  // 影子里还没进真实仓库的提交数（B3）：>0 时提供"应用并迁移提交"入口。
  unmigrated_commits?: number
  // 创建进度（创建发生在首字之前，靠它把静默期变成可见进度）。
  progress?: { phase?: string; done?: number; total?: number }
  cancelable?: boolean
  // 影子根所在卷的事实（D3）：创建慢/配额兑现不了的根因大多在这里，而不是复制算法。
  volume?: ShadowVolumeInfo
  /**
   * lazy = 懒拷贝（文件按需读、未物化到磁盘，shell 不可用）；
   * full = 全部物化。缺省按 full 处理（老数据）。
   */
  mode?: 'lazy' | 'full'
  busy?: boolean
  workspace_mode?: WorkspaceMode
  network_policy?: NetworkPolicy
}

export interface ShadowSyncResult {
  ok: boolean
  mode?: 'follow' | 'rebase'
  error?: string
  hint?: string
  conflicts?: string[]
  detail?: string
  noop?: boolean
  replayed_commits?: number
  carried_changes?: number
  from?: { head?: string; branch?: string }
  to?: { head?: string; branch?: string }
}

export interface ShadowApplyResult {
  ok: boolean
  error?: string
  applied: string[]
  skipped_sensitive: string[]
  skipped_delete: string[]
  conflicts: string[]
  errors: string[]
  rolled_back: boolean
  // 回滚失败时备份保留的目录：这是人工恢复的唯一入口，必须能展示给用户。
  rollback_backup_dir?: string
  // force=true 生效时，引擎回吐被接受的漂移项。
  forced_drift?: Record<string, string>
  drift?: Record<string, string>
  hint?: string
  // B3：apply 只搬文件内容；影子里 Agent 做过的提交在这里导出成 patch。
  shadow_commits?: number
  patch_dir?: string
  patch_files?: string[]
  // P2：写入真实项目**之前**建的还原点（可在时间线回滚到应用前）。
  pre_apply?: {
    kind: string
    seq: number
    ref_name?: string
    commit_sha?: string
    state?: string
    succeeded?: boolean
    file_count?: number
  } | null
  /** P2：影子基线已失效（真实项目被回滚过）；含原因，前端据此给"重建/丢弃"。 */
  stale?: { reason?: string; at?: number; paths?: string[] } | null
}

/** 影子内提交的迁移（可选动作；会移动真实仓库 HEAD）。 */
export type ShadowMigrateResult = {
  ok: boolean
  error?: string
  commits?: number
  branch?: string
  head?: string
  conflicts?: string[]
  paths?: string[]
  patch_dir?: string
  hint?: string
  detail?: string
}

function unwrapData<T>(payload: unknown): T {
  return ((payload as { data?: T } | undefined)?.data ?? payload) as T
}

/** 只读隔离脉搏：普通账号也能读（`/v1/system/pulse`，不带 admin 权限要求）。 */
export interface SystemPulse {
  workspace_mode: WorkspaceMode
  network_policy: NetworkPolicy
  credential_policy: CredentialPolicy
  git_network: GitNetworkPolicy
}

/** 读本机隔离脉搏（首页/状态条使用）。 */
export async function getSystemPulse(): Promise<SystemPulse> {
  const resp = await api.get('/v1/system/pulse')
  return unwrapData<SystemPulse>(resp.data)
}

export async function getWorkspaceIsolation(): Promise<WorkspaceIsolationSettings> {
  const resp = await api.get('/v1/system/workspace-isolation')
  return unwrapData<WorkspaceIsolationSettings>(resp.data)
}

export async function setWorkspaceIsolation(
  body: Partial<WorkspaceIsolationSettings> & { reason?: string },
): Promise<WorkspaceIsolationSettings> {
  const resp = await api.put('/v1/system/workspace-isolation', body)
  return unwrapData<WorkspaceIsolationSettings>(resp.data)
}

/**
 * 校验影子根（保存前调用）。
 *
 * 卷类型、剩余空间、可写性只有引擎看得见，所以"能不能用"必须问引擎 ——
 * 前端自己拼路径判断只会给出与实际不一致的结论。
 */
export async function checkShadowRoot(
  shadowRoot: string,
  root?: string,
): Promise<ShadowRootCheck> {
  const resp = await api.post('/v1/system/workspace-isolation/shadow-config', {
    shadow_root: shadowRoot,
    root: root || '',
  })
  return unwrapData<ShadowRootCheck>(resp.data)
}

/** 列出所有影子（设置页「影子管理」）。 */
export async function listShadows(): Promise<ShadowUsageList> {
  const resp = await api.get('/v1/system/workspace-isolation/shadows')
  return unwrapData<ShadowUsageList>(resp.data)
}

/** 手动清理影子（TTL 过期且无待应用改动的才删）。 */
export async function sweepShadows(): Promise<ShadowSweepResult> {
  const resp = await api.post('/v1/system/workspace-isolation/shadows/sweep')
  return unwrapData<ShadowSweepResult>(resp.data)
}

export async function getProjectIsolation(projectId: string): Promise<ProjectIsolation> {
  const resp = await api.get(`/v1/session-map/projects/${encodeURIComponent(projectId)}/isolation`)
  return unwrapData<ProjectIsolation>(resp.data)
}

export async function setProjectIsolation(
  projectId: string,
  body: {
    network_policy?: NetworkPolicy | IsolationInherit
    credential_policy?: CredentialPolicy | IsolationInherit
    git_network?: GitNetworkPolicy | IsolationInherit
  },
): Promise<ProjectIsolation> {
  const resp = await api.put(`/v1/session-map/projects/${encodeURIComponent(projectId)}/isolation`, body)
  return unwrapData<ProjectIsolation>(resp.data)
}

export async function getSessionIsolation(sessionId: string): Promise<SessionIsolation> {
  const resp = await api.get(`/v1/sessions/${encodeURIComponent(sessionId)}/isolation`)
  return unwrapData<SessionIsolation>(resp.data)
}

export async function setSessionIsolation(
  sessionId: string,
  body: {
    network_policy?: NetworkPolicy | null
    credential_policy?: CredentialPolicy | null
    git_network?: GitNetworkPolicy | null
  },
): Promise<SessionIsolation> {
  const resp = await api.put(`/v1/sessions/${encodeURIComponent(sessionId)}/isolation`, body)
  return unwrapData<SessionIsolation>(resp.data)
}

export async function getShadowStatus(projectId: string): Promise<ShadowStatus> {
  const resp = await api.get(`/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow`)
  return unwrapData<ShadowStatus>(resp.data)
}

export async function getShadowDiff(
  projectId: string,
  path: string,
): Promise<{
  path: string
  diff: string
  binary?: boolean
  sensitive?: boolean
  /** 文件超过后端上限（MAX_DIFF_BYTES）时不再展开 diff，只给大小。 */
  too_large?: boolean
  size?: number
  limit?: number
}> {
  const resp = await api.get(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/diff`,
    { params: { path } },
  )
  return unwrapData(resp.data)
}

export async function applyShadow(
  projectId: string,
  body: {
    allow_delete?: boolean
    paths?: string[]
    force?: boolean
    /** 还原点建不出来时仍要写入（默认 false：apply 是写真实项目，无回滚路径就中止）。 */
    skip_checkpoint?: boolean
  } = {},
): Promise<ShadowApplyResult> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/apply`,
    body,
  )
  return unwrapData<ShadowApplyResult>(resp.data)
}

/**
 * 把影子基线移动到真实仓库当前 HEAD。
 *
 * `follow` 只更新基线（影子必须干净）；`rebase`（默认）把 agent 改动/提交一起
 * 重放到新 HEAD。冲突时后端整段回滚，影子保持同步前状态。
 */
export async function syncShadow(
  projectId: string,
  body: { mode?: 'follow' | 'rebase' } = {},
): Promise<ShadowSyncResult> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/sync`,
    body,
  )
  return unwrapData<ShadowSyncResult>(resp.data)
}

/** 把懒拷贝影子物化全部（之后 shell 恢复可用）。 */
export async function materializeShadow(
  projectId: string,
): Promise<{ ok: boolean; error?: string; materialized?: number; mode?: string }> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/materialize`,
    {},
  )
  return unwrapData<{ ok: boolean; error?: string; materialized?: number; mode?: string }>(
    resp.data,
  )
}

export async function discardShadow(projectId: string): Promise<{ ok: boolean; error?: string; cancelling?: boolean }> {  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/discard`,
    {},
  )
  return unwrapData(resp.data)
}

export async function rebuildShadow(projectId: string): Promise<{ ok: boolean; shadow_root: string }> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/rebuild`,
    {},
  )
  return unwrapData(resp.data)
}

/**
 * 把影子里未迁移的提交搬到真实仓库当前分支（B3 的可选动作）。
 *
 * 这是 `apply` 的**替代路径**：内容与历史一次到位。已经 apply 过之后调用会被拒绝
 * （`error: 'already_applied'`），因为 cherry-pick 同一批内容会直接中止。
 */
export async function migrateShadowCommits(
  projectId: string,
  body: { force?: boolean } = {},
): Promise<ShadowMigrateResult> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/migrate`,
    body,
  )
  return unwrapData<ShadowMigrateResult>(resp.data)
}

/** 放弃失败的迁移：中止 cherry-pick 并删临时分支（不改真实历史）。 */
export async function abortShadowMigration(
  projectId: string,
): Promise<{ ok: boolean; error?: string; branch?: string }> {
  const resp = await api.post(
    `/v1/session-map/projects/${encodeURIComponent(projectId)}/shadow/migrate/abort`,
    {},
  )
  return unwrapData(resp.data)
}

// ── Super-agent 接管（周期巡检 + 自主推进）──────────────────────────────
//
// 后端分两层，前端的取数方式也必须分两层，不能混：
//
//   • **配置层**（`/v1/superagent/takeovers`、`/settings`）走网关，落在 PG，
//     响应被 `OK()` 包成 `{success, data}`。
//   • **运行时层**（`/status`、`/presence`、`/segment/*`、`/interrupt`）由网关
//     `ForwardRequest` 直通引擎，响应是引擎的**裸 JSON**，没有 `data` 包装。
//
// 把两者当成同一种形状处理，会在运行时端点上取到 `undefined` —— 覆盖层不出现、
// 心跳静默失效，而界面一切正常，是那种"看起来在跑其实没跑"的故障。

/** 单条接管配置。字段与 `internal/api/routes_superagent.go` 的 JSON 标签一一对应。 */
export interface SuperagentTakeover {
  id: string
  /** 更新时不可修改：换会话等于换一条策略 */
  session_id: string
  enabled: boolean
  schedule_kind: 'once' | 'interval'
  /** `once` 模式的触发时刻（ISO 字符串） */
  once_at?: string | null
  /** `interval` 模式的间隔秒数，下限 900 */
  interval_seconds: number
  /** 无人值守的工具授权档位；`yolo` 存进去也会在运行时被降为 `auto` */
  tools_mode: 'ask' | 'auto' | 'yolo' | string
  daily_token_budget: number
  tokens_used_today: number
  budget_day?: string
  last_run_at?: string | null
  /** 上一次判定的结论：`run` / `skip` / `busy` / `user_active` / `idle` … */
  last_verdict?: string
  last_reason?: string
  /** 熔断状态：`""`（正常）/ `errors`（连续失败）/ `budget`（超日预算） */
  melt_state: string
  melt_reason?: string
  cooldown_until?: string | null
  consecutive_failures: number
  created_at?: string | null
  updated_at?: string | null
}

/** 用户级总开关。 */
export interface SuperagentSettings {
  enabled: boolean
  max_sessions: number
  day_token_budget: number
  /** 用户静止多久才认为"可以接管"，分钟 */
  idle_minutes: number
  updated_at?: string | null
}

/** 保存期的软提示（配置成立但可能不符合本意）。 */
export interface SuperagentSaveResult {
  takeover: SuperagentTakeover
  warnings: string[]
}

/** 引擎侧能力与开关。与用户配置无关。 */
export interface SuperagentStatus {
  engine_enabled: boolean
  tick_seconds: number
  max_sessions: number
  min_interval_seconds: number
  max_once_horizon_seconds: number
  presence_ttl_seconds: number
  segment_ttl_seconds: number
  unattended_tools_mode: string
  unsafe_tools_mode: string
}

/** 接管段快照。`known=false` 表示"查不到"，不等于"确认没有接管"。 */
export interface TakeoverSegment {
  active: boolean
  known: boolean
  session_id: string
  takeover_id: string
  started_at?: string | number | null
}

/** 打断结果。`disabled=true` 表示这条一次性任务已彻底关闭。 */
export interface TakeoverInterruptResult {
  ok: boolean
  session_id: string
  stopped_run: boolean
  cooldown_until?: string | null
  disabled: boolean
  note: string
}

/** 解开 `{success, data}` 包装；运行时端点是裸 JSON，原样返回。 */
function unwrap<T>(payload: unknown): T {
  return ((payload as { data?: T } | undefined)?.data ?? payload) as T
}

export async function listTakeovers(options: { silent?: boolean } = {}): Promise<SuperagentTakeover[]> {
  // 默认静默：这条由 `TakeoverOverlay` 每 5 秒轮询一次，失败由调用方维持现状。
  // 走全局提示的话，一次凭据问题就会变成每 5 秒一条 toast。
  const resp = await api.get('/v1/superagent/takeovers', { __silent: options.silent !== false })
  const d = unwrap<SuperagentTakeover[] | null>(resp.data)
  return Array.isArray(d) ? d : []
}

export interface TakeoverDraft {
  session_id: string
  enabled?: boolean
  schedule_kind?: 'once' | 'interval'
  once_at?: string | null
  interval_seconds?: number
  tools_mode?: string
  daily_token_budget?: number
}

/** 新建接管。返回 `warnings` 时必须展示给用户 —— 那些是"你可能是这么想的"。 */
export async function createTakeover(body: TakeoverDraft): Promise<SuperagentSaveResult> {
  const resp = await api.post('/v1/superagent/takeovers', body)
  return unwrap<SuperagentSaveResult>(resp.data)
}

/** 更新接管。`session_id` 传了也不会被采纳（后端忽略）。 */
export async function updateTakeover(
  id: string,
  body: Partial<TakeoverDraft> & { clear_melt?: boolean },
): Promise<SuperagentSaveResult> {
  const resp = await api.put(`/v1/superagent/takeovers/${encodeURIComponent(id)}`, body)
  return unwrap<SuperagentSaveResult>(resp.data)
}

export async function deleteTakeover(id: string): Promise<void> {
  await api.delete(`/v1/superagent/takeovers/${encodeURIComponent(id)}`)
}

export async function getTakeoverSettings(): Promise<SuperagentSettings> {
  const resp = await api.get('/v1/superagent/settings')
  return unwrap<SuperagentSettings>(resp.data)
}

export async function saveTakeoverSettings(
  body: Partial<Omit<SuperagentSettings, 'updated_at'>>,
): Promise<SuperagentSettings> {
  const resp = await api.put('/v1/superagent/settings', body)
  return unwrap<SuperagentSettings>(resp.data)
}

/** 引擎是否愿意巡检。前端必须据此区分"你关了"与"服务器没开"。 */
export async function getSuperagentStatus(): Promise<SuperagentStatus> {
  const resp = await api.get('/v1/superagent/status')
  return unwrap<SuperagentStatus>(resp.data)
}

/**
 * 上报"用户还在这页"。
 *
 * 失败**不抛错**：心跳不该让界面弹窗，下一拍会重试。返回值里的 `ok=false`
 * 只用于内部静默诊断。
 */
export async function reportPresence(): Promise<{ ok: boolean; ttl_seconds: number }> {
  try {
    // `__silent`：心跳是后台行为，401 只说明"当前没有会话"（匿名访客、会话过期），
    // 不该由全局拦截器登出并跳登录页 —— 分享落地页最容易被这一条打飞。
    const resp = await api.post('/v1/superagent/presence', {}, { __silent: true })
    return unwrap<{ ok: boolean; ttl_seconds: number }>(resp.data)
  } catch {
    return { ok: false, ttl_seconds: 0 }
  }
}

/** 查这个会话是否正在被接管。`known=false` 时调用方不得据此断定"没接管"。 */
export async function getTakeoverSegment(
  sessionId: string,
  options: { silent?: boolean } = {},
): Promise<TakeoverSegment> {
  // 与 `listTakeovers` 同理：它是接管段轮询的第二跳，路径一样每 5 秒一次。
  const resp = await api.get(`/v1/superagent/segment/${encodeURIComponent(sessionId)}`, {
    __silent: options.silent !== false,
  })
  return unwrap<TakeoverSegment>(resp.data)
}

/**
 * 打断本次接管。**不做二次确认**：每多一次往返，run 就多改一个文件。
 *
 * 必须与 `POST /v1/agent/interrupt` 一起发（见 `TakeoverOverlay.vue`），
 * 前者取消接管段，后者停掉正在跑的 run —— 只发一个会留下"锁已撤但 run 还在写"。
 */
export async function interruptTakeover(
  sessionId: string,
  takeoverId = '',
  reason = 'user_interrupt',
): Promise<TakeoverInterruptResult> {
  const resp = await api.post('/v1/superagent/interrupt', {
    session_id: sessionId,
    takeover_id: takeoverId,
    reason,
  })
  return unwrap<TakeoverInterruptResult>(resp.data)
}

/**
 * 停掉会话上正在跑的 run。
 *
 * 与 `interruptTakeover` 是**两件不同的事**：这条取消 run（服务端真正停止生成），
 * 那条取消接管段（撤掉锁、写冷却）。打断接管必须两拍齐发 —— 只发前者会留下
 * "段还在、锁还挂着"，只发后者会留下"锁撤了但 run 仍在写文件"。
 *
 * 失败不抛错：run 可能已经自己结束了，那是正常竞态，不是错误。
 */
export async function interruptAgentRun(sessionId: string): Promise<boolean> {
  try {
    await api.post('/v1/agent/interrupt', { session_id: sessionId })
    return true
  } catch {
    return false
  }
}

