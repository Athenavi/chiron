//! Git 工具：只读的 `git_status` / `git_diff` / `git_log`，以及需要审批的写工具
//! `git_commit` / `git_branch` / `git_restore`。
//!
//! 全部复用 [`Workspace`] 的受控实现：固定系统 git 可执行文件与参数、不经过 shell、禁用外部
//! diff/textconv、可选锁、hooks 与签名、限制输出大小与耗时。这里只负责 JSON 参数校验与结果
//! 编码，不复制 Git 逻辑。写工具的审批由运行时在调用前通过 [`crate::ApprovalGate`] 完成。

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::workspace::{GitBranchAction, GitRestoreAction, Workspace};
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{
    optional_bool, optional_string, optional_u64, reject_unknown_arguments, required_string,
};

/// 工具名。
pub const GIT_STATUS_TOOL: &str = "git_status";
/// 工具名。
pub const GIT_DIFF_TOOL: &str = "git_diff";
/// 工具名。
pub const GIT_LOG_TOOL: &str = "git_log";
/// 工具名。
pub const GIT_COMMIT_TOOL: &str = "git_commit";
/// 工具名。
pub const GIT_BRANCH_TOOL: &str = "git_branch";
/// 工具名。
pub const GIT_RESTORE_TOOL: &str = "git_restore";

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

/// 只读查看工作区仓库的提交历史。
pub struct GitLogTool {
    workspace: Arc<Workspace>,
}

impl GitLogTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitLogTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_LOG_TOOL.to_owned(),
            description: "Read-only git history of the workspace repository. The workspace root must itself be the repository top level. Returns JSON with the requested limit, optional path filter, commits from newest to oldest (full and short hash, author, email, author date, subject) and a truncated flag. `limit` is 1-100 (default 20). `path` is an optional workspace-relative file or directory filter; paths outside the workspace, sensitive paths and symlinks are rejected, and sensitive files are excluded from the history. Never writes to the repository and never runs hooks or external diff. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of commits to return (1-100). Defaults to 20."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional workspace-relative file or directory used to filter history. Sensitive paths are rejected."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["limit", "path"])?;
            let limit = optional_u64(&arguments, "limit")?
                .map(|value| usize::try_from(value).unwrap_or(usize::MAX));
            let path = optional_string(&arguments, "path")?;
            tokio::task::spawn_blocking(move || {
                let log = workspace
                    .git_log(limit, path.as_deref())
                    .map_err(|error| ToolError::new(format!("git_log failed: {error}")))?;
                serde_json::to_string(&log)
                    .map_err(|error| ToolError::new(format!("failed to encode git log: {error}")))
            })
            .await
            .map_err(|_| ToolError::new("git_log task failed"))?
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

/// 在真实工作区仓库中显式暂存并提交（需要审批）。
pub struct GitCommitTool {
    workspace: Arc<Workspace>,
}

impl GitCommitTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitCommitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_COMMIT_TOOL.to_owned(),
            description: "Stage and commit changes in the real workspace git repository. Requires approval. You must explicitly provide either a non-empty `paths` array of workspace-relative files/directories to stage, or `all: true` to stage every non-sensitive change; providing neither or both is rejected. Runs fixed `git add -A -- <paths>` (sensitive paths are excluded and never staged) and `git commit --no-verify --no-gpg-sign -m <message>`. The commit includes the entire current index, including changes that were already staged before the call; if any sensitive path is staged, the commit is refused. Hooks are skipped (--no-verify plus a disabled hooks path) and commit signing is disabled. Global/system git config is ignored, so a commit identity (user.name/user.email) must be configured in the repository's local config (or via GIT_AUTHOR_*/GIT_COMMITTER_* environment variables). `message` must be non-empty, at most 4096 bytes, and contain no control characters other than newline and tab. On any failure the git index is restored to its previous state; dangling objects may remain. Returns JSON with commit hash, short hash, subject, current branch, committed files and hooks_skipped=true. No shell, no network, no credentials.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "message": {
                        "type": "string",
                        "description": "Commit message. Must be non-empty, at most 4096 bytes, and contain no control characters other than newline and tab."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Explicit workspace-relative files or directories to stage (at most 100). Required unless all=true. Paths outside the workspace, sensitive paths and symlinks are rejected."
                    },
                    "all": {
                        "type": "boolean",
                        "description": "When true, stage all non-sensitive changes in the workspace repository. Cannot be combined with a non-empty paths list. Defaults to false."
                    }
                },
                "required": ["message"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["message", "paths", "all"])?;
            let message = required_string(&arguments, "message")?;
            let paths = optional_string_array(&arguments, "paths")?;
            let all = optional_bool(&arguments, "all")?.unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                let result = workspace
                    .git_commit(&message, paths.as_deref(), all)
                    .map_err(|error| ToolError::new(format!("git_commit failed: {error}")))?;
                serde_json::to_string(&result).map_err(|error| {
                    ToolError::new(format!("failed to encode git commit: {error}"))
                })
            })
            .await
            .map_err(|_| ToolError::new("git_commit task failed"))?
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

/// 创建、切换或删除本地分支（需要审批）。
pub struct GitBranchTool {
    workspace: Arc<Workspace>,
}

impl GitBranchTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitBranchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_BRANCH_TOOL.to_owned(),
            description: "Create, switch or delete a local branch in the real workspace git repository. Requires approval. `action` must be 'create' (git branch <name>, does not switch), 'switch' (git switch --no-guess <name>) or 'delete' (git branch -d <name>, safe delete only). `name` must be a plain local branch name; option-like, malformed and special names are rejected. Deleting the current branch or a primary branch (main/master) is refused. Runs only fixed git subcommands without a shell, never runs arbitrary commands, and hooks are disabled. Returns JSON with the action, branch, previous and current branch and a deleted flag. No network, no credentials.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "switch", "delete"],
                        "description": "Operation to perform: create, switch or delete."
                    },
                    "name": {
                        "type": "string",
                        "description": "Local branch name. Must be a valid, non-option-like branch name."
                    }
                },
                "required": ["action", "name"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["action", "name"])?;
            let action = required_string(&arguments, "action")?;
            let name = required_string(&arguments, "name")?;
            let action = match action.as_str() {
                "create" => GitBranchAction::Create,
                "switch" => GitBranchAction::Switch,
                "delete" => GitBranchAction::Delete,
                _ => {
                    return Err(ToolError::new(
                        "argument 'action' must be one of 'create', 'switch' or 'delete'",
                    ));
                }
            };
            tokio::task::spawn_blocking(move || {
                let result = workspace
                    .git_branch(action, &name)
                    .map_err(|error| ToolError::new(format!("git_branch failed: {error}")))?;
                serde_json::to_string(&result).map_err(|error| {
                    ToolError::new(format!("failed to encode git branch: {error}"))
                })
            })
            .await
            .map_err(|_| ToolError::new("git_branch task failed"))?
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

/// 恢复工作区文件或执行需要二次确认的 `reset --hard`（需要审批）。
pub struct GitRestoreTool {
    workspace: Arc<Workspace>,
}

impl GitRestoreTool {
    /// 以给定工作区构造工具。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }
}

impl Tool for GitRestoreTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: GIT_RESTORE_TOOL.to_owned(),
            description: "Restore workspace files or discard all uncommitted tracked changes in the real workspace git repository. Requires approval. `action` must be 'restore' or 'reset_hard'. For 'restore', a non-empty `paths` array is required: each path is workspace-relative and is restored in both index and working tree from `commit` (optional, default HEAD; only 'HEAD' or a 4-40 character hexadecimal commit id). Sensitive paths and symlinks are rejected, and a path whose target tree contains sensitive files is refused. For 'reset_hard', `confirm: true` is required, `paths` must be omitted, and the repository must not track any sensitive path; it discards all uncommitted tracked changes and does not remove unrelated untracked files. On failure the index is restored from a snapshot, but already-written working tree files cannot be rolled back. Runs only fixed git subcommands without a shell and with hooks disabled. Returns JSON with the action, resolved commit, restored paths and reset flag. No network, no credentials.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["restore", "reset_hard"],
                        "description": "restore: restore the listed paths from a commit. reset_hard: discard all uncommitted tracked changes (requires confirm=true)."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Required for action=restore: workspace-relative files or directories to restore (at most 100). Must be omitted for reset_hard."
                    },
                    "commit": {
                        "type": "string",
                        "description": "Commit to restore from: 'HEAD' or a 4-40 character hexadecimal commit id. Defaults to HEAD."
                    },
                    "confirm": {
                        "type": "boolean",
                        "description": "Must be true for action=reset_hard; it explicitly confirms discarding all uncommitted tracked changes."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let workspace = Arc::clone(&self.workspace);
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["action", "paths", "commit", "confirm"])?;
            let action = required_string(&arguments, "action")?;
            let paths = optional_string_array(&arguments, "paths")?;
            let commit = optional_string(&arguments, "commit")?;
            let confirm = optional_bool(&arguments, "confirm")?.unwrap_or(false);
            let action = match action.as_str() {
                "restore" => GitRestoreAction::Restore,
                "reset_hard" => GitRestoreAction::ResetHard,
                _ => {
                    return Err(ToolError::new(
                        "argument 'action' must be one of 'restore' or 'reset_hard'",
                    ));
                }
            };
            tokio::task::spawn_blocking(move || {
                let result = workspace
                    .git_restore(action, paths.as_deref(), commit.as_deref(), confirm)
                    .map_err(|error| ToolError::new(format!("git_restore failed: {error}")))?;
                serde_json::to_string(&result).map_err(|error| {
                    ToolError::new(format!("failed to encode git restore: {error}"))
                })
            })
            .await
            .map_err(|_| ToolError::new("git_restore task failed"))?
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

/// 可选字符串数组参数；缺失或 `null` 视为未提供，非数组或含非字符串元素时报错。
fn optional_string_array(
    arguments: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, ToolError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_owned).ok_or_else(|| {
                    ToolError::new(format!("argument '{key}' must be an array of strings"))
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(ToolError::new(format!(
            "argument '{key}' must be an array of strings"
        ))),
    }
}
