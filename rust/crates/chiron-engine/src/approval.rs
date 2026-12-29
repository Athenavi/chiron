//! 契约 `tool_approval` 族：工具审批的**决定**载荷。
//!
//! 对应 `contracts/sse-families.json` → `families.tool_approval`：
//! - `session_id` / `tool_call_id` 必填；
//! - `decision` 与 `approved` 至少有一个（缺字段不得等同于放行）；
//! - `decision` 只能是 `approve` / `reject` / `edit`；
//! - `decision=edit` 必须带 `arguments`，且解析结果是 JSON 对象；
//! - `approved` 必须是布尔（`"true"` 这种字符串不得被当真）；
//! - 未知字段忽略（forward-compat）。

use std::fmt;
use std::str::FromStr;

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::config;
use crate::error::EngineError;

/// 审批决定的三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalDecision {
    /// `approve`
    Approve,
    /// `reject`
    Reject,
    /// `edit`
    Edit,
}

impl ApprovalDecision {
    /// 全部取值（与契约枚举顺序一致）。
    pub const ALL: [ApprovalDecision; 3] = [Self::Approve, Self::Reject, Self::Edit];

    /// 契约里的字符串取值。
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Approve => config::DECISION_APPROVE,
            Self::Reject => config::DECISION_REJECT,
            Self::Edit => config::DECISION_EDIT,
        }
    }
}

impl fmt::Display for ApprovalDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApprovalDecision {
    type Err = EngineError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            config::DECISION_APPROVE => Ok(Self::Approve),
            config::DECISION_REJECT => Ok(Self::Reject),
            config::DECISION_EDIT => Ok(Self::Edit),
            other => Err(EngineError::UnknownApprovalDecision {
                found: other.to_owned(),
            }),
        }
    }
}

impl Serialize for ApprovalDecision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApprovalDecision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(D::Error::custom)
    }
}

/// `decision=edit` 携带的**完整参数对象**。
///
/// 契约里字段类型是字符串（JSON 对象的字符串编码），但规则允许“字符串或已解析对象皆可”，
/// 因此两种形态都接受，统一规范化成 [`Map`]。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalArguments {
    object: Map<String, Value>,
}

impl ApprovalArguments {
    /// 从 JSON 字符串解析（必须是 JSON 对象）。
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        let value: Value =
            serde_json::from_str(raw).map_err(|err| EngineError::ApprovalArgumentsNotObject {
                detail: err.to_string(),
            })?;
        Self::from_value(&value)
    }

    /// 从已解析的 JSON 值规范化（只接受对象）。
    pub fn from_value(value: &Value) -> Result<Self, EngineError> {
        match value {
            Value::Object(object) => Ok(Self {
                object: object.clone(),
            }),
            Value::String(raw) => Self::parse(raw),
            other => Err(EngineError::ApprovalArgumentsNotObject {
                detail: format!("expected a JSON object, got {}", json_kind(other)),
            }),
        }
    }

    /// 规范化后的参数对象。
    pub fn as_object(&self) -> &Map<String, Value> {
        &self.object
    }

    /// 契约主形态：JSON 对象的字符串编码。
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.object).unwrap_or_else(|_| "{}".to_owned())
    }
}

/// JSON 值的类型名，用于错误提示。
fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// 工具审批决定载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ToolApprovalWire", into = "ToolApprovalWire")]
pub struct ToolApproval {
    /// 会话 id（网关据此把决定路由到承载该 run 的引擎实例）。
    pub session_id: String,
    /// 审批票据主键。
    pub tool_call_id: String,
    /// 三态决定。
    pub decision: Option<ApprovalDecision>,
    /// 旧前端兼容位；显式 `false` 与“没发”是两回事。
    pub approved: Option<bool>,
    /// 仅 `decision=edit` 有意义：编辑后的完整参数对象。
    pub arguments: Option<ApprovalArguments>,
    /// 给人看的理由。
    pub reason: Option<String>,
}

impl ToolApproval {
    /// 用 `decision` 构造。
    pub fn with_decision(
        session_id: impl Into<String>,
        tool_call_id: impl Into<String>,
        decision: ApprovalDecision,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            tool_call_id: tool_call_id.into(),
            decision: Some(decision),
            approved: None,
            arguments: None,
            reason: None,
        }
    }

    /// 设置 `reason`。
    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// 设置 `arguments`（`decision=edit` 用）。
    pub fn with_arguments(mut self, arguments: ApprovalArguments) -> Self {
        self.arguments = Some(arguments);
        self
    }

    /// 归一化后的决定：`decision` 优先，缺失时由 `approved` 推导（`true` → approve，`false` → reject）。
    pub fn effective_decision(&self) -> Option<ApprovalDecision> {
        match self.decision {
            Some(decision) => Some(decision),
            None => self.approved.map(|approved| {
                if approved {
                    ApprovalDecision::Approve
                } else {
                    ApprovalDecision::Reject
                }
            }),
        }
    }

    /// `reason` 的落库形态：按 [`config::APPROVAL_REASON_STORAGE_BYTES`] 截断（契约不做长度判罚）。
    pub fn reason_for_storage(&self) -> Option<&str> {
        self.reason
            .as_deref()
            .map(|reason| truncate_utf8_to(reason, config::APPROVAL_REASON_STORAGE_BYTES))
    }

    /// 从 JSON 文本解析（带体积上限检查）。
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        crate::event::ensure_event_size(raw)?;
        let wire: ToolApprovalWire =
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
        crate::event::ensure_event_size(&encoded)?;
        Ok(encoded)
    }
}

/// 按 UTF-8 字符边界截断到 `max_bytes` 字节以内。
pub(crate) fn truncate_utf8_to(reason: &str, max_bytes: usize) -> &str {
    if reason.len() <= max_bytes {
        return reason;
    }
    let mut end = 0;
    for (idx, ch) in reason.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &reason[..end]
}

/// 反序列化用的 wire 形态：显式区分“没给”与“给了”。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ToolApprovalWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    arguments: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl TryFrom<ToolApprovalWire> for ToolApproval {
    type Error = EngineError;

    fn try_from(wire: ToolApprovalWire) -> Result<Self, EngineError> {
        let session_id = require_non_empty(wire.session_id, config::FIELD_SESSION_ID)?;
        let tool_call_id = require_non_empty(wire.tool_call_id, config::FIELD_TOOL_CALL_ID)?;

        let decision = wire
            .decision
            .map(|raw| raw.parse::<ApprovalDecision>())
            .transpose()?;

        if decision.is_none() && wire.approved.is_none() {
            return Err(EngineError::ApprovalDecisionRequired);
        }

        let arguments = wire
            .arguments
            .as_ref()
            .filter(|value| !value.is_null())
            .map(ApprovalArguments::from_value)
            .transpose()?;

        if decision == Some(ApprovalDecision::Edit) && arguments.is_none() {
            return Err(EngineError::ApprovalEditRequiresArguments);
        }

        Ok(Self {
            session_id,
            tool_call_id,
            decision,
            approved: wire.approved,
            arguments,
            reason: wire.reason,
        })
    }
}

impl From<ToolApproval> for ToolApprovalWire {
    fn from(approval: ToolApproval) -> Self {
        Self {
            session_id: Some(approval.session_id),
            tool_call_id: Some(approval.tool_call_id),
            decision: approval
                .decision
                .map(|decision| decision.as_str().to_owned()),
            approved: approval.approved,
            arguments: approval
                .arguments
                .map(|arguments| Value::String(arguments.to_json_string())),
            reason: approval.reason,
        }
    }
}

/// 必填且非空的字符串字段。
fn require_non_empty(value: Option<String>, field: &str) -> Result<String, EngineError> {
    match value {
        None => Err(EngineError::MissingField {
            field: field.to_owned(),
        }),
        Some(text) if text.trim().is_empty() => Err(EngineError::EmptyField {
            field: field.to_owned(),
        }),
        Some(text) => Ok(text),
    }
}
