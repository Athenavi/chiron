package session

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/Athenavi/chiron/internal/model"
	"github.com/jackc/pgx/v5"
)

// ResolveAccess 查询会话 owner、租户、协作开关及当前操作者是否在成员表中。
//
// 单独走一条只读查询而不是复用 GetSession 的 Redis 快照：成员角色会在任意副本立即变化，
// 若命中旧缓存，刚被移除的协作者仍能提交；因此鉴权路径始终以 PG 为真相源。
// 会话不存在返回 Found=false（调用方映射 404），数据库不可用返回错误（调用方 fail-closed）。
func (m *Manager) ResolveAccess(ctx context.Context, sessionID, actorID string) (model.SessionAccess, error) {
	var out model.SessionAccess
	if strings.TrimSpace(sessionID) == "" || strings.TrimSpace(actorID) == "" {
		return out, nil
	}
	if m.pool == nil {
		return out, fmt.Errorf("session access: database not available")
	}
	var tenantID int
	err := m.pool.QueryRow(ctx,
		`SELECT COALESCE(s.user_id::text, ''), COALESCE(s.tenant_id, 0)::int,
		        COALESCE(s.collab_enabled, false), COALESCE(m.role, '')
		   FROM sessions s
		   LEFT JOIN session_members m
		     ON m.session_id = s.id AND m.user_id = $2
		  WHERE s.id = $1`, sessionID, actorID).
		Scan(&out.OwnerID, &tenantID, &out.CollabEnabled, &out.MemberRole)
	if errors.Is(err, pgx.ErrNoRows) {
		return out, nil
	}
	if err != nil {
		return out, fmt.Errorf("resolve session access: %w", err)
	}
	out.Found = true
	out.TenantID = int16(tenantID)
	return out, nil
}

// SetCollabEnabled 写入会话级协作开关。未命中会话返回 ErrSessionNotFound。
// 不推进 updated_at：这是权限偏好，不是会话内容活动，避免列表顺序突然变化。
func (m *Manager) SetCollabEnabled(ctx context.Context, sessionID string, enabled bool) error {
	if strings.TrimSpace(sessionID) == "" {
		return fmt.Errorf("session id is required")
	}
	if m.pool == nil {
		return fmt.Errorf("set session collab: database not available")
	}
	tag, err := m.pool.Exec(ctx,
		`UPDATE sessions SET collab_enabled = $2 WHERE id = $1`, sessionID, enabled)
	if err != nil {
		return fmt.Errorf("set session collab: %w", err)
	}
	if tag.RowsAffected() == 0 {
		return fmt.Errorf("%w: %s", ErrSessionNotFound, sessionID)
	}
	m.evictCache(ctx, sessionID)
	return nil
}

// ListSessionMembers 返回会话已邀请的协作者（不含 owner）。
func (m *Manager) ListSessionMembers(ctx context.Context, sessionID string) ([]model.SessionMember, error) {
	out := []model.SessionMember{}
	if m.pool == nil {
		return out, fmt.Errorf("list session members: database not available")
	}
	rows, err := m.pool.Query(ctx,
		`SELECT session_id, user_id, role, COALESCE(invited_by, ''), joined_at, updated_at
		   FROM session_members
		  WHERE session_id = $1
		  ORDER BY joined_at ASC, user_id ASC`, sessionID)
	if err != nil {
		return out, fmt.Errorf("list session members: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var member model.SessionMember
		if err := rows.Scan(&member.SessionID, &member.UserID, &member.Role, &member.InvitedBy, &member.JoinedAt, &member.UpdatedAt); err != nil {
			return out, fmt.Errorf("scan session member: %w", err)
		}
		out = append(out, member)
	}
	if err := rows.Err(); err != nil {
		return out, fmt.Errorf("iterate session members: %w", err)
	}
	return out, nil
}

// UpsertSessionMember 新增或调整成员角色。owner 不能作为成员写入（由 API 先拒绝）。
func (m *Manager) UpsertSessionMember(ctx context.Context, sessionID, userID, role, invitedBy string) error {
	if strings.TrimSpace(sessionID) == "" || strings.TrimSpace(userID) == "" {
		return fmt.Errorf("session member requires session id and user id")
	}
	if !model.ValidMemberRole(role) {
		return fmt.Errorf("invalid session member role: %s", role)
	}
	if m.pool == nil {
		return fmt.Errorf("upsert session member: database not available")
	}
	_, err := m.pool.Exec(ctx,
		`INSERT INTO session_members (session_id, user_id, role, invited_by, joined_at, updated_at)
		 VALUES ($1, $2, $3, $4, NOW(), NOW())
		 ON CONFLICT (session_id, user_id) DO UPDATE
		   SET role = EXCLUDED.role, invited_by = EXCLUDED.invited_by, updated_at = NOW()`,
		sessionID, userID, role, invitedBy)
	if err != nil {
		return fmt.Errorf("upsert session member: %w", err)
	}
	return nil
}

// UpdateSessionMemberRole 只调整已有成员的角色；返回 false 表示该用户并非成员。
func (m *Manager) UpdateSessionMemberRole(ctx context.Context, sessionID, userID, role string) (bool, error) {
	if strings.TrimSpace(sessionID) == "" || strings.TrimSpace(userID) == "" {
		return false, fmt.Errorf("session member requires session id and user id")
	}
	if !model.ValidMemberRole(role) {
		return false, fmt.Errorf("invalid session member role: %s", role)
	}
	if m.pool == nil {
		return false, fmt.Errorf("update session member: database not available")
	}
	tag, err := m.pool.Exec(ctx,
		`UPDATE session_members SET role = $3, updated_at = NOW()
		  WHERE session_id = $1 AND user_id = $2`, sessionID, userID, role)
	if err != nil {
		return false, fmt.Errorf("update session member: %w", err)
	}
	return tag.RowsAffected() > 0, nil
}

// DeleteSessionMember 移除一名协作者；返回是否确有记录被删除。
func (m *Manager) DeleteSessionMember(ctx context.Context, sessionID, userID string) (bool, error) {
	if strings.TrimSpace(sessionID) == "" || strings.TrimSpace(userID) == "" {
		return false, fmt.Errorf("session member requires session id and user id")
	}
	if m.pool == nil {
		return false, fmt.Errorf("delete session member: database not available")
	}
	tag, err := m.pool.Exec(ctx,
		`DELETE FROM session_members WHERE session_id = $1 AND user_id = $2`, sessionID, userID)
	if err != nil {
		return false, fmt.Errorf("delete session member: %w", err)
	}
	return tag.RowsAffected() > 0, nil
}

// SessionMemberJoinedAt 仅用于 API 响应构造中的零值兜底判断，避免出现 year 1 的时间串。
func SessionMemberJoinedAt(member model.SessionMember) time.Time {
	if member.JoinedAt.IsZero() {
		return time.Now().UTC()
	}
	return member.JoinedAt
}
