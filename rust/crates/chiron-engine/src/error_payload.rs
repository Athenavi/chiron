//! 契约 `error` 族：HTTP/SSE 失败载荷。
//!
//! 对应 `contracts/sse-families.json` → `families.error`：
//! - `message` 必填、非空、最大 [`config::MAX_ERROR_MESSAGE_BYTES`] 字节；
//! - `code` / `params` / `retryable` / `trace_id` 可选；
//! - `retryable` 缺省视为 `false`；
//! - 未知字段必须被忽略（forward-compat）。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config;
use crate::error::EngineError;

/// 契约 `error` 族载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ErrorPayloadWire", into = "ErrorPayloadWire")]
pub struct ErrorPayload {
    /// 兜底文案（必填、非空、≤ 4096 字节）。i18n 以 `code` 为准。
    pub message: String,
    /// 稳定错误码（一旦发布不得改名）。
    pub code: Option<String>,
    /// 错误参数（对象）。
    pub params: Option<Map<String, Value>>,
    /// 是否可重试；`None` 等价于 `false`。
    pub retryable: Option<bool>,
    /// 链路追踪 id。
    pub trace_id: Option<String>,
}

impl ErrorPayload {
    /// 用兜底文案构造载荷（不经过反序列化校验，调用方负责文案合法）。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            params: None,
            retryable: None,
            trace_id: None,
        }
    }

    /// 设置稳定错误码。
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// 设置是否可重试。
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    /// 设置追踪 id。
    pub fn with_trace_id(mut self, trace_id: impl Into<String>) -> Self {
        self.trace_id = Some(trace_id.into());
        self
    }

    /// `retryable` 缺省视为 `false`（契约规则）。
    pub fn is_retryable(&self) -> bool {
        self.retryable.unwrap_or(false)
    }

    /// 校验 `message` 是否满足契约（供手工构造的载荷复用同一条规则）。
    pub fn validate(&self) -> Result<(), EngineError> {
        validate_message(&self.message)
    }

    /// 从 JSON 文本解析（带体积上限检查）。
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        crate::event::ensure_event_size(raw)?;
        let wire: ErrorPayloadWire =
            serde_json::from_str(raw).map_err(|err| EngineError::MalformedJson {
                detail: err.to_string(),
            })?;
        Self::try_from(wire)
    }

    /// 从已解析的 JSON 值构造，保留契约层的具体错误类型。
    pub(crate) fn from_value(value: Value) -> Result<Self, EngineError> {
        let wire: ErrorPayloadWire =
            serde_json::from_value(value).map_err(|err| EngineError::MalformedJson {
                detail: err.to_string(),
            })?;
        Self::try_from(wire)
    }

    /// 序列化为 JSON 文本（带体积上限检查）。
    pub fn to_json(&self) -> Result<String, EngineError> {
        let encoded = serde_json::to_string(self).map_err(|err| EngineError::MalformedJson {
            detail: err.to_string(),
        })?;
        crate::event::ensure_event_size(&encoded)?;
        Ok(encoded)
    }
}

/// `message` 的契约校验：必填、非空、≤ [`config::MAX_ERROR_MESSAGE_BYTES`] 字节。
fn validate_message(message: &str) -> Result<(), EngineError> {
    if message.trim().is_empty() {
        return Err(EngineError::EmptyField {
            field: config::FIELD_MESSAGE.to_owned(),
        });
    }
    if message.len() > config::MAX_ERROR_MESSAGE_BYTES {
        return Err(EngineError::ErrorMessageTooLong {
            bytes: message.len(),
            limit: config::MAX_ERROR_MESSAGE_BYTES,
        });
    }
    Ok(())
}

/// 反序列化用的 wire 形态（保留“缺失 vs 空串”的区别）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorPayloadWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    params: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retryable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace_id: Option<String>,
}

impl TryFrom<ErrorPayloadWire> for ErrorPayload {
    type Error = EngineError;

    fn try_from(wire: ErrorPayloadWire) -> Result<Self, EngineError> {
        let message = wire.message.ok_or_else(|| EngineError::MissingField {
            field: config::FIELD_MESSAGE.to_owned(),
        })?;
        let payload = Self {
            message,
            code: wire.code,
            params: wire.params,
            retryable: wire.retryable,
            trace_id: wire.trace_id,
        };
        payload.validate()?;
        Ok(payload)
    }
}

impl From<ErrorPayload> for ErrorPayloadWire {
    fn from(payload: ErrorPayload) -> Self {
        Self {
            message: Some(payload.message),
            code: payload.code,
            params: payload.params,
            retryable: payload.retryable,
            trace_id: payload.trace_id,
        }
    }
}
