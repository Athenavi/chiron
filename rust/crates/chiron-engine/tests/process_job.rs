//! 进程树安全回归：`shell_exec` / `execute_python` / 后台作业在 Windows 上必须以挂起状态启动，
//! 加入 kill-on-close Job Object 后才恢复执行；超时、取消、正常退出、`job_kill` 与回合结束都
//! 必须清理整棵进程树。
//!
//! 用例使用真实 PowerShell 与真实 Python（`subprocess`）启动长寿命孙进程，并用 PID 存活检查
//! 与“心跳 marker”（孙进程持续重写文件）双重验证没有残留：只要孙进程仍存活，删除 marker 后
//! 它会在 150ms 内被重新写出。测试不访问外网；Python 用例依赖本机可用的 Python 3。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chiron_engine::tools::{
    ExecutePythonTool, JobKillTool, JobListTool, JobManager, JobOutputTool, RunInBackgroundTool,
    ShellExecTool,
};
use chiron_engine::workspace::Workspace;
use chiron_engine::{CancelHandle, Tool, ToolContext, ToolError};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// 临时工作区与调用辅助
// ---------------------------------------------------------------------------

struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-engine-process-job-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp tree");
        Self { path }
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn fixture(label: &str) -> (TempTree, PathBuf, Arc<Workspace>) {
    let tree = TempTree::new(label);
    let root = tree.path.join("workspace");
    fs::create_dir_all(&root).expect("create workspace root");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open workspace"));
    (tree, root, workspace)
}

fn unique_session(label: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "process-job-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

async fn execute(
    tool: &dyn Tool,
    session: &str,
    turn: &str,
    arguments: Value,
    cancel: CancelHandle,
) -> Result<String, ToolError> {
    let context = ToolContext::new(session, turn, cancel);
    tool.execute_with_context(
        arguments.as_object().expect("arguments object").clone(),
        &context,
    )
    .await
}

async fn call_tool(tool: &dyn Tool, session: &str, arguments: Value) -> Result<String, ToolError> {
    execute(
        tool,
        session,
        "turn-process-job",
        arguments,
        CancelHandle::new(),
    )
    .await
}

async fn run_tool(
    tool: Arc<dyn Tool>,
    session: &str,
    turn: &str,
    arguments: Value,
    cancel: CancelHandle,
) -> Result<String, ToolError> {
    execute(tool.as_ref(), session, turn, arguments, cancel).await
}

async fn wait_for_path(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn wait_for_pid(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if pid != 0 {
                    return pid;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "pid file {} was not written",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 258;
    // SAFETY: 句柄只在本函数内使用并立即关闭；进程仍运行则等待超时，退出则已 signaled。
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // PID 不存在（ERROR_INVALID_PARAMETER）视为已退出；无权限时保守视为仍存活。
            return std::io::Error::last_os_error().raw_os_error() != Some(87);
        }
        let wait = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        wait == WAIT_TIMEOUT
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

async fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 删除心跳 marker 后观察超过 6 个心跳周期（每个 150ms）；孙进程若仍存活会立刻重新写出。
async fn assert_marker_stays_gone(marker: &Path) {
    let _ = fs::remove_file(marker);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(
        !marker.exists(),
        "a grandchild process survived and kept writing {}",
        marker.display()
    );
}

// ---------------------------------------------------------------------------
// 真实 Python 孙进程辅助（execute_python 会把代码复制到私有目录，因此脚本放工作区）
// ---------------------------------------------------------------------------

const PY_GRANDCHILD: &str = r#"import pathlib
import time

marker = pathlib.Path("py-survivor.txt")
while True:
    try:
        marker.write_text("survived", encoding="utf-8")
    except OSError:
        pass
    time.sleep(0.15)
"#;

const PY_LAUNCHER: &str = r#"import pathlib
import subprocess
import sys
import time

child = subprocess.Popen([sys.executable, "py_grandchild.py"])
pathlib.Path("py-grandchild.pid").write_text(str(child.pid), encoding="utf-8")
print("parent-started", flush=True)
time.sleep(30)
"#;

const PY_LAUNCHER_EXIT: &str = r#"import pathlib
import subprocess
import sys

child = subprocess.Popen([sys.executable, "py_grandchild.py"])
pathlib.Path("py-grandchild.pid").write_text(str(child.pid), encoding="utf-8")
print("parent-done", flush=True)
"#;

fn write_python_helpers(root: &Path) {
    fs::write(root.join("py_grandchild.py"), PY_GRANDCHILD).expect("write python grandchild");
    fs::write(root.join("py_launcher.py"), PY_LAUNCHER).expect("write python launcher");
    fs::write(root.join("py_launcher_exit.py"), PY_LAUNCHER_EXIT)
        .expect("write python launcher exit");
}

fn python_tree_code(exit_immediately: bool) -> &'static str {
    if exit_immediately {
        "import subprocess, sys; subprocess.run([sys.executable, 'py_launcher_exit.py'], check=True)"
    } else {
        "import subprocess, sys; subprocess.run([sys.executable, 'py_launcher.py'], check=True)"
    }
}

// ---------------------------------------------------------------------------
// 普通命令：stdout / stderr / exit_code 行为不变
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_shell_keeps_stdout_stderr_and_exit_code() {
    let (_tree, _root, workspace) = fixture("basic");
    let tool = ShellExecTool::new(workspace);
    let command = if cfg!(windows) {
        "echo normal-out & echo normal-err 1>&2 & exit /b 7"
    } else {
        "printf 'normal-out\\n'; printf 'normal-err\\n' >&2; exit 7"
    };
    let output = call_tool(
        &tool,
        &unique_session("basic"),
        json!({ "command": command }),
    )
    .await
    .expect("ordinary shell command must run");
    let value: Value = serde_json::from_str(&output).expect("shell output is JSON");
    assert_eq!(value["exit_code"], 7, "{value}");
    assert_eq!(value["success"], false, "{value}");
    assert!(
        value["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("normal-out"),
        "{value}"
    );
    assert!(
        !value["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("normal-err"),
        "stderr must not leak into stdout: {value}"
    );
    assert!(
        value["stderr"]
            .as_str()
            .unwrap_or_default()
            .contains("normal-err"),
        "{value}"
    );
    assert_eq!(value["stdout_truncated"], false, "{value}");
    assert_eq!(value["stderr_truncated"], false, "{value}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_background_job_repeated_kill_and_turn_end_keep_exited_status() {
    let (_tree, _root, workspace) = fixture("finished-job");
    let manager = Arc::new(JobManager::new());
    let run = RunInBackgroundTool::new(Arc::clone(&manager), Arc::clone(&workspace));
    let output = JobOutputTool::new(Arc::clone(&manager));
    let kill = JobKillTool::new(Arc::clone(&manager));
    let list = JobListTool::new(Arc::clone(&manager));
    let session = unique_session("finished-job");

    let started: Value = serde_json::from_str(
        &call_tool(&run, &session, json!({ "command": "echo finished" }))
            .await
            .expect("background job must start"),
    )
    .expect("start JSON");
    let job_id = started["job_id"].as_str().expect("job id").to_owned();

    let deadline = Instant::now() + Duration::from_secs(10);
    let finished = loop {
        let value: Value = serde_json::from_str(
            &call_tool(&output, &session, json!({ "job_id": job_id.as_str() }))
                .await
                .expect("job_output must succeed"),
        )
        .expect("output JSON");
        if value["status"] != "running" {
            break value;
        }
        assert!(Instant::now() < deadline, "job did not finish: {value}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    assert_eq!(finished["status"], "exited", "{finished}");
    assert_eq!(finished["exit_code"], 0, "{finished}");

    // 已退出作业的 PGID 已被清除：重复 job_kill 不得再次发信号，也不得改写终态。
    for _ in 0..2 {
        let killed: Value = serde_json::from_str(
            &call_tool(&kill, &session, json!({ "job_id": job_id.as_str() }))
                .await
                .expect("killing a finished job must not be an error"),
        )
        .expect("kill JSON");
        assert_eq!(killed["status"], "exited", "{killed}");
        assert_eq!(killed["killed"], false, "{killed}");
    }

    run.on_turn_end(&session);
    let missing = call_tool(&output, &session, json!({ "job_id": job_id.as_str() }))
        .await
        .expect_err("turn-end cleanup removes finished jobs");
    assert!(missing.message.contains("not found"), "{}", missing.message);
    let listed: Value = serde_json::from_str(
        &call_tool(&list, &session, json!({}))
            .await
            .expect("job_list must succeed"),
    )
    .expect("list JSON");
    assert!(
        listed["jobs"].as_array().expect("jobs array").is_empty(),
        "{listed}"
    );
}

// ---------------------------------------------------------------------------
// execute_python：真实 subprocess 孙进程
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_normal_exit_terminates_lingering_subprocess_tree() {
    let (_tree, root, workspace) = fixture("python-exit");
    write_python_helpers(&root);
    let tool: Arc<dyn Tool> = Arc::new(ExecutePythonTool::new(workspace));
    let output = run_tool(
        tool,
        &unique_session("python-exit"),
        "turn-process-job-python-exit",
        json!({ "code": python_tree_code(true) }),
        CancelHandle::new(),
    )
    .await
    .expect("python launcher must exit normally");
    let value: Value = serde_json::from_str(&output).expect("execute_python output is JSON");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert!(
        value["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("parent-done"),
        "{value}"
    );

    let pid = wait_for_pid(&root.join("py-grandchild.pid"), Duration::from_secs(5)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "python grandchild {pid} survived its parent's normal exit"
    );
    assert_marker_stays_gone(&root.join("py-survivor.txt")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_timeout_terminates_subprocess_grandchild_tree() {
    let (_tree, root, workspace) = fixture("python-timeout");
    write_python_helpers(&root);
    let tool: Arc<dyn Tool> = Arc::new(ExecutePythonTool::new(workspace));
    let session = unique_session("python-timeout");
    let task = {
        let tool = Arc::clone(&tool);
        let session = session.clone();
        tokio::spawn(async move {
            run_tool(
                tool,
                &session,
                "turn-process-job-python-timeout",
                json!({ "code": python_tree_code(false), "timeout_ms": 4000 }),
                CancelHandle::new(),
            )
            .await
        })
    };
    assert!(
        wait_for_path(&root.join("py-grandchild.pid"), Duration::from_secs(6)).await,
        "the python launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&root.join("py-survivor.txt"), Duration::from_secs(6)).await,
        "the python grandchild never started its heartbeat"
    );
    let error = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("the python timeout run must return promptly")
        .expect("the python timeout task must not panic")
        .expect_err("a timed-out python run must be an error");
    assert!(error.message.contains("timed out"), "{}", error.message);

    let pid = wait_for_pid(&root.join("py-grandchild.pid"), Duration::from_secs(2)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "python grandchild {pid} survived the timeout"
    );
    assert_marker_stays_gone(&root.join("py-survivor.txt")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_cancellation_terminates_subprocess_grandchild_tree() {
    let (_tree, root, workspace) = fixture("python-cancel");
    write_python_helpers(&root);
    let tool: Arc<dyn Tool> = Arc::new(ExecutePythonTool::new(workspace));
    let session = unique_session("python-cancel");
    let cancel = CancelHandle::new();
    let task = {
        let tool = Arc::clone(&tool);
        let session = session.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            run_tool(
                tool,
                &session,
                "turn-process-job-python-cancel",
                json!({ "code": python_tree_code(false), "timeout_ms": 30_000 }),
                cancel,
            )
            .await
        })
    };
    assert!(
        wait_for_path(&root.join("py-grandchild.pid"), Duration::from_secs(6)).await,
        "the python launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&root.join("py-survivor.txt"), Duration::from_secs(6)).await,
        "the python grandchild never started its heartbeat"
    );
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancellation must finish promptly")
        .expect("the python cancellation task must not panic")
        .expect_err("a cancelled python run must be an error");
    assert!(error.message.contains("cancelled"), "{}", error.message);

    let pid = wait_for_pid(&root.join("py-grandchild.pid"), Duration::from_secs(2)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "python grandchild {pid} survived cancellation"
    );
    assert_marker_stays_gone(&root.join("py-survivor.txt")).await;
}

// ---------------------------------------------------------------------------
// Windows：真实 PowerShell 孙进程（.NET Process.Start，UseShellExecute=false）
// ---------------------------------------------------------------------------

#[cfg(windows)]
const PS_GRANDCHILD: &str = r#"$ErrorActionPreference = 'Stop'
$marker = Join-Path $PSScriptRoot 'ps-survivor.txt'
while ($true) {
    try {
        Set-Content -LiteralPath $marker -Value 'survived'
    } catch {
    }
    Start-Sleep -Milliseconds 150
}
"#;

#[cfg(windows)]
const PS_LAUNCHER: &str = r#"param([int]$ParentSleepSeconds = 30)
$ErrorActionPreference = 'Stop'
$grandchildScript = Join-Path $PSScriptRoot 'grandchild.ps1'
$info = New-Object System.Diagnostics.ProcessStartInfo
$info.FileName = Join-Path $PSHOME 'powershell.exe'
$info.Arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $grandchildScript + '"'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$child = [System.Diagnostics.Process]::Start($info)
Set-Content -LiteralPath (Join-Path $PSScriptRoot 'ps-grandchild.pid') -Value $child.Id
if ($ParentSleepSeconds -gt 0) {
    Start-Sleep -Seconds $ParentSleepSeconds
}
Write-Output 'parent-done'
"#;

#[cfg(windows)]
fn write_powershell_helpers(root: &Path) {
    fs::write(root.join("grandchild.ps1"), PS_GRANDCHILD).expect("write powershell grandchild");
    fs::write(root.join("launcher.ps1"), PS_LAUNCHER).expect("write powershell launcher");
}

#[cfg(windows)]
fn powershell_launcher_command(parent_sleep_seconds: u32) -> String {
    format!(
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File launcher.ps1 -ParentSleepSeconds {parent_sleep_seconds}"
    )
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_normal_exit_terminates_lingering_grandchild_tree() {
    let (_tree, root, workspace) = fixture("powershell-exit");
    write_powershell_helpers(&root);
    let tool = ShellExecTool::new(workspace);
    let output = call_tool(
        &tool,
        &unique_session("powershell-exit"),
        json!({ "command": powershell_launcher_command(0) }),
    )
    .await
    .expect("the powershell launcher must exit normally");
    let value: Value = serde_json::from_str(&output).expect("shell output is JSON");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert!(
        value["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("parent-done"),
        "{value}"
    );

    let pid = wait_for_pid(&root.join("ps-grandchild.pid"), Duration::from_secs(5)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "powershell grandchild {pid} survived its parent's normal exit"
    );
    assert_marker_stays_gone(&root.join("ps-survivor.txt")).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_timeout_terminates_grandchild_tree() {
    let (_tree, root, workspace) = fixture("powershell-timeout");
    write_powershell_helpers(&root);
    let tool: Arc<dyn Tool> = Arc::new(ShellExecTool::new(workspace));
    let session = unique_session("powershell-timeout");
    let task = {
        let tool = Arc::clone(&tool);
        let session = session.clone();
        tokio::spawn(async move {
            run_tool(
                tool,
                &session,
                "turn-process-job-powershell-timeout",
                json!({ "command": powershell_launcher_command(30), "timeout_ms": 4000 }),
                CancelHandle::new(),
            )
            .await
        })
    };
    assert!(
        wait_for_path(&root.join("ps-grandchild.pid"), Duration::from_secs(8)).await,
        "the powershell launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&root.join("ps-survivor.txt"), Duration::from_secs(8)).await,
        "the powershell grandchild never started its heartbeat"
    );
    let error = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("the powershell timeout run must return promptly")
        .expect("the powershell timeout task must not panic")
        .expect_err("a timed-out shell command must be an error");
    assert!(error.message.contains("timed out"), "{}", error.message);

    let pid = wait_for_pid(&root.join("ps-grandchild.pid"), Duration::from_secs(2)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "powershell grandchild {pid} survived the timeout"
    );
    assert_marker_stays_gone(&root.join("ps-survivor.txt")).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn powershell_cancellation_terminates_grandchild_tree() {
    let (_tree, root, workspace) = fixture("powershell-cancel");
    write_powershell_helpers(&root);
    let tool: Arc<dyn Tool> = Arc::new(ShellExecTool::new(workspace));
    let session = unique_session("powershell-cancel");
    let cancel = CancelHandle::new();
    let task = {
        let tool = Arc::clone(&tool);
        let session = session.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            run_tool(
                tool,
                &session,
                "turn-process-job-powershell-cancel",
                json!({ "command": powershell_launcher_command(30), "timeout_ms": 30_000 }),
                cancel,
            )
            .await
        })
    };
    assert!(
        wait_for_path(&root.join("ps-grandchild.pid"), Duration::from_secs(8)).await,
        "the powershell launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&root.join("ps-survivor.txt"), Duration::from_secs(8)).await,
        "the powershell grandchild never started its heartbeat"
    );
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancellation must finish promptly")
        .expect("the powershell cancellation task must not panic")
        .expect_err("a cancelled shell command must be an error");
    assert!(error.message.contains("cancelled"), "{}", error.message);

    let pid = wait_for_pid(&root.join("ps-grandchild.pid"), Duration::from_secs(2)).await;
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "powershell grandchild {pid} survived cancellation"
    );
    assert_marker_stays_gone(&root.join("ps-survivor.txt")).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_job_kill_and_turn_end_terminate_powershell_grandchild_tree() {
    let (_tree, root, workspace) = fixture("powershell-jobs");
    let kill_dir = root.join("kill");
    let turn_dir = root.join("turn");
    fs::create_dir_all(&kill_dir).expect("create kill dir");
    fs::create_dir_all(&turn_dir).expect("create turn dir");
    write_powershell_helpers(&kill_dir);
    write_powershell_helpers(&turn_dir);

    let manager = Arc::new(JobManager::new());
    let run = RunInBackgroundTool::new(Arc::clone(&manager), Arc::clone(&workspace));
    let kill = JobKillTool::new(Arc::clone(&manager));

    // job_kill：整棵进程树（含 PowerShell 孙进程）必须被终止。
    let kill_session = unique_session("powershell-job-kill");
    let started: Value = serde_json::from_str(
        &call_tool(
            &run,
            &kill_session,
            json!({ "command": powershell_launcher_command(30), "cwd": "kill" }),
        )
        .await
        .expect("background job must start"),
    )
    .expect("start JSON");
    let job_id = started["job_id"].as_str().expect("job id").to_owned();
    assert!(
        wait_for_path(&kill_dir.join("ps-grandchild.pid"), Duration::from_secs(8)).await,
        "the background powershell launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&kill_dir.join("ps-survivor.txt"), Duration::from_secs(8)).await,
        "the background powershell grandchild never started its heartbeat"
    );
    let pid = wait_for_pid(&kill_dir.join("ps-grandchild.pid"), Duration::from_secs(2)).await;
    let killed: Value = serde_json::from_str(
        &call_tool(&kill, &kill_session, json!({ "job_id": job_id }))
            .await
            .expect("job_kill must succeed"),
    )
    .expect("kill JSON");
    assert_eq!(killed["status"], "killed", "{killed}");
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "powershell grandchild {pid} survived job_kill"
    );
    assert_marker_stays_gone(&kill_dir.join("ps-survivor.txt")).await;

    // 回合结束清理：同样不得留下孙进程。
    let turn_session = unique_session("powershell-job-turn");
    let started: Value = serde_json::from_str(
        &call_tool(
            &run,
            &turn_session,
            json!({ "command": powershell_launcher_command(30), "cwd": "turn" }),
        )
        .await
        .expect("background job must start"),
    )
    .expect("start JSON");
    assert_eq!(started["status"], "running", "{started}");
    assert!(
        wait_for_path(&turn_dir.join("ps-grandchild.pid"), Duration::from_secs(8)).await,
        "the turn-end launcher never wrote the grandchild pid"
    );
    assert!(
        wait_for_path(&turn_dir.join("ps-survivor.txt"), Duration::from_secs(8)).await,
        "the turn-end grandchild never started its heartbeat"
    );
    let pid = wait_for_pid(&turn_dir.join("ps-grandchild.pid"), Duration::from_secs(2)).await;
    run.on_turn_end(&turn_session);
    assert!(
        wait_until_dead(pid, Duration::from_secs(5)).await,
        "powershell grandchild {pid} survived turn-end cleanup"
    );
    assert_marker_stays_gone(&turn_dir.join("ps-survivor.txt")).await;
}
