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
//! - [`workspace`]：[`workspace::Workspace`] / [`workspace::WorkspaceError`] 与
//!   `list_files` / `read_file` / `search_files` / `write_file` / `edit_file` 受限工作区工具
//!   （桌面与 CLI 共用；`write_file` 与 `edit_file` 需要审批，只读工具免审批，不提供 shell、
//!   网络或删除能力）。
//! - [`runtime`]：[`AgentRuntime`] 回合循环（流式思考/文本 → 工具调用 → 审批 → 回灌续跑 →
//!   唯一终态）及 `run_event` 字段映射说明。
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
pub mod error;
pub mod error_payload;
pub mod event;
pub mod mcp;
pub mod openai;
pub mod provider;
pub mod runtime;
pub mod sse;
pub mod terminal;
pub mod tool;
pub mod workspace;

pub use approval::{ApprovalArguments, ApprovalDecision, ToolApproval};
pub use client::{CancelHandle, SseClient, SseClientConfig, SseClientError, SseEvent, SseStream};
pub use error::EngineError;
pub use error_payload::ErrorPayload;
pub use event::{EventType, RunEvent, ensure_event_size};
pub use mcp::{
    MCP_PROTOCOL_VERSION, MCP_SUPPORTED_PROTOCOL_VERSIONS, McpCallResult, McpClient,
    McpClientConfig, McpContent, McpError, McpServerCapabilities, McpServerInfo, McpTool,
    McpToolAnnotations,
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
pub use tool::{Tool, ToolDefinition, ToolError, ToolFuture, ToolRegistry, ToolRegistryError};
