/**
 * 降级模式探测（网关 `GET /healthz`）。
 *
 * 网关在 PostgreSQL 不可用（且 DEGRADED_MODE=true / 被桌面壳强制降级）时只提供最小
 * 服务：`/healthz` 返回 200 + `{status:"degraded", postgres, redis, reasons}`，业务接口
 * 全部 503。这个模块把 `/healthz` 的 degraded 响应解析出来，交给路由守卫把用户送到
 * 「启动中心」（/startup）查看原因、重试并使用组件管理。
 *
 * 与 schemaMismatch 相同：只认明确的 `status === "degraded"`，其它（404、超时、schema
 * 漂移）一律视为"不是降级"。`/healthz` 返回 200，不会被 api 客户端的 503 重试逻辑拖慢。
 */
import {api} from './index'

export const DEGRADED_STATUS = 'degraded'
export const DEGRADED_PROBE_TIMEOUT_MS = 4000

export interface DegradedInfo {
    status: string
    degraded: boolean
    postgres?: string
    redis?: string
    reasons: Record<string, string>
}

/** 解析 `/healthz` 响应；不是 degraded 就返回 null（纯函数，便于单测）。 */
export function parseDegradedInfo(payload: unknown): DegradedInfo | null {
    if (!payload || typeof payload !== 'object') return null
    const data = payload as Record<string, unknown>
    if (data.status !== DEGRADED_STATUS) return null
    const reasons: Record<string, string> = {}
    if (data.reasons && typeof data.reasons === 'object' && !Array.isArray(data.reasons)) {
        for (const [key, value] of Object.entries(data.reasons as Record<string, unknown>)) {
            if (typeof value === 'string' && value) reasons[key] = value
        }
    }
    return {
        status: DEGRADED_STATUS,
        degraded: data.degraded !== false,
        postgres: typeof data.postgres === 'string' ? data.postgres : undefined,
        redis: typeof data.redis === 'string' ? data.redis : undefined,
        reasons,
    }
}

/** 探一次网关是否处在降级模式。任何失败都返回 null（= 没发现降级）。 */
export async function probeDegradedInfo(
    timeoutMs: number = DEGRADED_PROBE_TIMEOUT_MS,
): Promise<DegradedInfo | null> {
    try {
        const res = await api.get('/healthz', {
            timeout: timeoutMs,
            validateStatus: () => true,
            headers: {'Cache-Control': 'no-cache', Pragma: 'no-cache'},
        })
        return parseDegradedInfo(res?.data)
    } catch {
        return null
    }
}
