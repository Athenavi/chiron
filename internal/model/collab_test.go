package model

import "testing"

func TestEffectiveCollabRole(t *testing.T) {
	tests := []struct {
		name     string
		actor    string
		access   SessionAccess
		global   bool
		wantRole string
	}{
		{name: "owner 不依赖全局开关", actor: "u-owner", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: false}, global: false, wantRole: CollabRoleOwner},
		{name: "访问记录不存在按非成员", actor: "u-a", access: SessionAccess{Found: false, OwnerID: "u-owner"}, global: true, wantRole: ""},
		{name: "空操作者恒拒绝", actor: "", access: SessionAccess{Found: true, OwnerID: "u-owner"}, global: true, wantRole: ""},
		{name: "全局开关关闭时成员失效", actor: "u-a", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: true, MemberRole: CollabRoleEditor}, global: false, wantRole: ""},
		{name: "会话开关关闭时成员失效", actor: "u-a", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: false, MemberRole: CollabRoleEditor}, global: true, wantRole: ""},
		{name: "非法成员角色拒绝", actor: "u-a", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: true, MemberRole: CollabRoleOwner}, global: true, wantRole: ""},
		{name: "editor 双开关打开生效", actor: "u-a", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: true, MemberRole: CollabRoleEditor}, global: true, wantRole: CollabRoleEditor},
		{name: "viewer 双开关打开只读", actor: "u-a", access: SessionAccess{Found: true, OwnerID: "u-owner", CollabEnabled: true, MemberRole: CollabRoleViewer}, global: true, wantRole: CollabRoleViewer},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := EffectiveCollabRole(tc.actor, tc.access, tc.global); got != tc.wantRole {
				t.Fatalf("EffectiveCollabRole() = %q, want %q", got, tc.wantRole)
			}
		})
	}
}

func TestValidMemberRole(t *testing.T) {
	for _, role := range []string{CollabRoleEditor, CollabRoleViewer} {
		if !ValidMemberRole(role) {
			t.Fatalf("ValidMemberRole(%q) = false", role)
		}
	}
	for _, role := range []string{"", CollabRoleOwner, "admin", "EDITOR", " owner "} {
		if ValidMemberRole(role) {
			t.Fatalf("ValidMemberRole(%q) = true", role)
		}
	}
}
