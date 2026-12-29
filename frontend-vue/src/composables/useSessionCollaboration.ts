/**
 * 当前会话的协作状态与在场心跳。
 *
 * 只读态以服务端返回的角色为准；只有「已确认是 viewer/非成员」才关闭输入，
 * 新建会话尚未加载或查询暂时失败时不提前锁死输入框（真实权限仍由后端强制）。
 * 在场（presence）只是 UI 提示，不是安全边界：心跳失败静默，权限永远由后端每次请求重查。
 */
import {computed, onMounted, onUnmounted, ref, watch, type ComputedRef, type Ref} from 'vue'
import {
    capabilitiesForCollabRole,
    getCollabConfig,
    getSessionCollaboration,
    sendCollaborationPresence,
    type CollabCapabilities,
    type CollabConfig,
    type CollabPresenceEntry,
    type CollabState,
} from '@/api/collaboration'

/** 在场心跳间隔：服务端 TTL 30s，15s 一次可容忍丢一次心跳。 */
export const COLLAB_PRESENCE_HEARTBEAT_MS = 15_000

export interface SessionCollaborationAccess {
    state: Ref<CollabState | null>
    config: Ref<CollabConfig>
    caps: ComputedRef<CollabCapabilities>
    loading: Ref<boolean>
    error: Ref<string>
    /** 服务端在场列表（30s 内有心跳的成员）；会话协作未启用时为空。 */
    presence: Ref<CollabPresenceEntry[]>
    refresh: () => Promise<void>
    /**
     * 服务端明确告知本连接已无权读取该会话（SSE `collab_revoked`）：立即收窄为只读。
     * 与“查询暂时失败”区分——撤销是服务端的结论，不能因下一次刷新随之 404/403
     * 而回落到未加载时的 OPEN_CAPS。
     */
    markRevoked: () => void
}

const OPEN_CAPS: CollabCapabilities = {
    read: true,
    submit: true,
    cancel: true,
    writeProject: true,
    readProject: true,
    manage: true,
    presence: true,
}

export function useSessionCollaboration(sessionId: () => string): SessionCollaborationAccess {
    const state = ref<CollabState | null>(null)
    const config = ref<CollabConfig>({enabled: false, max_members: 50})
    const loading = ref(false)
    const error = ref('')
    const denied = ref(false)
    const presence = ref<CollabPresenceEntry[]>([])
    let seq = 0
    let presenceTimer: ReturnType<typeof setInterval> | null = null
    let presenceSid = ''
    let presenceInFlight = false

    function stopPresenceHeartbeat(): void {
        if (presenceTimer !== null) {
            clearInterval(presenceTimer)
            presenceTimer = null
        }
        presenceSid = ''
        presenceInFlight = false
    }

    function clearPresence(): void {
        stopPresenceHeartbeat()
        presence.value = []
    }

    function presenceHeartbeatEnabled(): boolean {
        const st = state.value
        return Boolean(sessionId() && st && st.enabled && st.global_enabled && !denied.value)
    }

    async function sendPresenceNow(sid: string): Promise<void> {
        if (!sid || sid !== sessionId() || denied.value || presenceInFlight) return
        presenceInFlight = true
        try {
            const next = document.visibilityState === 'hidden' ? 'idle' : 'active'
            const res = await sendCollaborationPresence(sid, next)
            if (sid !== sessionId() || denied.value) return
            presence.value = Array.isArray(res?.members) ? res.members : []
        } catch {
            // best-effort：上报失败不打扰用户；后端按 TTL 自动让过期在场消失。
        } finally {
            presenceInFlight = false
        }
    }

    function syncPresenceHeartbeat(): void {
        if (!presenceHeartbeatEnabled()) {
            clearPresence()
            return
        }
        const sid = sessionId()
        if (presenceTimer !== null && presenceSid === sid) return
        stopPresenceHeartbeat()
        presenceSid = sid
        void sendPresenceNow(sid)
        presenceTimer = setInterval(() => {
            void sendPresenceNow(sid)
        }, COLLAB_PRESENCE_HEARTBEAT_MS)
    }

    function markRevoked(): void {
        denied.value = true
        state.value = null
        loading.value = false
        clearPresence()
    }

    async function refresh(): Promise<void> {
        const sid = sessionId()
        const mine = ++seq
        if (!sid) {
            state.value = null
            error.value = ''
            loading.value = false
            denied.value = false
            clearPresence()
            return
        }
        loading.value = true
        error.value = ''
        try {
            const cfg = await getCollabConfig()
            if (mine !== seq || sid !== sessionId()) return
            config.value = cfg
            // 全局协作关闭不等于 owner 只读：仍取会话状态以拿到 owner 身份；失败时不锁 owner。
            const st = await getSessionCollaboration(sid)
            if (mine !== seq || sid !== sessionId()) return
            state.value = st
            denied.value = false
            syncPresenceHeartbeat()
        } catch (err) {
            if (mine !== seq || sid !== sessionId()) return
            state.value = null
            error.value = err instanceof Error ? err.message : String(err)
            clearPresence()
        } finally {
            if (mine === seq) loading.value = false
        }
    }

    const caps = computed<CollabCapabilities>(() => {
        if (!sessionId()) return {...OPEN_CAPS}
        if (denied.value) return capabilitiesForCollabRole('')
        const st = state.value
        if (!st || !st.role) return {...OPEN_CAPS}
        return capabilitiesForCollabRole(st.role)
    })

    function onOnline(): void {
        void refresh()
    }

    function onVisible(): void {
        if (document.visibilityState === 'visible') {
            void refresh()
        } else if (presenceTimer !== null) {
            // 切到后台立即报一次 idle，别让对方白等 15s。
            void sendPresenceNow(sessionId())
        }
    }

    watch(sessionId, () => {
        clearPresence()
        denied.value = false
        void refresh()
    }, {immediate: true})

    onMounted(() => {
        window.addEventListener('online', onOnline)
        document.addEventListener('visibilitychange', onVisible)
    })
    onUnmounted(() => {
        seq++
        stopPresenceHeartbeat()
        window.removeEventListener('online', onOnline)
        document.removeEventListener('visibilitychange', onVisible)
    })

    return {state, config, caps, loading, error, presence, refresh, markRevoked}
}
