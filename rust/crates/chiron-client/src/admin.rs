//! DTOs for the Admin API (`/v1/admin/users`, `/v1/admin/audit`).
//!
//! The gateway enforces owner / admin RBAC server-side: unauthenticated callers get HTTP 401
//! (the client clears its token and returns [`crate::ClientError::Unauthenticated`]), while
//! `member` / `readonly` callers get HTTP 403 (surfaced as
//! [`crate::ClientError::HttpStatus`] with `status = 403`). User records returned here are the
//! gateway's safe projection: there is deliberately no password hash, token, or secret field.
//!
//! Current server slice: list users (search + pagination), change a user's role (audited in
//! the same transaction), and list the current tenant's audit events. Not implemented (and
//! not represented by these DTOs): user delete / disable / invite / password reset / force
//! logout, global settings, providers, pricing, monitors, diagnostics, backups, exports.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default page size for `GET /v1/admin/users`.
pub const ADMIN_USERS_DEFAULT_LIMIT: u32 = 50;
/// Maximum page size accepted by `GET /v1/admin/users`.
pub const ADMIN_USERS_MAX_LIMIT: u32 = 100;
/// Maximum character length of the user search query (trimmed).
pub const ADMIN_USERS_SEARCH_MAX_CHARS: usize = 100;
/// Default page size for `GET /v1/admin/audit`.
pub const ADMIN_AUDIT_DEFAULT_LIMIT: u32 = 50;
/// Maximum page size accepted by `GET /v1/admin/audit`.
pub const ADMIN_AUDIT_MAX_LIMIT: u32 = 100;

/// Canonical role: tenant owner.
pub const ADMIN_ROLE_OWNER: &str = "owner";
/// Canonical role: tenant administrator.
pub const ADMIN_ROLE_ADMIN: &str = "admin";
/// Canonical role: regular member.
pub const ADMIN_ROLE_MEMBER: &str = "member";
/// Canonical role: read-only member.
pub const ADMIN_ROLE_READONLY: &str = "readonly";

/// Roles that can be assigned through `PATCH /v1/admin/users/{id}`.
pub const ADMIN_ASSIGNABLE_ROLES: [&str; 4] = [
    ADMIN_ROLE_OWNER,
    ADMIN_ROLE_ADMIN,
    ADMIN_ROLE_MEMBER,
    ADMIN_ROLE_READONLY,
];

/// Legacy role name for regular members found in old data; read-only in the UI and not
/// accepted as a new role value by the gateway.
pub const ADMIN_ROLE_LEGACY_USER: &str = "user";

/// One tenant user, as exposed by the Admin API's safe projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUser {
    /// User id.
    pub id: String,
    /// Username (may be empty).
    #[serde(default)]
    pub username: String,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Email (may be empty).
    #[serde(default)]
    pub email: String,
    /// Current role (`owner` / `admin` / `member` / `readonly`, or legacy `user`).
    pub role: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

impl AdminUser {
    /// Whether the role is an administrative one (`owner` / `admin`).
    pub fn is_admin(&self) -> bool {
        matches!(self.role.as_str(), ADMIN_ROLE_OWNER | ADMIN_ROLE_ADMIN)
    }
}

/// One page of users from `GET /v1/admin/users`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserPage {
    /// Users on this page (oldest first, per the gateway).
    pub items: Vec<AdminUser>,
    /// Total users matching the query in the current tenant.
    pub total: u64,
    /// Requested page size.
    pub limit: u32,
    /// Requested offset.
    pub offset: u32,
}

impl AdminUserPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Query parameters for `GET /v1/admin/users`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminUserQuery {
    /// Optional substring filter over username / name / email / role.
    pub search: Option<String>,
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into the matching users.
    pub offset: u32,
}

impl Default for AdminUserQuery {
    fn default() -> Self {
        Self {
            search: None,
            limit: ADMIN_USERS_DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

impl AdminUserQuery {
    /// Default first page with no search filter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the search string.
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// One audit event in the current tenant, from `GET /v1/admin/audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEvent {
    /// Event id.
    pub id: String,
    /// Tenant that owns the event.
    pub tenant_id: i64,
    /// User id that performed the action.
    pub actor_user_id: String,
    /// Action identifier, e.g. `admin.user.role_updated`.
    pub action: String,
    /// Target object type, e.g. `user`.
    #[serde(default)]
    pub target_type: String,
    /// Target object id (may be empty for tenant-level actions).
    #[serde(default)]
    pub target_id: String,
    /// Already-redacted JSON details written by the gateway.
    #[serde(default)]
    pub details: Value,
    /// Event time in Unix milliseconds.
    pub created_at: i64,
}

/// One page of audit events from `GET /v1/admin/audit` (newest first).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AuditPage {
    /// Events on this page.
    pub items: Vec<AuditEvent>,
    /// Total events in the current tenant.
    pub total: u64,
    /// Requested page size.
    pub limit: u32,
    /// Requested offset.
    pub offset: u32,
}

impl AuditPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Query parameters for `GET /v1/admin/audit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditQuery {
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into the audit events.
    pub offset: u32,
}

impl Default for AuditQuery {
    fn default() -> Self {
        Self {
            limit: ADMIN_AUDIT_DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

impl AuditQuery {
    /// Default first page.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// Request body for changing a user's role (`PATCH /v1/admin/users/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeAdminRoleRequest {
    /// New canonical role (`owner` / `admin` / `member` / `readonly`).
    pub role: String,
}

impl ChangeAdminRoleRequest {
    /// Build a role change request.
    pub fn new(role: impl Into<String>) -> Self {
        Self { role: role.into() }
    }
}
