//! 本地 CUA 审计事件。
//!
//! 审计只承载**元数据**：授权/拒绝/撤销的 scope 与绑定范围、工具能力名、调用 id、
//! 规范化参数的 SHA-256 与字节数、结果分类与耗时。原始参数、工具返回文本、屏幕内容、
//! 环境变量值与任何密钥都**不会**进入审计事件。绑定范围里只有 server/tenant/user/device/
//! session/project 这些定位标识。
//!
//! `AuditSink::emit` 是同步回调；实现方应快速返回（例如写入本地环形缓冲或投递到
//! 桌面审计通道），不要在回调里阻塞等待 UI。

use std::sync::Mutex;

use serde::Serialize;

use super::CuaErrorCode;
use super::consent::{ConsentScope, ConsentSubject};

/// 一次 CUA 调用结束时的结果分类（审计用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallOutcome {
    /// 工具成功返回（`isError=false`）。
    Ok,
    /// 工具级失败（`isError=true`）。
    ToolError,
    /// 调用超时，结果可能未知。
    Timeout,
    /// 调用被取消，结果可能未知。
    Cancelled,
    /// 驱动进程异常退出，结果可能未知。
    DriverCrashed,
    /// 协议/传输错误，结果可能未知。
    ProtocolError,
    /// 同意/策略在调用前拒绝。
    Denied,
    /// 驱动/环境不可用。
    Unavailable,
}

impl CallOutcome {
    /// 从错误码归到审计分类。
    pub fn from_error_code(code: CuaErrorCode) -> Self {
        match code {
            CuaErrorCode::CallTimeout => Self::Timeout,
            CuaErrorCode::CallCancelled | CuaErrorCode::CallAborted => Self::Cancelled,
            CuaErrorCode::DriverCrashed => Self::DriverCrashed,
            CuaErrorCode::ProtocolError => Self::ProtocolError,
            CuaErrorCode::ToolError => Self::ToolError,
            CuaErrorCode::ConsentRequired
            | CuaErrorCode::ConsentDenied
            | CuaErrorCode::ConsentTimeout
            | CuaErrorCode::ConsentCancelled
            | CuaErrorCode::ScopeNotAllowed
            | CuaErrorCode::CapabilityDenied
            | CuaErrorCode::UnknownCapability
            | CuaErrorCode::NotACapability
            | CuaErrorCode::InvalidArguments => Self::Denied,
            CuaErrorCode::Disabled
            | CuaErrorCode::InvalidConfiguration
            | CuaErrorCode::IsolationCredentialDenied
            | CuaErrorCode::IsolationNetworkDenied
            | CuaErrorCode::IsolationPolicyUnavailable
            | CuaErrorCode::DriverMissing
            | CuaErrorCode::DriverPathInvalid
            | CuaErrorCode::DriverVersionMismatch
            | CuaErrorCode::DriverManifestInvalid
            | CuaErrorCode::DriverIntegrityMismatch
            | CuaErrorCode::DriverSpawnFailed
            | CuaErrorCode::DriverExited
            | CuaErrorCode::TelemetryDisableFailed
            | CuaErrorCode::Stopped
            | CuaErrorCode::ConsentStoreFailed
            | CuaErrorCode::Unavailable => Self::Unavailable,
        }
    }

    /// 稳定的审计字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::ToolError => "tool_error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::DriverCrashed => "driver_crashed",
            Self::ProtocolError => "protocol_error",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }
}

/// 本地 CUA 审计事件；序列化形态稳定（`event` 字段是事件名）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AuditEvent {
    /// 驱动进程完成握手/发现（`generation` 每次新会话递增）。
    DriverStarted {
        /// 会话代际。
        generation: u64,
    },
    /// 驱动进程被主动停止（应急停止/退出/模式切换）。
    DriverStopped {
        /// 被停止会话的代际。
        generation: u64,
    },
    /// 驱动不可用（缺件/完整性/版本/遥测关闭/启动失败）。
    DriverUnavailable {
        /// 稳定错误码。
        code: String,
    },
    /// 用户授权了一个能力。
    ConsentGranted {
        /// 授权记录 id。
        grant_id: String,
        /// 授权范围。
        scope: ConsentScope,
        /// 绑定范围。
        subject: ConsentSubject,
        /// `once` 绑定的调用 id。
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        /// `once` 绑定的规范化参数哈希。
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments_hash: Option<String>,
    },
    /// 授权请求被拒绝（用户拒绝、会话拒绝规则、审批超时、scope 不允许等）。
    ConsentDenied {
        /// 绑定范围。
        subject: ConsentSubject,
        /// 调用 id。
        call_id: String,
        /// 规范化参数哈希。
        arguments_hash: String,
        /// 若用户选择了 scope 但被策略拒绝，记录该 scope。
        #[serde(skip_serializing_if = "Option::is_none")]
        scope: Option<ConsentScope>,
        /// 固定短原因：`user_denied` / `user_denied_for_session` / `approval_timeout` /
        /// `scope_not_allowed` / `cancelled`。
        reason: String,
    },
    /// 授权被撤销。
    ConsentRevoked {
        /// 授权记录 id。
        grant_id: String,
        /// 授权范围。
        scope: ConsentScope,
        /// 绑定范围。
        subject: ConsentSubject,
    },
    /// 会话拒绝规则被撤销。
    DenyRuleRevoked {
        /// 拒绝规则 id。
        deny_id: String,
        /// 绑定范围。
        subject: ConsentSubject,
    },
    /// 永久授权的持久化写入失败（调用方会 fail-closed）。
    ConsentStoreFailed {
        /// 固定操作名，例如 `save_permanent` / `load`。
        operation: String,
    },
    /// 已获同意，开始调用能力。
    CallStarted {
        /// 调用 id。
        call_id: String,
        /// 绑定范围。
        subject: ConsentSubject,
        /// 规范化参数哈希。
        arguments_hash: String,
        /// 规范化参数对象的字节数。
        arguments_bytes: usize,
    },
    /// 能力调用结束（成功或失败都会发）。
    CallFinished {
        /// 调用 id。
        call_id: String,
        /// 绑定范围。
        subject: ConsentSubject,
        /// 规范化参数哈希。
        arguments_hash: String,
        /// 结果分类。
        outcome: CallOutcome,
        /// 从开始调用到结束的毫秒数。
        duration_ms: u64,
    },
}

/// 审计接收方。
pub trait AuditSink: Send + Sync {
    /// 接收一个审计事件；实现必须快速返回且不得 panic 传播到调用方逻辑。
    fn emit(&self, event: AuditEvent);
}

/// 不记录任何事件的审计实现（默认/测试用）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAudit;

impl AuditSink for NoopAudit {
    fn emit(&self, _event: AuditEvent) {}
}

/// 内存审计实现：供测试与自检读取事件。
#[derive(Default)]
pub struct MemoryAudit {
    events: Mutex<Vec<AuditEvent>>,
}

impl MemoryAudit {
    /// 新建空审计。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前事件快照。
    pub fn events(&self) -> Vec<AuditEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 取出并清空事件。
    pub fn take(&self) -> Vec<AuditEvent> {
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

impl AuditSink for MemoryAudit {
    fn emit(&self, event: AuditEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }
}
