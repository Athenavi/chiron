import { beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'

const connection = {
  id: 'c1',
  provider: 'feishu',
  domain: 'feishu',
  label: '工作飞书',
  enabled: true,
  status: 'connected',
  config: { app_id: 'cli_123', model: 'deepseek-chat', provider: 'deepseek', tools_mode: 'ask' },
  owner_bound: true,
  owner_display_name: 'Alice',
  has_secret: true,
}

const listIMConnections = vi.fn(async () => [connection])
const listProjects = vi.fn(async () => [{ id: 'p1', name: 'demo', root_path: '/x' }])
const listModels = vi.fn(async () => [{ provider: 'deepseek', name: 'deepseek-chat', display_name: 'DeepSeek Chat', context_window: 64000 }])

vi.mock('../../../api/imBots', () => ({
  listIMConnections: () => listIMConnections(),
  createIMConnection: vi.fn(),
  updateIMConnection: vi.fn(),
  deleteIMConnection: vi.fn(),
  issueBindCode: vi.fn(),
  rotateIMSecret: vi.fn(),
  testIMConnection: vi.fn(),
  unbindIMOwner: vi.fn(),
  startFeishuRegistration: vi.fn(),
  pollFeishuRegistration: vi.fn(),
  startWeixinLogin: vi.fn(),
  pollWeixinLogin: vi.fn(),
}))
vi.mock('../../../api', () => ({ listModels: () => listModels() }))
vi.mock('../../../views/sessionmap/projectsApi', () => ({ listProjects: () => listProjects() }))
vi.mock('vue-i18n', () => ({ useI18n: () => ({ t: (key: string) => key }) }))

import ImBotsPanel from '../ImBotsPanel.vue'

beforeEach(() => {
  listIMConnections.mockClear()
  listProjects.mockClear()
  listModels.mockClear()
})

describe('ImBotsPanel', () => {
  it('列出连接状态与绑定账号，且不回显 secret', async () => {
    const wrapper = mount(ImBotsPanel)
    await flushPromises()
    expect(listIMConnections).toHaveBeenCalled()
    expect(wrapper.text()).toContain('工作飞书')
    expect(wrapper.text()).toContain('Alice')
    expect(wrapper.text()).not.toContain('app_secret')
    expect(wrapper.text()).not.toContain('secret-value')
  })

  it('空态提供添加入口', async () => {
    listIMConnections.mockResolvedValueOnce([])
    const wrapper = mount(ImBotsPanel)
    await flushPromises()
    expect(wrapper.text()).toContain('还没有 IM 机器人')
    expect(wrapper.text()).toContain('添加机器人')
  })
})
