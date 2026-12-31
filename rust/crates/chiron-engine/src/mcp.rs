//! MCP（Model Context Protocol）stdio JSON-RPC 客户端的最小真实切片。
//!
//! 这里只实现进程内可见的协议与生命周期，不包含任何网络传输：
//!
//! - **传输**：仅 stdio（子进程 stdin/stdout，换行分隔的 JSON-RPC 2.0 帧）。没有 HTTP、SSE、
//!   OAuth 或任何远程调用路径。
//! - **启动**：调用方给出**显式绝对路径**的可执行文件与参数（按 argv 传递，绝不经过 shell，
//!   也不从 `PATH` 查找）。子进程环境被清空后只注入最小白名单（见 `INHERITED_ENV`）
//!   与调用方显式传入的变量；stderr 丢弃。Windows 上拒绝 `.bat` / `.cmd` / `.ps1` 等脚本，
//!   并设置 `CREATE_NO_WINDOW`。
//! - **握手**：`initialize`（首选 `2025-06-18`，可接受 `2025-03-26` / `2024-11-05`）→
//!   `notifications/initialized`。服务端返回客户端不支持的协议版本即断开并报
//!   [`McpError::UnsupportedProtocolVersion`]。
//! - **工具发现**：[`McpClient::list_tools`] 按 `nextCursor` 分页（默认最多 50 页、512 个工具），
//!   只取 `name` / `description` / `inputSchema` / `annotations` 受控字段并逐项校验。工具名必须
//!   是 1..=128 字节的 `[A-Za-z0-9_-]`，`inputSchema` 必须是 JSON 对象，重复或空名直接判协议错误。
//!   结果只作为数据缓存，**不会**自动注册进 [`crate::ToolRegistry`]，也不执行任何工具。
//! - **调用**：[`McpClient::call_tool`] / [`McpClient::call_tool_cancellable`] 只允许调用已发现
//!   列表里的工具名。`annotations`（`readOnlyHint` 等）只是提示，**不**参与审批或安全判断：
//!   所有 MCP 工具都应按敏感设备操作处理。
//! - **ID 与响应**：客户端只用递增整数 id 发起请求；只把 id 数值完全匹配的响应交给等待者，
//!   未知 id 的响应被忽略。服务端通知被忽略；服务端发来的请求除 `ping` 返回 `{}` 外一律回复
//!   `-32601`（Method not found），不向服务端暴露采样/引导等能力。`result` 必须是对象。
//! - **限制**：stdout 单帧上限默认 8 MiB（`cua-driver` 的 `tools/list` 超过 64 KiB）、每个进程
//!   累计输出上限默认 64 MiB；超过后立即以协议错误终止会话。空行/纯空白行、畸形 JSON、
//!   EOF 时未换行的残帧同样拒绝。stdin 方向也做单帧上限检查（超限请求返回
//!   [`McpError::RequestTooLarge`]，不会影响会话）。
//! - **并发**：默认同一时刻最多 1 个在途请求（[`McpClientConfig::max_in_flight`]），其余调用
//!   先等待信号量。默认超时：`initialize` / `tools/list` 30s，`tools/call` 55s。
//! - **超时/取消**：任何在途请求超时或被 [`CancelHandle`] 取消，都会给服务端发
//!   `notifications/cancelled` 并**终止整个子进程**（桌面动作可能已发生，不能重放），同一会话
//!   中其它在途请求以 [`McpError::Aborted`] 失败。没有自动重启或自动重试；调用方需要新会话时
//!   重新 [`McpClient::connect`]。
//! - **进程退出/清理**：stdout EOF、读错误、写超时、帧/协议错误都会让所有在途请求得到结构化
//!   错误并设置 [`McpClient::stop_error`]；子进程被 kill 并 reap。`shutdown()` 先关闭 stdin，
//!   最多等 `shutdown_timeout`（默认 2s）再强杀。所有 [`McpClient`] 句柄被丢弃时通道关闭，
//!   后台任务会终止子进程；`kill_on_drop(true)` 作为额外兜底。Windows 上服务端以挂起状态
//!   启动，加入 kill-on-close Job Object 后才恢复；创建/分配/恢复失败会让连接失败（fail-closed），
//!   正常结束时 Job 关闭会一并终止后代进程。
//! - **脱敏**：错误与 `Debug` 不包含环境变量值、参数、原始帧内容；JSON-RPC 错误文案经过控制字符
//!   过滤、空白折叠与长度截断，`data` 字段被丢弃；I/O 错误只保留错误类别与 OS 错误码，不拼接
//!   服务端输出。模块本身不写日志。
//!
//! # 未包含（后续切片）
//!
//! MCP HTTP/OAuth、工具审批映射与 `use_capability`、风险分类、遥测关闭/版本哈希校验、
//! `cua-driver` 集成、`tools/list_changed` 刷新、自动重启、审计日志。本模块不会内嵌或查找
//! `cua-driver`：路径、参数、环境全部由调用方显式提供。
//!
//! # 接线点（本次未接入）
//!
//! - 桌面 CUA host（`chiron-desktop` 或后续 `chiron-cua`）负责解析随包 `cua-driver.exe` 的固定
//!   绝对路径，在版本/哈希校验与遥测关闭之后再调用 [`McpClient::connect`]；本模块不读取任何
//!   环境变量来定位驱动。
//! - 审批与隔离策略由上层在 [`McpClient::call_tool`] 之前决定；本模块不参与同意/审批映射。
//! - [`crate::AgentRuntime`] / [`crate::ToolRegistry`] 目前不引用本模块。后续应让
//!   `use_capability` 作为模型可见的唯一稳定入口，而不是把 [`McpTool`] 批量注册进
//!   [`crate::ToolRegistry`]。
//!
//! # 示例
//!
//! ```no_run
//! use std::time::Duration;
//! use chiron_engine::mcp::{McpClient, McpClientConfig};
//!
//! # async fn demo() -> Result<(), chiron_engine::McpError> {
//! let config = McpClientConfig::new(r"C:\Program Files\Chiron\cua-driver.exe")
//!     .with_args(["mcp"])
//!     .with_call_timeout(Duration::from_secs(55));
//! let client = McpClient::connect(config).await?;
//! let tools = client.list_tools().await?;
//! let result = client
//!     .call_tool("echo", serde_json::Map::new())
//!     .await?;
//! client.shutdown().await;
//! # let _ = (tools, result);
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::client::CancelHandle;

/// 客户端首选（也是发送给服务端）的 MCP 协议版本。
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// 可以接受的协议版本（由新到旧）；服务端选择其它版本时客户端断开。
pub const MCP_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// `initialize` / `tools/list` 的默认超时（设计文档 §4.7）。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// `tools/call` 的默认超时（设计文档 §4.7）。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(55);
/// stdout 单帧默认上限：8 MiB（不能用 64 KiB 的旧默认）。
pub const DEFAULT_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// 每个服务端进程 stdout 累计输出默认上限。
pub const DEFAULT_MAX_TOTAL_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// 默认同时在途的请求数（CUA 调用按串行设计）。
pub const DEFAULT_MAX_IN_FLIGHT: usize = 1;
/// `tools/list` 默认最多翻页数。
pub const DEFAULT_MAX_TOOLS_LIST_PAGES: usize = 50;
/// `tools/list` 默认最多接受的工具数。
pub const DEFAULT_MAX_TOOLS: usize = 512;
/// `shutdown()` 等待子进程自行退出的默认时长，超时后强杀。
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// MCP 客户端标识（`initialize.clientInfo.name`）。
const CLIENT_NAME: &str = "chiron";
/// 客户端版本（`initialize.clientInfo.version`）。
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 单条工具描述保留的最大字符数，超出截断。
const MAX_DESCRIPTION_CHARS: usize = 4096;
/// `annotations.title` 保留的最大字符数。
const MAX_ANNOTATION_TITLE_CHARS: usize = 256;
/// 服务端 `serverInfo` 字段保留的最大字符数。
const MAX_SERVER_INFO_CHARS: usize = 128;
/// 分页游标保留的最大字符数。
const MAX_CURSOR_CHARS: usize = 1024;
/// 单个 `tools/call` 结果里保留的最大 content 条目数。
const MAX_CONTENT_ITEMS: usize = 1024;
/// JSON-RPC 错误文案保留的最大字符数。
const MAX_ERROR_MESSAGE_CHARS: usize = 300;
/// 请求通道容量；请求本身另有信号量限制。
const COMMAND_CHANNEL_CAPACITY: usize = 64;
/// 读线程到驱动任务之间的事件通道容量。
const INBOUND_CHANNEL_CAPACITY: usize = 64;
/// `CREATE_NO_WINDOW`，避免 Windows 控制台程序闪窗。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `CREATE_SUSPENDED`：先以挂起状态启动，放入 Job Object 后再恢复，消除子进程在入 Job
/// 之前自行派生的逃逸窗口。
#[cfg(windows)]
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// 允许从父进程继承的环境变量白名单（只按名字继承，不继承其它任何变量）。
///
/// 调用方还可以通过 [`McpClientConfig::with_env`] 显式追加需要的变量；密钥类变量应当由调用方
/// 慎重决定是否传入，本模块不会读取或记录它们的值。
#[cfg(windows)]
const INHERITED_ENV: &[&str] = &[
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "PATH",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
];

/// 非 Windows 平台（仅用于测试/开发构建）的最小环境白名单。
#[cfg(not(windows))]
const INHERITED_ENV: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"];

/// MCP 客户端的结构化错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum McpError {
    /// 调用方提供的配置不合法（相对路径、脚本、0 值限制等），尚未启动子进程。
    #[error("invalid MCP client configuration: {reason}")]
    Config {
        /// 具体原因。
        reason: String,
    },
    /// 子进程启动失败。
    #[error("failed to start MCP server: {message}")]
    Spawn {
        /// 脱敏后的 OS 错误描述。
        message: String,
    },
    /// 管道读写失败（已脱敏）。
    #[error("MCP transport I/O failed: {message}")]
    Io {
        /// 错误类别与 OS 错误码。
        message: String,
    },
    /// 会话已经停止（干净关闭或之前已失败）。
    #[error("MCP client is not running")]
    NotRunning,
    /// 请求/通知无法送达后台任务（通道已关闭）。
    #[error("MCP request queue is closed")]
    Closed,
    /// 请求因为会话被终止（别的请求超时、取消或进程退出）而中止。
    #[error("MCP request was aborted because the session stopped")]
    Aborted,
    /// 对端或本端校验出的协议错误；通常伴随会话终止。
    #[error("MCP protocol error: {reason}")]
    Protocol {
        /// 已脱敏的原因。
        reason: String,
    },
    /// 入站帧超过单帧上限。
    #[error("MCP frame is too large: {bytes} bytes exceeds the {limit}-byte limit")]
    FrameTooLarge {
        /// 拒绝时已读到的帧字节数。
        bytes: usize,
        /// 配置的单帧上限。
        limit: usize,
    },
    /// 出站请求超过单帧上限（仅拒绝该请求，不终止会话）。
    #[error("MCP request is too large: {bytes} bytes exceeds the {limit}-byte limit")]
    RequestTooLarge {
        /// 待发送帧的字节数（不含换行）。
        bytes: usize,
        /// 配置的单帧上限。
        limit: usize,
    },
    /// stdout 累计输出超过上限，会话被终止。
    #[error("MCP server output exceeds the {limit}-byte limit")]
    OutputLimitExceeded {
        /// 配置的累计输出上限。
        limit: usize,
    },
    /// 请求超时；会话随后被终止。
    #[error("MCP request timed out after {millis} ms")]
    Timeout {
        /// 超时毫秒数。
        millis: u64,
    },
    /// 请求被 [`CancelHandle`] 取消；会话随后被终止。
    #[error("MCP call was cancelled")]
    Cancelled,
    /// 子进程已退出（或 stdout 在进程仍存活时关闭）。
    #[error("MCP server exited ({status})")]
    ServerExited {
        /// 例如 `exit code 7` 或 `stdout closed but server did not exit`。
        status: String,
    },
    /// 服务端返回的 JSON-RPC 错误（`data` 被丢弃，`message` 已截断/脱敏）。
    #[error("MCP server error {code}: {message}")]
    Rpc {
        /// JSON-RPC 错误码。
        code: i64,
        /// 脱敏后的错误文案。
        message: String,
    },
    /// 服务端在 `initialize` 中选择的协议版本不在支持列表内。
    #[error("MCP server chose an unsupported protocol version: {version}")]
    UnsupportedProtocolVersion {
        /// 服务端返回的版本（已截断/脱敏）。
        version: String,
    },
    /// 尝试调用未出现在最近一次成功 `tools/list` 里的工具。
    #[error("MCP tool is not in the discovered tool list: {name}")]
    UnknownTool {
        /// 经过字符白名单与长度处理的请求工具名。
        name: String,
    },
    /// 工具清单超过配置的工具数量上限。
    #[error("MCP tool list exceeds the {limit}-tool limit")]
    TooManyTools {
        /// 配置的工具数量上限。
        limit: usize,
    },
    /// 工具清单分页超过配置的页数上限，或服务端反复返回同一个游标。
    #[error("MCP tool list exceeds the {limit}-page limit")]
    TooManyPages {
        /// 配置的页数上限。
        limit: usize,
    },
}

/// 客户端配置；全部字段公开，推荐用 [`McpClientConfig::new`] 取默认值后按需覆盖。
#[derive(Clone)]
pub struct McpClientConfig {
    /// 服务端可执行文件的**绝对路径**；按原样传给 `CreateProcess`/`execve`，不查 `PATH`、不经 shell。
    pub program: PathBuf,
    /// 传给服务端的 argv（逐个传递，不拼接、不解析引号）。
    pub args: Vec<String>,
    /// 可选的工作目录。
    pub working_directory: Option<PathBuf>,
    /// 在最小白名单之外显式追加的环境变量。
    pub env: BTreeMap<String, String>,
    /// `initialize` 与 `tools/list` 的单次超时。
    pub request_timeout: Duration,
    /// `tools/call` 的单次超时。
    pub call_timeout: Duration,
    /// stdout 单帧字节上限（不含换行）。
    pub max_frame_bytes: usize,
    /// 每个服务端进程 stdout 累计输出字节上限。
    pub max_total_output_bytes: usize,
    /// 同时在途的请求数上限。
    pub max_in_flight: usize,
    /// `tools/list` 最多翻页数。
    pub max_tools_list_pages: usize,
    /// `tools/list` 最多接受的工具数。
    pub max_tools: usize,
    /// `shutdown()` 等待子进程自行退出的时长。
    pub shutdown_timeout: Duration,
}

impl McpClientConfig {
    /// 用默认限制创建配置；只指定可执行文件的绝对路径。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            working_directory: None,
            env: BTreeMap::new(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_total_output_bytes: DEFAULT_MAX_TOTAL_OUTPUT_BYTES,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            max_tools_list_pages: DEFAULT_MAX_TOOLS_LIST_PAGES,
            max_tools: DEFAULT_MAX_TOOLS,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }

    /// 设置 argv。
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    /// 追加（或覆盖）一个显式环境变量。
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// 设置工作目录。
    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    /// 设置 `initialize` / `tools/list` 超时。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 设置 `tools/call` 超时。
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// 设置 `shutdown()` 的优雅等待时长。
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// 设置 stdout 单帧上限。
    pub fn with_max_frame_bytes(mut self, limit: usize) -> Self {
        self.max_frame_bytes = limit;
        self
    }

    /// 设置 stdout 累计输出上限。
    pub fn with_max_total_output_bytes(mut self, limit: usize) -> Self {
        self.max_total_output_bytes = limit;
        self
    }

    /// 设置在途请求数上限。
    pub fn with_max_in_flight(mut self, limit: usize) -> Self {
        self.max_in_flight = limit;
        self
    }

    /// 设置 `tools/list` 最多翻页数。
    pub fn with_max_tools_list_pages(mut self, limit: usize) -> Self {
        self.max_tools_list_pages = limit;
        self
    }

    /// 设置 `tools/list` 最多接受的工具数。
    pub fn with_max_tools(mut self, limit: usize) -> Self {
        self.max_tools = limit;
        self
    }

    fn validate(&self) -> Result<(), McpError> {
        if !self.program.is_absolute() {
            return Err(McpError::Config {
                reason: "program must be an explicit absolute path".to_owned(),
            });
        }
        validate_program_extension(&self.program)?;
        if self.request_timeout.is_zero()
            || self.call_timeout.is_zero()
            || self.shutdown_timeout.is_zero()
        {
            return Err(McpError::Config {
                reason: "timeouts must be greater than zero".to_owned(),
            });
        }
        if self.max_frame_bytes == 0 || self.max_total_output_bytes == 0 {
            return Err(McpError::Config {
                reason: "frame and output limits must be greater than zero".to_owned(),
            });
        }
        if self.max_tools_list_pages == 0 || self.max_tools == 0 {
            return Err(McpError::Config {
                reason: "tool limits must be greater than zero".to_owned(),
            });
        }
        if self.max_in_flight == 0 || self.max_in_flight > Semaphore::MAX_PERMITS {
            return Err(McpError::Config {
                reason: "max_in_flight is outside the supported range".to_owned(),
            });
        }
        Ok(())
    }
}

impl fmt::Debug for McpClientConfig {
    /// 只打印程序路径、参数个数、环境变量**名**与限制；不打印参数内容与环境变量值。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpClientConfig")
            .field("program", &self.program)
            .field("args_count", &self.args.len())
            .field("working_directory", &self.working_directory)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("request_timeout", &self.request_timeout)
            .field("call_timeout", &self.call_timeout)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("max_total_output_bytes", &self.max_total_output_bytes)
            .field("max_in_flight", &self.max_in_flight)
            .field("max_tools_list_pages", &self.max_tools_list_pages)
            .field("max_tools", &self.max_tools)
            .field("shutdown_timeout", &self.shutdown_timeout)
            .finish()
    }
}

/// 服务端自报信息（`initialize.serverInfo`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerInfo {
    /// 服务端名称。
    pub name: String,
    /// 服务端版本。
    pub version: String,
}

/// 客户端关心的服务端能力子集；其余能力字段被忽略。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpServerCapabilities {
    /// 服务端声明了 `tools` 能力。
    pub tools: bool,
    /// `capabilities.tools.listChanged`。
    pub tools_list_changed: bool,
}

/// `tools/list` 中单个工具的受控子集。
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// 工具名（已校验：1..=128 字节的 `[A-Za-z0-9_-]`）。
    pub name: String,
    /// 描述（最多 4096 字符，超出截断）。
    pub description: String,
    /// 原样保留的 JSON Schema 对象；只是数据，不会被解释为指令。
    pub input_schema: Value,
    /// 服务端提示；**不**用于批准/只读/安全判断，所有工具都按敏感操作处理。
    pub annotations: McpToolAnnotations,
}

/// 工具注解提示（全部来自服务端，仅作展示/排序参考）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpToolAnnotations {
    /// 标题（最多 256 字符）。
    pub title: Option<String>,
    /// `readOnlyHint`；不可作为安全依据。
    pub read_only_hint: bool,
    /// `destructiveHint`；不可作为安全依据。
    pub destructive_hint: bool,
    /// `idempotentHint`；不可作为安全依据。
    pub idempotent_hint: bool,
    /// `openWorldHint`；不可作为安全依据。
    pub open_world_hint: bool,
}

/// `tools/call` 结果里经过校验的内容块。
#[derive(Debug, Clone, PartialEq)]
pub enum McpContent {
    /// 文本块。
    Text {
        /// 文本内容。
        text: String,
    },
    /// 图片块（base64 数据原样保留，受单帧上限约束）。
    Image {
        /// `mimeType`（若服务端提供）。
        mime_type: Option<String>,
        /// base64 数据。
        data: String,
    },
    /// 其它类型（音频、资源链接等），最小切片不解释其内容。
    Other,
}

/// 一次 `tools/call` 的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct McpCallResult {
    /// 服务端标记的工具级失败（`isError`）。
    pub is_error: bool,
    /// 按顺序保留的内容块。
    pub content: Vec<McpContent>,
    /// 可选的 `structuredContent` 对象。
    pub structured_content: Option<Value>,
}

impl McpCallResult {
    /// 把所有文本块用换行拼起来；没有文本块时返回空串。
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|content| match content {
                McpContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// 经 `initialize` 握手后的 MCP stdio 客户端句柄；`Clone` 共享同一个后台会话。
#[derive(Clone)]
pub struct McpClient {
    session: Arc<Session>,
    details: Arc<SessionDetails>,
}

impl fmt::Debug for McpClient {
    /// 不打印环境变量、参数或工具内容。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("program", &self.session.shared.config.program)
            .field("protocol_version", &self.details.protocol_version)
            .field("running", &self.session.shared.is_running())
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// 启动服务端子进程并完成 `initialize` / `notifications/initialized` 握手。
    ///
    /// 任何失败都会终止已启动的子进程；失败的会话不会返回给调用方。
    pub async fn connect(config: McpClientConfig) -> Result<Self, McpError> {
        config.validate()?;

        // 先创建 Job Object；创建失败直接 fail-closed，不启动不受进程树约束的 server。
        #[cfg(windows)]
        let prepared_tree =
            ChildTreeGuard::prepare().map_err(|message| McpError::Spawn { message })?;

        let mut command = Command::new(&config.program);
        command
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command.env_clear();
        for key in INHERITED_ENV {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for (key, value) in &config.env {
            command.env(key, value);
        }
        if let Some(directory) = &config.working_directory {
            command.current_dir(directory);
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);

        let mut child = command.spawn().map_err(|error| McpError::Spawn {
            message: describe_io_error(&error),
        })?;
        // Windows: the server starts suspended, so it cannot spawn any descendant (for example
        // the cua-driver-uia helper) before it is assigned to the kill-on-close Job Object.
        // The guard is owned by the driver task; stop/cancel/crash/drop close the job and reap
        // the whole tree. Failure to create the job, assign the process, or resume it is
        // fail-closed: the child is killed and connect fails instead of running a process tree
        // outside control.
        #[cfg(windows)]
        let tree_guard = match prepared_tree.attach_and_resume(&child) {
            Ok(()) => prepared_tree,
            Err(message) => {
                // Close the Job first so an already-assigned but still-suspended child is
                // terminated even if start_kill below fails; then reap the direct child.
                drop(prepared_tree);
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(McpError::Spawn { message });
            }
        };
        #[cfg(not(windows))]
        let tree_guard = ChildTreeGuard::attach(&child);
        let stdin = child.stdin.take().ok_or_else(|| McpError::Spawn {
            message: "server stdin was not piped".to_owned(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| McpError::Spawn {
            message: "server stdout was not piped".to_owned(),
        })?;

        let (command_sender, command_receiver) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_sender, event_receiver) = mpsc::channel(INBOUND_CHANNEL_CAPACITY);
        let (status_sender, _status_receiver) = watch::channel(None);
        let shared = Arc::new(Shared {
            config: config.clone(),
            status: status_sender,
            tools: RwLock::new(Vec::new()),
        });
        let session = Arc::new(Session {
            shared: Arc::clone(&shared),
            commands: command_sender,
            slots: Arc::new(Semaphore::new(config.max_in_flight)),
            next_id: AtomicU64::new(1),
        });

        tokio::spawn(reader_task(
            stdout,
            config.max_frame_bytes,
            config.max_total_output_bytes,
            event_sender,
        ));
        tokio::spawn(driver_task(
            child,
            stdin,
            shared,
            command_receiver,
            event_receiver,
            tree_guard,
        ));

        let request = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": CLIENT_NAME, "version": CLIENT_VERSION },
        });
        let initialize = match session
            .request("initialize", request, config.request_timeout, None)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                session.shutdown().await;
                return Err(error);
            }
        };
        let details = match parse_initialize_result(&initialize) {
            Ok(details) => details,
            Err(error) => {
                return Err(session.protocol_failure(error).await);
            }
        };
        if let Err(error) = session.notify("notifications/initialized", None).await {
            session.shutdown().await;
            return Err(error);
        }

        Ok(Self {
            session,
            details: Arc::new(details),
        })
    }

    /// 服务端在 `initialize` 中返回的 `serverInfo`。
    pub fn server_info(&self) -> &McpServerInfo {
        &self.details.server_info
    }

    /// 协商后的协议版本。
    pub fn protocol_version(&self) -> &str {
        &self.details.protocol_version
    }

    /// 服务端能力子集。
    pub fn capabilities(&self) -> &McpServerCapabilities {
        &self.details.capabilities
    }

    /// 会话是否仍在运行（未关闭、未失败）。
    pub fn is_running(&self) -> bool {
        self.session.shared.is_running()
    }

    /// 会话停止的原因；仍在运行时为 `None`。干净关闭报告 [`McpError::NotRunning`]。
    pub fn stop_error(&self) -> Option<McpError> {
        self.session.shared.stop_error()
    }

    /// 最近一次成功 `tools/list` 的缓存快照；刷新失败或会话停止后为空。
    pub fn tools(&self) -> Vec<McpTool> {
        self.session.shared.tools_snapshot()
    }

    /// 分页拉取工具清单并替换缓存。拉取开始时先清空旧缓存，失败后不会沿用旧清单。
    pub async fn list_tools(&self) -> Result<Vec<McpTool>, McpError> {
        if !self.session.shared.is_running() {
            return Err(McpError::NotRunning);
        }
        self.session.shared.clear_tools();

        let max_pages = self.session.shared.config.max_tools_list_pages;
        let max_tools = self.session.shared.config.max_tools;
        let mut tools = Vec::new();
        let mut seen_names = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > max_pages {
                return Err(self
                    .session
                    .protocol_failure(McpError::TooManyPages { limit: max_pages })
                    .await);
            }
            let params = match cursor.as_deref() {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self
                .session
                .request(
                    "tools/list",
                    params,
                    self.session.shared.config.request_timeout,
                    None,
                )
                .await?;
            let page = match parse_tools_page(&result, &mut seen_names, max_tools) {
                Ok(page) => page,
                Err(error) => return Err(self.session.protocol_failure(error).await),
            };
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(self
                            .session
                            .protocol_failure(protocol("tools/list returned the same cursor twice"))
                            .await);
                    }
                    cursor = Some(next);
                }
                None => break,
            }
        }
        self.session.shared.replace_tools(tools.clone());
        Ok(tools)
    }

    /// 调用一个已发现的工具；`arguments` 始终是 JSON 对象。
    ///
    /// 超时（`call_timeout`）会终止会话，详见模块文档。
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult, McpError> {
        self.call_tool_inner(name, arguments, None).await
    }

    /// 与 [`McpClient::call_tool`] 相同，但额外响应取消：取消会终止会话（桌面动作可能已发生）。
    pub async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        cancel: &CancelHandle,
    ) -> Result<McpCallResult, McpError> {
        self.call_tool_inner(name, arguments, Some(cancel)).await
    }

    async fn call_tool_inner(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        cancel: Option<&CancelHandle>,
    ) -> Result<McpCallResult, McpError> {
        if !self.session.shared.is_running() {
            return Err(McpError::NotRunning);
        }
        let known = self
            .session
            .shared
            .tools_snapshot()
            .iter()
            .any(|tool| tool.name == name);
        if !known {
            return Err(McpError::UnknownTool {
                name: display_tool_name(name),
            });
        }
        let params = json!({ "name": name, "arguments": Value::Object(arguments) });
        let result = self
            .session
            .request(
                "tools/call",
                params,
                self.session.shared.config.call_timeout,
                cancel,
            )
            .await?;
        match parse_call_result(&result) {
            Ok(result) => Ok(result),
            Err(error) => Err(self.session.protocol_failure(error).await),
        }
    }

    /// 优雅关闭会话：关闭 stdin，最多等待 `shutdown_timeout`，然后强杀；可重复调用。
    pub async fn shutdown(&self) {
        self.session.shutdown().await;
    }
}

struct SessionDetails {
    server_info: McpServerInfo,
    protocol_version: String,
    capabilities: McpServerCapabilities,
}

/// 会话与后台任务共享的状态。
struct Shared {
    config: McpClientConfig,
    /// `None` 表示运行中；`Some` 为终止原因。
    status: watch::Sender<Option<McpError>>,
    /// 最近一次成功 `tools/list` 的缓存。
    tools: RwLock<Vec<McpTool>>,
}

impl Shared {
    fn is_running(&self) -> bool {
        self.status.borrow().is_none()
    }

    fn stop_error(&self) -> Option<McpError> {
        self.status.borrow().clone()
    }

    fn mark_stopped(&self, error: McpError) {
        self.status.send_replace(Some(error));
    }

    fn tools_snapshot(&self) -> Vec<McpTool> {
        self.tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn replace_tools(&self, tools: Vec<McpTool>) {
        *self
            .tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = tools;
    }

    fn clear_tools(&self) {
        self.tools
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

type PendingReply = oneshot::Sender<Result<Value, McpError>>;

enum SessionCommand {
    Request {
        id: u64,
        method: &'static str,
        params: Value,
        reply: PendingReply,
    },
    Notify {
        method: &'static str,
        params: Option<Value>,
        reply: oneshot::Sender<Result<(), McpError>>,
    },
    Abort {
        request_id: Option<u64>,
        notify_cancelled: bool,
        reason: AbortReason,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Clone, Copy)]
enum AbortReason {
    Timeout,
    Cancelled,
    Protocol(&'static str),
}

impl AbortReason {
    fn message(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Protocol(_) => "protocol error",
        }
    }
}

/// 句柄侧持有的请求入口；后台驱动任务拥有子进程的 stdin 与子进程本身。
struct Session {
    shared: Arc<Shared>,
    commands: mpsc::Sender<SessionCommand>,
    slots: Arc<Semaphore>,
    next_id: AtomicU64,
}

impl Session {
    /// 尽力把 Abort 交给驱动任务；通道满时用一个小任务补发，绝不阻塞调用方。
    fn abort(&self, request_id: Option<u64>, notify_cancelled: bool, reason: AbortReason) {
        let command = SessionCommand::Abort {
            request_id,
            notify_cancelled,
            reason,
        };
        match self.commands.try_send(command) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                let commands = self.commands.clone();
                tokio::spawn(async move {
                    let _ = commands.send(command).await;
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// 发起一个请求并等待匹配的响应；超时或取消时终止整个会话。
    async fn request(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancelHandle>,
    ) -> Result<Value, McpError> {
        if !self.shared.is_running() {
            return Err(McpError::NotRunning);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_sender, reply_receiver) = oneshot::channel();
        let exchange = async move {
            let _permit = match self.slots.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return Err(McpError::Closed),
            };
            self.commands
                .send(SessionCommand::Request {
                    id,
                    method,
                    params,
                    reply: reply_sender,
                })
                .await
                .map_err(|_| McpError::Closed)?;
            match reply_receiver.await {
                Ok(result) => result,
                Err(_) => Err(McpError::Aborted),
            }
        };
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            () = cancelled => {
                self.abort(Some(id), true, AbortReason::Cancelled);
                Err(McpError::Cancelled)
            }
            result = tokio::time::timeout(timeout, exchange) => match result {
                Ok(result) => result,
                Err(_) => {
                    self.abort(Some(id), true, AbortReason::Timeout);
                    Err(McpError::Timeout { millis: duration_millis(timeout) })
                }
            }
        }
    }

    /// 发送一条通知并等待它写入 stdin（不等待任何响应）。
    async fn notify(&self, method: &'static str, params: Option<Value>) -> Result<(), McpError> {
        if !self.shared.is_running() {
            return Err(McpError::NotRunning);
        }
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(SessionCommand::Notify {
                method,
                params,
                reply,
            })
            .await
            .map_err(|_| McpError::Closed)?;
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(McpError::Aborted),
        }
    }

    /// 由句柄侧判定出的协议错误：终止会话、等待驱动清理完毕，再把原错误交还调用方。
    async fn protocol_failure(&self, error: McpError) -> McpError {
        let _ = self
            .commands
            .send(SessionCommand::Abort {
                request_id: None,
                notify_cancelled: false,
                reason: AbortReason::Protocol("invalid MCP result"),
            })
            .await;
        self.wait_until_stopped().await;
        error
    }

    async fn wait_until_stopped(&self) {
        let mut status = self.shared.status.subscribe();
        loop {
            let stopped = status.borrow_and_update().is_some();
            if stopped {
                return;
            }
            if status.changed().await.is_err() {
                return;
            }
        }
    }

    async fn shutdown(&self) {
        let (reply, receiver) = oneshot::channel();
        if self
            .commands
            .send(SessionCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            let _ = receiver.await;
        }
    }
}

/// 读线程交给驱动任务的事件。
enum InboundEvent {
    Message(Incoming),
    Eof,
    Fatal(McpError),
}

/// 通过帧结构校验的一条入站 JSON-RPC 消息。
#[derive(Debug)]
enum Incoming {
    Response {
        id: Value,
        result: Result<Value, RpcError>,
    },
    Notification,
    Request {
        id: Value,
        method: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcError {
    code: i64,
    message: String,
}

/// 读线程：逐帧读取 stdout，做帧/JSON 校验后把事件交给驱动任务；出错即发出终止事件并退出。
async fn reader_task(
    stdout: ChildStdout,
    max_frame_bytes: usize,
    max_total_output_bytes: usize,
    events: mpsc::Sender<InboundEvent>,
) {
    let mut reader = LineReader::new(stdout, max_frame_bytes, max_total_output_bytes);
    loop {
        let event = match reader.next_frame().await {
            Ok(Some(frame)) => match classify_frame(&frame) {
                Ok(message) => InboundEvent::Message(message),
                Err(error) => InboundEvent::Fatal(error),
            },
            Ok(None) => InboundEvent::Eof,
            Err(error) => InboundEvent::Fatal(error),
        };
        let terminal = matches!(event, InboundEvent::Eof | InboundEvent::Fatal(_));
        if events.send(event).await.is_err() {
            return;
        }
        if terminal {
            return;
        }
    }
}

/// 驱动任务：拥有子进程，串行处理出站命令、匹配响应、应答服务端请求并负责清理。
async fn driver_task(
    mut child: Child,
    mut stdin: ChildStdin,
    shared: Arc<Shared>,
    mut commands: mpsc::Receiver<SessionCommand>,
    mut events: mpsc::Receiver<InboundEvent>,
    _tree: ChildTreeGuard,
) {
    let mut pending: HashMap<u64, PendingReply> = HashMap::new();
    let mut shutdown_reply: Option<oneshot::Sender<()>> = None;

    let exit: McpError = loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                let Some(command) = command else {
                    break McpError::Aborted;
                };
                match command {
                    SessionCommand::Request { id, method, params, reply } => {
                        let encoded = encode_request(id, method, &params);
                        let frame_bytes = encoded.len().saturating_sub(1);
                        if frame_bytes > shared.config.max_frame_bytes {
                            let _ = reply.send(Err(McpError::RequestTooLarge {
                                bytes: frame_bytes,
                                limit: shared.config.max_frame_bytes,
                            }));
                            continue;
                        }
                        pending.insert(id, reply);
                        if let Err(error) =
                            write_frame(&mut stdin, &encoded, shared.config.request_timeout).await
                        {
                            break write_failure(&mut child, error, shared.config.shutdown_timeout)
                                .await;
                        }
                    }
                    SessionCommand::Notify { method, params, reply } => {
                        let encoded = encode_notification(method, params.as_ref());
                        let frame_bytes = encoded.len().saturating_sub(1);
                        if frame_bytes > shared.config.max_frame_bytes {
                            let _ = reply.send(Err(McpError::RequestTooLarge {
                                bytes: frame_bytes,
                                limit: shared.config.max_frame_bytes,
                            }));
                            continue;
                        }
                        let result =
                            write_frame(&mut stdin, &encoded, shared.config.request_timeout).await;
                        let failed = result.clone().err();
                        let _ = reply.send(result);
                        if let Some(error) = failed {
                            break write_failure(&mut child, error, shared.config.shutdown_timeout)
                                .await;
                        }
                    }
                    SessionCommand::Abort { request_id, notify_cancelled, reason } => {
                        if let Some(id) = request_id {
                            pending.remove(&id);
                        }
                        if notify_cancelled && let Some(id) = request_id {
                            let params = json!({ "requestId": id, "reason": reason.message() });
                            let encoded =
                                encode_notification("notifications/cancelled", Some(&params));
                            let _ = write_frame(
                                &mut stdin,
                                &encoded,
                                shared.config.request_timeout,
                            )
                            .await;
                        }
                        break match reason {
                            AbortReason::Protocol(reason) => McpError::Protocol {
                                reason: reason.to_owned(),
                            },
                            AbortReason::Timeout | AbortReason::Cancelled => McpError::Aborted,
                        };
                    }
                    SessionCommand::Shutdown { reply } => {
                        shutdown_reply = Some(reply);
                        break McpError::NotRunning;
                    }
                }
            }
            event = events.recv() => {
                let Some(event) = event else {
                    break McpError::Aborted;
                };
                match event {
                    InboundEvent::Message(Incoming::Response { id, result }) => {
                        let Some(id) = id.as_u64() else {
                            continue;
                        };
                        let Some(reply) = pending.remove(&id) else {
                            continue;
                        };
                        let _ = reply.send(result.map_err(|error| McpError::Rpc {
                            code: error.code,
                            message: error.message,
                        }));
                    }
                    InboundEvent::Message(Incoming::Request { id, method }) => {
                        let encoded = if method == "ping" {
                            encode_result_frame(&id, &json!({}))
                        } else {
                            encode_error_frame(&id, -32601, "Method not found")
                        };
                        if let Err(error) =
                            write_frame(&mut stdin, &encoded, shared.config.request_timeout).await
                        {
                            break write_failure(&mut child, error, shared.config.shutdown_timeout)
                                .await;
                        }
                    }
                    InboundEvent::Message(Incoming::Notification) => {}
                    InboundEvent::Eof => {
                        // stdout 已关闭：等子进程收尾（最多 shutdown_timeout），拿退出状态。
                        let waited = tokio::time::timeout(
                            shared.config.shutdown_timeout,
                            child.wait(),
                        )
                        .await;
                        break match waited {
                            Ok(Ok(status)) => McpError::ServerExited {
                                status: exit_status_text(status),
                            },
                            Ok(Err(error)) => McpError::Io {
                                message: describe_io_error(&error),
                            },
                            Err(_) => {
                                let _ = child.kill().await;
                                McpError::ServerExited {
                                    status: "stdout closed but server did not exit".to_owned(),
                                }
                            }
                        };
                    }
                    InboundEvent::Fatal(error) => break error,
                }
            }
        }
    };

    // 清理：显式 shutdown 先给子进程关闭 stdin 后的退出机会；其它情况直接终止。
    if let Some(reply) = shutdown_reply {
        drop(stdin);
        let _ = tokio::time::timeout(shared.config.shutdown_timeout, child.wait()).await;
        let _ = child.kill().await;
        for (_, pending_reply) in pending.drain() {
            let _ = pending_reply.send(Err(McpError::Aborted));
        }
        shared.mark_stopped(McpError::NotRunning);
        shared.clear_tools();
        let _ = reply.send(());
    } else {
        let _ = child.kill().await;
        for (_, pending_reply) in pending.drain() {
            let _ = pending_reply.send(Err(exit.clone()));
        }
        shared.mark_stopped(exit);
        shared.clear_tools();
    }
}

/// Windows 进程树守卫：把 MCP 服务端进程放进一个 `KILL_ON_JOB_CLOSE` 的 Job Object。
///
/// 句柄必须在整个子进程生命周期内保持打开；本值由 [`driver_task`] 持有，任务退出（正常
/// shutdown、取消、超时、崩溃、future 被丢弃）时随之 drop，Job 关闭会终止服务端以及所有仍在
/// Job 内的后代进程（例如 `cua-driver-uia.exe`）。
///
/// Windows 上先创建 Job，再以 `CREATE_SUSPENDED` 启动进程、加入 Job 后才恢复执行；创建、
/// 分配或恢复任一步失败都会终止子进程并让 [`McpClient::connect`] 失败（fail-closed），不会
/// 退化为“只杀直接子进程”而放过后代。非 Windows 平台为空操作。
struct ChildTreeGuard {
    #[cfg(windows)]
    #[allow(dead_code)] // held for its Drop (closing the Job handle kills descendants)
    job: Option<job_object::KillOnCloseJob>,
}

impl ChildTreeGuard {
    #[cfg(windows)]
    fn prepare() -> Result<Self, String> {
        let job = job_object::KillOnCloseJob::create().ok_or_else(|| {
            "failed to create a kill-on-close Windows Job Object for the MCP server process tree"
                .to_owned()
        })?;
        Ok(Self { job: Some(job) })
    }

    /// 把仍处于挂起状态的子进程加入 Job 后恢复执行；失败时返回错误，调用方负责终止子进程。
    #[cfg(windows)]
    fn attach_and_resume(&self, child: &Child) -> Result<(), String> {
        let some_job = self
            .job
            .as_ref()
            .ok_or_else(|| "MCP server process-tree Job Object is unavailable".to_owned())?;
        let process = child.raw_handle().ok_or_else(|| {
            "MCP server process handle is unavailable for Job Object assignment".to_owned()
        })?;
        if !some_job.assign(process) {
            return Err(
                "failed to assign the MCP server to the kill-on-close Windows Job Object"
                    .to_owned(),
            );
        }
        if !some_job.resume(process) {
            return Err(
                "failed to resume the MCP server after joining the Windows Job Object".to_owned(),
            );
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn attach(_child: &Child) -> Self {
        Self {}
    }
}

#[cfg(windows)]
mod job_object {
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    #[link(name = "ntdll")]
    unsafe extern "system" {
        /// `NtResumeProcess` 恢复整个进程的所有线程；用于在子进程加入 Job 后解除
        /// `CREATE_SUSPENDED`。返回 NTSTATUS（>= 0 表示成功）。
        fn NtResumeProcess(process_handle: RawHandle) -> i32;
    }

    /// 关闭句柄即终止 Job 内所有进程的 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）。
    pub(super) struct KillOnCloseJob {
        handle: HANDLE,
    }

    // HANDLE 可安全地跨线程移动（只在 Drop 时关闭一次）。
    unsafe impl Send for KillOnCloseJob {}

    impl KillOnCloseJob {
        /// 创建 Job 并设置 `KILL_ON_JOB_CLOSE`；失败返回 `None`，调用方据此 fail-closed。
        pub(super) fn create() -> Option<Self> {
            // SAFETY: 空安全描述符/空名字创建匿名 Job；结构体由系统读取，长度匹配。
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&information).cast(),
                    u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .unwrap_or(u32::MAX),
                );
                if configured == 0 {
                    CloseHandle(handle);
                    return None;
                }
                Some(Self { handle })
            }
        }

        /// 把已启动的子进程（及其之后创建的后代）加入 Job；失败返回 `false`，调用方据此
        /// fail-closed 终止子进程，不会让进程继续在 Job 之外运行。
        pub(super) fn assign(&self, process: RawHandle) -> bool {
            // SAFETY: 两个句柄都由调用方保证在本调用期间有效；失败由调用方 fail-closed。
            unsafe { AssignProcessToJobObject(self.handle, process) != 0 }
        }

        /// 恢复一个以 `CREATE_SUSPENDED` 启动的进程；必须在 [`Self::assign`] 成功之后调用。
        pub(super) fn resume(&self, process: RawHandle) -> bool {
            // SAFETY: 进程句柄由调用方保证有效；NtResumeProcess 是 ntdll 的进程级恢复入口，
            // 与 std/tokio 的 Child 句柄兼容，返回 NTSTATUS。
            unsafe { NtResumeProcess(process) >= 0 }
        }
    }

    impl Drop for KillOnCloseJob {
        fn drop(&mut self) {
            // SAFETY: handle 由本结构独占，且只会在这里关闭一次。
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// 带取消安全读取的逐行读取器：先检查长度再累积，避免单行无限增长。
struct LineReader<R> {
    reader: BufReader<R>,
    max_frame_bytes: usize,
    max_total_output_bytes: usize,
    total_output_bytes: usize,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    fn new(reader: R, max_frame_bytes: usize, max_total_output_bytes: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            max_frame_bytes,
            max_total_output_bytes,
            total_output_bytes: 0,
        }
    }

    /// 返回下一条去掉行结束符的帧；`Ok(None)` 表示干净的 EOF。
    async fn next_frame(&mut self) -> Result<Option<Vec<u8>>, McpError> {
        let mut frame: Vec<u8> = Vec::new();
        loop {
            let available = match self.reader.fill_buf().await {
                Ok(available) => available,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(McpError::Io {
                        message: describe_io_error(&error),
                    });
                }
            };
            if available.is_empty() {
                if frame.is_empty() {
                    return Ok(None);
                }
                return Err(protocol("stdout ended inside a frame"));
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_len = newline.unwrap_or(available.len());
            let consumed = if newline.is_some() {
                chunk_len + 1
            } else {
                chunk_len
            };
            let frame_bytes = frame.len().saturating_add(chunk_len);
            if frame_bytes > self.max_frame_bytes {
                return Err(McpError::FrameTooLarge {
                    bytes: frame_bytes,
                    limit: self.max_frame_bytes,
                });
            }
            frame.extend_from_slice(&available[..chunk_len]);
            self.reader.consume(consumed);
            if newline.is_some() {
                let total = self
                    .total_output_bytes
                    .saturating_add(frame.len().saturating_add(1));
                if total > self.max_total_output_bytes {
                    return Err(McpError::OutputLimitExceeded {
                        limit: self.max_total_output_bytes,
                    });
                }
                self.total_output_bytes = total;
                if frame.last() == Some(&b'\r') {
                    frame.pop();
                }
                if frame.iter().all(u8::is_ascii_whitespace) {
                    return Err(protocol("empty stdout frame"));
                }
                return Ok(Some(frame));
            }
        }
    }
}

async fn write_frame(
    stdin: &mut ChildStdin,
    frame: &[u8],
    timeout: Duration,
) -> Result<(), McpError> {
    let write = async {
        stdin.write_all(frame).await?;
        stdin.flush().await
    };
    match tokio::time::timeout(timeout, write).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(McpError::Io {
            message: describe_io_error(&error),
        }),
        Err(_) => Err(protocol("timed out writing to server stdin")),
    }
}

/// stdin 写入失败后，如果子进程在 `timeout` 内退出，就把错误升级为带退出状态的结构化错误。
async fn write_failure(child: &mut Child, error: McpError, timeout: Duration) -> McpError {
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => McpError::ServerExited {
            status: exit_status_text(status),
        },
        _ => error,
    }
}

fn encode_request(id: u64, method: &str, params: &Value) -> Vec<u8> {
    encode_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))
}

fn encode_notification(method: &str, params: Option<&Value>) -> Vec<u8> {
    let mut message = Map::new();
    message.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
    message.insert("method".to_owned(), Value::String(method.to_owned()));
    if let Some(params) = params {
        message.insert("params".to_owned(), params.clone());
    }
    encode_line(Value::Object(message))
}

fn encode_result_frame(id: &Value, result: &Value) -> Vec<u8> {
    encode_line(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn encode_error_frame(id: &Value, code: i64, message: &str) -> Vec<u8> {
    encode_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    }))
}

fn encode_line(value: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&value).expect("JSON values always serialize");
    bytes.push(b'\n');
    bytes
}

/// 校验一帧的 JSON-RPC 2.0 信封；`result` 必须是对象，错误响应只保留 code 与脱敏 message。
fn classify_frame(frame: &[u8]) -> Result<Incoming, McpError> {
    let value: Value = serde_json::from_slice(frame).map_err(|error| McpError::Protocol {
        reason: format!(
            "invalid JSON ({:?}) at line {} column {}",
            error.classify(),
            error.line(),
            error.column()
        ),
    })?;
    let Some(object) = value.as_object() else {
        return Err(protocol("frame is not a JSON object"));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(protocol("jsonrpc must be \"2.0\""));
    }
    if let Some(method) = object.get("method") {
        let Some(method) = method.as_str() else {
            return Err(protocol("method must be a string"));
        };
        return match object.get("id") {
            None => Ok(Incoming::Notification),
            Some(id @ (Value::String(_) | Value::Number(_))) => Ok(Incoming::Request {
                id: id.clone(),
                method: method.to_owned(),
            }),
            Some(_) => Err(protocol("server request id must be a string or number")),
        };
    }
    let Some(id) = object.get("id") else {
        return Err(protocol(
            "frame is neither a request, a notification nor a response",
        ));
    };
    if !matches!(id, Value::String(_) | Value::Number(_)) {
        return Err(protocol("response id must be a string or number"));
    }
    let result = object.get("result");
    let error = object.get("error");
    match (result, error) {
        (Some(result), None) => {
            if !result.is_object() {
                return Err(protocol("response result must be an object"));
            }
            Ok(Incoming::Response {
                id: id.clone(),
                result: Ok(result.clone()),
            })
        }
        (None, Some(error)) => {
            let Some(error) = error.as_object() else {
                return Err(protocol("response error must be an object"));
            };
            let Some(code) = error.get("code").and_then(Value::as_i64) else {
                return Err(protocol("response error code must be an integer"));
            };
            let Some(message) = error.get("message").and_then(Value::as_str) else {
                return Err(protocol("response error message must be a string"));
            };
            Ok(Incoming::Response {
                id: id.clone(),
                result: Err(RpcError {
                    code,
                    message: sanitize_text(message, MAX_ERROR_MESSAGE_CHARS),
                }),
            })
        }
        (Some(_), Some(_)) => Err(protocol("response contains both result and error")),
        (None, None) => Err(protocol("response contains neither result nor error")),
    }
}

/// 校验 `initialize` 结果，只保留受控字段。
fn parse_initialize_result(result: &Value) -> Result<SessionDetails, McpError> {
    let Some(object) = result.as_object() else {
        return Err(protocol("initialize result must be an object"));
    };
    let Some(version) = object.get("protocolVersion").and_then(Value::as_str) else {
        return Err(protocol("initialize result has no protocolVersion"));
    };
    if !MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(&version) {
        return Err(McpError::UnsupportedProtocolVersion {
            version: sanitize_text(version, 64),
        });
    }
    let Some(capabilities) = object.get("capabilities").and_then(Value::as_object) else {
        return Err(protocol("initialize result has no capabilities object"));
    };
    let (tools, tools_list_changed) = match capabilities.get("tools") {
        None => (false, false),
        Some(Value::Object(tools)) => {
            let list_changed = match tools.get("listChanged") {
                None => false,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| protocol("capabilities.tools.listChanged must be a boolean"))?,
            };
            (true, list_changed)
        }
        Some(_) => return Err(protocol("capabilities.tools must be an object")),
    };
    let Some(server_info) = object.get("serverInfo").and_then(Value::as_object) else {
        return Err(protocol("initialize result has no serverInfo object"));
    };
    let Some(name) = server_info.get("name").and_then(Value::as_str) else {
        return Err(protocol("serverInfo.name must be a string"));
    };
    let name = sanitize_text(name, MAX_SERVER_INFO_CHARS);
    if name.is_empty() {
        return Err(protocol("serverInfo.name must not be empty"));
    }
    let Some(server_version) = server_info.get("version").and_then(Value::as_str) else {
        return Err(protocol("serverInfo.version must be a string"));
    };
    Ok(SessionDetails {
        server_info: McpServerInfo {
            name,
            version: sanitize_text(server_version, MAX_SERVER_INFO_CHARS),
        },
        protocol_version: version.to_owned(),
        capabilities: McpServerCapabilities {
            tools,
            tools_list_changed,
        },
    })
}

struct ToolsPage {
    tools: Vec<McpTool>,
    next_cursor: Option<String>,
}

/// 校验一页 `tools/list` 结果，并与之前页面累计的名称去重。
fn parse_tools_page(
    result: &Value,
    seen_names: &mut HashSet<String>,
    max_tools: usize,
) -> Result<ToolsPage, McpError> {
    let Some(object) = result.as_object() else {
        return Err(protocol("tools/list result must be an object"));
    };
    let Some(items) = object.get("tools").and_then(Value::as_array) else {
        return Err(protocol("tools/list result has no tools array"));
    };
    let mut tools = Vec::with_capacity(items.len().min(max_tools));
    for item in items {
        let tool = parse_tool(item)?;
        if !seen_names.insert(tool.name.clone()) {
            return Err(protocol("tools/list contains a duplicate tool name"));
        }
        if seen_names.len() > max_tools {
            return Err(McpError::TooManyTools { limit: max_tools });
        }
        tools.push(tool);
    }
    let next_cursor = match object.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) if cursor.is_empty() => None,
        Some(Value::String(cursor)) => {
            if cursor.chars().count() > MAX_CURSOR_CHARS {
                return Err(protocol("tools/list nextCursor is too long"));
            }
            Some(cursor.clone())
        }
        Some(_) => return Err(protocol("tools/list nextCursor must be a string")),
    };
    Ok(ToolsPage { tools, next_cursor })
}

fn parse_tool(value: &Value) -> Result<McpTool, McpError> {
    let Some(object) = value.as_object() else {
        return Err(protocol("tool entry must be an object"));
    };
    let Some(name) = object.get("name").and_then(Value::as_str) else {
        return Err(protocol("tool name must be a string"));
    };
    if !is_valid_tool_name(name) {
        return Err(protocol(
            "tool name must be 1..=128 ASCII letters, digits, '_' or '-'",
        ));
    }
    let description = match object.get("description") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(description)) => truncate_chars(description, MAX_DESCRIPTION_CHARS),
        Some(_) => return Err(protocol("tool description must be a string")),
    };
    let input_schema = match object.get("inputSchema") {
        Some(schema @ Value::Object(_)) => schema.clone(),
        _ => return Err(protocol("tool inputSchema must be an object")),
    };
    let annotations = match object.get("annotations") {
        None | Some(Value::Null) => McpToolAnnotations::default(),
        Some(Value::Object(annotations)) => parse_annotations(annotations),
        Some(_) => return Err(protocol("tool annotations must be an object")),
    };
    Ok(McpTool {
        name: name.to_owned(),
        description,
        input_schema,
        annotations,
    })
}

/// 注解只是提示：只提取已知布尔提示与标题，其它字段忽略，类型不符的提示按未提供处理。
fn parse_annotations(object: &Map<String, Value>) -> McpToolAnnotations {
    let flag = |key: &str| object.get(key).and_then(Value::as_bool).unwrap_or(false);
    McpToolAnnotations {
        title: object
            .get("title")
            .and_then(Value::as_str)
            .map(|title| truncate_chars(title, MAX_ANNOTATION_TITLE_CHARS)),
        read_only_hint: flag("readOnlyHint"),
        destructive_hint: flag("destructiveHint"),
        idempotent_hint: flag("idempotentHint"),
        open_world_hint: flag("openWorldHint"),
    }
}

/// 校验 `tools/call` 结果对象。
fn parse_call_result(result: &Value) -> Result<McpCallResult, McpError> {
    let Some(object) = result.as_object() else {
        return Err(protocol("tool call result must be an object"));
    };
    let is_error = match object.get("isError") {
        None => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| protocol("tool call result isError must be a boolean"))?,
    };
    let content = match object.get("content") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_CONTENT_ITEMS {
                return Err(protocol("tool call result has too many content blocks"));
            }
            let mut content = Vec::with_capacity(items.len());
            for item in items {
                content.push(parse_content(item)?);
            }
            content
        }
        Some(_) => return Err(protocol("tool call result content must be an array")),
    };
    let structured_content = match object.get("structuredContent") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return Err(protocol(
                "tool call result structuredContent must be an object",
            ));
        }
    };
    Ok(McpCallResult {
        is_error,
        content,
        structured_content,
    })
}

fn parse_content(value: &Value) -> Result<McpContent, McpError> {
    let Some(object) = value.as_object() else {
        return Err(protocol("tool call content block must be an object"));
    };
    let Some(kind) = object.get("type").and_then(Value::as_str) else {
        return Err(protocol("tool call content block has no type string"));
    };
    match kind {
        "text" => {
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return Err(protocol("text content block has no text string"));
            };
            Ok(McpContent::Text {
                text: text.to_owned(),
            })
        }
        "image" => {
            let Some(data) = object.get("data").and_then(Value::as_str) else {
                return Err(protocol("image content block has no data string"));
            };
            let mime_type = match object.get("mimeType") {
                None | Some(Value::Null) => None,
                Some(Value::String(mime_type)) => Some(mime_type.clone()),
                Some(_) => {
                    return Err(protocol("image content block mimeType must be a string"));
                }
            };
            Ok(McpContent::Image {
                mime_type,
                data: data.to_owned(),
            })
        }
        _ => Ok(McpContent::Other),
    }
}

/// MCP 工具名规则：1..=128 字节的 ASCII 字母、数字、下划线或连字符。
fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// 把请求方的工具名收敛成可安全放入错误文案的形式。
fn display_tool_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        .take(128)
        .collect();
    if cleaned.is_empty() {
        "<invalid>".to_owned()
    } else {
        cleaned
    }
}

/// 去掉控制字符/双向格式字符，折叠空白并限制字符数；用于所有来自对端的错误文案。
fn sanitize_text(input: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut pending_space = false;
    let mut written = 0usize;
    for character in input.chars() {
        if written >= max_chars {
            break;
        }
        if character.is_whitespace() || is_unsafe_format_char(character) {
            pending_space = !output.is_empty();
            continue;
        }
        if pending_space {
            output.push(' ');
            written += 1;
            pending_space = false;
        }
        output.push(character);
        written += 1;
    }
    output
}

fn is_unsafe_format_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_owned()
    } else {
        input.chars().take(max_chars).collect()
    }
}

fn protocol(reason: &str) -> McpError {
    McpError::Protocol {
        reason: reason.to_owned(),
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn describe_io_error(error: &std::io::Error) -> String {
    match error.raw_os_error() {
        Some(code) => format!("{:?} (os error {code})", error.kind()),
        None => format!("{:?}", error.kind()),
    }
}

fn exit_status_text(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_owned(),
    }
}

/// Windows 上 `Command::new` 对 `.bat`/`.cmd` 会隐式经过 `cmd.exe`，这里直接拒绝脚本。
fn validate_program_extension(program: &Path) -> Result<(), McpError> {
    #[cfg(windows)]
    {
        let extension = program
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(
            extension.as_deref(),
            Some("bat" | "cmd" | "ps1" | "vbs" | "js" | "wsf")
        ) {
            return Err(McpError::Config {
                reason: "shell and script programs are not allowed; pass an executable path"
                    .to_owned(),
            });
        }
    }
    #[cfg(not(windows))]
    let _ = program;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use super::*;

    fn frame(value: Value) -> Vec<u8> {
        serde_json::to_vec(&value).expect("serialize test frame")
    }

    /// 每次 `poll_read` 最多交出 `chunk` 字节，用来验证跨 `fill_buf` 边界的帧拼装。
    struct ChunkedReader {
        data: Vec<u8>,
        position: usize,
        chunk: usize,
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            if this.position >= this.data.len() {
                return Poll::Ready(Ok(()));
            }
            let end = (this.position + this.chunk).min(this.data.len());
            buffer.put_slice(&this.data[this.position..end]);
            this.position = end;
            Poll::Ready(Ok(()))
        }
    }

    async fn read_frames(
        input: &[u8],
        max_frame: usize,
        max_total: usize,
    ) -> Vec<Result<Vec<u8>, McpError>> {
        let mut reader = LineReader::new(input, max_frame, max_total);
        let mut frames = Vec::new();
        loop {
            match reader.next_frame().await {
                Ok(Some(frame)) => frames.push(Ok(frame)),
                Ok(None) => break,
                Err(error) => {
                    frames.push(Err(error));
                    break;
                }
            }
        }
        frames
    }

    fn test_config() -> McpClientConfig {
        let program = if cfg!(windows) {
            PathBuf::from(r"C:\Windows\System32\notepad.exe")
        } else {
            PathBuf::from("/bin/true")
        };
        McpClientConfig::new(program)
    }

    #[tokio::test]
    async fn mcp_frame_reader_accepts_lf_crlf_and_chunked_frames() {
        let frames = read_frames(b"{\"a\":1}\r\n{\"b\":2}\n", 64, 1024).await;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].as_ref().expect("first frame"), b"{\"a\":1}");
        assert_eq!(frames[1].as_ref().expect("second frame"), b"{\"b\":2}");

        let mut chunked = LineReader::new(
            ChunkedReader {
                data: b"{\"a\":1}\n{\"b\":2}\n".to_vec(),
                position: 0,
                chunk: 1,
            },
            64,
            1024,
        );
        let mut decoded = Vec::new();
        while let Some(frame) = chunked.next_frame().await.expect("chunked frame") {
            decoded.push(String::from_utf8(frame).expect("utf-8 frame"));
        }
        assert_eq!(decoded, vec!["{\"a\":1}", "{\"b\":2}"]);
    }

    #[tokio::test]
    async fn mcp_frame_reader_rejects_empty_and_whitespace_frames() {
        for input in [b"\n".as_slice(), b"   \r\n".as_slice(), b"\t\n".as_slice()] {
            let frames = read_frames(input, 64, 1024).await;
            assert_eq!(frames.len(), 1);
            assert!(
                matches!(frames[0], Err(McpError::Protocol { .. })),
                "input {input:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn mcp_frame_reader_rejects_oversized_and_incomplete_frames() {
        let frames = read_frames(b"1234567890", 4, 1024).await;
        assert!(matches!(
            frames.as_slice(),
            [Err(McpError::FrameTooLarge { limit: 4, .. })]
        ));

        let frames = read_frames(b"12345\n", 4, 1024).await;
        assert!(matches!(
            frames.as_slice(),
            [Err(McpError::FrameTooLarge { limit: 4, .. })]
        ));

        let frames = read_frames(b"{\"a\":1}", 64, 1024).await;
        assert!(matches!(
            frames.as_slice(),
            [Err(McpError::Protocol { .. })]
        ));

        // 恰好等于上限的帧必须被接受（上限按不含换行的字节数计）。
        let frames = read_frames(b"{\"a\":1}\n", 7, 1024).await;
        assert!(matches!(frames.as_slice(), [Ok(frame)] if frame == b"{\"a\":1}"));
    }

    #[tokio::test]
    async fn mcp_frame_reader_rejects_chunked_oversized_frame() {
        let mut reader = LineReader::new(
            ChunkedReader {
                data: b"12345678\n".to_vec(),
                position: 0,
                chunk: 1,
            },
            4,
            1024,
        );
        let error = reader.next_frame().await.expect_err("oversized frame");
        assert!(matches!(error, McpError::FrameTooLarge { limit: 4, .. }));
    }

    #[tokio::test]
    async fn mcp_frame_reader_enforces_total_output_limit() {
        let frames = read_frames(b"{}\n{}\n{}\n", 64, 6).await;
        assert_eq!(frames.len(), 3);
        assert!(frames[0].is_ok());
        assert!(frames[1].is_ok());
        assert!(matches!(
            frames[2],
            Err(McpError::OutputLimitExceeded { limit: 6 })
        ));
    }

    #[test]
    fn mcp_encoder_emits_single_line_json_rpc() {
        let params = json!({ "text": "line1\nline2", "nested": { "quote": "\"" } });
        let encoded = encode_request(7, "tools/call", &params);
        assert_eq!(encoded.last(), Some(&b'\n'));
        let body = &encoded[..encoded.len() - 1];
        assert!(!body.contains(&b'\n'), "strings must be escaped, not raw");
        let decoded: Value = serde_json::from_slice(body).expect("valid JSON");
        assert_eq!(decoded["jsonrpc"], "2.0");
        assert_eq!(decoded["id"], 7);
        assert_eq!(decoded["method"], "tools/call");
        assert_eq!(decoded["params"], params);

        let notification = encode_notification("notifications/initialized", None);
        assert_eq!(
            notification,
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n"
        );
        let cancelled = encode_notification(
            "notifications/cancelled",
            Some(&json!({ "requestId": 3, "reason": "timeout" })),
        );
        let decoded: Value =
            serde_json::from_slice(&cancelled[..cancelled.len() - 1]).expect("valid JSON");
        assert_eq!(decoded["params"]["requestId"], 3);
        assert!(decoded.get("id").is_none());

        let error = encode_error_frame(
            &Value::String("srv-1".to_owned()),
            -32601,
            "Method not found",
        );
        let decoded: Value = serde_json::from_slice(&error[..error.len() - 1]).expect("valid JSON");
        assert_eq!(decoded["id"], "srv-1");
        assert_eq!(decoded["error"]["code"], -32601);

        let result = encode_result_frame(&json!(9), &json!({ "ok": true }));
        let decoded: Value =
            serde_json::from_slice(&result[..result.len() - 1]).expect("valid JSON");
        assert_eq!(decoded["id"], 9);
        assert_eq!(decoded["result"], json!({ "ok": true }));
    }

    #[test]
    fn mcp_classify_accepts_responses_notifications_and_requests() {
        let incoming = classify_frame(&frame(
            json!({ "jsonrpc": "2.0", "id": 4, "result": { "ok": true } }),
        ))
        .expect("response");
        assert!(matches!(
            incoming,
            Incoming::Response { ref id, result: Ok(_) } if id.as_u64() == Some(4)
        ));

        let incoming = classify_frame(&frame(json!({
            "jsonrpc": "2.0",
            "id": "abc",
            "error": { "code": -32601, "message": "no such tool", "data": { "secret": "x" } }
        })))
        .expect("error response");
        match incoming {
            Incoming::Response {
                id,
                result: Err(error),
            } => {
                assert_eq!(id, json!("abc"));
                assert_eq!(error.code, -32601);
                assert_eq!(error.message, "no such tool");
            }
            other => panic!("unexpected message: {other:?}"),
        }

        let incoming = classify_frame(&frame(json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        })))
        .expect("notification");
        assert!(matches!(incoming, Incoming::Notification));

        let incoming = classify_frame(&frame(json!({
            "jsonrpc": "2.0",
            "id": "srv-1",
            "method": "sampling/createMessage",
            "params": {}
        })))
        .expect("server request");
        match incoming {
            Incoming::Request { id, method } => {
                assert_eq!(id, json!("srv-1"));
                assert_eq!(method, "sampling/createMessage");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn mcp_classify_rejects_malformed_envelopes() {
        let bad_frames = [
            json!([1, 2, 3]),
            json!({ "jsonrpc": "1.0", "id": 1, "result": {} }),
            json!({ "id": 1, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": 1 }),
            json!({ "jsonrpc": "2.0", "id": 1, "result": {}, "error": { "code": 1, "message": "x" } }),
            json!({ "jsonrpc": "2.0", "id": 1, "result": [] }),
            json!({ "jsonrpc": "2.0", "id": 1, "result": "text" }),
            json!({ "jsonrpc": "2.0", "id": 1, "error": "bad" }),
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "message": "no code" } }),
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": 1 } }),
            json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": 1, "message": 5 } }),
            json!({ "jsonrpc": "2.0", "result": {} }),
            json!({ "jsonrpc": "2.0", "id": null, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": true, "result": {} }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": 5 }),
            json!({ "jsonrpc": "2.0", "id": true, "method": "ping" }),
        ];
        for value in bad_frames {
            let result = classify_frame(&frame(value.clone()));
            assert!(
                matches!(result, Err(McpError::Protocol { .. })),
                "frame should be rejected: {value}"
            );
        }
        assert!(matches!(
            classify_frame(b"not json"),
            Err(McpError::Protocol { .. })
        ));
        assert!(matches!(
            classify_frame(b""),
            Err(McpError::Protocol { .. })
        ));
    }

    #[test]
    fn mcp_classify_sanitizes_and_bounds_rpc_error_messages() {
        let long_message = format!("line1\n\u{202E}line2\t{}", "x".repeat(5000));
        let incoming = classify_frame(&frame(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": { "code": -32000, "message": long_message }
        })))
        .expect("error response");
        let Incoming::Response {
            result: Err(error), ..
        } = incoming
        else {
            panic!("expected an error response");
        };
        assert!(error.message.chars().count() <= MAX_ERROR_MESSAGE_CHARS);
        assert!(error.message.starts_with("line1 line2 "));
        assert!(
            !error
                .message
                .chars()
                .any(|character| character.is_control() || is_unsafe_format_char(character))
        );
    }

    #[test]
    fn mcp_sanitize_text_collapses_whitespace_and_strips_controls() {
        let cleaned = sanitize_text("  a\n\tb\u{202E}c  ", 100);
        assert_eq!(cleaned, "a b c");
        let truncated = sanitize_text(&"y".repeat(1000), 10);
        assert_eq!(truncated.chars().count(), 10);
        assert_eq!(sanitize_text("\n\t\u{0000}", 100), "");
    }

    #[test]
    fn mcp_parse_initialize_result_validates_versions_and_capabilities() {
        let valid = json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": { "listChanged": true }, "logging": {} },
            "serverInfo": { "name": "test", "version": "1.2.3" }
        });
        let details = parse_initialize_result(&valid).expect("valid initialize result");
        assert_eq!(details.protocol_version, "2025-03-26");
        assert_eq!(details.server_info.name, "test");
        assert_eq!(details.server_info.version, "1.2.3");
        assert!(details.capabilities.tools);
        assert!(details.capabilities.tools_list_changed);

        let without_tools = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": { "name": "test", "version": "" }
        });
        let details = parse_initialize_result(&without_tools).expect("no tools capability");
        assert!(!details.capabilities.tools);
        assert!(!details.capabilities.tools_list_changed);

        let unsupported = json!({
            "protocolVersion": "1999-01-01",
            "capabilities": {},
            "serverInfo": { "name": "test", "version": "1" }
        });
        assert!(matches!(
            parse_initialize_result(&unsupported),
            Err(McpError::UnsupportedProtocolVersion { version }) if version == "1999-01-01"
        ));

        for bad in [
            json!({ "capabilities": {}, "serverInfo": { "name": "t", "version": "1" } }),
            json!({ "protocolVersion": "2025-06-18", "serverInfo": { "name": "t", "version": "1" } }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": true }, "serverInfo": { "name": "t", "version": "1" } }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": { "name": "", "version": "1" } }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": { "name": "t" } }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": "t" }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": { "listChanged": "yes" } }, "serverInfo": { "name": "t", "version": "1" } }),
        ] {
            assert!(
                matches!(
                    parse_initialize_result(&bad),
                    Err(McpError::Protocol { .. })
                ),
                "initialize result should be rejected: {bad}"
            );
        }
    }

    fn valid_tool(name: &str) -> Value {
        json!({
            "name": name,
            "description": "does things",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "title": "Tool" }
        })
    }

    #[test]
    fn mcp_parse_tools_page_accepts_controlled_fields_and_pagination() {
        let mut seen = HashSet::new();
        let result = json!({
            "tools": [
                valid_tool("alpha"),
                {
                    "name": "beta",
                    "description": "x".repeat(MAX_DESCRIPTION_CHARS + 100),
                    "inputSchema": { "type": "object" },
                    "annotations": { "readOnlyHint": "yes", "destructiveHint": true, "extra": 1 },
                    "unknownField": "ignored"
                }
            ],
            "nextCursor": "page-2"
        });
        let page = parse_tools_page(&result, &mut seen, 10).expect("valid page");
        assert_eq!(page.tools.len(), 2);
        assert_eq!(page.tools[0].name, "alpha");
        assert_eq!(page.tools[0].description, "does things");
        assert_eq!(page.tools[0].input_schema["type"], "object");
        assert!(page.tools[0].annotations.read_only_hint);
        assert_eq!(page.tools[0].annotations.title.as_deref(), Some("Tool"));
        assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
        // 描述被截断；注解里的非布尔值不会让协议失败，也不会被当成 true。
        assert_eq!(
            page.tools[1].description.chars().count(),
            MAX_DESCRIPTION_CHARS
        );
        assert!(!page.tools[1].annotations.read_only_hint);
        assert!(page.tools[1].annotations.destructive_hint);

        let no_cursor = json!({ "tools": [], "nextCursor": "" });
        let page = parse_tools_page(&no_cursor, &mut seen, 10).expect("empty page");
        assert!(page.tools.is_empty());
        assert!(page.next_cursor.is_none());
    }

    #[test]
    fn mcp_parse_tools_page_rejects_bad_tools_and_duplicates() {
        let bad_tools = [
            json!({ "inputSchema": { "type": "object" } }),
            json!({ "name": "", "inputSchema": { "type": "object" } }),
            json!({ "name": "bad name", "inputSchema": { "type": "object" } }),
            json!({ "name": "bad/name", "inputSchema": { "type": "object" } }),
            json!({ "name": "a".repeat(129), "inputSchema": { "type": "object" } }),
            json!({ "name": "alpha", "inputSchema": [] }),
            json!({ "name": "alpha", "inputSchema": "object" }),
            json!({ "name": "alpha" }),
            json!({ "name": "alpha", "inputSchema": { "type": "object" }, "description": 5 }),
            json!({ "name": "alpha", "inputSchema": { "type": "object" }, "annotations": [] }),
            json!("not an object"),
        ];
        for tool in bad_tools {
            let mut seen = HashSet::new();
            let result = json!({ "tools": [tool] });
            assert!(
                matches!(
                    parse_tools_page(&result, &mut seen, 10),
                    Err(McpError::Protocol { .. })
                ),
                "tool should be rejected: {tool}"
            );
        }

        for result in [
            json!({}),
            json!({ "tools": "alpha" }),
            json!({ "tools": [], "nextCursor": 5 }),
            json!({ "tools": [], "nextCursor": "c".repeat(MAX_CURSOR_CHARS + 1) }),
            json!({ "tools": [], "nextCursor": {} }),
        ] {
            let mut seen = HashSet::new();
            assert!(
                matches!(
                    parse_tools_page(&result, &mut seen, 10),
                    Err(McpError::Protocol { .. })
                ),
                "result should be rejected: {result}"
            );
        }

        // 跨页重复名称。
        let mut seen = HashSet::new();
        parse_tools_page(&json!({ "tools": [valid_tool("alpha")] }), &mut seen, 10)
            .expect("first page");
        assert!(matches!(
            parse_tools_page(&json!({ "tools": [valid_tool("alpha")] }), &mut seen, 10),
            Err(McpError::Protocol { .. })
        ));

        // 工具数量上限。
        let mut seen = HashSet::new();
        let too_many = json!({ "tools": [valid_tool("alpha"), valid_tool("beta")] });
        assert!(matches!(
            parse_tools_page(&too_many, &mut seen, 1),
            Err(McpError::TooManyTools { limit: 1 })
        ));
    }

    #[test]
    fn mcp_parse_call_result_handles_content_blocks_and_errors() {
        let result = json!({
            "content": [
                { "type": "text", "text": "hello" },
                { "type": "text", "text": "world" },
                { "type": "image", "data": "AAAA", "mimeType": "image/png" },
                { "type": "audio", "data": "BBBB" }
            ],
            "structuredContent": { "answer": 42 },
            "isError": false
        });
        let parsed = parse_call_result(&result).expect("valid call result");
        assert!(!parsed.is_error);
        assert_eq!(parsed.text(), "hello\nworld");
        assert_eq!(
            parsed.content[2],
            McpContent::Image {
                mime_type: Some("image/png".to_owned()),
                data: "AAAA".to_owned()
            }
        );
        assert_eq!(parsed.content[3], McpContent::Other);
        assert_eq!(parsed.structured_content, Some(json!({ "answer": 42 })));

        let parsed = parse_call_result(&json!({ "isError": true })).expect("minimal result");
        assert!(parsed.is_error);
        assert!(parsed.content.is_empty());
        assert!(parsed.structured_content.is_none());
        assert_eq!(parsed.text(), "");

        let bad_results = [
            json!({ "content": "text" }),
            json!({ "content": ["text"] }),
            json!({ "content": [{ "type": "text" }] }),
            json!({ "content": [{ "type": "image" }] }),
            json!({ "content": [{ "type": "image", "data": "A", "mimeType": 5 }] }),
            json!({ "content": [{}] }),
            json!({ "isError": "yes" }),
            json!({ "structuredContent": [] }),
            json!({ "content": vec![json!({"type": "text", "text": "x"}); MAX_CONTENT_ITEMS + 1] }),
        ];
        for bad in bad_results {
            assert!(
                matches!(parse_call_result(&bad), Err(McpError::Protocol { .. })),
                "call result should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn mcp_config_validation_rejects_relative_paths_and_zero_limits() {
        let relative = McpClientConfig::new("relative/program");
        assert!(matches!(relative.validate(), Err(McpError::Config { .. })));

        let valid = test_config();
        assert!(valid.validate().is_ok());

        for config in [
            valid.clone().with_request_timeout(Duration::ZERO),
            valid.clone().with_call_timeout(Duration::ZERO),
            valid.clone().with_shutdown_timeout(Duration::ZERO),
            valid.clone().with_max_frame_bytes(0),
            valid.clone().with_max_total_output_bytes(0),
            valid.clone().with_max_in_flight(0),
            valid.clone().with_max_tools_list_pages(0),
            valid.clone().with_max_tools(0),
        ] {
            assert!(matches!(config.validate(), Err(McpError::Config { .. })));
        }
    }

    #[cfg(windows)]
    #[test]
    fn mcp_config_rejects_windows_script_programs() {
        for program in [
            r"C:\temp\server.cmd",
            r"C:\temp\server.BAT",
            r"C:\temp\server.ps1",
            r"C:\temp\server.vbs",
        ] {
            let config = McpClientConfig::new(program);
            assert!(
                matches!(config.validate(), Err(McpError::Config { .. })),
                "{program} should be rejected"
            );
        }
        assert!(
            McpClientConfig::new(r"C:\temp\server.exe")
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn mcp_debug_output_redacts_env_values_and_arguments() {
        let config = test_config()
            .with_args(["--token", "argument-secret-value"])
            .with_env("CHIRON_API_KEY", "environment-secret-value");
        let debug = format!("{config:?}");
        assert!(!debug.contains("argument-secret-value"));
        assert!(!debug.contains("environment-secret-value"));
        assert!(debug.contains("CHIRON_API_KEY"));
        assert!(debug.contains("args_count: 2"));
    }

    #[test]
    fn mcp_tool_name_validation_and_display() {
        assert!(is_valid_tool_name("echo"));
        assert!(is_valid_tool_name("cua-driver_click"));
        assert!(is_valid_tool_name("A1_-"));
        assert!(!is_valid_tool_name(""));
        assert!(!is_valid_tool_name("a".repeat(129).as_str()));
        assert!(!is_valid_tool_name("has space"));
        assert!(!is_valid_tool_name("has/slash"));
        assert!(!is_valid_tool_name("中文"));

        assert_eq!(display_tool_name("bad name\u{0000}"), "badname");
        assert_eq!(display_tool_name(""), "<invalid>");
        assert!(display_tool_name(&"a".repeat(1000)).len() <= 128);
    }
}
