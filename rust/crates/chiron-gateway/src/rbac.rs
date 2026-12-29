//! 最小 RBAC：角色到权限点的静态映射与判定。
//!
//! 角色与权限点对齐旧 Go `internal/auth/jwt.go` 的 `RolePermissions`：
//! `owner` / `admin` 拥有全部权限，`user` 拥有对话读写与工具执行权限；
//! 网关既有的 [`ROLE_MEMBER`](crate::config::ROLE_MEMBER) 与旧 `user` 等价。
//! 另外提供只读角色 `readonly`（仅 `chat:read`）。未知角色默认没有任何权限（fail-closed）。
//!
//! 这里只做“角色 → 权限集合”的静态映射，不实现每用户自定义策略引擎。
//! 旧 Go 的 `RequirePlatformOwner` 这类“平台 owner 角色 + 权限点”双闸门不在本模块内：
//! 涉及平台级操作时，调用方仍需额外校验角色本身。

use crate::config::{ROLE_ADMIN, ROLE_MEMBER, ROLE_OWNER, ROLE_READONLY, ROLE_USER};

/// 读取会话与消息。
pub const PERM_CHAT_READ: &str = "chat:read";
/// 创建/删除会话、发送消息。
pub const PERM_CHAT_WRITE: &str = "chat:write";
/// 执行工具。
pub const PERM_TOOLS_EXECUTE: &str = "tools:execute";
/// 读取管理后台数据。
pub const PERM_ADMIN_READ: &str = "admin:read";
/// 修改管理后台设置。
pub const PERM_ADMIN_WRITE: &str = "admin:write";
/// 管理用户。
pub const PERM_USERS_MANAGE: &str = "users:manage";
/// 读取审计记录。
pub const PERM_AUDIT_READ: &str = "audit:read";
/// 管理企业功能。
pub const PERM_ENT_MANAGE: &str = "ent:manage";
/// 管理策略。
pub const PERM_POLICY_MANAGE: &str = "policy:manage";
/// 管理市场。
pub const PERM_MARKET_MANAGE: &str = "market:manage";
/// 管理 SSO。
pub const PERM_SSO_MANAGE: &str = "sso:manage";
/// 管理计费套餐。
pub const PERM_BILLING_MANAGE: &str = "billing:manage";

/// owner / admin 的全部权限（与旧 Go `RolePermissions` 一致）。
const ADMIN_PERMISSIONS: &[&str] = &[
    PERM_CHAT_READ,
    PERM_CHAT_WRITE,
    PERM_TOOLS_EXECUTE,
    PERM_ADMIN_READ,
    PERM_ADMIN_WRITE,
    PERM_USERS_MANAGE,
    PERM_AUDIT_READ,
    PERM_ENT_MANAGE,
    PERM_POLICY_MANAGE,
    PERM_MARKET_MANAGE,
    PERM_SSO_MANAGE,
    PERM_BILLING_MANAGE,
];

/// 普通成员（旧 `user`）的权限。
const MEMBER_PERMISSIONS: &[&str] = &[PERM_CHAT_READ, PERM_CHAT_WRITE, PERM_TOOLS_EXECUTE];

/// 只读角色仅能读取会话。
const READONLY_PERMISSIONS: &[&str] = &[PERM_CHAT_READ];

/// 未知角色默认无权限。
const NO_PERMISSIONS: &[&str] = &[];

/// 返回角色拥有的权限集合；未知角色返回空集合。
pub fn permissions_for(role: &str) -> &'static [&'static str] {
    match role {
        ROLE_OWNER | ROLE_ADMIN => ADMIN_PERMISSIONS,
        ROLE_MEMBER | ROLE_USER => MEMBER_PERMISSIONS,
        ROLE_READONLY => READONLY_PERMISSIONS,
        _ => NO_PERMISSIONS,
    }
}

/// 判断角色是否拥有权限点；未知角色始终返回 `false`。
pub fn can(role: &str, permission: &str) -> bool {
    permissions_for(role).contains(&permission)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_PERMISSIONS: &[&str] = &[
        PERM_CHAT_READ,
        PERM_CHAT_WRITE,
        PERM_TOOLS_EXECUTE,
        PERM_ADMIN_READ,
        PERM_ADMIN_WRITE,
        PERM_USERS_MANAGE,
        PERM_AUDIT_READ,
        PERM_ENT_MANAGE,
        PERM_POLICY_MANAGE,
        PERM_MARKET_MANAGE,
        PERM_SSO_MANAGE,
        PERM_BILLING_MANAGE,
    ];

    #[test]
    fn owner_and_admin_have_every_permission() {
        for role in [ROLE_OWNER, ROLE_ADMIN] {
            assert_eq!(permissions_for(role).len(), ALL_PERMISSIONS.len());
            for permission in ALL_PERMISSIONS {
                assert!(can(role, permission), "{role} must have {permission}");
            }
            assert!(!can(role, "not:a:permission"));
        }
    }

    #[test]
    fn member_and_legacy_user_have_chat_and_tools_only() {
        for role in [ROLE_MEMBER, ROLE_USER] {
            for permission in [PERM_CHAT_READ, PERM_CHAT_WRITE, PERM_TOOLS_EXECUTE] {
                assert!(can(role, permission), "{role} must have {permission}");
            }
            for permission in [
                PERM_ADMIN_READ,
                PERM_ADMIN_WRITE,
                PERM_USERS_MANAGE,
                PERM_AUDIT_READ,
                PERM_ENT_MANAGE,
                PERM_POLICY_MANAGE,
                PERM_MARKET_MANAGE,
                PERM_SSO_MANAGE,
                PERM_BILLING_MANAGE,
            ] {
                assert!(!can(role, permission), "{role} must not have {permission}");
            }
        }
    }

    #[test]
    fn readonly_can_only_read_chat() {
        assert!(can(ROLE_READONLY, PERM_CHAT_READ));
        for permission in ALL_PERMISSIONS
            .iter()
            .filter(|permission| **permission != PERM_CHAT_READ)
        {
            assert!(
                !can(ROLE_READONLY, permission),
                "readonly must not have {permission}"
            );
        }
    }

    #[test]
    fn unknown_roles_fail_closed() {
        for role in [
            "",
            "guest",
            "OWNER",
            "Admin",
            " owner ",
            "root",
            "superadmin",
        ] {
            assert!(permissions_for(role).is_empty(), "{role:?} must be unknown");
            assert!(!can(role, PERM_CHAT_READ));
            assert!(!can(role, PERM_CHAT_WRITE));
            assert!(!can(role, PERM_ADMIN_WRITE));
        }
    }
}
