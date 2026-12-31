//! 按认证用户 + 租户隔离的知识库 HTTP API。
//!
//! 当前切片只提供：知识库 CRUD、纯文本 / Markdown 文档 CRUD、分页与**真实关键词检索**
//! （按空白拆词，每个词都必须出现在标题或正文；SQLite `LIKE`，ASCII 大小写不敏感）。
//! 真实分块摄取、摄取任务与 chunk 级检索（`keyword` LIKE / `chunk` FTS5 或 LIKE 回退 /
//! `hybrid` 倒数排名融合）由 [`crate::knowledge_ingest`] 提供，trait 方法也定义在本模块。
//! 没有附件上传、PDF / Office 解析、crawler、embedding、向量检索、语义搜索、引用生成、
//! 分享 / 协作或 LLM 抽取；客户端不能通过任何字段开启这些未实现能力，PDF / Office 上传
//! 由摄取接口明确拒绝为 415 `unsupported_media_type`。
//!
//! 权限沿用既有 `rbac`：读取（列表、详情、检索）要求 `chat:read`，写入（创建、重命名、
//! 更新、删除）要求 `chat:write`。`owner` / `admin` / `member` 拥有读写，`readonly` 只有读，
//! 未知角色没有权限（fail-closed）。
//!
//! 作用域只来自已认证的 [`AuthUser::id`] + [`AuthUser::tenant_id`]：请求没有“指定用户 /
//! 租户”的参数，跨用户 / 跨租户的 id 一律 404（不泄漏存在性）。存储未注入、不可用或数据
//! 损坏统一返回 500（fail-closed），不回退为空列表或伪造成功。
//!
//! 路由（挂载在 `config.knowledge_path`，默认 `/v1/knowledge`）：
//! - `GET|POST {path}/bases`：分页列出（可选 `q` 过滤）/ 创建知识库；
//! - `GET|PATCH|DELETE {path}/bases/{kb_id}`：读取 / 重命名 / 删除知识库（删除级联文档）；
//! - `GET|POST {path}/bases/{kb_id}/documents`：分页列出（可选 `q` 过滤）/ 创建文档；
//! - `GET|PATCH|DELETE {path}/bases/{kb_id}/documents/{doc_id}`：读取 / 局部更新 / 删除文档；
//! - `GET {path}/search?q=&kb_id=&limit=&offset=`：真实关键词检索，返回摘要 + 来源片段。
//! - `POST|GET {path}/search` 带 `mode=keyword|chunk|hybrid`（GET）或 JSON body（POST）时
//!   返回 chunk 级检索结果（见 [`crate::knowledge_ingest`]）；
//! - `POST {path}/documents/{doc_id}/ingest`、`GET .../ingest`、`GET .../chunks`、
//!   `GET {path}/ingest-jobs/{job_id}`：真实分块摄取与任务 / chunk 查询。
//!
//! 所有错误响应只包含固定错误码与文案（见 [`crate::config`]），不携带底层错误细节。
//! 分页规则：`limit` 默认 20、必须在 `1..=100` 内，`offset` 为非负整数；非法值 400。
//! 请求体只接受列出的字段（`deny_unknown_fields`），未知字段 400。

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde::Deserialize;

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_NOT_FOUND, ERROR_MESSAGE_INVALID_KNOWLEDGE_BASE,
    ERROR_MESSAGE_INVALID_KNOWLEDGE_DOCUMENT, ERROR_MESSAGE_INVALID_KNOWLEDGE_QUERY,
    ERROR_MESSAGE_NOT_FOUND,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission, success_json,
};
use chiron_store::{KNOWLEDGE_DEFAULT_PAGE_LIMIT, KNOWLEDGE_PAGE_MAX_LIMIT};

pub use chiron_store::{
    AVAILABLE_KNOWLEDGE_FORMATS, KNOWLEDGE_CHUNK_MAX_CHARS, KNOWLEDGE_DESCRIPTION_MAX_CHARS,
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT,
    KNOWLEDGE_INGEST_STATUS_FAILED, KNOWLEDGE_INGEST_STATUS_QUEUED,
    KNOWLEDGE_INGEST_STATUS_RUNNING, KNOWLEDGE_INGEST_STATUS_SUCCEEDED, KNOWLEDGE_NAME_MAX_CHARS,
    KNOWLEDGE_SEARCH_MAX_CHARS, KNOWLEDGE_SEARCH_MAX_TERMS, KNOWLEDGE_SOURCE_MAX_CHARS,
    KNOWLEDGE_TAG_MAX_CHARS, KNOWLEDGE_TAGS_MAX_COUNT, KNOWLEDGE_TITLE_MAX_CHARS, KnowledgeBase,
    KnowledgeBasePage, KnowledgeChunk, KnowledgeChunkPage, KnowledgeChunkSearchHit,
    KnowledgeChunkSearchPage, KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentSummary,
    KnowledgeDocumentUpdate, KnowledgeIngestContent, KnowledgeIngestJob, KnowledgeSearchHit,
    KnowledgeSearchMode, KnowledgeSearchPage, NewKnowledgeBase, NewKnowledgeDocument,
};

/// 一次知识库存储操作的结果分类。
///
/// 与 [`Result`] 分开是因为路由需要区分“未找到（404）”“输入非法（400）”和“存储不可用 /
/// 数据损坏（500）”，而 401 / 403 已由 `require_permission` 在调用存储前处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeOutcome<T> {
    /// 操作成功，附带结果。
    Success(T),
    /// 目标不存在，或不属于当前认证用户 + 租户；路由返回 404（不泄漏存在性）。
    NotFound,
    /// 输入不符合约束（空白 / 超长 / 未知格式 / 非法分页 / 非法查询等）；路由返回 400。
    Invalid,
    /// 存储未注入、执行失败或数据损坏；路由返回 500（fail-closed）。
    Unavailable,
}

/// 读取与写入当前认证用户 + 租户的知识库 / 文档。
///
/// 实现必须线程安全（由 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
/// 实现必须自行校验 `user.id` 非空与 `user.tenant_id` 为正（作用域非法按 `Invalid` 或
/// `Unavailable` 拒绝，绝不能当成全局数据）。
pub trait KnowledgeStore: Send + Sync {
    /// 分页列出当前用户的知识库；`search` 为 `None` 或空白时不过滤。
    fn try_list_bases(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> KnowledgeOutcome<KnowledgeBasePage>;

    /// 为当前用户创建一个知识库；`Invalid` 表示名称 / 描述不合法。
    fn try_create_base(
        &self,
        user: &AuthUser,
        new: NewKnowledgeBase,
    ) -> KnowledgeOutcome<KnowledgeBase>;

    /// 读取一个知识库；不存在或不属于当前用户时返回 `NotFound`。
    fn try_get_base(&self, user: &AuthUser, id: &str) -> KnowledgeOutcome<KnowledgeBase>;

    /// 重命名一个知识库；不存在或不属于当前用户时返回 `NotFound`。
    fn try_rename_base(
        &self,
        user: &AuthUser,
        id: &str,
        name: &str,
    ) -> KnowledgeOutcome<KnowledgeBase>;

    /// 删除一个知识库（级联其文档）；不存在或不属于当前用户时返回 `NotFound`。
    fn try_delete_base(&self, user: &AuthUser, id: &str) -> KnowledgeOutcome<()>;

    /// 分页列出某知识库下的文档摘要；知识库不存在或不属于当前用户时返回 `NotFound`。
    fn try_list_documents(
        &self,
        user: &AuthUser,
        kb_id: &str,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> KnowledgeOutcome<KnowledgeDocumentPage>;

    /// 在某知识库下创建文档；知识库不存在或不属于当前用户时返回 `NotFound`。
    fn try_create_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        new: NewKnowledgeDocument,
    ) -> KnowledgeOutcome<KnowledgeDocument>;

    /// 读取一篇文档（含正文）；任一 id 不存在或不属于当前用户时返回 `NotFound`。
    fn try_get_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
    ) -> KnowledgeOutcome<KnowledgeDocument>;

    /// 局部更新一篇文档；文档 / 知识库不存在或不属于当前用户时返回 `NotFound`。
    fn try_update_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
        update: KnowledgeDocumentUpdate,
    ) -> KnowledgeOutcome<KnowledgeDocument>;

    /// 删除一篇文档；不存在或不属于当前用户时返回 `NotFound`。
    fn try_delete_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
    ) -> KnowledgeOutcome<()>;

    /// 真实关键词检索；`kb_id` 不属于当前用户时返回 `NotFound`。
    fn try_search(
        &self,
        user: &AuthUser,
        query: &str,
        kb_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeSearchPage>;

    /// 对一个已有文档执行（或重试）真实分块摄取；可选用上传的 UTF-8 文本替换正文。
    ///
    /// 文档不存在或不属于当前用户时返回 `NotFound`（不创建任务）；输入非法返回 `Invalid`；
    /// 分块落库失败返回 `Unavailable` 且失败任务已落库（可稍后重试、可用
    /// [`KnowledgeStore::try_latest_ingest_job`] 读取失败原因）。
    fn try_ingest_document(
        &self,
        user: &AuthUser,
        doc_id: &str,
        upload: Option<KnowledgeIngestContent>,
    ) -> KnowledgeOutcome<KnowledgeIngestJob>;

    /// 读取文档最近一次摄取任务；文档不存在 / 从未摄取时返回 `NotFound`。
    fn try_latest_ingest_job(
        &self,
        user: &AuthUser,
        doc_id: &str,
    ) -> KnowledgeOutcome<KnowledgeIngestJob>;

    /// 按任务 id 读取摄取任务；不存在或属于他人 / 其它租户时返回 `NotFound`。
    fn try_get_ingest_job(
        &self,
        user: &AuthUser,
        job_id: &str,
    ) -> KnowledgeOutcome<KnowledgeIngestJob>;

    /// 分页列出某文档已落库的 chunks；文档不存在或不属于当前用户时返回 `NotFound`。
    fn try_list_chunks(
        &self,
        user: &AuthUser,
        doc_id: &str,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeChunkPage>;

    /// chunk 级真实检索（LIKE / FTS5 / hybrid）；kb_id 或 doc_id 不属于当前用户时返回 `NotFound`。
    ///
    /// 参数与 [`chiron_store::SqliteStore::search_knowledge_chunks`] 一一对应；为保持公开 trait
    /// 的扁平签名不变（避免破坏调用方与实现），此处局部豁免参数数量 lint。
    #[allow(clippy::too_many_arguments)]
    fn try_search_chunks(
        &self,
        user: &AuthUser,
        query: &str,
        kb_id: Option<&str>,
        doc_id: Option<&str>,
        mode: KnowledgeSearchMode,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeChunkSearchPage>;
}

// ---------------------------------------------------------------------------
// 请求体
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKnowledgeBaseRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameKnowledgeBaseRequest {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKnowledgeDocumentRequest {
    title: String,
    content: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateKnowledgeDocumentRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

// ---------------------------------------------------------------------------
// 响应辅助与参数校验
// ---------------------------------------------------------------------------

pub(crate) fn bad_request(message: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

pub(crate) fn knowledge_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

fn invalid_base() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_KNOWLEDGE_BASE)
}

pub(crate) fn invalid_document() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_KNOWLEDGE_DOCUMENT)
}

pub(crate) fn invalid_query() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_KNOWLEDGE_QUERY)
}

/// 解析 `limit` / `offset`：默认 20，`limit` 必须在 `1..=100`，`offset` 为非负整数。
pub(crate) fn parse_pagination(params: &HashMap<String, String>) -> Result<(u32, u32), Response> {
    let limit = match params.get("limit") {
        None => KNOWLEDGE_DEFAULT_PAGE_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=KNOWLEDGE_PAGE_MAX_LIMIT).contains(&value) => value,
            _ => return Err(invalid_query()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) => value,
            Err(_) => return Err(invalid_query()),
        },
    };
    Ok((limit, offset))
}

/// 列表接口的可选 `q`：缺失或全空白视为不过滤，其余原样交给存储校验。
fn optional_search(params: &HashMap<String, String>) -> Option<&str> {
    params
        .get("q")
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty())
}

/// 搜索接口的必填 `q`：缺失或全空白返回 400，其余交给存储校验长度 / 词数。
pub(crate) fn required_search(params: &HashMap<String, String>) -> Result<&str, Response> {
    match params
        .get("q")
        .or_else(|| params.get("query"))
        .map(String::as_str)
    {
        Some(raw) if !raw.trim().is_empty() => Ok(raw),
        _ => Err(invalid_query()),
    }
}

// ---------------------------------------------------------------------------
// 知识库处理器
// ---------------------------------------------------------------------------

/// `GET {knowledge}/bases?q=&limit=&offset=`：分页列出当前用户的知识库（需要 `chat:read`）。
pub(crate) async fn list_bases(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let (limit, offset) = match parse_pagination(&params) {
        Ok(pagination) => pagination,
        Err(response) => return response,
    };
    let search = optional_search(&params);
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_list_bases(&user, limit, offset, search) {
        KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
        KnowledgeOutcome::Invalid => invalid_query(),
        KnowledgeOutcome::Unavailable | KnowledgeOutcome::NotFound => internal_error(),
    }
}

/// `POST {knowledge}/bases`：创建知识库（需要 `chat:write`），成功 201。
pub(crate) async fn create_base(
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
    let payload: CreateKnowledgeBaseRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    let new = NewKnowledgeBase {
        name: payload.name,
        description: payload.description.unwrap_or_default(),
    };
    match store.try_create_base(&user, new) {
        KnowledgeOutcome::Success(created) => success_json(StatusCode::CREATED, created),
        KnowledgeOutcome::Invalid => invalid_base(),
        KnowledgeOutcome::Unavailable | KnowledgeOutcome::NotFound => internal_error(),
    }
}

/// `GET {knowledge}/bases/{kb_id}`：读取知识库（需要 `chat:read`）。
pub(crate) async fn get_base(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kb_id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_get_base(&user, &kb_id) {
        KnowledgeOutcome::Success(base) => success_json(StatusCode::OK, base),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_base(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `PATCH {knowledge}/bases/{kb_id}`：重命名知识库（需要 `chat:write`），请求体只接受 `name`。
pub(crate) async fn rename_base(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kb_id): Path<String>,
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
    let payload: RenameKnowledgeBaseRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_rename_base(&user, &kb_id, &payload.name) {
        KnowledgeOutcome::Success(updated) => success_json(StatusCode::OK, updated),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_base(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE {knowledge}/bases/{kb_id}`：删除知识库并级联其文档（需要 `chat:write`），成功 204。
pub(crate) async fn delete_base(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kb_id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_delete_base(&user, &kb_id) {
        KnowledgeOutcome::Success(()) => StatusCode::NO_CONTENT.into_response(),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_base(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

// ---------------------------------------------------------------------------
// 文档处理器
// ---------------------------------------------------------------------------

/// `GET {knowledge}/bases/{kb_id}/documents?q=&limit=&offset=`：分页列出文档摘要。
pub(crate) async fn list_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kb_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let (limit, offset) = match parse_pagination(&params) {
        Ok(pagination) => pagination,
        Err(response) => return response,
    };
    let search = optional_search(&params);
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_list_documents(&user, &kb_id, limit, offset, search) {
        KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_query(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `POST {knowledge}/bases/{kb_id}/documents`：创建纯文本 / Markdown 文档，成功 201。
pub(crate) async fn create_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kb_id): Path<String>,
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
    let payload: CreateKnowledgeDocumentRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    let new = NewKnowledgeDocument {
        title: payload.title,
        content: payload.content,
        format: payload
            .format
            .unwrap_or_else(|| KNOWLEDGE_FORMAT_MARKDOWN.to_owned()),
        source: payload.source,
        tags: payload.tags.unwrap_or_default(),
    };
    match store.try_create_document(&user, &kb_id, new) {
        KnowledgeOutcome::Success(created) => success_json(StatusCode::CREATED, created),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `GET {knowledge}/bases/{kb_id}/documents/{doc_id}`：读取文档（含正文）。
pub(crate) async fn get_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kb_id, doc_id)): Path<(String, String)>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_get_document(&user, &kb_id, &doc_id) {
        KnowledgeOutcome::Success(document) => success_json(StatusCode::OK, document),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `PATCH {knowledge}/bases/{kb_id}/documents/{doc_id}`：局部更新文档（真实落库）。
pub(crate) async fn update_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kb_id, doc_id)): Path<(String, String)>,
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
    let payload: UpdateKnowledgeDocumentRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let update = KnowledgeDocumentUpdate {
        title: payload.title,
        content: payload.content,
        format: payload.format,
        source: payload.source,
        tags: payload.tags,
    };
    if update.is_empty() {
        return invalid_document();
    }
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_update_document(&user, &kb_id, &doc_id, update) {
        KnowledgeOutcome::Success(document) => success_json(StatusCode::OK, document),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE {knowledge}/bases/{kb_id}/documents/{doc_id}`：删除文档，成功 204。
pub(crate) async fn delete_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((kb_id, doc_id)): Path<(String, String)>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_delete_document(&user, &kb_id, &doc_id) {
        KnowledgeOutcome::Success(()) => StatusCode::NO_CONTENT.into_response(),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

/// `GET {knowledge}/search?q=&kb_id=&limit=&offset=`：真实关键词检索（需要 `chat:read`）。
///
/// - 不带 `mode`（且不带 `doc_id`）时保持旧的**文档级**检索行为与响应结构（向后兼容）；
/// - 带 `mode=keyword|chunk|hybrid` 时返回 chunk 级检索结果（响应里带 `mode` / `backend`）；
/// - 只带 `doc_id` 不带 `mode` 时按 `keyword`（chunk 级 LIKE）处理，方便按文档查看命中的 chunk。
pub(crate) async fn search_documents(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let raw_mode = params
        .get("mode")
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty());
    let doc_id = params
        .get("doc_id")
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty());
    if raw_mode.is_some() || doc_id.is_some() {
        let mode = match raw_mode {
            Some(raw) => match KnowledgeSearchMode::parse(raw) {
                Some(mode) => mode,
                None => return invalid_query(),
            },
            None => KnowledgeSearchMode::Keyword,
        };
        let query = match required_search(&params) {
            Ok(query) => query,
            Err(response) => return response,
        };
        let (limit, offset) = match parse_pagination(&params) {
            Ok(pagination) => pagination,
            Err(response) => return response,
        };
        let kb_id = params
            .get("kb_id")
            .map(String::as_str)
            .filter(|raw| !raw.trim().is_empty());
        let Some(store) = state.knowledge_store() else {
            return internal_error();
        };
        return match store.try_search_chunks(&user, query, kb_id, doc_id, mode, limit, offset) {
            KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
            KnowledgeOutcome::NotFound => knowledge_not_found(),
            KnowledgeOutcome::Invalid => invalid_query(),
            KnowledgeOutcome::Unavailable => internal_error(),
        };
    }

    let query = match required_search(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let (limit, offset) = match parse_pagination(&params) {
        Ok(pagination) => pagination,
        Err(response) => return response,
    };
    let kb_id = params
        .get("kb_id")
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty());
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_search(&user, query, kb_id, limit, offset) {
        KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_query(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}
