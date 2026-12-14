/**
 * 计划审批的状态机（#5 P3 的前端入口）。
 *
 * 分工与 `useApprovalEdit` 一致：**这里持有状态与请求，卡片只展示**。
 * 可脱离组件单测（见 `__tests__/usePlanApproval.spec.ts`），因为所有 IO 都是注入的。
 *
 * 三条不变量，改这块别破坏：
 *
 * 1. **批准绑定你看到的那一版**。提交时带的是本地持有的 `revision`，绝不回读后
 *    再提交 —— 回读等于把「我同意这一版」换成「我同意最新版」，用户看到的和批准的
 *    就不是同一份东西了。
 * 2. **409 不是错误，是「稿子变了」**。后端在 `data.plan` 里带回了当前稿，这里
 *    用它刷新界面并让调用方提示用户重新看这一版；不当作失败。
 * 3. **换会话必须清空**。否则上一会话的计划会挂在新会话上，点批准就是批错会话
 *    （后端会 404，但用户看到的是一次莫名其妙的失败）。
 */
import { ref, shallowRef, type Ref } from 'vue'
import type { Plan, PlanDiff, PlanView } from '../api/plan'
import { decidePlan as apiDecidePlan, getPlan as apiGetPlan } from '../api/plan'

export interface PlanApprovalDeps {
  getPlan: (sessionId: string) => Promise<PlanView>
  decidePlan: (
    sessionId: string,
    planId: string,
    revision: number,
    action: 'approve' | 'reject',
  ) => Promise<{ applied: boolean; view: PlanView }>
}

export type PlanDecisionOutcome =
  | { kind: 'approved' }
  | { kind: 'rejected' }
  /** 409：稿子已变；`plan` 已换成后端带回的最新稿，等用户重新确认。 */
  | { kind: 'revised' }
  | { kind: 'failed'; error: unknown }

export interface UsePlanApproval {
  plan: Ref<Plan | null>
  diff: Ref<PlanDiff | undefined>
  loading: Ref<boolean>
  busy: Ref<boolean>
  /** 加载某个会话的计划；调用方应只在 `plan_phase === 'awaiting_approval'` 时调用。 */
  load: (sessionId: string) => Promise<void>
  decide: (action: 'approve' | 'reject') => Promise<PlanDecisionOutcome>
  /** 换会话/离开时清空，避免把上一会话的计划批到新会话。 */
  reset: () => void
}

const defaultDeps: PlanApprovalDeps = {
  getPlan: apiGetPlan,
  decidePlan: apiDecidePlan,
}

export function usePlanApproval(deps: PlanApprovalDeps = defaultDeps): UsePlanApproval {
  const plan = shallowRef<Plan | null>(null)
  const diff = ref<PlanDiff | undefined>(undefined)
  const loading = ref(false)
  const busy = ref(false)
  /** 这份计划属于哪个会话；decide 时用它，而不是"此刻正在看的会话"。 */
  let owner = ''

  function reset(): void {
    plan.value = null
    diff.value = undefined
    loading.value = false
    busy.value = false
    owner = ''
  }

  async function load(sessionId: string): Promise<void> {
    if (!sessionId) {
      reset()
      return
    }
    // 换会话先清空：即使接下来的请求失败，也不能让旧会话的计划留在界面上。
    if (sessionId !== owner) reset()
    owner = sessionId
    loading.value = true
    try {
      const view = await deps.getPlan(sessionId)
      // 竞态保护：请求在途时用户又切走了，这份结果已经不属于当前会话。
      if (owner !== sessionId) return
      plan.value = view.plan
      diff.value = view.diff
    } catch (err) {
      if (owner === sessionId) {
        // 存储不可用（503）不是「没有计划」：不留下半张卡，交给调用方提示重试。
        plan.value = null
        diff.value = undefined
      }
      throw err
    } finally {
      if (owner === sessionId) loading.value = false
    }
  }

  async function decide(action: 'approve' | 'reject'): Promise<PlanDecisionOutcome> {
    const current = plan.value
    const sessionId = owner
    if (!current || !sessionId || busy.value) {
      return { kind: 'failed', error: new Error('no plan to decide') }
    }
    busy.value = true
    try {
      const result = await deps.decidePlan(sessionId, current.plan_id, current.revision, action)
      if (owner !== sessionId) {
        // 提交途中切走了：结果仍算数（后端已落库），但界面不该再改新会话的卡片。
        return { kind: action === 'approve' ? 'approved' : 'rejected' }
      }
      if (!result.applied) {
        // 409：稿子变了。用后端带回的当前稿刷新，让用户重新看。
        plan.value = result.view.plan
        diff.value = result.view.diff
        return { kind: 'revised' }
      }
      plan.value = result.view.plan
      diff.value = result.view.diff
      return { kind: action === 'approve' ? 'approved' : 'rejected' }
    } catch (err) {
      return { kind: 'failed', error: err }
    } finally {
      if (owner === sessionId) busy.value = false
    }
  }

  return { plan, diff, loading, busy, load, decide, reset }
}
