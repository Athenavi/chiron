import {describe, it, expect, vi, beforeEach} from 'vitest'
import {mount, flushPromises} from '@vue/test-utils'

/**
 * 组件管理面板：总览 + 每组件页签（状态/操作/配置/日志/事件）。
 *
 * 用真实 ant-design-vue 组件 + 真实 i18n，只 mock 控制面 API 与 auth store：
 * 重点防止「页面看起来正常但按钮不调用接口 / 配置保存不提示重启 / 外部托管模式仍
 * 给出可点按钮」这类接线回归。
 */
const apiMock = vi.hoisted(() => ({
    fetchManagedComponents: vi.fn(),
    fetchComponentEvents: vi.fn(),
    fetchComponentConfig: vi.fn(),
    saveComponentConfig: vi.fn(),
    fetchComponentLogs: vi.fn(),
    componentAction: vi.fn(),
}))

const authMock = vi.hoisted(() => ({isAdmin: true}))
vi.mock('../../../stores/auth', () => ({useAuthStore: () => authMock}))
vi.mock('../../../api/components', () => apiMock)

const messageMock = vi.hoisted(() => ({success: vi.fn(), error: vi.fn()}))
vi.mock('ant-design-vue', async importOriginal => {
    const actual = await importOriginal<typeof import('ant-design-vue')>()
    return {...actual, message: messageMock}
})

// antd Tabs 走 responsiveObserve，jsdom 没有 matchMedia。
if (!window.matchMedia) {
    window.matchMedia = ((query: string) => ({
        matches: false,
        media: query,
        onchange: null,
        addListener: () => {
        },
        removeListener: () => {
        },
        addEventListener: () => {
        },
        removeEventListener: () => {
        },
        dispatchEvent: () => false,
    })) as unknown as typeof window.matchMedia
}

import ComponentsPanel from '../ComponentsPanel.vue'
import {i18n} from '../../../i18n'

const tr = (key: string, args?: Record<string, unknown>): string =>
    (i18n.global as unknown as { t: (k: string, a?: Record<string, unknown>) => string }).t(key, args)

function mountPanel() {
    return mount(ComponentsPanel, {global: {plugins: [i18n]}})
}

function normalizeText(text: string): string {
    // 两个汉字的按钮会被 ant-design-vue 自动插入空格（"重启" → "重 启"），比较前去掉空白。
    return text.replace(/\s+/g, '')
}

function buttonTexts(wrapper: ReturnType<typeof mountPanel>): string[] {
    return wrapper.findAll('button').map(button => normalizeText(button.text()))
}

function findButton(wrapper: ReturnType<typeof mountPanel>, text: string) {
    return wrapper.findAll('button').find(button => normalizeText(button.text()) === normalizeText(text))
}

function baseComponents() {
    return [
        {
            id: 'knowledge-service',
            kind: 'service',
            managedBy: 'local-controller',
            installed: true,
            version: null,
            state: 'running',
            desiredState: 'running',
            port: 8123,
            pid: 4321,
            selfHeal: {restarts: 2, gaveUp: true, reason: '连续重启失败，已停止自愈'},
            lastError: {code: 'port_occupied', message: '端口 9200 已被占用', hint: '释放端口后重试', retryable: false},
            actions: ['start', 'stop', 'restart', 'self-heal-reset'],
            configSchema: [{key: 'summaryConcurrency', env: 'KNOWLEDGE_SUMMARY_CONCURRENCY', type: 'number'}],
        },
        {
            id: 'pageindex',
            kind: 'package',
            managedBy: 'local-controller',
            installed: false,
            version: '',
            state: 'not_installed',
            desiredState: 'stopped',
            port: 0,
            pid: null,
            selfHeal: {restarts: 0, gaveUp: false, reason: ''},
            lastError: null,
            actions: ['install', 'start', 'stop', 'restart', 'uninstall', 'self-heal-reset'],
            configSchema: [],
        },
    ]
}

beforeEach(() => {
    authMock.isAdmin = true
    vi.clearAllMocks()
    apiMock.fetchManagedComponents.mockResolvedValue({
        managedBy: 'local-controller',
        components: baseComponents(),
    })
    apiMock.fetchComponentEvents.mockResolvedValue([
        {
            seq: 1,
            at: '2026-12-28T10:00:00Z',
            componentId: 'knowledge-service',
            type: 'started',
            message: 'knowledge-service started',
        },
    ])
    apiMock.fetchComponentConfig.mockImplementation(async (id: string) => ({
        componentId: id,
        managedBy: 'local-controller',
        config: id === 'knowledge-service' ? {summaryConcurrency: 8} : {},
        schema:
            id === 'knowledge-service'
                ? [
                    {
                        key: 'summaryConcurrency',
                        env: 'KNOWLEDGE_SUMMARY_CONCURRENCY',
                        type: 'number',
                        default: 4,
                        min: 1,
                        max: 64,
                        requiresRestart: true,
                    },
                ]
                : [],
        restartNeeded: false,
    }))
    apiMock.fetchComponentLogs.mockResolvedValue({
        componentId: 'knowledge-service',
        lines: ['line-1', 'line-2'],
        text: 'line-1\nline-2',
    })
    apiMock.componentAction.mockResolvedValue({component: {id: 'knowledge-service', state: 'running'}})
    apiMock.saveComponentConfig.mockImplementation(async (id: string, values: Record<string, unknown>) => ({
        componentId: id,
        managedBy: 'local-controller',
        config: values,
        schema: [{key: 'summaryConcurrency', type: 'number'}],
        restartNeeded: true,
    }))
})

describe('ComponentsPanel', () => {
    it('显示总览、失败原因，并在进入组件页签时加载配置、日志与事件', async () => {
        const wrapper = mountPanel()
        await flushPromises()

        expect(apiMock.fetchManagedComponents).toHaveBeenCalledTimes(1)
        expect(wrapper.text()).toContain(tr('settings.components_item_knowledge_service'))
        expect(wrapper.text()).toContain('port_occupied')
        expect(wrapper.text()).toContain('端口 9200 已被占用')
        expect(wrapper.text()).toContain(tr('settings.components_status_not_installed'))

        const openButtons = wrapper.findAll('button').filter(button => normalizeText(button.text()) === normalizeText(tr('settings.components_open')))
        expect(openButtons.length).toBe(2)
        await openButtons[0].trigger('click')
        await flushPromises()

        expect(apiMock.fetchComponentConfig).toHaveBeenCalledWith('knowledge-service')
        expect(apiMock.fetchComponentLogs).toHaveBeenCalledWith('knowledge-service', 200)
        expect(wrapper.text()).toContain('line-1')
        expect(wrapper.text()).toContain('knowledge-service started')
        expect(wrapper.text()).toContain(tr('settings.components_self_heal_gave_up', {reason: '连续重启失败，已停止自愈'}))
        expect(wrapper.text()).toContain(tr('settings.components_cfg_knowledge_service_summary_concurrency'))
    })

    it('操作按钮调用控制面接口并提示成功', async () => {
        const wrapper = mountPanel()
        await flushPromises()
        const openButtons = wrapper.findAll('button').filter(button => normalizeText(button.text()) === normalizeText(tr('settings.components_open')))
        await openButtons[0].trigger('click')
        await flushPromises()

        const restart = findButton(wrapper, tr('settings.components_restart'))
        expect(restart).toBeTruthy()
        await restart!.trigger('click')
        await flushPromises()
        expect(apiMock.componentAction).toHaveBeenCalledWith('knowledge-service', 'restart')
        expect(messageMock.success).toHaveBeenCalledWith(tr('settings.components_action_success'))

        const stop = findButton(wrapper, tr('settings.components_stop'))
        await stop!.trigger('click')
        await flushPromises()
        expect(apiMock.componentAction).toHaveBeenCalledWith('knowledge-service', 'stop')

        const reset = findButton(wrapper, tr('settings.components_self_heal_reset'))
        expect(reset).toBeTruthy()
        await reset!.trigger('click')
        await flushPromises()
        expect(apiMock.componentAction).toHaveBeenCalledWith('knowledge-service', 'self-heal-reset')

        // 包组件：未安装时给出「安装」并调用 install
        await openButtons[1].trigger('click')
        await flushPromises()
        const install = findButton(wrapper, tr('settings.components_install'))
        expect(install).toBeTruthy()
        await install!.trigger('click')
        await flushPromises()
        expect(apiMock.componentAction).toHaveBeenCalledWith('pageindex', 'install')
    })

    it('操作失败时展示后端错误原因并提示错误', async () => {
        apiMock.componentAction.mockRejectedValueOnce({
            response: {
                status: 409,
                data: {error: '端口 9200 已被占用', code: 'port_occupied', hint: '先释放占用进程再重试'},
            },
        })
        const wrapper = mountPanel()
        await flushPromises()
        const openButtons = wrapper.findAll('button').filter(button => normalizeText(button.text()) === normalizeText(tr('settings.components_open')))
        await openButtons[0].trigger('click')
        await flushPromises()

        const stop = findButton(wrapper, tr('settings.components_stop'))
        await stop!.trigger('click')
        await flushPromises()
        expect(messageMock.error).toHaveBeenCalledWith(expect.stringContaining('端口 9200 已被占用'))
        expect(wrapper.text()).toContain('port_occupied')
        // Go 控制面透传的 hint 也要出现在操作失败提示里
        expect(wrapper.text()).toContain('先释放占用进程再重试')
    })

    it('保存配置调用 PUT；需要重启时展示并提示「需要重启生效」', async () => {
        const wrapper = mountPanel()
        await flushPromises()
        const openButtons = wrapper.findAll('button').filter(button => normalizeText(button.text()) === normalizeText(tr('settings.components_open')))
        await openButtons[0].trigger('click')
        await flushPromises()

        const save = findButton(wrapper, tr('settings.components_config_save'))
        expect(save).toBeTruthy()
        await save!.trigger('click')
        await flushPromises()
        expect(apiMock.saveComponentConfig).toHaveBeenCalledWith('knowledge-service', {summaryConcurrency: 8})
        expect(messageMock.success).toHaveBeenCalledWith(tr('settings.components_config_restart_needed'))
        expect(wrapper.text()).toContain(tr('settings.components_config_restart_needed'))
    })

    it('外部托管模式只读：显示托管说明且不给出操作按钮', async () => {
        apiMock.fetchManagedComponents.mockResolvedValue({
            managedBy: 'external',
            components: [
                {
                    id: 'knowledge-service',
                    kind: 'service',
                    managedBy: 'external',
                    installed: null,
                    state: 'unknown',
                    desiredState: 'unknown',
                    port: 0,
                    pid: null,
                    selfHeal: {restarts: 0, gaveUp: false, reason: ''},
                    lastError: null,
                    actions: [],
                    availableActions: [],
                    configSchema: [],
                },
            ],
        })
        const wrapper = mountPanel()
        await flushPromises()
        expect(wrapper.text()).toContain(tr('settings.components_managed_external'))

        const openButtons = wrapper.findAll('button').filter(button => normalizeText(button.text()) === normalizeText(tr('settings.components_open')))
        await openButtons[0].trigger('click')
        await flushPromises()
        expect(wrapper.text()).toContain(tr('settings.components_external_hint'))
        expect(buttonTexts(wrapper)).not.toContain(normalizeText(tr('settings.components_start')))
        expect(buttonTexts(wrapper)).not.toContain(normalizeText(tr('settings.components_stop')))
        expect(buttonTexts(wrapper)).not.toContain(normalizeText(tr('settings.components_restart')))
    })

    it('非管理员不拉取数据，只显示无权限说明', async () => {
        authMock.isAdmin = false
        const wrapper = mountPanel()
        await flushPromises()
        expect(apiMock.fetchManagedComponents).not.toHaveBeenCalled()
        expect(wrapper.text()).toContain(tr('settings.components_admin_only'))
    })
})
