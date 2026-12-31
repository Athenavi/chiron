//! `shell_exec`：经审批后在工作区根（或受守卫的工作区相对 cwd）执行命令。
//!
//! 命令由系统 shell 解释（Windows 为 `cmd.exe /D /C`，其他平台为 `sh -c`），因此模型可以用
//! 常规管道/重定向。工具本身不绕过审批：注册表把 `shell_exec` 标记为需要审批，由引擎运行时
//! 在真正执行前请求 [`crate::ApprovalGate`]；拒绝/编辑/取消均不会启动子进程。
//!
//! 输出分别截断到固定上限并带布尔标记，超时与取消会终止整棵进程树（见 `process` 模块），
//! 错误文案不包含环境变量、绝对工作区路径或子进程环境。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chiron_platform::paths::{is_within, safe_join};
use serde_json::{Map, Value, json};

use crate::workspace::Workspace;
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{optional_string, optional_u64, reject_unknown_arguments, required_string};
use super::process::{ForegroundRun, ManagedChild, OutputLimits, RunStop, run_foreground};

/// 工具名。
pub const SHELL_EXEC_TOOL: &str = "shell_exec";
/// 命令文本最大字节数。
pub const SHELL_MAX_COMMAND_BYTES: usize = 16 * 1024;
/// 默认超时（毫秒）。
pub const SHELL_DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// 最大超时（毫秒）。
pub const SHELL_MAX_TIMEOUT_MS: u64 = 300_000;
/// stdout 捕获上限（字节）。
pub const SHELL_MAX_STDOUT_BYTES: usize = 64 * 1024;
/// stderr 捕获上限（字节）。
pub const SHELL_MAX_STDERR_BYTES: usize = 64 * 1024;

/// 解析并校验工作区相对的 cwd，返回真实的宿主路径与仅含工作区相对路径的展示文本。
///
/// 拒绝空串、绝对路径、`..`、Windows 保留设备名、NUL、不存在/非目录以及经符号链接或目录
/// 联接逃出工作区根的目标。错误文案不回显宿主机绝对路径。
pub(crate) fn resolve_workspace_cwd(
    workspace: &Workspace,
    cwd: Option<&str>,
) -> Result<(PathBuf, String), ToolError> {
    let root = workspace.root();
    let candidate = match cwd {
        None => root.to_path_buf(),
        Some(raw) => {
            if raw.trim().is_empty() {
                return Err(ToolError::new("cwd must not be empty"));
            }
            safe_join(root, raw)
                .map_err(|error| ToolError::new(format!("cwd rejected: {error}")))?
        }
    };
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|_| ToolError::new("cwd does not exist inside the workspace"))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| ToolError::new("cwd does not exist inside the workspace"))?;
    if !metadata.is_dir() {
        return Err(ToolError::new(
            "cwd must be a directory inside the workspace",
        ));
    }
    if !is_within(root, &canonical) {
        return Err(ToolError::new(
            "cwd must stay inside the workspace root (symlinks are not followed outside)",
        ));
    }
    let relative = relative_display(root, &canonical);
    Ok((canonical, relative))
}

fn relative_display(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(Path::new(""));
    let text = relative.to_string_lossy().replace('\\', "/");
    if text.is_empty() {
        ".".to_owned()
    } else {
        text
    }
}

/// 构造系统 shell 命令（不执行）；cwd 必须已通过 [`resolve_workspace_cwd`] 校验。
pub(crate) fn build_shell_command(command: &str, cwd: &Path) -> tokio::process::Command {
    super::process::shell_command(command, cwd)
}

/// 校验命令文本（非空、无 NUL、长度上限）。
pub(crate) fn validate_command(command: &str) -> Result<(), ToolError> {
    if command.trim().is_empty() {
        return Err(ToolError::new("command must not be empty"));
    }
    if command.contains('\0') {
        return Err(ToolError::new("command must not contain NUL bytes"));
    }
    if command.len() > SHELL_MAX_COMMAND_BYTES {
        return Err(ToolError::new(format!(
            "command exceeds the {} byte limit",
            SHELL_MAX_COMMAND_BYTES
        )));
    }
    Ok(())
}

/// 前台 shell 执行工具（需要审批）。
pub struct ShellExecTool {
    workspace: Arc<Workspace>,
}

impl ShellExecTool {
    /// 以给定工作区构造工具；不自动执行任何命令。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        Self { workspace }
    }

    async fn run(
        &self,
        arguments: Map<String, Value>,
        context: &ToolContext,
    ) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["command", "cwd", "timeout_ms"])?;
        let command = required_string(&arguments, "command")?;
        validate_command(&command)?;
        let cwd = optional_string(&arguments, "cwd")?;
        let timeout_ms =
            optional_u64(&arguments, "timeout_ms")?.unwrap_or(SHELL_DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > SHELL_MAX_TIMEOUT_MS {
            return Err(ToolError::new(format!(
                "timeout_ms must be between 1 and {SHELL_MAX_TIMEOUT_MS}"
            )));
        }
        let (resolved_cwd, relative_cwd) = resolve_workspace_cwd(&self.workspace, cwd.as_deref())?;
        let command_line = build_shell_command(&command, &resolved_cwd);
        let child = ManagedChild::spawn(command_line)
            .map_err(|error| ToolError::new(format!("failed to start command: {error}")))?;
        let run = run_foreground(
            child,
            OutputLimits {
                stdout: SHELL_MAX_STDOUT_BYTES,
                stderr: SHELL_MAX_STDERR_BYTES,
            },
            Duration::from_millis(timeout_ms),
            &context.cancel,
        )
        .await;
        match run.stop {
            RunStop::Exited => Ok(render_run(&run, &relative_cwd)),
            RunStop::TimedOut => Err(ToolError::new(format!(
                "command timed out after {timeout_ms} ms; process tree terminated"
            ))),
            RunStop::Cancelled => Err(ToolError::new("command cancelled; process tree terminated")),
        }
    }
}

fn render_run(run: &ForegroundRun, cwd: &str) -> String {
    json!({
        "exit_code": run.exit_code,
        "success": run.exit_code == Some(0),
        "stdout": run.stdout.clone(),
        "stderr": run.stderr.clone(),
        "stdout_truncated": run.stdout_truncated,
        "stderr_truncated": run.stderr_truncated,
        "cwd": cwd,
    })
    .to_string()
}

impl Tool for ShellExecTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SHELL_EXEC_TOOL.to_owned(),
            description: format!(
                "Run a shell command in the local workspace after user approval. The command is executed by the system shell (cmd.exe on Windows, sh on other platforms) in the workspace root or a workspace-relative cwd. Absolute cwd, '..', symlink escapes and Windows reserved device names are rejected. stdin is closed. stdout and stderr are each capped at {} KiB and reported with separate truncation flags; a non-zero exit code is returned in JSON rather than as a tool failure. The command is terminated (including the whole process tree) after timeout_ms (default {}, max {}) or when the turn is cancelled. Do not use for untrusted input; avoid printing secrets.",
                SHELL_MAX_STDOUT_BYTES / 1024,
                SHELL_DEFAULT_TIMEOUT_MS,
                SHELL_MAX_TIMEOUT_MS
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command line to run. Max 16 KiB. Requires user approval."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional directory relative to the workspace root. Defaults to the root."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": SHELL_MAX_TIMEOUT_MS,
                        "description": "Timeout in milliseconds. Defaults to 30000."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("shell_exec requires an active turn context")) })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(self.run(arguments, context))
    }
}
