//! 按认证用户 + 租户隔离的 Agent Profiles HTTP API 与真实单次运行接缝。
//!
//! 当前切片的能力：
//! - `GET|POST /v1/agents`：分页列出（`q` / `enabled` / `limit` / `offset`，`q` 为名称 /
//!   描述关键词过滤）与创建；
//! - `GET|PATCH|DELETE /v1/agents/{id}`：读取、局部更新（含启停）与删除；
//! - `POST /v1/agents/{id}/run`：用当前用户**自己的、已启用的** Profile 发起一次真实的
//!   Agent 回合：新建一个归属该用户的会话、追加用户消息，并把 Profile 的 `instructions`
//!   作为一条临时 `system` 消息交给真实 Provider；返回新会话与回合结果。
//! - Profile 的 `model` 真正参与 Provider 选择：非空时只使用提供该模型名的启用 Provider
//!   （优先默认 Provider，其次按注册表顺序），请求发送 Profile 选择的模型名；没有匹配时
//!   稳定失败（503 `provider_unavailable`），不静默改用默认 Provider 或其它模型。`model`
//!   为空/未设置时沿用既有默认 Provider 解析（注册表默认优先，其次旧环境变量 Provider）。
//! - Profile 的 `tools` 真正作为本回合的工具白名单：非空时只保留名单内且已注册、未被用户
//!   停用的工具；名单里的未知名字不会凭空注册工具，模型硬调用被拒（`unknown tool`）。
//!   **空列表表示不按 Profile 收窄工具集**（保持既有“空工具=沿用运行时全部可用工具”的
//!   产品行为），用户停用偏好、角色 / API Key 的 `tools:execute` 权限仍照常生效。
//!
//! 权限沿用 `rbac`：读取要求 `chat:read`，创建 / 更新 / 删除 / 运行要求 `chat:write`。
//! 作用域只来自已认证 [`AuthUser::id`] + [`AuthUser::tenant_id`]；未知或他人的 id 一律 404
//! （不泄漏存在性）；停用自己的 Profile 可以保存但不能运行（409）；重名 / 运行并发冲突 409；
//! 输入非法 400；存储未注入或失败 500；未注入 Provider 503。所有错误只包含固定错误码与文案。
//!
//! **未实现 / 不伪装**：
//! - `visibility` 只支持 `private`，没有 team / public 可见性；
//! - run 是同步阻塞式的一次性运行（与 Chat 的 `POST /v1/sessions/{id}/turns` 同一执行链），
//!   不绑定会话：Profile 指令只对本次 run 生效；没有异步任务、取消端点、运行历史、重试或
//!   流式 run。后续在 Chat 中继续该会话不会自动带上 Profile 指令；
//! - Profile 的 `instructions` 是不可信文本，只会作为 system 消息交给模型，绝不会被当作
//!   代码、脚本或命令执行。

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};

use chiron_store::{
    AGENT_DEFAULT_PAGE_LIMIT, AGENT_PAGE_MAX_LIMIT, AgentOwner, AgentPage, AgentProfile,
    AgentQuery, AgentUpdate, AgentVisibility, NewAgent, SqliteStore, StoreError,
};

use crate::AppState;
use crate::agent::{TurnFailure, TurnProfile, TurnResponse, execute_turn_with_profile};
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_NOT_FOUND, ERROR_CODE_PROVIDER_UNAVAILABLE,
    ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_NOT_FOUND,
    ERROR_MESSAGE_PROVIDER_UNAVAILABLE, MESSAGE_CONTENT_MAX_BYTES,
};
use crate::error::error_response;
use crate::provider_registry::{ProviderResolveError, resolve_profile_provider};
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission,
    require_turn_permission, success_json,
};
use crate::session::{MessageOutcome, NewSession};

pub use chiron_store::{
    AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES, AGENT_MODEL_MAX_CHARS,
    AGENT_NAME_MAX_CHARS, AGENT_SEARCH_MAX_CHARS, AGENT_SEARCH_MAX_TERMS,
    AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT, AGENT_VISIBILITY_PRIVATE,
    AVAILABLE_AGENT_VISIBILITIES,
};

/// Agent 路由前缀（与知识库 / 记忆 / 技能一样固定在网关内，不开放为配置）。
pub const AGENTS_PATH: &str = "/v1/agents";
/// 与已有 Agent 重名时的错误码（HTTP 409）。
pub const ERROR_CODE_AGENT_CONFLICT: &str = "conflict";
/// Agent 输入非法时的文案（HTTP 400，错误码沿用 `bad_request`）。
pub const ERROR_MESSAGE_INVALID_AGENT: &str = "agent is invalid";
/// Agent 列表 / 查询参数非法时的文案（HTTP 400）。
pub const ERROR_MESSAGE_INVALID_AGENT_QUERY: &str = "agent query parameters are invalid";
/// Agent 重名冲突时的文案（HTTP 409）。
pub const ERROR_MESSAGE_AGENT_CONFLICT: &str = "agent name already exists";
/// 对自己的已停用 Agent 发起运行时的错误码（HTTP 409）。
pub const ERROR_CODE_AGENT_DISABLED: &str = "agent_disabled";
/// 对自己的已停用 Agent 发起运行时的文案（HTTP 409）。
pub const ERROR_MESSAGE_AGENT_DISABLED: &str = "agent is disabled";
/// 运行请求的用户消息非法时的文案（HTTP 400）。
pub const ERROR_MESSAGE_INVALID_AGENT_RUN: &str = "agent run message is invalid";

/// 一次 Agent 存储操作的结果分类。
///
/// 与 [`Result`] 分开是因为路由需要区分“未找到（404）”“输入非法（400）”“冲突（409）”与
/// “存储未注入 / 失败（500）”；401 / 403 已由 `require_permission` 在调用存储前处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome<T> {
    /// 操作成功，附带结果。
    Success(T),
    /// 目标不存在，或不属于当前认证用户 + 租户；路由返回 404（不泄漏存在性）。
    NotFound,
    /// 输入不符合约束（空白 / 超长 / 非法分页或查询等）；路由返回 400。
    Invalid,
    /// 同一作用域内重名；路由返回 409，已有数据保持不变。
    Conflict,
    /// 存储未注入、执行失败或数据损坏；路由返回 500（fail-closed）。
    Unavailable,
}

/// 读取与写入当前认证用户 + 租户的 Agent Profiles。
///
/// 实现必须线程安全（由 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享），必须自行校验
/// `user.id` 非空与 `user.tenant_id` 为正，且所有读写都只能使用传入的 `user` 作用域。
pub trait AgentStore: Send + Sync {
    /// 分页列出 / 关键词过滤当前用户的 Agent。
    fn try_list_agents(&self, user: &AuthUser, query: &AgentQuery) -> AgentOutcome<AgentPage>;

    /// 为当前用户创建 Agent；重名返回 `Conflict`。
    fn try_create_agent(&self, user: &AuthUser, new: NewAgent) -> AgentOutcome<AgentProfile>;

    /// 读取当前用户的一个 Agent；不存在或属于他人返回 `NotFound`。
    fn try_get_agent(&self, user: &AuthUser, id: &str) -> AgentOutcome<AgentProfile>;

    /// 局部更新当前用户的一个 Agent；空更新 `Invalid`，重名 `Conflict`，不存在 `NotFound`。
    fn try_update_agent(
        &self,
        user: &AuthUser,
        id: &str,
        update: AgentUpdate,
    ) -> AgentOutcome<AgentProfile>;

    /// 删除当前用户的一个 Agent；不存在或属于他人返回 `NotFound`。
    fn try_delete_agent(&self, user: &AuthUser, id: &str) -> AgentOutcome<()>;
}

/// SQLite 支撑的 [`AgentStore`]；所有操作都委托给 `chiron-store` 的作用域仓储。
pub struct SqliteAgentStore {
    store: Arc<SqliteStore>,
}

impl SqliteAgentStore {
    /// 用已打开并迁移的 SQLite 存储构造。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }
}

fn outcome_from_store_error<T>(error: StoreError) -> AgentOutcome<T> {
    match error {
        StoreError::InvalidInput(_) => AgentOutcome::Invalid,
        StoreError::NotFound { .. } => AgentOutcome::NotFound,
        StoreError::Conflict(_) => AgentOutcome::Conflict,
        StoreError::Sqlite(_)
        | StoreError::Json(_)
        | StoreError::Io(_)
        | StoreError::LockPoisoned
        | StoreError::UnsupportedSchema { .. } => AgentOutcome::Unavailable,
    }
}

impl AgentStore for SqliteAgentStore {
    fn try_list_agents(&self, user: &AuthUser, query: &AgentQuery) -> AgentOutcome<AgentPage> {
        let owner = AgentOwner::new(user.id.clone(), user.tenant_id);
        match self.store.list_agents(&owner, query) {
            Ok(page) => AgentOutcome::Success(page),
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_create_agent(&self, user: &AuthUser, new: NewAgent) -> AgentOutcome<AgentProfile> {
        let owner = AgentOwner::new(user.id.clone(), user.tenant_id);
        match self.store.create_agent(&owner, new) {
            Ok(profile) => AgentOutcome::Success(profile),
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_get_agent(&self, user: &AuthUser, id: &str) -> AgentOutcome<AgentProfile> {
        let owner = AgentOwner::new(user.id.clone(), user.tenant_id);
        match self.store.get_agent(&owner, id) {
            Ok(Some(profile)) => AgentOutcome::Success(profile),
            Ok(None) => AgentOutcome::NotFound,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_update_agent(
        &self,
        user: &AuthUser,
        id: &str,
        update: AgentUpdate,
    ) -> AgentOutcome<AgentProfile> {
        let owner = AgentOwner::new(user.id.clone(), user.tenant_id);
        match self.store.update_agent(&owner, id, update) {
            Ok(Some(profile)) => AgentOutcome::Success(profile),
            Ok(None) => AgentOutcome::NotFound,
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_delete_agent(&self, user: &AuthUser, id: &str) -> AgentOutcome<()> {
        let owner = AgentOwner::new(user.id.clone(), user.tenant_id);
        match self.store.delete_agent(&owner, id) {
            Ok(true) => AgentOutcome::Success(()),
            Ok(false) => AgentOutcome::NotFound,
            Err(error) => outcome_from_store_error(error),
        }
    }
}

// ---------------------------------------------------------------------------
// 请求 / 响应体
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAgentRequest {
    name: String,
    #[serde(default)]
    description: Option<String>,
    instructions: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateAgentRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    instructions: Option<String>,
    /// 缺失 = 保持不变；`null` = 清除；字符串 = 设置。
    #[serde(default, deserialize_with = "double_option_string")]
    model: Option<Option<String>>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    visibility: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunAgentRequest {
    message: String,
}

/// `POST /v1/agents/{id}/run` 的 `data`：新会话 + 本次真实回合结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunResponse {
    /// 为本次运行新建并归属当前用户的会话 id。
    pub session_id: String,
    /// 使用的 Agent Profile id。
    pub agent_id: String,
    /// 使用的 Agent Profile 名称（创建会话时也用作标题）。
    pub agent_name: String,
    /// 真实回合结果（与 `POST /v1/sessions/{id}/turns` 的 `data` 同形）。
    pub turn: TurnResponse,
}

// ---------------------------------------------------------------------------
// 响应辅助与参数校验
// ---------------------------------------------------------------------------

/// 区分“字段缺失”（默认 `None`）与“显式 `null`”（`Some(None)`）。
fn double_option_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn bad_request(message: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

fn invalid_agent() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_AGENT)
}

fn invalid_query() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_AGENT_QUERY)
}

fn invalid_run() -> Response {
    bad_request(ERROR_MESSAGE_INVALID_AGENT_RUN)
}

fn agent_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

fn agent_conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_AGENT_CONFLICT,
        ERROR_MESSAGE_AGENT_CONFLICT,
    )
}

fn agent_disabled() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_AGENT_DISABLED,
        ERROR_MESSAGE_AGENT_DISABLED,
    )
}

fn provider_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_PROVIDER_UNAVAILABLE,
        ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
    )
}

fn invalid_request_body() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_REQUEST_BODY,
    )
}

/// 解析 `limit` / `offset`：默认 20，`limit` 必须在 `1..=100`，`offset` 为非负整数。
fn parse_pagination(params: &HashMap<String, String>) -> Result<(u32, u32), Response> {
    let limit = match params.get("limit") {
        None => AGENT_DEFAULT_PAGE_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=AGENT_PAGE_MAX_LIMIT).contains(&value) => value,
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

/// 可选的 `q`：缺失或全空白视为不过滤；否则交给存储校验长度 / 词数。
fn optional_search(params: &HashMap<String, String>) -> Option<&str> {
    params
        .get("q")
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty())
}

/// 可选的 `enabled=true|false`；其它值（含空串）返回 400。
fn optional_enabled(params: &HashMap<String, String>) -> Result<Option<bool>, Response> {
    match params.get("enabled").map(String::as_str) {
        None => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(_) => Err(invalid_query()),
    }
}

fn agent_update_from(request: UpdateAgentRequest) -> Result<AgentUpdate, Response> {
    let visibility = match request.visibility {
        Some(raw) => Some(AgentVisibility::parse(raw.trim()).ok_or_else(invalid_agent)?),
        None => None,
    };
    let update = AgentUpdate {
        name: request.name,
        description: request.description,
        instructions: request.instructions,
        model: request.model,
        tools: request.tools,
        enabled: request.enabled,
        visibility,
    };
    if update.is_empty() {
        return Err(invalid_agent());
    }
    Ok(update)
}

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

/// `GET /v1/agents?q=&enabled=&limit=&offset=`：分页列出当前用户的 Agent（需要 `chat:read`）。
pub(crate) async fn list_agents(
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
    let enabled = match optional_enabled(&params) {
        Ok(enabled) => enabled,
        Err(response) => return response,
    };
    let query = AgentQuery {
        search: optional_search(&params).map(str::to_owned),
        enabled,
        limit,
        offset,
    };
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    match store.try_list_agents(&user, &query) {
        AgentOutcome::Success(page) => success_json(StatusCode::OK, page),
        AgentOutcome::Invalid => invalid_query(),
        AgentOutcome::Unavailable | AgentOutcome::NotFound | AgentOutcome::Conflict => {
            internal_error()
        }
    }
}

/// `POST /v1/agents`：创建 Agent（需要 `chat:write`），成功 201。
pub(crate) async fn create_agent(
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
    let payload: CreateAgentRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    let new = NewAgent {
        name: payload.name,
        description: payload.description.unwrap_or_default(),
        instructions: payload.instructions,
        model: payload.model,
        tools: payload.tools.unwrap_or_default(),
        enabled: payload.enabled.unwrap_or(true),
    };
    match store.try_create_agent(&user, new) {
        AgentOutcome::Success(profile) => success_json(StatusCode::CREATED, profile),
        AgentOutcome::Invalid => invalid_agent(),
        AgentOutcome::Conflict => agent_conflict(),
        AgentOutcome::Unavailable | AgentOutcome::NotFound => internal_error(),
    }
}

/// `GET /v1/agents/{id}`：读取当前用户的一个 Agent（需要 `chat:read`）。
pub(crate) async fn get_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    match store.try_get_agent(&user, &id) {
        AgentOutcome::Success(profile) => success_json(StatusCode::OK, profile),
        AgentOutcome::NotFound => agent_not_found(),
        AgentOutcome::Invalid => invalid_agent(),
        AgentOutcome::Unavailable | AgentOutcome::Conflict => internal_error(),
    }
}

/// `PATCH /v1/agents/{id}`：局部更新或启停当前用户的一个 Agent（需要 `chat:write`）。
pub(crate) async fn update_agent(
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
    let payload: UpdateAgentRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(_) => return invalid_request_body(),
    };
    let update = match agent_update_from(payload) {
        Ok(update) => update,
        Err(response) => return response,
    };
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    match store.try_update_agent(&user, &id, update) {
        AgentOutcome::Success(profile) => success_json(StatusCode::OK, profile),
        AgentOutcome::NotFound => agent_not_found(),
        AgentOutcome::Invalid => invalid_agent(),
        AgentOutcome::Conflict => agent_conflict(),
        AgentOutcome::Unavailable => internal_error(),
    }
}

/// `DELETE /v1/agents/{id}`：删除当前用户的一个 Agent（需要 `chat:write`），成功 204。
pub(crate) async fn delete_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    match store.try_delete_agent(&user, &id) {
        AgentOutcome::Success(()) => StatusCode::NO_CONTENT.into_response(),
        AgentOutcome::NotFound => agent_not_found(),
        AgentOutcome::Invalid => invalid_agent(),
        AgentOutcome::Unavailable | AgentOutcome::Conflict => internal_error(),
    }
}

/// `POST /v1/agents/{id}/run`：用当前用户自己已启用的 Agent 发起一次真实回合。
///
/// 请求体只接受 `{"message":"..."}`。实现复用 Chat 的 turn 执行链
/// （[`execute_turn_with_profile`]）：会话、消息、回合、事件与终态都真实落库；
/// Profile 的 `instructions` 只作为本次请求的临时 system 消息，不写入消息历史；`model`
/// 决定 Provider/模型（见模块文档），`tools` 作为本回合注册表级白名单（空列表不额外限制）。
///
/// 状态码：
/// - 200：回合已结束，`data.turn.status` 为真实 `completed` / `failed` / `cancelled`；
/// - 400：请求体 / 消息非法，或（理论上的）没有用户消息；
/// - 401 / 403：未认证 / 缺少 `chat:write`（API Key 还需要 `tools:execute`）；
/// - 404：Agent 不存在或不属于当前用户 / 租户；
/// - 409 `agent_disabled`：自己的 Agent 已停用；409 `turn_conflict`：新建会话上出现并发回合；
/// - 413：请求体超过 `config.max_body_bytes`；
/// - 500：存储未注入 / 失败；
/// - 503 `provider_unavailable`：未注入 Agent/Provider、没有可用默认 Provider，或 Profile
///   指定的模型没有匹配的启用 Provider（不静默换模型，且在新建会话前失败）。
pub(crate) async fn run_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    // 运行 Agent 会执行工具并可能触发审批：API Key 需要 chat:write + tools:execute；
    // 登录会话令牌仍只需 chat:write。
    let user = match require_turn_permission(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: RunAgentRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.message.trim().is_empty() || payload.message.len() > MESSAGE_CONTENT_MAX_BYTES {
        return invalid_run();
    }
    let Some(store) = state.agents_store() else {
        return internal_error();
    };
    let profile = match store.try_get_agent(&user, &id) {
        AgentOutcome::Success(profile) => profile,
        AgentOutcome::NotFound => return agent_not_found(),
        AgentOutcome::Invalid => return invalid_agent(),
        AgentOutcome::Unavailable | AgentOutcome::Conflict => return internal_error(),
    };
    if !profile.enabled {
        return agent_disabled();
    }
    let Some(agent) = state.agent().cloned() else {
        return provider_unavailable();
    };
    // Provider 预检：在创建会话/写入用户消息之前确认本次 Profile 的模型选择可用。
    // 这样“指定 model 但无匹配 Provider”等失败不会留下没有回合的空会话，也不会触发
    // Provider 请求。真正执行时 execute_turn_with_profile 会按同一规则再次解析（防止
    // 预检与执行之间配置被修改；那时仍会稳定失败，只是可能留下空会话）。
    match resolve_profile_provider(&state, &agent, profile.model.as_deref()) {
        Ok(Some(_)) => {}
        Ok(None) if agent.has_fallback_provider() => {}
        Ok(None) => return provider_unavailable(),
        Err(ProviderResolveError::Store) => return internal_error(),
        Err(ProviderResolveError::Provider(_) | ProviderResolveError::NoProviderForModel) => {
            return provider_unavailable();
        }
    }
    // 新建会话归属当前用户（作用域只来自认证用户）。会话创建失败直接 500，不继续。
    let Some(session) = state.session_store().try_create(
        &user,
        NewSession {
            title: profile.name.clone(),
        },
    ) else {
        return internal_error();
    };
    match state
        .session_store()
        .try_append_user_message(&user, &session.id, &payload.message)
    {
        MessageOutcome::Ok(_) => {}
        MessageOutcome::NotFound => {
            // 理论上不会发生：会话刚创建。清理后按存储失败处理。
            state.session_store().delete(&user, &session.id);
            return internal_error();
        }
        MessageOutcome::Unavailable => {
            state.session_store().delete(&user, &session.id);
            return internal_error();
        }
    }
    let turn_profile = TurnProfile {
        instructions: profile.instructions.clone(),
        model: profile.model.clone(),
        tools: profile.tools.clone(),
    };
    match execute_turn_with_profile(&state, &user, &session.id, Some(&turn_profile)).await {
        Ok(turn) => success_json(
            StatusCode::OK,
            AgentRunResponse {
                session_id: session.id,
                agent_id: profile.id,
                agent_name: profile.name,
                turn,
            },
        ),
        Err(TurnFailure::SessionNotFound) => agent_not_found(),
        Err(TurnFailure::NoUserMessage) => invalid_run(),
        Err(TurnFailure::TurnConflict) => error_response(
            StatusCode::CONFLICT,
            crate::config::ERROR_CODE_TURN_CONFLICT,
            crate::config::ERROR_MESSAGE_TURN_CONFLICT,
        ),
        Err(TurnFailure::AgentUnavailable) => provider_unavailable(),
        Err(TurnFailure::ProviderUnavailable) => provider_unavailable(),
        Err(TurnFailure::StorageUnavailable) => internal_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_request_rejects_blank_and_oversized_messages() {
        // Mirrors the handler's validation predicate.
        for raw in ["", "   ", "\n\t"] {
            assert!(raw.trim().is_empty());
        }
        assert!(raw_ok(&"x".repeat(MESSAGE_CONTENT_MAX_BYTES)));
        assert!(!raw_ok(&"x".repeat(MESSAGE_CONTENT_MAX_BYTES + 1)));
    }

    fn raw_ok(raw: &str) -> bool {
        !raw.trim().is_empty() && raw.len() <= MESSAGE_CONTENT_MAX_BYTES
    }

    #[test]
    fn only_private_visibility_is_accepted() {
        assert!(AgentVisibility::parse("private").is_some());
        for raw in ["public", "team", "PRIVATE", "", " tenant "] {
            assert!(AgentVisibility::parse(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn pagination_defaults_and_bounds() {
        let empty = HashMap::new();
        assert_eq!(parse_pagination(&empty).expect("defaults"), (20, 0));
        let mut params = HashMap::new();
        params.insert("limit".to_owned(), "100".to_owned());
        params.insert("offset".to_owned(), "7".to_owned());
        assert_eq!(parse_pagination(&params).expect("bounds"), (100, 7));
        for (limit, offset) in [("0", "0"), ("101", "0"), ("x", "0"), ("20", "-1")] {
            let mut params = HashMap::new();
            params.insert("limit".to_owned(), limit.to_owned());
            params.insert("offset".to_owned(), offset.to_owned());
            assert!(parse_pagination(&params).is_err(), "{limit}/{offset}");
        }
    }

    #[test]
    fn enabled_filter_only_accepts_lowercase_booleans() {
        let mut params = HashMap::new();
        assert_eq!(optional_enabled(&params).expect("absent"), None);
        params.insert("enabled".to_owned(), "true".to_owned());
        assert_eq!(optional_enabled(&params).expect("true"), Some(true));
        params.insert("enabled".to_owned(), "false".to_owned());
        assert_eq!(optional_enabled(&params).expect("false"), Some(false));
        for raw in ["TRUE", "1", "yes", ""] {
            params.insert("enabled".to_owned(), raw.to_owned());
            assert!(optional_enabled(&params).is_err(), "{raw}");
        }
    }

    #[test]
    fn update_accepts_model_clear_and_rejects_empty_updates() {
        let update = agent_update_from(UpdateAgentRequest {
            model: Some(None),
            ..UpdateAgentRequest::default()
        })
        .expect("model clear is a real update");
        assert!(matches!(update.model, Some(None)));
        assert!(agent_update_from(UpdateAgentRequest::default()).is_err());
        let request = UpdateAgentRequest {
            visibility: Some("public".to_owned()),
            ..UpdateAgentRequest::default()
        };
        assert!(agent_update_from(request).is_err());
    }
}
