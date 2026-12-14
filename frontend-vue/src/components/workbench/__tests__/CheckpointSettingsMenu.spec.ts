/**
 * CheckpointSettingsMenu 的契约。
 *
 * 这个入口的存在理由：检查点偏好决定**回滚时会顺手做什么**（自动 stage / 执行
 * 仓库 filter / 采集哪些元数据）。用户改它时不一定会打开时间线，所以工作台标题栏
 * 必须有一个等价入口 —— 但它必须与时间线读写**同一份**设置，并且保存后以服务端
 * 返回值为准。
 *
 * 这里钉三件事：
 *  1. 没有项目时不发请求（项目级设置不能被"全局"误写）；
 *  2. 加载出的四个字段都能看见、能改；
 *  3. 保存时把多行文本拆成数组、空行/空白被裁掉，且回填服务端返回的规格化结果。
 */
import { describe, it, expect, beforeEach, vi } from 'vitest'
import { mount } from '@vue/test-utils'

const net = vi.hoisted(() => ({
  settingsCalls: [] as string[],
  saveCalls: [] as Array<{ id: string; settings: Record<string, unknown> }>,
  settings: {} as Record<string, unknown>,
  /** 可让读取一直悬着，用来构造切项目竞态 */
  pending: false,
  /** 下一次读取直接失败（验证"读失败不冒充已读到"） */
  failNext: false,
  resolvers: [] as Array<(v: unknown) => void>,
}))

vi.mock('../../../api/checkpoints', () => ({
  getCheckpointSettings: (id: string) => {
    net.settingsCalls.push(id)
    if (net.failNext) {
      net.failNext = false
      return Promise.reject(new Error('boom'))
    }
    if (!net.pending) return Promise.resolve(net.settings)
    return new Promise(resolve => {
      net.resolvers.push(resolve)
    })
  },
  saveCheckpointSettings: async (id: string, next: Record<string, unknown>) => {
    net.saveCalls.push({ id, settings: next })
    return next
  },
}))

const notifyMock = vi.hoisted(() => ({
  success: vi.fn(),
  error: vi.fn(),
  warning: vi.fn(),
  info: vi.fn(),
}))

vi.mock('../../../utils/notify', () => ({ notify: notifyMock }))

const flush = () => new Promise(r => setTimeout(r, 0))

import CheckpointSettingsMenu from '../CheckpointSettingsMenu.vue'

function settings(over: Record<string, unknown> = {}) {
  return {
    index_mode: 'ask',
    trust_filters: false,
    extra_blacklist: ['.env'],
    metadata_tier: 2,
    ...over,
  }
}

beforeEach(() => {
  net.settingsCalls.length = 0
  net.saveCalls.length = 0
  net.settings = settings()
  net.pending = false
  net.failNext = false
  net.resolvers.length = 0
  notifyMock.success.mockClear()
  notifyMock.error.mockClear()
})

describe('检查点设置入口', () => {
  it('没有项目时不显示入口也不发请求', async () => {
    const wrapper = mount(CheckpointSettingsMenu, { props: { projectId: '' } })
    await flush()

    expect(wrapper.find('.cp-set-trigger').exists()).toBe(false)
    expect(net.settingsCalls).toHaveLength(0)
  })

  it('展示服务端读到的四个字段', async () => {
    const wrapper = mount(CheckpointSettingsMenu, { props: { projectId: 'p1' } })
    await flush()
    expect(net.settingsCalls).toEqual(['p1'])

    await wrapper.find('.cp-set-trigger').trigger('click')
    await flush()

    const panel = wrapper.find('.cp-set-panel')
    expect(panel.exists()).toBe(true)
    // index_mode / metadata_tier 两个下拉，文案与当前值一致
    const selects = panel.findAll('select')
    expect(selects).toHaveLength(2)
    expect((selects[0].element as HTMLSelectElement).value).toBe('ask')
    expect((selects[1].element as HTMLSelectElement).value).toBe('2')
    expect((panel.find('textarea').element as HTMLTextAreaElement).value).toBe('.env')
    // trust_filters=false 时勾选框不选中
    expect((panel.find('input[type="checkbox"]').element as HTMLInputElement).checked).toBe(false)
  })

  it('保存时提交全部字段、把多行文本拆成数组并以服务端返回值为准', async () => {
    const wrapper = mount(CheckpointSettingsMenu, { props: { projectId: 'p1' } })
    await flush()
    await wrapper.find('.cp-set-trigger').trigger('click')
    await flush()

    const panel = wrapper.find('.cp-set-panel')
    const selects = panel.findAll('select')
    await selects[0].setValue('reset')
    await selects[1].setValue('3')
    await panel.find('input[type="checkbox"]').setValue(true)
    await panel.find('textarea').setValue('.env\n\n  secrets/**  \n')

    await panel.find('.cp-set-save').trigger('click')
    await flush()

    expect(net.saveCalls).toHaveLength(1)
    expect(net.saveCalls[0]).toEqual({
      id: 'p1',
      settings: {
        index_mode: 'reset',
        trust_filters: true,
        metadata_tier: 3,
        extra_blacklist: ['.env', 'secrets/**'],
      },
    })
    expect(notifyMock.success).toHaveBeenCalled()

    // 保存成功后回填：多行文本与下拉都以服务端结果为准
    expect((panel.find('textarea').element as HTMLTextAreaElement).value).toBe('.env\nsecrets/**')
    expect((panel.findAll('select')[1].element as HTMLSelectElement).value).toBe('3')
  })

  it('读取失败时显示原因且不拿默认值冒充已读到', async () => {
    net.settings = settings() // 有值也不该显示：请求本身失败了
    net.failNext = true

    const wrapper = mount(CheckpointSettingsMenu, { props: { projectId: 'p1' } })
    await flush()
    await wrapper.find('.cp-set-trigger').trigger('click')
    await flush()

    expect(wrapper.find('.cp-set-error').exists()).toBe(true)
    expect(wrapper.find('.cp-set-panel textarea').exists()).toBe(false)
  })

  it('切项目时丢弃上一个项目晚到的设置', async () => {
    net.pending = true
    const wrapper = mount(CheckpointSettingsMenu, { props: { projectId: 'p1' } })
    await flush()
    expect(net.settingsCalls).toEqual(['p1'])

    await wrapper.setProps({ projectId: 'p2' })
    await flush()
    expect(net.settingsCalls).toEqual(['p1', 'p2'])

    // p1 的响应现在才回来：不能把它写进 p2 的面板（保存会静默写错项目）
    net.resolvers[0](settings({ extra_blacklist: ['STALE_FROM_P1'] }))
    await flush()
    net.resolvers[1](settings({ extra_blacklist: ['FRESH_FROM_P2'] }))
    await flush()

    await wrapper.find('.cp-set-trigger').trigger('click')
    const text = (wrapper.find('.cp-set-panel textarea').element as HTMLTextAreaElement).value
    expect(text).toBe('FRESH_FROM_P2')
  })
})
