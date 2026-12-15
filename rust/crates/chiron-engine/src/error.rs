//! 契约校验错误类型。所有提示文案来自 [`crate::config`]。

use thiserror::Error;

use crate::config;

/// 事件契约校验失败。
#[derive(Debug, Error)]
pub enum EngineError {
    /// JSON 语法错误或字段类型与契约不符（例如 `approved` 传了字符串）。
    #[error("{}: {detail}", config::ERR_MALFORMED_JSON)]
    MalformedJson {
        /// 底层 serde 报错信息。
        detail: String,
    },

    /// 单条事件超过 [`config::MAX_EVENT_BYTES`]。
    #[error("{}: {bytes} bytes > limit {limit}", config::ERR_EVENT_TOO_LARGE)]
    EventTooLarge {
        /// 实际字节数。
        bytes: usize,
        /// 上限字节数。
        limit: usize,
    },

    /// 必填字段缺失。
    #[error("{}: {field}", config::ERR_MISSING_FIELD)]
    MissingField {
        /// 缺失的字段名。
        field: String,
    },

    /// 必填字段为空串（或仅空白）。
    #[error("{}: {field}", config::ERR_EMPTY_FIELD)]
    EmptyField {
        /// 为空的字段名。
        field: String,
    },

    /// 字段类型不符合契约。
    #[error("{}: {field}: {detail}", config::ERR_INVALID_FIELD_TYPE)]
    InvalidFieldType {
        /// 出错的字段名。
        field: String,
        /// 具体原因。
        detail: String,
    },

    /// `run_event.type` 不在契约枚举内。
    #[error("{}: {found}", config::ERR_UNKNOWN_EVENT_TYPE)]
    UnknownEventType {
        /// 实际收到的取值。
        found: String,
    },

    /// `terminal.type` 不在契约枚举内。
    #[error("{}: {found}", config::ERR_UNKNOWN_TERMINAL_TYPE)]
    UnknownTerminalType {
        /// 实际收到的取值。
        found: String,
    },

    /// `tool_approval.decision` 不在契约枚举内。
    #[error("{}: {found}", config::ERR_UNKNOWN_APPROVAL_DECISION)]
    UnknownApprovalDecision {
        /// 实际收到的取值。
        found: String,
    },

    /// `error.message` 超过 [`config::MAX_ERROR_MESSAGE_BYTES`] 字节。
    #[error(
        "{}: {bytes} bytes > limit {limit}",
        config::ERR_ERROR_MESSAGE_TOO_LONG
    )]
    ErrorMessageTooLong {
        /// 实际字节数。
        bytes: usize,
        /// 上限字节数。
        limit: usize,
    },

    /// `terminal.type=error` 却没带 `error` 对象。
    #[error("{}", config::ERR_TERMINAL_ERROR_REQUIRED)]
    TerminalErrorRequired,

    /// `terminal.type=done` 却带了 `error` 对象。
    #[error("{}", config::ERR_TERMINAL_DONE_WITH_ERROR)]
    TerminalDoneWithError,

    /// 一条流里出现第二个 terminal 事件。
    #[error("{}", config::ERR_DUPLICATE_TERMINAL)]
    DuplicateTerminal,

    /// `tool_approval` 的 `decision` 与 `approved` 都缺失。
    #[error("{}", config::ERR_APPROVAL_DECISION_REQUIRED)]
    ApprovalDecisionRequired,

    /// `decision=edit` 却没带 `arguments`。
    #[error("{}", config::ERR_APPROVAL_EDIT_REQUIRES_ARGUMENTS)]
    ApprovalEditRequiresArguments,

    /// `arguments` 不是合法的 JSON 对象。
    #[error("{}: {detail}", config::ERR_APPROVAL_ARGUMENTS_NOT_OBJECT)]
    ApprovalArgumentsNotObject {
        /// 具体原因。
        detail: String,
    },
}

impl EngineError {
    /// 契约错误族里的稳定错误码（与 [`crate::error_payload::ErrorPayload::code`] 对齐）。
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MalformedJson { .. } | Self::InvalidFieldType { .. } => "invalid_payload",
            Self::EventTooLarge { .. } => "event_too_large",
            Self::MissingField { .. } | Self::EmptyField { .. } => "missing_field",
            Self::UnknownEventType { .. } => "unknown_event_type",
            Self::UnknownTerminalType { .. } => "unknown_terminal_type",
            Self::UnknownApprovalDecision { .. } => "unknown_approval_decision",
            Self::ErrorMessageTooLong { .. } => "error_message_too_long",
            Self::TerminalErrorRequired | Self::TerminalDoneWithError => "invalid_terminal_event",
            Self::DuplicateTerminal => "duplicate_terminal",
            Self::ApprovalDecisionRequired
            | Self::ApprovalEditRequiresArguments
            | Self::ApprovalArgumentsNotObject { .. } => "invalid_tool_approval",
        }
    }

    /// 把本错误投影成契约 `error` 族载荷，便于跨语言返回。
    pub fn to_payload(&self) -> crate::error_payload::ErrorPayload {
        crate::error_payload::ErrorPayload::new(self.to_string())
            .with_code(self.code())
            .with_retryable(false)
    }
}
