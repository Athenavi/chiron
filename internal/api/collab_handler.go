package api

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/broadcast"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/model"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
	"github.com/jackc/pgx/v5"
)

// CollabHandler 提供会话协作的成员管理、会话开关与在场心跳。
// 权限统一走 resolveCollabSession：非成员 404，能力不足 403，存储故障 503（fail-closed）。
type CollabHandler struct {
	sessionMgr    *session.Manager
	settingsStore *settings.Store
	hub           *broadcast.Hub
	presence      *collabPresenceStore
}

func NewCollabHandler(sessionMgr *session.Manager, store *settings.Store, hub *broadcast.Hub) *CollabHandler {
	return &CollabHandler{
		sessionMgr:    sessionMgr,
		settingsStore: store,
		hub:           hub,
		presence:      newCollabPresenceStore(),
	}
}

func (h *CollabHandler) RegisterRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	route := func(hfn http.HandlerFunc) http.Handler { return authMW(rlMW(hfn)) }
	mux.Handle("GET /v1/collab/config", route(h.GetConfig))
	mux.Handle("GET /v1/conversations/{id}/collaboration", route(h.GetCollaboration))
	mux.Handle("PUT /v1/conversations/{id}/collaboration", route(h.UpdateCollaboration))
	mux.Handle("POST /v1/conversations/{id}/collaboration/members", route(h.AddMember))
	mux.Handle("PATCH /v1/conversations/{id}/collaboration/members/{uid}", route(h.UpdateMember))
	mux.Handle("DELETE /v1/conversations/{id}/collaboration/members/me", route(h.Leave))
	mux.Handle("DELETE /v1/conversations/{id}/collaboration/members/{uid}", route(h.RemoveMember))
	mux.Handle("POST /v1/conversations/{id}/collaboration/presence", route(h.Heartbeat))
}

type collabMemberView struct {
	UserID    string     `json:"user_id"`
	Email     string     `json:"email,omitempty"`
	Name      string     `json:"name,omitempty"`
	Role      string     `json:"role"`
	InvitedBy string     `json:"invited_by,omitempty"`
	JoinedAt  *time.Time `json:"joined_at,omitempty"`
	UpdatedAt *time.Time `json:"updated_at,omitempty"`
}

type collabStateView struct {
	SessionID     string             `json:"session_id"`
	Enabled       bool               `json:"enabled"`
	GlobalEnabled bool               `json:"global_enabled"`
	Role          string             `json:"role"`
	CanManage     bool               `json:"can_manage"`
	OwnerID       string             `json:"owner_id"`
	Members       []collabMemberView `json:"members"`
}

// GetConfig 只暴露全局开关与上限，供前端在会话外决定是否请求协作状态。
func (h *CollabHandler) GetConfig(w http.ResponseWriter, r *http.Request) {
	if auth.GetClaims(r.Context()) == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	OK(w, map[string]interface{}{
		"enabled":     h.globalEnabled(r.Context()),
		"max_members": collabMaxMembers,
	})
}

func (h *CollabHandler) globalEnabled(ctx context.Context) bool {
	return h.settingsStore != nil && h.settingsStore.CollabEnabled(ctx)
}

func (h *CollabHandler) GetCollaboration(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Read })
	if !ok {
		return
	}
	h.writeState(w, r, collab, claims)
}

func (h *CollabHandler) UpdateCollaboration(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Manage })
	if !ok {
		return
	}
	var body struct {
		Enabled *bool `json:"enabled"`
	}
	if err := DecodeJSON(w, r, &body); err != nil || body.Enabled == nil {
		BadRequest(w, "enabled is required")
		return
	}
	enabled := *body.Enabled
	if enabled && !collab.GlobalEnabled {
		Forbidden(w, "collaboration is disabled by the administrator")
		return
	}
	sessionID := r.PathValue("id")
	if err := h.sessionMgr.SetCollabEnabled(r.Context(), sessionID, enabled); err != nil {
		if errors.Is(err, session.ErrSessionNotFound) {
			NotFound(w, "session not found")
			return
		}
		ServiceUnavailable(w, "failed to update collaboration setting")
		return
	}
	collab.SessionOpen = enabled
	h.audit(r, claims, "session.collab_update", sessionID, map[string]interface{}{"enabled": enabled})
	h.publish(r.Context(), sessionID, "update", claims.UserID)
	h.writeState(w, r, collab, claims)
}

func (h *CollabHandler) AddMember(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Manage })
	if !ok {
		return
	}
	var body struct {
		UserID string `json:"user_id"`
		Email  string `json:"email"`
		Role   string `json:"role"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	role := collabRoleFromInput(body.Role)
	if role == "" {
		BadRequest(w, "role must be editor or viewer")
		return
	}
	target, err := lookupCollabUser(r.Context(), strings.TrimSpace(body.UserID), strings.TrimSpace(body.Email), collab.SessionTenant)
	if err != nil {
		if errors.Is(err, errCollabUserNotFound) {
			NotFound(w, "user not found")
			return
		}
		ServiceUnavailable(w, "user lookup failed")
		return
	}
	if target.ID == collab.OwnerID {
		BadRequest(w, "session owner cannot be invited as a member")
		return
	}
	sessionID := r.PathValue("id")
	existing, err := h.sessionMgr.ListSessionMembers(r.Context(), sessionID)
	if err != nil {
		ServiceUnavailable(w, "failed to load collaboration members")
		return
	}
	alreadyMember := false
	for _, member := range existing {
		if member.UserID == target.ID {
			alreadyMember = true
			break
		}
	}
	if !alreadyMember && len(existing) >= collabMaxMembers {
		JSON(w, http.StatusConflict, APIResponse{Success: false, Error: "collaboration member limit reached"})
		return
	}
	if err := h.sessionMgr.UpsertSessionMember(r.Context(), sessionID, target.ID, role, claims.UserID); err != nil {
		ServiceUnavailable(w, "failed to save collaboration member")
		return
	}
	h.audit(r, claims, "session.collab_member_add", sessionID, map[string]interface{}{
		"member_id": target.ID, "role": role, "updated": alreadyMember,
	})
	h.publish(r.Context(), sessionID, "member_add", target.ID)
	h.writeState(w, r, collab, claims)
}

func (h *CollabHandler) UpdateMember(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Manage })
	if !ok {
		return
	}
	targetID := strings.TrimSpace(r.PathValue("uid"))
	if targetID == "" {
		BadRequest(w, "member id is required")
		return
	}
	if targetID == collab.OwnerID {
		BadRequest(w, "session owner role cannot be changed")
		return
	}
	var body struct {
		Role string `json:"role"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	role := collabRoleFromInput(body.Role)
	if role == "" {
		BadRequest(w, "role must be editor or viewer")
		return
	}
	sessionID := r.PathValue("id")
	updated, err := h.sessionMgr.UpdateSessionMemberRole(r.Context(), sessionID, targetID, role)
	if err != nil {
		ServiceUnavailable(w, "failed to update collaboration member")
		return
	}
	if !updated {
		NotFound(w, "collaboration member not found")
		return
	}
	h.audit(r, claims, "session.collab_member_update", sessionID, map[string]interface{}{"member_id": targetID, "role": role})
	h.publish(r.Context(), sessionID, "member_update", targetID)
	h.writeState(w, r, collab, claims)
}

func (h *CollabHandler) RemoveMember(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Manage })
	if !ok {
		return
	}
	targetID := strings.TrimSpace(r.PathValue("uid"))
	if targetID == "" {
		BadRequest(w, "member id is required")
		return
	}
	if targetID == collab.OwnerID {
		BadRequest(w, "session owner cannot be removed")
		return
	}
	sessionID := r.PathValue("id")
	removed, err := h.sessionMgr.DeleteSessionMember(r.Context(), sessionID, targetID)
	if err != nil {
		ServiceUnavailable(w, "failed to remove collaboration member")
		return
	}
	if !removed {
		NotFound(w, "collaboration member not found")
		return
	}
	h.audit(r, claims, "session.collab_member_remove", sessionID, map[string]interface{}{"member_id": targetID})
	h.publish(r.Context(), sessionID, "member_remove", targetID)
	h.writeState(w, r, collab, claims)
}

// Leave 让协作者主动退出；owner 不可退出（只能由 owner 管理或删除会话）。
func (h *CollabHandler) Leave(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Read })
	if !ok {
		return
	}
	if collab.Role == model.CollabRoleOwner || claims.UserID == collab.OwnerID {
		BadRequest(w, "session owner cannot leave collaboration")
		return
	}
	sessionID := r.PathValue("id")
	removed, err := h.sessionMgr.DeleteSessionMember(r.Context(), sessionID, claims.UserID)
	if err != nil {
		ServiceUnavailable(w, "failed to leave collaboration")
		return
	}
	if !removed {
		NotFound(w, "collaboration member not found")
		return
	}
	h.audit(r, claims, "session.collab_member_leave", sessionID, map[string]interface{}{"member_id": claims.UserID})
	h.publish(r.Context(), sessionID, "member_leave", claims.UserID)
	OK(w, map[string]interface{}{"left": true})
}

func (h *CollabHandler) Heartbeat(w http.ResponseWriter, r *http.Request) {
	collab, claims, ok := collabRequestSession(w, r, h.sessionMgr, h.settingsStore, func(c collabCapabilities) bool { return c.Presence })
	if !ok {
		return
	}
	var body struct {
		State string `json:"state"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	state, ok := normalizeCollabPresenceState(body.State)
	if !ok {
		BadRequest(w, "state must be active or idle")
		return
	}
	entries, err := h.presence.touch(r.Context(), r.PathValue("id"), claims.UserID, state)
	if err != nil {
		ServiceUnavailable(w, "failed to update collaboration presence")
		return
	}
	OK(w, map[string]interface{}{
		"members":     entries,
		"ttl_seconds": int(collabPresenceTTL / time.Second),
		"role":        collab.Role,
	})
}

func (h *CollabHandler) writeState(w http.ResponseWriter, r *http.Request, collab collabSession, claims *auth.Claims) {
	sessionID := r.PathValue("id")
	members, err := h.memberViews(r.Context(), sessionID, collab)
	if err != nil {
		ServiceUnavailable(w, "failed to load collaboration members")
		return
	}
	OK(w, collabStateView{
		SessionID:     sessionID,
		Enabled:       collab.SessionOpen,
		GlobalEnabled: collab.GlobalEnabled,
		Role:          collab.Role,
		CanManage:     capabilitiesForCollabRole(collab.Role).Manage,
		OwnerID:       collab.OwnerID,
		Members:       members,
	})
}

func (h *CollabHandler) memberViews(ctx context.Context, sessionID string, collab collabSession) ([]collabMemberView, error) {
	out := make([]collabMemberView, 0, 4)
	owner, err := lookupCollabUserByID(ctx, collab.OwnerID, collab.SessionTenant)
	if err != nil && !errors.Is(err, errCollabUserNotFound) {
		return nil, err
	}
	out = append(out, collabMemberView{
		UserID: collab.OwnerID,
		Email:  owner.Email,
		Name:   owner.Name,
		Role:   model.CollabRoleOwner,
	})
	if db.Pool == nil {
		return nil, fmt.Errorf("collaboration members: database not available")
	}
	rows, err := db.Pool.Query(ctx,
		`SELECT m.user_id, m.role, COALESCE(m.invited_by, ''),
		        m.joined_at, m.updated_at,
		        COALESCE(u.email, ''), COALESCE(u.name, '')
		   FROM session_members m
		   LEFT JOIN users u ON u.id = m.user_id AND u.tenant_id = $2
		  WHERE m.session_id = $1
		  ORDER BY m.joined_at ASC, m.user_id ASC`, sessionID, collab.SessionTenant)
	if err != nil {
		return nil, fmt.Errorf("list collaboration members: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var m collabMemberView
		var joinedAt, updatedAt time.Time
		if err := rows.Scan(&m.UserID, &m.Role, &m.InvitedBy, &joinedAt, &updatedAt, &m.Email, &m.Name); err != nil {
			return nil, fmt.Errorf("scan collaboration member: %w", err)
		}
		joined, updated := joinedAt, updatedAt
		m.JoinedAt = &joined
		m.UpdatedAt = &updated
		out = append(out, m)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("iterate collaboration members: %w", err)
	}
	return out, nil
}

func (h *CollabHandler) audit(r *http.Request, claims *auth.Claims, action, sessionID string, meta map[string]interface{}) {
	if claims == nil {
		return
	}
	ip := r.Header.Get("X-Forwarded-For")
	if ip == "" {
		ip = r.RemoteAddr
	}
	tenant := smTenantID(claims)
	if tenant <= 0 {
		tenant = db.DefaultTenantID
	}
	db.AuditLog(r.Context(), claims.UserID, tenant, action, "session/"+sessionID, "collaboration", ip, meta)
}

func (h *CollabHandler) publish(ctx context.Context, sessionID, action, subjectID string) {
	if h.hub == nil {
		return
	}
	h.hub.Publish(broadcast.Event{
		Type:      "collab_changed",
		SessionID: sessionID,
		Data: map[string]interface{}{
			"action":  action,
			"user_id": subjectID,
		},
	})
	_ = ctx
}

var errCollabUserNotFound = errors.New("collaboration user not found")

type collabUser struct {
	ID    string
	Email string
	Name  string
}

func lookupCollabUserByID(ctx context.Context, userID string, tenantID int16) (collabUser, error) {
	if strings.TrimSpace(userID) == "" {
		return collabUser{}, errCollabUserNotFound
	}
	if db.Pool == nil {
		return collabUser{}, fmt.Errorf("collaboration user lookup: database not available")
	}
	var u collabUser
	err := db.Pool.QueryRow(ctx,
		`SELECT id, COALESCE(email, ''), COALESCE(name, '')
		   FROM users WHERE id = $1 AND tenant_id = $2`, userID, tenantID).
		Scan(&u.ID, &u.Email, &u.Name)
	if errors.Is(err, pgx.ErrNoRows) {
		return collabUser{}, errCollabUserNotFound
	}
	if err != nil {
		slog.Warn("collaboration user lookup failed", "error", err)
		return collabUser{}, fmt.Errorf("lookup collaboration user: %w", err)
	}
	return u, nil
}

func lookupCollabUser(ctx context.Context, userID, email string, tenantID int16) (collabUser, error) {
	if userID != "" {
		return lookupCollabUserByID(ctx, userID, tenantID)
	}
	if email == "" {
		return collabUser{}, errCollabUserNotFound
	}
	if db.Pool == nil {
		return collabUser{}, fmt.Errorf("collaboration user lookup: database not available")
	}
	var u collabUser
	err := db.Pool.QueryRow(ctx,
		`SELECT id, COALESCE(email, ''), COALESCE(name, '')
		   FROM users
		  WHERE lower(COALESCE(email, '')) = lower($1) AND tenant_id = $2
		  LIMIT 1`, email, tenantID).
		Scan(&u.ID, &u.Email, &u.Name)
	if errors.Is(err, pgx.ErrNoRows) {
		return collabUser{}, errCollabUserNotFound
	}
	if err != nil {
		slog.Warn("collaboration user lookup failed", "error", err)
		return collabUser{}, fmt.Errorf("lookup collaboration user: %w", err)
	}
	return u, nil
}
