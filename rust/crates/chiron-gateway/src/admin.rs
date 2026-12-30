//! 管理后台 HTTP API：服务端 owner / admin RBAC 门禁、租户内用户列表与角色修改、审计列表。
//!
//! 真实路由（当前切片）：
//! - `GET /v1/admin/users?limit=&offset=&q=`：分页列出**当前认证用户所在租户**的安全用户投影
//!   （id / username / name / email / role / createdAt / updatedAt；绝不查询或返回口令哈希、
//!   令牌、密钥）；`q` 按用户名 / 显示名 / 邮箱 / 角色做大小写不敏感的子串过滤（`%` / `_`
//!   按字面量匹配）。需要 `users:manage` 权限（仅 owner / admin）。
//! - `PATCH /v1/admin/users/{id}`：修改租户内用户角色，请求体只接受 `{"role":"..."}`，角色
//!   必须是 `owner` / `admin` / `member` / `readonly` 之一。成功 200 返回更新后的安全用户
//!   投影；每次成功写操作都在**同一事务**内写入审计事件（`admin.user.role_updated`），
//!   存储/审计写入失败返回 500 且角色回滚。需要 `users:manage`。规则：
//!   * 目标不存在或属于其他租户 → 404（不泄漏存在性）；
//!   * 操作者不能修改自己的角色 → 403；
//!   * `admin` 不能修改 owner / admin，也不能授予 owner / admin → 403；
//!   * owner 可设置任意规范角色，但不能把租户内最后一个 owner 降级 → 409 `conflict`；
//!   * 未知字段、非法 JSON、缺失/非字符串 `role` → 400；非法角色值 → 400。
//! - `GET /v1/admin/audit?limit=&offset=`：分页列出当前租户的审计事件（时间倒序）。需要
//!   `audit:read` 权限（仅 owner / admin）；`details` 是写入时已脱敏的 JSON 对象。
//!
//! 鉴权顺序：每个处理器先只根据 `Authorization: Bearer` 解析并校验权限（401 未认证、
//! 403 角色缺少权限），之后才读取/解析 query、路径参数或请求体。因此 `member` / `readonly`
//! 即使携带非法分页、非法 JSON 或非法角色值也只会得到 403，不会得到参数校验错误或存在性信息。
//! 未注入管理存储或存储失败一律 500（fail-closed，不返回假空列表或假成功）。
//!
//! 本切片**未实现**（不在 UI 上提供假控件）：用户删除/禁用/邀请/重置口令/强制下线/吊销令牌、
//! 全局设置、模型/Provider/密钥池、价格/用量管理、Monitor 指标、队列/缓存、诊断、数据存储、
//! 分享、Personas、知识库配置、市场来源、依赖安装、保留/备份/导出。审计目前只记录管理写操作
//! 中的“修改用户角色”；登录、审批、文件操作等尚未接入审计。

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use chiron_store::{
    ADMIN_USER_DEFAULT_PAGE_LIMIT, ADMIN_USER_PAGE_MAX_LIMIT, ADMIN_USER_SEARCH_MAX_CHARS,
    AUDIT_DEFAULT_PAGE_LIMIT, AUDIT_PAGE_MAX_LIMIT, AdminUserPage, AdminUserRecord, AuditPage,
    RoleChangeOutcome, SqliteStore, StoreError, is_assignable_role,
};
use serde::Deserialize;

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INVALID_SETTING_VALUE,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_SETTING_CONFLICT, ERROR_CODE_UNKNOWN_SETTING,
    ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS, ERROR_MESSAGE_INVALID_REQUEST_BODY,
    ERROR_MESSAGE_INVALID_SETTING_VALUE, ERROR_MESSAGE_NOT_FOUND, ERROR_MESSAGE_SETTING_CONFLICT,
    ERROR_MESSAGE_UNKNOWN_SETTING,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission, success_json,
};
use crate::settings::{RuntimeSettingUpdateError, update_runtime_setting};

/// 管理员用户列表 / 角色修改的根路径。
pub const ADMIN_USERS_PATH: &str = "/v1/admin/users";
/// 单个管理员用户路径模板（axum 0.8 路径参数语法）。
pub const ADMIN_USER_ITEM_PATH: &str = "/v1/admin/users/{id}";
/// 当前租户审计列表路径。
pub const ADMIN_AUDIT_PATH: &str = "/v1/admin/audit";
/// 运行时设置列表 / 批量读取路径（`GET`，需要 `admin:read`）。
pub const ADMIN_SETTINGS_PATH: &str = "/v1/admin/settings";
/// 单个运行时设置更新路径（`PUT`，需要 `admin:write`）。
pub const ADMIN_SETTING_ITEM_PATH: &str = "/v1/admin/settings/{key}";

/// 管理员用户列表默认分页大小。
pub const ADMIN_USERS_DEFAULT_LIMIT: u32 = ADMIN_USER_DEFAULT_PAGE_LIMIT as u32;
/// 管理员用户列表最大分页大小。
pub const ADMIN_USERS_MAX_LIMIT: u32 = ADMIN_USER_PAGE_MAX_LIMIT as u32;
/// 用户搜索串最大字符数。
pub const ADMIN_USERS_SEARCH_MAX_CHARS: usize = ADMIN_USER_SEARCH_MAX_CHARS;
/// 审计列表默认分页大小。
pub const ADMIN_AUDIT_DEFAULT_LIMIT: u32 = AUDIT_DEFAULT_PAGE_LIMIT as u32;
/// 审计列表最大分页大小。
pub const ADMIN_AUDIT_MAX_LIMIT: u32 = AUDIT_PAGE_MAX_LIMIT as u32;

/// 400 文案：管理列表的分页 / 搜索参数非法。
pub const ERROR_MESSAGE_INVALID_ADMIN_QUERY: &str = "admin query parameters are invalid";
/// 400 文案：角色值不是受支持的规范角色。
pub const ERROR_MESSAGE_INVALID_ROLE: &str = "role must be one of owner, admin, member, readonly";
/// 409 错误码：与租户状态冲突（最后一个 owner 不能降级）。
pub const ERROR_CODE_ADMIN_CONFLICT: &str = "conflict";
/// 409 文案：租户内最后一个 owner 不能被降级。
pub const ERROR_MESSAGE_LAST_OWNER: &str = "the last owner of the tenant cannot be demoted";

/// 管理存储操作的结果分类（路由据此映射 400 / 403 / 404 / 409 / 500）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminOutcome<T> {
    /// 成功，附带结果。
    Success(T),
    /// 输入非法（分页 / 搜索 / 角色值）；路由返回 400。
    Invalid,
    /// 目标不存在，或不属于操作者所在租户；路由返回 404（不泄漏存在性）。
    NotFound,
    /// 操作者无权执行该动作；路由返回 403。
    Forbidden,
    /// 与当前租户状态冲突（最后一个 owner）；路由返回 409。
    Conflict,
    /// 存储未注入、失败或数据损坏；路由返回 500（fail-closed）。
    Unavailable,
}

/// 管理后台存储接缝。
///
/// 实现必须线程安全；所有方法只使用传入 [`AuthUser`] 的 `id` 与 `tenant_id` 作用域，
/// 不得信任调用方传入其他租户信息。鉴权（401/403 角色门禁）已由路由在处理参数之前完成，
/// 存储实现仍需在事务内复核操作者的实时角色与目标归属（纵深防御）。
pub trait AdminStore: Send + Sync {
    /// 分页列出 `user.tenant_id` 租户内的安全用户投影。
    fn try_list_users(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        query: Option<&str>,
    ) -> AdminOutcome<AdminUserPage>;

    /// 修改 `user.tenant_id` 租户内某个用户的角色，并在同一事务写审计。
    fn try_change_user_role(
        &self,
        user: &AuthUser,
        target_user_id: &str,
        role: &str,
    ) -> AdminOutcome<AdminUserRecord>;

    /// 分页列出 `user.tenant_id` 当前租户的审计事件。
    fn try_list_audit(&self, user: &AuthUser, limit: u32, offset: u32) -> AdminOutcome<AuditPage>;
}

/// 基于 [`SqliteStore`] 的 [`AdminStore`] 实现；共享调用方打开的数据库连接。
pub struct SqliteAdminStore {
    store: Arc<SqliteStore>,
}

impl SqliteAdminStore {
    /// 用已打开并迁移到 schema v11 的 SQLite 存储构造。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

fn outcome_from_store_error<T>(error: StoreError) -> AdminOutcome<T> {
    match error {
        StoreError::InvalidInput(_) => AdminOutcome::Invalid,
        StoreError::NotFound { .. } => AdminOutcome::NotFound,
        StoreError::Sqlite(_)
        | StoreError::Json(_)
        | StoreError::Io(_)
        | StoreError::LockPoisoned
        | StoreError::Conflict(_)
        | StoreError::UnsupportedSchema { .. } => AdminOutcome::Unavailable,
    }
}

impl AdminStore for SqliteAdminStore {
    fn try_list_users(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        query: Option<&str>,
    ) -> AdminOutcome<AdminUserPage> {
        match self.store.list_admin_users(
            user.tenant_id,
            i64::from(limit),
            i64::from(offset),
            query,
        ) {
            Ok(page) => AdminOutcome::Success(page),
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_change_user_role(
        &self,
        user: &AuthUser,
        target_user_id: &str,
        role: &str,
    ) -> AdminOutcome<AdminUserRecord> {
        match self
            .store
            .change_user_role_with_audit(user.tenant_id, &user.id, target_user_id, role)
        {
            Ok(RoleChangeOutcome::Updated { user, .. }) => AdminOutcome::Success(user),
            Ok(RoleChangeOutcome::NotFound) => AdminOutcome::NotFound,
            Ok(RoleChangeOutcome::Forbidden) => AdminOutcome::Forbidden,
            Ok(RoleChangeOutcome::LastOwner) => AdminOutcome::Conflict,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_list_audit(&self, user: &AuthUser, limit: u32, offset: u32) -> AdminOutcome<AuditPage> {
        match self.store.list_audit_events(
            user.tenant_id,
            i64::from(limit),
            i64::from(offset),
            None,
        ) {
            Ok(page) => AdminOutcome::Success(page),
            Err(error) => outcome_from_store_error(error),
        }
    }
}

// ---------------------------------------------------------------------------
// 请求解析与错误响应
// ---------------------------------------------------------------------------

/// `PATCH /v1/admin/users/{id}` 的请求体：只接受字符串 `role`，未知字段拒绝。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeRoleRequest {
    role: String,
}

fn bad_request(message: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

fn invalid_admin_query() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_ADMIN_QUERY)
}

fn invalid_role() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_ROLE)
}

fn admin_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

fn forbidden() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        ERROR_CODE_FORBIDDEN,
        ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS,
    )
}

fn last_owner_conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_ADMIN_CONFLICT,
        ERROR_MESSAGE_LAST_OWNER,
    )
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 解码 `application/x-www-form-urlencoded` 的单个组件：`+` → 空格，`%XX` 按字节解码，
/// 结果必须是 UTF-8；非法转义返回 `None`（由调用方映射为 400）。
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// 在鉴权后解析 query；格式错误（非法百分号转义 / 非 UTF-8）返回 `None`。
fn parse_query(raw: Option<&str>) -> Option<HashMap<String, String>> {
    let mut params = HashMap::new();
    let Some(raw) = raw else {
        return Some(params);
    };
    if raw.is_empty() {
        return Some(params);
    }
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.insert(percent_decode(key)?, percent_decode(value)?);
    }
    Some(params)
}

/// 解析 `limit` / `offset`：`limit` 默认 `default_limit`、必须在 `1..=max_limit`；
/// `offset` 默认 0、必须能解析为非负 32 位整数。其他值返回 400。
fn parse_admin_pagination(
    params: &HashMap<String, String>,
    default_limit: u32,
    max_limit: u32,
) -> Result<(u32, u32), Response> {
    let limit = match params.get("limit") {
        None => default_limit,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=max_limit).contains(&value) => value,
            _ => return Err(invalid_admin_query()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) => value,
            Err(_) => return Err(invalid_admin_query()),
        },
    };
    Ok((limit, offset))
}

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

/// `GET /v1/admin/users?limit=&offset=&q=`：分页列出当前租户用户（需要 `users:manage`）。
///
/// 先鉴权再解析 query：未认证 401、member/readonly 403（即使分页参数非法也返回 403），
/// 之后非法分页 / 超长搜索串 400、存储未注入或失败 500。
pub(crate) async fn list_admin_users(State(state): State<AppState>, request: Request) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_USERS_MANAGE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(params) = parse_query(request.uri().query()) else {
        return invalid_admin_query();
    };
    let (limit, offset) =
        match parse_admin_pagination(&params, ADMIN_USERS_DEFAULT_LIMIT, ADMIN_USERS_MAX_LIMIT) {
            Ok(pagination) => pagination,
            Err(response) => return response,
        };
    let query = match params.get("q") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.chars().count() > ADMIN_USERS_SEARCH_MAX_CHARS {
                    return invalid_admin_query();
                }
                Some(trimmed)
            }
        }
    };
    let Some(store) = state.admin_store() else {
        return internal_error();
    };
    match store.try_list_users(&user, limit, offset, query) {
        AdminOutcome::Success(page) => success_json(StatusCode::OK, page),
        AdminOutcome::Invalid => invalid_admin_query(),
        AdminOutcome::Unavailable
        | AdminOutcome::NotFound
        | AdminOutcome::Forbidden
        | AdminOutcome::Conflict => internal_error(),
    }
}

/// `PATCH /v1/admin/users/{id}`：修改当前租户内用户角色（需要 `users:manage`）。
///
/// 鉴权在路径 / 请求体解析之前：未认证 401，member/readonly 403（即使 body 非法也返回 403）；
/// 之后路径解码失败或 body 非法 400，角色值非法 400，目标不存在/跨租户 404，越权 403，
/// 最后 owner 降级 409，存储/审计失败 500；成功 200 返回更新后的安全用户投影。
pub(crate) async fn change_admin_user_role(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_USERS_MANAGE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Path(target_user_id) = match path {
        Ok(path) => path,
        Err(_) => return bad_request(ERROR_MESSAGE_INVALID_REQUEST_BODY),
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: ChangeRoleRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let role = payload.role.trim();
    if !is_assignable_role(role) {
        return invalid_role();
    }
    let Some(store) = state.admin_store() else {
        return internal_error();
    };
    match store.try_change_user_role(&user, &target_user_id, role) {
        AdminOutcome::Success(record) => success_json(StatusCode::OK, record),
        AdminOutcome::Invalid => invalid_role(),
        AdminOutcome::NotFound => admin_not_found(),
        AdminOutcome::Forbidden => forbidden(),
        AdminOutcome::Conflict => last_owner_conflict(),
        AdminOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/admin/audit?limit=&offset=`：分页列出当前租户审计事件（需要 `audit:read`）。
///
/// 先鉴权再解析 query：未认证 401、member/readonly 403，之后非法分页 400、存储未注入/失败 500。
pub(crate) async fn list_admin_audit(State(state): State<AppState>, request: Request) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_AUDIT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(params) = parse_query(request.uri().query()) else {
        return invalid_admin_query();
    };
    let (limit, offset) =
        match parse_admin_pagination(&params, ADMIN_AUDIT_DEFAULT_LIMIT, ADMIN_AUDIT_MAX_LIMIT) {
            Ok(pagination) => pagination,
            Err(response) => return response,
        };
    let Some(store) = state.admin_store() else {
        return internal_error();
    };
    match store.try_list_audit(&user, limit, offset) {
        AdminOutcome::Success(page) => success_json(StatusCode::OK, page),
        AdminOutcome::Invalid => invalid_admin_query(),
        AdminOutcome::Unavailable
        | AdminOutcome::NotFound
        | AdminOutcome::Forbidden
        | AdminOutcome::Conflict => internal_error(),
    }
}

/// `GET /v1/admin/settings`：读取全部白名单运行时设置的生效/持久化/默认视图。
///
/// 需要 `admin:read`（owner/admin）。响应逐键包含 `effective`、`stored`、`default`、
/// `source`（`default`/`config`/`database`）、`requiresRestart`、`restartPending`、
/// `revision`、`updatedAt`。不包含任何秘密值；这些设置键本身也不允许保存秘密。
pub(crate) async fn list_admin_settings(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        return response;
    }
    let view = match state.runtime_settings().read() {
        Ok(settings) => settings.view_all(),
        Err(_) => return internal_error(),
    };
    success_json(StatusCode::OK, view)
}

/// `PUT /v1/admin/settings/{key}`：以 CAS 语义更新一个运行时设置并写审计。
///
/// 需要 `admin:write`（owner/admin）。请求体：
/// `{"value": <类型化值>, "expectedRevision": <u64>}`；首次写入用 `0`。成功 200 返回
/// 单个设置视图；未知键/非法值 400；revision 不匹配 409；存储未注入或失败 500。
/// 热更新键立即生效；需重启键返回 `effective` 旧值、`stored` 新值和
/// `restartPending: true`，下次启动按新值构建 tower 层。
pub(crate) async fn update_admin_setting(
    State(state): State<AppState>,
    path: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Path(key) = match path {
        Ok(path) => path,
        Err(_) => return bad_request(ERROR_MESSAGE_INVALID_REQUEST_BODY),
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: UpdateSettingRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match update_runtime_setting(
        &state,
        &user,
        &key,
        payload.value,
        payload.expected_revision,
    ) {
        Ok(view) => success_json(StatusCode::OK, view),
        Err(RuntimeSettingUpdateError::UnknownKey) => error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_UNKNOWN_SETTING,
            ERROR_MESSAGE_UNKNOWN_SETTING,
        ),
        Err(RuntimeSettingUpdateError::InvalidValue(_)) => error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_INVALID_SETTING_VALUE,
            ERROR_MESSAGE_INVALID_SETTING_VALUE,
        ),
        Err(RuntimeSettingUpdateError::Conflict { .. }) => error_response(
            StatusCode::CONFLICT,
            ERROR_CODE_SETTING_CONFLICT,
            ERROR_MESSAGE_SETTING_CONFLICT,
        ),
        Err(RuntimeSettingUpdateError::Unavailable) => internal_error(),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateSettingRequest {
    value: serde_json::Value,
    expected_revision: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding_handles_plus_percent_and_errors() {
        let params = parse_query(Some("limit=10&q=alice+bob%40x&offset=0")).expect("query");
        assert_eq!(params.get("limit").map(String::as_str), Some("10"));
        assert_eq!(params.get("q").map(String::as_str), Some("alice bob@x"));
        assert_eq!(params.get("offset").map(String::as_str), Some("0"));
        assert!(parse_query(None).expect("no query").is_empty());
        assert!(parse_query(Some("")).expect("empty query").is_empty());
        assert_eq!(
            parse_query(Some("q=%E4%B8%BB%E7%AE%A1")).expect("utf8")["q"],
            "主管"
        );
        // Malformed escapes and non-UTF-8 bytes are rejected instead of silently rewritten.
        assert!(parse_query(Some("q=%")).is_none());
        assert!(parse_query(Some("q=%zz")).is_none());
        assert!(parse_query(Some("q=%ff")).is_none());
    }

    #[test]
    fn pagination_defaults_bounds_and_errors() {
        let params = parse_query(Some("q=x")).expect("query");
        assert_eq!(
            parse_admin_pagination(&params, 50, 100).expect("defaults"),
            (50, 0)
        );
        let params = parse_query(Some("limit=100&offset=7")).expect("query");
        assert_eq!(
            parse_admin_pagination(&params, 50, 100).expect("boundary"),
            (100, 7)
        );
        for bad in [
            "limit=0",
            "limit=101",
            "limit=-1",
            "limit=abc",
            "limit=",
            "offset=-1",
            "offset=abc",
            "offset=4294967296",
        ] {
            let params = parse_query(Some(bad)).expect("query");
            assert!(
                parse_admin_pagination(&params, 50, 100).is_err(),
                "{bad} must be rejected"
            );
        }
    }
}
