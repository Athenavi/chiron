/**
 * 当前会话的协作状态。
 *
 * 只读态以服务端返回的角色为准；只有「已确认是 viewer/非成员」才关闭输入，
 * 新建会话尚未加载或查询暂时失败时不提前锁死输入框（真实权限仍由后端强制）。
 */
import {computed, onMounted, onUnmounted, ref, watch, type ComputedRef, type Ref} from 'vue'
import {
    capabilitiesForCollabRole,
    getCollabConfig,
    getSessionCollaboration,
    type CollabCapabilities,
    type CollabConfig,
    type CollabState,
} from '@/api/collaboration'

export interface SessionCollaborationAccess {
    state: Ref<CollabState | null>
    config: Ref<CollabConfig>
    caps: ComputedRef<CollabCapabilities>
    loading: Ref<boolean>
    error: Ref<string>
    refresh: () => Promise<void>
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
    let seq = 0

    async function refresh(): Promise<void> {
        const sid = sessionId()
        const mine = ++seq
        if (!sid) {
            state.value = null
            error.value = ''
            loading.value = false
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
        } catch (err) {
            if (mine !== seq || sid !== sessionId()) return
            state.value = null
            error.value = err instanceof Error ? err.message : String(err)
        } finally {
            if (mine === seq) loading.value = false
        }
    }

    const caps = computed<CollabCapabilities>(() => {
        if (!sessionId()) return {...OPEN_CAPS}
        const st = state.value
        if (!st || !st.role) return {...OPEN_CAPS}
        return capabilitiesForCollabRole(st.role)
    })

    function onOnline(): void {
        void refresh()
    }

    function onVisible(): void {
        if (document.visibilityState === 'visible') void refresh()
    }

    watch(sessionId, () => {
        void refresh()
    }, {immediate: true})

    onMounted(() => {
        window.addEventListener('online', onOnline)
        document.addEventListener('visibilitychange', onVisible)
    })
    onUnmounted(() => {
        seq++
        window.removeEventListener('online', onOnline)
        document.removeEventListener('visibilitychange', onVisible)
    })

    return {state, config, caps, loading, error, refresh}
}
