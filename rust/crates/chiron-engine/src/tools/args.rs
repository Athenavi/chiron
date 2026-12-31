//! 工具参数校验小工具：拒绝未知字段、类型不符与越界值，错误只包含参数名。

use serde_json::{Map, Value};

use crate::ToolError;

/// 拒绝 schema 之外的参数字段。
pub(crate) fn reject_unknown_arguments(
    arguments: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ToolError> {
    for key in arguments.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolError::new(format!("unknown argument: {key}")));
        }
    }
    Ok(())
}

/// 必填字符串参数。
pub(crate) fn required_string(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<String, ToolError> {
    match arguments.get(key) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ToolError::new(format!("argument '{key}' must be a string"))),
        None => Err(ToolError::new(format!("missing required argument '{key}'"))),
    }
}

/// 可选字符串参数；缺失或 `null` 视为未提供。
pub(crate) fn optional_string(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, ToolError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolError::new(format!("argument '{key}' must be a string"))),
    }
}

/// 可选布尔参数。
pub(crate) fn optional_bool(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<Option<bool>, ToolError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::new(format!(
            "argument '{key}' must be a boolean"
        ))),
    }
}

/// 可选无符号整数参数（拒绝负数、小数与字符串）。
pub(crate) fn optional_u64(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<Option<u64>, ToolError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            ToolError::new(format!("argument '{key}' must be a non-negative integer"))
        }),
    }
}
