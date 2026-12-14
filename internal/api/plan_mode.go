package api

// ── 计划阶段（plan-mode 只读门）取值字典 ──
//
// **与 tools_mode 语义方向相反，不要混为一谈**：
//   - tools_mode 是**前端的实时状态**：服务端不存储，随每次提交经 llm_config 透传，
//     引擎侧 `resolve_tools_mode` 校验后用于工具裁决（见 mode.go）。
//   - plan_phase 是**服务端的会话状态**：写在 `unified_sessions.runtime`（Redis 热层
//     覆盖），刷新不能丢，也不接受前端在提交时临时改写 —— 否则"先出计划再动手"的
//     约束只需绕过一次请求就失效。
//
// 因此 plan_phase **不参与** `resolveAgentConfig` 的 explicit 优先级链：它只从会话
// 状态里取（见 resolveAgentConfig 的注释）。
//
// 引擎侧镜像：`python-engine/app/agent/guards.py` 的 `_VALID_PLAN_PHASES`。
const (
	PlanPhasePlanning         = "planning"
	PlanPhaseAwaitingApproval = "awaiting_approval"
	PlanPhaseExecuting        = "executing"
	PlanPhaseDone             = "done"
)

// validPlanPhases 是 host 侧接受的取值集合。
var validPlanPhases = map[string]bool{
	PlanPhasePlanning:         true,
	PlanPhaseAwaitingApproval: true,
	PlanPhaseExecuting:        true,
	PlanPhaseDone:             true,
}

// normalizePlanPhase 校验写入请求里的计划阶段。
//
// 与 `normalizeToolsMode` 的**空值语义不同**：这里空值表示"结束 plan 会话"
// （清除该字段，回到普通对话），不是"取默认值"。
//
// 非法值返回 ok=false，由调用方回 400 —— **不**像 tools_mode 那样静默收缩：
// 收缩意味着把认不出的东西写成某个合法阶段，而这个阶段会持久化；一旦写错，
// 用户会卡在一个自己没选过的阶段里。拒绝写入 + 引擎侧 fail-closed 兜底更安全。
func normalizePlanPhase(raw string) (string, bool) {
	if raw == "" {
		return "", true
	}
	if validPlanPhases[raw] {
		return raw, true
	}
	return "", false
}
