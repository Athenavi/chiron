package api

import (
	"context"
	"testing"
)

// plan_phase 的 Go 侧不变量。引擎侧的门见
// python-engine/tests/test_plan_mode_gate.py；这里守的是**下发与校验**这一段。

func TestNormalizePlanPhaseAcceptsKnownValues(t *testing.T) {
	for _, phase := range []string{PlanPhasePlanning, PlanPhaseAwaitingApproval, PlanPhaseExecuting, PlanPhaseDone} {
		got, ok := normalizePlanPhase(phase)
		if !ok || got != phase {
			t.Fatalf("normalizePlanPhase(%q) = (%q, %v), want (%q, true)", phase, got, ok, phase)
		}
	}
}

// 空值 = 结束 plan 会话，合法；非空未知值 = 拒绝写入。
//
// 这里与 normalizeToolsMode 的取舍**刻意不同**：tools_mode 非法值静默收缩到 auto，
// 因为它是请求级、不落盘；plan_phase 非法值会**持久化**，一旦收缩就等于替用户
// 选了一个阶段并长期生效，所以直接拒绝。
func TestNormalizePlanPhaseRejectsUnknownValues(t *testing.T) {
	if got, ok := normalizePlanPhase(""); !ok || got != "" {
		t.Fatalf("empty phase should be accepted as clear, got (%q, %v)", got, ok)
	}
	for _, bad := range []string{"bogus", "PLANNING", " plane", "planning "} {
		if _, ok := normalizePlanPhase(bad); ok {
			t.Fatalf("normalizePlanPhase(%q) accepted an unknown value", bad)
		}
	}
}

// 提交链路（请求体 explicit）不得改写 plan_phase —— 否则前端换一次请求参数
// 就能绕过 planning 的只读门。
func TestResolveAgentConfigIgnoresExplicitPlanPhase(t *testing.T) {
	h := &SessionRuntimeHandler{}
	state := &runtimeView{PlanPhase: PlanPhasePlanning}
	cfg := h.resolveAgentConfig("u1", state, map[string]string{}, map[string]string{
		"plan_phase": PlanPhaseExecuting,
	})
	if cfg.planPhase != PlanPhasePlanning {
		t.Fatalf("explicit plan_phase overrode session state: got %q, want %q", cfg.planPhase, PlanPhasePlanning)
	}
}

// 空 phase 不写进 llm_config：写空串虽然等价，但会让排障时误读成"处于某个未命名阶段"。
func TestApplyResolvedLLMConfigOmitsEmptyPlanPhase(t *testing.T) {
	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		mode:      resolvedValue{Value: "normal"},
		toolsMode: resolvedValue{Value: "yolo"},
		model:     resolvedValue{Value: "deepseek-chat"},
		planPhase: "",
	})
	if _, exists := llmConfig["plan_phase"]; exists {
		t.Fatalf("empty plan_phase must not be written: %#v", llmConfig)
	}
}

func TestApplyResolvedLLMConfigCarriesPlanPhase(t *testing.T) {
	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		mode:      resolvedValue{Value: "normal"},
		toolsMode: resolvedValue{Value: "yolo"},
		model:     resolvedValue{Value: "deepseek-chat"},
		planPhase: PlanPhasePlanning,
	})
	if got := llmConfig["plan_phase"]; got != PlanPhasePlanning {
		t.Fatalf("plan_phase = %#v, want %q", got, PlanPhasePlanning)
	}
	// 同一条注入路径，基础字段不能被漏掉。
	if llmConfig["mode"] != "normal" || llmConfig["tools_mode"] != "yolo" {
		t.Fatalf("基础字段未写全: %#v", llmConfig)
	}
}
