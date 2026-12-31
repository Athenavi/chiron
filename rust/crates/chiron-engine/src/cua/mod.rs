//! 本地 CUA 宿主（S4 最小垂直切片）。
//!
//! 这个模块把受控 MCP stdio 客户端封装成**可接线**的本地 CUA 宿主：路径/版本/哈希来自固定
//! 清单（生产用随包的 `resources/cua-driver/manifest.json`，其自身哈希编译进
//! [`driver::CUA_DRIVER_MANIFEST_SHA256`]；测试用假 MCP 进程 + 注入清单），进程只按固定
//! 参数 `mcp` 启动，之前先执行一次 `telemetry disable`（失败即拒绝启动）。
//!
//! # 组成
//!
//! - **驱动生命周期**：[`CuaHost`] 懒启动驱动进程；同一次 app 进程只关闭一次遥测；启动前校验
//!   嵌入清单的固定相对路径/版本（构造时）以及文件大小与 SHA-256（启动时），任一不符都返回
//!   结构化 `cua_unavailable.*` 错误且不启动。缺失文件、篡改、遥测关闭失败、握手失败都不
//!   会伪装成“工具不存在”。崩溃/超时/取消后不自动重放失败调用；后续**新的**调用会懒启动新
//!   会话。[`CuaHost::stop`] 是应急停止/退出：终止驱动并拒绝后续调用，直到上层显式
//!   [`CuaHost::resume`]（重新授权后）。
//! - **工具发现**：`tools/list` 分页结果只按当前 [`CuaPolicy`] 的 allowlist/denylist 过滤，
//!   以 `cua-driver_<localName>` 形式暴露给 [`CuaHost::list_capabilities`]；未发现、未在清单、
//!   被策略禁止的能力都明确拒绝。原始 MCP 工具不注册进 [`crate::ToolRegistry`]。
//! - **调用**：`tools/call` 前必须经过 [`ConsentGate`]（once/session/permanent、拒绝、撤销）；
//!   未授权不发送任何调用。调用使用 `McpClient::call_tool_cancellable`：超时/取消/崩溃会终止
//!   驱动会话并把结果标记为“可能已执行”；宿主 future 被丢弃（例如回合运行时取消）会通过
//!   内部 `CancelHandle` 传播取消并等待驱动任务收尾。
//! - **结果映射**：文本原样返回（按 [`CuaHostConfig::max_result_chars`] 截断并标记），图片块
//!   只保留占位摘要（不把 base64 塞给模型），`isError=true` 成为工具级错误；`structuredContent`
//!   以紧凑 JSON 追加。审计只记录参数哈希/长度与结果分类。
//! - **隔离**：[`IsolationPolicy`] 默认 `Unresolved`（fail-closed）。`credential=isolated` /
//!   `network=offline` 下**列表与调用都被拒绝**（不启动驱动、不暴露能力），分别返回
//!   `isolation_credential_denied` / `isolation_network_denied`；策略无法解析返回
//!   `isolation_policy_unavailable`。本模块不提供任何放宽该策略的开关或环境变量。
//!   [`IsolationPolicy::Standard`] **不表示任何隔离**：它只表示调用方没有要求凭据隔离/离线，
//!   真实驱动仍以当前用户身份运行、可读取屏幕与任意应用、也可能联网（例如启动时检查更新），
//!   因此需要隔离的请求必须使用另外两个变体并被拒绝；不要用 `Standard` 冒充“安全隔离”。
//! - **驱动包校验**：[`driver::DriverPackage::load_verified`] 按清单校验 `win32-x64/` 下所有
//!   运行时文件（存在、字节数、SHA-256），清单自身也按编译期固定值校验；任何缺失/不符都是
//!   `cua_unavailable.*`，不会启动驱动。[`CuaHostConfig::driver_root`] 允许上层显式注入驱动包
//!   目录（生产由桌面解析固定位置后注入，开发/测试可显式注入仓库目录）。
//! - **模型入口**：[`UseCapabilityTool`] 是唯一可注册到 [`crate::ToolRegistry`] 的稳定工具
//!   （`use_capability`，固定 schema `{capability?: string, arguments?: object}`，无 required、
//!   无动态字段）。无参列出当前作用域可见能力；带参调用会先经过设备本地 `ConsentGate`。内置
//!   工具不能经该入口调用。
//!
//! # 显式缺口（本切片不做，依赖缺失时用结构化错误）
//!
//! - 空闲回收定时器、崩溃后的退避重启限速（进程树清理已由 `mcp` 模块的 Windows Job Object 承担）；
//! - 真实 `cua-driver 0.73.7` 清单的构建期生成（本模块消费已生成的清单并在运行时固定其哈希）；
//! - DPAPI/文件持久化（本 crate 只提供可注入的 [`ConsentStore`]，默认内存实现）；
//! - 前景 GPUI 同意弹窗（本 crate 只提供 [`ConsentPrompt`] 抽象与默认拒绝实现；桌面端当前用
//!   原生 Windows 确认框，且只提供“允许一次/拒绝”）；
//! - `notifications/tools/list_changed` 的缓存刷新（客户端当前忽略该通知）；
//! - `tools/list` 上的 `startup_timeout` 独立配置（复用 `request_timeout`）。
//!
//! # 示例
//!
//! ```no_run
//! use std::sync::Arc;
//! use std::time::Duration;
//! use chiron_engine::cua::{
//!     CallScope, ConsentGate, CuaHost, CuaHostConfig, CuaPolicy, DenyAllPrompt,
//!     DriverManifest, IsolationPolicy, MemoryAudit, MemoryConsentStore,
//! };
//!
//! # async fn demo(install_root: std::path::PathBuf, manifest: DriverManifest) -> Result<(), Box<dyn std::error::Error>> {
//! let policy = CuaPolicy::allowing(["cua-driver_click"]);
//! let gate = ConsentGate::new(
//!     Arc::new(MemoryConsentStore::new()),
//!     policy,
//!     Arc::new(MemoryAudit::new()),
//! )?;
//! let config = CuaHostConfig::new(install_root)
//!     .with_enabled(true)
//!     .with_isolation(IsolationPolicy::Standard)
//!     .with_manifest(manifest)
//!     .with_call_timeout(Duration::from_secs(55));
//! let host = CuaHost::new(config, Arc::new(gate), Arc::new(MemoryAudit::new()))?;
//! let scope = CallScope::local("device-1", "session-1", "project-1");
//! let cancel = chiron_engine::CancelHandle::new();
//! // 桌面应传入前景 GPUI ConsentPrompt；未接 UI 时用 DenyAllPrompt，永不静默放行。
//! let _ = host
//!     .call_capability("cua-driver_click", serde_json::Map::new(), &scope, &DenyAllPrompt, &cancel)
//!     .await;
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::client::CancelHandle;
use crate::mcp::{McpCallResult, McpClient, McpClientConfig, McpContent, McpError, McpTool};
use crate::tool::{Tool, ToolDefinition, ToolError, ToolFuture};

pub mod audit;
pub mod consent;
pub mod driver;
pub mod preview;
mod sha256;

pub use audit::{AuditEvent, AuditSink, CallOutcome, MemoryAudit, NoopAudit};
pub use consent::{
    Authorization, ConsentDecision, ConsentFuture, ConsentGate, ConsentPrompt,
    ConsentPromptRequest, ConsentScope, ConsentStore, ConsentStoreError, ConsentSubject, CuaPolicy,
    DenyAllPrompt, DenyRecord, GrantRecord, MemoryConsentStore,
};
pub use driver::{
    CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS, CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS,
    CUA_DRIVER_0_73_7_TOOLS, CUA_DRIVER_MANIFEST_BYTES, CUA_DRIVER_MANIFEST_SHA256,
    CUA_DRIVER_PACKAGE_RELATIVE_DIR, DriverPackage, DriverPackageFile, DriverPackageManifest,
    DriverPackageTrust, default_driver_policy, is_builtin_high_risk,
};
pub use preview::{
    CONSENT_PREVIEW_MAX_CHARS, CONSENT_PREVIEW_MAX_FIELDS, CONSENT_PREVIEW_VALUE_CHARS,
    ConsentPreview, HIGH_RISK_WARNING, SENSITIVE_INPUT_WARNING, build_consent_preview,
    is_read_only_tool,
};
pub use sha256::sha256_hex;

/// 固定的 cua-driver 版本（设计 §4.1）。嵌入清单的 `version` 必须等于它。
pub const CUA_DRIVER_VERSION: &str = "0.73.7";
/// 随包驱动的固定相对路径（只能解析到安装目录内的这个位置，不接受环境变量/服务端覆盖）。
pub const CUA_DRIVER_RELATIVE_PATH: &str = "resources/cua-driver/win32-x64/cua-driver.exe";
/// 启动 MCP 服务端时传给驱动的固定参数。
pub const CUA_MCP_ARGS: [&str; 1] = ["mcp"];
/// 首次启动驱动前执行的遥测关闭参数。
pub const CUA_TELEMETRY_DISABLE_ARGS: [&str; 2] = ["telemetry", "disable"];
/// 能力名前缀；`localName` 已带前缀时不重复添加。
pub const CUA_CAPABILITY_PREFIX: &str = "cua-driver_";
/// `use_capability` 工具名（模型可见的唯一稳定入口）。
pub const USE_CAPABILITY_TOOL_NAME: &str = "use_capability";

/// 模型可见结果的默认字符上限（按 Unicode 标量计）。
pub const DEFAULT_MAX_RESULT_CHARS: usize = 16 * 1024;
/// 模型可见结果的硬上限；`CuaHostConfig::max_result_chars` 超过时会被收紧到该值。
pub const MAX_RESULT_CHARS: usize = 1024 * 1024;
/// `initialize` / `tools/list` 的单次超时硬上限（设计 §4.7：30s）。
pub const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// `tools/call` 的单次超时硬上限（设计 §4.7：55s）。
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(55);
/// `telemetry disable` 的硬上限。
pub const MAX_TELEMETRY_TIMEOUT: Duration = Duration::from_secs(30);
/// 优雅关闭的硬上限。
pub const MAX_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const DRIVER_ENV_WHITELIST: &[&str] = &[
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

#[cfg(not(windows))]
const DRIVER_ENV_WHITELIST: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL"];

/// CUA 层的稳定错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CuaErrorCode {
    /// 本地总开关 `enabled=false`（默认）。
    Disabled,
    /// 配置/清单格式不合法（构造时 fail-closed）。
    InvalidConfiguration,
    /// `credential=isolated`：整批拒绝（含列表）。
    IsolationCredentialDenied,
    /// `network=offline`：整批拒绝（含列表）。
    IsolationNetworkDenied,
    /// 隔离策略缺失/无法解析：fail-closed。
    IsolationPolicyUnavailable,
    /// 驱动文件缺失/不可读。
    DriverMissing,
    /// 嵌入清单的驱动路径不是内置固定位置。
    DriverPathInvalid,
    /// 嵌入清单的驱动版本与本构建固定的 0.73.7 不符。
    DriverVersionMismatch,
    /// 驱动包清单格式/字段不合法，或平台不是 `win32-x64`。
    DriverManifestInvalid,
    /// 驱动文件大小/SHA-256 与嵌入清单不符。
    DriverIntegrityMismatch,
    /// 驱动进程无法启动。
    DriverSpawnFailed,
    /// 驱动在握手/发现阶段退出。
    DriverExited,
    /// `telemetry disable` 失败或超时（不启动 MCP）。
    TelemetryDisableFailed,
    /// 被用户应急停止，`resume()` 之前拒绝调用。
    Stopped,
    /// 永久授权持久化失败（fail-closed）。
    ConsentStoreFailed,
    /// 需要用户同意。
    ConsentRequired,
    /// 用户/会话规则拒绝。
    ConsentDenied,
    /// 等待同意超时（按拒绝处理）。
    ConsentTimeout,
    /// 等待同意期间被取消。
    ConsentCancelled,
    /// 用户选择的 scope 不被允许（策略/本地开关/高风险限制）。
    ScopeNotAllowed,
    /// 能力不在当前策略 allowlist 内或被 denylist 禁止。
    CapabilityDenied,
    /// 能力名不是 `cua-driver_*`（内置工具不经此代理）。
    NotACapability,
    /// MCP 上不存在该能力。
    UnknownCapability,
    /// MCP 请求参数不是对象/不合法。
    InvalidArguments,
    /// 工具级失败（`isError=true` 或 JSON-RPC 错误）。
    ToolError,
    /// 调用超时，动作可能已经发生。
    CallTimeout,
    /// 调用被取消，动作可能已经发生。
    CallCancelled,
    /// 同会话其它请求终止导致调用中止，动作可能已经发生。
    CallAborted,
    /// 驱动进程崩溃，动作可能已经发生。
    DriverCrashed,
    /// 协议/传输/帧错误。
    ProtocolError,
    /// 驱动不可用（未运行/启动前停止等）。
    Unavailable,
}

impl CuaErrorCode {
    /// 稳定的机器可读错误码（可直接给 UI/审计/模型错误前缀）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "cua.disabled",
            Self::InvalidConfiguration => "cua.invalid_configuration",
            Self::IsolationCredentialDenied => "isolation_credential_denied",
            Self::IsolationNetworkDenied => "isolation_network_denied",
            Self::IsolationPolicyUnavailable => "isolation_policy_unavailable",
            Self::DriverMissing => "cua_unavailable.driver_missing",
            Self::DriverPathInvalid => "cua_unavailable.driver_path_invalid",
            Self::DriverVersionMismatch => "cua_unavailable.driver_version_mismatch",
            Self::DriverManifestInvalid => "cua_unavailable.driver_manifest_invalid",
            Self::DriverIntegrityMismatch => "cua_unavailable.driver_integrity_mismatch",
            Self::DriverSpawnFailed => "cua_unavailable.spawn_failed",
            Self::DriverExited => "cua_unavailable.driver_exited",
            Self::TelemetryDisableFailed => "cua.telemetry_disable_failed",
            Self::Stopped => "cua.stopped",
            Self::ConsentStoreFailed => "cua.consent_store_failed",
            Self::ConsentRequired => "cua.consent_required",
            Self::ConsentDenied => "cua.consent_denied",
            Self::ConsentTimeout => "cua.consent_timeout",
            Self::ConsentCancelled => "cua.consent_cancelled",
            Self::ScopeNotAllowed => "cua.scope_not_allowed",
            Self::CapabilityDenied => "cua.capability_denied",
            Self::NotACapability => "cua.not_a_capability",
            Self::UnknownCapability => "cua.unknown_capability",
            Self::InvalidArguments => "cua.invalid_arguments",
            Self::ToolError => "cua.tool_error",
            Self::CallTimeout => "cua.call_timeout",
            Self::CallCancelled => "cua.call_cancelled",
            Self::CallAborted => "cua.call_aborted",
            Self::DriverCrashed => "cua.driver_crashed",
            Self::ProtocolError => "cua.protocol_error",
            Self::Unavailable => "cua_unavailable",
        }
    }
}

impl fmt::Display for CuaErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 结构化 CUA 错误。`Display` 形式固定为 `"{code}: {message}"`，适合作为工具错误回灌模型
/// （`message` 已脱敏、不含绝对路径/原始参数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaError {
    code: CuaErrorCode,
    message: String,
    result_may_be_unknown: bool,
}

impl CuaError {
    fn new(code: CuaErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            result_may_be_unknown: false,
        }
    }

    fn uncertain(code: CuaErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            result_may_be_unknown: true,
        }
    }

    /// 稳定错误码。
    pub fn code(&self) -> CuaErrorCode {
        self.code
    }

    /// 稳定错误码字符串。
    pub fn code_str(&self) -> &'static str {
        self.code.as_str()
    }

    /// 脱敏后的可读消息。
    pub fn message(&self) -> &str {
        &self.message
    }

    /// 是否“结果未知”：动作可能已经发生（超时/取消/崩溃/协议错误），不能自动重试或重放。
    pub fn result_may_be_unknown(&self) -> bool {
        self.result_may_be_unknown
    }

    pub(crate) fn invalid_configuration(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::InvalidConfiguration, message)
    }

    pub(crate) fn disabled() -> Self {
        Self::new(
            CuaErrorCode::Disabled,
            "CUA is disabled locally (cua.enabled=false)",
        )
    }

    pub(crate) fn isolation_denied(code: CuaErrorCode) -> Self {
        let message = match code {
            CuaErrorCode::IsolationCredentialDenied => {
                "all CUA capabilities are denied while credential isolation is active"
            }
            CuaErrorCode::IsolationNetworkDenied => {
                "all CUA capabilities are denied while network isolation (offline) is active"
            }
            _ => "the isolation policy could not be resolved; CUA fails closed",
        };
        Self::new(code, message)
    }

    pub(crate) fn driver_missing() -> Self {
        Self::new(
            CuaErrorCode::DriverMissing,
            "the bundled CUA driver is missing or not readable; reinstall or repair Chiron",
        )
    }

    pub(crate) fn driver_path_invalid() -> Self {
        Self::new(
            CuaErrorCode::DriverPathInvalid,
            "the embedded CUA driver manifest does not point at the bundled driver location",
        )
    }

    pub(crate) fn driver_version_mismatch() -> Self {
        Self::new(
            CuaErrorCode::DriverVersionMismatch,
            "the embedded CUA driver manifest version does not match this build",
        )
    }

    pub(crate) fn driver_integrity_mismatch() -> Self {
        Self::new(
            CuaErrorCode::DriverIntegrityMismatch,
            "the CUA driver file does not match the embedded size/SHA-256 manifest",
        )
    }

    pub(crate) fn driver_spawn_failed() -> Self {
        Self::new(
            CuaErrorCode::DriverSpawnFailed,
            "the CUA driver process could not be started",
        )
    }

    pub(crate) fn driver_exited(status: impl Into<String>) -> Self {
        Self::new(
            CuaErrorCode::DriverExited,
            format!(
                "the CUA driver exited before completing startup ({})",
                status.into()
            ),
        )
    }

    pub(crate) fn telemetry_disable_failed() -> Self {
        Self::new(
            CuaErrorCode::TelemetryDisableFailed,
            "cua-driver `telemetry disable` failed or timed out; the MCP server was not started",
        )
    }

    pub(crate) fn stopped() -> Self {
        Self::new(
            CuaErrorCode::Stopped,
            "CUA was stopped by the user; resume it and grant consent again before calling",
        )
    }

    pub(crate) fn consent_store_failed(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::ConsentStoreFailed, message)
    }

    pub(crate) fn consent_required(capability: &str) -> Self {
        Self::new(
            CuaErrorCode::ConsentRequired,
            format!(
                "user consent is required for capability `{}`",
                display_name(capability)
            ),
        )
    }

    pub(crate) fn consent_denied(message: &str) -> Self {
        Self::new(CuaErrorCode::ConsentDenied, message)
    }

    pub(crate) fn consent_timeout(timeout: Duration) -> Self {
        Self::new(
            CuaErrorCode::ConsentTimeout,
            format!(
                "user consent was not granted within {} ms; treated as denied",
                duration_millis(timeout)
            ),
        )
    }

    pub(crate) fn consent_cancelled() -> Self {
        Self::new(
            CuaErrorCode::ConsentCancelled,
            "the consent request was cancelled",
        )
    }

    pub(crate) fn scope_not_allowed(scope: ConsentScope, capability: &str) -> Self {
        Self::new(
            CuaErrorCode::ScopeNotAllowed,
            format!(
                "consent scope `{scope}` is not allowed for capability `{}`",
                display_name(capability)
            ),
        )
    }

    pub(crate) fn capability_denied(capability: &str) -> Self {
        Self::new(
            CuaErrorCode::CapabilityDenied,
            format!(
                "capability `{}` is not allowed by the current CUA policy",
                display_name(capability)
            ),
        )
    }

    pub(crate) fn not_a_capability(capability: &str) -> Self {
        Self::new(
            CuaErrorCode::NotACapability,
            format!(
                "`{}` is not a CUA capability; built-in tools are not available through use_capability",
                display_name(capability)
            ),
        )
    }

    pub(crate) fn unknown_capability(capability: &str) -> Self {
        Self::new(
            CuaErrorCode::UnknownCapability,
            format!(
                "capability `{}` is not provided by the CUA driver",
                display_name(capability)
            ),
        )
    }

    pub(crate) fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::InvalidArguments, message)
    }

    pub(crate) fn tool_error(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::ToolError, message)
    }

    pub(crate) fn call_timeout(millis: u64) -> Self {
        Self::uncertain(
            CuaErrorCode::CallTimeout,
            format!(
                "CUA call timed out after {millis} ms; the action may already have been performed"
            ),
        )
    }

    pub(crate) fn call_cancelled() -> Self {
        Self::uncertain(
            CuaErrorCode::CallCancelled,
            "CUA call was cancelled; the action may already have been performed",
        )
    }

    pub(crate) fn call_aborted() -> Self {
        Self::uncertain(
            CuaErrorCode::CallAborted,
            "CUA call was aborted because the driver session stopped; the action may already have been performed",
        )
    }

    pub(crate) fn driver_crashed(status: impl Into<String>) -> Self {
        Self::uncertain(
            CuaErrorCode::DriverCrashed,
            format!(
                "the CUA driver exited unexpectedly ({}); the action may or may not have been performed",
                status.into()
            ),
        )
    }

    pub(crate) fn protocol_error(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::ProtocolError, message)
    }

    pub(crate) fn protocol_error_uncertain(message: impl Into<String>) -> Self {
        Self::uncertain(CuaErrorCode::ProtocolError, message)
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(CuaErrorCode::Unavailable, message)
    }
}

impl fmt::Display for CuaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for CuaError {}

/// 隔离策略（设计 §4.6）。默认 [`IsolationPolicy::Unresolved`]：策略缺失/解析失败一律拒绝 CUA。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationPolicy {
    /// 尚未解析/解析失败：整批拒绝（fail-closed）。
    #[default]
    Unresolved,
    /// 标准策略：**没有**凭据隔离或离线保证，只表示调用方没有要求这些隔离。
    ///
    /// 允许 CUA（仍受本地开关、同意与工具策略约束）。真实 `cua-driver` 以当前用户身份运行，
    /// 可读取屏幕/任意应用（包括凭据管理器）并可能联网；需要凭据隔离/离线时必须使用
    /// [`IsolationPolicy::CredentialIsolated`] / [`IsolationPolicy::NetworkOffline`]，两者都会被
    /// 整批拒绝。不要把本变体当作“安全隔离”。
    Standard,
    /// `credential=isolated`：整批拒绝（含只读/截图/列表）。
    CredentialIsolated,
    /// `network=offline`：整批拒绝（CUA 无法证明不外呼）。
    NetworkOffline,
}

impl IsolationPolicy {
    /// 应返回的错误码；`None` 表示允许。
    pub const fn denial_code(self) -> Option<CuaErrorCode> {
        match self {
            Self::Standard => None,
            Self::CredentialIsolated => Some(CuaErrorCode::IsolationCredentialDenied),
            Self::NetworkOffline => Some(CuaErrorCode::IsolationNetworkDenied),
            Self::Unresolved => Some(CuaErrorCode::IsolationPolicyUnavailable),
        }
    }
}

/// 构建期嵌入的 `cua-driver` 清单（版本、固定相对路径、文件大小与 SHA-256）。
///
/// 生产由构建脚本从固定 release 生成；测试/开发用构建期注入。**不**从环境变量、配置文件
/// 或服务端读取路径/版本/哈希。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverManifest {
    /// 期望版本；必须等于 [`CUA_DRIVER_VERSION`]。
    pub version: String,
    /// 相对安装根目录的固定路径；必须等于 [`CUA_DRIVER_RELATIVE_PATH`]。
    pub relative_path: String,
    /// 64 位十六进制 SHA-256。
    pub sha256: String,
    /// 文件字节数。
    pub size: u64,
}

impl DriverManifest {
    /// 用文件大小与 SHA-256 构造固定版本/固定路径的清单（测试与构建期生成使用）。
    pub fn pinned(sha256: impl Into<String>, size: u64) -> Self {
        Self {
            version: CUA_DRIVER_VERSION.to_owned(),
            relative_path: CUA_DRIVER_RELATIVE_PATH.to_owned(),
            sha256: sha256.into(),
            size,
        }
    }
}

/// CUA 宿主配置。默认 `enabled=false`、隔离策略 `Unresolved`（fail-closed）。
#[derive(Debug, Clone)]
pub struct CuaHostConfig {
    /// 本地总开关（默认 false；与服务器下发的 enabled 取 AND 由上层完成）。
    pub enabled: bool,
    /// 安装根目录（绝对路径）；驱动只从 `install_root/CUA_DRIVER_RELATIVE_PATH` 解析。
    pub install_root: PathBuf,
    /// 显式注入的驱动包根目录（包含 `manifest.json` 与 `win32-x64/cua-driver.exe`，绝对路径）。
    ///
    /// `None` 时按安装目录固定相对路径 `<install_root>/resources/cua-driver/win32-x64/cua-driver.exe`
    /// 解析。生产由桌面端在按优先级解析并校验驱动包后注入；`Some` 仅用于显式注入
    /// （生产解析结果或开发/测试的显式目录），不能来自服务器或普通环境变量覆盖。
    pub driver_root: Option<PathBuf>,
    /// 嵌入的驱动清单；`enabled=true` 时必须有，否则构造失败。
    pub manifest: Option<DriverManifest>,
    /// 隔离策略；默认 `Unresolved`（拒绝）。
    pub isolation: IsolationPolicy,
    /// `initialize` / `tools/list` 超时（默认 30s，硬上限 30s）。
    pub request_timeout: Duration,
    /// `tools/call` 超时（默认 55s，硬上限 55s）。
    pub call_timeout: Duration,
    /// `telemetry disable` 超时（默认 5s，硬上限 30s）。
    pub telemetry_timeout: Duration,
    /// 关闭驱动时等待其自行退出的时间（默认 2s，硬上限 10s）。
    pub shutdown_timeout: Duration,
    /// 模型可见结果字符上限（默认 16 KiB，硬上限 1 MiB）。
    pub max_result_chars: usize,
    /// MCP stdout 单帧上限。
    pub max_frame_bytes: usize,
    /// 每个驱动进程 stdout 累计输出上限。
    pub max_total_output_bytes: usize,
    /// `tools/list` 最大页数。
    pub max_tools_list_pages: usize,
    /// `tools/list` 最大工具数。
    pub max_tools: usize,
}

impl CuaHostConfig {
    /// 用安装根目录和默认值（未启用、隔离未解析）创建配置。
    pub fn new(install_root: impl Into<PathBuf>) -> Self {
        Self {
            enabled: false,
            install_root: install_root.into(),
            driver_root: None,
            manifest: None,
            isolation: IsolationPolicy::Unresolved,
            request_timeout: crate::mcp::DEFAULT_REQUEST_TIMEOUT,
            call_timeout: crate::mcp::DEFAULT_CALL_TIMEOUT,
            telemetry_timeout: Duration::from_secs(5),
            shutdown_timeout: crate::mcp::DEFAULT_SHUTDOWN_TIMEOUT,
            max_result_chars: DEFAULT_MAX_RESULT_CHARS,
            max_frame_bytes: crate::mcp::DEFAULT_MAX_FRAME_BYTES,
            max_total_output_bytes: crate::mcp::DEFAULT_MAX_TOTAL_OUTPUT_BYTES,
            max_tools_list_pages: crate::mcp::DEFAULT_MAX_TOOLS_LIST_PAGES,
            max_tools: crate::mcp::DEFAULT_MAX_TOOLS,
        }
    }

    /// 设置本地总开关。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// 设置安装根目录。
    pub fn with_install_root(mut self, install_root: impl Into<PathBuf>) -> Self {
        self.install_root = install_root.into();
        self
    }

    /// 显式设置驱动包根目录（包含 `manifest.json` 与 `win32-x64/`）。
    pub fn with_driver_root(mut self, driver_root: impl Into<PathBuf>) -> Self {
        self.driver_root = Some(driver_root.into());
        self
    }

    /// 设置嵌入清单。
    pub fn with_manifest(mut self, manifest: DriverManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    /// 设置隔离策略。
    pub fn with_isolation(mut self, isolation: IsolationPolicy) -> Self {
        self.isolation = isolation;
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

    /// 设置 `telemetry disable` 超时。
    pub fn with_telemetry_timeout(mut self, timeout: Duration) -> Self {
        self.telemetry_timeout = timeout;
        self
    }

    /// 设置关闭等待时间。
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// 设置模型可见结果字符上限。
    pub fn with_max_result_chars(mut self, max_result_chars: usize) -> Self {
        self.max_result_chars = max_result_chars;
        self
    }

    /// 设置 MCP stdout 单帧上限。
    pub fn with_max_frame_bytes(mut self, limit: usize) -> Self {
        self.max_frame_bytes = limit;
        self
    }

    /// 设置每个驱动进程 stdout 累计输出上限。
    pub fn with_max_total_output_bytes(mut self, limit: usize) -> Self {
        self.max_total_output_bytes = limit;
        self
    }

    /// 设置 `tools/list` 最大页数。
    pub fn with_max_tools_list_pages(mut self, limit: usize) -> Self {
        self.max_tools_list_pages = limit;
        self
    }

    /// 设置 `tools/list` 最大工具数。
    pub fn with_max_tools(mut self, limit: usize) -> Self {
        self.max_tools = limit;
        self
    }
}

/// 调用方提供的绑定范围（server/tenant/user/device/session/project），不含能力名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallScope {
    /// 服务器 base URL；本地模式用 `local://chiron`。
    pub server: String,
    /// 租户 id。
    pub tenant: String,
    /// 用户 id。
    pub user: String,
    /// 设备 id。
    pub device_id: String,
    /// 会话 id。
    pub session_id: String,
    /// 项目 id。
    pub project_id: String,
}

impl CallScope {
    /// 本地模式的绑定范围：`server=local://chiron`、`tenant=user=local`。
    pub fn local(
        device_id: impl Into<String>,
        session_id: impl Into<String>,
        project_id: impl Into<String>,
    ) -> Self {
        Self {
            server: "local://chiron".to_owned(),
            tenant: "local".to_owned(),
            user: "local".to_owned(),
            device_id: device_id.into(),
            session_id: session_id.into(),
            project_id: project_id.into(),
        }
    }

    fn validate(&self) -> Result<(), CuaError> {
        for (name, value) in [
            ("server", &self.server),
            ("tenant", &self.tenant),
            ("user", &self.user),
            ("device_id", &self.device_id),
            ("session_id", &self.session_id),
            ("project_id", &self.project_id),
        ] {
            if value.trim().is_empty() {
                return Err(CuaError::invalid_arguments(format!(
                    "scope field `{name}` must not be empty"
                )));
            }
            if value.chars().count() > 1024 {
                return Err(CuaError::invalid_arguments(format!(
                    "scope field `{name}` must be at most 1024 characters"
                )));
            }
        }
        Ok(())
    }

    /// 构造同意绑定主体。`capability` 必须是 `cua-driver_<localName>` 形式。
    pub fn subject(&self, capability: &str) -> ConsentSubject {
        ConsentSubject {
            server: self.server.clone(),
            tenant: self.tenant.clone(),
            user: self.user.clone(),
            device_id: self.device_id.clone(),
            session_id: self.session_id.clone(),
            project_id: self.project_id.clone(),
            capability: capability.to_owned(),
        }
    }
}

/// 发现到的能力描述（`use_capability` 列表与上层 UI 用）。
#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityDescriptor {
    /// 能力名 `cua-driver_<localName>`。
    pub name: String,
    /// 驱动本地工具名。
    pub local_name: String,
    /// 受控描述（最多 4096 字符）。
    pub description: String,
    /// 受控 inputSchema 对象。
    pub input_schema: Value,
    /// 是否被策略列为高风险（只允许 `once`）。
    pub high_risk: bool,
}

impl CapabilityDescriptor {
    /// 紧凑的一行摘要：能力名、首行描述、参数类型与必填标记（`name:type!` 表示必填）。
    pub fn summary(&self) -> String {
        let description = compact_description(&self.description, 200);
        let schema = summarize_schema(&self.input_schema);
        if description.is_empty() && schema.is_empty() {
            self.name.clone()
        } else if schema.is_empty() {
            format!("{} — {}", self.name, description)
        } else {
            format!("{} — {} (args: {})", self.name, description, schema)
        }
    }
}

/// `use_capability` 的解析输入。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UseCapabilityInput {
    /// 无参时列出能力；带参时调用该能力。
    pub capability: Option<String>,
    /// 调用参数对象；列出时忽略/不允许单独出现。
    pub arguments: Option<Map<String, Value>>,
}

/// `use_capability` 的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum UseCapabilityOutcome {
    /// 当前作用域可见的能力列表。
    Capabilities(Vec<CapabilityDescriptor>),
    /// 一次能力调用的结果。
    Called(CapabilityCallResult),
}

/// 一次能力调用的已映射结果。
#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityCallResult {
    /// 能力名。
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

impl CapabilityCallResult {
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

/// 模型可见的唯一稳定代理工具：`use_capability`。
///
/// schema 固定为 `{capability?: string, arguments?: object}`（无 `required`、无动态字段）；
/// 不把任何原始 CUA 工具批量注册进注册表。每次 `execute` 都会经过宿主内部的
/// `ConsentGate`（没有 UI 时用 [`DenyAllPrompt`]，不会静默放行）。
///
/// 建议以 `requires_approval = false` 注册：设备本地 `ConsentGate` 是 CUA 的唯一审批通道
/// （服务端审批事件只作展示/审计，不重复弹窗）；若上层仍传 `true`，运行时会额外先走
/// [`crate::ApprovalGate`]，本工具内部的设备同意检查依然照常执行。
pub struct UseCapabilityTool {
    host: CuaHost,
    scope: CallScope,
    prompt: Arc<dyn ConsentPrompt>,
}

impl UseCapabilityTool {
    /// 工具名（与 [`USE_CAPABILITY_TOOL_NAME`] 相同）。
    pub const NAME: &'static str = USE_CAPABILITY_TOOL_NAME;

    /// 用宿主、当前会话绑定范围与前景同意 UI 构造适配器。
    pub fn new(host: CuaHost, scope: CallScope, prompt: Arc<dyn ConsentPrompt>) -> Self {
        Self {
            host,
            scope,
            prompt,
        }
    }
}

impl Tool for UseCapabilityTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: Self::NAME.to_owned(),
            description: "Use a local device capability. Call with no arguments to list the CUA capabilities available to this session. Call with `capability` (and optional `arguments`) to request user consent on this device and execute it. Built-in tools are not available through this proxy.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "capability": {
                        "type": "string",
                        "description": "Capability name from the listing returned by this tool."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments object for the capability."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let input = parse_use_capability_input(&arguments);
        Box::pin(async move {
            let input = input?;
            let cancel = CancelHandle::new();
            match self
                .host
                .use_capability(input, &self.scope, self.prompt.as_ref(), &cancel)
                .await
            {
                Ok(UseCapabilityOutcome::Capabilities(capabilities)) => {
                    Ok(render_capability_list(&capabilities))
                }
                Ok(UseCapabilityOutcome::Called(result)) => {
                    if result.is_error {
                        let detail = if result.text.is_empty() {
                            "the CUA tool reported an error".to_owned()
                        } else {
                            result.text
                        };
                        Err(ToolError::new(format!("cua.tool_error: {detail}")))
                    } else {
                        Ok(result.text)
                    }
                }
                Err(error) => Err(ToolError::new(error.to_string())),
            }
        })
    }
}

/// 解析 `use_capability` 的固定输入（拒绝未知字段与非对象参数）。
fn parse_use_capability_input(
    arguments: &Map<String, Value>,
) -> Result<UseCapabilityInput, ToolError> {
    for key in arguments.keys() {
        if key != "capability" && key != "arguments" {
            return Err(ToolError::new(format!(
                "cua.invalid_arguments: unknown field `{}`",
                display_name(key)
            )));
        }
    }
    let capability = match arguments.get("capability") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
        Some(Value::String(_)) => {
            return Err(ToolError::new(
                "cua.invalid_arguments: capability must not be empty",
            ));
        }
        Some(_) => {
            return Err(ToolError::new(
                "cua.invalid_arguments: capability must be a string",
            ));
        }
    };
    let capability_arguments = match arguments.get("arguments") {
        None | Some(Value::Null) => None,
        Some(Value::Object(object)) => Some(object.clone()),
        Some(_) => {
            return Err(ToolError::new(
                "cua.invalid_arguments: arguments must be an object",
            ));
        }
    };
    if capability.is_none() && capability_arguments.is_some() {
        return Err(ToolError::new(
            "cua.invalid_arguments: arguments requires capability",
        ));
    }
    Ok(UseCapabilityInput {
        capability,
        arguments: capability_arguments,
    })
}

fn render_capability_list(capabilities: &[CapabilityDescriptor]) -> String {
    if capabilities.is_empty() {
        "(no CUA capabilities are available)".to_owned()
    } else {
        capabilities
            .iter()
            .map(CapabilityDescriptor::summary)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

struct SessionSlot {
    client: McpClient,
    generation: u64,
}

struct HostState {
    session: Option<SessionSlot>,
    discovered: Vec<McpTool>,
    next_generation: u64,
    telemetry_done: bool,
    stopped: bool,
}

struct HostInner {
    config: CuaHostConfig,
    consent: Arc<ConsentGate>,
    audit: Arc<dyn AuditSink>,
    /// 串行化“能力调用”（同一设备一次只应有一个 CUA 动作）。
    call_lock: Mutex<()>,
    state: Mutex<HostState>,
    next_call_id: AtomicU64,
}

impl HostInner {
    fn precheck(&self) -> Result<(), CuaError> {
        if !self.config.enabled {
            return Err(CuaError::disabled());
        }
        if let Some(code) = self.config.isolation.denial_code() {
            return Err(CuaError::isolation_denied(code));
        }
        Ok(())
    }

    fn driver_path(&self) -> PathBuf {
        match &self.config.driver_root {
            Some(root) => root.join(driver::CUA_DRIVER_EXE_RELATIVE_PATH),
            None => self.config.install_root.join(CUA_DRIVER_RELATIVE_PATH),
        }
    }

    fn verify_driver_file(&self) -> Result<PathBuf, CuaError> {
        let manifest = self
            .config
            .manifest
            .as_ref()
            .ok_or_else(CuaError::driver_missing)?;
        let path = self.driver_path();
        let metadata = std::fs::metadata(&path).map_err(|_| CuaError::driver_missing())?;
        if !metadata.is_file() {
            return Err(CuaError::driver_missing());
        }
        if metadata.len() != manifest.size {
            return Err(CuaError::driver_integrity_mismatch());
        }
        let bytes = std::fs::read(&path).map_err(|_| CuaError::driver_missing())?;
        if bytes.len() as u64 != manifest.size
            || !sha256_hex(&bytes).eq_ignore_ascii_case(&manifest.sha256)
        {
            return Err(CuaError::driver_integrity_mismatch());
        }
        Ok(path)
    }

    fn mcp_config(&self, driver: PathBuf) -> McpClientConfig {
        McpClientConfig::new(driver)
            .with_args(CUA_MCP_ARGS.iter().copied())
            .with_request_timeout(self.config.request_timeout)
            .with_call_timeout(self.config.call_timeout)
            .with_shutdown_timeout(self.config.shutdown_timeout)
            .with_max_frame_bytes(self.config.max_frame_bytes)
            .with_max_total_output_bytes(self.config.max_total_output_bytes)
            .with_max_tools_list_pages(self.config.max_tools_list_pages)
            .with_max_tools(self.config.max_tools)
    }

    /// 首次启动驱动前关闭遥测：无 shell、最小环境、超时强杀，失败即拒绝启动 MCP。
    async fn run_telemetry_disable(&self, driver: &Path) -> Result<(), CuaError> {
        let mut command = Command::new(driver);
        command
            .args(CUA_TELEMETRY_DISABLE_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .env_clear();
        for key in DRIVER_ENV_WHITELIST {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command
            .spawn()
            .map_err(|_| CuaError::driver_spawn_failed())?;
        match tokio::time::timeout(self.config.telemetry_timeout, child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(_) => {
                let _ = child.kill().await;
                Err(CuaError::telemetry_disable_failed())
            }
            Err(_) => {
                let _ = child.kill().await;
                Err(CuaError::telemetry_disable_failed())
            }
        }
    }

    async fn ensure_session(&self) -> Result<(McpClient, u64, Vec<McpTool>), CuaError> {
        let result = self.ensure_session_inner().await;
        if let Err(error) = &result
            && is_driver_error(error.code())
        {
            self.audit.emit(AuditEvent::DriverUnavailable {
                code: error.code_str().to_owned(),
            });
        }
        result
    }

    async fn ensure_session_inner(&self) -> Result<(McpClient, u64, Vec<McpTool>), CuaError> {
        let mut state = self.state.lock().await;
        if state.stopped {
            return Err(CuaError::stopped());
        }
        if let Some(slot) = &state.session {
            if slot.client.is_running() {
                return Ok((
                    slot.client.clone(),
                    slot.generation,
                    state.discovered.clone(),
                ));
            }
            // 上一次调用超时/取消/崩溃把会话带走了：丢弃旧会话与清单，下面的“新调用”重新懒启动，
            // 不重放失败调用。
            state.session = None;
            state.discovered.clear();
        }
        let driver = self.verify_driver_file()?;
        if !state.telemetry_done {
            self.run_telemetry_disable(&driver).await?;
            state.telemetry_done = true;
        }
        let client = McpClient::connect(self.mcp_config(driver))
            .await
            .map_err(map_session_error)?;
        let tools = match client.list_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                let mapped = map_session_error(error);
                client.shutdown().await;
                return Err(mapped);
            }
        };
        state.next_generation = state.next_generation.wrapping_add(1);
        let generation = state.next_generation;
        state.session = Some(SessionSlot {
            client: client.clone(),
            generation,
        });
        state.discovered = tools.clone();
        self.audit.emit(AuditEvent::DriverStarted { generation });
        Ok((client, generation, tools))
    }

    async fn invalidate_generation(&self, generation: u64) {
        let mut state = self.state.lock().await;
        if state
            .session
            .as_ref()
            .is_some_and(|slot| slot.generation == generation)
        {
            state.session = None;
            state.discovered.clear();
        }
    }
}

/// 本地 CUA 宿主句柄；`Clone` 共享同一个驱动会话与同意门。
#[derive(Clone)]
pub struct CuaHost {
    inner: Arc<HostInner>,
}

impl fmt::Debug for CuaHost {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CuaHost")
            .field("enabled", &self.inner.config.enabled)
            .field("isolation", &self.inner.config.isolation)
            .field("install_root", &self.inner.config.install_root)
            .finish_non_exhaustive()
    }
}

impl CuaHost {
    /// 构造宿主，并在“加载时”对配置与嵌入清单做 fail-closed 校验：
    ///
    /// - 超时/上限为 0 或 `install_root` 不是绝对路径 → `cua.invalid_configuration`；
    /// - `enabled=true` 但清单缺失 → `cua_unavailable.driver_missing`；
    /// - 清单路径不是内置固定位置 → `cua_unavailable.driver_path_invalid`；
    /// - 清单版本不是 [`CUA_DRIVER_VERSION`] → `cua_unavailable.driver_version_mismatch`；
    /// - 清单 SHA-256 不是 64 位十六进制 → `cua.invalid_configuration`。
    ///
    /// 文件是否真实存在、大小/哈希是否匹配在首次启动前懒校验（结构化 `cua_unavailable.*`）；
    /// `enabled=false` 时不校验、不启动，任何使用都返回 `cua.disabled`。
    pub fn new(
        config: CuaHostConfig,
        consent: Arc<ConsentGate>,
        audit: Arc<dyn AuditSink>,
    ) -> Result<Self, CuaError> {
        if !config.install_root.is_absolute() {
            return Err(CuaError::invalid_configuration(
                "install_root must be an absolute path",
            ));
        }
        if let Some(driver_root) = &config.driver_root {
            if !driver_root.is_absolute() {
                return Err(CuaError::invalid_configuration(
                    "driver_root must be an absolute path",
                ));
            }
        }
        if config.request_timeout.is_zero()
            || config.call_timeout.is_zero()
            || config.telemetry_timeout.is_zero()
            || config.shutdown_timeout.is_zero()
        {
            return Err(CuaError::invalid_configuration(
                "CUA timeouts must be greater than zero",
            ));
        }
        if config.max_result_chars == 0
            || config.max_frame_bytes == 0
            || config.max_total_output_bytes == 0
            || config.max_tools_list_pages == 0
            || config.max_tools == 0
        {
            return Err(CuaError::invalid_configuration(
                "CUA limits must be greater than zero",
            ));
        }
        let mut config = config;
        config.request_timeout = config.request_timeout.min(MAX_REQUEST_TIMEOUT);
        config.call_timeout = config.call_timeout.min(MAX_CALL_TIMEOUT);
        config.telemetry_timeout = config.telemetry_timeout.min(MAX_TELEMETRY_TIMEOUT);
        config.shutdown_timeout = config.shutdown_timeout.min(MAX_SHUTDOWN_TIMEOUT);
        config.max_result_chars = config.max_result_chars.min(MAX_RESULT_CHARS);

        if config.enabled {
            let Some(manifest) = &config.manifest else {
                return Err(CuaError::driver_missing());
            };
            if manifest.relative_path != CUA_DRIVER_RELATIVE_PATH {
                return Err(CuaError::driver_path_invalid());
            }
            if manifest.version != CUA_DRIVER_VERSION {
                return Err(CuaError::driver_version_mismatch());
            }
            if manifest.sha256.len() != 64
                || !manifest.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(CuaError::invalid_configuration(
                    "the embedded driver manifest sha256 must be 64 hex characters",
                ));
            }
            if manifest.size == 0 {
                return Err(CuaError::invalid_configuration(
                    "the embedded driver manifest size must be greater than zero",
                ));
            }
        }

        Ok(Self {
            inner: Arc::new(HostInner {
                config,
                consent,
                audit,
                call_lock: Mutex::new(()),
                state: Mutex::new(HostState {
                    session: None,
                    discovered: Vec::new(),
                    next_generation: 0,
                    telemetry_done: false,
                    stopped: false,
                }),
                next_call_id: AtomicU64::new(1),
            }),
        })
    }

    /// 当前（经硬上限收紧后的）配置。
    pub fn config(&self) -> &CuaHostConfig {
        &self.inner.config
    }

    /// 共享的同意门。
    pub fn consent_gate(&self) -> Arc<ConsentGate> {
        Arc::clone(&self.inner.consent)
    }

    /// 列出当前作用域可见的 CUA 能力。
    ///
    /// 关闭/隔离/驱动不可用都返回结构化错误；策略不允许任何工具时返回空列表且不启动驱动。
    /// 列表本身不需要逐调用同意，但受本地总开关与隔离策略约束。
    pub async fn list_capabilities(&self) -> Result<Vec<CapabilityDescriptor>, CuaError> {
        self.inner.precheck()?;
        let policy = self.inner.consent.policy();
        if policy.allowed_tools.is_empty() {
            return Ok(Vec::new());
        }
        let (_client, _generation, tools) = self.inner.ensure_session().await?;
        Ok(descriptors_for(&tools, &policy))
    }

    /// 调用一个能力：先校验策略/发现，再经过 `ConsentGate`（必要时询问 `prompt`），最后才发
    /// `tools/call`。未授权、被拒绝、被撤销或策略禁止时**不会**向驱动发送调用。
    pub async fn call_capability(
        &self,
        capability: &str,
        arguments: Map<String, Value>,
        scope: &CallScope,
        prompt: &dyn ConsentPrompt,
        cancel: &CancelHandle,
    ) -> Result<CapabilityCallResult, CuaError> {
        self.inner.precheck()?;
        scope.validate()?;
        if !capability.starts_with(CUA_CAPABILITY_PREFIX) {
            return Err(CuaError::not_a_capability(capability));
        }
        if !valid_capability_name(capability) {
            return Err(CuaError::unknown_capability(capability));
        }
        let policy = self.inner.consent.policy();
        if !policy.tool_allowed(capability) || policy.scopes_for(capability).is_empty() {
            return Err(CuaError::capability_denied(capability));
        }

        let _serial = self.inner.call_lock.lock().await;
        let (client, generation, tools) = self.inner.ensure_session().await?;
        let Some(tool) = tools
            .iter()
            .find(|tool| capability_name(&tool.name) == capability)
        else {
            return Err(CuaError::unknown_capability(capability));
        };
        let local_name = tool.name.clone();

        let arguments_value = Value::Object(arguments.clone());
        // serde_json::Map 默认是 BTreeMap：嵌套对象的键有序，序列化结果即规范化 JSON。
        let canonical = serde_json::to_vec(&arguments_value).unwrap_or_default();
        let arguments_hash = sha256_hex(&canonical);
        let argument_keys: Vec<String> = arguments.keys().cloned().collect();
        // 本地脱敏预览只交给前景同意 UI；不写入请求日志/审计/授权记录/服务器协议。
        let action_preview =
            build_consent_preview(capability, &arguments, policy.is_high_risk(capability));
        let subject = scope.subject(capability);
        let call_id = format!(
            "cua-call-{}",
            self.inner.next_call_id.fetch_add(1, Ordering::Relaxed)
        );

        self.inner
            .consent
            .authorize_with_prompt(
                &subject,
                &call_id,
                &arguments_hash,
                canonical.len(),
                argument_keys,
                action_preview,
                prompt,
                cancel,
            )
            .await?;
        if !client.is_running() {
            return Err(CuaError::unavailable(
                "the CUA driver stopped before the call could start",
            ));
        }

        let started = Instant::now();
        self.inner.audit.emit(AuditEvent::CallStarted {
            call_id: call_id.clone(),
            subject: subject.clone(),
            arguments_hash: arguments_hash.clone(),
            arguments_bytes: canonical.len(),
        });
        let result = invoke_call(
            Arc::clone(&self.inner),
            client,
            generation,
            local_name,
            arguments,
            cancel,
        )
        .await;
        let outcome = match &result {
            Ok(call) if call.is_error => CallOutcome::ToolError,
            Ok(_) => CallOutcome::Ok,
            Err(error) => CallOutcome::from_error_code(error.code()),
        };
        self.inner.audit.emit(AuditEvent::CallFinished {
            call_id,
            subject,
            arguments_hash,
            outcome,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        let call = result?;
        Ok(CapabilityCallResult::from_mcp(
            call,
            capability,
            self.inner.config.max_result_chars,
        ))
    }

    /// `use_capability` 的稳定宿主入口：无 `capability` 时列表，有则调用。
    pub async fn use_capability(
        &self,
        input: UseCapabilityInput,
        scope: &CallScope,
        prompt: &dyn ConsentPrompt,
        cancel: &CancelHandle,
    ) -> Result<UseCapabilityOutcome, CuaError> {
        match input.capability {
            None if input.arguments.is_some() => Err(CuaError::invalid_arguments(
                "`arguments` requires `capability`",
            )),
            None => Ok(UseCapabilityOutcome::Capabilities(
                self.list_capabilities().await?,
            )),
            Some(capability) => Ok(UseCapabilityOutcome::Called(
                self.call_capability(
                    &capability,
                    input.arguments.unwrap_or_default(),
                    scope,
                    prompt,
                    cancel,
                )
                .await?,
            )),
        }
    }

    /// 应急停止/退出/模式切换：终止驱动会话、清空发现缓存，并拒绝之后的所有调用，直到上层在
    /// 重新授权后调用 [`CuaHost::resume`]。正在进行中的调用会随会话终止而失败（结果可能未知）。
    pub async fn stop(&self) {
        let (session, generation) = {
            let mut state = self.inner.state.lock().await;
            state.stopped = true;
            let session = state.session.take();
            let generation = session.as_ref().map(|slot| slot.generation);
            state.discovered.clear();
            (session, generation)
        };
        if let Some(session) = session {
            session.client.shutdown().await;
            if let Some(generation) = generation {
                self.inner
                    .audit
                    .emit(AuditEvent::DriverStopped { generation });
            }
        }
    }

    /// 在应急停止/重新授权后恢复允许调用；不授予任何同意，下一次调用仍要按当前策略/授权判断。
    pub async fn resume(&self) {
        self.inner.state.lock().await.stopped = false;
    }

    /// 当前是否存在仍在运行的驱动会话（测试/UI 状态用）。
    pub async fn driver_running(&self) -> bool {
        let state = self.inner.state.lock().await;
        state
            .session
            .as_ref()
            .is_some_and(|slot| slot.client.is_running())
    }
}

/// 把发现的受控工具按策略过滤成对外能力描述（按能力名排序）。
fn descriptors_for(tools: &[McpTool], policy: &CuaPolicy) -> Vec<CapabilityDescriptor> {
    let mut descriptors: Vec<CapabilityDescriptor> = tools
        .iter()
        .filter_map(|tool| {
            let name = capability_name(&tool.name);
            if !policy.tool_allowed(&name) || policy.scopes_for(&name).is_empty() {
                return None;
            }
            Some(CapabilityDescriptor {
                high_risk: policy.is_high_risk(&name),
                name,
                local_name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
            })
        })
        .collect();
    descriptors.sort_by(|left, right| left.name.cmp(&right.name));
    descriptors
}

/// 调用已经拿到授权的会话；取消/丢弃 future 时传播到驱动并清理会话状态。
async fn invoke_call(
    host: Arc<HostInner>,
    client: McpClient,
    generation: u64,
    name: String,
    arguments: Map<String, Value>,
    cancel: &CancelHandle,
) -> Result<McpCallResult, CuaError> {
    let inner_cancel = CancelHandle::new();
    let task_cancel = inner_cancel.clone();
    let task = tokio::spawn(async move {
        client
            .call_tool_cancellable(&name, arguments, &task_cancel)
            .await
    });
    let mut guard = CallGuard {
        host,
        generation,
        cancel: inner_cancel,
        task: Some(task),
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
        Some(Ok(result)) => {
            guard.disarm();
            result.map_err(map_call_error)
        }
        Some(Err(_)) => {
            guard.disarm();
            Err(CuaError::protocol_error_uncertain(
                "the CUA call task failed; the action may or may not have been performed",
            ))
        }
        None => {
            // 外部取消：通知 MCP 客户端取消（它会终止整个驱动会话），等调用任务收尾后再返回。
            guard.cancel.cancel();
            if let Some(handle) = guard.task.as_mut() {
                let _ = handle.await;
            }
            let host = Arc::clone(&guard.host);
            let generation = guard.generation;
            guard.disarm();
            host.invalidate_generation(generation).await;
            Err(CuaError::call_cancelled())
        }
    }
}

/// 调用任务与宿主状态之间的清理守卫：正常完成时 `disarm`；future 被丢弃（运行时取消）时
/// 取消内部句柄并等待调用任务结束，然后只清理自己这一代会话。
struct CallGuard {
    host: Arc<HostInner>,
    generation: u64,
    cancel: CancelHandle,
    task: Option<tokio::task::JoinHandle<Result<McpCallResult, McpError>>>,
}

impl CallGuard {
    fn disarm(&mut self) {
        self.task = None;
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        self.cancel.cancel();
        let host = Arc::clone(&self.host);
        let generation = self.generation;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = task.await;
                host.invalidate_generation(generation).await;
            });
        }
    }
}

fn map_session_error(error: McpError) -> CuaError {
    match error {
        McpError::Spawn { .. } => CuaError::driver_spawn_failed(),
        McpError::ServerExited { status } => CuaError::driver_exited(status),
        McpError::Timeout { millis } => CuaError::protocol_error(format!(
            "the CUA driver did not respond within {millis} ms during startup/discovery"
        )),
        McpError::Cancelled => CuaError::protocol_error("the CUA driver session was cancelled"),
        McpError::Aborted => CuaError::protocol_error("the CUA driver session was aborted"),
        other => CuaError::protocol_error(format!("CUA driver protocol error: {other}")),
    }
}

fn map_call_error(error: McpError) -> CuaError {
    match error {
        McpError::Timeout { millis } => CuaError::call_timeout(millis),
        McpError::Cancelled => CuaError::call_cancelled(),
        McpError::ServerExited { status } => CuaError::driver_crashed(status),
        McpError::Aborted => CuaError::call_aborted(),
        McpError::NotRunning => CuaError::unavailable("the CUA driver is not running"),
        McpError::Rpc { code, message } => CuaError::tool_error(format!(
            "the CUA driver returned JSON-RPC error {code}: {message}"
        )),
        McpError::RequestTooLarge { bytes, limit } => CuaError::invalid_arguments(format!(
            "the CUA request is too large: {bytes} bytes exceeds the {limit}-byte limit"
        )),
        McpError::UnknownTool { name } => CuaError::unknown_capability(&capability_name(&name)),
        McpError::Config { reason } => CuaError::invalid_configuration(reason),
        McpError::FrameTooLarge { bytes, limit } => CuaError::protocol_error_uncertain(format!(
            "the CUA protocol frame is too large: {bytes} bytes exceeds the {limit}-byte limit"
        )),
        McpError::OutputLimitExceeded { limit } => CuaError::protocol_error_uncertain(format!(
            "the CUA driver output exceeded the {limit}-byte limit"
        )),
        other => CuaError::protocol_error_uncertain(format!("CUA driver protocol error: {other}")),
    }
}

fn is_driver_error(code: CuaErrorCode) -> bool {
    matches!(
        code,
        CuaErrorCode::DriverMissing
            | CuaErrorCode::DriverPathInvalid
            | CuaErrorCode::DriverVersionMismatch
            | CuaErrorCode::DriverManifestInvalid
            | CuaErrorCode::DriverIntegrityMismatch
            | CuaErrorCode::DriverSpawnFailed
            | CuaErrorCode::DriverExited
            | CuaErrorCode::TelemetryDisableFailed
            | CuaErrorCode::ProtocolError
    )
}

/// 把驱动本地工具名映射成能力名；已带 `cua-driver_` 前缀时不重复添加。
pub fn capability_name(local_name: &str) -> String {
    if local_name.starts_with(CUA_CAPABILITY_PREFIX) {
        local_name.to_owned()
    } else {
        format!("{CUA_CAPABILITY_PREFIX}{local_name}")
    }
}

fn valid_capability_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 160
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn summarize_schema(schema: &Value) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return String::new();
    };
    let required: std::collections::BTreeSet<&str> = schema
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

/// 错误/审计里展示模型提供的名字时去掉控制字符并限制长度。
pub(crate) fn display_name(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .filter(|character| !character.is_control())
        .take(160)
        .collect();
    if cleaned.trim().is_empty() {
        "<invalid>".to_owned()
    } else {
        cleaned
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::McpToolAnnotations;

    #[test]
    fn capability_names_add_the_prefix_only_once() {
        assert_eq!(capability_name("click"), "cua-driver_click");
        assert_eq!(capability_name("cua-driver_click"), "cua-driver_click");
        assert_eq!(capability_name("a-b_c"), "cua-driver_a-b_c");
        assert!(valid_capability_name("cua-driver_click"));
        assert!(!valid_capability_name("cua driver"));
        assert!(!valid_capability_name(""));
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
        let mapped = CapabilityCallResult::from_mcp(call, "cua-driver_shot", 64);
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

        let short = CapabilityCallResult::from_mcp(
            McpCallResult {
                is_error: true,
                content: vec![McpContent::Text {
                    text: "tool failed".to_owned(),
                }],
                structured_content: None,
            },
            "cua-driver_fail",
            1024,
        );
        assert!(!short.truncated);
        assert!(short.is_error);
        assert_eq!(short.text, "tool failed");
    }

    #[test]
    fn descriptors_are_filtered_and_summarized() {
        let policy = CuaPolicy::allowing(["cua-driver_echo", "cua-driver_hang"])
            .with_scopes([ConsentScope::Once, ConsentScope::Session])
            .with_high_risk(["cua-driver_hang"]);
        let tool = |name: &str| McpTool {
            name: name.to_owned(),
            description: "Echo the arguments\nsecond line".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "text": { "type": "string" }, "count": { "type": "integer" } },
                "required": ["text"]
            }),
            annotations: McpToolAnnotations::default(),
        };
        let tools = vec![tool("echo"), tool("hang"), tool("crash_now"), tool("slow")];
        let descriptors = descriptors_for(&tools, &policy);
        let names: Vec<&str> = descriptors.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["cua-driver_echo", "cua-driver_hang"]);
        assert!(!descriptors[0].high_risk);
        assert!(descriptors[1].high_risk);
        assert_eq!(
            descriptors[0].summary(),
            "cua-driver_echo — Echo the arguments (args: count:integer?, text:string!)"
        );
    }

    #[test]
    fn policy_denied_capabilities_are_never_listed() {
        let mut policy = CuaPolicy::allowing(["cua-driver_echo", "cua-driver_fail"]);
        policy.denied_tools.insert("cua-driver_fail".to_owned());
        let tools = vec![
            McpTool {
                name: "echo".to_owned(),
                description: String::new(),
                input_schema: json!({ "type": "object" }),
                annotations: McpToolAnnotations::default(),
            },
            McpTool {
                name: "fail".to_owned(),
                description: String::new(),
                input_schema: json!({ "type": "object" }),
                annotations: McpToolAnnotations::default(),
            },
        ];
        let descriptors = descriptors_for(&tools, &policy);
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].name, "cua-driver_echo");
    }
}
