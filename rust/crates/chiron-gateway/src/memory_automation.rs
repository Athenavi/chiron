//! Memory 自动化的 HTTP 处理器（规则抽取 / 候选审核 / 整理 / 导出导入 / 保留 / 来源追踪）。
//!
//! 路由（全部位于 `/v1/memories` 之下）：
//! - `POST /v1/memories/extract`：从最近用户消息按确定性规则抽取候选（`sessionId` 可选、
//!   `dryRun` 可选、`limit` 可选、`scope` 可选）；
//! - `GET /v1/memories/candidates?status=&session_id=&limit=&offset=`：分页列出候选；
//! - `POST /v1/memories/candidates/{id}/accept`：接受候选 → 真实写入记忆并挂接来源；
//! - `POST /v1/memories/candidates/{id}/reject`：拒绝候选（可带 `reason`）；
//! - `POST /v1/memories/consolidate`：按作用域 / 标签 / 规范化内容 hash 合并重复记忆；
//! - `GET /v1/memories/export?limit=&offset=&kind=&scope=&session_id=&q=`：真实 JSON 导出；
//! - `POST /v1/memories/import`：原子导入（校验 / 去重 / 上限）；
//! - `POST /v1/memories/retention` 与 `DELETE /v1/memories`：显式确认的保留清理；
//! - `GET /v1/memories/{id}/sources`：读取一条记忆的来源快照。
//!
//! 读取（候选 / 导出 / 来源）需要 `chat:read`，其余写入动作需要 `chat:write`。作用域只来自
//! 已认证的 [`crate::auth::AuthUser::id`] + [`crate::auth::AuthUser::tenant_id`]，请求没有“指定用户 / 租户”的参数；
//! 跨用户 / 跨租户的 id（记忆、候选、会话）一律按不存在处理（404）。存储未注入或故障返回
//! 500；错误响应不包含记忆内容或底层错误文本。
//!
//! 抽取是确定性规则（`deterministic-rules-v1`），不调用 LLM / Provider、不做 embedding；
//! 导入与抽取后的候选都需要显式接受才会成为记忆。

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chiron_store::{
    MEMORY_CANDIDATE_PAGE_DEFAULT_LIMIT, MEMORY_CANDIDATE_PAGE_MAX_LIMIT,
    MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS, MEMORY_EXPORT_DEFAULT_LIMIT, MEMORY_EXPORT_MAX_LIMIT,
    MEMORY_EXTRACT_MAX_MESSAGES, MEMORY_IMPORT_MAX_ITEMS, MEMORY_SEARCH_MAX_CHARS,
    MEMORY_SESSION_ID_MAX_CHARS, MemoryCandidateQuery, MemoryImportItem, MemoryImportRequest,
    MemoryKind, MemoryLevel, MemoryQuery, MemoryRetentionRequest, MemorySourceRecord,
};
use serde::Deserialize;
use serde::Serialize;

use crate::AppState;
use crate::memory::{
    MemoryOutcome, bad_pagination, internal_error, invalid_memory, invalid_memory_filter,
    memory_not_found, parse_required_memory_body, read_json_body,
};
use crate::rbac;
use crate::router::{require_permission, success_json};

/// 抽取接口路径。
pub const MEMORIES_EXTRACT_PATH: &str = "/v1/memories/extract";
/// 候选列表路径。
pub const MEMORIES_CANDIDATES_PATH: &str = "/v1/memories/candidates";
/// 接受候选路径。
pub const MEMORY_CANDIDATE_ACCEPT_PATH: &str = "/v1/memories/candidates/{id}/accept";
/// 拒绝候选路径。
pub const MEMORY_CANDIDATE_REJECT_PATH: &str = "/v1/memories/candidates/{id}/reject";
/// 整理路径。
pub const MEMORIES_CONSOLIDATE_PATH: &str = "/v1/memories/consolidate";
/// 导出路径。
pub const MEMORIES_EXPORT_PATH: &str = "/v1/memories/export";
/// 导入路径。
pub const MEMORIES_IMPORT_PATH: &str = "/v1/memories/import";
/// 保留策略路径。
pub const MEMORIES_RETENTION_PATH: &str = "/v1/memories/retention";
/// 记忆来源路径。
pub const MEMORY_SOURCES_PATH: &str = "/v1/memories/{id}/sources";

/// `POST /v1/memories/extract` 请求体；空体 / `null` 等价于 `{}`。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ExtractMemoriesRequest {
    #[serde(default, alias = "session_id")]
    session_id: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default, alias = "dry_run")]
    dry_run: bool,
    #[serde(default)]
    scope: Option<MemoryLevel>,
}

/// `POST /v1/memories/candidates/{id}/reject` 请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RejectCandidateRequest {
    #[serde(default)]
    reason: Option<String>,
}

/// `POST /v1/memories/consolidate` 请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConsolidateMemoriesRequest {
    #[serde(default)]
    scope: Option<MemoryLevel>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default, alias = "dry_run")]
    dry_run: bool,
}

/// 导入请求中的一条记忆。
///
/// 除可写字段外，还接受本网关导出的 `id` / `source` / `createdAt` / `updatedAt`：
/// 这些字段被忽略（导入总是生成新 id、`source = import`、使用服务端时间），
/// 使 `GET /v1/memories/export` 的 `items` 可以原样作为 `POST /v1/memories/import` 的
/// `items` 回导（导入到当前认证用户 / 租户）。
#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ImportMemoryItemRequest {
    content: String,
    #[serde(default)]
    kind: Option<MemoryKind>,
    #[serde(default)]
    scope: Option<MemoryLevel>,
    #[serde(default, alias = "session_id")]
    session_id: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
}

/// `POST /v1/memories/import` 请求体。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ImportMemoriesRequest {
    #[serde(default)]
    items: Option<Vec<ImportMemoryItemRequest>>,
    #[serde(default, alias = "dry_run")]
    dry_run: bool,
}

/// `POST /v1/memories/retention` 请求体；必须显式给出 `confirm: true`。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RetentionMemoriesRequest {
    #[serde(default)]
    confirm: Option<bool>,
    #[serde(default, alias = "older_than")]
    older_than: Option<i64>,
    #[serde(default)]
    scope: Option<MemoryLevel>,
    #[serde(default)]
    kind: Option<MemoryKind>,
    #[serde(default, alias = "session_id")]
    session_id: Option<String>,
    #[serde(default, alias = "dry_run")]
    dry_run: bool,
}

/// 记忆来源响应。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemorySourcesView {
    memory_id: String,
    total: u64,
    items: Vec<MemorySourceRecord>,
}

/// 解析可省略请求体：`null`（含空体）→ 默认值；必须是非空 JSON 对象，未知字段 400。
fn parse_optional_memory_body<T>(value: serde_json::Value) -> Result<T, Response>
where
    T: serde::de::DeserializeOwned + Default,
{
    if value.is_null() {
        return Ok(T::default());
    }
    if !value.is_object() {
        return Err(invalid_memory());
    }
    serde_json::from_value(value).map_err(|_| invalid_memory())
}

/// 校验可选的会话 id：trim 后非空且不超过上限。
fn normalize_session_id(raw: Option<String>) -> Result<Option<String>, Response> {
    match raw {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > MEMORY_SESSION_ID_MAX_CHARS {
                Err(invalid_memory_filter())
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

/// 解析候选列表查询参数 `status` / `session_id` / `limit` / `offset`。
fn parse_candidate_query(
    params: &HashMap<String, String>,
) -> Result<MemoryCandidateQuery, Response> {
    let limit = match params.get("limit") {
        None => MEMORY_CANDIDATE_PAGE_DEFAULT_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MEMORY_CANDIDATE_PAGE_MAX_LIMIT).contains(&value) => value,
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
    let status = match params.get("status") {
        None => None,
        Some(raw) => match raw.trim() {
            "pending" | "accepted" | "rejected" => Some(raw.trim().to_owned()),
            _ => return Err(invalid_memory_filter()),
        },
    };
    let session_id = normalize_session_id(params.get("session_id").cloned())?;
    Ok(MemoryCandidateQuery {
        status,
        session_id,
        limit,
        offset,
    })
}

/// 解析导出查询参数：与列表相同的 kind / scope / session_id / q 过滤，但分页上限为导出上限。
fn parse_export_query(params: &HashMap<String, String>) -> Result<MemoryQuery, Response> {
    let limit = match params.get("limit") {
        None => MEMORY_EXPORT_DEFAULT_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MEMORY_EXPORT_MAX_LIMIT).contains(&value) => value,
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
    let session_id = normalize_session_id(params.get("session_id").cloned())?;
    if session_id.is_some() && scope == Some(MemoryLevel::User) {
        return Err(invalid_memory_filter());
    }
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

/// `POST /v1/memories/extract`：规则抽取候选；默认写入 pending 候选，`dryRun` 只预览。
pub(crate) async fn extract_memories(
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
    let payload: ExtractMemoriesRequest = match parse_optional_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let session_id = match normalize_session_id(payload.session_id) {
        Ok(session_id) => session_id,
        Err(response) => return response,
    };
    if let Some(limit) = payload.limit
        && !(1..=MEMORY_EXTRACT_MAX_MESSAGES).contains(&limit)
    {
        return invalid_memory_filter();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let request = chiron_store::MemoryExtractionRequest {
        session_id,
        limit: payload.limit,
        dry_run: payload.dry_run,
        scope: payload.scope,
    };
    match store.try_extract(&user, request) {
        MemoryOutcome::Ok(result) => success_json(StatusCode::OK, result),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/memories/candidates`：分页列出当前用户 + 租户的候选。
pub(crate) async fn list_memory_candidates(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let query = match parse_candidate_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_list_candidates(&user, &query) {
        Some(page) => success_json(StatusCode::OK, page),
        None => internal_error(),
    }
}

/// `POST /v1/memories/candidates/{id}/accept`：接受候选并真实写入记忆。
pub(crate) async fn accept_memory_candidate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let id = id.trim();
    if id.is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_accept_candidate(&user, id) {
        MemoryOutcome::Ok(acceptance) => success_json(StatusCode::OK, acceptance),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/memories/candidates/{id}/reject`：拒绝候选（不写入记忆）。
pub(crate) async fn reject_memory_candidate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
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
    let payload: RejectCandidateRequest = match parse_optional_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let reason = match payload.reason {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS {
                return invalid_memory();
            } else {
                Some(trimmed.to_owned())
            }
        }
    };
    let id = id.trim();
    if id.is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_reject_candidate(&user, id, reason.as_deref()) {
        MemoryOutcome::Ok(record) => success_json(StatusCode::OK, record),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/memories/consolidate`：按作用域 / 标签 / 规范化内容 hash 合并重复记忆。
pub(crate) async fn consolidate_memories(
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
    let payload: ConsolidateMemoriesRequest = match parse_optional_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let request = chiron_store::MemoryConsolidationRequest {
        scope: payload.scope,
        tags: payload.tags.unwrap_or_default(),
        dry_run: payload.dry_run,
    };
    match store.try_consolidate(&user, request) {
        MemoryOutcome::Ok(result) => success_json(StatusCode::OK, result),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/memories/export`：导出当前用户 + 租户的活跃记忆（真实 JSON，分页）。
pub(crate) async fn export_memories(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let query = match parse_export_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_export(&user, &query) {
        MemoryOutcome::Ok(export) => success_json(StatusCode::OK, export),
        MemoryOutcome::Invalid => invalid_memory_filter(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/memories/import`：整批原子导入（校验 / 去重 / 上限）；`items` 必填。
pub(crate) async fn import_memories(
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
    let payload: ImportMemoriesRequest = match parse_required_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(items) = payload.items else {
        return invalid_memory();
    };
    if items.len() > MEMORY_IMPORT_MAX_ITEMS {
        return invalid_memory();
    }
    let mut converted = Vec::with_capacity(items.len());
    for item in items {
        let session_id = match item.session_id {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.chars().count() > MEMORY_SESSION_ID_MAX_CHARS {
                    return invalid_memory();
                }
                Some(trimmed.to_owned())
            }
        };
        converted.push(MemoryImportItem {
            content: item.content,
            kind: item.kind,
            scope: item.scope,
            session_id,
            tags: item.tags.unwrap_or_default(),
        });
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let request = MemoryImportRequest {
        items: converted,
        dry_run: payload.dry_run,
    };
    match store.try_import(&user, request) {
        MemoryOutcome::Ok(result) => success_json(StatusCode::OK, result),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/memories/retention`：显式 `confirm: true` 后执行保留清理（可 `dryRun` 预览）。
pub(crate) async fn retention_memories(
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
    let payload: RetentionMemoriesRequest = match parse_required_memory_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.confirm != Some(true) {
        return invalid_memory();
    }
    let session_id = match normalize_session_id(payload.session_id) {
        Ok(session_id) => session_id,
        Err(response) => return response,
    };
    if let Some(cutoff) = payload.older_than
        && cutoff <= 0
    {
        return invalid_memory_filter();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let request = MemoryRetentionRequest {
        older_than: payload.older_than,
        scope: payload.scope,
        kind: payload.kind,
        session_id,
        dry_run: payload.dry_run,
    };
    match store.try_retention(&user, request) {
        MemoryOutcome::Ok(result) => success_json(StatusCode::OK, result),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE /v1/memories?confirm=true&scope=&older_than=&kind=&session_id=&dry_run=`：
/// 带显式确认的保留清理（与 `POST /v1/memories/retention` 共用实现）。
pub(crate) async fn delete_memories(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if params.get("confirm").map(String::as_str) != Some("true") {
        return invalid_memory();
    }
    let kind = match params.get("kind") {
        None => None,
        Some(raw) => match raw.trim() {
            "fact" => Some(MemoryKind::Fact),
            "preference" => Some(MemoryKind::Preference),
            "summary" => Some(MemoryKind::Summary),
            "note" => Some(MemoryKind::Note),
            _ => return invalid_memory_filter(),
        },
    };
    let scope = match params.get("scope") {
        None => None,
        Some(raw) => match raw.trim() {
            "user" => Some(MemoryLevel::User),
            "session" => Some(MemoryLevel::Session),
            _ => return invalid_memory_filter(),
        },
    };
    let session_id = match normalize_session_id(params.get("session_id").cloned()) {
        Ok(session_id) => session_id,
        Err(response) => return response,
    };
    if session_id.is_some() && scope == Some(MemoryLevel::User) {
        return invalid_memory_filter();
    }
    let older_than = match params.get("older_than").or_else(|| params.get("olderThan")) {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value > 0 => Some(value),
            _ => return invalid_memory_filter(),
        },
    };
    let dry_run = match params
        .get("dry_run")
        .or_else(|| params.get("dryRun"))
        .map(String::as_str)
    {
        None => false,
        Some("true") => true,
        Some("false") => false,
        Some(_) => return invalid_memory_filter(),
    };
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    let request = MemoryRetentionRequest {
        older_than,
        scope,
        kind,
        session_id,
        dry_run,
    };
    match store.try_retention(&user, request) {
        MemoryOutcome::Ok(result) => success_json(StatusCode::OK, result),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}

/// `GET /v1/memories/{id}/sources`：读取当前用户 + 租户一条活跃记忆的来源快照。
pub(crate) async fn read_memory_sources(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let id = id.trim();
    if id.is_empty() {
        return memory_not_found();
    }
    let Some(store) = state.memory_store() else {
        return internal_error();
    };
    match store.try_sources(&user, id) {
        MemoryOutcome::Ok(items) => success_json(
            StatusCode::OK,
            MemorySourcesView {
                memory_id: id.to_owned(),
                total: items.len() as u64,
                items,
            },
        ),
        MemoryOutcome::Invalid => invalid_memory(),
        MemoryOutcome::NotFound => memory_not_found(),
        MemoryOutcome::Unavailable => internal_error(),
    }
}
