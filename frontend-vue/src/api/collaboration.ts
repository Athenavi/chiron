/**
 * 会话协作接口（F11）。
 *
 * 开关默认关闭，权限由后端按「全局开关 + 会话开关 + 成员表」计算；前端只负责展示
 * 服务端返回的角色与能力，不自行推断可管理范围，避免 UI 放开而接口仍拒绝。
 */
import {api} from './index'

export type CollabRole = 'owner' | 'editor' | 'viewer' | string

export interface CollabConfig {
    enabled: boolean
    max_members: number
}

export interface CollabMember {
    user_id: string
    email?: string
    name?: string
    role: CollabRole
    invited_by?: string
    joined_at?: string
    updated_at?: string
}

export interface CollabState {
    session_id: string
    enabled: boolean
    global_enabled: boolean
    role: CollabRole
    can_manage: boolean
    owner_id: string
    members: CollabMember[]
}

export interface CollabPresenceEntry {
    user_id: string
    state: string
    /** 后端 collabPresenceView 字段（毫秒时间戳），不是 updated_at */
    last_seen_ms: number
}

export interface CollabCapabilities {
    read: boolean
    submit: boolean
    cancel: boolean
    writeProject: boolean
    readProject: boolean
    manage: boolean
    presence: boolean
}

const ALL_OFF: CollabCapabilities = {
    read: false,
    submit: false,
    cancel: false,
    writeProject: false,
    readProject: false,
    manage: false,
    presence: false,
}

/** 与服务端 capabilitiesForCollabRole 保持一致；未知角色 fail-closed 全关。 */
export function capabilitiesForCollabRole(role: CollabRole): CollabCapabilities {
    if (role === 'owner') {
        return {
            read: true,
            submit: true,
            cancel: true,
            writeProject: true,
            readProject: true,
            manage: true,
            presence: true
        }
    }
    if (role === 'editor') {
        return {
            read: true,
            submit: true,
            cancel: true,
            writeProject: true,
            readProject: true,
            manage: false,
            presence: true
        }
    }
    if (role === 'viewer') {
        return {
            read: true,
            submit: false,
            cancel: false,
            writeProject: false,
            readProject: true,
            manage: false,
            presence: true
        }
    }
    return {...ALL_OFF}
}

export function collabErrorMessage(err: unknown, fallback: string): string {
    const e = err as { response?: { data?: { error?: string }; status?: number }; message?: string }
    const body = e?.response?.data?.error
    if (typeof body === 'string' && body.trim()) return body
    if (e?.response?.status === 403) return '403 Forbidden'
    if (typeof e?.message === 'string' && e.message) return e.message
    return fallback
}

function unwrap<T>(payload: unknown): T {
    const body = payload as { data?: T } | T
    if (body && typeof body === 'object' && 'data' in (body as Record<string, unknown>)) {
        return (body as { data: T }).data
    }
    return body as T
}

export async function getCollabConfig(): Promise<CollabConfig> {
    const {data} = await api.get('/v1/collab/config')
    const cfg = unwrap<Partial<CollabConfig>>(data) ?? {}
    return {enabled: cfg.enabled === true, max_members: Number(cfg.max_members ?? 50) || 50}
}

export async function getSessionCollaboration(sessionId: string): Promise<CollabState> {
    const {data} = await api.get(`/v1/conversations/${encodeURIComponent(sessionId)}/collaboration`)
    return unwrap<CollabState>(data)
}

export async function updateSessionCollaboration(sessionId: string, enabled: boolean): Promise<CollabState> {
    const {data} = await api.put(`/v1/conversations/${encodeURIComponent(sessionId)}/collaboration`, {enabled})
    return unwrap<CollabState>(data)
}

export async function addSessionMember(
    sessionId: string,
    input: { email?: string; user_id?: string; role: 'editor' | 'viewer' },
): Promise<CollabState> {
    const {data} = await api.post(
        `/v1/conversations/${encodeURIComponent(sessionId)}/collaboration/members`,
        input,
    )
    return unwrap<CollabState>(data)
}

export async function updateSessionMemberRole(
    sessionId: string,
    userId: string,
    role: 'editor' | 'viewer',
): Promise<CollabState> {
    const {data} = await api.patch(
        `/v1/conversations/${encodeURIComponent(sessionId)}/collaboration/members/${encodeURIComponent(userId)}`,
        {role},
    )
    return unwrap<CollabState>(data)
}

export async function removeSessionMember(sessionId: string, userId: string): Promise<CollabState> {
    const {data} = await api.delete(
        `/v1/conversations/${encodeURIComponent(sessionId)}/collaboration/members/${encodeURIComponent(userId)}`,
    )
    return unwrap<CollabState>(data)
}

export async function leaveSessionCollaboration(sessionId: string): Promise<void> {
    await api.delete(`/v1/conversations/${encodeURIComponent(sessionId)}/collaboration/members/me`)
}

export async function sendCollaborationPresence(
    sessionId: string,
    state: 'active' | 'idle',
): Promise<{ members: CollabPresenceEntry[]; ttl_seconds: number }> {
    const {data} = await api.post(
        `/v1/conversations/${encodeURIComponent(sessionId)}/collaboration/presence`,
        {state},
    )
    return unwrap(data)
}
