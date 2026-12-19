package model

import "time"

// 会话协作角色。owner 由 sessions.user_id 推导，不落成员表；成员表只接受以下两种角色。
const (
	CollabRoleOwner  = "owner"
	CollabRoleEditor = "editor"
	CollabRoleViewer = "viewer"
)

// ValidMemberRole 判断角色能否授予普通成员（owner 不可被邀请/转让）。
func ValidMemberRole(role string) bool {
	return role == CollabRoleEditor || role == CollabRoleViewer
}

// SessionMember 是一条会话协作成员记录。
type SessionMember struct {
	SessionID string    `json:"session_id"`
	UserID    string    `json:"user_id"`
	Role      string    `json:"role"`
	InvitedBy string    `json:"invited_by,omitempty"`
	JoinedAt  time.Time `json:"joined_at"`
	UpdatedAt time.Time `json:"updated_at"`
}

// SessionAccess 是一次鉴权查询得到的会话事实。
// Found=false 表示会话不存在或查询不可用；调用方必须按拒绝处理（fail-closed）。
type SessionAccess struct {
	Found         bool
	OwnerID       string
	TenantID      int16
	CollabEnabled bool
	MemberRole    string
}

// EffectiveCollabRole 把会话事实与全局开关合成为当前操作者的有效角色。
//
// 判定顺序刻意 fail-closed：owner 保留原所有权；任何 vacal 状态都回落空串。
// （拼写检查：空串表示非成员，调用方返回 404 而非泄露会话存在。）
func EffectiveCollabRole(actorID string, access SessionAccess, globalEnabled bool) string {
	if !access.Found || actorID == "" {
		return ""
	}
	if access.OwnerID != "" && access.OwnerID == actorID {
		return CollabRoleOwner
	}
	if !globalEnabled || !access.CollabEnabled {
		return ""
	}
	if !ValidMemberRole(access.MemberRole) {
		return ""
	}
	return access.MemberRole
}
