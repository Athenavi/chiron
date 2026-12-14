import { beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'

const credentials = [
  {
    id: 'c1',
    label: 'GitHub work',
    kind: 'https_token',
    host: 'github.com',
    username: 'x-access-token',
    status: 'active',
    project_ids: ['p1'],
    ssh_fingerprint: '',
  },
]

const listGitCredentials = vi.fn(async () => credentials)
const listProjects = vi.fn(async () => [{ id: 'p1', name: 'demo', root_path: '/x' }])

vi.mock('../../../api/gitCredentials', () => ({
  listGitCredentials: () => listGitCredentials(),
  createGitCredential: vi.fn(),
  updateGitCredential: vi.fn(),
  rotateGitCredential: vi.fn(),
  deleteGitCredential: vi.fn(),
}))
vi.mock('../../../views/sessionmap/projectsApi', () => ({
  listProjects: () => listProjects(),
}))
vi.mock('vue-i18n', () => ({
  useI18n: () => ({ t: (key: string) => key }),
}))

import GitCredentialsPanel from '../GitCredentialsPanel.vue'

beforeEach(() => {
  listGitCredentials.mockClear()
  listProjects.mockClear()
})

describe('GitCredentialsPanel', () => {
  it('列出元数据，但绝不渲染密钥', async () => {
    const wrapper = mount(GitCredentialsPanel)
    await flushPromises()

    expect(listGitCredentials).toHaveBeenCalled()
    expect(wrapper.text()).toContain('GitHub work')
    expect(wrapper.text()).toContain('github.com')
    // 响应类型里本来就没有密钥；这条断言防止将来把 secret 放进展示字段。
    expect(wrapper.text()).not.toContain('ghp_')
    expect(wrapper.text()).not.toContain('supersecret')
  })

  it('没有凭据时给出空态与添加入口', async () => {
    listGitCredentials.mockResolvedValueOnce([])
    const wrapper = mount(GitCredentialsPanel)
    await flushPromises()

    expect(wrapper.text()).toContain('还没有凭据')
    expect(wrapper.text()).toContain('添加凭据')
  })
})
