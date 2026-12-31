//! Agent 核心工具包：受控 shell、真实本机 Python、`web_fetch`、Git（只读与审批写操作）、后台作业与任务清单。
//!
//! | 工具 | 审批 | 说明 |
//! | --- | --- | --- |
//! | `shell_exec` | 需要 | 工作区 cwd、超时、取消、输出上限、整棵进程树清理 |
//! | `execute_python` | 需要 | 真实本机 Python 3（非沙箱）：工作区 cwd、最小环境、超时/取消杀进程树、输出上限 |
//! | `todo_write` | 不需要 | 会话级任务清单：整份替换、校验、上限、进程内保留（不跨重启） |
//! | `run_in_background` | 需要 | 真实后台子进程，返回 `job_id` |
//! | `job_kill` | 需要 | 终止本会话某个作业的整棵进程树 |
//! | `job_output` / `job_list` | 不需要 | 读取本会话作业的状态与输出 |
//! | `web_fetch` | 不需要 | http/https GET，SSRF 守卫、重定向、类型/大小/超时/取消 |
//! | `git_status` / `git_diff` | 不需要 | 复用 [`Workspace::git_status`] / [`Workspace::git_diff`] 的只读查询 |
//! | `git_log` | 不需要 | 复用 [`Workspace::git_log`] 的只读历史（limit/path 过滤、安全上限） |
//! | `git_commit` | 需要 | 显式 paths 或 all 暂存并提交；`--no-verify`、禁用 hooks/签名、失败回滚 index |
//! | `git_branch` | 需要 | create/switch/delete 本地分支；禁止删除当前/主分支，固定 git 子命令 |
//! | `git_restore` | 需要 | 按路径恢复或 `confirm=true` 的 `reset --hard`；拒绝越界/敏感路径 |
//!
//! 所有需要审批的工具都由引擎运行时在调用前经过 [`crate::ApprovalGate`]，包括每次
//! `execute_python` 调用（审批文案明确说明 Python 不是沙箱，可访问文件与网络）；工具本身也会在
//! 缺少回合上下文时拒绝执行依赖会话的操作。`new_tool_registry` 只包含上表 14 个新工具；
//! `agent_tool_registry` 再把既有的 5 个工作区文件工具与它们合并，供真正装配 Agent 的调用方
//! 使用（同名工具保留先注册的定义）。

mod args;
pub mod git;
pub mod jobs;
mod process;
pub mod python;
pub mod shell;
pub mod todo;
pub mod web;

use std::sync::Arc;

use crate::ToolRegistry;
use crate::workspace::{self, Workspace};

pub use git::{
    GIT_BRANCH_TOOL, GIT_COMMIT_TOOL, GIT_DIFF_TOOL, GIT_LOG_TOOL, GIT_RESTORE_TOOL,
    GIT_STATUS_TOOL, GitBranchTool, GitCommitTool, GitDiffTool, GitLogTool, GitRestoreTool,
    GitStatusTool,
};
pub use jobs::{
    JOB_KILL_TOOL, JOB_LIST_TOOL, JOB_MAX_OUTPUT_BYTES, JOB_OUTPUT_TOOL, JobKillTool, JobListTool,
    JobManager, JobOutputTool, JobStatus, RUN_IN_BACKGROUND_TOOL, RunInBackgroundTool,
};
pub use python::{
    EXECUTE_PYTHON_DEFAULT_TIMEOUT_MS, EXECUTE_PYTHON_MAX_CODE_BYTES,
    EXECUTE_PYTHON_MAX_STDERR_BYTES, EXECUTE_PYTHON_MAX_STDOUT_BYTES,
    EXECUTE_PYTHON_MAX_TIMEOUT_MS, EXECUTE_PYTHON_TOOL, ExecutePythonTool, PythonInterpreter,
};
pub use shell::{
    SHELL_DEFAULT_TIMEOUT_MS, SHELL_EXEC_TOOL, SHELL_MAX_COMMAND_BYTES, SHELL_MAX_STDERR_BYTES,
    SHELL_MAX_STDOUT_BYTES, SHELL_MAX_TIMEOUT_MS, ShellExecTool,
};
pub use todo::{
    TODO_MAX_CONTENT_BYTES, TODO_MAX_ITEMS, TODO_MAX_SESSIONS, TODO_WRITE_TOOL, TodoItem,
    TodoSnapshot, TodoStatus, TodoStore, TodoSummary, TodoWriteTool,
};
pub use web::{
    WEB_FETCH_DEFAULT_MAX_BYTES, WEB_FETCH_DEFAULT_MAX_REDIRECTS, WEB_FETCH_DEFAULT_TIMEOUT_MS,
    WEB_FETCH_MAX_BODY_BYTES, WEB_FETCH_MAX_TIMEOUT_MS, WEB_FETCH_TOOL, WebFetchConfig,
    WebFetchTool,
};

/// 仅包含本模块 14 个新工具的注册表。
///
/// 审批要求：`shell_exec`、`execute_python`、`run_in_background`、`job_kill`、`git_commit`、
/// `git_branch`、`git_restore` 为 `true`；其余为 `false`（只读或仅影响本会话的观测操作，可由
/// 运行时并行执行）。每次调用都创建独立的
/// [`JobManager`]，所以不同注册表（不同回合）互不共享后台作业；回合结束时运行时调用
/// [`ToolRegistry::finish_turn`] 清理本会话的进程树。`todo_write` 使用进程级
/// [`TodoStore::global`]，因此同一会话跨回合仍保留清单（仅内存，不跨重启）。
pub fn new_tool_registry(workspace: Arc<Workspace>) -> Arc<ToolRegistry> {
    let jobs = Arc::new(JobManager::new());
    let todos = TodoStore::global();
    let mut registry = ToolRegistry::new();
    registry
        .register(ShellExecTool::new(Arc::clone(&workspace)), true)
        .expect("shell_exec tool name must be unique");
    registry
        .register(ExecutePythonTool::new(Arc::clone(&workspace)), true)
        .expect("execute_python tool name must be unique");
    registry
        .register(WebFetchTool::new(), false)
        .expect("web_fetch tool name must be unique");
    registry
        .register(GitStatusTool::new(Arc::clone(&workspace)), false)
        .expect("git_status tool name must be unique");
    registry
        .register(GitDiffTool::new(Arc::clone(&workspace)), false)
        .expect("git_diff tool name must be unique");
    registry
        .register(GitLogTool::new(Arc::clone(&workspace)), false)
        .expect("git_log tool name must be unique");
    registry
        .register(GitCommitTool::new(Arc::clone(&workspace)), true)
        .expect("git_commit tool name must be unique");
    registry
        .register(GitBranchTool::new(Arc::clone(&workspace)), true)
        .expect("git_branch tool name must be unique");
    registry
        .register(GitRestoreTool::new(Arc::clone(&workspace)), true)
        .expect("git_restore tool name must be unique");
    registry
        .register(
            RunInBackgroundTool::new(Arc::clone(&jobs), Arc::clone(&workspace)),
            true,
        )
        .expect("run_in_background tool name must be unique");
    registry
        .register(JobOutputTool::new(Arc::clone(&jobs)), false)
        .expect("job_output tool name must be unique");
    registry
        .register(JobKillTool::new(Arc::clone(&jobs)), true)
        .expect("job_kill tool name must be unique");
    registry
        .register(JobListTool::new(jobs), false)
        .expect("job_list tool name must be unique");
    registry
        .register(TodoWriteTool::new(todos), false)
        .expect("todo_write tool name must be unique");
    Arc::new(registry)
}

/// 装配完整的 Agent 工具注册表：既有 5 个工作区文件工具 + 本模块 14 个新工具。
///
/// 既有工具保留原审批要求（`write_file` / `edit_file` 需要审批）；同名工具只注册一次。
pub fn agent_tool_registry(workspace: Arc<Workspace>) -> Arc<ToolRegistry> {
    let base = workspace::tool_registry(Arc::clone(&workspace));
    let new_tools = new_tool_registry(workspace);
    Arc::new(base.merged_with(&new_tools))
}
