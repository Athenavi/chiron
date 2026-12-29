/**
 * 组合（Composition）API —— S1 预览。
 *
 * 开关关闭时端点返回 404：`listCompositions` 捕获后返回空列表，调用方回落到静态
 * `normal`/`code` 选项（与现状逐字节一致）。切换由服务端解析并落会话三列，前端只传
 * `composition_id`，不携带 revision/kernel/fingerprint。
 */
import {api} from './index'

export interface CompositionDiagnostic {
    code: string
    message: string
    ref: string
}

export interface CompositionEntry {
    id: string
    ok: boolean
    name: string
    description: string
    revision: number
    source: string
    kernel: string
    tool_count: number
    outdated: boolean
    diagnostics: CompositionDiagnostic[]
}

export interface SessionCompositionResult {
    ok: boolean
    session_id: string
    composition_id: string
    composition_revision: number
    kernel: string
    fingerprint: string
    outdated: boolean
}

function str(v: unknown): string {
    return typeof v === 'string' ? v : ''
}

function toEntry(raw: unknown): CompositionEntry {
    const r = (raw ?? {}) as Record<string, unknown>
    const diags = Array.isArray(r.diagnostics) ? r.diagnostics : []
    return {
        id: str(r.id),
        ok: r.ok === true,
        name: str(r.name),
        description: str(r.description),
        revision: typeof r.revision === 'number' ? r.revision : 0,
        source: str(r.source),
        kernel: str(r.kernel),
        tool_count: typeof r.tool_count === 'number' ? r.tool_count : 0,
        outdated: r.outdated === true,
        diagnostics: diags.map(d => {
            const item = (d ?? {}) as Record<string, unknown>
            return {code: str(item.code), message: str(item.message), ref: str(item.ref)}
        }),
    }
}

/** 当前用户可见的组合目录；开关关闭（404）或响应形状不符时返回空列表。 */
export async function listCompositions(): Promise<CompositionEntry[]> {
    try {
        const res = await api.get('/v1/compositions')
        const d = res.data?.data ?? res.data
        const list = d?.compositions
        if (!Array.isArray(list)) return []
        return list.map(toEntry).filter(e => e.id)
    } catch {
        return []
    }
}

/** 为会话选择/切换组合（仅空闲会话；忙碌时服务端返回 409 `composition_locked`）。 */
export async function putSessionComposition(
    sessionId: string,
    compositionId: string,
): Promise<SessionCompositionResult> {
    const res = await api.put(`/v1/sessions/${encodeURIComponent(sessionId)}/composition`, {
        composition_id: compositionId,
    })
    const d = res.data?.data ?? res.data
    return d as SessionCompositionResult
}
