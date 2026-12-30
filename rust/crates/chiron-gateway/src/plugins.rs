//! Plugins 页面的只读运行时扩展清单（`GET /v1/plugins`）。
//!
//! 本模块只报告网关**当前真实拥有**的运行时信息，不提供任何写操作：
//! - `tools`：注入的 [`AgentService`] 工具注册表里实际注册的工具，只返回名称与模型可见
//!   描述；工具的参数 schema、默认值、审批要求与实现细节永不进入本响应。没有注册工具时
//!   返回真实空数组，不生成示例条目。
//! - `provider`：复用 [`AgentService::provider_info`] 的安全只读描述（见
//!   [`crate::models::ProviderView`]），只含家族、协议、模型名、凭据是否配置（布尔）、
//!   端点 origin 与是否支持探活；不含 API key、Authorization 头或带路径/query 的端点。
//! - `capabilities`：按 [`AppState`] 实际注入的 store/能力返回布尔（workspace、skills、
//!   memory、knowledge、notifications、agents、usage）；只表示“已注入”，不测试功能是否
//!   可用，也不返回 host 路径、密钥或内部句柄。
//!
//! 未注入 Agent 服务（即没有 Provider）时返回 `200` + `agentConfigured:false`、空的
//! `tools`、`provider:null` 与稳定原因码，不返回 500；鉴权仍先于这些结果执行。MCP、外部
//! 插件安装、OAuth 与启停均**尚未实现**，本模块没有相应路由或入口。

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Serialize;

use crate::AppState;
use crate::models::ProviderView;
use crate::rbac;
use crate::router::{require_permission, success_json};

/// 只读运行时清单路径。
pub const PLUGINS_PATH: &str = "/v1/plugins";
/// 未注入 Agent 服务时的稳定原因码。
pub const PLUGINS_REASON_AGENT_NOT_CONFIGURED: &str = "agent_not_configured";

/// `GET /v1/plugins` 的 `data`（camelCase）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsResponse {
    /// 网关是否注入了 Agent 服务（即是否存在 Provider 与工具注册表）。
    pub agent_configured: bool,
    /// 实际注册的工具（按名称排序）；未配置 Agent 时为空。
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
/// 只包含名称与描述；参数 schema 被刻意排除，避免把 schema 里的默认值、内部路径或命令
/// 带给 UI。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeTool {
    /// 工具名（与注册名一致）。
    pub name: String,
    /// 给模型看的用途说明。
    pub description: String,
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
        }
    }
}

/// 构造当前状态的真实只读清单；未配置 Agent 时明确返回空工具与 `None` Provider。
pub(crate) fn runtime_inventory(state: &AppState) -> PluginsResponse {
    let capabilities = RuntimeCapabilities::from_state(state);
    let Some(agent) = state.agent() else {
        return PluginsResponse {
            agent_configured: false,
            tools: Vec::new(),
            provider: None,
            reason: Some(PLUGINS_REASON_AGENT_NOT_CONFIGURED),
            capabilities,
        };
    };
    let tools = agent
        .tools()
        .definitions()
        .into_iter()
        // 只投影名称与描述；`parameters` 在构造此结构时即被丢弃。
        .map(|definition| RuntimeTool {
            name: definition.name,
            description: definition.description,
        })
        .collect();
    PluginsResponse {
        agent_configured: true,
        tools,
        provider: Some(ProviderView::from(agent.provider_info())),
        reason: None,
        capabilities,
    }
}

/// `GET <plugins_path>`：读取当前运行时扩展清单。
///
/// 状态码：200（含 `agentConfigured:false` 的明确未配置状态）；401 未认证；403 缺少
/// `chat:read`。没有 500 分支：所有字段都来自内存中的注入状态。
pub(crate) async fn read_plugins(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    success_json(StatusCode::OK, runtime_inventory(&state))
}
