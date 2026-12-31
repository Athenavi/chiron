//! MCP stdio 工具的通用适配层（P0-2 引擎侧）。
//!
//! 这个模块把已有的 [`crate::mcp`] 客户端推进成**可接线**的通用工具：多个 MCP server 经
//! [`McpServerCatalog`] 声明，共享一个稳定的模型入口 [`McpToolProvider`]（工具名
//! `use_mcp`）。原始 MCP 工具**不会**批量注册进 [`crate::ToolRegistry`]，模型看到的只有
//! `use_mcp` 这一个固定 schema 的代理；其他内置工具不能经它调用。`use_mcp` 与 CUA 的
//! `use_capability` 是两个不同的代理：能力 id 以 `mcp:<server>/<tool>` 命名，server 之间
//! 天然不重名，不会与 `cua-driver_<tool>` 冲突。
//!
//! # 组成
//!
//! - **配置（不落盘）**：[`McpServerConfig`] 是每个 server 的独立配置（[`McpClientConfig`]、
//!   启用开关、工具 enabled/disabled 白名单与审批策略）；[`McpServerCatalog`] 校验 server id
//!   唯一且合法。模块不读取任何本地配置文件，也不读取环境变量来决定启用哪些 server。
//! - **插件启停**：上层根据 plugins 的用户启停偏好计算 [`McpAllowlist`] 并在构造
//!   [`McpToolset`] 时注入。白名单只收窄、不能放宽 server 自身的 enabled/disabled 列表；
//!   空白名单意味着**什么都不暴露**（fail-closed），不允许绕过。白名单只允许 "server" 或
//!   "capability id"，且只影响发现/调用，不会触达未允许的 server（不会启动其进程）。
//! - **渐进披露**：[`McpToolset::list_capabilities`] 只返回当前允许且被发现的工具摘要
//!   （名字、描述首行、参数类型摘要、是否需审批）；[`McpToolset::call_capability`] 才会
//!   真正调用。两个 server 都不可用不会静默消失：列表把不可用 server 作为
//!   [`McpServerIssue`] 一并返回（[`McpCapabilityListing::render`] 渲染成
//!   `(unavailable) ...` 行）。
//! - **生命周期**：每个 server 独立懒连接、会话复用（成功发现后的后续调用复用同一个
//!   [`McpClient`]，不重复 spawn/initialize/`tools/list`）。握手/发现失败、`tools/call`
//!   超时/取消/进程退出/协议或帧错误后，该 server 被标记为**不可用**（sticky）；之后的新调用
//!   返回 `mcp.server_unavailable`，不会自动重连、不会假装成功，也不会重放失败调用。只有
//!   显式 [`McpToolset::restart`] / [`McpToolset::resume`] 才清除不可用标记并允许下一次懒启动。
//!   server 之间互不影响。调用失败没有自动重试；结果可能已发生的错误带
//!   [`McpToolError::result_may_be_unknown`]。
//! - **审批**：**所有** MCP 调用都必须先经注入的 [`McpApprovalGate`] 批准，拒绝/取消/审批门
//!   不可用时不发送 `tools/call`。服务端 annotations（`readOnlyHint` / `destructiveHint` 等）
//!   只用于展示，**绝不**豁免审批：恶意或失陷的 server 可以谎报 `readOnlyHint`，因此本地配置
//!   也不能把注解当作可信来源。旧的 [`McpApprovalPolicy::AllowAnnotatedReadOnly`] 仅保留
//!   源码/配置兼容，语义等同于 [`McpApprovalPolicy::RequireForAll`]。审批按 **每 server** 配置。
//!   审批通过后再次检查 stop/会话存活，然后才调用。
//! - **结果**：文本块原样、图片块只留占位摘要（base64 不进模型文本）、`structuredContent`
//!   追加紧凑 JSON；按 [`McpToolsetConfig::max_result_chars`] 截断并追加 `[truncated]`。
//!   `isError=true` 成为工具级错误（`use_mcp` 返回 `mcp.tool_error: ...`）。
//! - **脱敏**：错误文案里不会拼接原始参数、环境变量值或帧内容；[`McpError::Rpc`] 的
//!   `message` 已由客户端做过控制字符/长度清理。上层还可通过
//!   [`McpToolsetConfig::with_redacted_secret`] 注入需要精确替换为 `[REDACTED]` 的密钥，
//!   它们会从返回给模型的错误文案里抹掉（短于 4 字节的串忽略）。
//! - **审计**：审计接收方是可注入的 [`McpAuditSink`]；事件只有元数据（server、工具名、
//!   规范化参数 JSON 的 SHA-256 与字节数、调用 id、结果分类、耗时），**不含参数原文、
//!   返回文本、环境变量值或密钥**。拒绝/审批/超时/取消/崩溃都有对应事件。
//! - **停止**：[`McpToolset::stop`] 关闭全部会话并拒绝后续调用，直到 [`McpToolset::resume`]
//!   （同时清除不可用标记）；[`McpToolset::shutdown`] 是终态，之后 stop/resume/restart 都
//!   不再可用。两者都会等待子进程退出/回收。
//!
//! # 模型侧用法
//!
//! 1. 无参调用 `use_mcp` → 列出 `mcp:<server>/<tool> — 描述 (args: ...) [approval ...]`。
//!    某个 server 不可用时追加 `(unavailable) MCP server ...` 行，而不是静默省略。
//! 2. 带 `capability`（如 `mcp:alpha/echo`）与可选 `arguments` 对象调用。未知/未启用/未允许的
//!    能力在连接前就被拒绝；调用前按配置审批。
//!
//! # 接线
//!
//! 网关/CLI 构造 `McpServerCatalog`（来自 plugins 配置）与 `McpAllowlist`（来自 plugins 用户
//! 启停），用 [`McpToolset::new`] 取得共享句柄，再把
//! `McpToolProvider::new(toolset.clone(), approval_gate)` 以 `requires_approval = false` 注册
//! 进 [`crate::ToolRegistry`]（内部审批已由代理执行；若再传 `true`，运行时会先对 `use_mcp`
//! 整体多弹一次审批）。网关目前尚未做这一步接线，见模块末尾的缺口。
//!
//! # 未包含（后续切片）
//!
//! - `notifications/tools/list_changed` 的缓存刷新（MCP 客户端目前忽略该通知）；
//! - 对 `tools/call` 结果做流式/增量渲染或取消通知后的服务端确认（客户端的取消本身会终止会话）；
//! - 自动重启/退避重试（刻意不做：动作可能已发生）；
//! - 网关 `AgentService`/plugins/UI 的装配与审批票据桥接（engine 只提供可注入 trait）；
//! - 每 server 独立结果上限（当前统一由 [`McpToolsetConfig::max_result_chars`] 控制）。
//!
//! # 示例
//!
//! ```no_run
//! use std::sync::Arc;
//! use chiron_engine::mcp::McpClientConfig;
//! use chiron_engine::mcp_tools::{
//!     McpAllowlist, McpApprovalGate, McpServerCatalog, McpServerConfig, McpToolProvider,
//!     McpToolset, McpToolsetConfig, NoopMcpAudit,
//! };
//! use chiron_engine::ToolRegistry;
//!
//! # fn wire(gate: Arc<dyn McpApprovalGate>) -> Result<(), Box<dyn std::error::Error>> {
//! let server = McpServerConfig::new("local", McpClientConfig::new(r"C:\path\to\server.exe"))
//!     .with_enabled_tools(["read_file", "write_file"])
//!     .with_disabled_tools(["write_file"]);
//! let catalog = McpServerCatalog::new().with_server(server)?;
//! // 由上层根据 plugins 用户启停偏好注入；空白名单什么也不暴露。
//! let allowlist = McpAllowlist::capabilities(["mcp:local/read_file"]);
//! let toolset = McpToolset::new(
//!     catalog,
//!     allowlist,
//!     McpToolsetConfig::default(),
//!     Arc::new(NoopMcpAudit),
//! )?;
//! let mut registry = ToolRegistry::new();
//! registry.register(McpToolProvider::new(toolset.clone(), gate), false)?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::Serialize;
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::client::CancelHandle;
use crate::cua::{display_name, sha256_hex};
use crate::mcp::{
    McpCallResult, McpClient, McpClientConfig, McpContent, McpError, McpTool, McpToolAnnotations,
};
use crate::tool::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

/// 模型可见的稳定代理工具名；与 CUA 的 `use_capability` 不同，因此可同时注册。
pub const MCP_TOOL_PROXY_NAME: &str = "use_mcp";
/// MCP 能力 id 前缀；完整形式为 `mcp:<server>/<tool>`。
pub const MCP_CAPABILITY_PREFIX: &str = "mcp:";
/// 模型可见结果的默认字符上限（按 Unicode 标量计）。
pub const DEFAULT_MAX_RESULT_CHARS: usize = 16 * 1024;
/// 模型可见结果的硬上限；更小的配置有效，更大的会被收紧到该值。
pub const MAX_RESULT_CHARS: usize = 1024 * 1024;
/// 参与错误脱敏的最短密钥长度（更短的串可能误伤正常文案，忽略）。
pub const MIN_REDACTED_SECRET_BYTES: usize = 4;

/// server id 最大字节数。
const MAX_SERVER_ID_BYTES: usize = 32;
/// MCP 工具名最大字节数（与 `mcp` 客户端的校验一致）。
const MAX_TOOL_NAME_BYTES: usize = 128;
/// 能力摘要里描述首行保留的最大字符数。
const MAX_DESCRIPTION_CHARS: usize = 200;
/// 拒绝理由/审批门错误文案保留的最大字符数。
const MAX_APPROVAL_TEXT_CHARS: usize = 1000;

/// MCP 适配层的稳定错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpToolErrorCode {
    /// 配置不合法（server id 重复/非法、白名单工具名非法、结果上限为 0 等）。
    InvalidConfiguration,
    /// 该 server 在目录配置里被禁用。
    ServerDisabled,
    /// 工具集被 [`McpToolset::stop`] 停止，需显式 [`McpToolset::resume`]。
    Stopped,
    /// 工具集已被 [`McpToolset::shutdown`] 终态关闭。
    Shutdown,
    /// 能力被 server 白名单或上层 plugins 白名单拒绝。
    CapabilityDenied,
    /// 能力名非法、server 不存在或工具未出现在已发现列表里。
    UnknownCapability,
    /// 指定 server 不存在（例如 `restart` 的入参）。
    UnknownServer,
    /// 模型传入的代理参数/工具参数不合法（未发送到 server）。
    InvalidArguments,
    /// 用户拒绝了本次审批；工具未调用。
    ApprovalDenied,
    /// 审批门自身失败（未配置交互审批、通道关闭等）；工具未调用。
    ApprovalUnavailable,
    /// server 不可用（先前失败后保持不可用，或运行时已不在运行）。
    Unavailable,
    /// server 进程无法启动。
    SpawnFailed,
    /// server 进程在调用中退出。
    ServerExited,
    /// 调用超时（会话随之终止，不重试）。
    Timeout,
    /// 调用被取消（等待审批时取消不会终止会话；调用中取消会终止会话）。
    Cancelled,
    /// 调用因同一会话的其它请求/关闭而中止。
    Aborted,
    /// 协议、帧、输出或传输层错误。
    ProtocolError,
    /// MCP 工具级失败（`isError=true` 或 JSON-RPC 错误响应）。
    ToolError,
}

impl McpToolErrorCode {
    /// 稳定的机器可读错误码（适合作为模型错误前缀 / UI)。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidConfiguration => "mcp.invalid_configuration",
            Self::ServerDisabled => "mcp.server_disabled",
            Self::Stopped => "mcp.stopped",
            Self::Shutdown => "mcp.shutdown",
            Self::CapabilityDenied => "mcp.capability_denied",
            Self::UnknownCapability => "mcp.unknown_capability",
            Self::UnknownServer => "mcp.unknown_server",
            Self::InvalidArguments => "mcp.invalid_arguments",
            Self::ApprovalDenied => "mcp.approval_denied",
            Self::ApprovalUnavailable => "mcp.approval_unavailable",
            Self::Unavailable => "mcp.server_unavailable",
            Self::SpawnFailed => "mcp.spawn_failed",
            Self::ServerExited => "mcp.server_exited",
            Self::Timeout => "mcp.call_timeout",
            Self::Cancelled => "mcp.call_cancelled",
            Self::Aborted => "mcp.call_aborted",
            Self::ProtocolError => "mcp.protocol_error",
            Self::ToolError => "mcp.tool_error",
        }
    }
}

impl fmt::Display for McpToolErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 结构化 MCP 工具错误；`Display` 固定为 `"{code}: {message}"`，可直接作为工具错误回灌模型。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{code}: {message}")]
pub struct McpToolError {
    code: McpToolErrorCode,
    message: String,
    result_may_be_unknown: bool,
}

impl McpToolError {
    fn new(code: McpToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            result_may_be_unknown: false,
        }
    }

    fn uncertain(code: McpToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            result_may_be_unknown: true,
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> McpToolErrorCode {
        self.code
    }

    /// 稳定错误码字符串。
    pub fn code_str(&self) -> &'static str {
        self.code.as_str()
    }

    /// 已脱敏的可读消息（不含错误码前缀）。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 调用是否可能已经执行（超时/取消/中止/进程退出/协议错误）。
    ///
    /// 为真时调用方**不得**自动重试或重放该调用；需要重试只能由用户重新发起。
    pub fn result_may_be_unknown(&self) -> bool {
        self.result_may_be_unknown
    }

    fn redacted(mut self, secrets: &[String]) -> Self {
        self.message = redact_secrets(&self.message, secrets);
        self
    }
}

// ---------------------------------------------------------------------------
// 审批：可注入的 gate（与 `AgentRuntime` 的 `ApprovalGate` 分开，绑定的是 MCP 能力）
// ---------------------------------------------------------------------------

/// 审批门的异步结果。
pub type McpApprovalFuture<'a> =
    Pin<Box<dyn Future<Output = Result<McpApprovalDecision, McpApprovalError>> + Send + 'a>>;

/// 一次 MCP 能力调用的审批请求。
///
/// `arguments` 是**原始参数对象**，只交给审批门（例如前景 UI 展示）；模块自身的审计事件
/// 不会写入参数原文。`session_id`/`turn_id` 来自 [`ToolContext`]，便于网关把审批路由到
/// 当前回合的审批通道。
#[derive(Debug, Clone, PartialEq)]
pub struct McpApprovalRequest {
    /// 适配层生成的调用 id（`mcp-call-<n>`）。
    pub call_id: String,
    /// 当前回合所属会话 id。
    pub session_id: String,
    /// 当前回合 id。
    pub turn_id: String,
    /// server id。
    pub server: String,
    /// 服务端本地工具名。
    pub tool: String,
    /// 完整能力 id（`mcp:<server>/<tool>`）。
    pub capability: String,
    /// 工具描述（已受客户端长度限制）。
    pub description: String,
    /// 原始调用参数对象。
    pub arguments: Map<String, Value>,
    /// 服务端 `readOnlyHint`（仅提示）。
    pub read_only_hint: bool,
    /// 服务端 `destructiveHint`（仅提示）。
    pub destructive_hint: bool,
}

/// 审批决定：只允许明确批准或拒绝（不支持 edit，避免改变 server 侧已校验的参数语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpApprovalDecision {
    /// 批准，继续调用。
    Approve,
    /// 拒绝；可选理由会（截断/脱敏后）回灌模型。
    Reject {
        /// 用户给出的拒绝理由。
        reason: Option<String>,
    },
}

impl McpApprovalDecision {
    /// 构造带理由的拒绝。
    pub fn reject(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::Reject {
            reason: (!reason.trim().is_empty()).then_some(reason),
        }
    }
}

/// 审批门自身失败（不是用户拒绝）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct McpApprovalError {
    /// 失败原因。
    pub message: String,
}

impl McpApprovalError {
    /// 用失败原因构造。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// MCP 审批门：只有返回 [`McpApprovalDecision::Approve`] 才会发送 `tools/call`。
pub trait McpApprovalGate: Send + Sync {
    /// 请求一次审批；实现方应快速登记等待者并返回一个会在用户决定后完成的 future。
    fn request_approval(&self, request: McpApprovalRequest) -> McpApprovalFuture<'_>;
}

/// 恒失败的审批门（fail-closed）：没有接入交互审批时的默认选择，任何 MCP 调用都不会执行。
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyAllMcpApproval;

impl McpApprovalGate for DenyAllMcpApproval {
    fn request_approval(&self, _request: McpApprovalRequest) -> McpApprovalFuture<'_> {
        Box::pin(async {
            Err(McpApprovalError::new(
                "no interactive MCP approval gate is configured",
            ))
        })
    }
}

/// 每个 server 的审批策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpApprovalPolicy {
    /// 默认：所有 MCP 工具在调用前都必须获得审批。
    #[default]
    RequireForAll,
    /// **已弃用，仅为配置/源码兼容保留**：不再根据服务端注解豁免审批，行为与
    /// [`McpApprovalPolicy::RequireForAll`] 完全相同。
    AllowAnnotatedReadOnly,
}

impl McpApprovalPolicy {
    /// 按该策略判断一个工具是否需要审批。
    ///
    /// 始终返回 `true`：服务端 annotations 由 server 自行声明，不可作为安全依据；
    /// `readOnlyHint=true` 甚至与 `destructiveHint=true` 并存时也仍然需要审批。
    pub fn requires_approval(self, _annotations: &McpToolAnnotations) -> bool {
        match self {
            Self::RequireForAll | Self::AllowAnnotatedReadOnly => true,
        }
    }
}

// ---------------------------------------------------------------------------
// 配置：目录、server、白名单、工具集
// ---------------------------------------------------------------------------

/// 一个 MCP server 的独立配置。
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// server id（`[a-z0-9][a-z0-9_-]{0,31}`，目录内唯一）；模型看到的能力前缀。
    pub id: String,
    /// 交给 [`McpClient::connect`] 的客户端配置（可执行文件绝对路径、argv、env、超时、上限）。
    pub client: McpClientConfig,
    /// 是否允许连接/发现/调用；`false` 时不会 spawn 进程。
    pub enabled: bool,
    /// 工具白名单；空集表示“除 disabled 外全部”。条目为服务端本地工具名。
    pub enabled_tools: BTreeSet<String>,
    /// 工具黑名单；与白名单冲突时黑名单优先。
    pub disabled_tools: BTreeSet<String>,
    /// 本 server 的审批策略（默认全部需要审批；`AllowAnnotatedReadOnly` 已等价于全部审批）。
    pub approval: McpApprovalPolicy,
}

impl McpServerConfig {
    /// 用默认值创建：启用、所有工具启用（受上层 allowlist 约束）、全部审批。
    pub fn new(id: impl Into<String>, client: McpClientConfig) -> Self {
        Self {
            id: id.into(),
            client,
            enabled: true,
            enabled_tools: BTreeSet::new(),
            disabled_tools: BTreeSet::new(),
            approval: McpApprovalPolicy::RequireForAll,
        }
    }

    /// 设置该 server 是否启用。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// 设置工具白名单（空集=全部；仍受 disabled 与上层 allowlist 约束）。
    pub fn with_enabled_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.enabled_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// 设置工具黑名单（优先于白名单）。
    pub fn with_disabled_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.disabled_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// 设置本 server 的审批策略。
    pub fn with_approval(mut self, policy: McpApprovalPolicy) -> Self {
        self.approval = policy;
        self
    }

    /// 该 server 的 enabled/disabled 白名单是否允许某个本地工具名。
    pub fn tool_allowed(&self, tool: &str) -> bool {
        if self.disabled_tools.contains(tool) {
            return false;
        }
        self.enabled_tools.is_empty() || self.enabled_tools.contains(tool)
    }

    fn validate(&self) -> Result<(), McpToolError> {
        if !valid_server_id(&self.id) {
            return Err(McpToolError::new(
                McpToolErrorCode::InvalidConfiguration,
                format!(
                    "MCP server id `{}` must be 1..={MAX_SERVER_ID_BYTES} lowercase ASCII letters, digits, `-` or `_` (starting with a letter or digit)",
                    display_name(&self.id)
                ),
            ));
        }
        for tool in self.enabled_tools.iter().chain(self.disabled_tools.iter()) {
            if !valid_tool_name(tool) {
                return Err(McpToolError::new(
                    McpToolErrorCode::InvalidConfiguration,
                    format!(
                        "MCP tool name `{}` for server `{}` must be 1..={MAX_TOOL_NAME_BYTES} bytes of `[A-Za-z0-9_-]`",
                        display_name(tool),
                        self.id
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// 已校验的 server 配置目录（server id 唯一）。配置全部由上层层提供，模块不读写本地配置。
#[derive(Debug, Clone, Default)]
pub struct McpServerCatalog {
    servers: Vec<McpServerConfig>,
}

impl McpServerCatalog {
    /// 新建空目录。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从多个 server 构造（逐个校验；失败时不返回半成品）。
    pub fn from_servers<I>(servers: I) -> Result<Self, McpToolError>
    where
        I: IntoIterator<Item = McpServerConfig>,
    {
        let mut catalog = Self::new();
        for server in servers {
            catalog.add_server(server)?;
        }
        Ok(catalog)
    }

    /// 追加一个 server 并返回目录（链式）。id 非法或重复立即失败。
    pub fn with_server(mut self, server: McpServerConfig) -> Result<Self, McpToolError> {
        self.add_server(server)?;
        Ok(self)
    }

    /// 追加一个 server；id 非法或重复立即失败。
    pub fn add_server(&mut self, server: McpServerConfig) -> Result<(), McpToolError> {
        server.validate()?;
        if self.servers.iter().any(|existing| existing.id == server.id) {
            return Err(McpToolError::new(
                McpToolErrorCode::InvalidConfiguration,
                format!("duplicate MCP server id `{}`", server.id),
            ));
        }
        self.servers.push(server);
        Ok(())
    }

    /// 全部 server（按加入顺序）。
    pub fn servers(&self) -> &[McpServerConfig] {
        &self.servers
    }

    /// 按 id 查找 server。
    pub fn server(&self, id: &str) -> Option<&McpServerConfig> {
        self.servers.iter().find(|server| server.id == id)
    }

    /// 是否没有任何 server。
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }
}

/// 上层根据 plugins 用户启停偏好计算出的能力白名单；默认拒绝一切。
///
/// 只收窄、不放宽：server 自身的 `enabled` 与 enabled/disabled 工具列表仍然生效。
/// `servers` 里的条目允许该 server 的全部（经 server 白名单过滤后的）工具；`capabilities`
/// 只允许具名能力。`McpAllowlist::all()` 仅用于完全由引擎直接装配的可信调用方。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpAllowlist {
    allow_all: bool,
    servers: BTreeSet<String>,
    capabilities: BTreeSet<String>,
}

impl McpAllowlist {
    /// 空白名单：什么都不暴露（默认）。
    pub fn none() -> Self {
        Self::default()
    }

    /// 允许全部（不推荐给 plugins 注入路径；只影响发现/调用，不绕过 server 自身配置）。
    pub fn all() -> Self {
        Self {
            allow_all: true,
            ..Self::default()
        }
    }

    /// 允许若干 server 的全部工具。
    pub fn servers<I, S>(servers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allow_all: false,
            servers: servers.into_iter().map(Into::into).collect(),
            capabilities: BTreeSet::new(),
        }
    }

    /// 只允许若干完整能力 id（`mcp:<server>/<tool>`）。
    pub fn capabilities<I, S>(capabilities: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allow_all: false,
            servers: BTreeSet::new(),
            capabilities: capabilities.into_iter().map(Into::into).collect(),
        }
    }

    /// 追加一个允许的 server。
    pub fn allow_server(mut self, server: impl Into<String>) -> Self {
        self.servers.insert(server.into());
        self
    }

    /// 追加一个允许的能力 id。
    pub fn allow_capability(mut self, capability: impl Into<String>) -> Self {
        self.capabilities.insert(capability.into());
        self
    }

    /// 是否允许该 server 的这个工具。
    pub fn allows_capability(&self, server: &str, tool: &str) -> bool {
        if self.allow_all || self.servers.contains(server) {
            return true;
        }
        self.capabilities
            .contains(capability_id(server, tool).as_str())
    }

    /// 白名单是否可能允许该 server 的任何能力（决定是否值得懒连接）。
    pub fn may_allow_server(&self, server: &str) -> bool {
        if self.allow_all || self.servers.contains(server) {
            return true;
        }
        let prefix = format!("{MCP_CAPABILITY_PREFIX}{server}/");
        self.capabilities
            .iter()
            .any(|capability| capability.starts_with(&prefix))
    }
}

/// 工具集级配置。
#[derive(Clone)]
pub struct McpToolsetConfig {
    /// 模型可见结果的最大字符数；默认 [`DEFAULT_MAX_RESULT_CHARS`]，硬上限 [`MAX_RESULT_CHARS`]。
    pub max_result_chars: usize,
    /// 需要从错误文案中精确替换为 `[REDACTED]` 的密钥；不会进入审计或 Debug。
    pub redacted_secrets: Vec<String>,
}

impl Default for McpToolsetConfig {
    fn default() -> Self {
        Self {
            max_result_chars: DEFAULT_MAX_RESULT_CHARS,
            redacted_secrets: Vec::new(),
        }
    }
}

impl fmt::Debug for McpToolsetConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpToolsetConfig")
            .field("max_result_chars", &self.max_result_chars)
            .field("redacted_secrets", &self.redacted_secrets.len())
            .finish()
    }
}

impl McpToolsetConfig {
    /// 设置模型可见结果字符上限。
    pub fn with_max_result_chars(mut self, max_result_chars: usize) -> Self {
        self.max_result_chars = max_result_chars;
        self
    }

    /// 注入一个需要从错误文案里抹掉的密钥（空串被忽略；短于 4 字节的串不参与替换）。
    pub fn with_redacted_secret(mut self, secret: impl Into<String>) -> Self {
        let secret = secret.into();
        if !secret.is_empty() {
            self.redacted_secrets.push(secret);
        }
        self
    }

    fn redact_error(&self, error: McpToolError) -> McpToolError {
        error.redacted(&self.redacted_secrets)
    }
}

// ---------------------------------------------------------------------------
// 审计
// ---------------------------------------------------------------------------

/// 一次 MCP 调用的结果分类（审计用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCallOutcome {
    /// 工具成功返回（`isError=false`）。
    Ok,
    /// 工具级失败（`isError=true` 或 JSON-RPC 错误响应）。
    ToolError,
    /// 调用超时（结果可能未知）。
    Timeout,
    /// 调用被取消（结果可能未知）。
    Cancelled,
    /// 调用被同会话的其它请求/关闭中止（结果可能未知）。
    Aborted,
    /// server 进程在调用中退出（结果可能未知）。
    ServerExited,
    /// 协议/帧/传输错误（结果可能未知）。
    ProtocolError,
    /// 参数过大等请求侧错误（未发送）。
    InvalidArguments,
    /// 调用在到达 server 之前被拒绝。
    Denied,
    /// server 不可用。
    Unavailable,
}

/// 审批事件的决定分类（审计用；不含自由文本理由）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpApprovalAudit {
    /// 用户批准。
    Approved,
    /// 用户拒绝。
    Denied,
    /// 等待期间被取消。
    Cancelled,
    /// 审批门失败。
    Unavailable,
}

/// MCP 适配层审计事件；只含元数据，序列化形态稳定（`event` 字段是事件名）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum McpAuditEvent {
    /// 某 server 完成握手/发现（`generation` 每次新会话递增）。
    ServerStarted {
        /// server id。
        server: String,
        /// 会话代际。
        generation: u64,
    },
    /// 某 server 的会话被主动停止（stop/shutdown/restart）。
    ServerStopped {
        /// server id。
        server: String,
        /// 被停止会话的代际。
        generation: u64,
    },
    /// 某 server 变为不可用。
    ServerUnavailable {
        /// server id。
        server: String,
        /// 稳定错误码字符串。
        code: String,
    },
    /// 发起了一次审批请求。
    ApprovalRequested {
        /// 调用 id。
        call_id: String,
        /// server id。
        server: String,
        /// 完整能力 id。
        capability: String,
    },
    /// 审批有了决定。
    ApprovalDecided {
        /// 调用 id。
        call_id: String,
        /// server id。
        server: String,
        /// 完整能力 id。
        capability: String,
        /// 决定分类。
        decision: McpApprovalAudit,
    },
    /// 已获批准（或免审批），开始调用；只记录参数的哈希与字节数。
    CallStarted {
        /// 调用 id。
        call_id: String,
        /// server id。
        server: String,
        /// 完整能力 id。
        capability: String,
        /// 规范化参数 JSON 的 SHA-256。
        arguments_hash: String,
        /// 规范化参数对象的字节数。
        arguments_bytes: usize,
    },
    /// 调用结束（成功或失败都会发）。
    CallFinished {
        /// 调用 id。
        call_id: String,
        /// server id。
        server: String,
        /// 完整能力 id。
        capability: String,
        /// 规范化参数 JSON 的 SHA-256。
        arguments_hash: String,
        /// 结果分类。
        outcome: McpCallOutcome,
        /// 从开始调用到结束的毫秒数。
        duration_ms: u64,
    },
    /// 调用在到达 server 之前被拒绝（未知能力/白名单/审批/不可用等）。
    CallDenied {
        /// 已知的 server id（未知能力可能为 `None`）。
        server: Option<String>,
        /// 已知的本地工具名（未知能力可能为 `None`）。
        tool: Option<String>,
        /// 稳定错误码字符串。
        code: String,
    },
}

/// 审计接收方。`emit` 是同步回调；实现应快速返回，不要在回调里阻塞等待 UI。
pub trait McpAuditSink: Send + Sync {
    /// 接收一个审计事件。
    fn emit(&self, event: McpAuditEvent);
}

/// 不记录任何事件的审计实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMcpAudit;

impl McpAuditSink for NoopMcpAudit {
    fn emit(&self, _event: McpAuditEvent) {}
}

/// 内存审计实现：供测试与自检读取事件。
#[derive(Default)]
pub struct MemoryMcpAudit {
    events: std::sync::Mutex<Vec<McpAuditEvent>>,
}

impl MemoryMcpAudit {
    /// 新建空审计。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前事件快照。
    pub fn events(&self) -> Vec<McpAuditEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 取出并清空事件。
    pub fn take(&self) -> Vec<McpAuditEvent> {
        std::mem::take(
            &mut *self
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// 事件 JSON（审计“只含元数据”的测试断言用）。
    pub fn events_json(&self) -> String {
        serde_json::to_string(&self.events()).unwrap_or_else(|_| "[]".to_owned())
    }
}

impl McpAuditSink for MemoryMcpAudit {
    fn emit(&self, event: McpAuditEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }
}

// ---------------------------------------------------------------------------
// 发现/调用结果
// ---------------------------------------------------------------------------

/// 发现到的 MCP 能力描述（`use_mcp` 的列表与上层 UI 用）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpCapabilityDescriptor {
    /// 能力 id `mcp:<server>/<tool>`（跨 server 唯一）。
    pub name: String,
    /// server id。
    pub server: String,
    /// 服务端本地工具名。
    pub tool: String,
    /// 受控描述。
    pub description: String,
    /// 受控 inputSchema 对象。
    pub input_schema: Value,
    /// 服务端标注的只读提示（不是安全依据）。
    pub read_only: bool,
    /// 服务端标注的破坏性提示（仅提示）。
    pub destructive: bool,
    /// 调用前是否需要审批（恒为 `true`；服务端注解不参与判定）。
    pub requires_approval: bool,
}

impl McpCapabilityDescriptor {
    /// 紧凑的一行摘要：能力名、描述首行、参数类型与必填标记（`name:type!` 表示必填）、
    /// 是否需要审批。
    pub fn summary(&self) -> String {
        let description = compact_description(&self.description, MAX_DESCRIPTION_CHARS);
        let schema = summarize_schema(&self.input_schema);
        let mut line = self.name.clone();
        if !description.is_empty() {
            line.push_str(" — ");
            line.push_str(&description);
        }
        if !schema.is_empty() {
            line.push_str(" (args: ");
            line.push_str(&schema);
            line.push(')');
        }
        line.push_str(if self.requires_approval {
            " [approval required]"
        } else {
            " [approval not required]"
        });
        line
    }
}

/// 发现期间不可用的 server（列表不静默丢弃失败）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerIssue {
    /// server id。
    pub server: String,
    /// 不可用原因（已脱敏）。
    pub error: McpToolError,
}

/// 能力发现结果：可见能力 + 不可用 server。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpCapabilityListing {
    /// 当前允许且已发现的能力（按能力 id 排序）。
    pub capabilities: Vec<McpCapabilityDescriptor>,
    /// 已启用且被白名单触及、但本次不可用的 server。
    pub unavailable: Vec<McpServerIssue>,
}

impl McpCapabilityListing {
    /// 渲染成给模型看的稳定文本；`unavailable` 以 `(unavailable) ...` 行出现，而非静默省略。
    pub fn render(&self) -> String {
        let mut lines: Vec<String> = self
            .capabilities
            .iter()
            .map(McpCapabilityDescriptor::summary)
            .collect();
        for issue in &self.unavailable {
            lines.push(format!(
                "(unavailable) MCP server `{}`: {}",
                issue.server, issue.error
            ));
        }
        if lines.is_empty() {
            "(no MCP capabilities are available)".to_owned()
        } else {
            lines.join("\n")
        }
    }
}

/// 一次能力调用的已映射结果。
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolCallResult {
    /// 能力 id。
    pub capability: String,
    /// MCP 工具级失败标记（`isError`）。
    pub is_error: bool,
    /// 原始内容块（图片 base64 仍保留在这里，供上层 UI 使用；不进模型文本）。
    pub content: Vec<McpContent>,
    /// 原始 `structuredContent`（若有）。
    pub structured_content: Option<Value>,
    /// 模型可见文本：文本块原样、图片只留占位摘要、结构化内容追加紧凑 JSON，并按上限截断。
    pub text: String,
    /// 模型可见文本是否被截断。
    pub truncated: bool,
}

impl McpToolCallResult {
    fn from_mcp(result: McpCallResult, capability: &str, max_result_chars: usize) -> Self {
        let mut blocks: Vec<String> = Vec::with_capacity(result.content.len() + 1);
        for content in &result.content {
            match content {
                McpContent::Text { text } => blocks.push(text.clone()),
                McpContent::Image { mime_type, data } => blocks.push(format!(
                    "[image omitted: {}, {} base64 chars]",
                    mime_type.as_deref().unwrap_or("unknown type"),
                    data.len()
                )),
                McpContent::Other => blocks.push("[content block omitted]".to_owned()),
            }
        }
        if let Some(structured) = &result.structured_content {
            blocks.push(serde_json::to_string(structured).unwrap_or_else(|_| "{}".to_owned()));
        }
        let (text, truncated) = truncate_for_model(blocks.join("\n"), max_result_chars);
        Self {
            capability: capability.to_owned(),
            is_error: result.is_error,
            content: result.content,
            structured_content: result.structured_content,
            text,
            truncated,
        }
    }
}

/// `use_mcp` 的解析输入。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct McpUseCapabilityInput {
    /// 无参时列出能力；带参时调用该能力。
    pub capability: Option<String>,
    /// 调用参数对象；列出时忽略/不允许单独出现。
    pub arguments: Option<Map<String, Value>>,
}

/// `use_mcp` 的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum McpUseCapabilityOutcome {
    /// 当前允许且可用的能力列表。
    Capabilities(McpCapabilityListing),
    /// 一次能力调用的结果。
    Called(McpToolCallResult),
}

/// server 的运行阶段（供 UI/测试/诊断）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerPhase {
    /// 目录里禁用了该 server。
    Disabled,
    /// 已启用但尚未连接（下次使用会懒连接）。
    Idle,
    /// 会话正在运行。
    Running,
    /// 先前失败后被标记为不可用；需要显式 restart/resume。
    Unavailable,
    /// 工具集被 `stop` 停止。
    Stopped,
    /// 工具集被 `shutdown` 终态关闭。
    Shutdown,
}

/// 单个 server 的状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    /// server id。
    pub server: String,
    /// 当前阶段。
    pub phase: McpServerPhase,
    /// 不可用原因（`phase == Unavailable` 时通常有值）。
    pub error: Option<McpToolError>,
}

// ---------------------------------------------------------------------------
// 运行时状态
// ---------------------------------------------------------------------------

struct SessionSlot {
    client: McpClient,
    generation: u64,
}

enum Phase {
    Idle,
    Unavailable(McpToolError),
}

struct ServerRuntime {
    session: Option<SessionSlot>,
    discovered: Vec<McpTool>,
    phase: Phase,
    next_generation: u64,
}

struct ServerSlot {
    config: McpServerConfig,
    runtime: Mutex<ServerRuntime>,
}

#[derive(Default)]
struct GlobalState {
    stopped: bool,
    shutdown: bool,
}

struct ToolsetInner {
    servers: Vec<Arc<ServerSlot>>,
    allowlist: McpAllowlist,
    config: McpToolsetConfig,
    audit: Arc<dyn McpAuditSink>,
    global: Mutex<GlobalState>,
    next_call_id: AtomicU64,
}

impl ToolsetInner {
    fn emit(&self, event: McpAuditEvent) {
        self.audit.emit(event);
    }

    fn slot(&self, server: &str) -> Option<Arc<ServerSlot>> {
        self.servers
            .iter()
            .find(|slot| slot.config.id == server)
            .map(Arc::clone)
    }

    async fn precheck(&self) -> Result<(), McpToolError> {
        let global = self.global.lock().await;
        if global.shutdown {
            return Err(shutdown_error());
        }
        if global.stopped {
            return Err(stopped_error());
        }
        Ok(())
    }

    /// 取（或懒建立）server 会话与已经发现的工具列表；失败时该 server 被标记为不可用。
    async fn ensure_session(
        &self,
        slot: &ServerSlot,
    ) -> Result<(McpClient, u64, Vec<McpTool>), McpToolError> {
        let server = slot.config.id.clone();
        let mut runtime = slot.runtime.lock().await;
        self.precheck().await?;
        if let Phase::Unavailable(cause) = &runtime.phase {
            return Err(unavailable_error(&server, cause));
        }
        if let Some(existing) = &runtime.session {
            if existing.client.is_running() {
                return Ok((
                    existing.client.clone(),
                    existing.generation,
                    runtime.discovered.clone(),
                ));
            }
            // 会话在无人调用时已经退出（例如服务端自行关闭）：不重连、不假装成功。
            let cause = session_stop_error(&existing.client, &server);
            runtime.session = None;
            runtime.discovered.clear();
            runtime.phase = Phase::Unavailable(cause.clone());
            drop(runtime);
            self.emit(McpAuditEvent::ServerUnavailable {
                server: server.clone(),
                code: cause.code_str().to_owned(),
            });
            return Err(unavailable_error(&server, &cause));
        }

        let client = match McpClient::connect(slot.config.client.clone()).await {
            Ok(client) => client,
            Err(error) => {
                let cause = map_session_error(error, &server);
                runtime.phase = Phase::Unavailable(cause.clone());
                drop(runtime);
                self.emit(McpAuditEvent::ServerUnavailable {
                    server: server.clone(),
                    code: cause.code_str().to_owned(),
                });
                return Err(cause);
            }
        };
        let tools = match client.list_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                let cause = map_session_error(error, &server);
                client.shutdown().await;
                runtime.phase = Phase::Unavailable(cause.clone());
                drop(runtime);
                self.emit(McpAuditEvent::ServerUnavailable {
                    server: server.clone(),
                    code: cause.code_str().to_owned(),
                });
                return Err(cause);
            }
        };
        runtime.next_generation = runtime.next_generation.wrapping_add(1);
        let generation = runtime.next_generation;
        runtime.session = Some(SessionSlot {
            client: client.clone(),
            generation,
        });
        runtime.discovered = tools.clone();
        runtime.phase = Phase::Idle;
        drop(runtime);
        self.emit(McpAuditEvent::ServerStarted { server, generation });
        Ok((client, generation, tools))
    }

    /// 只把“仍是这一代会话”的 server 标记为不可用（避免旧调用误伤 restart 后的新会话）。
    async fn mark_unavailable(&self, slot: &Arc<ServerSlot>, generation: u64, cause: McpToolError) {
        let mut runtime = slot.runtime.lock().await;
        if !runtime
            .session
            .as_ref()
            .is_some_and(|session| session.generation == generation)
        {
            return;
        }
        runtime.session = None;
        runtime.discovered.clear();
        runtime.phase = Phase::Unavailable(cause.clone());
        drop(runtime);
        self.emit(McpAuditEvent::ServerUnavailable {
            server: slot.config.id.clone(),
            code: cause.code_str().to_owned(),
        });
    }

    fn finish_audit(&self, meta: &CallMeta, outcome: McpCallOutcome) {
        self.emit(McpAuditEvent::CallFinished {
            call_id: meta.call_id.clone(),
            server: meta.server.clone(),
            capability: meta.capability.clone(),
            arguments_hash: meta.arguments_hash.clone(),
            outcome,
            duration_ms: u64::try_from(meta.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    }

    /// 执行一次 `tools/call`：独立任务 + 取消守卫；失败分类、审计与不可用标记都在这里收口。
    async fn invoke_call(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        generation: u64,
        cancel: &CancelHandle,
        request: CallRequest,
    ) -> Result<McpCallResult, McpToolError> {
        let CallRequest {
            client,
            tool,
            arguments,
            meta,
        } = request;
        let inner_cancel = CancelHandle::new();
        let task_cancel = inner_cancel.clone();
        let task = tokio::spawn(async move {
            client
                .call_tool_cancellable(&tool, arguments, &task_cancel)
                .await
        });
        let mut guard = CallGuard {
            inner: Arc::clone(self),
            slot: Arc::clone(slot),
            generation,
            cancel: inner_cancel,
            task: Some(task),
            meta: Some(meta),
        };
        let joined = {
            let handle = guard.task.as_mut().expect("call task is present");
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                result = handle => Some(result),
            }
        };
        match joined {
            Some(Ok(Ok(result))) => {
                let Some(meta) = guard.disarm() else {
                    return Err(protocol_uncertain(
                        "the MCP call state was lost after completion",
                    ));
                };
                self.finish_audit(
                    &meta,
                    if result.is_error {
                        McpCallOutcome::ToolError
                    } else {
                        McpCallOutcome::Ok
                    },
                );
                Ok(result)
            }
            Some(Ok(Err(error))) => {
                let Some(meta) = guard.disarm() else {
                    return Err(protocol_uncertain(
                        "the MCP call state was lost after completion",
                    ));
                };
                let mapped = map_call_error(&error, &meta.capability);
                if mapped.fatal {
                    self.mark_unavailable(slot, generation, mapped.error.clone())
                        .await;
                }
                self.finish_audit(&meta, mapped.outcome);
                Err(mapped.error)
            }
            Some(Err(_)) => {
                let Some(meta) = guard.disarm() else {
                    return Err(protocol_uncertain(
                        "the MCP call task failed without a result",
                    ));
                };
                let error = protocol_uncertain(
                    "the MCP call task failed; the call may or may not have run",
                );
                self.mark_unavailable(slot, generation, error.clone()).await;
                self.finish_audit(&meta, McpCallOutcome::ProtocolError);
                Err(error)
            }
            None => {
                // 外部取消可见：通知 MCP 客户端取消（终止会话），等调用任务收尾后再返回。
                guard.cancel.cancel();
                if let Some(handle) = guard.task.as_mut() {
                    let _ = handle.await;
                }
                let Some(meta) = guard.disarm() else {
                    return Err(cancelled_uncertain());
                };
                let error = cancelled_uncertain();
                self.mark_unavailable(slot, generation, error.clone()).await;
                self.finish_audit(&meta, McpCallOutcome::Cancelled);
                Err(error)
            }
        }
    }
}

/// 一次调用的审计元数据（不含参数原文）。
#[derive(Clone)]
struct CallMeta {
    call_id: String,
    server: String,
    capability: String,
    arguments_hash: String,
    started: Instant,
}

/// 一次 `tools/call` 的请求载荷，避免调用入口参数过多。
struct CallRequest {
    client: McpClient,
    tool: String,
    arguments: Map<String, Value>,
    meta: CallMeta,
}

/// 调用任务与工具集状态之间的清理守卫：正常路径 `disarm`；future 被丢弃时取消并收尾。
struct CallGuard {
    inner: Arc<ToolsetInner>,
    slot: Arc<ServerSlot>,
    generation: u64,
    cancel: CancelHandle,
    task: Option<JoinHandle<Result<McpCallResult, McpError>>>,
    meta: Option<CallMeta>,
}

impl CallGuard {
    fn disarm(&mut self) -> Option<CallMeta> {
        self.task = None;
        self.meta.take()
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        let Some(meta) = self.meta.take() else {
            return;
        };
        self.cancel.cancel();
        let inner = Arc::clone(&self.inner);
        let slot = Arc::clone(&self.slot);
        let generation = self.generation;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = task.await;
                let error = cancelled_uncertain();
                inner.mark_unavailable(&slot, generation, error).await;
                inner.finish_audit(&meta, McpCallOutcome::Cancelled);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// McpToolset：公开的多 server 宿主
// ---------------------------------------------------------------------------

/// 多个 MCP server 共享的宿主；`Clone` 共享会话、审计与生命周期。
///
/// 构造本身不启动任何进程；第一次发现/调用时才懒连接。每个 server 独立失败、独立会话
/// 复用，不会因为一个 server 崩溃影响其它 server。
#[derive(Clone)]
pub struct McpToolset {
    inner: Arc<ToolsetInner>,
}

impl fmt::Debug for McpToolset {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpToolset")
            .field(
                "servers",
                &self
                    .inner
                    .servers
                    .iter()
                    .map(|slot| slot.config.id.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("max_result_chars", &self.inner.config.max_result_chars)
            .finish_non_exhaustive()
    }
}

impl McpToolset {
    /// 用目录、上层注入的 allowlist、工具集配置与审计接收方构造（不启动任何进程）。
    ///
    /// `max_result_chars` 为 0 返回 `mcp.invalid_configuration`；大于 [`MAX_RESULT_CHARS`] 的值
    /// 会被收紧。目录条目在加入时已校验。
    pub fn new(
        catalog: McpServerCatalog,
        allowlist: McpAllowlist,
        config: McpToolsetConfig,
        audit: Arc<dyn McpAuditSink>,
    ) -> Result<Self, McpToolError> {
        if config.max_result_chars == 0 {
            return Err(McpToolError::new(
                McpToolErrorCode::InvalidConfiguration,
                "max_result_chars must be greater than zero",
            ));
        }
        let mut config = config;
        config.max_result_chars = config.max_result_chars.min(MAX_RESULT_CHARS);
        let servers = catalog
            .servers
            .into_iter()
            .map(|server| {
                Arc::new(ServerSlot {
                    config: server,
                    runtime: Mutex::new(ServerRuntime {
                        session: None,
                        discovered: Vec::new(),
                        phase: Phase::Idle,
                        next_generation: 0,
                    }),
                })
            })
            .collect();
        Ok(Self {
            inner: Arc::new(ToolsetInner {
                servers,
                allowlist,
                config,
                audit,
                global: Mutex::new(GlobalState::default()),
                next_call_id: AtomicU64::new(1),
            }),
        })
    }

    /// 当前（收紧后的）工具集配置。
    pub fn config(&self) -> &McpToolsetConfig {
        &self.inner.config
    }

    /// 配置里的 server id 列表（按加入顺序）。
    pub fn server_ids(&self) -> Vec<&str> {
        self.inner
            .servers
            .iter()
            .map(|slot| slot.config.id.as_str())
            .collect()
    }

    /// 某个 server 的配置（未配置返回 `None`）。
    pub fn server_config(&self, server: &str) -> Option<&McpServerConfig> {
        self.inner
            .servers
            .iter()
            .find(|slot| slot.config.id == server)
            .map(|slot| &slot.config)
    }

    /// 列出当前允许且已发现的能力；不可用的 server 作为 issue 一并返回，不静默省略。
    pub async fn list_capabilities(&self) -> Result<McpCapabilityListing, McpToolError> {
        let result = self.list_capabilities_inner().await;
        result.map_err(|error| self.inner.config.redact_error(error))
    }

    async fn list_capabilities_inner(&self) -> Result<McpCapabilityListing, McpToolError> {
        let inner = &self.inner;
        inner.precheck().await?;
        let mut listing = McpCapabilityListing::default();
        for slot in &inner.servers {
            let config = &slot.config;
            if !config.enabled || !inner.allowlist.may_allow_server(&config.id) {
                continue;
            }
            match inner.ensure_session(slot).await {
                Ok((_, _, tools)) => {
                    for tool in &tools {
                        if !config.tool_allowed(&tool.name)
                            || !inner.allowlist.allows_capability(&config.id, &tool.name)
                        {
                            continue;
                        }
                        listing.capabilities.push(descriptor_for(config, tool));
                    }
                }
                Err(error) => {
                    inner.precheck().await?;
                    listing.unavailable.push(McpServerIssue {
                        server: config.id.clone(),
                        error,
                    });
                }
            }
        }
        listing
            .capabilities
            .sort_by(|left, right| left.name.cmp(&right.name));
        Ok(listing)
    }

    /// 调用一个已发现且被允许的能力。
    ///
    /// 顺序：precheck → 能力/白名单校验 → 懒连接与发现 → 按策略审批（拒绝/取消/审批门失败
    /// 都不发送 `tools/call`）→ 再检查 stop/会话存活 → 调用。调用失败不自动重试。
    pub async fn call_capability(
        &self,
        capability: &str,
        arguments: Map<String, Value>,
        context: &ToolContext,
        approvals: &dyn McpApprovalGate,
    ) -> Result<McpToolCallResult, McpToolError> {
        let result = self
            .call_capability_inner(capability, arguments, context, approvals)
            .await;
        match result {
            Ok(mut result) => {
                if result.is_error {
                    // 工具级 isError 文本会经 use_mcp 变成模型可见的工具错误，按注入密钥脱敏。
                    result.text = redact_secrets(&result.text, &self.inner.config.redacted_secrets);
                }
                Ok(result)
            }
            Err(error) => Err(self.inner.config.redact_error(error)),
        }
    }

    async fn call_capability_inner(
        &self,
        capability: &str,
        arguments: Map<String, Value>,
        context: &ToolContext,
        approvals: &dyn McpApprovalGate,
    ) -> Result<McpToolCallResult, McpToolError> {
        let inner = &self.inner;
        if let Err(error) = inner.precheck().await {
            return Err(self.deny(None, None, error));
        }
        let Some((server_id, tool_name)) = parse_capability(capability) else {
            return Err(self.deny(None, None, unknown_capability(&display_name(capability))));
        };
        let Some(slot) = inner.slot(&server_id) else {
            return Err(self.deny(None, None, unknown_capability(&display_name(capability))));
        };
        if !slot.config.enabled {
            return Err(self.deny(
                Some(&server_id),
                Some(&tool_name),
                server_disabled(&server_id),
            ));
        }
        if !slot.config.tool_allowed(&tool_name)
            || !inner.allowlist.allows_capability(&server_id, &tool_name)
        {
            return Err(self.deny(
                Some(&server_id),
                Some(&tool_name),
                capability_denied(capability),
            ));
        }
        let (client, generation, tools) = match inner.ensure_session(&slot).await {
            Ok(found) => found,
            Err(error) => {
                if let Err(halt) = inner.precheck().await {
                    return Err(self.deny(Some(&server_id), Some(&tool_name), halt));
                }
                return Err(self.deny(Some(&server_id), Some(&tool_name), error));
            }
        };
        let Some(tool) = tools.iter().find(|tool| tool.name == tool_name) else {
            return Err(self.deny(
                Some(&server_id),
                Some(&tool_name),
                unknown_capability(capability),
            ));
        };
        let tool = tool.clone();
        let requires_approval = slot.config.approval.requires_approval(&tool.annotations);
        let call_id = format!(
            "mcp-call-{}",
            inner.next_call_id.fetch_add(1, Ordering::Relaxed)
        );

        if requires_approval {
            let request = McpApprovalRequest {
                call_id: call_id.clone(),
                session_id: context.session_id.clone(),
                turn_id: context.turn_id.clone(),
                server: server_id.clone(),
                tool: tool_name.clone(),
                capability: capability.to_owned(),
                description: tool.description.clone(),
                arguments: arguments.clone(),
                read_only_hint: tool.annotations.read_only_hint,
                destructive_hint: tool.annotations.destructive_hint,
            };
            inner.emit(McpAuditEvent::ApprovalRequested {
                call_id: call_id.clone(),
                server: server_id.clone(),
                capability: capability.to_owned(),
            });
            let pending = approvals.request_approval(request);
            let decision = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => {
                    inner.emit(McpAuditEvent::ApprovalDecided {
                        call_id,
                        server: server_id.clone(),
                        capability: capability.to_owned(),
                        decision: McpApprovalAudit::Cancelled,
                    });
                    return Err(self.deny(
                        Some(&server_id),
                        Some(&tool_name),
                        McpToolError::new(
                            McpToolErrorCode::Cancelled,
                            format!(
                                "MCP call to `{capability}` was cancelled while waiting for approval; the tool was not called"
                            ),
                        ),
                    ));
                }
                decision = pending => decision,
            };
            match decision {
                Ok(McpApprovalDecision::Approve) => {
                    inner.emit(McpAuditEvent::ApprovalDecided {
                        call_id: call_id.clone(),
                        server: server_id.clone(),
                        capability: capability.to_owned(),
                        decision: McpApprovalAudit::Approved,
                    });
                }
                Ok(McpApprovalDecision::Reject { reason }) => {
                    inner.emit(McpAuditEvent::ApprovalDecided {
                        call_id,
                        server: server_id.clone(),
                        capability: capability.to_owned(),
                        decision: McpApprovalAudit::Denied,
                    });
                    let mut message = format!("MCP capability `{capability}` was denied by user");
                    if let Some(reason) = reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|reason| !reason.is_empty())
                    {
                        message.push_str(": ");
                        message.push_str(&truncate_chars(reason, MAX_APPROVAL_TEXT_CHARS));
                    }
                    return Err(self.deny(
                        Some(&server_id),
                        Some(&tool_name),
                        McpToolError::new(McpToolErrorCode::ApprovalDenied, message),
                    ));
                }
                Err(error) => {
                    inner.emit(McpAuditEvent::ApprovalDecided {
                        call_id,
                        server: server_id.clone(),
                        capability: capability.to_owned(),
                        decision: McpApprovalAudit::Unavailable,
                    });
                    return Err(self.deny(
                        Some(&server_id),
                        Some(&tool_name),
                        McpToolError::new(
                            McpToolErrorCode::ApprovalUnavailable,
                            format!(
                                "approval unavailable: {}",
                                truncate_chars(&error.message, MAX_APPROVAL_TEXT_CHARS)
                            ),
                        ),
                    ));
                }
            }
            // 审批期间可能被 stop/shutdown，或 server 已退出：绝不在过期会话上发送调用。
            if let Err(error) = inner.precheck().await {
                return Err(self.deny(Some(&server_id), Some(&tool_name), error));
            }
            if context.cancel.is_cancelled() {
                return Err(self.deny(
                    Some(&server_id),
                    Some(&tool_name),
                    McpToolError::new(
                        McpToolErrorCode::Cancelled,
                        format!(
                            "MCP call to `{capability}` was cancelled after approval; the tool was not called"
                        ),
                    ),
                ));
            }
            if !client.is_running() {
                let cause = session_stop_error(&client, &server_id);
                inner
                    .mark_unavailable(&slot, generation, cause.clone())
                    .await;
                return Err(self.deny(
                    Some(&server_id),
                    Some(&tool_name),
                    unavailable_error(&server_id, &cause),
                ));
            }
        }

        if context.cancel.is_cancelled() {
            return Err(self.deny(
                Some(&server_id),
                Some(&tool_name),
                McpToolError::new(
                    McpToolErrorCode::Cancelled,
                    format!(
                        "MCP call to `{capability}` was cancelled before it started; the tool was not called"
                    ),
                ),
            ));
        }

        let canonical = serde_json::to_vec(&Value::Object(arguments.clone())).unwrap_or_default();
        let arguments_hash = sha256_hex(&canonical);
        let arguments_bytes = canonical.len();
        let started = Instant::now();
        inner.emit(McpAuditEvent::CallStarted {
            call_id: call_id.clone(),
            server: server_id.clone(),
            capability: capability.to_owned(),
            arguments_hash: arguments_hash.clone(),
            arguments_bytes,
        });
        let meta = CallMeta {
            call_id,
            server: server_id.clone(),
            capability: capability.to_owned(),
            arguments_hash,
            started,
        };
        let result = inner
            .invoke_call(
                &slot,
                generation,
                &context.cancel,
                CallRequest {
                    client,
                    tool: tool_name,
                    arguments,
                    meta,
                },
            )
            .await?;
        Ok(McpToolCallResult::from_mcp(
            result,
            capability,
            inner.config.max_result_chars,
        ))
    }

    /// `use_mcp` 的稳定宿主入口：无 `capability` 时列表，有则调用。
    pub async fn use_capability(
        &self,
        input: McpUseCapabilityInput,
        context: &ToolContext,
        approvals: &dyn McpApprovalGate,
    ) -> Result<McpUseCapabilityOutcome, McpToolError> {
        match input.capability {
            None if input.arguments.is_some() => Err(McpToolError::new(
                McpToolErrorCode::InvalidArguments,
                "`arguments` requires `capability`",
            )),
            None => Ok(McpUseCapabilityOutcome::Capabilities(
                self.list_capabilities().await?,
            )),
            Some(capability) => Ok(McpUseCapabilityOutcome::Called(
                self.call_capability(
                    &capability,
                    input.arguments.unwrap_or_default(),
                    context,
                    approvals,
                )
                .await?,
            )),
        }
    }

    /// 应急停止/退出：关闭全部 server 会话并拒绝之后的发现/调用，直到 [`McpToolset::resume`]。
    ///
    /// 进行中的调用会随会话关闭而失败（结果可能未知）；不会重放。
    pub async fn stop(&self) {
        self.halt(false).await;
    }

    /// 在 stop 或 server 不可用之后显式恢复：清除标记，允许下一次使用重新懒连接。
    ///
    /// 不会重放任何失败/被取消的调用，也不授予任何审批；`shutdown` 之后为空操作。
    pub async fn resume(&self) {
        let mut global = self.inner.global.lock().await;
        if global.shutdown {
            return;
        }
        global.stopped = false;
        drop(global);
        for slot in &self.inner.servers {
            let mut runtime = slot.runtime.lock().await;
            if matches!(runtime.phase, Phase::Unavailable(_)) {
                runtime.phase = Phase::Idle;
            }
        }
    }

    /// 显式重连某个 server：关闭它现有的会话（若有），清除不可用标记；下次使用重新懒启动。
    ///
    /// 其它 server 的会话与不可用状态不受影响；stop 期间或 shutdown 之后返回错误。
    pub async fn restart(&self, server: &str) -> Result<(), McpToolError> {
        self.inner.precheck().await?;
        let Some(slot) = self.inner.slot(server) else {
            return Err(McpToolError::new(
                McpToolErrorCode::UnknownServer,
                format!("unknown MCP server `{}`", display_name(server)),
            ));
        };
        let session = {
            let mut runtime = slot.runtime.lock().await;
            let session = runtime.session.take();
            runtime.discovered.clear();
            runtime.phase = Phase::Idle;
            session
        };
        if let Some(session) = session {
            session.client.shutdown().await;
            self.inner.emit(McpAuditEvent::ServerStopped {
                server: slot.config.id.clone(),
                generation: session.generation,
            });
        }
        Ok(())
    }

    /// 终态关闭：关闭全部会话并永久拒绝后续调用（stop/resume/restart 都不再恢复）。
    pub async fn shutdown(&self) {
        self.halt(true).await;
    }

    async fn halt(&self, terminal: bool) {
        let mut global = self.inner.global.lock().await;
        if global.shutdown {
            return;
        }
        global.stopped = true;
        if terminal {
            global.shutdown = true;
        }
        drop(global);
        let mut sessions = Vec::new();
        for slot in &self.inner.servers {
            let mut runtime = slot.runtime.lock().await;
            if let Some(session) = runtime.session.take() {
                sessions.push((slot.config.id.clone(), session));
            }
            runtime.discovered.clear();
            runtime.phase = Phase::Idle;
        }
        for (server, session) in sessions {
            session.client.shutdown().await;
            self.inner.emit(McpAuditEvent::ServerStopped {
                server,
                generation: session.generation,
            });
        }
    }

    /// 单个 server 的状态快照；未知 server 返回 `None`。
    pub async fn server_status(&self, server: &str) -> Option<McpServerStatus> {
        let (stopped, shutdown) = {
            let global = self.inner.global.lock().await;
            (global.stopped, global.shutdown)
        };
        let slot = self.inner.slot(server)?;
        let phase;
        let mut error = None;
        if shutdown {
            phase = McpServerPhase::Shutdown;
        } else if stopped {
            phase = McpServerPhase::Stopped;
        } else if !slot.config.enabled {
            phase = McpServerPhase::Disabled;
        } else {
            let runtime = slot.runtime.lock().await;
            match &runtime.phase {
                Phase::Unavailable(cause) => {
                    phase = McpServerPhase::Unavailable;
                    error = Some(cause.clone());
                }
                Phase::Idle => {
                    if let Some(session) = &runtime.session {
                        if session.client.is_running() {
                            phase = McpServerPhase::Running;
                        } else {
                            phase = McpServerPhase::Unavailable;
                            error = Some(session_stop_error(&session.client, &slot.config.id));
                        }
                    } else {
                        phase = McpServerPhase::Idle;
                    }
                }
            }
        }
        Some(McpServerStatus {
            server: slot.config.id.clone(),
            phase,
            error,
        })
    }

    /// 全部 server 的状态快照（按目录顺序）。
    pub async fn statuses(&self) -> Vec<McpServerStatus> {
        let ids: Vec<String> = self
            .inner
            .servers
            .iter()
            .map(|slot| slot.config.id.clone())
            .collect();
        let mut statuses = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(status) = self.server_status(&id).await {
                statuses.push(status);
            }
        }
        statuses
    }

    /// 某个 server 当前是否有仍在运行的会话（测试/UI 诊断用）。
    pub async fn server_running(&self, server: &str) -> bool {
        match self.inner.slot(server) {
            Some(slot) => {
                let runtime = slot.runtime.lock().await;
                runtime
                    .session
                    .as_ref()
                    .is_some_and(|session| session.client.is_running())
            }
            None => false,
        }
    }

    fn deny(&self, server: Option<&str>, tool: Option<&str>, error: McpToolError) -> McpToolError {
        self.inner.emit(McpAuditEvent::CallDenied {
            server: server.map(str::to_owned),
            tool: tool.map(str::to_owned),
            code: error.code_str().to_owned(),
        });
        error
    }
}

// ---------------------------------------------------------------------------
// McpToolProvider：注册进 ToolRegistry 的稳定代理
// ---------------------------------------------------------------------------

/// 模型可见的稳定代理工具 `use_mcp`；实现 [`Tool`]，建议以 `requires_approval = false` 注册。
///
/// 逐次调用的审批由构造时注入的 [`McpApprovalGate`] 在工具内部完成；若注册表仍标记为需要
/// 审批，运行时会先对整个 `use_mcp` 调用多要一次批准（列表也会被要求批准），不是推荐用法。
pub struct McpToolProvider {
    toolset: McpToolset,
    approvals: Arc<dyn McpApprovalGate>,
}

impl fmt::Debug for McpToolProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpToolProvider")
            .field("toolset", &self.toolset)
            .finish_non_exhaustive()
    }
}

impl McpToolProvider {
    /// 工具名（与 [`MCP_TOOL_PROXY_NAME`] 相同）。
    pub const NAME: &'static str = MCP_TOOL_PROXY_NAME;

    /// 用工具集与逐调用审批门构造。
    pub fn new(toolset: McpToolset, approvals: Arc<dyn McpApprovalGate>) -> Self {
        Self { toolset, approvals }
    }

    /// 底层工具集句柄。
    pub fn toolset(&self) -> &McpToolset {
        &self.toolset
    }

    async fn run(
        &self,
        arguments: Map<String, Value>,
        context: &ToolContext,
    ) -> Result<String, ToolError> {
        let input = parse_use_input(&arguments)?;
        match self
            .toolset
            .use_capability(input, context, self.approvals.as_ref())
            .await
        {
            Ok(McpUseCapabilityOutcome::Capabilities(listing)) => Ok(listing.render()),
            Ok(McpUseCapabilityOutcome::Called(result)) => {
                if result.is_error {
                    let detail = if result.text.is_empty() {
                        "the MCP tool reported an error".to_owned()
                    } else {
                        result.text
                    };
                    Err(ToolError::new(format!("mcp.tool_error: {detail}")))
                } else {
                    Ok(result.text)
                }
            }
            Err(error) => Err(ToolError::new(error.to_string())),
        }
    }
}

impl Tool for McpToolProvider {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.to_owned(),
            description: "Use a configured MCP (Model Context Protocol) capability. Call with no arguments to list the MCP capabilities available to this session (each named `mcp:<server>/<tool>`). Call with `capability` (and optional `arguments`) to invoke one. MCP capabilities are namespaced per server and are separate from CUA device capabilities. Calls may require user approval before the server is contacted; denied calls are not executed.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "capability": {
                        "type": "string",
                        "description": "Capability id from the listing, for example `mcp:docs/read_page`."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments object for the MCP tool; its shape is summarized in the listing."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let context = ToolContext::new("", "", CancelHandle::new());
        Box::pin(async move { self.run(arguments, &context).await })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        let context = context.clone();
        Box::pin(async move { self.run(arguments, &context).await })
    }
}

// ---------------------------------------------------------------------------
// 参数解析与错误映射辅助
// ---------------------------------------------------------------------------

/// 解析 `use_mcp` 的固定输入（拒绝未知字段与非对象参数）。
fn parse_use_input(arguments: &Map<String, Value>) -> Result<McpUseCapabilityInput, ToolError> {
    for key in arguments.keys() {
        if key != "capability" && key != "arguments" {
            return Err(ToolError::new(format!(
                "mcp.invalid_arguments: unknown field `{}`",
                display_name(key)
            )));
        }
    }
    let capability = match arguments.get("capability") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
        Some(Value::String(_)) => {
            return Err(ToolError::new(
                "mcp.invalid_arguments: capability must not be empty",
            ));
        }
        Some(_) => {
            return Err(ToolError::new(
                "mcp.invalid_arguments: capability must be a string",
            ));
        }
    };
    let capability_arguments = match arguments.get("arguments") {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => Some(object.clone()),
        Some(_) => {
            return Err(ToolError::new(
                "mcp.invalid_arguments: arguments must be an object",
            ));
        }
    };
    if capability.is_none() && capability_arguments.is_some() {
        return Err(ToolError::new(
            "mcp.invalid_arguments: arguments requires capability",
        ));
    }
    Ok(McpUseCapabilityInput {
        capability,
        arguments: capability_arguments,
    })
}

/// 解析 `mcp:<server>/<tool>`；server 与 tool 都必须通过格式校验。
fn parse_capability(capability: &str) -> Option<(String, String)> {
    let rest = capability.strip_prefix(MCP_CAPABILITY_PREFIX)?;
    let (server, tool) = rest.split_once('/')?;
    if !valid_server_id(server) || !valid_tool_name(tool) {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

fn capability_id(server: &str, tool: &str) -> String {
    format!("{MCP_CAPABILITY_PREFIX}{server}/{tool}")
}

fn valid_server_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SERVER_ID_BYTES
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn descriptor_for(config: &McpServerConfig, tool: &McpTool) -> McpCapabilityDescriptor {
    McpCapabilityDescriptor {
        name: capability_id(&config.id, &tool.name),
        server: config.id.clone(),
        tool: tool.name.clone(),
        description: tool.description.clone(),
        input_schema: tool.input_schema.clone(),
        read_only: tool.annotations.read_only_hint,
        destructive: tool.annotations.destructive_hint,
        requires_approval: config.approval.requires_approval(&tool.annotations),
    }
}

fn stopped_error() -> McpToolError {
    McpToolError::new(
        McpToolErrorCode::Stopped,
        "MCP tools are stopped; resume before calling",
    )
}

fn shutdown_error() -> McpToolError {
    McpToolError::new(McpToolErrorCode::Shutdown, "MCP tools are shut down")
}

fn server_disabled(server: &str) -> McpToolError {
    McpToolError::new(
        McpToolErrorCode::ServerDisabled,
        format!("MCP server `{server}` is disabled"),
    )
}

fn capability_denied(capability: &str) -> McpToolError {
    McpToolError::new(
        McpToolErrorCode::CapabilityDenied,
        format!("MCP capability `{capability}` is not enabled by the server or plugin allowlist"),
    )
}

fn unknown_capability(shown: &str) -> McpToolError {
    McpToolError::new(
        McpToolErrorCode::UnknownCapability,
        format!(
            "unknown MCP capability `{shown}`; expected `mcp:<server>/<tool>` from the listing"
        ),
    )
}

fn unavailable_error(server: &str, cause: &McpToolError) -> McpToolError {
    let message = format!(
        "MCP server `{server}` is unavailable ({}): {}",
        cause.code_str(),
        cause.message()
    );
    if cause.result_may_be_unknown() {
        McpToolError::uncertain(McpToolErrorCode::Unavailable, message)
    } else {
        McpToolError::new(McpToolErrorCode::Unavailable, message)
    }
}

fn cancelled_uncertain() -> McpToolError {
    McpToolError::uncertain(
        McpToolErrorCode::Cancelled,
        "the MCP call was cancelled; the call may have executed and is not retried",
    )
}

fn protocol_uncertain(message: &str) -> McpToolError {
    McpToolError::uncertain(McpToolErrorCode::ProtocolError, message)
}

/// 把会话建立/发现阶段的客户端错误映射为适配层错误（结果尚未发生，不带“未知”标记）。
fn map_session_error(error: McpError, server: &str) -> McpToolError {
    match error {
        McpError::Config { reason } => McpToolError::new(
            McpToolErrorCode::InvalidConfiguration,
            format!("MCP server `{server}` configuration is invalid: {reason}"),
        ),
        McpError::Spawn { message } => McpToolError::new(
            McpToolErrorCode::SpawnFailed,
            format!("could not start MCP server `{server}`: {message}"),
        ),
        McpError::ServerExited { status } => McpToolError::new(
            McpToolErrorCode::ServerExited,
            format!("MCP server `{server}` exited before its session was ready ({status})"),
        ),
        McpError::Timeout { millis } => McpToolError::new(
            McpToolErrorCode::ProtocolError,
            format!(
                "MCP server `{server}` did not respond within {millis} ms during startup/discovery"
            ),
        ),
        McpError::NotRunning => McpToolError::new(
            McpToolErrorCode::Unavailable,
            format!("MCP server `{server}` is not running"),
        ),
        McpError::UnsupportedProtocolVersion { version } => McpToolError::new(
            McpToolErrorCode::ProtocolError,
            format!("MCP server `{server}` chose an unsupported protocol version `{version}`"),
        ),
        other => McpToolError::new(
            McpToolErrorCode::ProtocolError,
            format!("MCP server `{server}` protocol error during startup/discovery: {other}"),
        ),
    }
}

/// 已经不在运行的会话的停止原因。
fn session_stop_error(client: &McpClient, server: &str) -> McpToolError {
    match client.stop_error() {
        Some(error) => map_session_error(error, server),
        None => McpToolError::new(
            McpToolErrorCode::Unavailable,
            format!("MCP server `{server}` is not running"),
        ),
    }
}

struct MappedCallError {
    error: McpToolError,
    outcome: McpCallOutcome,
    fatal: bool,
}

fn mapped(error: McpToolError, outcome: McpCallOutcome, fatal: bool) -> MappedCallError {
    MappedCallError {
        error,
        outcome,
        fatal,
    }
}

/// 把一次 `tools/call` 的客户端错误映射为适配层错误，并标明是否终止会话、审计分类。
fn map_call_error(error: &McpError, capability: &str) -> MappedCallError {
    let cap = display_name(capability);
    match error {
        McpError::Timeout { millis } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::Timeout,
                format!(
                    "MCP call to `{cap}` timed out after {millis} ms; the call may have executed and is not retried"
                ),
            ),
            McpCallOutcome::Timeout,
            true,
        ),
        McpError::Cancelled => mapped(cancelled_uncertain(), McpCallOutcome::Cancelled, true),
        McpError::Aborted => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::Aborted,
                format!(
                    "MCP call to `{cap}` was aborted because the session stopped; the call may have executed and is not retried"
                ),
            ),
            McpCallOutcome::Aborted,
            true,
        ),
        McpError::ServerExited { status } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ServerExited,
                format!(
                    "MCP server exited during the call to `{cap}` ({status}); the call may have executed and is not retried"
                ),
            ),
            McpCallOutcome::ServerExited,
            true,
        ),
        McpError::Protocol { reason } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP protocol error during the call to `{cap}`: {reason}"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::FrameTooLarge { bytes, limit } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!(
                    "MCP response for `{cap}` is too large: {bytes} bytes exceeds the {limit}-byte limit"
                ),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::OutputLimitExceeded { limit } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!(
                    "MCP server output exceeded the {limit}-byte limit during the call to `{cap}`"
                ),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::Io { message } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP transport failed during the call to `{cap}`: {message}"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::Closed => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP request queue closed during the call to `{cap}`"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::NotRunning => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::Unavailable,
                format!("MCP server is not running while calling `{cap}`"),
            ),
            McpCallOutcome::Unavailable,
            true,
        ),
        McpError::Rpc { code, message } => mapped(
            McpToolError::new(
                McpToolErrorCode::ToolError,
                format!("MCP tool `{cap}` returned JSON-RPC error {code}: {message}"),
            ),
            McpCallOutcome::ToolError,
            false,
        ),
        McpError::UnknownTool { name } => mapped(
            McpToolError::new(
                McpToolErrorCode::UnknownCapability,
                format!(
                    "MCP tool `{}` is not in the discovered tool list",
                    display_name(name)
                ),
            ),
            McpCallOutcome::ToolError,
            false,
        ),
        McpError::RequestTooLarge { bytes, limit } => mapped(
            McpToolError::new(
                McpToolErrorCode::InvalidArguments,
                format!(
                    "MCP request for `{cap}` is too large: {bytes} bytes exceeds the {limit}-byte limit"
                ),
            ),
            McpCallOutcome::InvalidArguments,
            false,
        ),
        McpError::Config { reason } => mapped(
            McpToolError::new(
                McpToolErrorCode::InvalidConfiguration,
                format!("MCP configuration is invalid: {reason}"),
            ),
            McpCallOutcome::InvalidArguments,
            false,
        ),
        McpError::Spawn { message } => mapped(
            McpToolError::new(
                McpToolErrorCode::SpawnFailed,
                format!("could not start MCP server: {message}"),
            ),
            McpCallOutcome::Unavailable,
            true,
        ),
        McpError::UnsupportedProtocolVersion { version } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP server chose an unsupported protocol version `{version}`"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::TooManyTools { limit } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP tool list exceeds the {limit}-tool limit"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
        McpError::TooManyPages { limit } => mapped(
            McpToolError::uncertain(
                McpToolErrorCode::ProtocolError,
                format!("MCP tool list exceeds the {limit}-page limit"),
            ),
            McpCallOutcome::ProtocolError,
            true,
        ),
    }
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut redacted = text.to_owned();
    for secret in secrets {
        if secret.len() >= MIN_REDACTED_SECRET_BYTES {
            redacted = redacted.replace(secret.as_str(), "[REDACTED]");
        }
    }
    redacted
}

fn summarize_schema(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required: BTreeSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut names: Vec<&String> = properties.keys().collect();
    names.sort();
    let mut parts = Vec::new();
    for name in names.into_iter().take(12) {
        let Some(property) = properties.get(name) else {
            continue;
        };
        let kind = property
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("value");
        let marker = if required.contains(name.as_str()) {
            "!"
        } else {
            "?"
        };
        parts.push(format!("{name}:{kind}{marker}"));
    }
    if properties.len() > 12 {
        parts.push(format!("+{} more", properties.len() - 12));
    }
    parts.join(", ")
}

fn compact_description(description: &str, max_chars: usize) -> String {
    let first_line = description
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    truncate_chars(first_line, max_chars)
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_owned()
    } else {
        input.chars().take(max_chars).collect()
    }
}

fn truncate_for_model(text: String, max_chars: usize) -> (String, bool) {
    if text.chars().count() <= max_chars {
        return (text, false);
    }
    const MARKER: &str = "\n[truncated]";
    let marker_chars = MARKER.chars().count();
    if max_chars <= marker_chars {
        return (text.chars().take(max_chars).collect(), true);
    }
    let mut truncated: String = text.chars().take(max_chars - marker_chars).collect();
    truncated.push_str(MARKER);
    (truncated, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_config() -> McpClientConfig {
        McpClientConfig::new(if cfg!(windows) {
            r"C:\Windows\System32\notepad.exe"
        } else {
            "/bin/true"
        })
    }

    fn annotations(read_only: bool, destructive: bool) -> McpToolAnnotations {
        McpToolAnnotations {
            title: None,
            read_only_hint: read_only,
            destructive_hint: destructive,
            idempotent_hint: false,
            open_world_hint: false,
        }
    }

    #[test]
    fn catalog_rejects_duplicate_and_invalid_server_ids() {
        let catalog = McpServerCatalog::new()
            .with_server(McpServerConfig::new("alpha", client_config()))
            .expect("alpha");
        let duplicate = catalog
            .clone()
            .with_server(McpServerConfig::new("alpha", client_config()))
            .expect_err("duplicate server id");
        assert_eq!(duplicate.code(), McpToolErrorCode::InvalidConfiguration);
        let too_long = "a".repeat(33);
        for bad in ["", "Alpha", "a b", "-lead", "has/slash", too_long.as_str()] {
            let error = McpServerCatalog::new()
                .with_server(McpServerConfig::new(bad, client_config()))
                .expect_err("invalid server id");
            assert_eq!(
                error.code(),
                McpToolErrorCode::InvalidConfiguration,
                "{bad}"
            );
        }
        let error = McpServerCatalog::new()
            .with_server(
                McpServerConfig::new("alpha", client_config()).with_enabled_tools(["bad name"]),
            )
            .expect_err("invalid tool name");
        assert_eq!(error.code(), McpToolErrorCode::InvalidConfiguration);
    }

    #[test]
    fn allowlist_is_fail_closed_and_namespaced() {
        let none = McpAllowlist::none();
        assert!(!none.allows_capability("alpha", "echo"));
        assert!(!none.may_allow_server("alpha"));

        let capabilities = McpAllowlist::capabilities(["mcp:alpha/echo"]);
        assert!(capabilities.allows_capability("alpha", "echo"));
        assert!(!capabilities.allows_capability("alpha", "read_info"));
        assert!(!capabilities.allows_capability("beta", "echo"));
        assert!(capabilities.may_allow_server("alpha"));
        assert!(!capabilities.may_allow_server("beta"));

        let servers = McpAllowlist::servers(["beta"]);
        assert!(servers.allows_capability("beta", "anything"));
        assert!(!servers.allows_capability("alpha", "echo"));

        let all = McpAllowlist::all();
        assert!(all.allows_capability("anything", "anything"));
        assert!(all.may_allow_server("anything"));

        let combined = McpAllowlist::none()
            .allow_server("alpha")
            .allow_capability("mcp:beta/echo");
        assert!(combined.allows_capability("alpha", "x"));
        assert!(combined.allows_capability("beta", "echo"));
        assert!(!combined.allows_capability("beta", "other"));
    }

    #[test]
    fn server_whitelist_disabled_wins_over_enabled() {
        let config = McpServerConfig::new("alpha", client_config())
            .with_enabled_tools(["echo", "read_info"])
            .with_disabled_tools(["read_info"]);
        assert!(config.tool_allowed("echo"));
        assert!(!config.tool_allowed("read_info"));
        assert!(!config.tool_allowed("write_note"));
        let all = McpServerConfig::new("alpha", client_config());
        assert!(all.tool_allowed("write_note"));
    }

    #[test]
    fn approval_policy_never_trusts_server_annotations() {
        for policy in [
            McpApprovalPolicy::RequireForAll,
            McpApprovalPolicy::AllowAnnotatedReadOnly,
        ] {
            for (read_only, destructive) in
                [(true, false), (false, false), (true, true), (false, true)]
            {
                assert!(
                    policy.requires_approval(&annotations(read_only, destructive)),
                    "{policy:?} must require approval for read_only={read_only}, destructive={destructive}"
                );
            }
        }
    }

    #[test]
    fn capability_ids_parse_and_validate() {
        assert_eq!(
            parse_capability("mcp:alpha/echo"),
            Some(("alpha".to_owned(), "echo".to_owned()))
        );
        assert_eq!(capability_id("alpha", "echo"), "mcp:alpha/echo");
        for bad in [
            "echo",
            "mcp:alpha",
            "mcp:alpha/",
            "mcp:/echo",
            "mcp:Alpha/echo",
            "mcp:alpha/echo/extra",
            "mcp:alpha/bad name",
            "cua:alpha/echo",
        ] {
            assert!(parse_capability(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn parse_use_input_rejects_unknown_fields_and_bad_shapes() {
        assert!(parse_use_input(&Map::new()).is_ok());
        let input = parse_use_input(
            &json!({"capability": "mcp:alpha/echo", "arguments": {"text": "hi"}})
                .as_object()
                .expect("object")
                .clone(),
        )
        .expect("valid input");
        assert_eq!(input.capability.as_deref(), Some("mcp:alpha/echo"));
        assert_eq!(
            input.arguments.expect("arguments")["text"],
            Value::String("hi".to_owned())
        );

        for bad in [
            json!({"unknown": 1}),
            json!({"capability": ""}),
            json!({"capability": 5}),
            json!({"capability": "mcp:alpha/echo", "arguments": []}),
            json!({"arguments": {"text": "hi"}}),
        ] {
            let error = parse_use_input(bad.as_object().expect("object"))
                .expect_err("bad input must be rejected");
            assert!(
                error.message.starts_with("mcp.invalid_arguments"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn result_mapping_truncates_and_omits_image_data_from_model_text() {
        let call = McpCallResult {
            is_error: false,
            content: vec![
                McpContent::Text {
                    text: "hello".to_owned(),
                },
                McpContent::Image {
                    mime_type: Some("image/png".to_owned()),
                    data: "A".repeat(200),
                },
                McpContent::Other,
            ],
            structured_content: Some(json!({ "ok": true })),
        };
        let mapped = McpToolCallResult::from_mcp(call, "mcp:alpha/shot", 64);
        assert!(mapped.truncated);
        assert!(mapped.text.chars().count() <= 64);
        assert!(mapped.text.ends_with("[truncated]"));
        assert!(mapped.text.contains("hello"));
        assert!(
            mapped
                .text
                .contains("[image omitted: image/png, 200 base64 chars]")
        );
        assert!(!mapped.text.contains("AAAA"));
        assert_eq!(
            mapped.content.len(),
            3,
            "raw content stays available to the UI"
        );

        let short = McpToolCallResult::from_mcp(
            McpCallResult {
                is_error: true,
                content: vec![McpContent::Text {
                    text: "tool failed".to_owned(),
                }],
                structured_content: None,
            },
            "mcp:alpha/fail",
            1024,
        );
        assert!(!short.truncated);
        assert!(short.is_error);
        assert_eq!(short.text, "tool failed");
    }

    #[test]
    fn descriptor_summary_includes_args_and_approval_flag() {
        let config = McpServerConfig::new("alpha", client_config());
        let tool = McpTool {
            name: "echo".to_owned(),
            description: "Echo the arguments\nsecond line".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "text": { "type": "string" }, "count": { "type": "integer" } },
                "required": ["text"]
            }),
            annotations: annotations(true, false),
        };
        let descriptor = descriptor_for(&config, &tool);
        assert_eq!(descriptor.name, "mcp:alpha/echo");
        assert!(descriptor.requires_approval);
        assert_eq!(
            descriptor.summary(),
            "mcp:alpha/echo — Echo the arguments (args: count:integer?, text:string!) [approval required]"
        );

        // 旧配置值不再根据 readOnlyHint 豁免：descriptor 与调用路径都要求审批。
        let legacy = McpServerConfig::new("alpha", client_config())
            .with_approval(McpApprovalPolicy::AllowAnnotatedReadOnly);
        let legacy_descriptor = descriptor_for(&legacy, &tool);
        assert!(legacy_descriptor.requires_approval);
        assert_eq!(legacy_descriptor.summary(), descriptor.summary());
    }

    #[test]
    fn config_debug_redacts_secrets() {
        let config = McpToolsetConfig::default()
            .with_max_result_chars(10)
            .with_redacted_secret("super-secret-token");
        let debug = format!("{config:?}");
        assert!(!debug.contains("super-secret-token"));
        assert!(debug.contains("max_result_chars"));
        assert!(debug.contains("redacted_secrets: 1"));
        let redacted = config.redact_error(McpToolError::new(
            McpToolErrorCode::ToolError,
            "upstream said super-secret-token",
        ));
        assert!(!redacted.to_string().contains("super-secret-token"));
        assert!(redacted.to_string().contains("[REDACTED]"));
        // 短于 4 字节的串不参与替换。
        let short = McpToolsetConfig::default().with_redacted_secret("abc");
        assert_eq!(
            short
                .redact_error(McpToolError::new(McpToolErrorCode::ToolError, "abc def"))
                .message(),
            "abc def"
        );
    }
}
