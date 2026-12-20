/** IM 机器人连接（N15）：凭据写入即单向，响应永不包含 secret。 */
import { api } from './index'

export type IMProvider = 'feishu' | 'dingtalk' | 'qq' | 'weixin'
export type IMDomain = 'feishu' | 'lark' | 'dingtalk' | 'qq' | 'weixin'

export interface IMConnectionConfig {
  app_id?: string
  mode?: string
  project_id?: string
  model?: string
  provider?: string
  tools_mode?: 'ask' | 'auto' | 'yolo' | string
  persona_id?: string
  locale?: string
  require_mention?: boolean
  allow_groups?: boolean
  group_ids?: string[]
  webhook_port?: number
}

export interface IMConnection {
  id: string
  provider: IMProvider
  domain: IMDomain
  label: string
  enabled: boolean
  status: string
  config: IMConnectionConfig
  owner_bound: boolean
  owner_display_name?: string
  bound_at?: string
  has_secret: boolean
  last_error?: string
  last_connected_at?: string
}

export interface IMConnectionInput {
  provider: IMProvider
  domain: IMDomain
  label: string
  enabled?: boolean
  config: IMConnectionConfig
  secret: {
    app_secret?: string
    client_secret?: string
    verification_token?: string
    /** 钉钉 Webhook 模式：自定义机器人地址（含 access_token） */
    webhook_url?: string
    /** 钉钉 Webhook 模式：加签密钥（可选） */
    sign_secret?: string
  }
}

function normalize(raw: Record<string, unknown>): IMConnection {
  return {
    id: String(raw.id ?? ''),
    provider: String(raw.provider ?? 'feishu') as IMProvider,
    domain: String(raw.domain ?? 'feishu') as IMDomain,
    label: String(raw.label ?? ''),
    enabled: !!raw.enabled,
    status: String(raw.status ?? 'disabled'),
    config: (raw.config ?? {}) as IMConnectionConfig,
    owner_bound: !!raw.owner_bound,
    owner_display_name: typeof raw.owner_display_name === 'string' ? raw.owner_display_name : undefined,
    bound_at: typeof raw.bound_at === 'string' ? raw.bound_at : undefined,
    has_secret: !!raw.has_secret,
    last_error: typeof raw.last_error === 'string' ? raw.last_error : undefined,
    last_connected_at: typeof raw.last_connected_at === 'string' ? raw.last_connected_at : undefined,
  }
}

export async function listIMConnections(): Promise<IMConnection[]> {
  const { data } = await api.get('/v1/im/connections')
  const list = data?.data?.connections
  return Array.isArray(list) ? list.map(normalize) : []
}

export async function createIMConnection(body: IMConnectionInput): Promise<IMConnection> {
  const { data } = await api.post('/v1/im/connections', body)
  return normalize((data?.data ?? {}) as Record<string, unknown>)
}

export async function updateIMConnection(
  id: string,
  body: { label?: string; enabled?: boolean; config?: IMConnectionConfig },
): Promise<IMConnection> {
  const { data } = await api.patch(`/v1/im/connections/${encodeURIComponent(id)}`, body)
  return normalize((data?.data ?? {}) as Record<string, unknown>)
}

export async function deleteIMConnection(id: string): Promise<void> {
  await api.delete(`/v1/im/connections/${encodeURIComponent(id)}`)
}

export async function rotateIMSecret(id: string, secret: { app_secret?: string; client_secret?: string; verification_token?: string }): Promise<void> {
  await api.post(`/v1/im/connections/${encodeURIComponent(id)}/rotate`, { secret })
}

export async function issueBindCode(id: string): Promise<{ code: string; expires_at: string; instruction: string }> {
  const { data } = await api.post(`/v1/im/connections/${encodeURIComponent(id)}/bind-code`)
  const p = data?.data ?? {}
  return {
    code: String(p.code ?? ''),
    expires_at: String(p.expires_at ?? ''),
    instruction: String(p.instruction ?? ''),
  }
}

export async function unbindIMOwner(id: string): Promise<void> {
  await api.post(`/v1/im/connections/${encodeURIComponent(id)}/unbind`)
}

export async function testIMConnection(id: string): Promise<void> {
  await api.post(`/v1/im/connections/${encodeURIComponent(id)}/test`)
}

export interface IMChat {
  ConnectionID: string
  RemoteChatID: string
  ThreadID: string
  ChatType: string
  SessionID: string
  ProjectID: string
  LastActiveAt: string
}

export async function listIMChats(id: string): Promise<IMChat[]> {
  const { data } = await api.get(`/v1/im/connections/${encodeURIComponent(id)}/chats`)
  const list = data?.data?.chats
  return Array.isArray(list) ? list : []
}

export interface WeixinLoginStart {
  session_key: string
  qrcode: string
  qr_url: string
  expires_at: string
}

export async function startWeixinLogin(label: string, config: IMConnectionConfig): Promise<WeixinLoginStart> {
  const { data } = await api.post('/v1/im/weixin/login/start', { label, config })
  const p = data?.data ?? {}
  return {
    session_key: String(p.session_key ?? ''),
    qrcode: String(p.qrcode ?? ''),
    qr_url: String(p.qr_url ?? ''),
    expires_at: String(p.expires_at ?? ''),
  }
}

export async function pollWeixinLogin(sessionKey: string): Promise<{ status: string; connection?: IMConnection }> {
  const { data } = await api.post('/v1/im/weixin/login/poll', { session_key: sessionKey })
  const p = data?.data ?? {}
  return {
    status: String(p.status ?? ''),
    connection: p.connection ? normalize(p.connection as Record<string, unknown>) : undefined,
  }
}

export interface FeishuRegistrationStart {
  session_key: string
  qr_url: string
  expires_at: string
}

/** 飞书/Lark 扫码一键创建应用：返回可直接渲染成二维码的链接。 */
export async function startFeishuRegistration(
  label: string,
  domain: IMDomain,
  config: IMConnectionConfig,
): Promise<FeishuRegistrationStart> {
  const { data } = await api.post('/v1/im/feishu/registration/start', { label, domain, config })
  const p = data?.data ?? {}
  return {
    session_key: String(p.session_key ?? ''),
    qr_url: String(p.qr_url ?? ''),
    expires_at: String(p.expires_at ?? ''),
  }
}

export async function pollFeishuRegistration(
  sessionKey: string,
): Promise<{ status: string; error?: string; connection?: IMConnection }> {
  const { data } = await api.post('/v1/im/feishu/registration/poll', { session_key: sessionKey })
  const p = data?.data ?? {}
  return {
    status: String(p.status ?? ''),
    error: typeof p.error === 'string' ? p.error : undefined,
    connection: p.connection ? normalize(p.connection as Record<string, unknown>) : undefined,
  }
}

export interface IMBotProfile {
  agent_id: string
  name: string
  description: string
  system_prompt: string
  tools: unknown[]
  skills: string[]
  plugins: string[]
  kb_ids: string[]
  model: string
  provider: string
  temperature: number
  mode: string
  output_style: string
  language: string
  reasoning_language: string
  effort: string
  tools_mode: string
  persona_id: string
  max_turns: number
  timeout_seconds: number
  tools_locked: boolean
  skills_locked: boolean
  plugins_locked: boolean
}

export interface IMBotProfileResponse {
  connection: IMConnection
  profile: IMBotProfile
}

function normalizeProfile(raw: Record<string, unknown>): IMBotProfile {
  return {
    agent_id: String(raw.agent_id ?? ''),
    name: String(raw.name ?? ''),
    description: String(raw.description ?? ''),
    system_prompt: String(raw.system_prompt ?? ''),
    tools: Array.isArray(raw.tools) ? raw.tools : [],
    skills: Array.isArray(raw.skills) ? raw.skills.map(String) : [],
    plugins: Array.isArray(raw.plugins) ? raw.plugins.map(String) : [],
    kb_ids: Array.isArray(raw.kb_ids) ? raw.kb_ids.map(String) : [],
    model: String(raw.model ?? ''),
    provider: String(raw.provider ?? ''),
    temperature: Number(raw.temperature ?? 0) || 0,
    mode: String(raw.mode ?? 'normal'),
    output_style: String(raw.output_style ?? 'default'),
    language: String(raw.language ?? 'auto'),
    reasoning_language: String(raw.reasoning_language ?? 'auto'),
    effort: String(raw.effort ?? ''),
      tools_mode: String(raw.tools_mode ?? 'yolo'),
    persona_id: String(raw.persona_id ?? ''),
    max_turns: Number(raw.max_turns ?? 40) || 40,
    timeout_seconds: Number(raw.timeout_seconds ?? 120) || 120,
    tools_locked: !!raw.tools_locked,
    skills_locked: !!raw.skills_locked,
    plugins_locked: !!raw.plugins_locked,
  }
}

export async function getIMBotProfile(connectionId: string): Promise<IMBotProfileResponse> {
  const { data } = await api.get(`/v1/im/connections/${encodeURIComponent(connectionId)}/profile`)
  const p = data?.data ?? {}
  return {
    connection: normalize((p.connection ?? {}) as Record<string, unknown>),
    profile: normalizeProfile((p.profile ?? {}) as Record<string, unknown>),
  }
}

export async function updateIMBotProfile(connectionId: string, body: IMBotProfile): Promise<IMBotProfileResponse> {
  const { data } = await api.put(
    `/v1/im/connections/${encodeURIComponent(connectionId)}/profile`,
    body,
  )
  const p = data?.data ?? {}
  return {
    connection: normalize((p.connection ?? {}) as Record<string, unknown>),
    profile: normalizeProfile((p.profile ?? {}) as Record<string, unknown>),
  }
}
