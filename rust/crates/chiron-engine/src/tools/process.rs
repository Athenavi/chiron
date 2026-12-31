//! 受管子进程：输出上限、进程树终止与超时/取消。
//!
//! Windows 上每个子进程在创建后立即加入带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job
//! Object，因此终止 job（或关闭句柄）会结束整棵进程树；若 Job 不可用，`terminate` 仍会调用
//! `taskkill /PID <pid> /T /F` 兜底。取消或超时时先终止树再等待子进程，管道被关闭后读取
//! 任务自然结束，尽力保证不留下孤儿进程。

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::client::CancelHandle;

/// stdout/stderr 各自的捕获上限。
#[derive(Debug, Clone, Copy)]
pub struct OutputLimits {
    /// stdout 最多保留的字节数。
    pub stdout: usize,
    /// stderr 最多保留的字节数。
    pub stderr: usize,
}

/// 单个流的捕获结果；超限后继续排空管道但不再保存字节。
#[derive(Debug, Default)]
pub struct Captured {
    bytes: Vec<u8>,
    total: usize,
    truncated: bool,
}

impl Captured {
    /// 追加一段输出，只保留前 `limit` 字节。
    pub fn push(&mut self, chunk: &[u8], limit: usize) {
        self.total = self.total.saturating_add(chunk.len());
        if self.bytes.len() < limit {
            let take = (limit - self.bytes.len()).min(chunk.len());
            self.bytes.extend_from_slice(&chunk[..take]);
        }
        if self.total > limit {
            self.truncated = true;
        }
    }

    /// 已保存的文本（非法 UTF-8 用替换字符表示）。
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    /// 原始输出总字节数（含未保存的部分）。
    pub fn total(&self) -> usize {
        self.total
    }

    /// 是否因超过上限而丢弃过字节。
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

/// 排空一个流并写入共享缓冲区；超过上限的字节只计数不保存。
pub(crate) async fn read_limited<R>(mut reader: R, buffer: Arc<Mutex<Captured>>, limit: usize)
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(read) => {
                let mut captured = buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                captured.push(&chunk[..read], limit);
            }
            Err(_) => break,
        }
    }
}

/// 一棵受管子进程树；`Drop` 时再次尽力终止并关闭 Job 句柄。
pub struct ProcessTree {
    pid: u32,
    #[cfg(windows)]
    job: Option<Arc<WindowsJob>>,
}

impl ProcessTree {
    /// 终止整棵进程树（幂等）。
    pub fn terminate(&self) {
        #[cfg(windows)]
        {
            // 已成功加入 Job Object 的进程树由 Job 统一终止（不设 breakaway，后代无法脱离）；
            // 只有 Job 创建/分配失败时才回退到 `taskkill /T /F`，避免对已退出 PID 的复用误杀。
            if let Some(job) = &self.job {
                unsafe {
                    terminate_job(job.handle);
                }
                return;
            }
            if self.pid != 0 {
                let _ = kill_tree_with_taskkill(self.pid);
            }
            return;
        }
        #[cfg(unix)]
        {
            if self.pid != 0 {
                let _ = kill_process_group(self.pid);
            }
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// 已启动并纳入进程树管理的子进程。
pub struct ManagedChild {
    /// 底层 Tokio 子进程；调用方负责读取 stdout/stderr 与等待。
    pub child: Child,
    tree: Arc<ProcessTree>,
}

impl ManagedChild {
    /// 启动子进程并立即纳入 Job Object（Windows）或新进程组（Unix）。
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command.kill_on_drop(true);
        let child = command.spawn()?;
        let pid = child.id().unwrap_or(0);
        #[cfg(windows)]
        let job = attach_job(&child);
        let tree = ProcessTree {
            pid,
            #[cfg(windows)]
            job,
        };
        Ok(Self {
            child,
            tree: Arc::new(tree),
        })
    }

    /// 共享的进程树终止句柄。
    pub fn tree(&self) -> Arc<ProcessTree> {
        Arc::clone(&self.tree)
    }

    /// 终止整棵进程树。
    pub fn terminate_tree(&self) {
        self.tree.terminate();
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // 直接子进程与整棵树都尽力终止；后台作业或被取消的 future 不会留下运行中的子进程。
        let _ = self.child.start_kill();
        self.tree.terminate();
    }
}

/// 前台命令的结果与停止原因。
pub struct ForegroundRun {
    /// 已终止整棵树的停止原因。
    pub stop: RunStop,
    /// 退出码（正常退出时；被信号终止或超时/取消时为 `None`）。
    pub exit_code: Option<i32>,
    /// stdout 文本（最多 `limits.stdout` 字节）。
    pub stdout: String,
    /// stderr 文本（最多 `limits.stderr` 字节）。
    pub stderr: String,
    /// stdout 是否被截断。
    pub stdout_truncated: bool,
    /// stderr 是否被截断。
    pub stderr_truncated: bool,
}

/// 前台命令停止的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStop {
    /// 子进程自行退出（退出码见 [`ForegroundRun::exit_code`]）。
    Exited,
    /// 超过调用方给定的超时。
    TimedOut,
    /// 调用方取消了回合。
    Cancelled,
}

/// 在超时与取消约束下运行一个已启动的子进程，收集有上限的输出并清理整棵进程树。
pub async fn run_foreground(
    mut managed: ManagedChild,
    limits: OutputLimits,
    timeout: Duration,
    cancel: &CancelHandle,
) -> ForegroundRun {
    let stdout = Arc::new(Mutex::new(Captured::default()));
    let stderr = Arc::new(Mutex::new(Captured::default()));
    let stdout_reader = managed.child.stdout.take();
    let stderr_reader = managed.child.stderr.take();
    let stdout_target = Arc::clone(&stdout);
    let stderr_target = Arc::clone(&stderr);
    let readers = async {
        match (stdout_reader, stderr_reader) {
            (Some(out), Some(err)) => {
                tokio::join!(
                    read_limited(out, stdout_target, limits.stdout),
                    read_limited(err, stderr_target, limits.stderr)
                );
            }
            (Some(out), None) => read_limited(out, stdout_target, limits.stdout).await,
            (None, Some(err)) => read_limited(err, stderr_target, limits.stderr).await,
            (None, None) => {}
        }
    };
    tokio::pin!(readers);
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);
    let mut readers_done = false;
    let (stop, exit_code) = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break (RunStop::Cancelled, None),
            _ = &mut sleep => break (RunStop::TimedOut, None),
            // 必须与等待子进程同时推进读取：否则大输出会写满管道并让子进程永久阻塞。
            _ = &mut readers, if !readers_done => {
                readers_done = true;
            }
            status = managed.child.wait() => {
                let code = status.ok().and_then(|status| status.code());
                break (RunStop::Exited, code);
            }
        }
    };
    // 无论正常退出还是超时/取消，都清理整棵树（正常退出时是可能遗留的后代）。
    managed.terminate_tree();
    let _ = managed.child.start_kill();
    if stop != RunStop::Exited {
        let _ = managed.child.wait().await;
    }
    // 进程被杀后管道应关闭；兜底超时避免继承管道的失控进程阻塞回合。
    if !readers_done {
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut readers).await;
    }
    let stdout = stdout
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stderr = stderr
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ForegroundRun {
        stop,
        exit_code,
        stdout: stdout.text(),
        stderr: stderr.text(),
        stdout_truncated: stdout.truncated(),
        stderr_truncated: stderr.truncated(),
    }
}

/// 共享的取消标记，后台作业 waiter 用它区分“被 job_kill 终止”和自然退出。
#[derive(Debug, Default)]
pub(crate) struct KillFlag(AtomicBool);

impl KillFlag {
    pub(crate) fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Windows：Job Object + taskkill 兜底
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::process::{Command as StdCommand, Stdio};

    use tokio::process::{Child, Command};

    type Handle = *mut c_void;
    type Bool = i32;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_length: u32,
        ) -> Bool;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> Bool;
        fn CloseHandle(object: Handle) -> Bool;
    }

    /// 拥有所有权的 Job 句柄；Drop 时关闭，`KILL_ON_JOB_CLOSE` 保证子进程树随之结束。
    pub(crate) struct WindowsJob {
        pub(crate) handle: Handle,
    }

    // HANDLE 是内核对象句柄，可跨线程使用；所有调用均通过 Win32 API 完成。
    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl Drop for WindowsJob {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    /// 创建 Job 并把已启动的子进程放入其中；任何一步失败都回退为仅 taskkill。
    pub(crate) fn attach_job(child: &Child) -> Option<std::sync::Arc<WindowsJob>> {
        let Some(raw) = child.raw_handle() else {
            return None;
        };
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let mut info: ExtendedLimitInformation = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &info as *const _ as *const c_void,
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            );
            if configured == 0 {
                CloseHandle(handle);
                return None;
            }
            if AssignProcessToJobObject(handle, raw) == 0 {
                CloseHandle(handle);
                return None;
            }
            Some(std::sync::Arc::new(WindowsJob { handle }))
        }
    }

    pub(crate) unsafe fn terminate_job(handle: Handle) {
        unsafe {
            TerminateJobObject(handle, 1);
        }
    }

    /// `taskkill /PID <pid> /T /F`：Job 不可用或 Job 尚未包含全部后代时的兜底。
    pub(crate) fn kill_tree_with_taskkill(pid: u32) -> bool {
        use std::os::windows::process::CommandExt;
        let mut command = StdCommand::new("taskkill");
        command
            .arg("/PID")
            .arg(pid.to_string())
            .arg("/T")
            .arg("/F")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        command.status().is_ok_and(|status| status.success())
    }

    /// 用 Windows 原生命令解释器启动命令（`cmd.exe /D /C <command>`），不经过额外 shell 拼接。
    pub(crate) fn shell_command(command: &str, cwd: &std::path::Path) -> Command {
        use std::os::windows::process::CommandExt;
        let mut std_command = StdCommand::new("cmd.exe");
        std_command.arg("/D").arg("/C").raw_arg(command);
        std_command
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        Command::from(std_command)
    }
}

#[cfg(windows)]
pub(crate) use windows::shell_command;
#[cfg(windows)]
use windows::{WindowsJob, attach_job};

#[cfg(windows)]
fn kill_tree_with_taskkill(pid: u32) -> bool {
    windows::kill_tree_with_taskkill(pid)
}

#[cfg(windows)]
unsafe fn terminate_job(handle: *mut std::ffi::c_void) {
    unsafe {
        windows::terminate_job(handle);
    }
}

// ---------------------------------------------------------------------------
// Unix：新进程组 + kill(-pgid, SIGKILL)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn kill_process_group(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-KILL")
        .arg(format!("-{pid}"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// 用系统 `sh -c <command>` 启动命令，并放入独立进程组。
#[cfg(unix)]
pub(crate) fn shell_command(command: &str, cwd: &std::path::Path) -> Command {
    use std::os::unix::process::CommandExt;
    let mut std_command = std::process::Command::new("sh");
    std_command
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    Command::from(std_command)
}
