//! 知识库文档摄取、chunk 列表 / 任务查询与 chunk 级检索的 HTTP API。
//!
//! 路由（挂载在 `config.knowledge_path`，默认 `/v1/knowledge`；全部需要已认证用户）：
//! - `POST {path}/documents/{doc_id}/ingest`：触发 / 重试摄取（`chat:write`）。空 body 或
//!   `{}` 表示对文档当前正文分块；可选 `{"content":"...","format":"text|markdown|json",
//!   "filename":"..."}` 表示先原子替换正文再分块。成功 200 返回最终任务（`status=succeeded`）；
//!   PDF / Office 等二进制或非 UTF-8 上传明确返回 415 `unsupported_media_type`（没有解析依赖，
//!   不伪造解析结果）；分块 / 落库失败返回 500，但失败任务会落库，可用 GET 查看原因并重试；
//! - `GET {path}/documents/{doc_id}/ingest`：最近一次摄取任务（`chat:read`）；
//! - `GET {path}/ingest-jobs/{job_id}`：按任务 id 查询（`chat:read`，跨用户 / 租户 404）；
//! - `GET {path}/documents/{doc_id}/chunks?limit=&offset=`：已落库 chunks（`chat:read`）；
//! - `POST {path}/search`：chunk 级检索（`chat:read`），body
//!   `{"query":"...","mode":"keyword|chunk|hybrid","kb_id":"...","doc_id":"...","limit":20,
//!   "offset":0}`；`mode` 缺省为 `hybrid`。`GET {path}/search` 的既有文档级行为保持不变，
//!   带 `mode` / `doc_id` 时走同一套 chunk 检索（见 `knowledge::search_documents`）。
//!
//! 作用域只来自 `AuthUser::id` + `AuthUser::tenant_id`，请求没有“指定用户 / 租户”的参数；
//! 不存在或属于他人的文档 / 任务 / 知识库一律 404，不泄漏存在性。所有错误响应只含固定错误码与
//! 固定文案，不回显 SQL 或底层存储错误；chunk 的正文、标题只可能来自同一作用域的文档。

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_store::{
    KNOWLEDGE_DEFAULT_PAGE_LIMIT, KNOWLEDGE_PAGE_MAX_LIMIT, is_unsupported_binary_filename,
    is_unsupported_binary_format, looks_like_binary_document,
};
use serde::Deserialize;

use crate::AppState;
use crate::error::error_response;
use crate::knowledge::{
    KnowledgeIngestContent, KnowledgeIngestJob, KnowledgeOutcome, KnowledgeSearchMode,
    invalid_document, invalid_query, knowledge_not_found, parse_pagination,
};
use crate::rbac;
use crate::router::{
    internal_error, parse_body, parse_required_body, read_json_body, require_permission,
    success_json,
};

/// 415 错误码：上传的文档格式需要二进制 / Office 解析依赖，当前明确不支持。
pub const ERROR_CODE_UNSUPPORTED_MEDIA_TYPE: &str = "unsupported_media_type";
/// 415 文案：只接受 UTF-8 文本（text / markdown / json 纯文本分块）。
pub const ERROR_MESSAGE_UNSUPPORTED_MEDIA_TYPE: &str = "unsupported knowledge document format: only UTF-8 text, markdown and json content can be ingested; PDF and Office parsing is unavailable";

/// 允许通过摄取上传的文档格式（`json` 按纯文本分块并落库为 `text`）。
const ALLOWED_INGEST_FORMATS: [&str; 3] = ["text", "markdown", "json"];

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct IngestKnowledgeDocumentRequest {
    /// 可选的新正文（UTF-8）。缺省表示对文档当前正文分块。
    #[serde(default)]
    content: Option<String>,
    /// 上传正文的格式：`text` / `markdown` / `json`；缺省沿用文档当前格式。
    #[serde(default)]
    format: Option<String>,
    /// 可选文件名（只用于识别并拒绝 PDF / Office 等二进制后缀，不落库）。
    #[serde(default)]
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchKnowledgeRequest {
    /// 查询串（也接受 `q`）。
    #[serde(alias = "q")]
    query: String,
    /// `keyword` / `chunk` / `hybrid`；缺省 `hybrid`。
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    kb_id: Option<String>,
    #[serde(default)]
    doc_id: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    offset: Option<u32>,
}

fn unsupported_media_type() -> Response {
    error_response(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ERROR_CODE_UNSUPPORTED_MEDIA_TYPE,
        ERROR_MESSAGE_UNSUPPORTED_MEDIA_TYPE,
    )
}

/// `POST {knowledge}/documents/{doc_id}/ingest`：触发 / 重试真实分块摄取（需要 `chat:write`）。
pub(crate) async fn ingest_document(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    // 非 JSON 的上传（例如直接 POST application/pdf / application/vnd.openxmlformats-... 原始字节）
    // 在本服务里没有任何解析器，必须明确 415，而不是当成坏 JSON 返回 400。
    let is_json = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            let media = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            media.is_empty()
                || media == "application/json"
                || media == "text/json"
                || media.ends_with("+json")
        })
        .unwrap_or(true);
    if !is_json {
        return unsupported_media_type();
    }
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: IngestKnowledgeDocumentRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };

    // 先做格式 / 负载甄别：二进制与未知格式一律 415，绝不进入分块流程伪造解析结果。
    if let Some(format) = payload.format.as_deref() {
        let trimmed = format.trim();
        let lowered = trimmed.to_ascii_lowercase();
        if !trimmed.is_empty()
            && (!ALLOWED_INGEST_FORMATS.contains(&lowered.as_str())
                || is_unsupported_binary_format(trimmed))
        {
            return unsupported_media_type();
        }
    }
    if let Some(filename) = payload.filename.as_deref() {
        if is_unsupported_binary_filename(filename) {
            return unsupported_media_type();
        }
    }
    if let Some(content) = payload.content.as_deref() {
        if looks_like_binary_document(content) {
            return unsupported_media_type();
        }
    }

    let IngestKnowledgeDocumentRequest {
        content,
        format,
        filename: _,
    } = payload;
    let upload = content.map(|content| KnowledgeIngestContent { content, format });
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_ingest_document(&user, &doc_id, upload) {
        KnowledgeOutcome::Success(job) => {
            // 存储层成功返回时任务必为 succeeded；若出现其它状态，绝不包装成成功响应。
            if job.status == chiron_store::KNOWLEDGE_INGEST_STATUS_SUCCEEDED {
                success_json(StatusCode::OK, job)
            } else {
                internal_error()
            }
        }
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `GET {knowledge}/documents/{doc_id}/ingest`：最近一次摄取任务（需要 `chat:read`）。
pub(crate) async fn get_latest_ingest_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    latest_job_response(store.try_latest_ingest_job(&user, &doc_id))
}

/// `GET {knowledge}/ingest-jobs/{job_id}`：按任务 id 查询摄取任务（需要 `chat:read`）。
pub(crate) async fn get_ingest_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    latest_job_response(store.try_get_ingest_job(&user, &job_id))
}

fn latest_job_response(outcome: KnowledgeOutcome<KnowledgeIngestJob>) -> Response {
    match outcome {
        KnowledgeOutcome::Success(job) => success_json(StatusCode::OK, job),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_document(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `GET {knowledge}/documents/{doc_id}/chunks?limit=&offset=`：分页列出已落库 chunks。
pub(crate) async fn list_chunks(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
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
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    match store.try_list_chunks(&user, &doc_id, limit, offset) {
        KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_query(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}

/// `POST {knowledge}/search`：chunk 级检索（需要 `chat:read`）。
pub(crate) async fn search_documents_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: SearchKnowledgeRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let mode = match payload.mode.as_deref().map(str::trim) {
        None | Some("") => KnowledgeSearchMode::Hybrid,
        Some(raw) => match KnowledgeSearchMode::parse(raw) {
            Some(mode) => mode,
            None => return invalid_query(),
        },
    };
    let limit = match payload.limit {
        None => KNOWLEDGE_DEFAULT_PAGE_LIMIT,
        Some(value) if (1..=KNOWLEDGE_PAGE_MAX_LIMIT).contains(&value) => value,
        Some(_) => return invalid_query(),
    };
    let offset = payload.offset.unwrap_or(0);
    let kb_id = payload
        .kb_id
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty());
    let doc_id = payload
        .doc_id
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty());
    let Some(store) = state.knowledge_store() else {
        return internal_error();
    };
    chunk_search_response(store.try_search_chunks(
        &user,
        &payload.query,
        kb_id,
        doc_id,
        mode,
        limit,
        offset,
    ))
}

fn chunk_search_response(
    outcome: KnowledgeOutcome<chiron_store::KnowledgeChunkSearchPage>,
) -> Response {
    match outcome {
        KnowledgeOutcome::Success(page) => success_json(StatusCode::OK, page),
        KnowledgeOutcome::NotFound => knowledge_not_found(),
        KnowledgeOutcome::Invalid => invalid_query(),
        KnowledgeOutcome::Unavailable => internal_error(),
    }
}
