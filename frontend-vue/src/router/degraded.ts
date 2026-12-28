/**
 * 降级模式的非阻塞跳转器（与 `schemaMismatch.ts` 同一套思路）。
 *
 * 启动时与每次路由切换后（15s 节流）探一次 `/healthz`；只有网关明确返回
 * `status === "degraded"` 时才把用户送到 `/startup`（启动中心）。正常网关 `/healthz`
 * 是 404、schema 漂移返回 `schema_mismatch`，两者都不会触发本跳转。
 */
import type {Router} from 'vue-router'
import {probeDegradedInfo} from '../api/startup'

export const STARTUP_CENTER_ROUTE = 'StartupCenter'
export const MIN_DEGRADED_PROBE_INTERVAL_MS = 15_000

export interface DegradedWatchDeps {
    /** 探测函数（单测注入） */
    probe?: () => Promise<unknown | null>
    /** 时间源（单测注入） */
    now?: () => number
}

export function setupDegradedWatch(router: Router, deps: DegradedWatchDeps = {}) {
    const probe = deps.probe || probeDegradedInfo
    const now = deps.now || (() => Date.now())

    let inFlight = false
    let lastProbedAt = 0

    const check = (options: { force?: boolean } = {}): void => {
        if (inFlight) return
        const current = router.currentRoute.value.name
        // 已经停在启动中心（页内自己轮询）或 schema 漂移页（优先诊断迁移问题）时不再自动探测
        if (current === STARTUP_CENTER_ROUTE || current === 'SchemaMismatch') return
        if (!options.force && now() - lastProbedAt < MIN_DEGRADED_PROBE_INTERVAL_MS) return

        inFlight = true
        lastProbedAt = now()
        void probe()
            .then(info => {
                inFlight = false
                if (!info) return
                const name = router.currentRoute.value.name
                if (name === STARTUP_CENTER_ROUTE || name === 'SchemaMismatch') return
                void router.replace({name: STARTUP_CENTER_ROUTE})
            })
            .catch(() => {
                inFlight = false
            })
    }

    router.afterEach(() => {
        check()
    })
    check({force: true})

    return {check}
}
