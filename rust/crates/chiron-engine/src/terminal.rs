//! 契约 `terminal` 族：模型流/工具流的终态事件，以及“一个流只能有一个 terminal”的跟踪器。
//!
//! 对应 `contracts/sse-families.json` → `families.terminal`：
//! - `type` 仅 `done` / `error` / `cancelled`，未知一律违约；
//! - `type=error` 必须带 `error` 对象（形如 `error` 族）；
//! - `type=done` 不得带 `error`；
//! - 一条流里出现第二个 terminal 事件即为违约。

use std::fmt;
use std::str::FromStr;

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::config;
use crate::error::EngineError;
use crate::error_payload::ErrorPayload;
use crate::event::{EventType, RunEvent, ensure_event_size};

/// 终态事件类型，覆盖契约 `terminal.fields.type.enum`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalType {
    /// `done`
    Done,
    /// `error`
    Error,
    /// `cancelled`
    Cancelled,
}

impl TerminalType {
    /// 全部取值（与契约枚举顺序一致）。
    pub const ALL: [TerminalType; 3] = [Self::Done, Self::Error, Self::Cancelled];

    /// 契约里的字符串取值。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Done => config::TERMINAL_TYPE_DONE,
            Self::Error => config::TERMINAL_TYPE_ERROR,
            Self::Cancelled => config::TERMINAL_TYPE_CANCELLED,
        }
    }
}

impl fmt::Display for TerminalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TerminalType {
    type Err = EngineError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            config::TERMINAL_TYPE_DONE => Ok(Self::Done),
            config::TERMINAL_TYPE_ERROR => Ok(Self::Error),
            config::TERMINAL_TYPE_CANCELLED => Ok(Self::Cancelled),
            other => Err(EngineError::UnknownTerminalType {
                found: other.to_owned(),
            }),
        }
    }
}

impl Serialize for TerminalType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TerminalType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(D::Error::custom)
    }
}

/// 终态事件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "TerminalEventWire", into = "TerminalEventWire")]
pub struct TerminalEvent {
    /// 终态类型（契约字段名 `type`）。
    pub r#type: TerminalType,
    /// 收尾原因（可读字符串）。
    pub finish_reason: Option<String>,
    /// 错误载荷：`type=error` 必填；`type=done` 不得出现。
    pub error: Option<ErrorPayload>,
    /// 用量对象。
    pub usage: Option<Map<String, Value>>,
}

impl TerminalEvent {
    /// 构造一个成功的终态。
    pub fn done() -> Self {
        Self {
            r#type: TerminalType::Done,
            finish_reason: None,
            error: None,
            usage: None,
        }
    }

    /// 构造一个失败的终态（必须给 `error`，见 [`EngineError::TerminalErrorRequired`] 的反面）。
    pub fn error(error: ErrorPayload) -> Self {
        Self {
            r#type: TerminalType::Error,
            finish_reason: None,
            error: Some(error),
            usage: None,
        }
    }

    /// 构造一个取消终态。
    pub fn cancelled() -> Self {
        Self {
            r#type: TerminalType::Cancelled,
            finish_reason: None,
            error: None,
            usage: None,
        }
    }

    /// 设置 `finish_reason`。
    pub fn with_finish_reason(mut self, reason: impl Into<String>) -> Self {
        self.finish_reason = Some(reason.into());
        self
    }

    /// 设置 `usage`。
    pub fn with_usage(mut self, usage: Map<String, Value>) -> Self {
        self.usage = Some(usage);
        self
    }

    /// 从 JSON 文本解析（带体积上限检查）。
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        ensure_event_size(raw)?;
        let wire: TerminalEventWire =
            serde_json::from_str(raw).map_err(|err| EngineError::MalformedJson {
                detail: err.to_string(),
            })?;
        Self::try_from(wire)
    }

    /// 序列化为 JSON 文本（带体积上限检查）。
    pub fn to_json(&self) -> Result<String, EngineError> {
        let encoded = serde_json::to_string(self).map_err(|err| EngineError::MalformedJson {
            detail: err.to_string(),
        })?;
        ensure_event_size(&encoded)?;
        Ok(encoded)
    }

    /// 若 `run_event` 属于 terminal 类（`cancelled` / `done` / `error`），投影成终态事件。
    ///
    /// `run_event.type` 是权威取值：`data` 里若自带 `type` 字段会被覆盖。
    pub fn from_run_event(event: &RunEvent) -> Result<Option<Self>, EngineError> {
        let terminal_type = match event.r#type {
            EventType::Done => TerminalType::Done,
            EventType::Error => TerminalType::Error,
            EventType::Cancelled => TerminalType::Cancelled,
            _ => return Ok(None),
        };
        let mut data = event.data.clone();
        data.insert(
            config::FIELD_TYPE.to_owned(),
            Value::String(terminal_type.as_str().to_owned()),
        );
        let wire: TerminalEventWire =
            serde_json::from_value(Value::Object(data)).map_err(|err| {
                EngineError::MalformedJson {
                    detail: err.to_string(),
                }
            })?;
        Self::try_from(wire).map(Some)
    }
}

/// 反序列化用的 wire 形态；`error` 保留为原始 `Value`，
/// 以便先判 `type`（`done` 带 `error` 优先报 [`EngineError::TerminalDoneWithError`]）再校验错误族。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TerminalEventWire {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usage: Option<Map<String, Value>>,
}

impl TryFrom<TerminalEventWire> for TerminalEvent {
    type Error = EngineError;

    fn try_from(wire: TerminalEventWire) -> Result<Self, EngineError> {
        let raw_type = wire.r#type.ok_or_else(|| EngineError::MissingField {
            field: config::FIELD_TYPE.to_owned(),
        })?;
        let terminal_type: TerminalType = raw_type.parse()?;

        let error = match (terminal_type, wire.error) {
            (TerminalType::Done, Some(_)) => return Err(EngineError::TerminalDoneWithError),
            (TerminalType::Error, None) => return Err(EngineError::TerminalErrorRequired),
            (TerminalType::Done | TerminalType::Cancelled, None) => None,
            (TerminalType::Error | TerminalType::Cancelled, Some(value)) => {
                Some(parse_error_value(value)?)
            }
        };

        Ok(Self {
            r#type: terminal_type,
            finish_reason: wire.finish_reason,
            error,
            usage: wire.usage,
        })
    }
}

impl From<TerminalEvent> for TerminalEventWire {
    fn from(event: TerminalEvent) -> Self {
        let error = event
            .error
            .map(|payload| serde_json::to_value(payload).unwrap_or(Value::Null));
        Self {
            r#type: Some(event.r#type.as_str().to_owned()),
            finish_reason: event.finish_reason,
            error,
            usage: event.usage,
        }
    }
}

/// 把 `error` 字段的原始 JSON 解析为契约 `error` 族载荷。
fn parse_error_value(value: Value) -> Result<ErrorPayload, EngineError> {
    if !value.is_object() {
        return Err(EngineError::InvalidFieldType {
            field: config::FIELD_ERROR.to_owned(),
            detail: "expected a JSON object shaped like the error family".to_owned(),
        });
    }
    ErrorPayload::from_value(value)
}

/// 保证“一条流只能有一个 terminal 事件”的跟踪器。
#[derive(Debug, Default, Clone)]
pub struct TerminalTracker {
    terminal: Option<TerminalEvent>,
    duplicates: usize,
}

impl TerminalTracker {
    /// 新建空跟踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一个终态事件；第二个终态一律违约，且**不覆盖**已记录的第一个。
    pub fn record(&mut self, event: TerminalEvent) -> Result<(), EngineError> {
        if self.terminal.is_some() {
            self.duplicates += 1;
            return Err(EngineError::DuplicateTerminal);
        }
        self.terminal = Some(event);
        Ok(())
    }

    /// 从 `run_event` 记录终态：非 terminal 事件返回 `Ok(false)`。
    pub fn record_run_event(&mut self, event: &RunEvent) -> Result<bool, EngineError> {
        match TerminalEvent::from_run_event(event)? {
            Some(terminal) => {
                self.record(terminal)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// 是否已经收尾。
    pub fn is_finished(&self) -> bool {
        self.terminal.is_some()
    }

    /// 已记录的终态事件。
    pub fn terminal(&self) -> Option<&TerminalEvent> {
        self.terminal.as_ref()
    }

    /// 取走终态事件（跟踪器回到未收尾状态）。
    pub fn take(&mut self) -> Option<TerminalEvent> {
        self.terminal.take()
    }

    /// 被拒的重复终态次数（诊断用）。
    pub fn duplicate_count(&self) -> usize {
        self.duplicates
    }
}
