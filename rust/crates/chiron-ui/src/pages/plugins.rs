//! Plugins 页面（DSH 风格，自包含 GPUI 实体 + 无窗口状态控制器）。
//!
//! 本页展示运行时扩展清单，并支持**按当前用户真实启停已注册工具**：数据来自真实
//! [`ChironClient::get_plugins`]（`GET /v1/plugins`）与
//! [`ChironClient::set_plugin_tool_enabled`]（`PUT /v1/plugins/tools/{name}`）。
//!
//! - 工具清单：网关注入的 `ToolRegistry` 里实际注册的工具，只有名称、模型可见描述与
//!   当前用户的启用状态；参数 schema、默认值与实现细节不会下发。没有工具时显示真实空态。
//! - 工具启停：切换按钮调用真实 PUT；请求期间该工具显示 busy，其他开关禁用；成功时以
//!   服务端返回的合并后清单重新渲染，失败时保留之前已确认的状态并显示错误，401 发事件。
//!   没有偏好存储时按能力位禁用开关并说明，不伪造成功。启停只影响当前用户的下一次 Agent
//!   回合：停用工具不会暴露给模型，模型仍尝试调用也会在执行层被拒绝。
//! - Provider：网关 `AgentService::provider_info()` 的安全只读描述（家族、协议、模型名、
//!   凭据是否已配置、端点 origin、是否支持探活），不包含任何密钥。
//! - 运行时能力：workspace / skills / memory / knowledge / notifications / agents / usage
//!   是否由网关注入，只表示“已挂载”，不是健康检查。
//! - 网关没有注入 Agent 服务（没有 Provider/工具注册表）时显示明确的未配置状态，不报错、
//!   不伪造工具。
//! - **MCP 服务器管理区**（[`mcp`] 子模块）：管理员在 Plugins 页内真实管理
//!   `/v1/plugins/mcp` 配置——列表、创建/编辑、二次确认删除、健康检查与工具发现，
//!   并展示真实 phase/error、工具清单、输入 schema 与审批要求。仅带 `admin:write` 的
//!   交互式会话可用；非管理员看到网关真实的 403，不显示可编辑的列表。MCP 调用的审批
//!   弹窗由 Chat 页根据网关事件驱动，本页没有审批、OAuth 或安装按钮。
//! - **动态插件安装/移除、OAuth、allowlist 与 MCP 审批仍未实现**：页面没有安装、连接
//!   或授权按钮；工具启停只影响当前用户下一次 Agent 回合。
//!
//! 未注入 client 时显示真实的 Unsupported 状态，不伪装成空清单。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 真实 client；进入 Plugins 页时创建一次（或懒加载）：
//! let plugins = cx.new(|_| PluginsPage::new(Some(client.clone()), palette, lang));
//! // 401 事件：本页不内嵌登录表单，通知 Shell 切到登录流程。
//! let _sub = cx.subscribe(&plugins, |_shell: &mut AppShell, _page, event: &PluginsEvent, cx| {
//!     match event {
//!         PluginsEvent::Unauthenticated => { /* 收起认证 UI / 切到登录页 */ }
//!     }
//!     cx.notify();
//! });
//! // 渲染页面：.child(plugins.clone())
//! // 每次主题或语言变化后：
//! plugins.update(cx, |page, cx| {
//!     page.set_palette(palette);
//!     page.set_lang(lang);
//!     cx.notify();
//! });
//! // 需要重新读取清单时：plugins.update(cx, |page, cx| { page.refresh(cx); });
//! ```
//!
//! 页面内自带 zh-CN / en-US / ar 文案小表（不改共享 `i18n.rs`）；配色只消费
//! [`DshPalette`] 与 DSH token，按钮/徽标/图标复用 crate 内组件与线性图标。RTL 由宿主
//! 同步 gpui-kit 布局方向，本页使用逻辑方向样式（`flex_row_dir` 等）。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, ModelProviderInfo, PluginsInfo, RuntimeCapabilities, RuntimeToolInfo,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Badge, BadgeTone, Button, ButtonSize, IconButton, apply_type, color};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_20, DSH_SPACE_24, DSH_TYPE_BODY,
    DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_H1, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG,
    DSH_TYPE_TITLE_M,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};

mod mcp;
pub use mcp::{
    ClientMcpSource, McpAction, McpController, McpEditor, McpEffect, McpFormProblem, McpFormValues,
    McpListPhase, McpSource, McpState, McpUiError, McpView, build_mcp_server_input,
};

/// 内容列最大宽度（DSH PluginManagerPage 的 960 列）。
const PLUGINS_CONTENT_WIDTH: f32 = 960.0;
/// 全页状态面板的最小高度，保证居中时不会贴边。
const STATE_PANEL_MIN_HEIGHT: f32 = 320.0;
/// 状态面板内标题/正文的最大宽度。
const STATE_PANEL_TEXT_WIDTH: f32 = 460.0;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Plugins 页面需要的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type PluginsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Plugins 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type PluginsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Plugins 页面的最小数据源：读取运行时清单，并切换当前用户对一个已注册工具的启停。
///
/// 故意没有安装、连接或授权方法——这些后端能力尚不存在，页面不能伪装成功。
pub trait PluginsSource: Send + Sync {
    /// `GET /v1/plugins`：网关当前的运行时扩展清单（含当前用户的工具启用状态）。
    fn get_plugins(&self) -> PluginsFuture<'_, Result<PluginsInfo, ClientError>>;
    /// `PUT /v1/plugins/tools/{name}`：切换一个已注册工具的启停，返回合并后的最新清单。
    fn set_plugin_tool_enabled<'a>(
        &'a self,
        name: &'a str,
        enabled: bool,
    ) -> PluginsFuture<'a, Result<PluginsInfo, ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`PluginsSource`]。
pub struct ClientPluginsSource {
    client: Arc<dyn ChironClient>,
}

impl ClientPluginsSource {
    /// 包装真实客户端；不缓存密钥、不读取任何环境变量。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl PluginsSource for ClientPluginsSource {
    fn get_plugins(&self) -> PluginsFuture<'_, Result<PluginsInfo, ClientError>> {
        Box::pin(async move { self.client.get_plugins().await })
    }

    fn set_plugin_tool_enabled<'a>(
        &'a self,
        name: &'a str,
        enabled: bool,
    ) -> PluginsFuture<'a, Result<PluginsInfo, ClientError>> {
        Box::pin(async move { self.client.set_plugin_tool_enabled(name, enabled).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientPluginsSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类（只保留稳定类别，不保存服务端自由文本）
// ---------------------------------------------------------------------------

/// 页面可展示的加载错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginsError {
    /// 未登录、令牌失效或会话已退出（401 / 本地无令牌）。
    Unauthenticated,
    /// 当前角色没有读取运行时清单的权限（403）。
    Forbidden,
    /// 请求被拒绝（400 / 405 / 409 / 413 / 422）。
    InvalidRequest,
    /// 网关/网络暂时不可用（5xx、传输失败、响应过大）。
    Unavailable,
    /// 成功状态码但响应格式/一致性不符合契约。
    InvalidResponse,
    /// 当前客户端或网关不支持运行时清单（`Unsupported`、404）。
    Unsupported,
    /// 其它未分类错误。
    Unknown,
}

impl PluginsError {
    /// 把 client 错误归类为页面可本地化的类别；丢弃原始消息与任意文本。
    pub fn from_client(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::HttpStatus { status, .. } => match *status {
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::Unsupported,
                400 | 405 | 409 | 413 | 422 => Self::InvalidRequest,
                500..=599 => Self::Unavailable,
                _ => Self::Unknown,
            },
            ClientError::Transport { .. } | ClientError::ResponseTooLarge { .. } => {
                Self::Unavailable
            }
            ClientError::InvalidResponse(_) => Self::InvalidResponse,
            ClientError::Config(_) => Self::Unknown,
        }
    }

    /// 是否表示会话已不可用（需要 Shell 切到登录流程）。
    pub fn is_unauthenticated(self) -> bool {
        self == Self::Unauthenticated
    }
}

impl From<&ClientError> for PluginsError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 运行时能力（展示顺序、图标与文案）
// ---------------------------------------------------------------------------

/// 页面展示的运行时能力种类；顺序与网关 `capabilities` 字段一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeCapability {
    /// 工作区。
    Workspace,
    /// 技能存储。
    Skills,
    /// 记忆存储。
    Memory,
    /// 知识库存储。
    Knowledge,
    /// 系统通知存储。
    Notifications,
    /// Agent Profiles 存储。
    Agents,
    /// 用量存储。
    Usage,
    /// 工具启停偏好存储。
    ToolPreferences,
}

impl RuntimeCapability {
    /// 全部能力（展示顺序）。
    pub const ALL: [Self; 8] = [
        Self::Workspace,
        Self::Skills,
        Self::Memory,
        Self::Knowledge,
        Self::Notifications,
        Self::Agents,
        Self::Usage,
        Self::ToolPreferences,
    ];

    /// 稳定 DOM/accessibility id 片段，也是对应网关字段名。
    pub const fn id(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Skills => "skills",
            Self::Memory => "memory",
            Self::Knowledge => "knowledge",
            Self::Notifications => "notifications",
            Self::Agents => "agents",
            Self::Usage => "usage",
            Self::ToolPreferences => "tool_preferences",
        }
    }

    /// 该能力在当前清单里是否已注入（只读布尔，不触发任何动作）。
    pub const fn available(self, capabilities: &RuntimeCapabilities) -> bool {
        match self {
            Self::Workspace => capabilities.workspace,
            Self::Skills => capabilities.skills,
            Self::Memory => capabilities.memory,
            Self::Knowledge => capabilities.knowledge,
            Self::Notifications => capabilities.notifications,
            Self::Agents => capabilities.agents,
            Self::Usage => capabilities.usage,
            Self::ToolPreferences => capabilities.tool_preferences,
        }
    }

    fn icon(self) -> IconKind {
        match self {
            Self::Workspace => IconKind::Folder,
            Self::Skills => IconKind::Sparkles,
            Self::Memory => IconKind::MemoryStick,
            Self::Knowledge => IconKind::BookOpen,
            Self::Notifications => IconKind::Bell,
            Self::Agents => IconKind::Bot,
            Self::Usage => IconKind::Database,
            Self::ToolPreferences => IconKind::Settings,
        }
    }

    fn label(self, lang: Lang) -> &'static str {
        copy(lang, self.copy_key())
    }

    fn copy_key(self) -> CopyKey {
        match self {
            Self::Workspace => CopyKey::CapabilityWorkspace,
            Self::Skills => CopyKey::CapabilitySkills,
            Self::Memory => CopyKey::CapabilityMemory,
            Self::Knowledge => CopyKey::CapabilityKnowledge,
            Self::Notifications => CopyKey::CapabilityNotifications,
            Self::Agents => CopyKey::CapabilityAgents,
            Self::Usage => CopyKey::CapabilityUsage,
            Self::ToolPreferences => CopyKey::CapabilityToolPreferences,
        }
    }
}

// ---------------------------------------------------------------------------
// 页面状态与事件
// ---------------------------------------------------------------------------

/// 页面主状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginsPhase {
    /// 正在加载。
    Loading,
    /// 清单已真实加载（可能未配置 Agent、也可能工具为空）。
    Ready,
    /// 未认证：需要登录，不显示陈旧清单。
    Unauthenticated,
    /// 加载失败（可按类别重试）；没有 client 时为 `Failed(Unsupported)`。
    Failed(PluginsError),
}

/// 页面发往宿主的唯一事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginsEvent {
    /// 刷新收到 401；Shell 应切到登录流程。
    Unauthenticated,
}

/// 页面可观察状态（不依赖 GPUI，可在无窗口测试中断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginsState {
    /// 当前阶段。
    pub phase: PluginsPhase,
    /// 最近一次成功加载的清单；仅 `Ready` 时存在。
    pub info: Option<PluginsInfo>,
    /// 正在切换启停状态的工具名；请求期间开关显示 busy，其他开关禁用。
    pub toggling: Option<String>,
    /// 最近一次启停动作失败的原因（列表仍在）；下一次启停/刷新开始时清空。
    pub action_error: Option<PluginsError>,
}

/// 校验 UI 侧的清单一致性，防止自定义 source 渲染半真半假的状态。
fn inventory_is_consistent(info: &PluginsInfo) -> bool {
    if info.agent_configured != info.provider.is_some() {
        return false;
    }
    if !info.agent_configured && !info.tools.is_empty() {
        return false;
    }
    let mut seen = Vec::with_capacity(info.tools.len());
    for tool in &info.tools {
        if tool.name.trim().is_empty() || seen.contains(&tool.name.as_str()) {
            return false;
        }
        seen.push(tool.name.as_str());
    }
    true
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// Plugins 页面状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
///
/// `source` 为 `None` 表示当前环境没有 client/store：初始即 `Failed(Unsupported)`，
/// 不会发出请求，也不能重试。这与“成功加载到空清单”明确不同。
pub struct PluginsController {
    source: Option<Arc<dyn PluginsSource>>,
    phase: PluginsPhase,
    info: Option<PluginsInfo>,
    generation: u64,
    /// 是否有一个真实请求在途。初始 `Loading` 只是尚未发起首屏请求，不能当成在途。
    in_flight: bool,
    /// 正在切换启停的工具名。
    toggling: Option<String>,
    /// 最近一次启停失败；保留已确认的清单，不把失败显示成成功。
    action_error: Option<PluginsError>,
    toggle_generation: u64,
}

impl PluginsController {
    /// 创建控制器：有 source 时初始 `Loading`，无 source 时立即 `Failed(Unsupported)`。
    pub fn new(source: Option<Arc<dyn PluginsSource>>) -> Self {
        let phase = if source.is_some() {
            PluginsPhase::Loading
        } else {
            PluginsPhase::Failed(PluginsError::Unsupported)
        };
        Self {
            source,
            phase,
            info: None,
            generation: 0,
            in_flight: false,
            toggling: None,
            action_error: None,
            toggle_generation: 0,
        }
    }

    /// 数据源；没有 client/store 时为 `None`。
    pub fn source(&self) -> Option<&Arc<dyn PluginsSource>> {
        self.source.as_ref()
    }

    /// 当前阶段。
    pub fn phase(&self) -> &PluginsPhase {
        &self.phase
    }

    /// 最近一次成功的清单。
    pub fn info(&self) -> Option<&PluginsInfo> {
        self.info.as_ref()
    }

    /// 当前状态快照。
    pub fn state(&self) -> PluginsState {
        PluginsState {
            phase: self.phase.clone(),
            info: self.info.clone(),
            toggling: self.toggling.clone(),
            action_error: self.action_error,
        }
    }

    /// MCP 管理区收到 401：整个会话已失效，页面切到未认证状态并清空旧清单。
    pub fn mark_unauthenticated(&mut self) {
        self.phase = PluginsPhase::Unauthenticated;
        self.info = None;
        self.in_flight = false;
        self.toggling = None;
        self.action_error = None;
    }

    /// 没有 client/store 时标记为不可用；之后的刷新都会被拒绝。
    pub fn mark_unavailable(&mut self) {
        self.source = None;
        self.phase = PluginsPhase::Failed(PluginsError::Unsupported);
        self.info = None;
        self.in_flight = false;
        self.toggling = None;
        self.action_error = None;
    }

    /// 开始加载/刷新清单；没有 source 或已有请求在途时返回 `None`。
    ///
    /// 旧清单会被清空，避免加载期间展示过期信息。返回的代数供 `apply_load` 丢弃过期响应。
    pub fn begin_refresh(&mut self) -> Option<u64> {
        if self.source.is_none() || self.in_flight || self.toggling.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.phase = PluginsPhase::Loading;
        self.info = None;
        self.action_error = None;
        self.in_flight = true;
        Some(self.generation)
    }

    /// 收回一次加载结果；过期代数或非加载态的结果被丢弃并返回 `None`。
    ///
    /// 返回需要发给宿主的事件（仅 401 时存在）。成功结果若与契约不一致，按
    /// `Failed(InvalidResponse)` 处理，不渲染半真半假的状态。
    pub fn apply_load(
        &mut self,
        epoch: u64,
        result: Result<PluginsInfo, PluginsError>,
    ) -> Option<PluginsEvent> {
        if epoch != self.generation || !self.in_flight {
            return None;
        }
        self.in_flight = false;
        match result {
            Ok(info) if inventory_is_consistent(&info) => {
                self.info = Some(info);
                self.phase = PluginsPhase::Ready;
                self.action_error = None;
                None
            }
            Ok(_) => {
                self.info = None;
                self.phase = PluginsPhase::Failed(PluginsError::InvalidResponse);
                self.action_error = None;
                None
            }
            Err(error) if error.is_unauthenticated() => {
                self.info = None;
                self.phase = PluginsPhase::Unauthenticated;
                self.action_error = None;
                Some(PluginsEvent::Unauthenticated)
            }
            Err(error) => {
                self.info = None;
                self.phase = PluginsPhase::Failed(error);
                self.action_error = None;
                None
            }
        }
    }

    /// 开始切换一个已注册工具的启停；条件不满足或已有动作在途时返回 `None`。
    ///
    /// 要求清单已就绪、没有加载或启停请求在途、工具当前确实在清单里，且网关报告
    /// `capabilities.tool_preferences`（存在可持久化的偏好存储）。返回的代数供
    /// `apply_toggle` 丢弃过期响应。
    pub fn begin_toggle(&mut self, tool_name: &str) -> Option<u64> {
        if self.phase != PluginsPhase::Ready || self.in_flight || self.toggling.is_some() {
            return None;
        }
        let info = self.info.as_ref()?;
        if !info.capabilities.tool_preferences
            || !info.tools.iter().any(|tool| tool.name == tool_name)
        {
            return None;
        }
        self.toggle_generation = self.toggle_generation.wrapping_add(1);
        self.toggling = Some(tool_name.to_owned());
        self.action_error = None;
        Some(self.toggle_generation)
    }

    /// 收回一次启停结果；过期代数或没有在途启停时被丢弃并返回 `None`。
    ///
    /// - 成功：用服务端返回的合并后清单替换当前清单（重新拉取后的真实状态），清除 busy/错误；
    /// - 401：进入 `Unauthenticated` 并发事件，清空清单；
    /// - 其它失败：保留此前已确认的清单与阶段，只记录 `action_error`，不把失败显示成成功；
    /// - 响应与契约不一致：保留旧清单并记录 `InvalidResponse`。
    pub fn apply_toggle(
        &mut self,
        epoch: u64,
        result: Result<PluginsInfo, PluginsError>,
    ) -> Option<PluginsEvent> {
        if epoch != self.toggle_generation || self.toggling.is_none() {
            return None;
        }
        self.toggling = None;
        match result {
            Ok(info) if inventory_is_consistent(&info) => {
                self.info = Some(info);
                self.phase = PluginsPhase::Ready;
                self.action_error = None;
                None
            }
            Ok(_) => {
                self.action_error = Some(PluginsError::InvalidResponse);
                None
            }
            Err(error) if error.is_unauthenticated() => {
                self.info = None;
                self.phase = PluginsPhase::Unauthenticated;
                self.action_error = None;
                Some(PluginsEvent::Unauthenticated)
            }
            Err(error) => {
                self.action_error = Some(error);
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 文案（页面内 zh-CN / en-US / ar 小表，不改共享 i18n.rs）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyKey {
    Title,
    Subtitle,
    PerUser,
    Refresh,
    Retry,
    LoadingTitle,
    LoadingBody,
    AuthTitle,
    AuthBody,
    ErrorTitle,
    ErrorForbidden,
    ErrorInvalidRequest,
    ErrorUnavailable,
    ErrorInvalidResponse,
    ErrorUnsupported,
    ErrorUnknown,
    NoticeTitle,
    NoticeBody,
    UnconfiguredTitle,
    UnconfiguredBody,
    ToolsTitle,
    ToolsEmptyTitle,
    ToolsEmptyBody,
    ToolsSchemaNote,
    ToolsToggleUnavailable,
    Enabled,
    Disabled,
    Enable,
    Disable,
    Working,
    ToolNoDescription,
    ProviderTitle,
    ProviderNotConfigured,
    ProviderType,
    ProviderProtocol,
    ProviderModel,
    ProviderCredentials,
    CredentialsConfigured,
    CredentialsMissing,
    ProviderEndpoint,
    NotProvided,
    ProviderProbe,
    Supported,
    NotSupported,
    CapabilitiesTitle,
    CapabilitiesNote,
    Available,
    Unavailable,
    CapabilityWorkspace,
    CapabilitySkills,
    CapabilityMemory,
    CapabilityKnowledge,
    CapabilityNotifications,
    CapabilityAgents,
    CapabilityUsage,
    CapabilityToolPreferences,
}

impl CopyKey {
    #[cfg(test)]
    const ALL: &'static [Self] = &[
        Self::Title,
        Self::Subtitle,
        Self::PerUser,
        Self::Refresh,
        Self::Retry,
        Self::LoadingTitle,
        Self::LoadingBody,
        Self::AuthTitle,
        Self::AuthBody,
        Self::ErrorTitle,
        Self::ErrorForbidden,
        Self::ErrorInvalidRequest,
        Self::ErrorUnavailable,
        Self::ErrorInvalidResponse,
        Self::ErrorUnsupported,
        Self::ErrorUnknown,
        Self::NoticeTitle,
        Self::NoticeBody,
        Self::UnconfiguredTitle,
        Self::UnconfiguredBody,
        Self::ToolsTitle,
        Self::ToolsEmptyTitle,
        Self::ToolsEmptyBody,
        Self::ToolsSchemaNote,
        Self::ToolsToggleUnavailable,
        Self::Enabled,
        Self::Disabled,
        Self::Enable,
        Self::Disable,
        Self::Working,
        Self::ToolNoDescription,
        Self::ProviderTitle,
        Self::ProviderNotConfigured,
        Self::ProviderType,
        Self::ProviderProtocol,
        Self::ProviderModel,
        Self::ProviderCredentials,
        Self::CredentialsConfigured,
        Self::CredentialsMissing,
        Self::ProviderEndpoint,
        Self::NotProvided,
        Self::ProviderProbe,
        Self::Supported,
        Self::NotSupported,
        Self::CapabilitiesTitle,
        Self::CapabilitiesNote,
        Self::Available,
        Self::Unavailable,
        Self::CapabilityWorkspace,
        Self::CapabilitySkills,
        Self::CapabilityMemory,
        Self::CapabilityKnowledge,
        Self::CapabilityNotifications,
        Self::CapabilityAgents,
        Self::CapabilityUsage,
        Self::CapabilityToolPreferences,
    ];

    fn text(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Title, Lang::ZhCn) => "插件",
            (Self::Title, Lang::EnUs) => "Plugins",
            (Self::Title, Lang::Ar) => "الإضافات",
            (Self::Subtitle, Lang::ZhCn) => {
                "网关运行时当前真实拥有的内容：已注册的工具、提供方配置与可用能力；可按当前用户启停工具。"
            }
            (Self::Subtitle, Lang::EnUs) => {
                "What the gateway runtime actually has right now: registered tools, provider settings, and available capabilities. You can enable or disable registered tools for your own account."
            }
            (Self::Subtitle, Lang::Ar) => {
                "ما يملكه وقت تشغيل البوابة فعليًا الآن: الأدوات المسجلة وإعدادات الموفر والقدرات المتاحة. يمكنك تفعيل الأدوات المسجلة أو تعطيلها لحسابك فقط."
            }
            (Self::PerUser, Lang::ZhCn) => "按用户",
            (Self::PerUser, Lang::EnUs) => "Per user",
            (Self::PerUser, Lang::Ar) => "لكل مستخدم",
            (Self::Refresh, Lang::ZhCn) => "刷新",
            (Self::Refresh, Lang::EnUs) => "Refresh",
            (Self::Refresh, Lang::Ar) => "تحديث",
            (Self::Retry, Lang::ZhCn) => "重试",
            (Self::Retry, Lang::EnUs) => "Retry",
            (Self::Retry, Lang::Ar) => "إعادة المحاولة",
            (Self::LoadingTitle, Lang::ZhCn) => "插件",
            (Self::LoadingTitle, Lang::EnUs) => "Plugins",
            (Self::LoadingTitle, Lang::Ar) => "الإضافات",
            (Self::LoadingBody, Lang::ZhCn) => "正在加载运行时清单…",
            (Self::LoadingBody, Lang::EnUs) => "Loading the runtime inventory…",
            (Self::LoadingBody, Lang::Ar) => "جارٍ تحميل جرد وقت التشغيل…",
            (Self::AuthTitle, Lang::ZhCn) => "需要登录",
            (Self::AuthTitle, Lang::EnUs) => "Sign in required",
            (Self::AuthTitle, Lang::Ar) => "يلزم تسجيل الدخول",
            (Self::AuthBody, Lang::ZhCn) => "会话缺失或已过期。请重新登录后查看插件。",
            (Self::AuthBody, Lang::EnUs) => {
                "Your session is missing or has expired. Sign in again to view plugins."
            }
            (Self::AuthBody, Lang::Ar) => {
                "جلستك مفقودة أو منتهية الصلاحية. سجّل الدخول من جديد لعرض الإضافات."
            }
            (Self::ErrorTitle, Lang::ZhCn) => "无法加载插件",
            (Self::ErrorTitle, Lang::EnUs) => "Couldn't load plugins",
            (Self::ErrorTitle, Lang::Ar) => "تعذّر تحميل الإضافات",
            (Self::ErrorForbidden, Lang::ZhCn) => "当前账号无权读取运行时清单。",
            (Self::ErrorForbidden, Lang::EnUs) => "This account can't read the runtime inventory.",
            (Self::ErrorForbidden, Lang::Ar) => "لا يملك هذا الحساب صلاحية قراءة جرد وقت التشغيل.",
            (Self::ErrorInvalidRequest, Lang::ZhCn) => "运行时清单请求被拒绝。",
            (Self::ErrorInvalidRequest, Lang::EnUs) => {
                "The runtime inventory request was rejected."
            }
            (Self::ErrorInvalidRequest, Lang::Ar) => "تم رفض طلب جرد وقت التشغيل.",
            (Self::ErrorUnavailable, Lang::ZhCn) => "网关暂时不可用，请稍后重试。",
            (Self::ErrorUnavailable, Lang::EnUs) => {
                "The gateway is temporarily unavailable. Please try again."
            }
            (Self::ErrorUnavailable, Lang::Ar) => "البوابة غير متاحة مؤقتًا. أعد المحاولة لاحقًا.",
            (Self::ErrorInvalidResponse, Lang::ZhCn) => "网关返回的清单不符合约定。",
            (Self::ErrorInvalidResponse, Lang::EnUs) => {
                "The gateway returned an inventory that doesn't match the contract."
            }
            (Self::ErrorInvalidResponse, Lang::Ar) => "أعادت البوابة جردًا لا يطابق العقد.",
            (Self::ErrorUnsupported, Lang::ZhCn) => "当前客户端不支持运行时清单。",
            (Self::ErrorUnsupported, Lang::EnUs) => {
                "This client doesn't support the runtime inventory."
            }
            (Self::ErrorUnsupported, Lang::Ar) => "هذا العميل لا يدعم جرد وقت التشغيل.",
            (Self::ErrorUnknown, Lang::ZhCn) => "无法加载运行时清单。",
            (Self::ErrorUnknown, Lang::EnUs) => "Couldn't load the runtime inventory.",
            (Self::ErrorUnknown, Lang::Ar) => "تعذّر تحميل جرد وقت التشغيل.",
            (Self::NoticeTitle, Lang::ZhCn) => "尚未实现",
            (Self::NoticeTitle, Lang::EnUs) => "Not implemented yet",
            (Self::NoticeTitle, Lang::Ar) => "لم يُنفَّذ بعد",
            (Self::NoticeBody, Lang::ZhCn) => {
                "MCP 连接、插件安装/卸载与 OAuth 授权尚未实现。本页的工具启停只影响你自己的下一次 Agent 回合，不会安装或连接外部扩展。"
            }
            (Self::NoticeBody, Lang::EnUs) => {
                "MCP connections, plugin installation/removal, and OAuth aren't implemented. Enabling or disabling a tool here only affects your own next agent turns; it never installs or connects an external extension."
            }
            (Self::NoticeBody, Lang::Ar) => {
                "اتصالات MCP وتثبيت الإضافات أو إزالتها وتفويض OAuth لم تُنفَّذ بعد. تفعيل الأدوات أو تعطيلها هنا يؤثر فقط في أدوار الوكيل التالية الخاصة بك، ولا يثبّت أي إضافة خارجية ولا يتصل بها."
            }
            (Self::UnconfiguredTitle, Lang::ZhCn) => "未配置 Agent 运行时",
            (Self::UnconfiguredTitle, Lang::EnUs) => "Agent runtime not configured",
            (Self::UnconfiguredTitle, Lang::Ar) => "وقت تشغيل الوكيل غير مهيأ",
            (Self::UnconfiguredBody, Lang::ZhCn) => {
                "网关没有注入提供方或工具注册表，因此没有工具或提供方信息可展示。"
            }
            (Self::UnconfiguredBody, Lang::EnUs) => {
                "The gateway has no provider or tool registry injected, so there are no tools or provider details to show."
            }
            (Self::UnconfiguredBody, Lang::Ar) => {
                "لم تحقن البوابة موفرًا ولا سجل أدوات، لذا لا توجد أدوات أو تفاصيل موفر للعرض."
            }
            (Self::ToolsTitle, Lang::ZhCn) => "已注册工具",
            (Self::ToolsTitle, Lang::EnUs) => "Registered tools",
            (Self::ToolsTitle, Lang::Ar) => "الأدوات المسجلة",
            (Self::ToolsEmptyTitle, Lang::ZhCn) => "没有已注册工具",
            (Self::ToolsEmptyTitle, Lang::EnUs) => "No tools registered",
            (Self::ToolsEmptyTitle, Lang::Ar) => "لا توجد أدوات مسجلة",
            (Self::ToolsEmptyBody, Lang::ZhCn) => {
                "Agent 的工具注册表为空，因此这里没有列表，也不会伪造条目。"
            }
            (Self::ToolsEmptyBody, Lang::EnUs) => {
                "The agent's tool registry is empty. Nothing is listed, and nothing is faked."
            }
            (Self::ToolsEmptyBody, Lang::Ar) => {
                "سجل أدوات الوكيل فارغ. لا توجد قائمة، ولا تُعرض عناصر وهمية."
            }
            (Self::ToolsSchemaNote, Lang::ZhCn) => {
                "这里只显示工具名称与描述，参数 schema 不会离开网关。"
            }
            (Self::ToolsSchemaNote, Lang::EnUs) => {
                "Only tool names and descriptions are shown. Parameter schemas never leave the gateway."
            }
            (Self::ToolsSchemaNote, Lang::Ar) => {
                "تُعرض أسماء الأدوات وأوصافها فقط، ومخططات المعاملات لا تغادر البوابة."
            }
            (Self::ToolsToggleUnavailable, Lang::ZhCn) => {
                "网关未提供工具偏好存储，本页无法保存启停；显示的是默认启用状态。"
            }
            (Self::ToolsToggleUnavailable, Lang::EnUs) => {
                "This gateway has no tool preference store, so enable/disable can't be saved; the shown state is the default (enabled)."
            }
            (Self::ToolsToggleUnavailable, Lang::Ar) => {
                "لا توفر البوابة مخزن تفضيلات الأدوات، لذا لا يمكن حفظ التفعيل أو التعطيل؛ الحالة المعروضة هي الافتراضية (مفعّلة)."
            }
            (Self::Enabled, Lang::ZhCn) => "已启用",
            (Self::Enabled, Lang::EnUs) => "Enabled",
            (Self::Enabled, Lang::Ar) => "مفعّلة",
            (Self::Disabled, Lang::ZhCn) => "已停用",
            (Self::Disabled, Lang::EnUs) => "Disabled",
            (Self::Disabled, Lang::Ar) => "معطّلة",
            (Self::Enable, Lang::ZhCn) => "启用",
            (Self::Enable, Lang::EnUs) => "Enable",
            (Self::Enable, Lang::Ar) => "تفعيل",
            (Self::Disable, Lang::ZhCn) => "停用",
            (Self::Disable, Lang::EnUs) => "Disable",
            (Self::Disable, Lang::Ar) => "تعطيل",
            (Self::Working, Lang::ZhCn) => "处理中…",
            (Self::Working, Lang::EnUs) => "Working…",
            (Self::Working, Lang::Ar) => "جارٍ التنفيذ…",
            (Self::ToolNoDescription, Lang::ZhCn) => "未提供描述。",
            (Self::ToolNoDescription, Lang::EnUs) => "No description provided.",
            (Self::ToolNoDescription, Lang::Ar) => "لم يُقدَّم وصف.",
            (Self::ProviderTitle, Lang::ZhCn) => "提供方",
            (Self::ProviderTitle, Lang::EnUs) => "Provider",
            (Self::ProviderTitle, Lang::Ar) => "الموفر",
            (Self::ProviderNotConfigured, Lang::ZhCn) => "未配置提供方。",
            (Self::ProviderNotConfigured, Lang::EnUs) => "No provider is configured.",
            (Self::ProviderNotConfigured, Lang::Ar) => "لم يُهيأ أي موفر.",
            (Self::ProviderType, Lang::ZhCn) => "类型",
            (Self::ProviderType, Lang::EnUs) => "Provider",
            (Self::ProviderType, Lang::Ar) => "النوع",
            (Self::ProviderProtocol, Lang::ZhCn) => "协议",
            (Self::ProviderProtocol, Lang::EnUs) => "Protocol",
            (Self::ProviderProtocol, Lang::Ar) => "البروتوكول",
            (Self::ProviderModel, Lang::ZhCn) => "模型",
            (Self::ProviderModel, Lang::EnUs) => "Model",
            (Self::ProviderModel, Lang::Ar) => "النموذج",
            (Self::ProviderCredentials, Lang::ZhCn) => "凭据",
            (Self::ProviderCredentials, Lang::EnUs) => "Credentials",
            (Self::ProviderCredentials, Lang::Ar) => "بيانات الاعتماد",
            (Self::CredentialsConfigured, Lang::ZhCn) => "已配置",
            (Self::CredentialsConfigured, Lang::EnUs) => "Configured",
            (Self::CredentialsConfigured, Lang::Ar) => "مهيأة",
            (Self::CredentialsMissing, Lang::ZhCn) => "未配置",
            (Self::CredentialsMissing, Lang::EnUs) => "Not configured",
            (Self::CredentialsMissing, Lang::Ar) => "غير مهيأة",
            (Self::ProviderEndpoint, Lang::ZhCn) => "端点",
            (Self::ProviderEndpoint, Lang::EnUs) => "Endpoint",
            (Self::ProviderEndpoint, Lang::Ar) => "نقطة النهاية",
            (Self::NotProvided, Lang::ZhCn) => "未提供",
            (Self::NotProvided, Lang::EnUs) => "Not provided",
            (Self::NotProvided, Lang::Ar) => "غير متوفر",
            (Self::ProviderProbe, Lang::ZhCn) => "探活支持",
            (Self::ProviderProbe, Lang::EnUs) => "Probe support",
            (Self::ProviderProbe, Lang::Ar) => "دعم الفحص",
            (Self::Supported, Lang::ZhCn) => "支持",
            (Self::Supported, Lang::EnUs) => "Supported",
            (Self::Supported, Lang::Ar) => "مدعوم",
            (Self::NotSupported, Lang::ZhCn) => "不支持",
            (Self::NotSupported, Lang::EnUs) => "Not supported",
            (Self::NotSupported, Lang::Ar) => "غير مدعوم",
            (Self::CapabilitiesTitle, Lang::ZhCn) => "运行时能力",
            (Self::CapabilitiesTitle, Lang::EnUs) => "Runtime capabilities",
            (Self::CapabilitiesTitle, Lang::Ar) => "قدرات وقت التشغيل",
            (Self::CapabilitiesNote, Lang::ZhCn) => {
                "“可用”只表示网关已注入对应的后端存储，并不代表健康检查通过。"
            }
            (Self::CapabilitiesNote, Lang::EnUs) => {
                "Available means the gateway has injected the backing store. It is not a health check."
            }
            (Self::CapabilitiesNote, Lang::Ar) => {
                "تعني «متاحة» أن البوابة حقنت مخزن البيانات الخلفي فقط، وليست فحصًا للسلامة."
            }
            (Self::Available, Lang::ZhCn) => "可用",
            (Self::Available, Lang::EnUs) => "Available",
            (Self::Available, Lang::Ar) => "متاحة",
            (Self::Unavailable, Lang::ZhCn) => "不可用",
            (Self::Unavailable, Lang::EnUs) => "Unavailable",
            (Self::Unavailable, Lang::Ar) => "غير متاحة",
            (Self::CapabilityWorkspace, Lang::ZhCn) => "工作区",
            (Self::CapabilityWorkspace, Lang::EnUs) => "Workspace",
            (Self::CapabilityWorkspace, Lang::Ar) => "مساحة العمل",
            (Self::CapabilitySkills, Lang::ZhCn) => "技能",
            (Self::CapabilitySkills, Lang::EnUs) => "Skills",
            (Self::CapabilitySkills, Lang::Ar) => "المهارات",
            (Self::CapabilityMemory, Lang::ZhCn) => "记忆",
            (Self::CapabilityMemory, Lang::EnUs) => "Memory",
            (Self::CapabilityMemory, Lang::Ar) => "الذاكرة",
            (Self::CapabilityKnowledge, Lang::ZhCn) => "知识库",
            (Self::CapabilityKnowledge, Lang::EnUs) => "Knowledge",
            (Self::CapabilityKnowledge, Lang::Ar) => "المعرفة",
            (Self::CapabilityNotifications, Lang::ZhCn) => "通知",
            (Self::CapabilityNotifications, Lang::EnUs) => "Notifications",
            (Self::CapabilityNotifications, Lang::Ar) => "الإشعارات",
            (Self::CapabilityAgents, Lang::ZhCn) => "Agent 配置",
            (Self::CapabilityAgents, Lang::EnUs) => "Agent profiles",
            (Self::CapabilityAgents, Lang::Ar) => "ملفات تعريف الوكلاء",
            (Self::CapabilityUsage, Lang::ZhCn) => "用量",
            (Self::CapabilityUsage, Lang::EnUs) => "Usage",
            (Self::CapabilityUsage, Lang::Ar) => "الاستخدام",
            (Self::CapabilityToolPreferences, Lang::ZhCn) => "工具偏好存储",
            (Self::CapabilityToolPreferences, Lang::EnUs) => "Tool preferences",
            (Self::CapabilityToolPreferences, Lang::Ar) => "تفضيلات الأدوات",
        }
    }
}

/// 页面内文案查询（供本文件与测试使用）。
fn copy(lang: Lang, key: CopyKey) -> &'static str {
    key.text(lang)
}

/// 错误类别对应的本地化文案。
fn error_message(lang: Lang, error: PluginsError) -> &'static str {
    match error {
        PluginsError::Unauthenticated => CopyKey::AuthBody.text(lang),
        PluginsError::Forbidden => CopyKey::ErrorForbidden.text(lang),
        PluginsError::InvalidRequest => CopyKey::ErrorInvalidRequest.text(lang),
        PluginsError::Unavailable => CopyKey::ErrorUnavailable.text(lang),
        PluginsError::InvalidResponse => CopyKey::ErrorInvalidResponse.text(lang),
        PluginsError::Unsupported => CopyKey::ErrorUnsupported.text(lang),
        PluginsError::Unknown => CopyKey::ErrorUnknown.text(lang),
    }
}

/// 错误类别对应的线性图标。
fn error_icon(error: PluginsError) -> IconKind {
    match error {
        PluginsError::Unauthenticated => IconKind::User,
        PluginsError::Forbidden => IconKind::CircleX,
        PluginsError::InvalidRequest => IconKind::CircleAlert,
        PluginsError::Unavailable => IconKind::TriangleAlert,
        PluginsError::InvalidResponse => IconKind::Info,
        PluginsError::Unsupported => IconKind::Info,
        PluginsError::Unknown => IconKind::CircleHelp,
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 可独立挂载的 Plugins 页面实体（实现 GPUI [`Render`]）。
///
/// 用 `cx.new(|_| PluginsPage::new(client, palette, lang))` 创建；首次渲染自动读取一次清单，
/// 之后只有用户点击刷新或宿主调用 [`PluginsPage::refresh`] 才会重新请求。页面没有任何
/// 启停/安装/连接/授权控件。
pub struct PluginsPage {
    controller: PluginsController,
    mcp: McpView,
    palette: DshPalette,
    lang: Lang,
    started: bool,
}

impl EventEmitter<PluginsEvent> for PluginsPage {}

impl PluginsPage {
    /// 用真实客户端创建页面；`None` 时显示真实的 Unsupported 状态，不发起请求。
    ///
    /// `client` 为 `Some` 时内部包装为 [`ClientPluginsSource`]，MCP 管理区同时包装为
    /// [`ClientMcpSource`]（两个数据源共享同一个客户端/令牌）。
    pub fn new(client: Option<Arc<dyn ChironClient>>, palette: DshPalette, lang: Lang) -> Self {
        match client {
            Some(client) => Self::with_sources(
                Arc::new(ClientPluginsSource::new(client.clone())),
                Arc::new(ClientMcpSource::new(client)),
                palette,
                lang,
            ),
            None => Self::without_source(palette, lang),
        }
    }

    /// 用任意 [`PluginsSource`] 创建页面（测试或宿主自定义 transport）。
    ///
    /// MCP 管理区此时没有数据源，会显示真实的 Unsupported 状态；需要 MCP 时使用
    /// [`PluginsPage::with_sources`]。
    pub fn with_source(source: Arc<dyn PluginsSource>, palette: DshPalette, lang: Lang) -> Self {
        Self {
            controller: PluginsController::new(Some(source)),
            mcp: McpView::new(None),
            palette,
            lang,
            started: false,
        }
    }

    /// 用独立的插件清单数据源与 MCP 管理数据源创建页面（测试或宿主自定义 transport）。
    pub fn with_sources(
        source: Arc<dyn PluginsSource>,
        mcp_source: Arc<dyn McpSource>,
        palette: DshPalette,
        lang: Lang,
    ) -> Self {
        Self {
            controller: PluginsController::new(Some(source)),
            mcp: McpView::new(Some(mcp_source)),
            palette,
            lang,
            started: false,
        }
    }

    fn without_source(palette: DshPalette, lang: Lang) -> Self {
        Self {
            controller: PluginsController::new(None),
            mcp: McpView::new(None),
            palette,
            lang,
            started: false,
        }
    }

    /// 当前状态快照（供测试与 Shell 读取）。
    pub fn state(&self) -> PluginsState {
        self.controller.state()
    }

    /// 只读控制器（用于测试、诊断或宿主读取状态）。
    pub fn controller(&self) -> &PluginsController {
        &self.controller
    }

    /// 当前主题色板。
    pub fn palette(&self) -> DshPalette {
        self.palette
    }

    /// 主题切换时由 Shell 调用，随后 `cx.notify()` 重绘。
    pub fn set_palette(&mut self, palette: DshPalette) {
        self.palette = palette;
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 语言切换时由 Shell 调用（`ar` 的 RTL 布局方向由宿主同步），随后重绘。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 重新读取运行时清单（清空旧清单）；没有 source 或已有请求在途时返回 `false`。
    pub fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_refresh() else {
            return false;
        };
        let Some(source) = self.controller.source().cloned() else {
            return false;
        };
        // 页头刷新同时重新读取 MCP 管理区；MCP 有独立的数据源与状态机。
        let _ = self.mcp_refresh(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_plugins()
                .await
                .map_err(|error| PluginsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_load(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn start_toggle(&mut self, tool_name: String, enable: bool, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_toggle(&tool_name) else {
            cx.notify();
            return;
        };
        let Some(source) = self.controller.source().cloned() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .set_plugin_tool_enabled(&tool_name, enable)
                .await
                .map_err(|error| PluginsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_toggle(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_toggle_click(
        &mut self,
        tool_name: String,
        enable: bool,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_toggle(tool_name, enable, cx);
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_10))
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_H1,
                        )
                        .child(copy(lang, CopyKey::Title)),
                    )
                    .child(
                        Badge::new(palette, copy(lang, CopyKey::PerUser))
                            .tone(BadgeTone::Outline)
                            .icon(IconKind::User),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(copy(lang, CopyKey::Subtitle)),
            )
    }

    fn notice(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div().flex_none().mt(px(1.0)).child(
                    Icon::new(IconKind::Info)
                        .size(16.0)
                        .color(color(palette.label.secondary)),
                ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(copy(lang, CopyKey::NoticeTitle)),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(copy(lang, CopyKey::NoticeBody)),
                    ),
            )
    }

    fn controls(&self, state: &PluginsState, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let loading = state.phase == PluginsPhase::Loading;
        let busy = loading || state.toggling.is_some();
        let has_source = self.controller.source().is_some();
        div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(div().flex_1())
            .child(
                IconButton::new(
                    "plugins.refresh",
                    palette,
                    IconKind::Refresh,
                    copy(lang, CopyKey::Refresh),
                )
                .size(ButtonSize::Sm)
                .disabled(busy || !has_source)
                .on_click(cx.listener(Self::on_refresh_click)),
            )
    }

    /// 启停动作失败时的非致命错误横幅；列表仍显示上一次已确认的真实状态。
    fn action_banner(&self, error: PluginsError, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div().flex_none().mt(px(1.0)).child(
                    Icon::new(IconKind::TriangleAlert)
                        .size(16.0)
                        .color(color(palette.accessible.warning)),
                ),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.warning)),
                    DSH_TYPE_SMALL,
                )
                .child(error_message(lang, error)),
            )
    }

    fn state_panel(
        &self,
        icon: IconKind,
        title: &'static str,
        body: &'static str,
        show_retry: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .flex_1()
            .min_h(px(STATE_PANEL_MIN_HEIGHT))
            .items_center()
            .justify_center()
            .gap(px(DSH_SPACE_12))
            .p(px(DSH_SPACE_24))
            .child(
                div()
                    .size(px(44.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(icon)
                            .size(22.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .max_w(px(STATE_PANEL_TEXT_WIDTH))
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_M,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .max_w(px(STATE_PANEL_TEXT_WIDTH))
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(body),
            )
            .when(show_retry, |this| {
                this.child(
                    Button::primary("plugins.retry", palette)
                        .label(copy(lang, CopyKey::Retry))
                        .icon(IconKind::Refresh)
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(Self::on_refresh_click)),
                )
            })
    }

    fn unconfigured_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div().flex_none().mt(px(1.0)).child(
                    Icon::new(IconKind::Info)
                        .size(16.0)
                        .color(color(palette.accessible.warning)),
                ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(copy(lang, CopyKey::UnconfiguredTitle)),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(copy(lang, CopyKey::UnconfiguredBody)),
                    ),
            )
    }

    fn section_heading(
        &self,
        title: &'static str,
        icon: IconKind,
        badge: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_M,
                )
                .child(title),
            )
            .when_some(badge, |this, label| {
                this.child(
                    Badge::new(palette, label)
                        .tone(BadgeTone::Neutral)
                        .icon(icon),
                )
            })
    }

    fn tools_section(
        &self,
        state: &PluginsState,
        info: &PluginsInfo,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let toggling = state.toggling.as_deref();
        let busy = toggling.is_some();
        let can_toggle = info.capabilities.tool_preferences;
        let empty = info.tools.is_empty();
        let list: AnyElement = if empty {
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .gap(px(DSH_SPACE_6))
                .p(px(DSH_SPACE_20))
                .rounded(px(DSH_RADIUS_XL))
                .bg(color(palette.bg.layer_2))
                .child(
                    Icon::new(IconKind::Wrench)
                        .size(22.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(copy(lang, CopyKey::ToolsEmptyTitle)),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(copy(lang, CopyKey::ToolsEmptyBody)),
                )
                .into_any_element()
        } else {
            let mut list = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_8));
            for tool in &info.tools {
                list = list.child(self.tool_row(
                    tool,
                    toggling == Some(tool.name.as_str()),
                    busy,
                    can_toggle,
                    cx,
                ));
            }
            list.into_any_element()
        };
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(self.section_heading(
                copy(lang, CopyKey::ToolsTitle),
                IconKind::Wrench,
                Some(info.tools.len().to_string()),
                cx,
            ))
            .child(list)
            .when(!can_toggle, |this| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(copy(lang, CopyKey::ToolsToggleUnavailable)),
                )
            })
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(copy(lang, CopyKey::ToolsSchemaNote)),
            )
    }

    fn tool_row(
        &self,
        tool: &RuntimeToolInfo,
        toggling: bool,
        busy: bool,
        can_toggle: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let description = if tool.description.trim().is_empty() {
            copy(lang, CopyKey::ToolNoDescription)
        } else {
            tool.description.as_str()
        };
        let toggle_id = format!("plugins-tool-toggle-{}", tool.name);
        let toggle_name = tool.name.clone();
        let toggle_button = if toggling {
            Button::ghost(toggle_id.clone(), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(copy(lang, CopyKey::Working))
                .disabled(true)
        } else if tool.enabled {
            Button::outline(toggle_id.clone(), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::CircleX)
                .label(copy(lang, CopyKey::Disable))
                .disabled(busy || !can_toggle)
                .accessibility_id(toggle_id)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_name.clone(), false, event, window, cx);
                }))
        } else {
            Button::outline(toggle_id.clone(), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Zap)
                .label(copy(lang, CopyKey::Enable))
                .disabled(busy || !can_toggle)
                .accessibility_id(toggle_id)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_name.clone(), true, event, window, cx);
                }))
        };
        div()
            .id(format!("plugins.tool.{}", tool.name))
            .accessibility_id(format!("plugins.tool.{}", tool.name))
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                div().flex_none().mt(px(2.0)).child(
                    Icon::new(IconKind::Wrench)
                        .size(16.0)
                        .color(color(palette.label.secondary)),
                ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(tool.name.clone()),
                            )
                            .child(
                                Badge::new(
                                    palette,
                                    copy(
                                        lang,
                                        if tool.enabled {
                                            CopyKey::Enabled
                                        } else {
                                            CopyKey::Disabled
                                        },
                                    ),
                                )
                                .tone(if tool.enabled {
                                    BadgeTone::Success
                                } else {
                                    BadgeTone::Quiet
                                })
                                .icon(if tool.enabled {
                                    IconKind::CircleCheck
                                } else {
                                    IconKind::CircleX
                                }),
                            ),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(description.to_owned()),
                    ),
            )
            .child(div().flex_none().child(toggle_button))
    }

    fn info_row(
        &self,
        label: &'static str,
        value: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_12))
            .w_full()
            .min_w_0()
            .child(
                apply_type(
                    div()
                        .flex_none()
                        .min_w(px(96.0))
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_SMALL,
                )
                .child(value.to_owned()),
            )
    }

    fn provider_rows(
        &self,
        provider: &ModelProviderInfo,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let model = provider
            .model
            .clone()
            .unwrap_or_else(|| copy(lang, CopyKey::NotProvided).to_owned());
        let endpoint = provider
            .endpoint_origin
            .clone()
            .unwrap_or_else(|| copy(lang, CopyKey::NotProvided).to_owned());
        let credentials = if provider.credentials_configured {
            copy(lang, CopyKey::CredentialsConfigured)
        } else {
            copy(lang, CopyKey::CredentialsMissing)
        };
        let probe = if provider.probe_supported {
            copy(lang, CopyKey::Supported)
        } else {
            copy(lang, CopyKey::NotSupported)
        };
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(self.info_row(
                copy(lang, CopyKey::ProviderType),
                &provider.provider_type,
                cx,
            ))
            .child(self.info_row(
                copy(lang, CopyKey::ProviderProtocol),
                &provider.protocol,
                cx,
            ))
            .child(self.info_row(copy(lang, CopyKey::ProviderModel), &model, cx))
            .child(self.info_row(copy(lang, CopyKey::ProviderCredentials), credentials, cx))
            .child(self.info_row(copy(lang, CopyKey::ProviderEndpoint), &endpoint, cx))
            .child(self.info_row(copy(lang, CopyKey::ProviderProbe), probe, cx))
    }

    fn provider_section(&self, info: &PluginsInfo, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(self.section_heading(
                copy(lang, CopyKey::ProviderTitle),
                IconKind::Cpu,
                None,
                cx,
            ))
            .child(match &info.provider {
                Some(provider) => self.provider_rows(provider, cx).into_any_element(),
                None => apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .p(px(DSH_SPACE_12))
                        .rounded(px(DSH_RADIUS_LG))
                        .bg(color(palette.bg.layer_2))
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(copy(lang, CopyKey::ProviderNotConfigured))
                .into_any_element(),
            })
    }

    fn capability_row(
        &self,
        capability: RuntimeCapability,
        available: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let id = capability.id();
        div()
            .id(format!("plugins.capability.{id}"))
            .accessibility_id(format!("plugins.capability.{id}"))
            .flex_row_dir(cx)
            .items_center()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .py(px(DSH_SPACE_8))
            .child(
                div().flex_none().child(
                    Icon::new(capability.icon())
                        .size(16.0)
                        .color(color(palette.label.secondary)),
                ),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL,
                )
                .child(capability.label(lang)),
            )
            .child(
                Badge::new(
                    palette,
                    if available {
                        copy(lang, CopyKey::Available)
                    } else {
                        copy(lang, CopyKey::Unavailable)
                    },
                )
                .tone(if available {
                    BadgeTone::Success
                } else {
                    BadgeTone::Quiet
                })
                .icon(if available {
                    IconKind::Check
                } else {
                    IconKind::CircleX
                }),
            )
    }

    fn capabilities_section(
        &self,
        capabilities: &RuntimeCapabilities,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let mut list = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_2))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2));
        for capability in RuntimeCapability::ALL {
            list =
                list.child(self.capability_row(capability, capability.available(capabilities), cx));
        }
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(self.section_heading(
                copy(lang, CopyKey::CapabilitiesTitle),
                IconKind::Sparkles,
                None,
                cx,
            ))
            .child(list)
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(copy(lang, CopyKey::CapabilitiesNote)),
            )
    }

    fn ready_body(&self, state: &PluginsState, cx: &mut Context<Self>) -> AnyElement {
        let Some(info) = state.info.as_ref() else {
            return self
                .state_panel(
                    IconKind::Info,
                    copy(self.lang, CopyKey::ErrorTitle),
                    copy(self.lang, CopyKey::ErrorInvalidResponse),
                    self.controller.source().is_some(),
                    cx,
                )
                .into_any_element();
        };
        let mut content = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_16));
        if let Some(error) = state.action_error {
            content = content.child(self.action_banner(error, cx));
        }
        if !info.agent_configured {
            content = content.child(self.unconfigured_banner(cx));
        }
        content = content.child(self.mcp_section(cx));
        content = content.child(self.tools_section(state, info, cx));
        content = content.child(self.provider_section(info, cx));
        content = content.child(self.capabilities_section(&info.capabilities, cx));
        content.into_any_element()
    }

    fn unauthorized_retry(&self) -> bool {
        self.controller.source().is_some()
    }

    fn body(&self, state: &PluginsState, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.lang;
        match &state.phase {
            PluginsPhase::Loading => self
                .state_panel(
                    IconKind::Spinner,
                    copy(lang, CopyKey::LoadingTitle),
                    copy(lang, CopyKey::LoadingBody),
                    false,
                    cx,
                )
                .into_any_element(),
            PluginsPhase::Unauthenticated => self
                .state_panel(
                    IconKind::User,
                    copy(lang, CopyKey::AuthTitle),
                    copy(lang, CopyKey::AuthBody),
                    self.unauthorized_retry(),
                    cx,
                )
                .into_any_element(),
            PluginsPhase::Failed(error) => self
                .state_panel(
                    error_icon(*error),
                    copy(lang, CopyKey::ErrorTitle),
                    error_message(lang, *error),
                    *error != PluginsError::Unsupported && self.unauthorized_retry(),
                    cx,
                )
                .into_any_element(),
            PluginsPhase::Ready => self.ready_body(state, cx),
        }
    }
}

impl Render for PluginsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 首屏只加载一次；重试/刷新由按钮或宿主显式触发。
        if !self.started {
            self.started = true;
            self.refresh(cx);
        }
        // 创建 MCP 输入框并把编辑中的服务器一次性填入（之后不覆盖用户输入）。
        self.mcp_prepare(window, cx);
        let palette = self.palette;
        let state = self.state();
        div()
            .id("plugins-page")
            .accessibility_id("plugins-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(PLUGINS_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_16))
                    .px(px(DSH_SPACE_24))
                    .pt(px(28.0))
                    .pb(px(DSH_SPACE_24))
                    .child(self.header(cx))
                    .child(self.notice(cx))
                    .child(self.controls(&state, cx))
                    .child(self.body(&state, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use chiron_client::TransportErrorKind;

    use super::{
        CopyKey, PluginsController, PluginsError, PluginsEvent, PluginsPage, PluginsPhase,
        PluginsSource, PluginsState, RuntimeCapability, copy, error_icon, error_message,
    };
    use crate::dsh_theme::DSH_DARK;
    use crate::i18n::Lang;
    use crate::icons::IconKind;

    use chiron_client::{
        ClientError, ModelProviderInfo, PluginsInfo, RuntimeCapabilities, RuntimeToolInfo,
    };

    /// 最小 fake source：只实现页面用到的读取与启停，按脚本顺序返回结果。
    struct FakePluginsSource {
        results: Mutex<VecDeque<Result<PluginsInfo, ClientError>>>,
        toggles: Mutex<VecDeque<Result<PluginsInfo, ClientError>>>,
        toggle_calls: Mutex<Vec<(String, bool)>>,
        calls: Mutex<u32>,
    }

    impl FakePluginsSource {
        fn new(results: Vec<Result<PluginsInfo, ClientError>>) -> Self {
            Self {
                results: Mutex::new(results.into()),
                toggles: Mutex::new(VecDeque::new()),
                toggle_calls: Mutex::new(Vec::new()),
                calls: Mutex::new(0),
            }
        }

        fn with_toggles(self, toggles: Vec<Result<PluginsInfo, ClientError>>) -> Self {
            *self.toggles.lock().expect("toggles lock") = toggles.into();
            self
        }

        fn calls(&self) -> u32 {
            *self.calls.lock().expect("calls lock")
        }

        fn toggle_calls(&self) -> Vec<(String, bool)> {
            self.toggle_calls.lock().expect("toggle calls lock").clone()
        }
    }

    impl PluginsSource for FakePluginsSource {
        fn get_plugins(&self) -> super::PluginsFuture<'_, Result<PluginsInfo, ClientError>> {
            Box::pin(async move {
                *self.calls.lock().expect("calls lock") += 1;
                self.results
                    .lock()
                    .expect("results lock")
                    .pop_front()
                    .unwrap_or_else(|| {
                        Err(ClientError::Unsupported("no scripted result".to_owned()))
                    })
            })
        }

        fn set_plugin_tool_enabled<'a>(
            &'a self,
            name: &'a str,
            enabled: bool,
        ) -> super::PluginsFuture<'a, Result<PluginsInfo, ClientError>> {
            Box::pin(async move {
                self.toggle_calls
                    .lock()
                    .expect("toggle calls lock")
                    .push((name.to_owned(), enabled));
                self.toggles
                    .lock()
                    .expect("toggles lock")
                    .pop_front()
                    .unwrap_or_else(|| {
                        Err(ClientError::Unsupported(
                            "no scripted toggle result".to_owned(),
                        ))
                    })
            })
        }
    }

    fn status_error(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("test error".to_owned()),
        }
    }

    fn provider() -> ModelProviderInfo {
        ModelProviderInfo {
            provider_type: "openai_compatible".to_owned(),
            protocol: "openai_chat_completions".to_owned(),
            model: Some("stub-model".to_owned()),
            credentials_configured: true,
            endpoint_origin: Some("http://127.0.0.1:9".to_owned()),
            probe_supported: true,
        }
    }

    fn tool(name: &str, description: &str) -> RuntimeToolInfo {
        RuntimeToolInfo {
            name: name.to_owned(),
            description: description.to_owned(),
            enabled: true,
        }
    }

    fn configured_info() -> PluginsInfo {
        PluginsInfo {
            agent_configured: true,
            tools: vec![tool("alpha", "alpha tool"), tool("zeta", "zeta tool")],
            provider: Some(provider()),
            reason: None,
            capabilities: RuntimeCapabilities {
                workspace: true,
                skills: true,
                memory: false,
                knowledge: true,
                notifications: true,
                agents: true,
                usage: true,
                tool_preferences: true,
            },
        }
    }

    fn empty_configured_info() -> PluginsInfo {
        PluginsInfo {
            agent_configured: true,
            tools: Vec::new(),
            provider: Some(provider()),
            reason: None,
            capabilities: RuntimeCapabilities::default(),
        }
    }

    fn unconfigured_info() -> PluginsInfo {
        PluginsInfo {
            agent_configured: false,
            tools: Vec::new(),
            provider: None,
            reason: Some("agent_not_configured".to_owned()),
            capabilities: RuntimeCapabilities {
                skills: true,
                memory: true,
                ..RuntimeCapabilities::default()
            },
        }
    }

    /// 最小 fake 不含真实等待：同步轮询一次即可拿到结果（UI crate 不依赖 tokio）。
    fn block_on_ready<F: std::future::Future>(future: F) -> F::Output {
        use std::pin::pin;
        use std::task::{Context, Poll};

        let mut future = pin!(future);
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fake plugins source must resolve immediately"),
        }
    }

    fn load_into(controller: &mut PluginsController) -> (u64, Result<PluginsInfo, PluginsError>) {
        let source = controller.source().cloned().expect("source");
        let epoch = controller.begin_refresh().expect("refresh request");
        assert_eq!(controller.phase(), &PluginsPhase::Loading);
        let result =
            block_on_ready(source.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        (epoch, result)
    }

    #[test]
    fn controller_loads_ready_empty_unconfigured_and_emits_401() {
        let fake = Arc::new(FakePluginsSource::new(vec![
            Ok(configured_info()),
            Ok(empty_configured_info()),
            Ok(unconfigured_info()),
            Err(ClientError::Unauthenticated("expired".to_owned())),
            Err(status_error(403, "forbidden")),
            Err(status_error(500, "internal_error")),
            Ok(configured_info()),
        ]));
        let mut controller = PluginsController::new(Some(fake.clone()));
        assert_eq!(controller.phase(), &PluginsPhase::Loading);
        assert_eq!(controller.state().info, None);
        let source = Arc::clone(&fake);

        // 1) 配置齐全：工具、Provider、能力全部来自 source。
        let epoch = controller.begin_refresh().expect("first request");
        assert!(
            controller.begin_refresh().is_none(),
            "no overlapping refresh"
        );
        let result =
            block_on_ready(source.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.phase(), &PluginsPhase::Ready);
        let info = controller.info().expect("loaded inventory");
        assert!(info.agent_configured);
        assert_eq!(info.tools.len(), 2);
        assert_eq!(info.tools[0].name, "alpha");
        assert!(info.provider.is_some());
        assert!(info.capabilities.workspace);
        assert!(!info.capabilities.memory);
        // 过期代数被丢弃。
        assert_eq!(controller.apply_load(epoch, Ok(configured_info())), None);

        // 2) 已配置但工具为空：Ready + 真实空清单，不是错误。
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        let state = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        assert!(state.info.is_some());
        assert!(state.info.as_ref().expect("ready info").tools.is_empty());

        // 3) 未配置 Agent：Ready 但明确 agent_configured=false、无工具/Provider。
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        let state = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        let info = state.info.as_ref().expect("unconfigured info");
        assert!(!info.agent_configured);
        assert!(info.provider.is_none());
        assert!(info.tools.is_empty());
        assert!(info.capabilities.skills);

        // 4) 401：进入 Unauthenticated 并发事件。
        let source = controller.source().cloned().expect("source");
        let epoch = controller.begin_refresh().expect("refresh");
        let result =
            block_on_ready(source.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        assert_eq!(
            controller.apply_load(epoch, result),
            Some(PluginsEvent::Unauthenticated)
        );
        assert_eq!(controller.phase(), &PluginsPhase::Unauthenticated);
        assert!(controller.info().is_none());

        // 5) 403 / 500：Failed 对应类别，无事件。
        for expected in [PluginsError::Forbidden, PluginsError::Unavailable] {
            let source = controller.source().cloned().expect("source");
            let epoch = controller.begin_refresh().expect("retry request");
            let result = block_on_ready(source.get_plugins())
                .map_err(|error| PluginsError::from_client(&error));
            assert_eq!(controller.apply_load(epoch, result), None);
            assert_eq!(controller.phase(), &PluginsPhase::Failed(expected));
            assert!(controller.info().is_none());
        }

        // 6) 失败后重试成功 → Ready。
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.phase(), &PluginsPhase::Ready);
        assert!(controller.info().is_some());
        assert_eq!(fake.calls(), 7);
    }

    #[test]
    fn controller_rejects_inconsistent_sources_and_has_real_unsupported_state_without_source() {
        let inconsistent = [
            // configured=true without provider
            PluginsInfo {
                provider: None,
                ..configured_info()
            },
            // unconfigured but provider present
            PluginsInfo {
                agent_configured: false,
                provider: Some(provider()),
                ..unconfigured_info()
            },
            // unconfigured but tools present
            PluginsInfo {
                agent_configured: false,
                provider: None,
                tools: vec![tool("ghost", "should not render")],
                ..unconfigured_info()
            },
            // empty tool name
            PluginsInfo {
                tools: vec![tool(" ", "bad")],
                ..configured_info()
            },
            // duplicate tool names
            PluginsInfo {
                tools: vec![tool("dup", "a"), tool("dup", "b")],
                ..configured_info()
            },
        ];
        for info in inconsistent {
            let fake = Arc::new(FakePluginsSource::new(vec![Ok(info)]));
            let mut controller = PluginsController::new(Some(fake.clone()));
            let epoch = controller.begin_refresh().expect("refresh");
            let result = block_on_ready(fake.get_plugins())
                .map_err(|error| PluginsError::from_client(&error));
            assert_eq!(controller.apply_load(epoch, result), None);
            assert_eq!(
                controller.phase(),
                &PluginsPhase::Failed(PluginsError::InvalidResponse)
            );
            assert!(controller.info().is_none());
        }

        // 没有 client/store：真实 Unsupported，不发请求，也不能刷新（不伪造空清单）。
        let mut controller = PluginsController::new(None);
        assert_eq!(
            controller.phase(),
            &PluginsPhase::Failed(PluginsError::Unsupported)
        );
        assert!(controller.source().is_none());
        assert!(controller.begin_refresh().is_none());
        assert_eq!(controller.state().info, None);
        // mark_unavailable 同样收敛到 Unsupported。
        let fake = Arc::new(FakePluginsSource::new(vec![Ok(configured_info())]));
        let mut controller = PluginsController::new(Some(fake));
        controller.mark_unavailable();
        assert_eq!(
            controller.phase(),
            &PluginsPhase::Failed(PluginsError::Unsupported)
        );
        assert!(controller.begin_refresh().is_none());
    }

    fn configured_info_with_alpha(enabled: bool) -> PluginsInfo {
        let mut info = configured_info();
        info.tools[0].enabled = enabled;
        info
    }

    #[test]
    fn controller_toggles_tools_with_busy_scoped_errors_and_refreshed_inventory() {
        let inconsistent = PluginsInfo {
            provider: None,
            ..configured_info()
        };
        let fake = Arc::new(
            FakePluginsSource::new(vec![Ok(configured_info()), Ok(configured_info())])
                .with_toggles(vec![
                    Ok(configured_info_with_alpha(false)),
                    Err(status_error(403, "forbidden")),
                    Err(ClientError::Unauthenticated("expired".to_owned())),
                    Ok(inconsistent),
                ]),
        );
        let mut controller = PluginsController::new(Some(fake.clone()));

        // 首屏加载期间不能启停。
        assert!(controller.begin_toggle("alpha").is_none());
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.phase(), &PluginsPhase::Ready);
        assert!(controller.begin_toggle("missing").is_none());

        // 停用 alpha：请求期间 busy；成功用服务端返回的合并清单替换当前清单。
        let toggle = controller.begin_toggle("alpha").expect("toggle starts");
        assert_eq!(controller.state().toggling.as_deref(), Some("alpha"));
        assert!(
            controller.begin_toggle("zeta").is_none(),
            "one toggle at a time"
        );
        assert!(
            controller.begin_refresh().is_none(),
            "refresh waits for the toggle"
        );
        let result = block_on_ready(fake.set_plugin_tool_enabled("alpha", false))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_toggle(toggle, result), None);
        let state = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        assert_eq!(state.toggling, None);
        assert_eq!(state.action_error, None);
        assert!(!state.info.as_ref().expect("info").tools[0].enabled);
        assert!(state.info.as_ref().expect("info").tools[1].enabled);
        // 过期代数的结果和重复结果被丢弃。
        assert_eq!(controller.apply_toggle(toggle, Ok(configured_info())), None);
        assert!(!controller.state().info.as_ref().expect("info").tools[0].enabled);

        // 403：保留上一次已确认的清单，记录 action_error，不伪造成功。
        let toggle = controller.begin_toggle("alpha").expect("toggle starts");
        let result = block_on_ready(fake.set_plugin_tool_enabled("alpha", true))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_toggle(toggle, result), None);
        let state = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        assert!(state.toggling.is_none());
        assert_eq!(state.action_error, Some(PluginsError::Forbidden));
        assert!(
            !state.info.as_ref().expect("info").tools[0].enabled,
            "failed toggle must keep the last confirmed state"
        );

        // 下一次启停开始时清除旧错误；401 进入 Unauthenticated 并发出事件。
        let toggle = controller.begin_toggle("alpha").expect("toggle starts");
        assert!(controller.state().action_error.is_none());
        let result = block_on_ready(fake.set_plugin_tool_enabled("alpha", true))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(
            controller.apply_toggle(toggle, result),
            Some(PluginsEvent::Unauthenticated)
        );
        assert_eq!(controller.phase(), &PluginsPhase::Unauthenticated);
        assert!(controller.info().is_none());

        // 401 后可重新拉取恢复。
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.phase(), &PluginsPhase::Ready);
        assert!(controller.info().is_some());

        // 返回的清单与契约不一致：保留旧清单并记录 InvalidResponse。
        let toggle = controller.begin_toggle("alpha").expect("toggle starts");
        let result = block_on_ready(fake.set_plugin_tool_enabled("alpha", true))
            .map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_toggle(toggle, result), None);
        let state = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        assert!(state.toggling.is_none());
        assert_eq!(state.action_error, Some(PluginsError::InvalidResponse));
        assert!(state.info.as_ref().expect("info").tools[0].enabled);

        assert_eq!(
            fake.toggle_calls(),
            vec![
                ("alpha".to_owned(), false),
                ("alpha".to_owned(), true),
                ("alpha".to_owned(), true),
                ("alpha".to_owned(), true),
            ]
        );
    }

    #[test]
    fn toggles_are_unavailable_without_the_preference_store_capability() {
        let mut info = configured_info();
        info.capabilities.tool_preferences = false;
        let fake = Arc::new(FakePluginsSource::new(vec![Ok(info)]));
        let mut controller = PluginsController::new(Some(fake.clone()));
        let (epoch, result) = load_into(&mut controller);
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.phase(), &PluginsPhase::Ready);
        assert!(controller.info().expect("info").tools[0].enabled);
        assert!(
            controller.begin_toggle("alpha").is_none(),
            "cannot toggle when the gateway has no preference store"
        );
        assert!(fake.toggle_calls().is_empty());
    }

    #[test]
    fn page_without_client_or_store_is_unsupported_and_setters_change_theme_and_language() {
        let palette = DSH_DARK.palette;
        let page = PluginsPage::new(None, palette, Lang::ZhCn);
        assert_eq!(
            page.state().phase,
            PluginsPhase::Failed(PluginsError::Unsupported)
        );
        assert!(page.state().info.is_none());
        assert!(page.controller().source().is_none());
        assert_eq!(page.palette(), palette);
        assert_eq!(page.lang(), Lang::ZhCn);

        let mut page = PluginsPage::with_source(
            Arc::new(FakePluginsSource::new(Vec::new())),
            palette,
            Lang::EnUs,
        );
        assert_eq!(page.state().phase, PluginsPhase::Loading);
        assert_eq!(page.lang(), Lang::EnUs);
        page.set_lang(Lang::Ar);
        assert_eq!(page.lang(), Lang::Ar);
        assert!(page.lang().is_rtl());
        page.set_lang(Lang::ZhCn);
        assert!(!page.lang().is_rtl());
        let other = crate::dsh_theme::DSH_LIGHT.palette;
        page.set_palette(other);
        assert_eq!(page.palette(), other);
        assert_ne!(other, palette);
    }

    #[test]
    fn fake_source_drives_load_ready_empty_and_page_sets_loading() {
        let fake = Arc::new(FakePluginsSource::new(vec![
            Ok(configured_info()),
            Ok(empty_configured_info()),
        ]));
        let mut controller = PluginsController::new(Some(fake.clone()));
        assert_eq!(controller.phase(), &PluginsPhase::Loading);

        // 第一页：工具 + Provider + 能力。
        let epoch = controller.begin_refresh().expect("first refresh");
        let result =
            block_on_ready(fake.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_load(epoch, result), None);
        assert_eq!(controller.info().expect("loaded info").tools.len(), 2);

        // 第二页：真实空工具（已配置）。
        let source = controller.source().cloned().expect("source");
        let epoch = controller.begin_refresh().expect("second refresh");
        let result =
            block_on_ready(source.get_plugins()).map_err(|error| PluginsError::from_client(&error));
        assert_eq!(controller.apply_load(epoch, result), None);
        let state: PluginsState = controller.state();
        assert_eq!(state.phase, PluginsPhase::Ready);
        assert!(state.info.expect("ready").tools.is_empty());
        assert_eq!(fake.calls(), 2);

        // 页面实体用 fake source 构造时处于 Loading，而不是伪造 Ready。
        let page = PluginsPage::with_source(fake, DSH_DARK.palette, Lang::EnUs);
        assert_eq!(page.state().phase, PluginsPhase::Loading);
        assert!(page.controller().source().is_some());
    }

    #[test]
    fn error_mapping_and_local_copy_cover_all_three_languages() {
        assert_eq!(
            PluginsError::from_client(&status_error(401, "unauthorized")),
            PluginsError::Unauthenticated
        );
        assert_eq!(
            PluginsError::from_client(&status_error(403, "forbidden")),
            PluginsError::Forbidden
        );
        assert_eq!(
            PluginsError::from_client(&status_error(400, "bad_request")),
            PluginsError::InvalidRequest
        );
        assert_eq!(
            PluginsError::from_client(&status_error(404, "not_found")),
            PluginsError::Unsupported
        );
        assert_eq!(
            PluginsError::from_client(&status_error(500, "internal_error")),
            PluginsError::Unavailable
        );
        assert_eq!(
            PluginsError::from_client(&ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                message: "timed out".to_owned(),
            }),
            PluginsError::Unavailable
        );
        assert_eq!(
            PluginsError::from_client(&ClientError::InvalidResponse("bad".to_owned())),
            PluginsError::InvalidResponse
        );
        assert_eq!(
            PluginsError::from_client(&ClientError::Unsupported("no".to_owned())),
            PluginsError::Unsupported
        );
        assert_eq!(
            PluginsError::from_client(&ClientError::Config("bad".to_owned())),
            PluginsError::Unknown
        );
        assert_eq!(error_icon(PluginsError::Forbidden), IconKind::CircleX);
        assert!(
            error_message(Lang::EnUs, PluginsError::Unavailable)
                .contains("temporarily unavailable")
        );
        assert!(PluginsError::Unauthenticated.is_unauthenticated());

        for key in CopyKey::ALL {
            let zh = copy(Lang::ZhCn, *key);
            let en = copy(Lang::EnUs, *key);
            let ar = copy(Lang::Ar, *key);
            assert!(!zh.trim().is_empty(), "{key:?} zh-CN is empty");
            assert!(!en.trim().is_empty(), "{key:?} en-US is empty");
            assert!(!ar.trim().is_empty(), "{key:?} ar is empty");
            assert_ne!(zh, en, "{key:?} must be localized, not copied from English");
            assert!(
                ar.chars().any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch)),
                "{key:?} ar must contain Arabic script, got {ar:?}"
            );
        }
        assert_eq!(copy(Lang::ZhCn, CopyKey::Title), "插件");
        assert_eq!(copy(Lang::EnUs, CopyKey::Title), "Plugins");
        assert_eq!(copy(Lang::Ar, CopyKey::Title), "الإضافات");

        // 八项能力的 id 与可用性映射和网关切面一致。
        let capabilities = RuntimeCapabilities {
            workspace: true,
            skills: false,
            memory: true,
            knowledge: false,
            notifications: true,
            agents: false,
            usage: true,
            tool_preferences: true,
        };
        let ids: Vec<&str> = RuntimeCapability::ALL.iter().map(|c| c.id()).collect();
        assert_eq!(
            ids,
            vec![
                "workspace",
                "skills",
                "memory",
                "knowledge",
                "notifications",
                "agents",
                "usage",
                "tool_preferences"
            ]
        );
        let available: Vec<bool> = RuntimeCapability::ALL
            .iter()
            .map(|capability| capability.available(&capabilities))
            .collect();
        assert_eq!(
            available,
            vec![true, false, true, false, true, false, true, true]
        );
    }
}
