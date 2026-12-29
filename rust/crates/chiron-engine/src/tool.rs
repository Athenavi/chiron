//! 工具注册与执行抽象。

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value};
use thiserror::Error;

/// 提供给模型的工具描述。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    /// 工具名（与注册名一致）。
    pub name: String,
    /// 给模型看的用途说明。
    pub description: String,
    /// JSON Schema 形式的参数定义。
    pub parameters: Value,
}

/// 工具执行失败；运行时把它转成错误工具结果回灌模型，不终止回合。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ToolError {
    /// 失败原因。
    pub message: String,
}

impl ToolError {
    /// 用失败原因构造。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// 工具执行返回的未来；参数已由运行时解析为 JSON 对象。
pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>>;

/// 可注册、可执行的工具。
pub trait Tool: Send + Sync {
    /// 工具名、说明与参数 schema。
    fn definition(&self) -> ToolDefinition;

    /// 执行一次调用；成功时返回模型可见的结果文本。
    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_>;
}

/// 工具注册失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolRegistryError {
    /// 同名工具已经注册。
    #[error("tool already registered: {name}")]
    DuplicateName {
        /// 重复的工具名。
        name: String,
    },
}

struct ToolEntry {
    tool: Arc<dyn Tool>,
    requires_approval: bool,
}

/// 工具注册表：按名字解析工具与审批要求，并给出稳定顺序的定义列表。
#[derive(Default)]
pub struct ToolRegistry {
    entries: BTreeMap<String, ToolEntry>,
}

impl ToolRegistry {
    /// 新建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册工具；`requires_approval` 为真时，运行时在执行前必须拿到批准的决定。
    pub fn register(
        &mut self,
        tool: impl Tool + 'static,
        requires_approval: bool,
    ) -> Result<(), ToolRegistryError> {
        let name = tool.definition().name;
        if self.entries.contains_key(&name) {
            return Err(ToolRegistryError::DuplicateName { name });
        }
        self.entries.insert(
            name,
            ToolEntry {
                tool: Arc::new(tool),
                requires_approval,
            },
        );
        Ok(())
    }

    /// 全部工具定义，按工具名排序。
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.entries
            .values()
            .map(|entry| entry.tool.definition())
            .collect()
    }

    /// 按名字取工具与“是否需要审批”；未注册返回 `None`。
    pub(crate) fn resolve(&self, name: &str) -> Option<(&dyn Tool, bool)> {
        self.entries
            .get(name)
            .map(|entry| (entry.tool.as_ref(), entry.requires_approval))
    }
}
