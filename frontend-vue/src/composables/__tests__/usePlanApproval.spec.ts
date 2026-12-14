import { describe, expect, it, vi } from 'vitest'
import { usePlanApproval, type PlanApprovalDeps } from '../usePlanApproval'
import type { Plan, PlanView } from '../../api/plan'

/**
 * 计划审批状态机。
 *
 * 三条不变量就是这三组用例：批准绑定**你看到的那一版**、409 是「稿子变了」而非失败、
 * 换会话必须清空。在这里写而不是只在组件里断言，是因为它们是**并发语义**，
 * 用渲染去测只能覆盖到表面点击。
 */

const plan = (over: Partial<Plan> = {}): Plan => ({
  plan_id: 'p-1',
  session_id: 's-1',
  revision: 1,
  content: '- 改 A\n- 跑测试',
  approved: false,
  epoch: 0,
  ...over,
})

const view = (p: Plan | null): PlanView => ({ plan: p })

function deps(over: Partial<PlanApprovalDeps> = {}): PlanApprovalDeps {
  return {
    getPlan: vi.fn(async () => view(plan())),
    decidePlan: vi.fn(async () => ({ applied: true, view: view(plan({ approved: true, epoch: 1 })) })),
    ...over,
  }
}

describe('usePlanApproval', () => {
  it('load 把计划与 diff 放进状态', async () => {
    const loaded: PlanView = {
      plan: plan({ revision: 2 }),
      diff: { lines: [{ kind: 'add', text: '新行' }], added: 1, removed: 0, truncated: false },
    }
    const d = deps({ getPlan: vi.fn(async () => loaded) })
    const sut = usePlanApproval(d)
    await sut.load('s-1')

    expect(d.getPlan).toHaveBeenCalledWith('s-1')
    expect(sut.plan.value?.revision).toBe(2)
    expect(sut.diff.value?.lines).toHaveLength(1)
    expect(sut.loading.value).toBe(false)
  })

  it('批准提交的是**本地持有的 revision**，不是回读后的最新版', async () => {
    const decidePlan = vi.fn(async () => ({ applied: true, view: view(plan({ approved: true, epoch: 1 })) }))
    const sut = usePlanApproval(deps({ decidePlan }))
    await sut.load('s-1')

    const outcome = await sut.decide('approve')

    expect(outcome).toEqual({ kind: 'approved' })
    // 关键：第 3 个参数是加载时看到的 1，而不是"再去 GET 一次拿到的最新值"。
    expect(decidePlan).toHaveBeenCalledWith('s-1', 'p-1', 1, 'approve')
    expect(sut.plan.value?.approved).toBe(true)
    expect(sut.busy.value).toBe(false)
  })

  it('409（applied=false）翻成 revised，并用后端带回的当前稿刷新', async () => {
    const latest = plan({ revision: 3, content: '- 改 B' })
    const decidePlan = vi.fn(async () => ({ applied: false, view: view(latest) }))
    const sut = usePlanApproval(deps({ decidePlan }))
    await sut.load('s-1')

    const outcome = await sut.decide('approve')

    // 不是失败：调用方据此提示"稿子变了、请重新确认"，而不是弹错误条。
    expect(outcome).toEqual({ kind: 'revised' })
    expect(sut.plan.value?.revision).toBe(3)
    expect(sut.plan.value?.content).toBe('- 改 B')
  })

  it('驳回成功也返回 rejected，并把状态换成后端结果', async () => {
    const decidePlan = vi.fn(async () => ({ applied: true, view: view(plan({ approved: false })) }))
    const sut = usePlanApproval(deps({ decidePlan }))
    await sut.load('s-1')

    expect(await sut.decide('reject')).toEqual({ kind: 'rejected' })
    expect(decidePlan).toHaveBeenCalledWith('s-1', 'p-1', 1, 'reject')
  })

  it('换会话清空，且**不会**把旧会话的计划批到新会话', async () => {
    const sut = usePlanApproval(deps())
    await sut.load('s-1')
    expect(sut.plan.value?.plan_id).toBe('p-1')

    sut.reset()
    expect(sut.plan.value).toBeNull()
    // 没有计划时点批准 → 明确失败，不发请求（否则会 404 到用户脸上）。
    const outcome = await sut.decide('approve')
    expect(outcome.kind).toBe('failed')
  })

  it('load 失败时不留半张卡，错误照实抛给调用方', async () => {
    const sut = usePlanApproval(
      deps({ getPlan: vi.fn(async () => { throw new Error('503') }) }),
    )
    await expect(sut.load('s-1')).rejects.toThrow('503')
    expect(sut.plan.value).toBeNull()
    expect(sut.loading.value).toBe(false)
  })

  it('在途请求被切走后，晚到的结果不覆盖当前会话', async () => {
    let release: (v: PlanView) => void = () => {}
    const getPlan = vi.fn((id: string) =>
      id === 's-1'
        ? new Promise<PlanView>((resolve) => { release = resolve })
        : Promise.resolve(view(plan({ plan_id: 'p-2', session_id: 's-2' }))),
    )
    const sut = usePlanApproval(deps({ getPlan }))

    const pending = sut.load('s-1')
    await sut.load('s-2')
    release(view(plan({ plan_id: 'p-1', session_id: 's-1' })))
    await pending

    // s-1 的旧结果到达时，owner 已经是 s-2 —— 不能被它改回去。
    expect(sut.plan.value?.plan_id).toBe('p-2')
  })
})
