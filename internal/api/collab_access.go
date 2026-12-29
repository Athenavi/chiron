package api

import (
	"context"
	"fmt"
	"net/http"
	"strings"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/model"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
)

// collabMaxMembers 是单个会话可邀请的协作者上限（不含 owner）。
// 上限防止一个会话的成员列表/SSE 扇出无限增长，也避免逐成员查询拖慢鉴权。
const collabMaxMembers = 50

// collabCapabilities 按有效角色推导能力。所有未知/空角色均返回零值能力
// （只读 false），调用方无需再写角色判断，避免新增端点时漏掉某个角色分支。
type collabCapabilities struct {
	Read         bool
	Submit       bool
	Cancel       bool
	WriteProject bool
	ReadProject  bool
	Manage       bool
	Presence     bool
}

func capabilitiesForCollabRole(role string) collabCapabilities {
	switch role {
	case model.CollabRoleOwner:
		return collabCapabilities{Read: true, Submit: true, Cancel: true, WriteProject: true, ReadProject: true, Manage: true, Presence: true}
	case model.CollabRoleEditor:
		return collabCapabilities{Read: true, Submit: true, Cancel: true, WriteProject: true, ReadProject: true, Presence: true}
	case model.CollabRoleViewer:
		return collabCapabilities{Read: true, ReadProject: true, Presence: true}
	default:
		return collabCapabilities{}
	}
}

// collabSession 是一次会话协作鉴权的合成结果。
// Found 为 false 或 Role 为空都表示“无访问权”，但外部响应统一 404，避免泄露会话存在性。
type collabSession struct {
	Found         bool
	Role          string
	OwnerID       string
	SessionTenant int16
	GlobalEnabled bool
	SessionOpen   bool
}

func (c collabSession) Caps() collabCapabilities {
	return capabilitiesForCollabRole(c.Role)
}

// resolveCollabSession 以 PG 成员关系 + 全局开关计算操作者对会话的有效角色。
//
// 与既有 owner 校验不同，非 owner 必须同时满足：全局 collab 打开、会话 collab 打开、
// 成员角色合法且与 owner 同租户。数据库不可用直接返回错误，绝不按匿名成员放行。
// owner 仍保持原有语义（会话 user_id 匹配即 owner），不受全局开关影响。
func resolveCollabSession(ctx context.Context, mgr *session.Manager, store *settings.Store, sessionID string, claims *auth.Claims) (collabSession, error) {
	out := collabSession{}
	if claims == nil || claims.UserID == "" {
		return out, fmt.Errorf("not authenticated")
	}
	if mgr == nil {
		return out, fmt.Errorf("session manager unavailable")
	}
	access, err := mgr.ResolveAccess(ctx, sessionID, claims.UserID)
	if err != nil {
		return out, err
	}
	if !access.Found {
		return out, nil
	}
	out.Found = true
	out.OwnerID = access.OwnerID
	out.SessionTenant = access.TenantID
	out.SessionOpen = access.CollabEnabled
	out.GlobalEnabled = store != nil && store.CollabEnabled(ctx)

	// 租户检查只约束非 owner 协作：owner 老路径不按 claims.TenantID 二次过滤，保持兼容。
	if access.OwnerID != claims.UserID && access.TenantID != smTenantID(claims) {
		return out, nil
	}
	out.Role = model.EffectiveCollabRole(claims.UserID, access, out.GlobalEnabled)
	return out, nil
}

// collabRequestSession 解析会话协作上下文并直接写出错误响应。
// 无权限/不存在统一 404，数据库故障 503（fail-closed）。
func collabRequestSession(w http.ResponseWriter, r *http.Request, mgr *session.Manager, store *settings.Store, require func(collabCapabilities) bool) (collabSession, *auth.Claims, bool) {
	return authorizeCollab(w, r, mgr, store, r.PathValue("id"), require)
}

// authorizeCollab 是显式传入会话 id 的鉴权入口（供路由变量不是 {id} 的处理器复用）。
// 所有错误口径与 collabRequestSession 一致：无法确认返回 503，无角色返回 404。
func authorizeCollab(w http.ResponseWriter, r *http.Request, mgr *session.Manager, store *settings.Store, sessionID string, require func(collabCapabilities) bool) (collabSession, *auth.Claims, bool) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return collabSession{}, nil, false
	}
	collab, err := resolveCollabSession(r.Context(), mgr, store, sessionID, claims)
	if err != nil {
		ServiceUnavailable(w, "collaboration access cannot be verified, please retry")
		return collabSession{}, claims, false
	}
	if !collab.Found || collab.Role == "" {
		NotFound(w, "session not found")
		return collabSession{}, claims, false
	}
	if require != nil && !require(collab.Caps()) {
		Forbidden(w, "collaboration permission denied")
		return collabSession{}, claims, false
	}
	return collab, claims, true
}

func collabRoleFromInput(raw string) string {
	role := strings.ToLower(strings.TrimSpace(raw))
	if model.ValidMemberRole(role) {
		return role
	}
	return ""
}
