import { describe, expect, it } from 'vitest'
import { mount } from '@vue/test-utils'
import PlanApprovalCard from '../PlanApprovalCard.vue'
import type { Plan, PlanDiff } from '../../../api/plan'

/**
 * 计划审批卡是**纯展示**组件：只 emit，不发请求、不判断能否放行
 * （放行语义在 host，并发语义在 usePlanApproval）。
 *
 * 这里守两条用户可见的底线：
 * 1. 批准之前必须能看清**批的是什么**（正文 / 这一版是哪一版）；
 * 2. 修订页必须把**改了什么**摆在明面上 —— 改稿即让旧批准失效，用户此刻
 *    回答的是"这几行改动我同不同意"，把改动藏起来等于把这一步退化成盲点。
 */

const plan = (over: Partial<Plan> = {}): Plan => ({
  plan_id: 'p-1',
  session_id: 's-1',
  revision: 2,
  content: '- 改 A\n- 跑测试',
  approved: false,
  epoch: 0,
  ...over,
})

const diff: PlanDiff = {
  lines: [
    { kind: 'same', text: '- 改 A' },
    { kind: 'del', text: '- 跑测试' },
    { kind: 'add', text: '- 跑测试并看结果' },
  ],
  added: 1,
  removed: 1,
  truncated: false,
}

describe('PlanApprovalCard（计划审批）', () => {
  it('首次提交（无 diff）直接展示正文与版本号', () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan() } })
    expect(w.find('.plan-content').text()).toContain('改 A')
    expect(w.find('.plan-revision').text()).toContain('2')
    // 没有 diff 时不出现差异区，避免空壳。
    expect(w.find('.plan-diff').exists()).toBe(false)
  })

  it('批准与驳回各 emit 一次', async () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan() } })
    await w.find('.plan-btn.allow').trigger('click')
    await w.find('.plan-btn.danger').trigger('click')

    expect(w.emitted('approve')).toHaveLength(1)
    expect(w.emitted('reject')).toHaveLength(1)
  })

  it('修订页展示增删计数与逐行改动（改稿即失效，改动必须可见）', () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan(), diff } })

    const body = w.find('.plan-diff-body').text()
    // 前缀 `-`/`+` 拼在原文之前；原文本身就以 `-` 开头（Markdown 列表），所以是 `--`。
    expect(body).toContain('-- 跑测试')
    expect(body).toContain('+- 跑测试并看结果')
    expect(w.find('.plan-diff-added').text()).toBe('+1')
    expect(w.find('.plan-diff-removed').text()).toBe('-1')
    // 有 diff 时正文默认收起：先看"改了什么"，要看全文再展开。
    expect(w.find('.plan-content').exists()).toBe(false)
    expect(w.find('.plan-link').text()).toContain('全文')
  })

  it('展开后能看到完整正文', async () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan(), diff } })
    await w.find('.plan-link').trigger('click')
    expect(w.find('.plan-content').text()).toContain('改 A')
  })

  it('超大改动标出「按整份重写处理」，不假装是逐行差异', () => {
    const w = mount(PlanApprovalCard, {
      props: { plan: plan(), diff: { ...diff, truncated: true } },
    })
    expect(w.find('.plan-diff-truncated').exists()).toBe(true)
  })

  it('已批准的版本不再给第二次批准（按钮禁用 + 明示）', () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan({ approved: true, epoch: 1 }) } })
    const allow = w.find('.plan-btn.allow')
    expect(allow.attributes('disabled')).toBeDefined()
    expect(w.find('.plan-approved').exists()).toBe(true)
  })

  it('busy 时两个按钮都禁用（防重复提交）', () => {
    const w = mount(PlanApprovalCard, { props: { plan: plan(), busy: true } })
    expect(w.find('.plan-btn.allow').attributes('disabled')).toBeDefined()
    expect(w.find('.plan-btn.danger').attributes('disabled')).toBeDefined()
  })
})
