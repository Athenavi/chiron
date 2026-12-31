//! 按认证用户 + 租户隔离的手动记忆（Memory）存储抽象与 HTTP 处理器。
//!
//! 路由：
//! - `GET /v1/memories?limit=&offset=&kind=&scope=&session_id=&q=`：分页 / 过滤 / 关键词检索；
//! - `POST /v1/memories`：手动创建一条记忆；
//! - `GET /v1/memories/{id}`：读取一条记忆；
//! - `PATCH /v1/memories/{id}`：修改 `content` / `kind` / `tags`；
//! - `DELETE /v1/memories/{id}`：删除一条记忆；
//! - `POST /v1/memories/purge`：显式确认后按 kind / scope / session 清理（`confirm: true`）。
//!
//! 自动化（规则抽取 / 候选审核 / 整理 / 导入导出 / 保留）的路由与处理器见
//! [`crate::memory_automation`]；它们通过本文件的 [`MemoryStore`] 扩展方法访问同一个存储。
//!
//! 读取需要 `chat:read`，写入需要 `chat:write`。作用域只来自已认证的
//! [`AuthUser::id`] + [`AuthUser::tenant_id`]，请求没有“指定用户 / 租户”的参数；跨用户 /
//! 跨租户的 id 一律按不存在（404）处理，不泄漏存在性。
//!
//! 本文件保留手动记忆切片；关键词检索由 store 的 SQLite `LIKE` 子串匹配实现（见
//! `chiron_store::memory`）。自动化仅限确定性规则抽取（不是 LLM 语义抽取）与内容 hash 分组，
//! 没有 embedding / 向量检索。
//! 存储未注入（默认内存状态）时所有路由返回 500；存储故障同样 500，不伪装成空列表。

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chiron_store::{
    MemoryCandidateAcceptance, MemoryCandidatePage, MemoryCandidateQuery, MemoryCandidateRecord,
    MemoryConsolidationRequest, MemoryConsolidationResult, MemoryExport, MemoryExtractionRequest,
    MemoryExtractionResult, MemoryImportRequest, MemoryImportResult, MemoryRetentionRequest,
    MemoryRetentionResult, MemorySourceRecord,
};
pub use chiron_store::{
    MemoryKind, MemoryLevel, MemoryOwner, MemoryPage, MemoryPurge, MemoryQuery, MemoryRecord,
    MemoryUpdate, NewMemory,
};
use chiron_store::{SqliteStore, StoreError, StoreResult};
use serde::Deserialize;
use serde::Serialize;

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_MESSAGE_INTERNAL, ERROR_MESSAGE_INVALID_PAGINATION,
    ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_NOT_FOUND, ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{require_permission, success_json};

pub use chiron_store::{
    MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT, MEMORY_MAX_PER_OWNER, MEMORY_MAX_TAGS,
    MEMORY_PAGE_MAX_LIMIT, MEMORY_SEARCH_MAX_CHARS, MEMORY_TAG_MAX_CHARS,
};

/// 400：记忆列表 / 清理的过滤参数非法。
const ERROR_MESSAGE_INVALID_MEMORY_FILTER: &str = "memory query parameters are invalid";

/// 400：记忆请求体字段缺失、为空或超限。
const ERROR_MESSAGE_INVALID_MEMORY: &str = "memory payload is invalid";

/// 写入结果：把非法输入（400）、未命中（404）与存储故障（500）分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryOutcome<T> {
    /// 成功。
    Ok(T),
    /// 调用方输入非法（`StoreError::InvalidInput`）或数量 / 大小超限；路由返回 400。
    Invalid,
    /// 记录不存在或属于其他用户 / 租户；路由返回 404。
    NotFound,
    /// 存储未注入或故障；路由返回 500。
    Unavailable,
}

/// 读取与维护当前认证用户 + 租户的手动记忆。
///
/// 实现必须线程安全（由 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
pub trait MemoryStore: Send + Sync {
    /// 分页 / 过滤 / 关键词检索；`None` 表示存储不可用（路由返回 500）。
    fn try_list(&self, user: &AuthUser, query: &MemoryQuery) -> Option<MemoryPage>;

    /// 按 id 读取一条当前用户 / 租户的记忆。
    fn try_get(&self, user: &AuthUser, id: &str) -> MemoryOutcome<MemoryRecord>;

    /// 创建一条手动记忆。
    fn try_create(&self, user: &AuthUser, new: NewMemory) -> MemoryOutcome<MemoryRecord>;

    /// 修改一条当前用户 / 租户的记忆（`content` / `kind` / `tags`）。
    fn try_update(
        &self,
        user: &AuthUser,
        id: &str,
        update: MemoryUpdate,
    ) -> MemoryOutcome<MemoryRecord>;

    /// 删除一条当前用户 / 租户的记忆。
    fn try_delete(&self, user: &AuthUser, id: &str) -> MemoryOutcome<()>;

    /// 清理当前用户 / 租户的记忆并返回真实删除行数。
    fn try_purge(&self, user: &AuthUser, purge: &MemoryPurge) -> MemoryOutcome<u64>;

    /// 规则抽取候选（不写入记忆；由用户 accept / reject）。
    fn try_extract(
        &self,
        user: &AuthUser,
        request: MemoryExtractionRequest,
    ) -> MemoryOutcome<MemoryExtractionResult>;

    /// 分页列出候选；`None` 表示存储故障。
    fn try_list_candidates(
        &self,
        user: &AuthUser,
        query: &MemoryCandidateQuery,
    ) -> Option<MemoryCandidatePage>;

    /// 接受候选，真实写入记忆并挂接来源。
    fn try_accept_candidate(
        &self,
        user: &AuthUser,
        id: &str,
    ) -> MemoryOutcome<MemoryCandidateAcceptance>;

    /// 拒绝候选（不写入记忆）。
    fn try_reject_candidate(
        &self,
        user: &AuthUser,
        id: &str,
        reason: Option<&str>,
    ) -> MemoryOutcome<MemoryCandidateRecord>;

    /// 合并重复记忆并标记 superseded。
    fn try_consolidate(
        &self,
        user: &AuthUser,
        request: MemoryConsolidationRequest,
    ) -> MemoryOutcome<MemoryConsolidationResult>;

    /// 导出活跃记忆的一页。
    fn try_export(&self, user: &AuthUser, query: &MemoryQuery) -> MemoryOutcome<MemoryExport>;

    /// 原子导入一批记忆。
    fn try_import(
        &self,
        user: &AuthUser,
        request: MemoryImportRequest,
    ) -> MemoryOutcome<MemoryImportResult>;

    /// 保留策略（清扫过期候选 + 按条件清理记忆）。
    fn try_retention(
        &self,
        user: &AuthUser,
        request: MemoryRetentionRequest,
    ) -> MemoryOutcome<MemoryRetentionResult>;

    /// 读取一条活跃记忆的来源快照。
    fn try_sources(&self, user: &AuthUser, id: &str) -> MemoryOutcome<Vec<MemorySourceRecord>>;
}

/// 使用 [`SqliteStore`] 的记忆存储。
#[derive(Clone)]
pub struct SqliteMemoryStore {
    store: Arc<SqliteStore>,
}

impl std::fmt::Debug for SqliteMemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteMemoryStore").finish_non_exhaustive()
    }
}

impl SqliteMemoryStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

/// 把已认证用户映射为记忆归属；空白用户 id / 非正租户由存储层拒绝。
fn memory_owner(user: &AuthUser) -> MemoryOwner {
    MemoryOwner::new(&user.id, user.tenant_id)
}

/// 存储错误 → 网关结果分类；内部细节只记录日志，不进入响应。
fn classify<T>(result: StoreResult<T>, operation: &'static str) -> MemoryOutcome<T> {
    match result {
        Ok(value) => MemoryOutcome::Ok(value),
        Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
        Err(StoreError::NotFound { .. }) => MemoryOutcome::NotFound,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite memory store: operation failed");
            MemoryOutcome::Unavailable
        }
    }
}

impl MemoryStore for SqliteMemoryStore {
    fn try_list(&self, user: &AuthUser, query: &MemoryQuery) -> Option<MemoryPage> {
        match self.store.list_memories(&memory_owner(user), query) {
            Ok(page) => Some(page),
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: list failed");
                None
            }
        }
    }

    fn try_get(&self, user: &AuthUser, id: &str) -> MemoryOutcome<MemoryRecord> {
        match self.store.get_memory(&memory_owner(user), id) {
            Ok(Some(record)) => MemoryOutcome::Ok(record),
            Ok(None) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: get failed");
                MemoryOutcome::Unavailable
            }
        }
    }

    fn try_create(&self, user: &AuthUser, new: NewMemory) -> MemoryOutcome<MemoryRecord> {
        classify(self.store.create_memory(&memory_owner(user), new), "create")
    }

    fn try_update(
        &self,
        user: &AuthUser,
        id: &str,
        update: MemoryUpdate,
    ) -> MemoryOutcome<MemoryRecord> {
        match self.store.update_memory(&memory_owner(user), id, update) {
            Ok(Some(record)) => MemoryOutcome::Ok(record),
            Ok(None) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: update failed");
                MemoryOutcome::Unavailable
            }
        }
    }

    fn try_delete(&self, user: &AuthUser, id: &str) -> MemoryOutcome<()> {
        match self.store.delete_memory(&memory_owner(user), id) {
            Ok(true) => MemoryOutcome::Ok(()),
            Ok(false) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: delete failed");
                MemoryOutcome::Unavailable
            }
        }
    }

    fn try_purge(&self, user: &AuthUser, purge: &MemoryPurge) -> MemoryOutcome<u64> {
        classify(
            self.store.purge_memories(&memory_owner(user), purge),
            "purge",
        )
    }

    fn try_extract(
        &self,
        user: &AuthUser,
        request: MemoryExtractionRequest,
    ) -> MemoryOutcome<MemoryExtractionResult> {
        classify(
            self.store
                .extract_memory_candidates(&memory_owner(user), &request),
            "extract",
        )
    }

    fn try_list_candidates(
        &self,
        user: &AuthUser,
        query: &MemoryCandidateQuery,
    ) -> Option<MemoryCandidatePage> {
        match self
            .store
            .list_memory_candidates(&memory_owner(user), query)
        {
            Ok(page) => Some(page),
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: list candidates failed");
                None
            }
        }
    }

    fn try_accept_candidate(
        &self,
        user: &AuthUser,
        id: &str,
    ) -> MemoryOutcome<MemoryCandidateAcceptance> {
        match self.store.accept_memory_candidate(&memory_owner(user), id) {
            Ok(Some(acceptance)) => MemoryOutcome::Ok(acceptance),
            Ok(None) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: accept candidate failed");
                MemoryOutcome::Unavailable
            }
        }
    }

    fn try_reject_candidate(
        &self,
        user: &AuthUser,
        id: &str,
        reason: Option<&str>,
    ) -> MemoryOutcome<MemoryCandidateRecord> {
        match self
            .store
            .reject_memory_candidate(&memory_owner(user), id, reason)
        {
            Ok(Some(record)) => MemoryOutcome::Ok(record),
            Ok(None) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: reject candidate failed");
                MemoryOutcome::Unavailable
            }
        }
    }

    fn try_consolidate(
        &self,
        user: &AuthUser,
        request: MemoryConsolidationRequest,
    ) -> MemoryOutcome<MemoryConsolidationResult> {
        classify(
            self.store
                .consolidate_memories(&memory_owner(user), &request),
            "consolidate",
        )
    }

    fn try_export(&self, user: &AuthUser, query: &MemoryQuery) -> MemoryOutcome<MemoryExport> {
        classify(
            self.store.export_memories(&memory_owner(user), query),
            "export",
        )
    }

    fn try_import(
        &self,
        user: &AuthUser,
        request: MemoryImportRequest,
    ) -> MemoryOutcome<MemoryImportResult> {
        classify(
            self.store.import_memories(&memory_owner(user), &request),
            "import",
        )
    }

    fn try_retention(
        &self,
        user: &AuthUser,
        request: MemoryRetentionRequest,
    ) -> MemoryOutcome<MemoryRetentionResult> {
        classify(
            self.store.retention_memories(&memory_owner(user), &request),
            "retention",
        )
    }

    fn try_sources(&self, user: &AuthUser, id: &str) -> MemoryOutcome<Vec<MemorySourceRecord>> {
        match self.store.list_memory_sources(&memory_owner(user), id) {
            Ok(Some(sources)) => MemoryOutcome::Ok(sources),
            Ok(None) => MemoryOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => MemoryOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, "sqlite memory store: sources failed");
                MemoryOutcome::Unavailable
            }
        }
    }
}

/// 400：记忆请求体非法。
pub(crate) fn invalid_memory() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MEMORY,
    )
}

/// 400：记忆过滤参数非法。
pub(crate) fn invalid_memory_filter() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MEMORY_FILTER,
    )
}

/// 400：分页参数非法（沿用网关既有分页错误文案）。
pub(crate) fn bad_pagination() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_PAGINATION,
    )
}

/// 404：记忆不存在或不属于当前用户 / 租户（不泄漏存在性）。
pub(crate) fn memory_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// 500：存储未注入或故障；不携带内部细节。
pub(crate) fn internal_error() -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        ERROR_CODE_INTERNAL,
        ERROR_MESSAGE_INTERNAL,
    )
}

/// 读取并解析 JSON 请求体：空白体视为 `null`，非法 JSON 400，超限 413。
pub(crate) async fn read_json_body(
    request: axum::extract::Request,
    max_body_bytes: usize,
) -> Result<serde_json::Value, Response> {
    let bytes = to_bytes(request.into_body(), max_body_bytes)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ERROR_CODE_PAYLOAD_TOO_LARGE,
                ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
            )
        })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_BAD_REQUEST,
            ERROR_MESSAGE_INVALID_REQUEST_BODY,
        )
    })
}

/// 解析列表查询参数：`limit` / `offset` / `kind` / `scope` / `session_id` / `q`。
fn parse_memory_query(params: &HashMap<String, String>) -> Result<MemoryQuery, Response> {
    let limit = match params.get("limit") {
        None => MEMORY_DEFAULT_PAGE_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MEMORY_PAGE_MAX_LIMIT).contains(&value) => value,
            _ => return Err(bad_pagination()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) => value,
            Err(_) => return Err(bad_pagination()),
        },
    };
    let kind = match params.get("kind") {
        None => None,
        Some(raw) => match raw.trim() {
            "fact" => Some(MemoryKind::Fact),
            "preference" => Some(MemoryKind::Preference),
            "summary" => Some(MemoryKind::Summary),
            "note" => Some(MemoryKind::Note),
            _ => return Err(invalid_memory_filter()),
        },
    };
    let scope = match params.get("scope") {
        None => None,
        Some(raw) => match raw.trim() {
            "user" => Some(MemoryLevel::User),
            "session" => Some(MemoryLevel::Session),
            _ => return Err(invalid_memory_filter()),
        },
    };
    let session_id = match params.get("session_id") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 200 {
                return Err(invalid_memory_filter());
            }
            if scope == Some(MemoryLevel::User) {
                return Err(invalid_memory_filter());
            }
            Some(trimmed.to_owned())
        }
    };
    let search = match params.get("q") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MEMORY_SEARCH_MAX_CHARS {
                return Err(invalid_memory_filter());
            } else {
                Some(trimmed.to_owned())
            }
        }
    };
    Ok(MemoryQuery {
        kind,
        scope,
        session_id,
        search,
        limit,
        offset,
    })
}

/// `POST /v1/memories` 请求体；`source` 不在可接受字段内（恒为手动）。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CreateMemoryRequest {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    kind: Option<MemoryKind>,
    #[serde(default)]
    scope: Option<MemoryLevel>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

/// `PATCH /v1/memories/{id}` 请求体；字段缺省保持原值，`scope` / `session_id` 不可修改。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpdateMemoryRequest {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    kind: Option<MemoryKind>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

/// `POST /v1/memories/purge` 请求体；必须显式给出 `confirm: true`。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PurgeMemoriesRequest {
    #[serde(default)]
    confirm: Option<bool>,
    #[serde(default)]
    kind: Option<MemoryKind>,
    #[serde(default)]
    scope: Option<MemoryLevel>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default, alias = "older_than")]
    older_than: Option<i64>,
}

/// 清理响应：真实删除行数。
#[derive(Debug, Serialize)]
struct PurgeResult {
    deleted: u64,
}

/// `GET /v1/memories`：分页列出当前用户 + 租户的记忆，支持 kind / scope / session 过滤与
/// 关键词检索（`q`，多词 AND，子串匹配，不是语义检索）。
pub(crate) async fn list_memories(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let query = match parse_memory_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_list(&user, &query) {
        Some(page) => success_json(StatusCode::OK, page),
        None => internal_error(),
    }
}

/// `POST /v1/memories`：创建一条手动记忆（`content` 与 `kind` 必填，`scope` 缺省为 `user`）。
pub(crate) async fn create_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: CreateMemoryRequest = match parse_required_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let (Some(content), Some(kind)) = (payload.content, payload.kind) else {
        return invalid_memory();
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let new = NewMemory {
        content,
        kind,
        scope: payload.scope.unwrap_or(MemoryLevel::User),
        session_id: payload.session_id,
        tags: payload.tags.unwrap_or_default(),
    };
    match store.try_create(&user, new) {
        MemoryOutcome::Ok(record) => success_json(StatusCode::CREATED, record),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound | MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/memories/{id}`：读取当前用户 + 租户的一条记忆。
pub(crate) async fn read_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if id.trim().is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_get(&user, &id) {
        MemoryOutcome::Ok(record) => success_json(StatusCode::OK, record),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `PATCH /v1/memories/{id}`：修改 `content` / `kind` / `tags`（至少给出一个字段）。
pub(crate) async fn update_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: UpdateMemoryRequest = match parse_required_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let update = MemoryUpdate {
        content: payload.content,
        kind: payload.kind,
        tags: payload.tags,
    };
    if update.is_empty() {
        return invalid_memory();
    }
    if id.trim().is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_update(&user, &id, update) {
        MemoryOutcome::Ok(record) => success_json(StatusCode::OK, record),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE /v1/memories/{id}`：删除一条记忆；204 或 404。
pub(crate) async fn delete_memory(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if id.trim().is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_delete(&user, &id) {
        MemoryOutcome::Ok(()) => StatusCode::NO_CONTENT.into_response(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/memories/purge`：显式 `confirm: true` 后按过滤条件清理，返回真实删除行数。
pub(crate) async fn purge_memories(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: PurgeMemoriesRequest = match parse_required_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.confirm != Some(true) {
        return invalid_memory();
    }
    let session_id = payload.session_id.map(|raw| raw.trim().to_owned());
    if let Some(session_id) = &session_id
        && (session_id.is_empty() || session_id.chars().count() > 200)
    {
        return invalid_memory_filter();
    }
    if session_id.is_some() && payload.scope == Some(MemoryLevel::User) {
        return invalid_memory_filter();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let purge = MemoryPurge {
        kind: payload.kind,
        scope: payload.scope,
        session_id,
        older_than: payload.older_than,
    };
    match store.try_purge(&user, &purge) {
        MemoryOutcome::Ok(deleted) => success_json(StatusCode::OK, PurgeResult { deleted }),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound | MemoryOutcome::Unavailable => internal_error(),
    }
}

/// 记忆请求体必须是非空 JSON 对象；`null` / 空体 / 非对象 / 未知字段均为 400。
pub(crate) fn parse_required_memory_body<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Result<T, Response> {
    if value.is_null() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_BAD_REQUEST,
            ERROR_MESSAGE_INVALID_REQUEST_BODY,
        ));
    }
    serde_json::from_value(value).map_err(|_| invalid_memory())
}
