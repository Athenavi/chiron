//! 只读 Git 工具：`git_status` 与 `git_diff`。
//!
//! 两者都复用 [`Workspace::git_status`] / [`Workspace::git_diff`] 的受控实现：固定系统 git
//! 可执行文件与参数、不经过 shell、禁用外部 diff/textconv 与可选锁、限制输出大小与耗时，
//! 不提供任何写操作。这里只负责 JSON 参数校验与结果编码，不复制 Git 逻辑。

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::workspace::Workspace;
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{optional_bool, reject_unknown_arguments};

/// 工具名。
pub const GIT_STATUS_TOOL: &str = "git_status";
/// 工具名。
pub const GIT_DIFF_TOOL: &str = "git_diff";

/// 只读查看工作区仓库状态。
pub struct GitStatusTool {
    workspace: Arc<Workspace>,
}

impl GitStatusTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitStatusTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_STATUS_TOOL.to_owned(),
            description: "Read-only git status of the workspace repository. The workspace root must itself be the repository top level. Returns JSON with the current branch, HEAD commit, detached flag, clean flag, changed entries (status, workspace-relative path, untracked/conflicted flags) and a truncated flag. Never writes to the repository. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &[])?;
            tokio::task::spawn_blocking(move || {
                let status = workspace
                    .git_status()
                    .map_err(|error| ToolError::new(format!("git_status failed: {error}")))?;
                serde_json::to_string(&status).map_err(|error| {
                    ToolError::new(format!("failed to encode git status: {error}"))
                })
            })
            .await
            .map_err(|_| ToolError::new("git_status task failed"))?
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        _context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        self.execute(arguments)
    }
}

/// 只读查看工作区仓库差异。
pub struct GitDiffTool {
    workspace: Arc<Workspace>,
}

impl GitDiffTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitDiffTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_DIFF_TOOL.to_owned(),
            description: "Read-only unified git diff of the workspace repository. By default returns unstaged changes relative to the index; set staged=true for the index relative to HEAD. The workspace root must be the repository top level. Returns JSON with staged, diff, bytes and the output limit. Oversized diffs fail instead of being truncated. Never writes to the repository. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "staged": {
                        "type": "boolean",
                        "description": "Return staged (index) changes when true; unstaged changes otherwise. Defaults to false."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["staged"])?;
            let staged = optional_bool(&arguments, "staged")?.unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                let diff = workspace
                    .git_diff(staged)
                    .map_err(|error| ToolError::new(format!("git_diff failed: {error}")))?;
                serde_json::to_string(&diff)
                    .map_err(|error| ToolError::new(format!("failed to encode git diff: {error}")))
            })
            .await
            .map_err(|_| ToolError::new("git_diff task failed"))?
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        _context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        self.execute(arguments)
    }
}
