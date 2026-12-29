import {afterEach, beforeEach, describe, expect, it, vi} from 'vitest'
import {flushPromises, mount} from '@vue/test-utils'

import BrowserViewPanel from '../BrowserViewPanel.vue'

/**
 * 面板的交互契约：
 * - 地址栏显示主进程推来的真实页面地址（视图的空白标记不显示）；
 * - 用户改地址/点后退前进刷新，命令走同一个 browserView 桥；
 * - 状态推送要实时反映到输入框与按钮可用性。
 */
type StateListener = (state: Record<string, unknown>) => void

function installBridge(overrides: Record<string, unknown> = {}) {
    const listeners: StateListener[] = []
    const bridge = {
            attach: vi.fn().mockResolvedValue({attached: true, webContentsId: 1}),
            setBounds: vi.fn().mockResolvedValue(true),
            setVisible: vi.fn().mockResolvedValue(true),
            detach: vi.fn().mockResolvedValue(true),
            setNetworkPolicy: vi.fn().mockResolvedValue(true),
            status: vi.fn().mockResolvedValue({attached: true, webContentsId: 1, url: ''}),
            navigate: vi.fn().mockResolvedValue({url: 'https://example.org'}),
            back: vi.fn().mockResolvedValue(true),
            forward: vi.fn().mockResolvedValue(true),
            reload: vi.fn().mockResolvedValue(true),
            getState: vi.fn().mockResolvedValue({
                url: 'about:blank#chiron-browser-view',
                title: '',
                loading: false,
                canGoBack: false,
                canGoForward: false,
            }),
            onState: vi.fn((cb: StateListener) => {
                listeners.push(cb)
                return () => {
                    const index = listeners.indexOf(cb)
                    if (index >= 0) listeners.splice(index, 1)
                }
            }),
            ...overrides,
        }
    ;(window as unknown as { chironDesktop?: unknown }).chironDesktop = {browserView: bridge}
    return {
        bridge,
        push: (state: Record<string, unknown>) => listeners.forEach(cb => cb(state)),
        listenerCount: () => listeners.length,
    }
}

function addressInput(wrapper: ReturnType<typeof mount>): HTMLInputElement {
    return wrapper.get('input.bvp-address-input').element as HTMLInputElement
}

afterEach(() => {
    delete (window as unknown as { chironDesktop?: unknown }).chironDesktop
})

describe('BrowserViewPanel（内嵌浏览器面板）', () => {
    it('空白标记不显示在地址栏，状态推送后实时更新地址与按钮可用性', async () => {
        const {bridge, push} = installBridge()
        const wrapper = mount(BrowserViewPanel, {props: {visible: false}})
        await flushPromises()

        expect(bridge.getState).toHaveBeenCalled()
        expect(addressInput(wrapper).value).toBe('')

        push({
            url: 'https://example.com/a',
            title: 'Example',
            loading: false,
            canGoBack: true,
            canGoForward: false,
        })
        await flushPromises()

        expect(addressInput(wrapper).value).toBe('https://example.com/a')
        const icons = wrapper.findAll('.bvp-icon')
        expect(icons[0].attributes('disabled')).toBeUndefined()
        expect(icons[1].attributes('disabled')).toBeDefined()

        await icons[0].trigger('click')
        await flushPromises()
        expect(bridge.back).toHaveBeenCalledTimes(1)
    })

    it('提交地址时补全 https:// 并调用主进程导航；失败时显示原因', async () => {
        const {bridge} = installBridge()
        const wrapper = mount(BrowserViewPanel, {props: {visible: false}})
        await flushPromises()

        const input = wrapper.get('input.bvp-address-input')
        await input.setValue('example.org')
        await wrapper.get('form.bvp-address').trigger('submit')
        await flushPromises()
        expect(bridge.navigate).toHaveBeenCalledWith('https://example.org')

        bridge.navigate.mockRejectedValueOnce(new Error('不允许导航到该地址：javascript:alert(1)'))
        await input.setValue('javascript:alert(1)')
        await wrapper.get('form.bvp-address').trigger('submit')
        await flushPromises()
        expect(wrapper.text()).toContain('不允许导航到该地址')
    })

    it('卸载时取消状态订阅，并触发关闭事件', async () => {
        const {listenerCount} = installBridge()
        const wrapper = mount(BrowserViewPanel, {props: {visible: false}})
        await flushPromises()
        expect(listenerCount()).toBe(1)

        await wrapper.get('button.bvp-close').trigger('click')
        expect(wrapper.emitted('close')).toHaveLength(1)

        wrapper.unmount()
        expect(listenerCount()).toBe(0)
    })
})

describe('BrowserViewPanel 宽度拖拽', () => {
    const BASE_WIDTH = 400
    const WIDTH_KEY = 'chiron:browser-panel-width:v1'
    let rectSpy: ReturnType<typeof vi.spyOn>

    beforeEach(() => {
        localStorage.clear()
        rectSpy = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockReturnValue({
            width: BASE_WIDTH, height: 600, top: 0, left: 0, right: BASE_WIDTH, bottom: 600, x: 0, y: 0,
            toJSON: () => ({}),
        } as DOMRect)
    })

    afterEach(() => {
        rectSpy.mockRestore()
        localStorage.clear()
        document.body.innerHTML = ''
    })

    async function firePointer(el: Element, type: string, clientX: number) {
        const ev = new MouseEvent(type, {bubbles: true, cancelable: true})
        Object.defineProperty(ev, 'clientX', {value: clientX})
        Object.defineProperty(ev, 'pointerId', {value: 1})
        el.dispatchEvent(ev)
        await flushPromises()
    }

    it('默认有宽度，拖动手柄可调整并持久化，双击恢复默认', async () => {
        installBridge()
        const wrapper = mount(BrowserViewPanel, {
            attachTo: document.body,
            props: {visible: false, handleSide: 'right'},
        })
        await flushPromises()
        const pane = wrapper.get('.bvp').element as HTMLElement
        expect(pane.style.width).toBe('420px')

        const handle = wrapper.get('.bvp-resize').element
        await firePointer(handle, 'pointerdown', 500)
        await firePointer(handle, 'pointermove', 560)
        expect(pane.style.width).toBe(`${BASE_WIDTH + 60}px`)
        expect(localStorage.getItem(WIDTH_KEY)).toBeNull()
        await firePointer(handle, 'pointerup', 560)
        expect(localStorage.getItem(WIDTH_KEY)).toBe(String(BASE_WIDTH + 60))

        await wrapper.get('.bvp-resize').trigger('dblclick')
        expect(pane.style.width).toBe('420px')
        expect(localStorage.getItem(WIDTH_KEY)).toBeNull()
    })

    it('左侧手柄方向相反', async () => {
        installBridge()
        const wrapper = mount(BrowserViewPanel, {
            attachTo: document.body,
            props: {visible: false, handleSide: 'left'},
        })
        await flushPromises()
        const handle = wrapper.get('.bvp-resize').element
        await firePointer(handle, 'pointerdown', 500)
        await firePointer(handle, 'pointermove', 440)
        await firePointer(handle, 'pointerup', 440)
        expect(localStorage.getItem(WIDTH_KEY)).toBe(String(BASE_WIDTH + 60))
    })

    it('有本地记忆时渲染即恢复宽度', async () => {
        installBridge()
        localStorage.setItem(WIDTH_KEY, '520')
        const wrapper = mount(BrowserViewPanel, {
            attachTo: document.body,
            props: {visible: false},
        })
        await flushPromises()
        expect((wrapper.get('.bvp').element as HTMLElement).style.width).toBe('520px')
    })

    it('拖拽期间隐藏原生视图，松手后恢复可见并同步新矩形', async () => {
        const {bridge} = installBridge()
        const wrapper = mount(BrowserViewPanel, {
            attachTo: document.body,
            props: {visible: true, handleSide: 'right'},
        })
        await flushPromises()
        bridge.setVisible.mockClear()
        bridge.setBounds.mockClear()
        const pane = wrapper.get('.bvp').element as HTMLElement
        const handle = wrapper.get('.bvp-resize').element

        await firePointer(handle, 'pointerdown', 500)
        expect(bridge.setVisible).toHaveBeenCalledWith(false)

        await firePointer(handle, 'pointermove', 560)
        expect(pane.style.width).toBe(`${BASE_WIDTH + 60}px`)
        await firePointer(handle, 'pointerup', 560)

        await new Promise<void>((resolve) => requestAnimationFrame(() => resolve()))
        await flushPromises()
        expect(bridge.setVisible).toHaveBeenLastCalledWith(true)
        expect(bridge.setBounds).toHaveBeenCalled()

        wrapper.unmount()
    })
})
