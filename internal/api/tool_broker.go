package api

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"math"
	"net"
	"net/http"
	"strconv"
	"strings"

	"github.com/Athenavi/chiron/internal/db"
)

// Tool Broker —— 危险工具（delete / external）的**服务端授权与审计**。
//
// 为什么需要它：引擎（Python）侧的 ToolGuard 跑在**处理不可信内容的同一个进程**里 ——
// 一旦它被 prompt injection 影响，判定与执行就落在同一信任域，等于没有边界。所以危险工具的
// 判定必须由服务端**独立**做一遍（见 internal/api/tool_policy.go），并留下审计。
//
// 端点：POST /v1/internal/tool-authorize（内部令牌；由引擎调用）
//
//	请求：{tenant_id, user_id, session_id, tool_call_id, tool_name, arguments, tools_mode}
//	响应：{allowed, level, requires_user_approval, requires_second_check, rollback,
//	       enforced, reason}
//
// 服务端**不执行**工具（实现仍在引擎），它只回答"允不允许执行 + 该走哪些关"。引擎侧的判定
// 若比服务端松，以服务端为准 —— 这是"判定与执行分处两个信任域"的落点。
//
// 注意：本端点解决"判定权威"，不解决"引擎绕过"。真正的硬约束是"引擎侧没有直连危险工具的
// 能力"（MCP 收窄 + 出口凭据不进引擎）。

// flexTenantID 是 `tenant_id` 的**宽容**解码类型：字符串与数字都收。
//
// 仓内契约是字符串（`tenantStr` / `parseTenantID` 一对），但引擎早期按 JSON number
// 发送。Go 的 `json.Decode` 遇到类型不匹配会**整段**失败 —— 于是整个请求变成 400，
// 引擎侧 fail-closed 拒掉所有 delete/external 级工具（`shell_exec`、`web_fetch`…），
// 而报错只说 "HTTP 400"，一个字段名都没有。
//
// 契约该收紧，但**收在服务端解码上不是正确位置**：只要客户端版本落后一步（用户跑的是
// 旧打包版），危险工具就全线不可用，且故障表现与"授权服务挂了"无法区分。所以这里两种
// 形态都收，再交给 `parseTenantID` 统一归一（非法值回落 0 = 未绑定租户，与既有语义一致）。
type flexTenantID string

func (f *flexTenantID) UnmarshalJSON(b []byte) error {
	raw := strings.TrimSpace(string(b))
	if raw == "" || raw == "null" {
		*f = ""
		return nil
	}
	if raw[0] == '"' {
		var s string
		if err := json.Unmarshal(b, &s); err != nil {
			return err
		}
		*f = flexTenantID(strings.TrimSpace(s))
		return nil
	}
	// 数字形态：按整数归一。`7.0` 这类整值浮点也要落成 `"7"` —— 否则
	// `parseTenantID` 的 `strconv.Atoi` 解析失败会回落 0，同一租户在审计里
	// 就被记成"未绑定"，而 `/v1/internal/tool-authorize` 的判定本身仍照常生效，
	// 这种"看起来成功、审计错位"最难发现。
	var num json.Number
	if err := json.Unmarshal(b, &num); err != nil {
		return fmt.Errorf("tenant_id must be a string or a number")
	}
	if i, err := num.Int64(); err == nil {
		*f = flexTenantID(strconv.FormatInt(i, 10))
		return nil
	}
	fl, err := num.Float64()
	if err != nil || fl != math.Trunc(fl) || math.IsInf(fl, 0) {
		return fmt.Errorf("tenant_id must be a string or an integer")
	}
	*f = flexTenantID(strconv.FormatInt(int64(fl), 10))
	return nil
}

type toolAuthorizeRequest struct {
	TenantID   flexTenantID    `json:"tenant_id"`
	UserID     string          `json:"user_id"`
	SessionID  string          `json:"session_id"`
	ToolCallID string          `json:"tool_call_id"`
	ToolName   string          `json:"tool_name"`
	Arguments  json.RawMessage `json:"arguments"`
	ToolsMode  string          `json:"tools_mode"`
	// PlanPhase / PlanEpoch 是**引擎当前持有的**计划凭据（P3）。
	//
	// 引擎收到的 epoch 来自 lm_config，它可能是**旧的**：用户在上一次批准之后又
	// 批准了新一版，而这一回合的工具调用还拿着旧值。判断"旧还是不旧"必须在
	// 服务端做 —— 引擎自己无法知道最新 epoch（它不读存储，也不该读）。
	PlanPhase string `json:"plan_phase"`
	PlanEpoch int    `json:"plan_epoch"`
}

type toolAuthorizeResponse struct {
	Allowed              bool      `json:"allowed"`
	Level                ToolLevel `json:"level"`
	RequiresUserApproval bool      `json:"requires_user_approval"`
	RequiresSecondCheck  bool      `json:"requires_second_check"`
	Rollback             string    `json:"rollback"`
	// Enforced 为 true 表示**服务端收紧了引擎上报的模式**（用户的模式选择被覆盖）。
	// 前端应据此告诉用户"为什么选了全自动还要确认"。
	Enforced bool   `json:"enforced,omitempty"`
	Reason   string `json:"reason,omitempty"`
}

// ToolAuthorizeHandler 是 Broker 的唯一入口：判定 + 收紧 + 审计。
func ToolAuthorizeHandler(w http.ResponseWriter, r *http.Request) {
	var body toolAuthorizeRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request")
		return
	}
	body.ToolName = strings.TrimSpace(body.ToolName)
	if body.ToolName == "" {
		BadRequest(w, "tool_name is required")
		return
	}

	level := ToolLevelOf(body.ToolName, toolArgsMap(body.Arguments))
	mode := strings.TrimSpace(body.ToolsMode)
	if mode == "" {
		mode = DefaultToolsMode // 产品默认：全自动（见 mode.go）
	}

	// ── P3：executing 阶段的计划凭据（stale epoch）──────────────────────────
	if verdict := checkPlanCredential(body.PlanPhase, level, body.PlanEpoch, body.SessionID, r.Context()); !verdict.Allowed {
		slog.Warn("plan credential rejected",
			"session", body.SessionID, "tool", body.ToolName,
			"engine_epoch", body.PlanEpoch, "reason", verdict.Reason)
		OK(w, toolAuthorizeResponse{
			Allowed:  false,
			Level:    level,
			Enforced: verdict.Enforced,
			Reason:   verdict.Reason,
		})
		return
	}

	resp := toolAuthorizeResponse{
		Allowed:              true,
		Level:                level,
		RequiresUserApproval: RequiresConfirmationFor(body.ToolName, level, mode),
		RequiresSecondCheck:  RequiresSecondCheckFor(body.ToolName, level),
		Rollback:             ToolRollbackCapability(body.ToolName),
	}
	// 强制确认工具（git_commit）在 yolo/auto 下本来不要求确认，却被工具名规则
	// 收紧成"必须人工确认"——如实标记 enforced，与 plan 凭据的收紧口径一致。
	if alwaysConfirmTools[body.ToolName] && !RequiresConfirmation(level, mode) {
		resp.Enforced = true
	}

	// **不再收紧 yolo**（2026-11 产品决定）。此前这里对 delete / external 强制
	// `RequiresUserApproval=true`，而 auto 本来就只在 delete / external 上要求确认 ——
	// 于是"自动"与"全自动"在构造上完全等价，用户无论怎么选都会看到同一批确认框。
	// 现在产品干脆移除了这个选择项，默认就是 yolo：工具直接执行。
	//
	// 服务端仍然做**授权判定**（allowed / level / rollback）并留审计；不放宽的只有
	// 参数级硬拦截（密钥、绝对路径/父目录逃逸，在 ToolGuard 里先于本端点执行）。
	// `requires_second_check` 仍如实返回：它表达"这个动作不可逆/触达外部"，供审计与
	// 前端展示，而**不再**隐含"必须弹窗"。

	// 审计：危险工具的每一次授权尝试都留痕（含等级、是否被收紧、可否回滚）。
	// 只读/普通写入不记 —— 审计日志的价值在于"异常与不可逆"，不是逐条流水。
	if resp.RequiresSecondCheck {
		detail := "level=" + string(level) + " mode=" + mode
		if resp.Enforced {
			detail += " enforced"
		}
		db.AuditLog(r.Context(), body.UserID, parseTenantID(string(body.TenantID)),
			"tool.authorize", "tool:"+body.ToolName, detail, remoteIP(r),
			map[string]interface{}{
				"tool":       body.ToolName,
				"level":      string(level),
				"mode":       mode,
				"tool_call":  body.ToolCallID,
				"session_id": body.SessionID,
				"rollback":   resp.Rollback,
				"enforced":   resp.Enforced,
			})
	}

	OK(w, resp)
}

// planCredentialVerdict 是 executing 阶段计划凭据的判定结果。
type planCredentialVerdict struct {
	Allowed bool
	// Enforced 区分"版本已更新"与"根本没有授权"两种拒绝，前端据此给不同提示
	// （前者应提示重新批准，后者应提示先出计划）。
	Enforced bool
	Reason   string
}

// judgePlanCredential 是凭据校验的**纯判定**：只依据已读出的计划做决定，不碰存储。
//
// 抽成纯函数的目的是让三个 fail-closed 分支都能用普通单测覆盖 —— 存储读取本身
// 由 live 用例守（见 plan_store_live_test.go），两者合起来才是完整链路。
//
// 只在 executing 阶段校验：
//   - planning 由引擎侧的只读门挡住（P2）；
//   - 普通对话没有计划（phase 为空），要求凭据只会误伤；
//   - done 已收尾，此时拒绝也不会改变任何状态。
//
// 只校验写类：读取在已批准的计划里总是允许的，凭据过期不该让 agent 连文件都读不了。
func judgePlanCredential(phase string, level ToolLevel, engineEpoch int, plan *Plan, planErr error) planCredentialVerdict {
	if phase != PlanPhaseExecuting || level == ToolLevelRead {
		return planCredentialVerdict{Allowed: true}
	}
	switch {
	case planErr != nil && !errors.Is(planErr, errPlanNotFound):
		// 存储读不到 ⇒ 无法确认这版批准还在，视为失效。
		// 反过来（读不到就放行）等于"Redis 抖一下，旧授权永久有效"。
		return planCredentialVerdict{Reason: "plan authorization unavailable, please retry"}
	case plan == nil || !plan.Approved:
		return planCredentialVerdict{Reason: "no approved plan for this session; re-approve before changing state"}
	case engineEpoch != plan.Epoch:
		return planCredentialVerdict{
			Enforced: true,
			Reason:   "plan was revised and re-approved; this tool call holds a stale epoch",
		}
	}
	return planCredentialVerdict{Allowed: true}
}

// checkPlanCredential 读取计划后交给纯判定；读失败同样 fail-closed。
func checkPlanCredential(phase string, level ToolLevel, engineEpoch int, sessionID string, ctx context.Context) planCredentialVerdict {
	if phase != PlanPhaseExecuting || level == ToolLevelRead {
		return planCredentialVerdict{Allowed: true}
	}
	plan, err := loadPlan(ctx, db.Redis, sessionID)
	if err != nil && !errors.Is(err, errPlanNotFound) {
		slog.Error("plan credential check failed; refusing state change",
			"session", sessionID, "error", err)
	}
	return judgePlanCredential(phase, level, engineEpoch, plan, err)
}

// toolArgsMap 解析引擎上报的参数；解析不了按"无参数"处理 ——
// ToolLevelOf 对命令类工具的保守默认（delete）会兜住这种情况。
func toolArgsMap(raw json.RawMessage) map[string]any {
	if len(raw) == 0 {
		return nil
	}
	var args map[string]any
	if err := json.Unmarshal(raw, &args); err != nil {
		return nil
	}
	return args
}

// remoteIP 提取客户端 IP（realIPHeader 中间件已把 RemoteAddr 规整为真实 IP）。
func remoteIP(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}
