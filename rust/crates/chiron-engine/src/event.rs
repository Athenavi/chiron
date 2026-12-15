//! 契约 `run_event` 族：一次执行流里的事件骨架。
//!
//! 对应 `contracts/sse-families.json` → `families.run_event`：
//! - `type` 必填且必须在枚举内，未知 `type` **一律报错**（不允许静默忽略）；
//! - `seq` 若出现必须是非负整数；
//! - `data` 里未识别的字段必须被忽略（forward-compat）；
//! - 顶层未知字段同样被忽略（比契约更宽松、不破坏兼容）。

use std::fmt;
use std::str::FromStr;

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::config;
use crate::error::EngineError;

/// 事件类型枚举，覆盖契约 `run_event.fields.type.enum` 的全部 15 个取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EventType {
    /// `text`
    Text,
    /// `thinking`
    Thinking,
    /// `tool_call`
    ToolCall,
    /// `tool_result`
    ToolResult,
    /// `approval`
    Approval,
    /// `todo_updated`
    TodoUpdated,
    /// `usage`
    Usage,
    /// `trace_span`
    TraceSpan,
    /// `knowledge_retrieval`
    KnowledgeRetrieval,
    /// `guardrail_blocked`
    GuardrailBlocked,
    /// `compaction`
    Compaction,
    /// `output_text`
    OutputText,
    /// `cancelled`
    Cancelled,
    /// `done`
    Done,
    /// `error`
    Error,
}

impl EventType {
    /// 全部取值（与契约枚举顺序一致）。
    pub const ALL: [EventType; 15] = [
        Self::Text,
        Self::Thinking,
        Self::ToolCall,
        Self::ToolResult,
        Self::Approval,
        Self::TodoUpdated,
        Self::Usage,
        Self::TraceSpan,
        Self::KnowledgeRetrieval,
        Self::GuardrailBlocked,
        Self::Compaction,
        Self::OutputText,
        Self::Cancelled,
        Self::Done,
        Self::Error,
    ];

    /// 契约里的字符串取值。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Text => config::EVENT_TYPE_TEXT,
            Self::Thinking => config::EVENT_TYPE_THINKING,
            Self::ToolCall => config::EVENT_TYPE_TOOL_CALL,
            Self::ToolResult => config::EVENT_TYPE_TOOL_RESULT,
            Self::Approval => config::EVENT_TYPE_APPROVAL,
            Self::TodoUpdated => config::EVENT_TYPE_TODO_UPDATED,
            Self::Usage => config::EVENT_TYPE_USAGE,
            Self::TraceSpan => config::EVENT_TYPE_TRACE_SPAN,
            Self::KnowledgeRetrieval => config::EVENT_TYPE_KNOWLEDGE_RETRIEVAL,
            Self::GuardrailBlocked => config::EVENT_TYPE_GUARDRAIL_BLOCKED,
            Self::Compaction => config::EVENT_TYPE_COMPACTION,
            Self::OutputText => config::EVENT_TYPE_OUTPUT_TEXT,
            Self::Cancelled => config::EVENT_TYPE_CANCELLED,
            Self::Done => config::EVENT_TYPE_DONE,
            Self::Error => config::EVENT_TYPE_ERROR,
        }
    }

    /// 是否属于 terminal 三类之一（`cancelled` / `done` / `error`）。
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Cancelled | Self::Done | Self::Error)
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventType {
    type Err = EngineError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            config::EVENT_TYPE_TEXT => Ok(Self::Text),
            config::EVENT_TYPE_THINKING => Ok(Self::Thinking),
            config::EVENT_TYPE_TOOL_CALL => Ok(Self::ToolCall),
            config::EVENT_TYPE_TOOL_RESULT => Ok(Self::ToolResult),
            config::EVENT_TYPE_APPROVAL => Ok(Self::Approval),
            config::EVENT_TYPE_TODO_UPDATED => Ok(Self::TodoUpdated),
            config::EVENT_TYPE_USAGE => Ok(Self::Usage),
            config::EVENT_TYPE_TRACE_SPAN => Ok(Self::TraceSpan),
            config::EVENT_TYPE_KNOWLEDGE_RETRIEVAL => Ok(Self::KnowledgeRetrieval),
            config::EVENT_TYPE_GUARDRAIL_BLOCKED => Ok(Self::GuardrailBlocked),
            config::EVENT_TYPE_COMPACTION => Ok(Self::Compaction),
            config::EVENT_TYPE_OUTPUT_TEXT => Ok(Self::OutputText),
            config::EVENT_TYPE_CANCELLED => Ok(Self::Cancelled),
            config::EVENT_TYPE_DONE => Ok(Self::Done),
            config::EVENT_TYPE_ERROR => Ok(Self::Error),
            other => Err(EngineError::UnknownEventType {
                found: other.to_owned(),
            }),
        }
    }
}

impl Serialize for EventType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EventType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(D::Error::custom)
    }
}

/// 校验一段事件 JSON 是否超过 [`config::MAX_EVENT_BYTES`]。
pub fn ensure_event_size(raw: &str) -> Result<(), EngineError> {
    if raw.len() > config::MAX_EVENT_BYTES {
        return Err(EngineError::EventTooLarge {
            bytes: raw.len(),
            limit: config::MAX_EVENT_BYTES,
        });
    }
    Ok(())
}

/// 契约 `run_event` 族事件骨架：`id` / `seq` / `type` / `data`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RunEventWire", into = "RunEventWire")]
pub struct RunEvent {
    /// 事件 id（回退去重依据）。
    pub id: Option<String>,
    /// 单调递增序号；缺省时消费方按到达顺序。
    pub seq: Option<u64>,
    /// 事件类型（契约字段名 `type`）。
    pub r#type: EventType,
    /// 该事件自己的字段；未识别字段被忽略（forward-compat）。
    pub data: Map<String, Value>,
}

impl RunEvent {
    /// 用类型与 data 构造事件。
    pub fn new(event_type: EventType, data: Map<String, Value>) -> Self {
        Self {
            id: None,
            seq: None,
            r#type: event_type,
            data,
        }
    }

    /// 设置 id。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 设置 seq。
    pub fn with_seq(mut self, seq: u64) -> Self {
        self.seq = Some(seq);
        self
    }

    /// 是否为 terminal 类事件（`cancelled` / `done` / `error`）。
    pub const fn is_terminal(&self) -> bool {
        self.r#type.is_terminal()
    }

    /// 读取 data 里的某个字段。
    pub fn data_field(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    /// 从 JSON 文本解析：先查体积上限，再按契约校验。
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        ensure_event_size(raw)?;
        let wire: RunEventWire =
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
}

/// 反序列化用的 wire 形态：区分“没给”与“给了空值”。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RunEventWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<Map<String, Value>>,
}

impl TryFrom<RunEventWire> for RunEvent {
    type Error = EngineError;

    fn try_from(wire: RunEventWire) -> Result<Self, EngineError> {
        let raw_type = wire.r#type.ok_or_else(|| EngineError::MissingField {
            field: config::FIELD_TYPE.to_owned(),
        })?;
        let event_type: EventType = raw_type.parse()?;
        Ok(Self {
            id: wire.id,
            seq: wire.seq,
            r#type: event_type,
            data: wire.data.unwrap_or_default(),
        })
    }
}

impl From<RunEvent> for RunEventWire {
    fn from(event: RunEvent) -> Self {
        Self {
            id: event.id,
            seq: event.seq,
            r#type: Some(event.r#type.as_str().to_owned()),
            data: Some(event.data),
        }
    }
}
