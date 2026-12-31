//! Models 只读配置、部署级 Provider 注册表 CRUD 与真实探活路由。
//!
//! 路由由 [`mod@crate::router`] 注册：
//! - `GET <models_path>`：返回当前注入 Provider 的安全只读描述，需要 `chat:read`；
//! - `POST <models_path>/probe`：对已注入（旧环境变量）Provider 做一次最小真实探活，需要
//!   `admin:write`；
//! - `GET <models_path>/providers`：列出部署级 Provider 注册表，需要 `chat:read`；
//! - `POST <models_path>/providers`：创建 Provider；`GET|PUT|DELETE
//!   <models_path>/providers/{id}` 读取/更新/删除；`POST <models_path>/providers/{id}/default`
//!   设为默认；`POST <models_path>/providers/{id}/probe` 做真实探活。以上写操作与探活都需要
//!   `admin:write`（仅 owner/admin）。
//!
//! 安全边界：
//! - 描述只包含 provider 家族、协议、模型名、凭据是否已配置（布尔）、端点 origin 与是否
//!   支持探活；不包含 API key、`Authorization` 头、带用户信息/路径/query 的完整端点；
//! - 探活结果只包含稳定状态、分类码、是否可重试、可选上游 HTTP 状态、耗时与模型名，
//!   不转发上游错误正文；
//! - Provider 记录只保存环境变量名引用（`apiKeyEnv`），不保存、不返回、不记录 API key 明文；
//!   base URL 在写入前经 engine 校验（http(s)、无内嵌凭据/query/fragment）；
//! - 未注入旧环境变量 Provider 时 `GET /v1/models` 返回 200 + `configured:false`（明确未配置
//!   状态），探活返回 503 `provider_unavailable`；探活失败（上游 401/403/500/超时）以 200 的
//!   `status:"failed"` 分类返回，绝不伪装为 ok；
//! - 探活有整体超时（[`crate::config::MODELS_PROBE_TIMEOUT`] 与 `request_timeout` 取小），
//!   同一时间全进程只允许一个探活请求，并发请求返回 429 `probe_in_progress`；
//! - 运行时会话/Agent 回合使用注册表中启用中的默认 Provider（见
//!   `crate::provider_registry::resolve_turn_provider`），没有默认时回退旧环境变量 Provider；
//! - 仍不提供密钥录入/密钥池、模型目录自动发现或会话级模型选择；这些能力尚未实现。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chiron_engine::config::PROBE_CODE_CREDENTIAL_UNAVAILABLE;
use chiron_engine::{ApiKey, OpenAiCompatibleConfig, ProviderInfo, ProviderProbeReport};
use chiron_store::{NewProvider, ProviderKind, ProviderRecord, ProviderUpdate, StoreError};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::config::{
    ERROR_CODE_INTERNAL, ERROR_CODE_INVALID_MODEL_PROVIDER, ERROR_CODE_MODEL_PROVIDER_CONFLICT,
    ERROR_CODE_MODEL_PROVIDER_STORE_UNAVAILABLE, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_PROBE_IN_PROGRESS, ERROR_CODE_PROVIDER_UNAVAILABLE, ERROR_MESSAGE_INTERNAL,
    ERROR_MESSAGE_INVALID_MODEL_PROVIDER, ERROR_MESSAGE_MODEL_PROVIDER_CONFLICT,
    ERROR_MESSAGE_MODEL_PROVIDER_NOT_FOUND, ERROR_MESSAGE_MODEL_PROVIDER_STORE_UNAVAILABLE,
    ERROR_MESSAGE_PROBE_IN_PROGRESS, ERROR_MESSAGE_PROVIDER_UNAVAILABLE, MODELS_PROBE_TIMEOUT,
    MODELS_REASON_NOT_CONFIGURED,
};
use crate::error::error_response;
use crate::provider_registry::{ProviderBuildError, build_provider, credential_configured};
use crate::provider_registry::{ProviderResolveError, resolve_turn_provider};
use crate::rbac;
use crate::router::{parse_required_body, read_json_body, require_permission, success_json};

/// 全进程探活闸门：同一时刻最多一个真实上游探活请求。
#[derive(Default)]
pub(crate) struct ProbeGate {
    in_flight: AtomicBool,
}

impl ProbeGate {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 原子占用探活名额；已有探活进行中时返回 `None`。
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<ProbePermit> {
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(ProbePermit {
            gate: Arc::clone(self),
        })
    }
}

/// 探活名额守卫；释放（含取消/超时返回）时清除占用。
pub(crate) struct ProbePermit {
    gate: Arc<ProbeGate>,
}

impl Drop for ProbePermit {
    fn drop(&mut self) {
        self.gate.in_flight.store(false, Ordering::Release);
    }
}

/// `GET /v1/models` 的 `data`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsResponse {
    /// 网关是否注入了 Provider。
    pub configured: bool,
    /// Provider 的安全只读描述；未配置时为 `None`。
    pub provider: Option<ProviderView>,
    /// 未配置原因码；已配置时为 `None`。
    pub reason: Option<&'static str>,
}

impl ModelsResponse {
    fn not_configured() -> Self {
        Self {
            configured: false,
            provider: None,
            reason: Some(MODELS_REASON_NOT_CONFIGURED),
        }
    }
}

/// Provider 的安全只读描述（不含密钥/完整端点）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderView {
    /// Provider 家族。
    pub provider_type: &'static str,
    /// 协议。
    pub protocol: &'static str,
    /// 模型名。
    pub model: Option<String>,
    /// 是否已配置凭据（仅布尔值）。
    pub credentials_configured: bool,
    /// 端点 origin（`scheme://host[:port]`）。
    pub endpoint_origin: Option<String>,
    /// 是否支持真实探活。
    pub probe_supported: bool,
}

impl From<ProviderInfo> for ProviderView {
    fn from(info: ProviderInfo) -> Self {
        Self {
            provider_type: info.provider_type,
            protocol: info.protocol,
            model: info.model,
            credentials_configured: info.credentials_configured,
            endpoint_origin: info.endpoint_origin,
            probe_supported: info.probe_supported,
        }
    }
}

/// `POST /v1/models/probe` 的 `data`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeResponse {
    /// `ok` / `failed` / `unsupported`。
    pub status: &'static str,
    /// 稳定结果码。
    pub code: &'static str,
    /// 重试同一请求是否可能成功。
    pub retryable: bool,
    /// 上游 HTTP 状态码（仅非 2xx 失败时存在）。
    pub http_status: Option<u16>,
    /// 探活耗时（毫秒）。
    pub latency_ms: u64,
    /// 被探测的模型名。
    pub model: Option<String>,
}

impl From<ProviderProbeReport> for ModelProbeResponse {
    fn from(report: ProviderProbeReport) -> Self {
        Self {
            status: report.status.as_str(),
            code: report.code,
            retryable: report.retryable,
            http_status: report.http_status,
            latency_ms: report.latency_ms,
            model: report.model,
        }
    }
}

/// 实际回合会使用的 Provider：数据库默认优先，其次启动期环境变量回退；两者都无则为
/// `None`。与回合执行共享 [`resolve_turn_provider`]，避免展示与实际路径分叉。
fn effective_provider(
    state: &AppState,
) -> Result<Option<Arc<dyn chiron_engine::Provider>>, ProviderResolveError> {
    if state.agent().is_none() {
        // Turns require the Agent runtime shell (active-turn registry, tools, approvals);
        // without it even a registered default provider cannot execute a turn.
        return Ok(None);
    }
    match resolve_turn_provider(state)? {
        Some(built) => Ok(Some(built.provider)),
        None => Ok(state
            .agent()
            .filter(|agent| agent.has_fallback_provider())
            .map(|agent| Arc::clone(agent.provider()))),
    }
}

/// `GET <models_path>`：读取当前实际生效 Provider 的只读配置。
///
/// 状态码：200（含 `configured:false` 的明确未配置状态）；401 未认证；403 缺少
/// `chat:read`；数据库默认 Provider 构造失败时 503 `provider_unavailable`；存储不可用
/// 时 500。
pub(crate) async fn read_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let provider = match effective_provider(&state) {
        Ok(provider) => provider,
        Err(ProviderResolveError::Store) => return internal_error(),
        Err(ProviderResolveError::Provider(_)) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ERROR_CODE_PROVIDER_UNAVAILABLE,
                ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
            );
        }
        Err(ProviderResolveError::NoProviderForModel) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ERROR_CODE_PROVIDER_UNAVAILABLE,
                ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
            );
        }
    };
    let payload = match provider {
        Some(provider) => ModelsResponse {
            configured: true,
            provider: Some(ProviderView::from(provider.info())),
            reason: None,
        },
        None => ModelsResponse::not_configured(),
    };
    success_json(StatusCode::OK, payload)
}

/// `POST <models_path>/probe`：对实际生效 Provider（数据库默认优先，其次环境变量回退）
/// 做一次最小真实探活。
///
/// 状态码：
/// - 200：探活已执行，`data.status` 为真实 `ok` / `failed` / `unsupported`；
/// - 401 / 403：网关鉴权失败（未认证/缺少 `chat:write`）；
/// - 429 `probe_in_progress`：已有探活进行中；
/// - 503 `provider_unavailable`：没有注入 Provider。
pub(crate) async fn probe_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let provider = match effective_provider(&state) {
        Ok(Some(provider)) => provider,
        Ok(None) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ERROR_CODE_PROVIDER_UNAVAILABLE,
                ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
            );
        }
        Err(ProviderResolveError::Store) => return internal_error(),
        Err(ProviderResolveError::Provider(_)) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ERROR_CODE_PROVIDER_UNAVAILABLE,
                ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
            );
        }
        Err(ProviderResolveError::NoProviderForModel) => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ERROR_CODE_PROVIDER_UNAVAILABLE,
                ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
            );
        }
    };
    let info = provider.info();
    if !info.probe_supported {
        return success_json(
            StatusCode::OK,
            ModelProbeResponse::from(ProviderProbeReport::unsupported(info.model)),
        );
    }
    let Some(_permit) = state.model_probe_gate().try_acquire() else {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            ERROR_CODE_PROBE_IN_PROGRESS,
            ERROR_MESSAGE_PROBE_IN_PROGRESS,
        );
    };
    let timeout = state.config().request_timeout.min(MODELS_PROBE_TIMEOUT);
    let started = Instant::now();
    let report = match tokio::time::timeout(timeout, provider.probe()).await {
        Ok(report) => report,
        Err(_) => {
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            ProviderProbeReport::timeout(info.model, elapsed)
        }
    };
    success_json(StatusCode::OK, ModelProbeResponse::from(report))
}

// ---------------------------------------------------------------------------
// 部署级 Provider 注册表
// ---------------------------------------------------------------------------

/// 一个持久化 Provider 的安全视图。
///
/// `apiKeyEnv` 只是环境变量名；`credentialConfigured` 仅表示该环境变量当前是否非空。
/// 本结构永远不会包含 API key 值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRecordView {
    /// Provider id。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// Provider 家族（当前仅 `openai_compatible`）。
    pub kind: &'static str,
    /// API 基地址（写入前已校验不含内嵌凭据/query）。
    pub base_url: String,
    /// 凭据环境变量名引用（不是密钥值）。
    pub api_key_env: Option<String>,
    /// 引用的环境变量当前是否非空（keyless Provider 为 false）。
    pub credential_configured: bool,
    /// 可用模型列表。
    pub models: Vec<String>,
    /// 运行时默认模型。
    pub default_model: String,
    /// 是否启用。
    pub enabled: bool,
    /// 是否为当前默认 Provider。
    pub is_default: bool,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl ProviderRecordView {
    fn from_record(record: &ProviderRecord) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            kind: record.kind.as_str(),
            base_url: record.base_url.clone(),
            api_key_env: record.api_key_env.clone(),
            credential_configured: credential_configured(record),
            models: record.models.clone(),
            default_model: record.default_model.clone(),
            enabled: record.enabled,
            is_default: record.is_default,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// `GET <models_path>/providers` 的 `data`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderListResponse {
    /// 当前用户是否可以管理 Provider（owner/admin）。
    pub can_manage: bool,
    /// 当前运行时使用的来源：`registry`（注册表默认）/`environment`（旧环境变量 Provider）/
    /// `none`（无可用 Provider）。
    pub effective_source: &'static str,
    /// 当前运行时默认 Provider 的 id（仅 `registry` 来源）。
    pub effective_provider_id: Option<String>,
    /// 旧环境变量 Provider 的安全描述（可能不存在）；即使注册表有默认也保留展示，便于回退。
    pub legacy_provider: Option<ProviderView>,
    /// 注册表条目：默认在前，其余按名称排序。
    pub items: Vec<ProviderRecordView>,
}

/// 创建 / 全量更新 Provider 的请求体。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderRequest {
    name: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(alias = "base_url")]
    base_url: String,
    #[serde(default, alias = "api_key_env")]
    api_key_env: Option<String>,
    models: Vec<String>,
    #[serde(default, alias = "default_model")]
    default_model: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
}

fn invalid_provider() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_INVALID_MODEL_PROVIDER,
        ERROR_MESSAGE_INVALID_MODEL_PROVIDER,
    )
}

fn provider_conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_MODEL_PROVIDER_CONFLICT,
        ERROR_MESSAGE_MODEL_PROVIDER_CONFLICT,
    )
}

fn provider_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_MODEL_PROVIDER_NOT_FOUND,
    )
}

fn registry_store(state: &AppState) -> Result<Arc<chiron_store::SqliteStore>, Response> {
    state
        .model_provider_store()
        .cloned()
        .ok_or_else(store_unavailable)
}

fn store_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_MODEL_PROVIDER_STORE_UNAVAILABLE,
        ERROR_MESSAGE_MODEL_PROVIDER_STORE_UNAVAILABLE,
    )
}

fn internal_error() -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        ERROR_CODE_INTERNAL,
        ERROR_MESSAGE_INTERNAL,
    )
}

fn store_error(error: StoreError) -> Response {
    match error {
        StoreError::InvalidInput(_) => invalid_provider(),
        StoreError::Conflict(_) => provider_conflict(),
        StoreError::NotFound { .. } => provider_not_found(),
        StoreError::Sqlite(_) | StoreError::Json(_) | StoreError::Io(_) => internal_error(),
        StoreError::LockPoisoned | StoreError::UnsupportedSchema { .. } => internal_error(),
    }
}

/// 写入前用 engine 校验 base URL：http(s)、有 host、无内嵌凭据、无 query/fragment。
fn validate_provider_base_url(base_url: &str) -> bool {
    OpenAiCompatibleConfig::new(base_url.trim(), "validation-model", ApiKey::new(""))
        .validate()
        .is_ok()
}

fn provider_kind(raw: Option<&str>, default: ProviderKind) -> Result<ProviderKind, Response> {
    match raw {
        None => Ok(default),
        Some(raw) => ProviderKind::parse(raw.trim()).ok_or_else(invalid_provider),
    }
}

fn new_provider_from_request(request: ProviderRequest) -> Result<NewProvider, Response> {
    if !validate_provider_base_url(&request.base_url) {
        return Err(invalid_provider());
    }
    let kind = provider_kind(request.kind.as_deref(), ProviderKind::OpenAiCompatible)?;
    Ok(NewProvider {
        name: request.name,
        kind,
        base_url: request.base_url.trim().to_owned(),
        api_key_env: request.api_key_env,
        models: request.models,
        default_model: request.default_model,
        enabled: request.enabled.unwrap_or(true),
    })
}

/// 读取当前用户 + 角色可管理的 Provider 列表与运行时来源。
pub(crate) async fn list_providers(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let records = match store.list_providers() {
        Ok(records) => records,
        Err(error) => return store_error(error),
    };
    let default_id = records
        .iter()
        .find(|record| record.is_default && record.enabled)
        .map(|record| record.id.clone());
    let legacy_provider = state
        .agent()
        .map(|agent| ProviderView::from(agent.provider_info()));
    let effective_source = if default_id.is_some() {
        "registry"
    } else if legacy_provider.is_some() {
        "environment"
    } else {
        "none"
    };
    let payload = ProviderListResponse {
        can_manage: rbac::can(&user.role, rbac::PERM_ADMIN_WRITE),
        effective_source,
        effective_provider_id: default_id,
        legacy_provider,
        items: records
            .iter()
            .map(ProviderRecordView::from_record)
            .collect(),
    };
    success_json(StatusCode::OK, payload)
}

/// 创建部署级 Provider（仅 owner/admin）。新记录不是默认 Provider；默认需显式设置。
pub(crate) async fn create_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: ProviderRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let new = match new_provider_from_request(payload) {
        Ok(new) => new,
        Err(response) => return response,
    };
    match store.create_provider(new) {
        Ok(record) => success_json(
            StatusCode::CREATED,
            ProviderRecordView::from_record(&record),
        ),
        Err(error) => store_error(error),
    }
}

/// 读取一个 Provider（仅需 `chat:read`）。
pub(crate) async fn get_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_provider(&id) {
        Ok(Some(record)) => success_json(StatusCode::OK, ProviderRecordView::from_record(&record)),
        Ok(None) => provider_not_found(),
        Err(error) => store_error(error),
    }
}

/// 全量更新一个 Provider（仅 owner/admin）；`isDefault` 只能通过专属端点修改。
pub(crate) async fn update_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let existing = match store.get_provider(&id) {
        Ok(Some(record)) => record,
        Ok(None) => return provider_not_found(),
        Err(error) => return store_error(error),
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: ProviderRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if !validate_provider_base_url(&payload.base_url) {
        return invalid_provider();
    }
    let kind = match provider_kind(payload.kind.as_deref(), existing.kind) {
        Ok(kind) => kind,
        Err(response) => return response,
    };
    let update = ProviderUpdate {
        name: payload.name,
        kind,
        base_url: payload.base_url.trim().to_owned(),
        api_key_env: payload.api_key_env,
        models: payload.models,
        default_model: payload.default_model,
        enabled: payload.enabled.unwrap_or(existing.enabled),
    };
    match store.update_provider(&id, update) {
        Ok(Some(record)) => success_json(StatusCode::OK, ProviderRecordView::from_record(&record)),
        Ok(None) => provider_not_found(),
        Err(error) => store_error(error),
    }
}

/// 删除一个 Provider（仅 owner/admin）；删除默认 Provider 后运行时回退旧环境变量 Provider。
pub(crate) async fn delete_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_provider(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => provider_not_found(),
        Err(error) => store_error(error),
    }
}

/// 把指定 Provider 设为默认（仅 owner/admin）；停用的 Provider 返回 409。
pub(crate) async fn set_default_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.set_default_provider(&id) {
        Ok(Some(record)) => success_json(StatusCode::OK, ProviderRecordView::from_record(&record)),
        Ok(None) => provider_not_found(),
        Err(error) => store_error(error),
    }
}

/// 对指定 Provider 做一次真实探活（仅 owner/admin）。
///
/// 本地配置/凭据错误（环境变量缺失、配置无效）以 200 + `status:"failed"` 的分类结果返回，
/// 不访问上游；真实探活/超时与旧 `/v1/models/probe` 使用同一分类与并发闸门。
pub(crate) async fn probe_registered_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_ADMIN_WRITE) {
        return response;
    }
    let store = match registry_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let record = match store.get_provider(&id) {
        Ok(Some(record)) => record,
        Ok(None) => return provider_not_found(),
        Err(error) => return store_error(error),
    };
    let model = record.default_model.clone();
    let built = match build_provider(&record) {
        Ok(built) => built,
        Err(ProviderBuildError::CredentialUnavailable) => {
            return success_json(
                StatusCode::OK,
                ModelProbeResponse::from(ProviderProbeReport::failed_code(
                    PROBE_CODE_CREDENTIAL_UNAVAILABLE,
                    Some(model),
                    0,
                )),
            );
        }
        Err(ProviderBuildError::UnsupportedKind | ProviderBuildError::InvalidConfig) => {
            return success_json(
                StatusCode::OK,
                ModelProbeResponse::from(ProviderProbeReport::failed_code(
                    chiron_engine::config::PROBE_CODE_INVALID_CONFIG,
                    Some(model),
                    0,
                )),
            );
        }
    };
    let Some(_permit) = state.model_probe_gate().try_acquire() else {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            ERROR_CODE_PROBE_IN_PROGRESS,
            ERROR_MESSAGE_PROBE_IN_PROGRESS,
        );
    };
    let timeout = state.config().request_timeout.min(MODELS_PROBE_TIMEOUT);
    let started = Instant::now();
    let report = match tokio::time::timeout(timeout, built.provider.probe()).await {
        Ok(report) => report,
        Err(_) => {
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            ProviderProbeReport::timeout(Some(built.model), elapsed)
        }
    };
    success_json(StatusCode::OK, ModelProbeResponse::from(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_engine::ProviderProbeStatus;

    #[test]
    fn probe_gate_allows_only_one_in_flight_probe() {
        let gate = Arc::new(ProbeGate::new());
        let first = gate.try_acquire().expect("first probe is admitted");
        assert!(
            gate.try_acquire().is_none(),
            "second probe must be rejected"
        );
        drop(first);
        assert!(
            gate.try_acquire().is_some(),
            "gate must reopen after the probe ends"
        );
    }

    #[test]
    fn probe_response_maps_status_and_keeps_only_safe_fields() {
        let response = ModelProbeResponse::from(ProviderProbeReport::failed(
            &chiron_engine::ProviderError::new("upstream secret sk-test do not expose")
                .with_code("provider_http_status")
                .with_http_status(401)
                .with_retryable(false),
            Some("gpt-test".to_owned()),
            42,
        ));
        assert_eq!(response.status, "failed");
        assert_eq!(
            response.code,
            chiron_engine::config::PROBE_CODE_UPSTREAM_UNAUTHORIZED
        );
        assert_eq!(response.http_status, Some(401));
        assert!(!response.retryable);
        assert_eq!(response.latency_ms, 42);
        assert_eq!(response.model.as_deref(), Some("gpt-test"));

        let unsupported = ModelProbeResponse::from(ProviderProbeReport::unsupported(None));
        assert_eq!(
            unsupported.status,
            ProviderProbeStatus::Unsupported.as_str()
        );
        assert_eq!(
            unsupported.code,
            chiron_engine::config::PROBE_CODE_UNSUPPORTED
        );

        // 结果 DTO 不包含自由的错误文案或密钥字段。
        let serialized = serde_json::to_string(&response).expect("serialize probe response");
        assert!(!serialized.contains("sk-test"));
        assert!(!serialized.contains("do not expose"));
        assert!(!serialized.contains("message"));
        assert!(!serialized.contains("apiKey"));
    }

    #[test]
    fn unconfigured_models_response_is_explicit_and_has_no_provider() {
        let payload = ModelsResponse::not_configured();
        assert!(!payload.configured);
        assert!(payload.provider.is_none());
        assert_eq!(payload.reason, Some(MODELS_REASON_NOT_CONFIGURED));
    }
}
