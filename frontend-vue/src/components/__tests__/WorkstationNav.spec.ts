import { describe, it, expect, vi, beforeEach } from 'vitest'

/**
 * 首页指挥台 / 停靠坞共用的快速命令入口。
 *
 * 统一任务模式（`/v1/quick-execute` + `/chat?task=uni_…`）已并入常规对话链路并停用
 * 分流（P1-e）：入口必须把文本交给聊天页的 quickAsk 待发送通道并跳 `/chat`，否则
 * 跳过去既看不到执行结果也不能续聊（首页指挥台"从未正确运行"的根因）。
 */

const routerMock = vi.hoisted(() => ({
  push: vi.fn(async (): Promise<void> => {}),
}))

vi.mock('../../router', () => ({ default: routerMock }))

async function importExecutor() {
  vi.resetModules()
  const mod = await import('../WorkstationNav.vue')
  const quickAsk = await import('../../utils/quickAsk')
  return { execute: mod.executeQuickCommand, quickAsk }
}

beforeEach(() => {
  vi.clearAllMocks()
})

describe('executeQuickCommand', () => {
  it('把命令交给 quickAsk 待发送通道并跳 /chat（常规对话链路）', async () => {
    const { execute, quickAsk } = await importExecutor()
    quickAsk.consumeQuickAskText() // 清掉上一个用例可能留下的待发送文本
    const res = await execute('统计上季度营收')
    expect(routerMock.push).toHaveBeenCalledWith({ path: '/chat' })
    expect(quickAsk.consumeQuickAskText()).toBe('统计上季度营收')
    expect(res.title).toBe('统计上季度营收')
  })

  it('空白命令直接拒绝：不投递、不跳转', async () => {
    const { execute, quickAsk } = await importExecutor()
    quickAsk.consumeQuickAskText()
    await expect(execute('   ')).rejects.toThrow(/command is required/)
    expect(quickAsk.consumeQuickAskText()).toBe('')
    expect(routerMock.push).not.toHaveBeenCalled()
  })

  it('聊天页已挂载时由 onQuickAskText 立即收到文本', async () => {
    const { execute, quickAsk } = await importExecutor()
    const cb = vi.fn()
    const off = quickAsk.onQuickAskText(cb)
    try {
      await execute('帮我总结这个仓库')
      expect(cb).toHaveBeenCalledWith('帮我总结这个仓库')
      expect(quickAsk.consumeQuickAskText()).toBe('')
    } finally {
      off()
    }
  })
})
