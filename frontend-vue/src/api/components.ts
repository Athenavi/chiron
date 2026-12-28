/**
 * 本地组件管理控制面 API（网关 `/v1/admin/components*`）。
 *
 * 网关按管理员权限鉴权，再代理到桌面主进程的 loopback 控制通道（团队模式返回
 * managedBy=external 的只读清单）。本模块只负责类型、请求与解包。
 */
import {api} from './index'

export type ComponentConfigValue = string | number | boolean | null

export interface ManagedComponentLastError {
    code?: string
    message?: string
    hint?: string
    retryable?: boolean
    at?: string
    stderrTail?: string
}

export interface ManagedComponentSelfHeal {
    restarts?: number
    crashesInWindow?: number
    gaveUp?: boolean
    reason?: string
}

export interface ManagedComponentConfigField {
    key: string
    env?: string
    type: 'number' | 'boolean' | 'string' | string
    default?: unknown
    min?: number
    max?: number
    requiresRestart?: boolean
}

export interface ManagedComponent {
    id: string
    kind?: string
    optional?: boolean
    managedBy?: string
    portPolicy?: string
    installed?: boolean | null
    version?: string | null
    state?: string
    desiredState?: string
    port?: number
    pid?: number | null
    baseUrl?: string
    lastError?: ManagedComponentLastError | null
    selfHeal?: ManagedComponentSelfHeal | null
    /** 主进程控制通道返回的可执行动作；外部托管清单用 availableActions（为空） */
    actions?: string[]
    availableActions?: string[]
    configSchema?: ManagedComponentConfigField[]
    restartNeeded?: boolean
}

export interface ManagedComponentList {
    managedBy: string
    components: ManagedComponent[]
}

export interface ManagedComponentEvent {
    seq?: number
    at?: string
    componentId?: string
    type?: string
    message?: string
}

export interface ManagedComponentConfig {
    componentId?: string
    managedBy?: string
    config: Record<string, ComponentConfigValue>
    schema: ManagedComponentConfigField[]
    restartNeeded?: boolean
}

export interface ManagedComponentLogs {
    componentId?: string
    managedBy?: string
    lines: string[]
    text?: string
}

function unwrap<T>(res: unknown): T {
    const envelope = (res as { data?: unknown } | null)?.data
    if (envelope && typeof envelope === 'object' && 'data' in envelope) {
        return (envelope as { data?: unknown }).data as T
    }
    return envelope as T
}

function normalizeConfigValue(raw: unknown): ComponentConfigValue {
    if (typeof raw === 'string' || typeof raw === 'number' || typeof raw === 'boolean' || raw === null) {
        return raw
    }
    return null
}

function normalizeConfig(data: Partial<ManagedComponentConfig> | undefined): ManagedComponentConfig {
    const config: Record<string, ComponentConfigValue> = {}
    const raw = data?.config && typeof data.config === 'object' ? data.config : {}
    for (const [key, value] of Object.entries(raw)) config[key] = normalizeConfigValue(value)
    return {
        componentId: data?.componentId,
        managedBy: data?.managedBy,
        config,
        schema: Array.isArray(data?.schema) ? data.schema : [],
        restartNeeded: Boolean(data?.restartNeeded),
    }
}

export async function fetchManagedComponents(): Promise<ManagedComponentList> {
    const res = await api.get('/v1/admin/components', {timeout: 10000})
    const data = unwrap<Partial<ManagedComponentList> | null>(res)
    return {
        managedBy: typeof data?.managedBy === 'string' ? data.managedBy : '',
        components: Array.isArray(data?.components) ? data.components : [],
    }
}

export async function componentAction(
    id: string,
    action: string,
    body: Record<string, unknown> = {},
): Promise<{ component?: ManagedComponent }> {
    const res = await api.post(
        `/v1/admin/components/${encodeURIComponent(id)}/${encodeURIComponent(action)}`,
        body,
        {timeout: 140000},
    )
    const data = unwrap<{ component?: ManagedComponent } | null>(res)
    return data && typeof data === 'object' ? data : {}
}

export async function fetchComponentConfig(id: string): Promise<ManagedComponentConfig> {
    const res = await api.get(`/v1/admin/components/${encodeURIComponent(id)}/config`, {timeout: 10000})
    return normalizeConfig(unwrap<Partial<ManagedComponentConfig> | null>(res) || undefined)
}

export async function saveComponentConfig(
    id: string,
    values: Record<string, ComponentConfigValue>,
): Promise<ManagedComponentConfig> {
    const res = await api.put(`/v1/admin/components/${encodeURIComponent(id)}/config`, values, {
        timeout: 15000,
    })
    return normalizeConfig(unwrap<Partial<ManagedComponentConfig> | null>(res) || undefined)
}

export async function fetchComponentLogs(id: string, tail = 200): Promise<ManagedComponentLogs> {
    const res = await api.get(`/v1/admin/components/${encodeURIComponent(id)}/logs`, {
        params: {tail},
        timeout: 10000,
    })
    const data = unwrap<Partial<ManagedComponentLogs> | null>(res)
    return {
        componentId: data?.componentId,
        managedBy: data?.managedBy,
        lines: Array.isArray(data?.lines) ? data.lines : [],
        text: typeof data?.text === 'string' ? data.text : undefined,
    }
}

export async function fetchComponentEvents(since = 0): Promise<ManagedComponentEvent[]> {
    const res = await api.get('/v1/admin/components/events', {params: {since}, timeout: 10000})
    const data = unwrap<{ events?: ManagedComponentEvent[] } | null>(res)
    return Array.isArray(data?.events) ? data.events : []
}
