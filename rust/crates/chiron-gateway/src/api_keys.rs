//! 用户 API Key：一次性明文签发、脱敏列表、按 id 查询 / 吊销，以及 Bearer 鉴权接入。
//!
//! 路由（与旧 main 的用户侧契约一致）：
//! - `GET /v1/api-keys`：列出当前用户（当前租户）的全部 Key，含已吊销；只返回脱敏元数据；
//! - `POST /v1/api-keys`：创建 Key，请求体 `{"name":"...","scopes":["chat:read", ...]}`；
//!   响应是唯一一次返回明文 `key` 的地方；
//! - `GET /v1/api-keys/{id}`：读取当前用户的一把 Key 的脱敏元数据；
//! - `DELETE /v1/api-keys/{id}`：吊销当前用户的一把 Key（软删除，写 `revokedAt`）。
//!
//! 以上管理路由**只接受交互式登录会话**（`Authorization: Bearer` 的会话令牌）。用 API Key
//! 访问这些路由返回 403；改密与资料更新同样拒绝 API Key，避免长期凭据自行续期或改写账号。
//!
//! 安全约束：
//! - 明文格式为 `chiron_ak_` + 32 字节 CSPRNG（64 位小写十六进制），只在创建响应出现一次；
//!   数据库只保存整串明文的 SHA-256 十六进制摘要、非秘密展示前缀 / 末尾标识，以及名称、
//!   白名单 scopes 与时间戳；明文既不入库也不进审计 / 日志；
//! - scopes 默认只授予 `chat:read`（最小权限），只接受
//!   `chat:read` / `chat:write` / `tools:execute`；请求的 scope 必须同时被创建者当前角色
//!   拥有，且白名单永久排除所有管理权限；
//! - API Key 通过现有 `Authorization: Bearer` 路径认证（与登录会话令牌并存）。每次使用时
//!   按完整 SHA-256 查找未吊销行、原子更新 `last_used_at`，并同时复核当前用户存在、租户
//!   一致、scope 命中与当前角色仍拥有该权限；任一不满足即 401/403，绝不放大角色权限；
//! - 吊销立即生效（认证查询只接受 `revoked_at IS NULL`）；角色降级后 Key 立即失去超出
//!   新角色的 scope；账号被删除后 Key 因找不到用户立即 401。

use std::fmt;
use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_store::{
    ApiKeyCreateOutcome as StoreApiKeyCreateOutcome, ApiKeyRecord,
    ApiKeyRevokeOutcome as StoreApiKeyRevokeOutcome, NewApiKey as StoreNewApiKey, SqliteStore,
    StoreError,
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::{AuthUser, token_digest};
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED,
    ERROR_MESSAGE_NOT_FOUND, ERROR_MESSAGE_UNAUTHORIZED,
};
use crate::error::error_response;
use crate::id::{prefixed_id, random_hex};
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_authenticated, success_json,
};

/// 用户 API Key 集合路径。
pub const API_KEYS_PATH: &str = "/v1/api-keys";
/// 单把 Key 的路径模板（axum 0.8 路径参数语法）。
pub const API_KEY_ITEM_PATH: &str = "/v1/api-keys/{id}";

/// 明文 Key 的可识别前缀（与 2 字符的登录会话 `chiron_` 前缀可区分）。
pub const API_KEY_TOKEN_PREFIX: &str = "chiron_ak_";
/// 明文随机部分的字节数（32 字节 = 256 bit，十六进制编码后 64 字符）。
pub const API_KEY_RANDOM_BYTES: usize = 32;
/// 明文 Key 的总长度：前缀 + 随机十六进制。
pub const API_KEY_TOKEN_LEN: usize = API_KEY_TOKEN_PREFIX.len() + API_KEY_RANDOM_BYTES * 2;
/// Key 资源 id 前缀。
pub const API_KEY_ID_PREFIX: &str = "ak_";
/// 展示前缀截取的字符数（包含协议前缀）。
pub const API_KEY_DISPLAY_PREFIX_CHARS: usize = 16;
/// 展示末尾标识截取的字符数。
pub const API_KEY_DISPLAY_SUFFIX_CHARS: usize = 4;
/// 未显式指定 scopes 时的最小权限默认值。
pub const API_KEY_DEFAULT_SCOPE: &str = rbac::PERM_CHAT_READ;
/// API Key 明确允许的权限白名单（永久排除管理类权限）。
pub const API_KEY_ALLOWED_PERMISSIONS: [&str; 3] = [
    rbac::PERM_CHAT_READ,
    rbac::PERM_CHAT_WRITE,
    rbac::PERM_TOOLS_EXECUTE,
];

/// 400 文案：名称缺失、空白或超长。
pub const ERROR_MESSAGE_INVALID_API_KEY_NAME: &str = "api key name must be 1-128 characters";
/// 400 文案：scopes 为空、含未知值或类型不符。
pub const ERROR_MESSAGE_INVALID_API_KEY_SCOPES: &str =
    "scopes must be a non-empty subset of chat:read, chat:write, tools:execute";
/// 403 文案：请求的 scopes 超出当前角色权限。
pub const ERROR_MESSAGE_API_KEY_SCOPE_FORBIDDEN: &str =
    "requested scopes exceed your current role permissions";
/// 400 文案：达到每用户有效 Key 上限。
pub const ERROR_MESSAGE_API_KEY_LIMIT: &str =
    "too many active api keys; revoke one before creating another";
/// 403 文案：有效的 API Key 访问只允许交互式会话的路由。
pub const ERROR_MESSAGE_SESSION_REQUIRED: &str =
    "api key credentials cannot access this endpoint; sign in with an interactive session";

/// 一次签发产生的明文与派生标识；`token` 只用于创建响应，绝不持久化或记录。
#[derive(Clone, PartialEq, Eq)]
pub struct GeneratedApiKey {
    /// 明文凭据，仅在创建响应中返回一次。
    pub token: String,
    /// 明文整串的 SHA-256 小写十六进制摘要（入库值）。
    pub key_hash: String,
    /// 非秘密展示前缀。
    pub key_prefix: String,
    /// 非秘密展示末尾标识。
    pub key_suffix: String,
}

impl fmt::Debug for GeneratedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeneratedApiKey")
            .field("token", &"<redacted>")
            .field("key_hash", &"<redacted>")
            .field("key_prefix", &self.key_prefix)
            .field("key_suffix", &self.key_suffix)
            .finish()
    }
}

/// 用操作系统 CSPRNG 生成一把新 Key 及其摘要 / 展示标识。
pub fn generate_api_key() -> GeneratedApiKey {
    let token = format!("{API_KEY_TOKEN_PREFIX}{}", random_hex(API_KEY_RANDOM_BYTES));
    let key_hash = hash_api_key(&token);
    let key_prefix = token.chars().take(API_KEY_DISPLAY_PREFIX_CHARS).collect();
    let key_suffix = token
        .chars()
        .rev()
        .take(API_KEY_DISPLAY_SUFFIX_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    GeneratedApiKey {
        token,
        key_hash,
        key_prefix,
        key_suffix,
    }
}

/// 明文 Key 的 SHA-256 小写十六进制摘要（与登录会话令牌摘要同一算法实现）。
pub fn hash_api_key(token: &str) -> String {
    token_digest(token)
}

/// 判断字符串是否具有 API Key 的完整形状（固定前缀、固定长度、全小写十六进制）。
pub fn looks_like_api_key(token: &str) -> bool {
    token.len() == API_KEY_TOKEN_LEN
        && token.starts_with(API_KEY_TOKEN_PREFIX)
        && token[API_KEY_TOKEN_PREFIX.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 校验并规范化名称：trim 后非空且不超过 128 个 Unicode 字符。
pub fn normalize_api_key_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    (!name.is_empty() && name.chars().count() <= chiron_store::API_KEY_NAME_MAX_CHARS)
        .then(|| name.to_owned())
}

/// 请求的 scopes 非法：空数组、空字符串、未知 scope 或非白名单权限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidRequestedScopes;

impl fmt::Display for InvalidRequestedScopes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("requested scopes are invalid")
    }
}

impl std::error::Error for InvalidRequestedScopes {}

/// 校验并规范化请求的 scopes：缺省为只读 `chat:read`，去重后按白名单固定顺序返回。
///
/// 空数组、空字符串、未知 scope 或非白名单权限一律拒绝。
pub fn normalize_requested_scopes(
    scopes: Option<Vec<String>>,
) -> Result<Vec<String>, InvalidRequestedScopes> {
    let requested = match scopes {
        None => vec![API_KEY_DEFAULT_SCOPE.to_owned()],
        Some(scopes) if scopes.is_empty() => return Err(InvalidRequestedScopes),
        Some(scopes) => scopes,
    };
    let mut normalized: Vec<&str> = Vec::new();
    for raw in &requested {
        let scope = raw.trim();
        let Some(allowed) = API_KEY_ALLOWED_PERMISSIONS
            .iter()
            .copied()
            .find(|allowed| *allowed == scope)
        else {
            return Err(InvalidRequestedScopes);
        };
        if !normalized.contains(&allowed) {
            normalized.push(allowed);
        }
    }
    if normalized.is_empty() {
        return Err(InvalidRequestedScopes);
    }
    let mut ordered = Vec::with_capacity(normalized.len());
    for allowed in API_KEY_ALLOWED_PERMISSIONS {
        if normalized.contains(&allowed) {
            ordered.push(allowed.to_owned());
        }
    }
    Ok(ordered)
}

/// 存储创建 / 列表 / 吊销的结果分类（路由据此映射 HTTP 状态码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyOutcome<T> {
    /// 成功，附带结果。
    Success(T),
    /// 输入非法（名称 / scopes / 展示标识等）；路由返回 400。
    Invalid,
    /// 请求的 scopes 超出创建者当前角色权限；路由返回 403。
    Forbidden,
    /// 当前用户有效 Key 数已达上限；路由返回 400。
    LimitReached,
    /// 资源不存在、不属于当前用户 / 租户或已吊销；路由返回 404。
    NotFound,
    /// 存储未注入、失败或数据损坏；路由返回 500（fail-closed）。
    Unavailable,
}

/// 创建 Key 的存储入参；明文由处理器生成，这里只携带摘要与非秘密标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewApiKeyMaterial {
    /// 资源 id。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 规范化后的 scopes。
    pub scopes: Vec<String>,
    /// 明文摘要（SHA-256 hex），不是明文。
    pub key_hash: String,
    /// 非秘密展示前缀。
    pub key_prefix: String,
    /// 非秘密展示末尾标识。
    pub key_suffix: String,
}

/// API Key 管理存储接缝（按当前 [`AuthUser`] 的 `id` + `tenant_id` 隔离）。
pub trait ApiKeyStore: Send + Sync {
    /// 创建 Key 并写入审计。实现必须再次校验 scopes 不超过创建者当前角色权限。
    fn try_create(&self, user: &AuthUser, new: NewApiKeyMaterial) -> ApiKeyOutcome<ApiKeyRecord>;
    /// 列出当前用户的全部 Key（含已吊销），按创建时间倒序。
    fn try_list(&self, user: &AuthUser) -> ApiKeyOutcome<Vec<ApiKeyRecord>>;
    /// 读取当前用户的一把 Key，不存在 / 属于他人 / 已吊销之外的状态都返回原记录；不存在 404。
    fn try_get(&self, user: &AuthUser, id: &str) -> ApiKeyOutcome<ApiKeyRecord>;
    /// 吊销当前用户的一把 Key；不存在、属于他人或此前已吊销均返回 NotFound。
    fn try_revoke(&self, user: &AuthUser, id: &str) -> ApiKeyOutcome<ApiKeyRecord>;
    /// 用明文摘要认证未吊销的 Key 并更新 `last_used_at`；失败返回 `None`。
    fn try_authenticate(&self, key_hash: &str) -> Option<ApiKeyRecord>;
    /// 读取摘要对应的未吊销 Key（不更新使用时间）；不存在或已吊销返回 `None`。
    fn try_find_active(&self, key_hash: &str) -> Option<ApiKeyRecord>;
}

/// 基于 [`SqliteStore`] 的 [`ApiKeyStore`] 实现；共享调用方打开的数据库连接。
pub struct SqliteApiKeyStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteApiKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteApiKeyStore").finish_non_exhaustive()
    }
}

impl SqliteApiKeyStore {
    /// 用调用方已打开并迁移到 schema v16 的 SQLite 存储构造。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

fn outcome_from_store_error<T>(error: StoreError) -> ApiKeyOutcome<T> {
    match error {
        StoreError::InvalidInput(_) => ApiKeyOutcome::Invalid,
        StoreError::NotFound { .. } => ApiKeyOutcome::NotFound,
        StoreError::Sqlite(_)
        | StoreError::Json(_)
        | StoreError::Io(_)
        | StoreError::LockPoisoned
        | StoreError::Conflict(_)
        | StoreError::UnsupportedSchema { .. } => ApiKeyOutcome::Unavailable,
    }
}

impl ApiKeyStore for SqliteApiKeyStore {
    fn try_create(&self, user: &AuthUser, new: NewApiKeyMaterial) -> ApiKeyOutcome<ApiKeyRecord> {
        // 纵深防御：不信任调用方传入的角色 / 租户快照，按库中当前用户记录重新校验。
        let live = match self.store.get_user(&user.id) {
            Ok(Some(live)) => live,
            Ok(None) => return ApiKeyOutcome::NotFound,
            Err(error) => {
                tracing::error!(%error, "sqlite api key store: failed to read user before create");
                return ApiKeyOutcome::Unavailable;
            }
        };
        if live.tenant_id != user.tenant_id {
            return ApiKeyOutcome::NotFound;
        }
        if new.scopes.is_empty() {
            return ApiKeyOutcome::Invalid;
        }
        for scope in &new.scopes {
            if !API_KEY_ALLOWED_PERMISSIONS.contains(&scope.as_str()) {
                return ApiKeyOutcome::Invalid;
            }
            if !rbac::can(&live.role, scope) {
                return ApiKeyOutcome::Forbidden;
            }
        }
        let now = chiron_store::now_ms();
        let store_new = StoreNewApiKey::new(
            new.id,
            live.tenant_id,
            &live.id,
            new.name,
            new.key_hash,
            new.key_prefix,
            new.key_suffix,
            new.scopes,
            now,
        );
        match self.store.create_api_key(store_new) {
            Ok(StoreApiKeyCreateOutcome::Created(record)) => ApiKeyOutcome::Success(record),
            Ok(StoreApiKeyCreateOutcome::LimitReached) => ApiKeyOutcome::LimitReached,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_list(&self, user: &AuthUser) -> ApiKeyOutcome<Vec<ApiKeyRecord>> {
        match self.store.list_api_keys(user.tenant_id, &user.id) {
            Ok(keys) => ApiKeyOutcome::Success(keys),
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_get(&self, user: &AuthUser, id: &str) -> ApiKeyOutcome<ApiKeyRecord> {
        match self.store.get_api_key(user.tenant_id, &user.id, id) {
            Ok(Some(record)) => ApiKeyOutcome::Success(record),
            Ok(None) => ApiKeyOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => ApiKeyOutcome::NotFound,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_revoke(&self, user: &AuthUser, id: &str) -> ApiKeyOutcome<ApiKeyRecord> {
        match self
            .store
            .revoke_api_key(user.tenant_id, &user.id, id, chiron_store::now_ms())
        {
            Ok(StoreApiKeyRevokeOutcome::Revoked(record)) => ApiKeyOutcome::Success(record),
            // 与旧 main 一致：已吊销 / 不属于自己 / 不存在都回 404，不泄漏 id 是否存在。
            Ok(StoreApiKeyRevokeOutcome::AlreadyRevoked(_))
            | Ok(StoreApiKeyRevokeOutcome::NotFound) => ApiKeyOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => ApiKeyOutcome::NotFound,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_authenticate(&self, key_hash: &str) -> Option<ApiKeyRecord> {
        match self
            .store
            .authenticate_api_key(key_hash, chiron_store::now_ms())
        {
            Ok(record) => record,
            Err(error) => {
                tracing::error!(%error, "sqlite api key store: authentication lookup failed");
                None
            }
        }
    }

    fn try_find_active(&self, key_hash: &str) -> Option<ApiKeyRecord> {
        match self.store.find_active_api_key_by_hash(key_hash) {
            Ok(record) => record,
            Err(error) => {
                tracing::error!(%error, "sqlite api key store: active-key lookup failed");
                None
            }
        }
    }
}

/// API Key 的脱敏对外视图：不含明文、摘要、或 `key_hash` 字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyView {
    /// 资源 id。
    pub id: String,
    /// 名称。
    pub name: String,
    /// 非秘密展示前缀。
    pub key_prefix: String,
    /// 非秘密展示末尾标识。
    pub key_suffix: String,
    /// 脱敏串（前缀…末尾）。
    pub masked_key: String,
    /// 规范化后的 scopes。
    pub scopes: Vec<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近使用时间（Unix 毫秒）。
    pub last_used_at: Option<i64>,
    /// 吊销时间（Unix 毫秒）。
    pub revoked_at: Option<i64>,
    /// 是否已吊销。
    pub revoked: bool,
}

impl From<&ApiKeyRecord> for ApiKeyView {
    fn from(record: &ApiKeyRecord) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            key_prefix: record.key_prefix.clone(),
            key_suffix: record.key_suffix.clone(),
            masked_key: record.masked_key(),
            scopes: record.scopes.clone(),
            created_at: record.created_at,
            last_used_at: record.last_used_at,
            revoked_at: record.revoked_at,
            revoked: record.is_revoked(),
        }
    }
}

/// 创建响应：在脱敏视图之外唯一一次附带明文 `key`。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatedApiKeyView {
    /// 脱敏元数据字段（展平到同一对象）。
    #[serde(flatten)]
    metadata: ApiKeyView,
    /// 明文 Key，仅在本响应出现一次。
    key: String,
}

impl fmt::Debug for CreatedApiKeyView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedApiKeyView")
            .field("metadata", &self.metadata)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// `POST /v1/api-keys` 的请求体：只接受 `name` 与可选 `scopes`。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateApiKeyRequest {
    /// 名称；缺失 / 空白 / 超长返回 400。
    #[serde(default)]
    name: Option<String>,
    /// 请求的 scopes；缺失默认 `["chat:read"]`；空数组或未知值返回 400。
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

fn bad_request(message: &str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

fn forbidden(message: &str) -> Response {
    error_response(StatusCode::FORBIDDEN, ERROR_CODE_FORBIDDEN, message)
}

fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

fn unauthorized() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        ERROR_CODE_UNAUTHORIZED,
        ERROR_MESSAGE_UNAUTHORIZED,
    )
}

/// 403：有效的 API Key 访问了只允许交互式登录会话的路由。
pub(crate) fn session_only_forbidden() -> Response {
    forbidden(ERROR_MESSAGE_SESSION_REQUIRED)
}

/// 取路径中的 Key id；空、带首尾空白或路径解码失败都按不存在处理（404）。
fn path_key_id(path: Result<Path<String>, PathRejection>) -> Option<String> {
    let Ok(Path(id)) = path else {
        return None;
    };
    let trimmed = id.trim();
    (!trimmed.is_empty() && trimmed == id.as_str()).then(|| id.to_owned())
}

/// `GET /v1/api-keys`：列出当前用户（当前租户）的全部 Key（含已吊销），只返回脱敏元数据。
///
/// 只接受交互式会话令牌；有效 API Key 访问返回 403。存储未注入或失败返回 500。
pub(crate) async fn list_api_keys(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.api_key_store() else {
        return internal_error();
    };
    match store.try_list(&user) {
        ApiKeyOutcome::Success(keys) => {
            let views: Vec<ApiKeyView> = keys.iter().map(ApiKeyView::from).collect();
            success_json(StatusCode::OK, views)
        }
        ApiKeyOutcome::Invalid => internal_error(),
        ApiKeyOutcome::Forbidden
        | ApiKeyOutcome::LimitReached
        | ApiKeyOutcome::NotFound
        | ApiKeyOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/api-keys/{id}`：读取当前用户的一把 Key 的脱敏元数据。
///
/// 只接受交互式会话令牌；不存在 / 属于他人 / 跨租户均返回 404。
pub(crate) async fn get_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(id) = path_key_id(path) else {
        return not_found();
    };
    let Some(store) = state.api_key_store() else {
        return internal_error();
    };
    match store.try_get(&user, &id) {
        ApiKeyOutcome::Success(record) => success_json(StatusCode::OK, ApiKeyView::from(&record)),
        ApiKeyOutcome::NotFound => not_found(),
        ApiKeyOutcome::Invalid => not_found(),
        ApiKeyOutcome::Forbidden | ApiKeyOutcome::LimitReached | ApiKeyOutcome::Unavailable => {
            internal_error()
        }
    }
}

/// `POST /v1/api-keys`：创建一把 Key，响应中唯一一次返回明文。
///
/// 只接受交互式会话令牌；先鉴权再解析请求体。名称非法 / scopes 为空或未知 / JSON 非法 400；
/// scopes 超出当前角色权限 403；每用户有效 Key 达到 50 把 400；存储失败 500。
pub(crate) async fn create_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: CreateApiKeyRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(name) = payload.name.as_deref().and_then(normalize_api_key_name) else {
        return bad_request(ERROR_MESSAGE_INVALID_API_KEY_NAME);
    };
    let scopes = match normalize_requested_scopes(payload.scopes) {
        Ok(scopes) => scopes,
        Err(InvalidRequestedScopes) => return bad_request(ERROR_MESSAGE_INVALID_API_KEY_SCOPES),
    };
    if scopes.iter().any(|scope| !rbac::can(&user.role, scope)) {
        return forbidden(ERROR_MESSAGE_API_KEY_SCOPE_FORBIDDEN);
    }
    let Some(store) = state.api_key_store() else {
        return internal_error();
    };
    let generated = generate_api_key();
    let material = NewApiKeyMaterial {
        id: prefixed_id(API_KEY_ID_PREFIX),
        name,
        scopes,
        key_hash: generated.key_hash,
        key_prefix: generated.key_prefix,
        key_suffix: generated.key_suffix,
    };
    match store.try_create(&user, material) {
        ApiKeyOutcome::Success(record) => success_json(
            StatusCode::CREATED,
            CreatedApiKeyView {
                metadata: ApiKeyView::from(&record),
                key: generated.token,
            },
        ),
        ApiKeyOutcome::Invalid => bad_request(ERROR_MESSAGE_INVALID_API_KEY_SCOPES),
        ApiKeyOutcome::Forbidden => forbidden(ERROR_MESSAGE_API_KEY_SCOPE_FORBIDDEN),
        ApiKeyOutcome::LimitReached => bad_request(ERROR_MESSAGE_API_KEY_LIMIT),
        ApiKeyOutcome::NotFound => unauthorized(),
        ApiKeyOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE /v1/api-keys/{id}`：吊销当前用户的一把 Key（软删除，幂等语义为第二次 404）。
///
/// 只接受交互式会话令牌；成功 200 返回吊销后的脱敏元数据，不存在 / 属于他人 / 跨租户 /
/// 已吊销都返回 404（不泄漏 id 是否存在）。
pub(crate) async fn revoke_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(id) = path_key_id(path) else {
        return not_found();
    };
    let Some(store) = state.api_key_store() else {
        return internal_error();
    };
    match store.try_revoke(&user, &id) {
        ApiKeyOutcome::Success(record) => success_json(StatusCode::OK, ApiKeyView::from(&record)),
        ApiKeyOutcome::NotFound => not_found(),
        ApiKeyOutcome::Invalid => not_found(),
        ApiKeyOutcome::Forbidden | ApiKeyOutcome::LimitReached | ApiKeyOutcome::Unavailable => {
            internal_error()
        }
    }
}

/// 已通过 API Key 认证的身份：当前用户 + Key 记录（scopes 为上限，不是直接权限）。
#[derive(Debug, Clone)]
pub(crate) struct ApiKeyPrincipal {
    pub(crate) user: AuthUser,
    pub(crate) key: ApiKeyRecord,
}

/// 判断 API Key 是否同时满足：白名单、Key 自身 scopes、当前角色权限。三重取交集，绝不放大。
pub(crate) fn api_key_allows(principal: &ApiKeyPrincipal, permission: &str) -> bool {
    API_KEY_ALLOWED_PERMISSIONS.contains(&permission)
        && principal.key.has_scope(permission)
        && rbac::can(&principal.user.role, permission)
}

/// 用明文 Key 认证并刷新 `last_used_at`；形状不符、未吊销检查失败、用户不存在或租户不一致
/// 一律返回 `None`（路由按 401 处理）。
pub(crate) fn authenticate_api_key_token(state: &AppState, token: &str) -> Option<ApiKeyPrincipal> {
    if !looks_like_api_key(token) {
        return None;
    }
    let store = state.api_key_store()?;
    let key = store.try_authenticate(&hash_api_key(token))?;
    if key.is_revoked() {
        return None;
    }
    let user = state.auth_store().find_by_id(&key.user_id)?;
    // Key 与用户必须仍属于同一租户；用户被移动租户后旧 Key 立即失效（fail-closed）。
    if user.tenant_id != key.tenant_id {
        return None;
    }
    Some(ApiKeyPrincipal { user, key })
}

/// 判断 Bearer 是否是当前有效（未吊销）的 API Key；不更新 `last_used_at`。
///
/// 仅用于会话专属路由区分「无效凭据（401）」与「有效 Key 但该路由不接受 Key（403）」。
pub(crate) fn is_active_api_key_token(state: &AppState, token: &str) -> bool {
    if !looks_like_api_key(token) {
        return false;
    }
    let Some(store) = state.api_key_store() else {
        return false;
    };
    let Some(key) = store.try_find_active(&hash_api_key(token)) else {
        return false;
    };
    // 与真正的认证路径一致：用户必须仍存在且与 Key 属于同一租户。
    state
        .auth_store()
        .find_by_id(&key.user_id)
        .is_some_and(|user| user.tenant_id == key.tenant_id)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use sha2::{Digest, Sha256};

    use super::*;

    fn hex_sha256(value: &str) -> String {
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn generated_keys_have_high_entropy_prefix_and_matching_sha256() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let generated = generate_api_key();
            assert!(generated.token.starts_with(API_KEY_TOKEN_PREFIX));
            assert_eq!(generated.token.len(), API_KEY_TOKEN_LEN);
            assert!(
                generated.token[API_KEY_TOKEN_PREFIX.len()..]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "random part must be lowercase hex: {}",
                generated.token
            );
            assert_eq!(generated.key_hash.len(), 64);
            assert_eq!(generated.key_hash, hex_sha256(&generated.token));
            assert_ne!(generated.key_hash, generated.token);
            assert_eq!(
                generated.key_prefix,
                generated.token[..API_KEY_DISPLAY_PREFIX_CHARS]
            );
            assert_eq!(
                generated.key_suffix,
                generated.token[generated.token.len() - API_KEY_DISPLAY_SUFFIX_CHARS..]
            );
            assert_ne!(generated.key_hash, generated.key_prefix);
            assert!(!generated.key_hash.contains(&generated.token));
            let debug = format!("{generated:?}");
            assert!(!debug.contains(&generated.token));
            assert!(!debug.contains(&generated.key_hash));
            assert!(debug.contains("<redacted>"));
            assert!(seen.insert(generated.token), "duplicate generated key");
        }
    }

    #[test]
    fn token_shape_check_is_strict() {
        let generated = generate_api_key();
        assert!(looks_like_api_key(&generated.token));
        assert!(!looks_like_api_key("chiron_"));
        assert!(!looks_like_api_key(&format!("{}x", generated.token)));
        assert!(!looks_like_api_key(&generated.token.to_uppercase()));
        assert!(!looks_like_api_key(
            &generated.token.replace("chiron_ak_", "other_")
        ));
    }

    #[test]
    fn names_are_trimmed_bounded_and_multi_byte_safe() {
        assert_eq!(
            normalize_api_key_name("  laptop  ").as_deref(),
            Some("laptop")
        );
        assert_eq!(normalize_api_key_name(""), None);
        assert_eq!(normalize_api_key_name(" \t\n "), None);
        assert_eq!(
            normalize_api_key_name(&"a".repeat(128)),
            Some("a".repeat(128))
        );
        assert_eq!(normalize_api_key_name(&"a".repeat(129)), None);
        assert_eq!(
            normalize_api_key_name(&"中".repeat(128)),
            Some("中".repeat(128)),
            "limit is counted in characters, not bytes"
        );
        assert_eq!(normalize_api_key_name(&"中".repeat(129)), None);
    }

    #[test]
    fn scopes_default_to_read_only_and_only_allow_the_whitelist() {
        assert_eq!(
            normalize_requested_scopes(None).expect("default"),
            vec!["chat:read".to_owned()]
        );
        assert!(normalize_requested_scopes(Some(Vec::new())).is_err());
        for scopes in [
            vec!["admin:read".to_owned()],
            vec!["admin:write".to_owned()],
            vec!["users:manage".to_owned()],
            vec!["tools:execute:admin".to_owned()],
            vec!["chat:read".to_owned(), "unknown".to_owned()],
            vec![String::new()],
        ] {
            assert!(
                normalize_requested_scopes(Some(scopes.clone())).is_err(),
                "must reject {scopes:?}"
            );
        }
        assert_eq!(
            normalize_requested_scopes(Some(vec![
                "chat:write".to_owned(),
                "chat:read".to_owned(),
                "chat:read".to_owned(),
            ]))
            .expect("dedupe and order"),
            vec!["chat:read".to_owned(), "chat:write".to_owned()]
        );
    }

    #[test]
    fn gateway_whitelist_matches_the_store_whitelist() {
        assert_eq!(
            API_KEY_ALLOWED_PERMISSIONS
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect::<Vec<_>>(),
            chiron_store::API_KEY_ALLOWED_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn masked_view_never_contains_hash_or_plaintext() {
        let record = ApiKeyRecord {
            id: "ak_test".to_owned(),
            tenant_id: 1,
            user_id: "usr_test".to_owned(),
            name: "laptop".to_owned(),
            key_prefix: "chiron_ak_012345".to_owned(),
            key_suffix: "cdef".to_owned(),
            scopes: vec!["chat:read".to_owned()],
            created_at: 10,
            last_used_at: None,
            revoked_at: None,
        };
        let view = ApiKeyView::from(&record);
        let json = serde_json::to_string(&view).expect("serialize view");
        assert!(json.contains("\"maskedKey\":\"chiron_ak_012345...cdef\""));
        assert!(json.contains("\"keyPrefix\":\"chiron_ak_012345\""));
        assert!(json.contains("\"keySuffix\":\"cdef\""));
        assert!(!json.contains("key_hash"));
        assert!(!json.contains("keyHash"));
        assert!(!json.contains("token"));
    }
}
