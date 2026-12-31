//! Plugins 页面的运行时工具清单与**按用户隔离的工具启停**。
//!
//! 能力：
//! - `GET /v1/plugins`（`chat:read`）：返回注入的 [`crate::AgentService`] 工具注册表里实际注册的
//!   工具（名称、模型可见描述、是否启用）以及 Provider 的安全只读描述与注入能力布尔。
//!   工具启停偏好按已认证用户的 `id` + `tenant_id` 从持久化存储读取并合并；没有偏好行时
//!   默认启用。工具的参数 schema、默认值、审批要求与实现细节永不进入响应。
//! - `PUT /v1/plugins/tools/{name}`（`chat:write`，请求体只接受 `{"enabled":bool}`）：
//!   只更新**当前用户自己**对已注册工具的偏好，并返回合并后的最新清单。未知工具 404 且
//!   不写任何偏好；未注入 Agent / 偏好存储 503；存储失败 500；非法请求 400。
//!   资源永远按当前 [`AuthUser`] 的作用域读写，请求无法指定其他用户或租户。
//! - Provider 描述复用 [`crate::AgentService::provider_info`]（经 [`crate::models::ProviderView`]），
//!   不含 API key / Authorization 头 / 带路径或 query 的端点。
//! - `capabilities` 按 [`AppState`] 实际注入的 store/资源返回布尔；其中
//!   `toolPreferences` 表示工具偏好存储是否可用（仅 presence，不是健康检查）。
//!
//! 未注入 Agent 服务时 `GET` 返回 `200` + `agentConfigured:false`、空 `tools` 与
//! `provider:null`；`PUT` 返回 503。当前固定启用/禁用的是运行时 `ToolRegistry` 里已经存在
//! 的工具；MCP、外部插件安装/卸载与 OAuth 仍未实现，本模块没有相应入口。

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_store::{SqliteStore, StoreError, ToolPreferenceOwner};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_AGENT_UNAVAILABLE, ERROR_CODE_BAD_REQUEST, ERROR_MESSAGE_AGENT_UNAVAILABLE,
};
use crate::error::error_response;
use crate::models::ProviderView;
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission, success_json,
};

/// 运行时清单路径。
pub const PLUGINS_PATH: &str = "/v1/plugins";
/// 工具启停子路径前缀；实际路由为 `PUT /v1/plugins/tools/{name}`。
pub const PLUGINS_TOOLS_PATH: &str = "/v1/plugins/tools";
/// 未注入 Agent 服务时的稳定原因码。
pub const PLUGINS_REASON_AGENT_NOT_CONFIGURED: &str = "agent_not_configured";
/// 目标工具不在运行时注册表时的错误码（HTTP 404）。
pub const ERROR_CODE_TOOL_NOT_FOUND: &str = "tool_not_found";
/// 目标工具不在运行时注册表时的文案。
pub const ERROR_MESSAGE_TOOL_NOT_FOUND: &str = "tool is not registered";
/// 未注入工具偏好存储时的错误码（HTTP 503）。
pub const ERROR_CODE_PLUGIN_PREFERENCES_UNAVAILABLE: &str = "plugin_preferences_unavailable";
/// 未注入工具偏好存储时的文案。
pub const ERROR_MESSAGE_PLUGIN_PREFERENCES_UNAVAILABLE: &str = "tool preferences are not available";
/// 工具偏好请求非法（空名称等）时的文案（HTTP 400，错误码沿用 `bad_request`）。
pub const ERROR_MESSAGE_INVALID_TOOL_PREFERENCE: &str = "tool preference request is invalid";

/// `GET /v1/plugins` 与 `PUT /v1/plugins/tools/{name}` 的 `data`（camelCase）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsResponse {
    /// 网关是否注入了 Agent 服务（即是否存在 Provider 与工具注册表）。
    pub agent_configured: bool,
    /// 实际注册的工具（按名称排序）；未配置 Agent 时为空。`enabled` 已合并当前用户偏好，
    /// 没有偏好行的工具默认为启用。
    pub tools: Vec<RuntimeTool>,
    /// Provider 的安全只读描述；未配置 Agent 时为 `None`。
    pub provider: Option<ProviderView>,
    /// 未配置 Agent 时的稳定原因码；已配置时为 `None`。
    pub reason: Option<&'static str>,
    /// 运行时能力（各 store 是否已注入）。
    pub capabilities: RuntimeCapabilities,
}

/// 一个实际注册的工具的安全摘要。
///
/// 只包含名称、描述与当前用户的启用状态；参数 schema 被刻意排除，避免把 schema 里的
/// 默认值、内部路径或命令带给 UI。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeTool {
    /// 工具名（与注册名一致）。
    pub name: String,
    /// 给模型看的用途说明。
    pub description: String,
    /// 当前用户是否启用该工具（无偏好行时默认为 `true`）。
    pub enabled: bool,
}

/// 运行时能力可用性：按 [`AppState`] 实际 getter/注入状态得出的布尔值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCapabilities {
    /// 工作区是否已注入。
    pub workspace: bool,
    /// 技能存储是否已注入。
    pub skills: bool,
    /// 记忆存储是否已注入。
    pub memory: bool,
    /// 知识库存储是否已注入。
    pub knowledge: bool,
    /// 系统通知存储是否已注入。
    pub notifications: bool,
    /// Agent Profiles 存储是否已注入。
    pub agents: bool,
    /// 用量存储是否已注入。
    pub usage: bool,
    /// 工具偏好存储是否已注入（工具启停持久化依赖它）。
    pub tool_preferences: bool,
}

impl RuntimeCapabilities {
    /// 从当前状态的真实注入情况取值；不做任何探测或估算。
    pub(crate) fn from_state(state: &AppState) -> Self {
        Self {
            workspace: state.workspace().is_some(),
            skills: state.skills_store().is_some(),
            memory: state.memory_store().is_some(),
            knowledge: state.knowledge_store().is_some(),
            notifications: state.notifications_store().is_some(),
            agents: state.agents_store().is_some(),
            usage: state.usage_store().is_some(),
            tool_preferences: state.plugin_preferences_store().is_some(),
        }
    }
}

/// 一次工具偏好存储操作的结果分类。
///
/// 401 / 403 已由路由在调用存储前处理；这里只区分输入非法与存储不可用（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginOutcome<T> {
    /// 操作成功，附带结果。
    Success(T),
    /// 输入不符合约束（空白/超长/含 NUL 的工具名或非法作用域）；路由返回 400。
    Invalid,
    /// 存储未注入、执行失败或数据损坏；路由返回 500。
    Unavailable,
}

/// 按当前认证用户 + 租户读写工具启停偏好。
///
/// 实现必须线程安全，必须自行校验 `user.id` 非空与 `user.tenant_id` 为正，且所有读写只能
/// 使用传入的 `user` 作用域；不能把偏好当成全局数据。
pub trait PluginPreferenceStore: Send + Sync {
    /// 返回当前用户显式停用的工具名（`enabled == false`）；没有偏好时返回空数组。
    fn try_disabled_tools(&self, user: &AuthUser) -> PluginOutcome<Vec<String>>;

    /// 保存当前用户对一个工具的启用/停用选择（幂等 upsert）。
    fn try_set_tool_enabled(
        &self,
        user: &AuthUser,
        tool_name: &str,
        enabled: bool,
    ) -> PluginOutcome<()>;
}

/// SQLite 支撑的 [`PluginPreferenceStore`]；委托给 `chiron-store` 的作用域仓储。
pub struct SqlitePluginPreferenceStore {
    store: Arc<SqliteStore>,
}

impl SqlitePluginPreferenceStore {
    /// 用已打开并迁移的 SQLite 存储构造。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }
}

fn outcome_from_store_error<T>(error: StoreError) -> PluginOutcome<T> {
    match error {
        StoreError::InvalidInput(_) => PluginOutcome::Invalid,
        StoreError::Sqlite(_)
        | StoreError::Json(_)
        | StoreError::Io(_)
        | StoreError::LockPoisoned
        | StoreError::UnsupportedSchema { .. }
        | StoreError::NotFound { .. }
        | StoreError::Conflict(_) => PluginOutcome::Unavailable,
    }
}

impl PluginPreferenceStore for SqlitePluginPreferenceStore {
    fn try_disabled_tools(&self, user: &AuthUser) -> PluginOutcome<Vec<String>> {
        let owner = ToolPreferenceOwner::new(user.id.clone(), user.tenant_id);
        match self.store.list_tool_preferences(&owner) {
            Ok(preferences) => PluginOutcome::Success(
                preferences
                    .into_iter()
                    .filter(|preference| !preference.enabled)
                    .map(|preference| preference.tool_name)
                    .collect(),
            ),
            Err(error) => outcome_from_store_error(error),
        }
    }

    fn try_set_tool_enabled(
        &self,
        user: &AuthUser,
        tool_name: &str,
        enabled: bool,
    ) -> PluginOutcome<()> {
        let owner = ToolPreferenceOwner::new(user.id.clone(), user.tenant_id);
        match self.store.set_tool_preference(&owner, tool_name, enabled) {
            Ok(_) => PluginOutcome::Success(()),
            Err(error) => outcome_from_store_error(error),
        }
    }
}

/// 当前用户显式停用的工具名；偏好存储未注入时返回空（默认全部启用），读取失败返回
/// `Err(())`，供 Agent 回合 fail-closed 使用。
pub(crate) fn disabled_tool_names(state: &AppState, user: &AuthUser) -> Result<Vec<String>, ()> {
    let Some(store) = state.plugin_preferences_store() else {
        return Ok(Vec::new());
    };
    match store.try_disabled_tools(user) {
        PluginOutcome::Success(names) => Ok(names),
        PluginOutcome::Invalid | PluginOutcome::Unavailable => Err(()),
    }
}

/// 构造当前状态与当前用户的真实清单；未配置 Agent 时明确返回空工具与 `None` Provider。
///
/// 偏好存储读取失败返回 `Err(())`（路由 500）。未配置 Agent 时无需读取偏好（没有工具
/// 可合并），因此仍能返回真实的未配置状态。
pub(crate) fn runtime_inventory(state: &AppState, user: &AuthUser) -> Result<PluginsResponse, ()> {
    let capabilities = RuntimeCapabilities::from_state(state);
    let Some(agent) = state.agent() else {
        return Ok(PluginsResponse {
            agent_configured: false,
            tools: Vec::new(),
            provider: None,
            reason: Some(PLUGINS_REASON_AGENT_NOT_CONFIGURED),
            capabilities,
        });
    };
    let disabled = disabled_tool_names(state, user)?;
    let mut tools: Vec<RuntimeTool> = agent
        .tools()
        .definitions()
        .into_iter()
        .map(|definition| {
            let enabled = !disabled.iter().any(|name| name == &definition.name);
            RuntimeTool {
                name: definition.name,
                description: definition.description,
                enabled,
            }
        })
        .collect();
    // MCP：只有当前租户存在启用中的 server 时才把稳定的 use_mcp 入口列出来（它在本回合
    // 会以 `requires_approval = false` 注册，逐次调用由 MCP 适配层内部审批）。
    match crate::mcp_plugins::has_enabled_mcp_servers(state, user.tenant_id) {
        Ok(true) => {
            let enabled = !disabled.iter().any(|name| name == "use_mcp");
            tools.push(RuntimeTool {
                name: "use_mcp".to_owned(),
                description:
                    "Use a configured MCP capability; call with no arguments to list capabilities."
                        .to_owned(),
                enabled,
            });
            tools.sort_by(|left, right| left.name.cmp(&right.name));
        }
        Ok(false) => {}
        Err(()) => return Err(()),
    }
    Ok(PluginsResponse {
        agent_configured: true,
        tools,
        provider: Some(ProviderView::from(agent.provider_info())),
        reason: None,
        capabilities,
    })
}

/// `GET <plugins_path>`：读取当前运行时扩展清单。
///
/// 状态码：200（含 `agentConfigured:false` 的明确未配置状态）；401 未认证；403 缺少
/// `chat:read`；500 偏好存储读取失败。工具启停偏好已合并到每个工具的 `enabled`。
pub(crate) async fn read_plugins(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match runtime_inventory(&state, &user) {
        Ok(payload) => success_json(StatusCode::OK, payload),
        Err(()) => internal_error(),
    }
}

/// `PUT <plugins_tools_path>/{name}` 的请求体。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetToolEnabledRequest {
    enabled: bool,
}

/// `PUT <plugins_tools_path>/{name}`：更新当前用户对一个已注册工具的启停偏好。
///
/// 状态码：200 并返回合并后的最新清单；400 请求体非法；401 未认证；403 缺少
/// `chat:write`；404 工具不在运行时注册表（不写入任何偏好）；503 未注入 Agent / 偏好
/// 存储；500 存储失败。作用域只来自认证用户，未知或他人的偏好不会被读取或修改；其他
/// 用户/租户不受影响。
pub(crate) async fn set_tool_enabled(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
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
    let payload: SetToolEnabledRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(agent) = state.agent() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_AGENT_UNAVAILABLE,
            ERROR_MESSAGE_AGENT_UNAVAILABLE,
        );
    };
    let registered = agent
        .tools()
        .definitions()
        .iter()
        .any(|definition| definition.name == name);
    let mcp_proxy = name == chiron_engine::MCP_TOOL_PROXY_NAME;
    let mcp_capability = if registered || mcp_proxy {
        false
    } else {
        match crate::mcp_plugins::mcp_capability_server(&state, user.tenant_id, &name) {
            Ok(server) => server.is_some(),
            Err(()) => return internal_error(),
        }
    };
    let mcp_proxy_allowed = if registered || mcp_proxy {
        match crate::mcp_plugins::has_enabled_mcp_servers(&state, user.tenant_id) {
            Ok(allowed) => allowed,
            Err(()) => return internal_error(),
        }
    } else {
        false
    };
    if !registered && !mcp_capability && !(mcp_proxy && mcp_proxy_allowed) {
        return error_response(
            StatusCode::NOT_FOUND,
            ERROR_CODE_TOOL_NOT_FOUND,
            ERROR_MESSAGE_TOOL_NOT_FOUND,
        );
    }
    let Some(store) = state.plugin_preferences_store() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_PLUGIN_PREFERENCES_UNAVAILABLE,
            ERROR_MESSAGE_PLUGIN_PREFERENCES_UNAVAILABLE,
        );
    };
    match store.try_set_tool_enabled(&user, &name, payload.enabled) {
        PluginOutcome::Success(()) => {}
        PluginOutcome::Invalid => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ERROR_CODE_BAD_REQUEST,
                ERROR_MESSAGE_INVALID_TOOL_PREFERENCE,
            );
        }
        PluginOutcome::Unavailable => return internal_error(),
    }
    match runtime_inventory(&state, &user) {
        Ok(payload) => success_json(StatusCode::OK, payload),
        Err(()) => internal_error(),
    }
}
