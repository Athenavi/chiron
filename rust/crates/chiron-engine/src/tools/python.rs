//! `execute_python`：经审批后在本机真实启动 Python 3 执行一段代码。
//!
//! 代码写入每次调用独立的私有临时目录中的 `script.py`，由隔离模式（`-I -X utf8 -B`）的解释器
//! 运行；工作目录是工作区根或经 `resolve_workspace_cwd` 守卫的工作区相对子目录。子进程环境
//! 被清空后只注入最小的系统变量与指向私有目录的 `HOME` / `TEMP`，密钥类变量不会被继承。
//!
//! 这不是沙箱：Python 代码拥有与本进程相同的系统权限，可以读写文件、访问网络。注册表把
//! `execute_python` 标记为需要审批，运行时在启动任何 Python 进程之前请求用户批准，审批文案
//! （工具描述与参数说明）明确写出文件/网络风险。stdout/stderr 分别截断到固定上限，超时或
//! 取消时复用 `process` 模块终止整棵进程树。解释器可通过环境变量 `CHIRON_PYTHON` 指定，
//! 未指定时在 PATH 中查找 `python.exe` / `python3.exe` / `py -3`（Windows）或 `python3` /
//! `python`（其他平台）；找不到时返回明确的“Python 不可用”错误，绝不伪造执行结果。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::workspace::Workspace;
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{optional_string, optional_u64, reject_unknown_arguments, required_string};
#[cfg(windows)]
use super::process::CREATE_SUSPENDED;
use super::process::{ForegroundRun, ManagedChild, OutputLimits, RunStop, run_foreground};
use super::shell::resolve_workspace_cwd;

/// 工具名。
pub const EXECUTE_PYTHON_TOOL: &str = "execute_python";
/// 代码文本最大字节数（64 KiB）。
pub const EXECUTE_PYTHON_MAX_CODE_BYTES: usize = 64 * 1024;
/// 默认超时（毫秒）。
pub const EXECUTE_PYTHON_DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// 最大超时（毫秒）。
pub const EXECUTE_PYTHON_MAX_TIMEOUT_MS: u64 = 300_000;
/// stdout 捕获上限（字节）。
pub const EXECUTE_PYTHON_MAX_STDOUT_BYTES: usize = 64 * 1024;
/// stderr 捕获上限（字节）。
pub const EXECUTE_PYTHON_MAX_STDERR_BYTES: usize = 64 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// 一个候选 Python 解释器：可执行文件名（或绝对路径）加前缀参数。
///
/// 例如 `PythonInterpreter::new("py.exe").with_prefix_args(&["-3"])` 表示 `py.exe -3`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonInterpreter {
    /// 可执行文件名（在 PATH 中查找）或绝对路径。
    pub program: String,
    /// 在 Python 自身的参数之前传入的参数（如 `-3`）。
    pub prefix_args: Vec<String>,
}

impl PythonInterpreter {
    /// 用可执行文件名/绝对路径构造，无前缀参数。
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            prefix_args: Vec::new(),
        }
    }

    /// 追加前缀参数（例如 `py.exe` 的 `-3`）。
    pub fn with_prefix_args(mut self, args: &[&str]) -> Self {
        self.prefix_args = args.iter().map(|arg| (*arg).to_owned()).collect();
        self
    }
}

/// 默认候选：`CHIRON_PYTHON` 优先（显式配置后不再回退，避免静默换解释器）；否则按平台查找。
fn default_interpreters() -> (Vec<PythonInterpreter>, bool) {
    if let Some(value) = std::env::var_os("CHIRON_PYTHON") {
        let text = value.to_string_lossy();
        let trimmed = text.trim().trim_matches('"');
        if !trimmed.is_empty() {
            return (vec![PythonInterpreter::new(trimmed)], true);
        }
    }

    #[cfg(windows)]
    {
        let mut candidates = vec![
            PythonInterpreter::new("python.exe"),
            PythonInterpreter::new("python3.exe"),
            PythonInterpreter::new("py.exe").with_prefix_args(&["-3"]),
        ];
        // `py.exe` 通常位于 Windows 目录；即使 PATH 被精简也能探测到。
        if let Some(root) = std::env::var_os("SystemRoot") {
            let launcher = Path::new(&root).join("py.exe");
            if launcher.is_file() {
                candidates.push(
                    PythonInterpreter::new(launcher.to_string_lossy().into_owned())
                        .with_prefix_args(&["-3"]),
                );
            }
        }
        (candidates, false)
    }
    #[cfg(not(windows))]
    {
        (
            vec![
                PythonInterpreter::new("python3"),
                PythonInterpreter::new("python"),
            ],
            false,
        )
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

/// 把候选名解析为真实文件：绝对路径直接检查；裸名字在父进程 PATH 中查找（Windows 额外支持 PATHEXT）。
fn resolve_program(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.is_absolute() {
        return is_executable_file(path).then(|| path.to_path_buf());
    }
    if program.contains('/') || program.contains('\\') {
        // 相对路径会相对于稍后的子进程 cwd 解析，含义不明确，拒绝。
        return None;
    }
    let search = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&search) {
        let direct = directory.join(program);
        if is_executable_file(&direct) {
            return Some(direct);
        }
        #[cfg(windows)]
        if path.extension().is_none() {
            let extensions = std::env::var_os("PATHEXT")
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned());
            for extension in extensions.split(';') {
                let extension = extension.trim();
                if extension.is_empty() {
                    continue;
                }
                let candidate = directory.join(format!("{program}{extension}"));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

struct ResolvedInterpreter {
    program: PathBuf,
    prefix_args: Vec<String>,
}

/// 候选是否真的能作为 Python 3 运行（排除 Store 别名/损坏安装/仅 Python 2）。
///
/// 探测只运行固定源码，不执行用户代码；`-I` 让探测忽略 `PYTHON*` 环境变量。
fn interpreter_is_usable(interpreter: &ResolvedInterpreter) -> bool {
    let mut command = std::process::Command::new(&interpreter.program);
    command
        .args(&interpreter.prefix_args)
        .args([
            "-I",
            "-X",
            "utf8",
            "-B",
            "-c",
            "import sys; raise SystemExit(0 if sys.version_info[0] >= 3 else 1)",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.status().is_ok_and(|status| status.success())
}

fn resolve_interpreter(
    interpreters: &[PythonInterpreter],
    explicit: bool,
) -> Result<ResolvedInterpreter, ToolError> {
    for candidate in interpreters {
        let Some(program) = resolve_program(&candidate.program) else {
            continue;
        };
        let resolved = ResolvedInterpreter {
            program,
            prefix_args: candidate.prefix_args.clone(),
        };
        if interpreter_is_usable(&resolved) {
            return Ok(resolved);
        }
    }
    let message = if explicit {
        "Python interpreter unavailable: the interpreter configured by CHIRON_PYTHON was not found or is not a working Python 3"
            .to_owned()
    } else {
        "Python interpreter unavailable: no working Python 3 was found (looked for python.exe / python3.exe / py -3 on Windows, or python3 / python on PATH). Install Python 3 or set CHIRON_PYTHON to the interpreter path."
            .to_owned()
    };
    Err(ToolError::new(message))
}

/// 每次调用独立的私有目录（脚本 + HOME + TMP）；释放时递归删除。
struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    fn create() -> Result<Self, ToolError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let seq = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!(
                "chiron-python-{}-{}-{}",
                std::process::id(),
                seq,
                nanos
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let prepared = std::fs::create_dir_all(path.join("home"))
                        .and_then(|_| std::fs::create_dir_all(path.join("tmp")));
                    if let Err(error) = prepared {
                        let _ = std::fs::remove_dir_all(&path);
                        return Err(ToolError::new(format!(
                            "failed to prepare the temporary Python directory: {error}"
                        )));
                    }
                    return Ok(Self { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(ToolError::new(format!(
                        "failed to create the temporary Python directory: {error}"
                    )));
                }
            }
        }
        Err(ToolError::new(
            "failed to create a unique temporary directory for Python",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 构造 Python 子进程命令（不执行）：最小环境、工作区 cwd、无 stdin、管道 stdout/stderr。
fn build_python_command(
    interpreter: &ResolvedInterpreter,
    script: &Path,
    cwd: &Path,
    home: &Path,
    temp: &Path,
) -> tokio::process::Command {
    let mut command = std::process::Command::new(&interpreter.program);
    command
        .args(&interpreter.prefix_args)
        .args(["-I", "-X", "utf8", "-B"])
        .arg(script)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.env_clear();

    #[cfg(windows)]
    {
        for key in ["SystemRoot", "windir", "SystemDrive"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let system_root = std::env::var_os("SystemRoot")
            .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
        let mut paths: Vec<PathBuf> = vec![
            Path::new(&system_root).join("System32"),
            PathBuf::from(system_root.clone()),
        ];
        if let Some(parent) = interpreter.program.parent() {
            paths.push(parent.to_path_buf());
        }
        if let Ok(joined) = std::env::join_paths(&paths) {
            command.env("PATH", joined);
        }
        command.env("HOME", home);
        command.env("TEMP", temp);
        command.env("TMP", temp);
    }
    #[cfg(not(windows))]
    {
        command.env("PATH", "/usr/local/bin:/usr/bin:/bin");
        command.env("HOME", home);
        command.env("TMPDIR", temp);
        command.env("LANG", "C.UTF-8");
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 先挂起启动：ManagedChild 将其加入 Job 后才恢复执行。
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    tokio::process::Command::from(command)
}

fn validate_code(code: &str) -> Result<(), ToolError> {
    if code.trim().is_empty() {
        return Err(ToolError::new("code must not be empty"));
    }
    if code.contains('\0') {
        return Err(ToolError::new("code must not contain NUL bytes"));
    }
    if code.len() > EXECUTE_PYTHON_MAX_CODE_BYTES {
        return Err(ToolError::new(format!(
            "code exceeds the {} byte limit",
            EXECUTE_PYTHON_MAX_CODE_BYTES
        )));
    }
    Ok(())
}

fn render_run(run: &ForegroundRun, cwd: &str, timeout_ms: u64) -> String {
    json!({
        "exit_code": run.exit_code,
        "success": run.exit_code == Some(0),
        "stdout": run.stdout.clone(),
        "stderr": run.stderr.clone(),
        "stdout_truncated": run.stdout_truncated,
        "stderr_truncated": run.stderr_truncated,
        "truncated": run.stdout_truncated || run.stderr_truncated,
        "stdout_limit_bytes": EXECUTE_PYTHON_MAX_STDOUT_BYTES,
        "stderr_limit_bytes": EXECUTE_PYTHON_MAX_STDERR_BYTES,
        "cwd": cwd,
        "timeout_ms": timeout_ms,
    })
    .to_string()
}

/// 真实本机 Python 3 执行工具（需要审批；不是沙箱）。
pub struct ExecutePythonTool {
    workspace: Arc<Workspace>,
    interpreters: Vec<PythonInterpreter>,
    explicit: bool,
}

impl ExecutePythonTool {
    /// 使用默认候选（`CHIRON_PYTHON` 或平台查找）构造；不在构造时启动任何进程。
    pub fn new(workspace: Arc<Workspace>) -> Self {
        let (interpreters, explicit) = default_interpreters();
        Self {
            workspace,
            interpreters,
            explicit,
        }
    }

    /// 使用给定的解释器候选构造（测试与自定义装配用）。
    pub fn with_interpreters(
        workspace: Arc<Workspace>,
        interpreters: Vec<PythonInterpreter>,
    ) -> Self {
        Self {
            workspace,
            interpreters,
            explicit: false,
        }
    }

    async fn run(
        &self,
        arguments: Map<String, Value>,
        context: &ToolContext,
    ) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["code", "cwd", "timeout_ms"])?;
        let code = required_string(&arguments, "code")?;
        validate_code(&code)?;
        let cwd = optional_string(&arguments, "cwd")?;
        let timeout_ms =
            optional_u64(&arguments, "timeout_ms")?.unwrap_or(EXECUTE_PYTHON_DEFAULT_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > EXECUTE_PYTHON_MAX_TIMEOUT_MS {
            return Err(ToolError::new(format!(
                "timeout_ms must be between 1 and {EXECUTE_PYTHON_MAX_TIMEOUT_MS}"
            )));
        }
        let (resolved_cwd, relative_cwd) = resolve_workspace_cwd(&self.workspace, cwd.as_deref())?;
        let interpreter = resolve_interpreter(&self.interpreters, self.explicit)?;

        let directory = PrivateDir::create()?;
        let home = directory.path().join("home");
        let temp = directory.path().join("tmp");
        let script = directory.path().join("script.py");
        std::fs::write(&script, code.as_bytes())
            .map_err(|error| ToolError::new(format!("failed to write Python script: {error}")))?;

        let command = build_python_command(&interpreter, &script, &resolved_cwd, &home, &temp);
        let child = ManagedChild::spawn(command).map_err(|error| {
            ToolError::new(format!(
                "Python interpreter unavailable: failed to start interpreter: {error}"
            ))
        })?;
        let run = run_foreground(
            child,
            OutputLimits {
                stdout: EXECUTE_PYTHON_MAX_STDOUT_BYTES,
                stderr: EXECUTE_PYTHON_MAX_STDERR_BYTES,
            },
            Duration::from_millis(timeout_ms),
            &context.cancel,
        )
        .await;
        match run.stop {
            RunStop::Exited => Ok(render_run(&run, &relative_cwd, timeout_ms)),
            RunStop::TimedOut => Err(ToolError::new(format!(
                "python code timed out after {timeout_ms} ms; process tree terminated"
            ))),
            RunStop::Cancelled => Err(ToolError::new(
                "python code cancelled; process tree terminated",
            )),
        }
    }
}

impl Tool for ExecutePythonTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: EXECUTE_PYTHON_TOOL.to_owned(),
            description: format!(
                "Run a real Python 3 script on the local machine after explicit user approval. This is NOT a sandbox: the code runs with the same operating-system permissions as Chiron and can read or modify files and access the network. Approval is requested before any Python process starts. The script is written to a private temporary directory and executed by an isolated interpreter (-I -X utf8 -B) with the working directory set to the workspace root or a workspace-relative cwd. Because of -I, neither the workspace nor the script directory is on sys.path automatically; add sys.path entries explicitly if the script imports workspace modules. Only a minimal environment is passed (system PATH plus private HOME/TEMP in the temporary directory); API keys and other parent environment variables are not inherited. stdout and stderr are each capped at {} KiB with truncation flags. The whole process tree is terminated after timeout_ms (default {}, max {}) or when the turn is cancelled. Returns JSON with exit_code, success, stdout, stderr and truncation flags; a non-zero exit code is returned in JSON rather than as a tool failure.",
                EXECUTE_PYTHON_MAX_STDOUT_BYTES / 1024,
                EXECUTE_PYTHON_DEFAULT_TIMEOUT_MS,
                EXECUTE_PYTHON_MAX_TIMEOUT_MS
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Python 3 source code to execute (max 64 KiB). Runs on the local machine with user permissions, so it can access files and the network after approval."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional directory relative to the workspace root. Absolute paths, '..' and symlink escapes are rejected. Defaults to the workspace root."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": EXECUTE_PYTHON_MAX_TIMEOUT_MS,
                        "description": "Timeout in milliseconds. Defaults to 30000; on timeout the process tree is terminated."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async {
            Err(ToolError::new(
                "execute_python requires an active turn context",
            ))
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(self.run(arguments, context))
    }
}
