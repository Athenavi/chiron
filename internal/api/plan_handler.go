package api

// ── P3 计划审批 API ──────────────────────────────────────────────────
//
// 三个端点，分别对应「看、批、改」：
//
//	GET  /v1/conversations/{id}/plan                   读当前在议计划
//	POST /v1/conversations/{id}/plan                   模型改稿（返回 diff，旧批准失效）
//	POST /v1/conversations/{id}/plan/{plan_id}/decide  用户审批（revision 不匹配即 409）
//
// 归属校验与运行时状态端点同口径（见 sessionOwnershipVerdict）：**查不到会话**
// 不在这里判 404 —— 首帧提交前会话可能还没建，plan 也可能先于会话存在。
// 真正要挡住的是「别人的会话」，那一条由 claims.UserID 比对给出 403。
//
// 所有存储在 Redis 不可用时返回 503 而不是 404：这两者在前端触发的动作不同
// （404 = 没有计划，去创建；503 = 存储故障，稍后重试）。混成 404 会让一次
// Redis 抖动表现为「你的计划不见了」。

import (
	"errors"
	"log/slog"
	"net/http"
	"strings"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/id"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
)

// PlanHandler 是计划审批相关端点的依赖容器。
type PlanHandler struct {
	rdb           db.RedisClient
	sessionMgr    *session.Manager
	settingsStore *settings.Store
}

// NewPlanHandler 构造计划审批 handler。
func NewPlanHandler(rdb db.RedisClient, sm *session.Manager, stores ...*settings.Store) *PlanHandler {
	h := &PlanHandler{rdb: rdb, sessionMgr: sm}
	if len(stores) > 0 {
		h.settingsStore = stores[0]
	}
	return h
}

// authorize 校验登录态与会话归属。
//
// 与 SessionRuntimeHandler.authorize 的差别只有取参名（{id} 而非 {session_id}）；
// 归属判定刻意复用同一个 sessionOwnershipVerdict，避免两处口径漂移 ——
// 「哪些错误算不可确认」是一条安全结论，不该有第二份实现。
func (h *PlanHandler) authorize(w http.ResponseWriter, r *http.Request, write ...bool) (*auth.Claims, string, bool) {
	writeFlag := len(write) > 0 && write[0]
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return nil, "", false
	}
	sessionID := strings.TrimSpace(r.PathValue("id"))
	if sessionID == "" {
		BadRequest(w, "id is required")
		return nil, "", false
	}
	if h.sessionMgr != nil {
		collab, err := resolveCollabSession(r.Context(), h.sessionMgr, h.settingsStore, sessionID, claims)
		if err != nil {
			slog.Error("session ownership check failed; refusing to serve plan state",
				"session_id", sessionID, "user_id", claims.UserID, "error", err)
			JSON(w, http.StatusServiceUnavailable, APIResponse{Success: false, Error: "session ownership cannot be verified, please retry"})
			return nil, "", false
		}
		if collab.Found {
			caps := collab.Caps()
			allowed := collab.Role != "" && caps.Read && (!writeFlag || caps.Submit)
			if !allowed {
				Forbidden(w, "session does not belong to the current user")
				return nil, "", false
			}
		}
	}
	return claims, sessionID, true
}

// planResponse 是所有计划端点的统一响应体。
//
// `Epoch` 只在该计划**已批准**时才有意义；未批准时是 0，前端不应把它当作
// 可用的执行凭据（0 永远不会匹配任何工具的 plan_epoch 参数）。
type planResponse struct {
	Plan *Plan     `json:"plan"`
	Diff *PlanDiff `json:"diff,omitempty"`
}

// GetPlan 是 `GET /v1/conversations/{id}/plan`：读当前在议计划。
//
// 没有计划时返回 200 + `plan: null`，不是 404 —— 前端的轮询/首屏加载会把它
// 当作「这个会话还没进入 plan 模式」，404 会被通用错误处理弹成一个红条。
func (h *PlanHandler) GetPlan(w http.ResponseWriter, r *http.Request) {
	_, sessionID, ok := h.authorize(w, r, false)
	if !ok {
		return
	}
	plan, err := loadPlan(r.Context(), h.rdb, sessionID)
	if err != nil {
		h.failStore(w, "load plan", sessionID, err)
		return
	}
	OK(w, planResponse{Plan: plan})
}

// revisePlanRequest 是 `POST /v1/conversations/{id}/plan` 的请求体。
type revisePlanRequest struct {
	// PlanID 可留空；留空时沿用已有计划的 id，新建时由 host 生成。
	PlanID string `json:"plan_id"`
	// Content 是模型的完整新稿（不是 patch）。
	Content string `json:"content"`
	// TurnID 记录这份计划是哪一回合产出的，便于事后追溯。
	TurnID string `json:"turn_id"`
}

// RevisePlan 是 `POST /v1/conversations/{id}/plan`：写回新稿并返回 diff。
//
// **改稿必然让旧批准失效**：revision+1 且 approved=false，于是任何还拿着旧
// revision 的审批请求都会撞上 409。这正是「用户批准过的东西变了必须重新同意」
// 的实现方式 —— 判定在存储层（revisePlan），这里只负责把 diff 摆出来。
func (h *PlanHandler) RevisePlan(w http.ResponseWriter, r *http.Request) {
	_, sessionID, ok := h.authorize(w, r, true)
	if !ok {
		return
	}
	var req revisePlanRequest
	if err := DecodeJSON(w, r, &req); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if strings.TrimSpace(req.Content) == "" {
		BadRequest(w, "content is required")
		return
	}
	planID := strings.TrimSpace(req.PlanID)
	if planID == "" {
		if generated, err := id.UUID(); err == nil {
			planID = generated
		}
	}
	if planID == "" {
		InternalError(w, "failed to allocate plan id")
		return
	}

	// 先读旧稿用于 diff：revisePlan 会覆盖它，之后再读就拿不到对比基线了。
	previous, err := loadPlan(r.Context(), h.rdb, sessionID)
	if err != nil {
		h.failStore(w, "load plan before revise", sessionID, err)
		return
	}
	next, err := revisePlan(r.Context(), h.rdb, sessionID, planID, req.Content)
	if err != nil {
		h.failStore(w, "revise plan", sessionID, err)
		return
	}
	if req.TurnID != "" {
		next.TurnID = req.TurnID
		if err := savePlan(r.Context(), h.rdb, *next); err != nil {
			h.failStore(w, "save plan turn id", sessionID, err)
			return
		}
	}

	var diff *PlanDiff
	if previous != nil {
		d := diffPlans(previous.Content, next.Content)
		diff = &d
	} else {
		// 初稿没有旧稿可比：整份都是新增，diff 仍然给出（前端可以只展示摘要）。
		d := diffPlans("", next.Content)
		diff = &d
	}
	OK(w, planResponse{Plan: next, Diff: diff})
}

// decidePlanRequest 是审批请求体。
type decidePlanRequest struct {
	// Revision 是用户**看到的那一版**。与存储里的不一致即 409。
	Revision int    `json:"revision"`
	Action   string `json:"action"`
}

// DecidePlan 是 `POST /v1/conversations/{id}/plan/{plan_id}/decide`。
//
// 结论映射：
//   - 成功 → 200 + 最新计划（approve 时 epoch 已 +1）
//   - revision 不匹配 → 409，附带**当前**计划，让前端能刷新到正确的那一版
//   - 计划不存在 / plan_id 对不上 → 404
//   - 存储故障 → 503
//
// 409 一定要带当前稿：否则前端只能重新 GET 一次，而在这两次往返之间稿子
// 还可能再变，用户会陷入「点了没反应 → 刷新 → 又变了」的循环。
func (h *PlanHandler) DecidePlan(w http.ResponseWriter, r *http.Request) {
	_, sessionID, ok := h.authorize(w, r, true)
	if !ok {
		return
	}
	planID := strings.TrimSpace(r.PathValue("plan_id"))
	if planID == "" {
		BadRequest(w, "plan_id is required")
		return
	}
	var req decidePlanRequest
	if err := DecodeJSON(w, r, &req); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	action := strings.TrimSpace(req.Action)
	if action != "approve" && action != "reject" {
		BadRequest(w, "action must be approve or reject")
		return
	}
	if req.Revision <= 0 {
		BadRequest(w, "revision must be positive")
		return
	}

	result, err := decidePlan(r.Context(), h.rdb, sessionID, planID, action, req.Revision)
	if err != nil {
		h.failStore(w, "decide plan", sessionID, err)
		return
	}
	switch result {
	case planDecideOK:
		plan, loadErr := loadPlan(r.Context(), h.rdb, sessionID)
		if loadErr != nil {
			h.failStore(w, "load plan after decide", sessionID, loadErr)
			return
		}
		OK(w, planResponse{Plan: plan})
	case planDecideNotFound:
		NotFound(w, "plan not found")
	case planDecideRevisionMismatch:
		// 争取把当前稿一并带回去；读失败也不该把 409 变成 503 —— 用户此刻
		// 真正需要知道的是「你批的不是这一版」，而不是存储又出了什么错。
		current, _ := loadPlan(r.Context(), h.rdb, sessionID)
		JSON(w, http.StatusConflict, APIResponse{
			Success: false,
			Error:   "plan revision changed, please review the latest draft",
			Code:    "plan_revision_conflict",
			Data:    planResponse{Plan: current},
		})
	}
}

// failStore 把存储错误翻成 503，并统一日志字段。
func (h *PlanHandler) failStore(w http.ResponseWriter, op, sessionID string, err error) {
	if errors.Is(err, errPlanStoreUnavailable) {
		slog.Warn("plan store unavailable", "op", op, "session", sessionID)
	} else {
		slog.Error("plan store operation failed", "op", op, "session", sessionID, "error", err)
	}
	JSON(w, http.StatusServiceUnavailable, APIResponse{
		Success: false,
		Error:   "plan store unavailable, please retry",
		Code:    "plan_store_unavailable",
	})
}

// PlanApprovalEpoch 返回会话当前生效的执行 epoch（0 = 没有已批准计划）。
//
// 导出给执行链用：executing 阶段的工具调用必须携带它，stale 的 epoch 被拒
// （见 plan_epoch.go 的判定）。放在这里是因为「有效 epoch 从哪来」只有一处
// 定义 —— 一旦出现第二处，两处早晚对不上。
func (h *PlanHandler) PlanApprovalEpoch(w http.ResponseWriter, r *http.Request) {
	_, sessionID, ok := h.authorize(w, r)
	if !ok {
		return
	}
	epoch, err := approveEpoch(r.Context(), h.rdb, sessionID)
	if err != nil {
		h.failStore(w, "approve epoch", sessionID, err)
		return
	}
	OK(w, map[string]any{"epoch": epoch})
}
