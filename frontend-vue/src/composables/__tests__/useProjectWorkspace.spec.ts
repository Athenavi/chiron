import { beforeEach, describe, expect, it } from 'vitest'

import {
  __resetProjectWorkspaceForTests,
  activateProjectTab,
  closeOtherProjectTabs,
  closeProjectTab,
  ensureProjectTab,
  deactivateProjectTab,
  forgetProjectSession,
  isProjectPinned,
  moveProjectTab,
  toggleProjectPinned,
  hasProjectWorkbench,
  lastProjectSession,
  loadProjectWorkspace,
  projectWorkbenchOpen,
  pruneProjectWorkspace,
  rememberProjectSession,
  resetProjectWorkspace,
  setProjectWorkbench,
  useProjectWorkspace,
} from '../useProjectWorkspace'

describe('useProjectWorkspace（N7 项目标签）', () => {
  beforeEach(() => {
    localStorage.clear()
    __resetProjectWorkspaceForTests()
  })

  it('打开/激活/记住会话/工作台状态', () => {
    loadProjectWorkspace('u1')
    ensureProjectTab('p1')
    activateProjectTab('p2')
    rememberProjectSession('p1', 's1')
    setProjectWorkbench('p1', true)

    const state = useProjectWorkspace()
    expect(state.open).toEqual(['p1', 'p2'])
    expect(state.active).toBe('p2')
    // 激活新标签时它也会被打开
    expect(lastProjectSession('p1')).toBe('s1')
    expect(projectWorkbenchOpen('p1')).toBe(true)
    expect(projectWorkbenchOpen('p2')).toBe(false)
  })

  it('关闭激活标签按浏览器习惯切到右邻，再退左邻', () => {
    loadProjectWorkspace('u1')
    ensureProjectTab('a')
    ensureProjectTab('b')
    ensureProjectTab('c')
    activateProjectTab('b')

    expect(closeProjectTab('b')).toBe('c')
    expect(closeProjectTab('c')).toBe('a')
    expect(closeProjectTab('a')).toBe('')
  })

  it('账号之间互不可见', () => {
    loadProjectWorkspace('u1')
    ensureProjectTab('p1')
    rememberProjectSession('p1', 's1')

    loadProjectWorkspace('u2')
    expect(useProjectWorkspace().open).toEqual([])
    expect(lastProjectSession('p1')).toBe('')

    // 切回 u1 能恢复（从 localStorage 重新载入）
    loadProjectWorkspace('u1')
    expect(useProjectWorkspace().open).toEqual(['p1'])
    expect(lastProjectSession('p1')).toBe('s1')
  })

  it('prune 丢掉已删除的项目，并把激活标签收口到剩余项', () => {
    loadProjectWorkspace('u1')
    ensureProjectTab('p1')
    ensureProjectTab('p2')
    ensureProjectTab('p3')
    activateProjectTab('p2')
    rememberProjectSession('p2', 's2')

    pruneProjectWorkspace(['p1', 'p3'])
    const state = useProjectWorkspace()
    expect(state.open).toEqual(['p1', 'p3'])
    expect(state.active).toBe('p3')
    expect(state.sessions.p2).toBeUndefined()
  })

  it('reset 清空当前账号并落盘', () => {
    loadProjectWorkspace('u1')
    ensureProjectTab('p1')
    resetProjectWorkspace()
    expect(useProjectWorkspace().open).toEqual([])
    expect(localStorage.getItem('chiron.project-workspace.v1:u1')).toContain('"open":[]')
  })

  it('hasProjectWorkbench 区分"从未记录"与"主动关闭"', () => {
    loadProjectWorkspace('u1')
    expect(hasProjectWorkbench('p1')).toBe(false)
    expect(projectWorkbenchOpen('p1')).toBe(false)

    setProjectWorkbench('p1', false)
    expect(hasProjectWorkbench('p1')).toBe(true)
    expect(projectWorkbenchOpen('p1')).toBe(false)
  })

  it('置顶会移到最前并记住；取消置顶保留位置', () => {
    ensureProjectTab('p1')
    ensureProjectTab('p2')
    ensureProjectTab('p3')
    expect(toggleProjectPinned('p3')).toBe(true)
    expect(useProjectWorkspace().open).toEqual(['p3', 'p1', 'p2'])
    expect(isProjectPinned('p3')).toBe(true)
    expect(toggleProjectPinned('p3')).toBe(false)
    expect(useProjectWorkspace().open).toEqual(['p3', 'p1', 'p2'])
  })

  it('拖拽排序与关闭其他', () => {
    ensureProjectTab('p1')
    ensureProjectTab('p2')
    ensureProjectTab('p3')
    moveProjectTab('p3', 'p1')
    expect(useProjectWorkspace().open).toEqual(['p3', 'p1', 'p2'])
    closeOtherProjectTabs('p1')
    expect(useProjectWorkspace().open).toEqual(['p1'])
    expect(useProjectWorkspace().active).toBe('p1')
  })

  it('同一会话只保留在一个项目标签里（移动归属后旧记录被清掉）', () => {
    ensureProjectTab('p1')
    ensureProjectTab('p2')
    rememberProjectSession('p1', 's1')
    rememberProjectSession('p2', 's1')

    expect(lastProjectSession('p1')).toBe('')
    expect(lastProjectSession('p2')).toBe('s1')
  })

  it('forgetProjectSession 从所有项目摘掉会话', () => {
    ensureProjectTab('p1')
    ensureProjectTab('p2')
    rememberProjectSession('p1', 's1')
    rememberProjectSession('p2', 's2')

    forgetProjectSession('s1')
    expect(lastProjectSession('p1')).toBe('')
    expect(lastProjectSession('p2')).toBe('s2')
  })

  it('deactivateProjectTab 让未归入会话不再点亮任何项目标签', () => {
    ensureProjectTab('p1')
    activateProjectTab('p1')
    deactivateProjectTab()
    expect(useProjectWorkspace().active).toBe('')
    // 标签本身仍打开着，用户可以随时点回去
    expect(useProjectWorkspace().open).toEqual(['p1'])
  })
})
