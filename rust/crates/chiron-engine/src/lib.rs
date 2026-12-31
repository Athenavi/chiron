//! # chiron-engine
//!
//! 引擎侧的事件契约与校验骨架：把 `contracts/sse-families.json` /
//! `contracts/versioned.json` 里 `run_event`、`error`、`terminal`、`tool_approval`
//! 四族的字段级与语义级规则落成 Rust 类型，并在此之上提供真实的 SSE/HTTP 传输
//! （增量解析器 + 可取消、可重连的订阅客户端）。
//!
//! ## 模块
//! - [`config`]：全部硬编码常量（阈值、枚举字符串、字段名、错误提示、重连/缓冲/SSE 默认参数）。
//! - [`error`]：[`EngineError`]，所有校验失败的类型化表达。
//! - [`event`]：[`RunEvent`] / [`EventType`]（`run_event` 族）。
//! - [`error_payload`]：[`ErrorPayload`]（`error` 族）。
//! - [`terminal`]：[`TerminalEvent`] / [`TerminalType`] / [`TerminalTracker`]（`terminal` 族）。
//! - [`approval`]：[`ToolApproval`] / [`ApprovalDecision`] / [`ApprovalArguments`]（`tool_approval` 族）。
//! - [`provider`]：流式 [`Provider`] 抽象、请求/消息/事件/用量类型与确定性 [`MockProvider`]。
//! - [`openai`]：[`OpenAiCompatibleProvider`] / [`OpenAiCompatibleConfig`] / [`ApiKey`]：
//!   OpenAI-compatible Chat Completions 流式 Provider（SSE 思考/文本增量、工具调用分片
//!   拼装、用量与错误映射，Bearer 鉴权密钥不进入 Debug/错误文案）。
//! - [`tool`]：[`Tool`] / [`ToolDefinition`] / [`ToolRegistry`]：注册、定义与执行。
//! - [`mcp`]：[`mcp::McpClient`] / [`mcp::McpClientConfig`]：受控的 MCP stdio JSON-RPC 客户端
//!   （显式可执行路径、最小环境、initialize / `tools/list` / `tools/call`、超时/取消、帧与
//!   输出上限、子进程退出/杀进程清理）。只做 stdio，不做 HTTP/OAuth，也不自动注册工具。
//! - [`mcp_tools`]：MCP 工具的通用适配层（P0-2 引擎侧）：多个 server 的配置目录与上层注入的
//!   allowlist → 一个稳定的 `use_mcp` 代理（不把原始 MCP 工具暴露给模型）、每 server 独立懒
//!   连接/会话复用/不可用标记、逐调用审批（默认全部需要审批，只读豁免可配置）、结果截断、
//!   错误脱敏与可注入审计。`use_mcp` 的能力 id 为 `mcp:<server>/<tool>`，与 CUA 的
//!   `use_capability` / `cua-driver_*` 命名空间互不冲突。
//! - [`cua`]：本地 CUA 宿主（S4 最小垂直切片）：基于真实 `McpClient` 的驱动生命周期/发现/调用、
//!   本地 `ConsentGate`（once/session/permanent、拒绝、撤销、可注入持久化）、隔离与无驱动时的
//!   结构化 fail-closed 错误，以及可注册到 [`ToolRegistry`] 的 `use_capability` 适配器
//!   （原始 CUA 工具不批量暴露给模型）。
//! - [`workspace`]：[`workspace::Workspace`] / [`workspace::WorkspaceError`] 与
//!   `list_files` / `read_file` / `search_files` / `write_file` / `edit_file` 受限工作区工具
//!   （桌面与 CLI 共用；`write_file` 与 `edit_file` 需要审批，只读工具免审批，不提供 shell、
//!   网络或删除能力）。
//! - [`tools`]：受控的 Agent 核心工具包：需要审批的 `shell_exec` / `execute_python`（真实
//!   本机 Python 3，非沙箱，工作区 cwd、最小环境、输出上限、超时/取消杀进程树）/
//!   `run_in_background` / `job_kill`，只读的 `web_fetch`（SSRF/重定向/类型/大小/超时/取消）、
//!   `git_status` / `git_diff` / `git_log`（复用 `workspace` 的只读实现）、需要审批的
//!   `git_commit`（显式 paths 或 all；`--no-verify`、禁用 hooks/签名、失败回滚 index）/
//!   `git_branch`（create/switch/delete，禁止删除当前/主分支）/ `git_restore`（按路径恢复或
//!   `confirm=true` 的 `reset --hard`）与 `job_output` / `job_list`（会话隔离、输出上限、回合
//!   结束清理），以及免审批的 `todo_write`（会话级任务清单：整份替换、校验、上限、进程内保留、
//!   工具结果回显状态）。[`tools::new_tool_registry`] 只含新工具，
//!   [`tools::agent_tool_registry`] 含既有文件工具与全部新工具。
//! - [`runtime`]：[`AgentRuntime`] 回合循环（流式思考/文本 → 工具调用 → 审批 → 回灌续跑 →
//!   唯一终态）及 `run_event` 字段映射说明。
//! - [`context`]：[`ContextPolicy`] / [`apply_context_policy`]：每次模型请求前的上下文预算与
//!   压缩（确定性字节估算、工具结果截断、最近轮数保留、旧轮次成对删除、摘要占位与
//!   `context_budget_exceeded` 安全失败）。默认策略不限额、不改变既有请求。
//! - [`sse`]：[`SseParser`] / [`SseFrame`] / [`SseError`]：增量 SSE 字节流解析器（纯状态机，
//!   不依赖 HTTP 库，CRLF/LF/CR、多字节跨 chunk、BOM、注释、多行 `data`、大小上限）。
//! - [`client`]：[`SseClient`] / [`SseClientConfig`] / [`SseEvent`] / [`CancelHandle`] /
//!   [`SseStream`]：基于 `reqwest` + `tokio` 的可取消订阅，含指数退避重连、`retry:` 与
//!   `Last-Event-ID` 支持，并把 `data` 投影成 [`RunEvent`]。
//!
//! ## 通用约定
//! - **未知 `type` 一律报错**，绝不静默忽略（契约规则）。
//! - **未知字段一律忽略**（forward-compat），顶层与 `data` 内均如此。
//! - 体积：单条事件 JSON 上限 [`config::MAX_EVENT_BYTES`]，`error.message` 上限
//!   [`config::MAX_ERROR_MESSAGE_BYTES`]。
//!
//! ## 示例
//! ```
//! use chiron_engine::{EventType, RunEvent};
//!
//! let event = RunEvent::parse(r#"{"id":"e1","seq":3,"type":"text","data":{"delta":"hi"}}"#).unwrap();
//! assert_eq!(event.r#type, EventType::Text);
//! assert!(RunEvent::parse(r#"{"type":"unknown_type"}"#).is_err());
//! ```

pub mod approval;
pub mod client;
pub mod config;
pub mod context;
pub mod cua;
pub mod error;
pub mod error_payload;
pub mod event;
pub mod mcp;
pub mod mcp_tools;
pub mod openai;
pub mod provider;
pub mod runtime;
pub mod sse;
pub mod terminal;
pub mod tool;
pub mod tools;
pub mod workspace;

pub use approval::{ApprovalArguments, ApprovalDecision, ToolApproval};
pub use client::{CancelHandle, SseClient, SseClientConfig, SseClientError, SseEvent, SseStream};
pub use context::{
    ContextOverflowBehavior, ContextPlan, ContextPolicy, ContextStats, apply_context_policy,
    estimated_context_bytes, estimated_message_bytes, estimated_tokens_for_bytes,
};
pub use cua::{
    CallOutcome, CallScope, CapabilityCallResult, CapabilityDescriptor, ConsentDecision,
    ConsentGate, ConsentPrompt, ConsentPromptRequest, ConsentScope, ConsentStore, ConsentSubject,
    CuaError, CuaErrorCode, CuaHost, CuaHostConfig, CuaPolicy, DenyAllPrompt, DenyRecord,
    DriverManifest, GrantRecord, IsolationPolicy, MemoryAudit, MemoryConsentStore,
    UseCapabilityInput, UseCapabilityOutcome, UseCapabilityTool,
};
pub use error::EngineError;
pub use error_payload::ErrorPayload;
pub use event::{EventType, RunEvent, ensure_event_size};
pub use mcp::{
    MCP_PROTOCOL_VERSION, MCP_SUPPORTED_PROTOCOL_VERSIONS, McpCallResult, McpClient,
    McpClientConfig, McpContent, McpError, McpServerCapabilities, McpServerInfo, McpTool,
    McpToolAnnotations,
};
pub use mcp_tools::{
    DEFAULT_MAX_RESULT_CHARS as MCP_DEFAULT_MAX_RESULT_CHARS, DenyAllMcpApproval, MAX_RESULT_CHARS,
    MCP_CAPABILITY_PREFIX, MCP_TOOL_PROXY_NAME, MIN_REDACTED_SECRET_BYTES, McpAllowlist,
    McpApprovalAudit, McpApprovalDecision, McpApprovalError, McpApprovalFuture, McpApprovalGate,
    McpApprovalPolicy, McpApprovalRequest, McpAuditEvent, McpAuditSink, McpCallOutcome,
    McpCapabilityDescriptor, McpCapabilityListing, McpServerCatalog, McpServerConfig,
    McpServerIssue, McpServerPhase, McpServerStatus, McpToolCallResult, McpToolError,
    McpToolErrorCode, McpToolProvider, McpToolset, McpToolsetConfig, McpUseCapabilityInput,
    McpUseCapabilityOutcome, MemoryMcpAudit, NoopMcpAudit,
};
pub use openai::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider};
pub use provider::{
    MockProvider, MockStep, Provider, ProviderError, ProviderEvent, ProviderFuture, ProviderInfo,
    ProviderMessage, ProviderProbeFuture, ProviderProbeReport, ProviderProbeStatus,
    ProviderRequest, ProviderStream, ToolCall, Usage,
};
pub use runtime::{
    AgentRuntime, ApprovalError, ApprovalFuture, ApprovalGate, ApprovalRequest, RuntimeError,
    TurnOutcome, TurnRequest, TurnStatus,
};
pub use sse::{SseError, SseFrame, SseParser};
pub use terminal::{TerminalEvent, TerminalTracker, TerminalType};
pub use tool::ToolContext;
pub use tool::{Tool, ToolDefinition, ToolError, ToolFuture, ToolRegistry, ToolRegistryError};
