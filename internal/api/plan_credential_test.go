package api

import (
	"errors"
	"testing"
)

// executing 阶段计划凭据的判定矩阵。
//
// 这些用例覆盖的是**纯判定**（judgePlanCredential），存储读取由 live 用例守。
// 两者分开是为了让每条 fail-closed 分支都能在没有 Redis 的机器上跑绿 ——
// 只靠 live 用例的话，CI 里不设 Redis 就等于这条线完全没有测试。
func TestJudgePlanCredential(t *testing.T) {
	approved := &Plan{PlanID: "p1", Revision: 2, Approved: true, Epoch: 3}
	unapproved := &Plan{PlanID: "p1", Revision: 3, Approved: false, Epoch: 3}

	cases := []struct {
		name    string
		phase   string
		level   ToolLevel
		e       int
		plan    *Plan
		err     error
		allowed bool
		enforce bool
	}{
		{
			name: "executing + 当前 epoch + 已批准 ⇒ 放行", phase: PlanPhaseExecuting,
			level: ToolLevelWrite, e: 3, plan: approved, allowed: true,
		},
		{
			name: "executing + stale epoch ⇒ 拒绝并标记 enforced", phase: PlanPhaseExecuting,
			level: ToolLevelWrite, e: 2, plan: approved, enforce: true,
		},
		{
			// 改稿后未批准：即使 epoch 看起来对，也必须拒绝重批。
			name: "executing + 已改稿未批准 ⇒ 拒绝", phase: PlanPhaseExecuting,
			level: ToolLevelWrite, e: 3, plan: unapproved,
		},
		{
			name: "executing + 没有计划 ⇒ 拒绝", phase: PlanPhaseExecuting,
			level: ToolLevelWrite, e: 1, plan: nil,
		},
		{
			// 存储故障必须与"没有计划"同样拒绝，而不是放行。
			name: "executing + 存储读失败 ⇒ 拒绝", phase: PlanPhaseExecuting,
			level: ToolLevelWrite, e: 3, plan: nil, err: errors.New("redis down"),
		},
		{
			// 读取不受凭据约束：已批准的计划里读文件总是允许的。
			name: "executing + 只读工具 ⇒ 放行（不看凭据）", phase: PlanPhaseExecuting,
			level: ToolLevelRead, e: 0, plan: nil, allowed: true,
		},
		{
			// 普通对话没有计划阶段，要求 epoch 会误伤所有非 plan 会话。
			name: "空 phase + 写工具 ⇒ 放行", phase: "",
			level: ToolLevelWrite, e: 0, plan: nil, allowed: true,
		},
		{
			name: "planning + 写工具 ⇒ 由 P2 只读门负责，这里放行", phase: PlanPhasePlanning,
			level: ToolLevelWrite, e: 0, plan: nil, allowed: true,
		},
		{
			name: "done + 写工具 ⇒ 放行", phase: PlanPhaseDone,
			level: ToolLevelWrite, e: 0, plan: nil, allowed: true,
		},
	}

	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			got := judgePlanCredential(c.phase, c.level, c.e, c.plan, c.err)
			if got.Allowed != c.allowed {
				t.Fatalf("allowed=%v, want %v (reason=%q)", got.Allowed, c.allowed, got.Reason)
			}
			if got.Enforced != c.enforce {
				t.Fatalf("enforced=%v, want %v", got.Enforced, c.enforce)
			}
			if !c.allowed && got.Reason == "" {
				t.Fatal("a rejection must carry a reason the UI can show")
			}
		})
	}
}

// errPlanNotFound 是"没有计划"的正常信号，不是存储故障 —— 判定里必须区分开，
// 否则一个从未出过计划的会话会收到"存储不可用，请重试"这种误导提示。
func TestJudgePlanCredentialDistinguishesNotFoundFromFailure(t *testing.T) {
	notFound := judgePlanCredential(PlanPhaseExecuting, ToolLevelWrite, 1, nil, errPlanNotFound)
	failure := judgePlanCredential(PlanPhaseExecuting, ToolLevelWrite, 1, nil, errors.New("redis down"))
	if notFound.Reason == failure.Reason {
		t.Fatalf("absence and storage failure must be reported differently: %q", notFound.Reason)
	}
}
