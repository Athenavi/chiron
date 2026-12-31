//! MCP server 插件配置（admin）与 Agent 回合的真实 MCP 接线。
//!
//! # 管理接口
//!
//! 全部配置路由只接受**交互式登录会话**，并要求当前角色拥有 `admin:write`；有效 API Key
//! 一律 403（API Key 白名单永久排除管理权限）。配置按租户隔离，跨租户读写表现为 404。
//!
//! - `GET /v1/plugins/mcp`：列出当前租户的 server 配置（`env` 只含变量名）；
//! - `POST /v1/plugins/mcp`：创建（201）；重复 id 409；
//! - `GET /v1/plugins/mcp/{id}`：读取一条；不存在或属于其他租户 404；
//! - `PUT /v1/plugins/mcp/{id}`：全量替换；请求体可省略 `id`，若给出必须与路径一致；
//! - `DELETE /v1/plugins/mcp/{id}`：删除（204）；
//! - `GET /v1/plugins/mcp/{id}/status`：真实 `McpToolset::statuses` 快照，**不**触发连接；
//! - `GET /v1/plugins/mcp/{id}/health`：触发一次懒发现，再返回真实状态；
//! - `GET /v1/plugins/mcp/{id}/tools`：触发真实 `list_capabilities`，返回工具清单与状态。
//!
//! 所有查询型接口在返回前都会 `shutdown` 自己创建的 `McpToolset`，不会遗留子进程。
//!
//! # 环境变量
//!
//! 配置只保存环境变量**名称**。创建/更新时只检查该名称在当前进程中是否存在，不读取值；
//! 回合启动时才按名称取值注入子进程，并把值加入引擎的错误脱敏列表。值不落库、不进入
//! 审计、不进入任何 HTTP 响应。
//!
//! # 回合接线
//!
//! [`prepare_turn_mcp`] 按当前租户启用中的 server 配置、当前用户角色（`tools:execute`）与
//! 工具启停偏好构造 `McpServerCatalog` 与 **显式** 的 `McpAllowlist::servers([...])`
//! （绝不使用 `all()`）。用户停用的 `mcp:<server>/<tool>` 会被加入该 server 的
//! `disabled_tools`；`use_mcp` 本身被停用时不注册 provider。`McpToolProvider` 以
//! `requires_approval = false` 注册（逐次调用的审批由注入的 `McpApprovalGate` 在工具内部
//! 负责），模型只看到稳定的 `use_mcp` 入口。**每次** MCP 调用都必须审批；旧配置值
//! `allow_annotated_read_only` 仍可提交以兼容客户端，但写入时归一化为 `require_for_all`，
//! 且历史行也被当作 `require_for_all`，服务端 `readOnlyHint` 不参与豁免。每个回合的
//! `McpToolset` 在回合结束时显式 `shutdown`（失败/异常路径由 Drop 兜底），进程不会跨回合存活。
//!
//! MCP 适配层的审计事件（只含元数据）在回合收尾时写入现有 `audit_events` 表；
//! 写入失败只记录不含细节的日志，不改变回合结果。

use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chiron_engine::mcp::{
    DEFAULT_CALL_TIMEOUT, DEFAULT_MAX_FRAME_BYTES, DEFAULT_MAX_IN_FLIGHT, DEFAULT_MAX_TOOLS,
    DEFAULT_MAX_TOOLS_LIST_PAGES, DEFAULT_MAX_TOTAL_OUTPUT_BYTES, DEFAULT_REQUEST_TIMEOUT,
    DEFAULT_SHUTDOWN_TIMEOUT,
};
use chiron_engine::{
    MCP_DEFAULT_MAX_RESULT_CHARS, MCP_TOOL_PROXY_NAME, McpAllowlist, McpApprovalGate,
    McpApprovalPolicy, McpAuditEvent, McpAuditSink, McpCapabilityListing, McpClientConfig,
    McpServerCatalog, McpServerConfig, McpServerPhase, McpServerStatus, McpToolProvider,
    McpToolset, McpToolsetConfig, ToolRegistry,
};
use chiron_store::{
    AUDIT_TARGET_MCP_SERVER, MCP_APPROVAL_ALLOW_ANNOTATED_READ_ONLY, MCP_APPROVAL_REQUIRE_FOR_ALL,
    McpServerInput, McpServerRecord, NewAuditEvent, SqliteStore, StoreError,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_NOT_FOUND,
    ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS, ERROR_MESSAGE_NOT_FOUND,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_authenticated, success_json,
};

/// 配置集合路径。
pub const MCP_PLUGINS_PATH: &str = "/v1/plugins/mcp";
/// 单条配置路径模板。
pub const MCP_PLUGIN_ITEM_PATH: &str = "/v1/plugins/mcp/{id}";
/// 状态查询路径模板。
pub const MCP_PLUGIN_STATUS_PATH: &str = "/v1/plugins/mcp/{id}/status";
/// 健康检查路径模板。
pub const MCP_PLUGIN_HEALTH_PATH: &str = "/v1/plugins/mcp/{id}/health";
/// 工具清单路径模板。
pub const MCP_PLUGIN_TOOLS_PATH: &str = "/v1/plugins/mcp/{id}/tools";
/// 未注入 SQLite MCP 存储时的错误码。
pub const ERROR_CODE_MCP_STORE_UNAVAILABLE: &str = "mcp_store_unavailable";
/// 未注入 SQLite MCP 存储时的文案。
pub const ERROR_MESSAGE_MCP_STORE_UNAVAILABLE: &str = "MCP plugin storage is not available";
/// 配置校验失败时的错误码。
pub const ERROR_CODE_INVALID_MCP_SERVER: &str = "invalid_mcp_server";
/// 配置校验失败时的文案。
pub const ERROR_MESSAGE_INVALID_MCP_SERVER: &str = "MCP server configuration is invalid";
/// 重复 id / 超出数量上限时的错误码。
pub const ERROR_CODE_MCP_SERVER_CONFLICT: &str = "mcp_server_conflict";
/// 重复 id / 超出数量上限时的文案。
pub const ERROR_MESSAGE_MCP_SERVER_CONFLICT: &str = "an MCP server with this id already exists";
/// 不存在的错误文案复用 `not_found`。

/// 单个回合的 MCP 审计缓冲上限；超过后不再记录，避免异常输入导致无界内存。
const MAX_TURN_MCP_AUDIT_EVENTS: usize = 4096;

/// MCP server 配置的 HTTP 视图；**不包含**环境变量值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerView {
    /// server id。
    pub id: String,
    /// 可执行文件绝对路径。
    pub program: String,
    /// argv。
    pub args: Vec<String>,
    /// 环境变量名称引用（不是值）。
    pub env: Vec<String>,
    /// 是否启用。
    pub enabled: bool,
    /// 工具白名单。
    pub enabled_tools: Vec<String>,
    /// 工具黑名单。
    pub disabled_tools: Vec<String>,
    /// 审批策略。
    pub approval_policy: String,
    /// `initialize` / `tools/list` 超时（毫秒）。
    pub request_timeout_ms: u64,
    /// `tools/call` 超时（毫秒）。
    pub call_timeout_ms: u64,
    /// 关闭等待时长（毫秒）。
    pub shutdown_timeout_ms: u64,
    /// stdout 单帧字节上限。
    pub max_frame_bytes: u64,
    /// stdout 累计输出字节上限。
    pub max_total_output_bytes: u64,
    /// 同时在途请求上限。
    pub max_in_flight: u64,
    /// `tools/list` 最多翻页数。
    pub max_tools_list_pages: u64,
    /// `tools/list` 最多接受的工具数。
    pub max_tools: u64,
    /// 返回给模型的结果字符上限。
    pub max_result_chars: u64,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl From<&McpServerRecord> for McpServerView {
    fn from(record: &McpServerRecord) -> Self {
        Self {
            id: record.id.clone(),
            program: record.program.clone(),
            args: record.args.clone(),
            env: record.env.clone(),
            enabled: record.enabled,
            enabled_tools: record.enabled_tools.clone(),
            disabled_tools: record.disabled_tools.clone(),
            approval_policy: record.approval_policy.clone(),
            request_timeout_ms: record.request_timeout_ms,
            call_timeout_ms: record.call_timeout_ms,
            shutdown_timeout_ms: record.shutdown_timeout_ms,
            max_frame_bytes: record.max_frame_bytes,
            max_total_output_bytes: record.max_total_output_bytes,
            max_in_flight: record.max_in_flight,
            max_tools_list_pages: record.max_tools_list_pages,
            max_tools: record.max_tools,
            max_result_chars: record.max_result_chars,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// 集合列表响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerListResponse {
    /// 当前租户的全部 server（按 id 升序）。
    pub servers: Vec<McpServerView>,
}

/// 状态 / 健康视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatusView {
    /// server id。
    pub id: String,
    /// 引擎的真实阶段字符串：`disabled` / `idle` / `running` / `unavailable` / `stopped` / `shutdown`。
    pub phase: &'static str,
    /// 不可用原因（已脱敏）。
    pub error: Option<String>,
}

/// 工具清单里的一个工具。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolView {
    /// 服务端本地工具名。
    pub name: String,
    /// 完整能力 id `mcp:<server>/<tool>`。
    pub capability: String,
    /// 受控描述。
    pub description: String,
    /// 输入 schema。
    pub input_schema: Value,
    /// 服务端只读提示（不是安全依据）。
    pub read_only: bool,
    /// 服务端破坏性提示。
    pub destructive: bool,
    /// 调用前是否需要审批（当前策略下恒为 true；服务端注解不参与判定）。
    pub requires_approval: bool,
}

/// 工具清单响应（包含触发懒发现后的真实状态）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolsView {
    /// server id。
    pub id: String,
    /// 发现后的真实阶段。
    pub phase: &'static str,
    /// 不可用原因。
    pub error: Option<String>,
    /// 当前允许且已发现的工具。
    pub tools: Vec<McpToolView>,
}

impl McpServerStatusView {
    fn from_status(status: &McpServerStatus) -> Self {
        Self {
            id: status.server.clone(),
            phase: phase_str(status.phase),
            error: status.error.as_ref().map(|error| error.to_string()),
        }
    }
}

fn phase_str(phase: McpServerPhase) -> &'static str {
    match phase {
        McpServerPhase::Disabled => "disabled",
        McpServerPhase::Idle => "idle",
        McpServerPhase::Running => "running",
        McpServerPhase::Unavailable => "unavailable",
        McpServerPhase::Stopped => "stopped",
        McpServerPhase::Shutdown => "shutdown",
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct McpServerRequest {
    #[serde(default)]
    id: Option<String>,
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    enabled_tools: Vec<String>,
    #[serde(default)]
    disabled_tools: Vec<String>,
    #[serde(default)]
    approval_policy: Option<String>,
    #[serde(default)]
    request_timeout_ms: Option<u64>,
    #[serde(default)]
    call_timeout_ms: Option<u64>,
    #[serde(default)]
    shutdown_timeout_ms: Option<u64>,
    #[serde(default)]
    max_frame_bytes: Option<u64>,
    #[serde(default)]
    max_total_output_bytes: Option<u64>,
    #[serde(default)]
    max_in_flight: Option<u64>,
    #[serde(default)]
    max_tools_list_pages: Option<u64>,
    #[serde(default)]
    max_tools: Option<u64>,
    #[serde(default)]
    max_result_chars: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn script_extension_blocked(program: &str) -> bool {
    let extension = Path::new(program)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        extension.as_deref(),
        Some("bat" | "cmd" | "ps1" | "vbs" | "js" | "wsf" | "sh" | "bash" | "zsh" | "fish")
    )
}

/// 与引擎 `McpClientConfig::validate` 对齐的启动前校验（引擎的校验是私有的；这里在配置
/// 写入时先拒绝明显非法的路径与脚本，运行时客户端仍会再次校验）。
fn validate_program(program: &str) -> Result<(), ()> {
    if program.is_empty()
        || program.contains('\0')
        || program.chars().count() > chiron_store::MCP_PROGRAM_MAX_CHARS
        || !Path::new(program).is_absolute()
        || script_extension_blocked(program)
    {
        return Err(());
    }
    Ok(())
}

fn dedupe_preserving_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

impl McpServerRequest {
    fn into_input(self, id: String) -> Result<McpServerInput, &'static str> {
        let program = self.program.trim().to_owned();
        validate_program(&program).map_err(|()| "program must be an absolute executable path")?;
        let args = self.args;
        let env = dedupe_preserving_order(
            self.env
                .into_iter()
                .map(|name| name.trim().to_owned())
                .collect(),
        );
        for name in &env {
            if !chiron_store::is_valid_env_name(name) {
                return Err("env must contain environment variable names, not values");
            }
            // 只检查名称是否存在；不读取、不保存值。
            if std::env::var_os(name).is_none() {
                return Err("env references an environment variable that does not exist");
            }
        }
        let enabled_tools = dedupe_preserving_order(
            self.enabled_tools
                .into_iter()
                .map(|tool| tool.trim().to_owned())
                .collect(),
        );
        let disabled_tools = dedupe_preserving_order(
            self.disabled_tools
                .into_iter()
                .map(|tool| tool.trim().to_owned())
                .collect(),
        );
        let approval_policy = match self.approval_policy.as_deref() {
            None | Some(MCP_APPROVAL_REQUIRE_FOR_ALL) => MCP_APPROVAL_REQUIRE_FOR_ALL.to_owned(),
            // 兼容旧客户端：接受该字段，但绝不据此豁免审批；落库时归一化为 require_for_all，
            // 让读回配置与真实行为一致。服务端 readOnlyHint 不再参与批准决策。
            Some(MCP_APPROVAL_ALLOW_ANNOTATED_READ_ONLY) => {
                warn!(
                    "legacy MCP approvalPolicy allow_annotated_read_only is normalized to require_for_all"
                );
                MCP_APPROVAL_REQUIRE_FOR_ALL.to_owned()
            }
            Some(_) => {
                return Err("approvalPolicy must be require_for_all or allow_annotated_read_only");
            }
        };
        let input = McpServerInput {
            id,
            program,
            args,
            env,
            enabled: self.enabled,
            enabled_tools,
            disabled_tools,
            approval_policy,
            request_timeout_ms: self
                .request_timeout_ms
                .unwrap_or_else(|| millis(DEFAULT_REQUEST_TIMEOUT)),
            call_timeout_ms: self
                .call_timeout_ms
                .unwrap_or_else(|| millis(DEFAULT_CALL_TIMEOUT)),
            shutdown_timeout_ms: self
                .shutdown_timeout_ms
                .unwrap_or_else(|| millis(DEFAULT_SHUTDOWN_TIMEOUT)),
            max_frame_bytes: self
                .max_frame_bytes
                .unwrap_or(DEFAULT_MAX_FRAME_BYTES as u64),
            max_total_output_bytes: self
                .max_total_output_bytes
                .unwrap_or(DEFAULT_MAX_TOTAL_OUTPUT_BYTES as u64),
            max_in_flight: self.max_in_flight.unwrap_or(DEFAULT_MAX_IN_FLIGHT as u64),
            max_tools_list_pages: self
                .max_tools_list_pages
                .unwrap_or(DEFAULT_MAX_TOOLS_LIST_PAGES as u64),
            max_tools: self.max_tools.unwrap_or(DEFAULT_MAX_TOOLS as u64),
            max_result_chars: self
                .max_result_chars
                .unwrap_or(MCP_DEFAULT_MAX_RESULT_CHARS as u64),
        };
        chiron_store::validate_mcp_server_input(&input)
            .map_err(|_| "MCP server configuration is invalid")?;
        Ok(input)
    }
}

/// 只允许交互式登录会话，并要求 `admin:write`。有效 API Key 由 `require_authenticated`
/// 直接 403；角色不足也 403。
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<AuthUser, Response> {
    let user = require_authenticated(state, headers)?;
    if !rbac::can(&user.role, rbac::PERM_ADMIN_WRITE) {
        return Err(error_response(
            StatusCode::FORBIDDEN,
            ERROR_CODE_FORBIDDEN,
            ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS,
        ));
    }
    Ok(user)
}

fn admin_store(state: &AppState) -> Result<Arc<SqliteStore>, Response> {
    state.mcp_server_store().cloned().ok_or_else(|| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_MCP_STORE_UNAVAILABLE,
            ERROR_MESSAGE_MCP_STORE_UNAVAILABLE,
        )
    })
}

fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

fn invalid_config() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_INVALID_MCP_SERVER,
        ERROR_MESSAGE_INVALID_MCP_SERVER,
    )
}

fn bad_request(message: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

fn conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_MCP_SERVER_CONFLICT,
        ERROR_MESSAGE_MCP_SERVER_CONFLICT,
    )
}

fn store_failure(error: StoreError) -> Response {
    match error {
        StoreError::InvalidInput(_) => invalid_config(),
        StoreError::Conflict(_) => conflict(),
        StoreError::NotFound { .. } => not_found(),
        StoreError::Sqlite(_)
        | StoreError::Json(_)
        | StoreError::Io(_)
        | StoreError::LockPoisoned
        | StoreError::UnsupportedSchema { .. } => internal_error(),
    }
}

/// `GET /v1/plugins/mcp`。
pub(crate) async fn list_mcp_servers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_mcp_servers(user.tenant_id) {
        Ok(servers) => success_json(
            StatusCode::OK,
            McpServerListResponse {
                servers: servers.iter().map(McpServerView::from).collect(),
            },
        ),
        Err(error) => store_failure(error),
    }
}

/// `GET /v1/plugins/mcp/{id}`。
pub(crate) async fn get_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_mcp_server(user.tenant_id, &id) {
        Ok(Some(record)) => success_json(StatusCode::OK, McpServerView::from(&record)),
        Ok(None) => not_found(),
        Err(error) => store_failure(error),
    }
}

/// `POST /v1/plugins/mcp`。
pub(crate) async fn create_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: McpServerRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(id) = payload.id.clone() else {
        return bad_request("id is required");
    };
    let input = match payload.into_input(id) {
        Ok(input) => input,
        Err(message) => return bad_request(message),
    };
    match store.create_mcp_server(user.tenant_id, &user.id, &input) {
        Ok(record) => success_json(StatusCode::CREATED, McpServerView::from(&record)),
        Err(error) => store_failure(error),
    }
}

/// `PUT /v1/plugins/mcp/{id}`。
pub(crate) async fn update_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: McpServerRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.id.as_deref().is_some_and(|body_id| body_id != id) {
        return bad_request("id in body must match the path");
    }
    let input = match payload.into_input(id) {
        Ok(input) => input,
        Err(message) => return bad_request(message),
    };
    match store.update_mcp_server(user.tenant_id, &user.id, &input) {
        Ok(record) => success_json(StatusCode::OK, McpServerView::from(&record)),
        Err(error) => store_failure(error),
    }
}

/// `DELETE /v1/plugins/mcp/{id}`。
pub(crate) async fn delete_mcp_server(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_mcp_server(user.tenant_id, &user.id, &id) {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => store_failure(error),
    }
}

// ---------------------------------------------------------------------------
// 状态 / 健康 / 工具清单
// ---------------------------------------------------------------------------

fn policy(_record: &McpServerRecord) -> McpApprovalPolicy {
    // 历史行可能仍存着 allow_annotated_read_only；服务端注解不可信，两种落库值一律映射为
    // RequireForAll。新写入已在 McpServerRequest::into_input 中归一化。
    McpApprovalPolicy::RequireForAll
}

fn user_disabled_tools_for_server(disabled_tools: &[String], server: &str) -> BTreeSet<String> {
    let prefix = format!("mcp:{server}/");
    disabled_tools
        .iter()
        .filter_map(|name| name.strip_prefix(&prefix))
        .filter(|tool| chiron_store::is_valid_mcp_tool_name(tool))
        .map(str::to_owned)
        .collect()
}

/// 把一条落库配置转换成一个引擎 server 配置。环境变量在此刻才按名称取值；缺少任何一个
/// 引用的变量时返回 `Ok(None)`（该 server 本次不启动，不改变其他 server）。
fn build_server_config(
    record: &McpServerRecord,
    user_disabled: &BTreeSet<String>,
    secrets: &mut Vec<String>,
) -> Result<Option<McpServerConfig>, ()> {
    validate_program(&record.program)?;
    let mut client = McpClientConfig::new(&record.program).with_args(record.args.clone());
    for name in &record.env {
        if !chiron_store::is_valid_env_name(name) {
            return Err(());
        }
        let Some(value) = std::env::var_os(name) else {
            warn!(
                server = %record.id,
                "required MCP environment variable is not available; server skipped for this call"
            );
            return Ok(None);
        };
        let Some(value) = value.to_str() else {
            return Ok(None);
        };
        if !value.is_empty() && !secrets.iter().any(|existing| existing == value) {
            secrets.push(value.to_owned());
        }
        client = client.with_env(name, value);
    }
    let request_timeout = Duration::from_millis(record.request_timeout_ms);
    let call_timeout = Duration::from_millis(record.call_timeout_ms);
    let shutdown_timeout = Duration::from_millis(record.shutdown_timeout_ms);
    if request_timeout.is_zero() || call_timeout.is_zero() || shutdown_timeout.is_zero() {
        return Err(());
    }
    client = client
        .with_request_timeout(request_timeout)
        .with_call_timeout(call_timeout)
        .with_shutdown_timeout(shutdown_timeout)
        .with_max_frame_bytes(usize::try_from(record.max_frame_bytes).map_err(|_| ())?)
        .with_max_total_output_bytes(
            usize::try_from(record.max_total_output_bytes).map_err(|_| ())?,
        )
        .with_max_in_flight(usize::try_from(record.max_in_flight).map_err(|_| ())?)
        .with_max_tools_list_pages(usize::try_from(record.max_tools_list_pages).map_err(|_| ())?)
        .with_max_tools(usize::try_from(record.max_tools).map_err(|_| ())?);
    let mut disabled: BTreeSet<String> = record.disabled_tools.iter().cloned().collect();
    disabled.extend(user_disabled.iter().cloned());
    let config = McpServerConfig::new(record.id.clone(), client)
        .with_enabled(record.enabled)
        .with_enabled_tools(record.enabled_tools.clone())
        .with_disabled_tools(disabled)
        .with_approval(policy(record));
    // 显式白名单如果全部被禁用，就没有任何可暴露工具：本次不暴露该 server。
    if !config.enabled_tools.is_empty()
        && config
            .enabled_tools
            .iter()
            .all(|tool| !config.tool_allowed(tool))
    {
        return Ok(None);
    }
    Ok(Some(config))
}

struct CatalogBuild {
    catalog: McpServerCatalog,
    eligible: Vec<String>,
    secrets: Vec<String>,
    max_result_chars: usize,
}

/// 构造当前租户的 server 目录与候选白名单。`only` 限定只构造一个 server（管理查询用）。
/// `respect_user_prefs` 为真时应用用户对 `mcp:<server>/<tool>` 的启停偏好。
fn build_catalog(
    records: &[McpServerRecord],
    only: Option<&str>,
    disabled_tools: &[String],
    respect_user_prefs: bool,
) -> Result<CatalogBuild, ()> {
    let mut catalog = McpServerCatalog::new();
    let mut eligible = Vec::new();
    let mut secrets = Vec::new();
    let mut min_result_chars: Option<usize> = None;
    for record in records {
        if only.is_some_and(|id| id != record.id) {
            continue;
        }
        let user_disabled = if respect_user_prefs {
            user_disabled_tools_for_server(disabled_tools, &record.id)
        } else {
            BTreeSet::new()
        };
        let Some(config) = build_server_config(record, &user_disabled, &mut secrets)? else {
            continue;
        };
        catalog.add_server(config).map_err(|_| ())?;
        eligible.push(record.id.clone());
        let chars = usize::try_from(record.max_result_chars).map_err(|_| ())?;
        min_result_chars = Some(match min_result_chars {
            Some(existing) => existing.min(chars),
            None => chars,
        });
    }
    Ok(CatalogBuild {
        catalog,
        eligible,
        secrets,
        max_result_chars: min_result_chars.unwrap_or(MCP_DEFAULT_MAX_RESULT_CHARS),
    })
}

fn toolset_config(build: &CatalogBuild) -> Result<McpToolsetConfig, ()> {
    if build.max_result_chars == 0 {
        return Err(());
    }
    let mut config = McpToolsetConfig::default().with_max_result_chars(build.max_result_chars);
    for secret in &build.secrets {
        config = config.with_redacted_secret(secret.clone());
    }
    Ok(config)
}

fn admin_toolset(records: &[McpServerRecord], id: &str) -> Result<Option<McpToolset>, ()> {
    let build = build_catalog(records, Some(id), &[], false)?;
    if build.eligible.is_empty() {
        return Ok(None);
    }
    let allowlist = McpAllowlist::servers(build.eligible.iter().cloned());
    let audit: Arc<dyn McpAuditSink> = Arc::new(chiron_engine::NoopMcpAudit);
    let config = toolset_config(&build)?;
    McpToolset::new(build.catalog, allowlist, config, audit)
        .map(Some)
        .map_err(|_| ())
}

fn status_response(id: &str, phase: &'static str, error: Option<String>) -> McpServerStatusView {
    McpServerStatusView {
        id: id.to_owned(),
        phase,
        error,
    }
}

/// `GET /v1/plugins/mcp/{id}/status`：不触发连接，只返回真实状态快照。
pub(crate) async fn read_mcp_server_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let records = match store.list_mcp_servers(user.tenant_id) {
        Ok(records) => records,
        Err(error) => return store_failure(error),
    };
    let Some(record) = records.iter().find(|record| record.id == id) else {
        return not_found();
    };
    if !record.enabled {
        return success_json(StatusCode::OK, status_response(&id, "disabled", None));
    }
    let toolset = match admin_toolset(&records, &id) {
        Ok(Some(toolset)) => toolset,
        Ok(None) => {
            return success_json(
                StatusCode::OK,
                status_response(
                    &id,
                    "unavailable",
                    Some(
                        "the MCP server cannot be started with the current configuration"
                            .to_owned(),
                    ),
                ),
            );
        }
        Err(()) => {
            return success_json(
                StatusCode::OK,
                status_response(
                    &id,
                    "unavailable",
                    Some("the MCP server configuration is invalid".to_owned()),
                ),
            );
        }
    };
    let statuses = toolset.statuses().await;
    let view = statuses
        .iter()
        .find(|status| status.server == id)
        .map(McpServerStatusView::from_status)
        .unwrap_or_else(|| {
            status_response(
                &id,
                "unavailable",
                Some("the MCP server is not available".to_owned()),
            )
        });
    toolset.shutdown().await;
    success_json(StatusCode::OK, view)
}

struct DiscoveryOutcome {
    status: McpServerStatusView,
    listing: Option<McpCapabilityListing>,
}

/// 触发一次真实懒发现，并在返回前关闭进程。工具清单与健康检查共用。
async fn discover(records: &[McpServerRecord], id: &str) -> DiscoveryOutcome {
    let Some(record) = records.iter().find(|record| record.id == id) else {
        return DiscoveryOutcome {
            status: status_response(
                id,
                "unavailable",
                Some("the MCP server is not configured".to_owned()),
            ),
            listing: None,
        };
    };
    if !record.enabled {
        return DiscoveryOutcome {
            status: status_response(id, "disabled", None),
            listing: Some(McpCapabilityListing::default()),
        };
    }
    let toolset = match admin_toolset(records, id) {
        Ok(Some(toolset)) => toolset,
        Ok(None) | Err(()) => {
            return DiscoveryOutcome {
                status: status_response(
                    id,
                    "unavailable",
                    Some(
                        "the MCP server cannot be started with the current configuration"
                            .to_owned(),
                    ),
                ),
                listing: None,
            };
        }
    };
    let listing = toolset.list_capabilities().await;
    let statuses = toolset.statuses().await;
    let status = statuses
        .iter()
        .find(|status| status.server == id)
        .map(McpServerStatusView::from_status)
        .unwrap_or_else(|| {
            status_response(
                id,
                "unavailable",
                Some("the MCP server is not available".to_owned()),
            )
        });
    toolset.shutdown().await;
    match listing {
        Ok(listing) => DiscoveryOutcome {
            status,
            listing: Some(listing),
        },
        Err(error) => DiscoveryOutcome {
            status: status_response(
                id,
                status.phase,
                status.error.or_else(|| Some(error.to_string())),
            ),
            listing: None,
        },
    }
}

/// `GET /v1/plugins/mcp/{id}/health`：真实懒发现并返回状态（不返回工具清单）。
pub(crate) async fn read_mcp_server_health(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let records = match store.list_mcp_servers(user.tenant_id) {
        Ok(records) => records,
        Err(error) => return store_failure(error),
    };
    if !records.iter().any(|record| record.id == id) {
        return not_found();
    }
    let outcome = discover(&records, &id).await;
    success_json(StatusCode::OK, outcome.status)
}

/// `GET /v1/plugins/mcp/{id}/tools`：真实 `list_capabilities` + 状态。
pub(crate) async fn read_mcp_server_tools(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_admin(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let store = match admin_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let records = match store.list_mcp_servers(user.tenant_id) {
        Ok(records) => records,
        Err(error) => return store_failure(error),
    };
    if !records.iter().any(|record| record.id == id) {
        return not_found();
    }
    let outcome = discover(&records, &id).await;
    let tools = outcome
        .listing
        .map(|listing| {
            listing
                .capabilities
                .into_iter()
                .map(|capability| McpToolView {
                    name: capability.tool,
                    capability: capability.name,
                    description: capability.description,
                    input_schema: capability.input_schema,
                    read_only: capability.read_only,
                    destructive: capability.destructive,
                    requires_approval: capability.requires_approval,
                })
                .collect()
        })
        .unwrap_or_default();
    success_json(
        StatusCode::OK,
        McpToolsView {
            id: outcome.status.id,
            phase: outcome.status.phase,
            error: outcome.status.error,
            tools,
        },
    )
}

// ---------------------------------------------------------------------------
// 回合接线
// ---------------------------------------------------------------------------

/// 一个回合的 MCP 审计缓冲：只保存引擎已保证“仅元数据”的事件，回合收尾时落库。
pub(crate) struct TurnMcpAuditSink {
    events: Mutex<Vec<McpAuditEvent>>,
    tenant_id: i64,
    actor_user_id: String,
}

impl TurnMcpAuditSink {
    fn new(user: &AuthUser) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            tenant_id: user.tenant_id,
            actor_user_id: user.id.clone(),
        }
    }

    fn drain(&self) -> Vec<McpAuditEvent> {
        std::mem::take(
            &mut *self
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// 把本回合的 MCP 审计事件追加到 `audit_events`（仅元数据；失败不改变回合结果）。
    fn persist(&self, store: &SqliteStore) {
        for event in self.drain() {
            let Some((action, target_type, target_id)) = audit_target(&event) else {
                continue;
            };
            let Ok(details) = serde_json::to_value(&event) else {
                continue;
            };
            let new = NewAuditEvent::new(
                self.tenant_id,
                self.actor_user_id.clone(),
                action,
                target_type,
                target_id,
                details,
            );
            if let Err(error) = store.append_audit_event(new) {
                warn!(%error, "failed to persist MCP audit event");
            }
        }
    }
}

impl McpAuditSink for TurnMcpAuditSink {
    fn emit(&self, event: McpAuditEvent) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if events.len() < MAX_TURN_MCP_AUDIT_EVENTS {
            events.push(event);
        }
    }
}

fn audit_target(event: &McpAuditEvent) -> Option<(&'static str, &'static str, String)> {
    match event {
        McpAuditEvent::ServerStarted { server, .. } => Some((
            "mcp.server.started",
            AUDIT_TARGET_MCP_SERVER,
            server.clone(),
        )),
        McpAuditEvent::ServerStopped { server, .. } => Some((
            "mcp.server.stopped",
            AUDIT_TARGET_MCP_SERVER,
            server.clone(),
        )),
        McpAuditEvent::ServerUnavailable { server, .. } => Some((
            "mcp.server.unavailable",
            AUDIT_TARGET_MCP_SERVER,
            server.clone(),
        )),
        McpAuditEvent::ApprovalRequested { capability, .. } => Some((
            "mcp.approval.requested",
            "mcp_capability",
            capability.clone(),
        )),
        McpAuditEvent::ApprovalDecided { capability, .. } => {
            Some(("mcp.approval.decided", "mcp_capability", capability.clone()))
        }
        McpAuditEvent::CallStarted { capability, .. } => {
            Some(("mcp.call.started", "mcp_capability", capability.clone()))
        }
        McpAuditEvent::CallFinished { capability, .. } => {
            Some(("mcp.call.finished", "mcp_capability", capability.clone()))
        }
        McpAuditEvent::CallDenied { server, tool, .. } => {
            let target = server.clone().or_else(|| tool.clone()).unwrap_or_default();
            Some(("mcp.call.denied", "mcp_capability", target))
        }
    }
}

/// 回合结束时的 MCP 清理句柄：显式关闭子进程会话，并把缓冲的审计事件落库。
pub(crate) struct McpTurnCleanup {
    toolset: Option<McpToolset>,
    audit: Arc<TurnMcpAuditSink>,
}

impl McpTurnCleanup {
    /// 关闭全部 MCP 会话（等待子进程退出）并把审计事件写入 `audit_events`。
    pub(crate) async fn finish(&mut self, store: Option<&SqliteStore>) {
        if let Some(toolset) = self.toolset.take() {
            toolset.shutdown().await;
        }
        if let Some(store) = store {
            self.audit.persist(store);
        }
    }
}

impl Drop for McpTurnCleanup {
    fn drop(&mut self) {
        let Some(toolset) = self.toolset.take() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                toolset.shutdown().await;
            });
        }
    }
}

impl fmt::Debug for McpTurnCleanup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpTurnCleanup")
            .field("running_toolset", &self.toolset.is_some())
            .finish()
    }
}

/// 一个回合准备好的 MCP 工具注册片段与清理句柄。
pub(crate) struct PreparedMcpTurn {
    /// 仅包含 `use_mcp` 的注册表片段（`requires_approval = false`）。
    pub registry: ToolRegistry,
    /// 回合收尾清理。
    pub cleanup: McpTurnCleanup,
}

/// 按当前租户配置、用户角色与工具启停偏好准备本回合的 MCP provider。
///
/// 没有配置任何启用中的 server（或用户停用了 `use_mcp` / 角色没有 `tools:execute`）时返回
/// `Ok(None)`，不会注册 `use_mcp`，也不会启动任何进程。读取/构造失败 fail-closed 返回
/// `Err(())`，由调用方使回合以存储不可用失败，而不是带着“全部 MCP 工具”继续。
///
/// 构造本身不启动子进程（`McpToolset::new` 是惰性的）；进程只在模型实际调用 `use_mcp`
/// 需要发现/调用时按需启动，并在回合结束时由 [`McpTurnCleanup`] 关闭。
pub(crate) fn prepare_turn_mcp(
    state: &AppState,
    user: &AuthUser,
    disabled_tools: &[String],
    approvals: Arc<dyn McpApprovalGate>,
) -> Result<Option<PreparedMcpTurn>, ()> {
    if !rbac::can(&user.role, rbac::PERM_TOOLS_EXECUTE) {
        return Ok(None);
    }
    if disabled_tools
        .iter()
        .any(|name| name == MCP_TOOL_PROXY_NAME)
    {
        return Ok(None);
    }
    let Some(store) = state.mcp_server_store() else {
        return Ok(None);
    };
    let records = store.list_mcp_servers(user.tenant_id).map_err(|_| ())?;
    let build = build_catalog(&records, None, disabled_tools, true)?;
    if build.eligible.is_empty() {
        return Ok(None);
    }
    let allowlist = McpAllowlist::servers(build.eligible.iter().cloned());
    let audit = Arc::new(TurnMcpAuditSink::new(user));
    let config = toolset_config(&build)?;
    let toolset = McpToolset::new(
        build.catalog,
        allowlist,
        config,
        audit.clone() as Arc<dyn McpAuditSink>,
    )
    .map_err(|_| ())?;
    let provider = McpToolProvider::new(toolset.clone(), approvals);
    let mut registry = ToolRegistry::new();
    registry.register(provider, false).map_err(|_| ())?;
    Ok(Some(PreparedMcpTurn {
        registry,
        cleanup: McpTurnCleanup {
            toolset: Some(toolset),
            audit,
        },
    }))
}

/// 当前租户是否有至少一个启用中的 MCP server（供 `/v1/plugins` 列出 `use_mcp` 使用）。
pub(crate) fn has_enabled_mcp_servers(state: &AppState, tenant_id: i64) -> Result<bool, ()> {
    let Some(store) = state.mcp_server_store() else {
        return Ok(false);
    };
    let records = store.list_mcp_servers(tenant_id).map_err(|_| ())?;
    Ok(records.iter().any(|record| record.enabled))
}

/// 当前租户是否存在某个 server id（供 `/v1/plugins/tools/{name}` 校验 MCP 能力偏好键）。
pub(crate) fn has_mcp_server(state: &AppState, tenant_id: i64, id: &str) -> Result<bool, ()> {
    let Some(store) = state.mcp_server_store() else {
        return Ok(false);
    };
    store
        .get_mcp_server(tenant_id, id)
        .map(|record| record.is_some())
        .map_err(|_| ())
}

/// 校验一个 MCP 能力偏好键 `mcp:<server>/<tool>`：shape 合法且该 server 在当前租户存在。
/// 返回 `Some(server_id)` 表示合法。
pub(crate) fn mcp_capability_server(
    state: &AppState,
    tenant_id: i64,
    name: &str,
) -> Result<Option<String>, ()> {
    let Some(rest) = name.strip_prefix("mcp:") else {
        return Ok(None);
    };
    let Some((server, tool)) = rest.split_once('/') else {
        return Ok(None);
    };
    if !chiron_store::is_valid_mcp_server_id(server) || !chiron_store::is_valid_mcp_tool_name(tool)
    {
        return Ok(None);
    }
    Ok(has_mcp_server(state, tenant_id, server)?.then(|| server.to_owned()))
}
