import {afterEach, beforeEach, expect, it, vi} from 'vitest'
import {defineComponent} from 'vue'
import {mount} from '@vue/test-utils'

const api = vi.hoisted(() => ({
    getCollabConfig: vi.fn(),
    getSessionCollaboration: vi.fn(),
    sendCollaborationPresence: vi.fn(),
}))

vi.mock('../../api/collaboration', async (importOriginal) => {
    const actual = await importOriginal<typeof import('../../api/collaboration')>()
    return {...actual, ...api}
})

import {COLLAB_PRESENCE_HEARTBEAT_MS, useSessionCollaboration} from '../useSessionCollaboration'

function collabState(overrides: Record<string, unknown> = {}) {
    return {
        session_id: 's-1',
        enabled: true,
        global_enabled: true,
        role: 'owner',
        can_manage: true,
        owner_id: 'u-1',
        members: [],
        ...overrides,
    }
}

async function flush(times = 8): Promise<void> {
    for (let i = 0; i < times; i++) await Promise.resolve()
}

function mountCollaboration(sessionId: () => string) {
    let access!: ReturnType<typeof useSessionCollaboration>
    const wrapper = mount(defineComponent({
        setup() {
            access = useSessionCollaboration(sessionId)
            return () => null
        },
    }))
    return {access, wrapper}
}

beforeEach(() => {
    vi.useFakeTimers()
    api.getCollabConfig.mockReset()
    api.getSessionCollaboration.mockReset()
    api.sendCollaborationPresence.mockReset()
    api.getCollabConfig.mockResolvedValue({enabled: true, max_members: 50})
    api.getSessionCollaboration.mockResolvedValue(collabState())
    api.sendCollaborationPresence.mockResolvedValue({
        members: [{user_id: 'u-1', state: 'active', last_seen_ms: 1}],
        ttl_seconds: 30,
    })
})

afterEach(() => {
    vi.useRealTimers()
})

it('协作启用时立即上报在场并每 15s 续一次', async () => {
    const {access, wrapper} = mountCollaboration(() => 's-1')
    await flush()

    expect(api.sendCollaborationPresence).toHaveBeenCalledTimes(1)
    expect(api.sendCollaborationPresence).toHaveBeenCalledWith('s-1', 'active')
    expect(access.presence.value).toEqual([{user_id: 'u-1', state: 'active', last_seen_ms: 1}])

    await vi.advanceTimersByTimeAsync(COLLAB_PRESENCE_HEARTBEAT_MS - 1)
    await flush()
    expect(api.sendCollaborationPresence).toHaveBeenCalledTimes(1)

    await vi.advanceTimersByTimeAsync(1)
    await flush()
    expect(api.sendCollaborationPresence).toHaveBeenCalledTimes(2)

    wrapper.unmount()
})

it('会话协作未启用时不上报在场', async () => {
    api.getSessionCollaboration.mockResolvedValue(collabState({enabled: false}))
    const {access, wrapper} = mountCollaboration(() => 's-1')
    await flush()

    expect(api.sendCollaborationPresence).not.toHaveBeenCalled()
    expect(access.presence.value).toEqual([])

    await vi.advanceTimersByTimeAsync(COLLAB_PRESENCE_HEARTBEAT_MS * 2)
    await flush()
    expect(api.sendCollaborationPresence).not.toHaveBeenCalled()

    wrapper.unmount()
})

it('markRevoked 清空在场、停止心跳并收窄能力', async () => {
    const {access, wrapper} = mountCollaboration(() => 's-1')
    await flush()
    expect(api.sendCollaborationPresence).toHaveBeenCalledTimes(1)

    access.markRevoked()
    expect(access.presence.value).toEqual([])
    expect(access.caps.value.read).toBe(false)
    expect(access.caps.value.submit).toBe(false)

    await vi.advanceTimersByTimeAsync(COLLAB_PRESENCE_HEARTBEAT_MS * 2)
    await flush()
    expect(api.sendCollaborationPresence).toHaveBeenCalledTimes(1)

    wrapper.unmount()
})
