//! 受管子进程：输出上限、进程树终止与超时/取消。
//!
//! Windows 上先创建带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object，再以
//! `CREATE_SUSPENDED` 启动子进程；加入 Job 成功后才恢复执行。Job 创建、分配或恢复任一步
//! 失败都会终止子进程并返回错误（fail-closed），不会退化为只杀直接子进程。因此在加入 Job
//! 之前子进程无法执行任何用户代码，也无法派生出逃逸的后代；终止 job（或关闭句柄）会结束
//! 整棵进程树。Unix 保持独立进程组语义，`terminate` 只对仍活跃的进程组发送一次 SIGKILL；
//! 直接子进程回收或后台作业结束后清空 PGID，后续清理不得再对可能被复用的进程组发信号。
//! 取消或超时时先终止树再等待子进程，管道被关闭后读取任务自然结束，尽力保证不留下孤儿进程。
//! 输出收尾超时或读取错误会把对应流的 `truncated` 标为真，避免返回不完整输出却声称完整。

use std::future::Future;
use std::io;
use std::pin::Pin;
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

/// 进程退出后等待输出管道收尾的上限。
pub(crate) const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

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

    /// 标记该流未能完整读取（读取错误或收尾超时），复用 `truncated` 标志对外报告。
    pub(crate) fn mark_incomplete(&mut self) {
        self.truncated = true;
    }

    /// 是否因超过上限、读取错误或收尾超时而不完整。
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

/// 读取任务未走到 `Ok(0)` 就被丢弃时，把对应流标为不完整。
struct IncompleteGuard {
    buffer: Option<Arc<Mutex<Captured>>>,
}

impl IncompleteGuard {
    fn new(buffer: &Arc<Mutex<Captured>>) -> Self {
        Self {
            buffer: Some(Arc::clone(buffer)),
        }
    }

    fn disarm(&mut self) {
        self.buffer = None;
    }
}

impl Drop for IncompleteGuard {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            buffer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .mark_incomplete();
        }
    }
}

/// 排空一个流并写入共享缓冲区；超过上限的字节只计数不保存。
pub(crate) async fn read_limited<R>(mut reader: R, buffer: Arc<Mutex<Captured>>, limit: usize)
where
    R: AsyncRead + Unpin,
{
    let mut guard = IncompleteGuard::new(&buffer);
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                guard.disarm();
                return;
            }
            Ok(read) => {
                let mut captured = buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                captured.push(&chunk[..read], limit);
            }
            // 读取错误直接返回，由 guard 的 Drop 标记不完整；不把已读前缀当成完整输出。
            Err(_) => return,
        }
    }
}

/// 已启动的输出排空任务；丢弃尚未完成的任务会把仍在读取的流标为不完整。
pub(crate) type OutputReaders = Pin<Box<dyn Future<Output = ()> + Send>>;

/// 同时排空 stdout/stderr；返回的任务未完成就被丢弃时，由 [`IncompleteGuard`] 标记对应流。
pub(crate) fn capture_output<R, E>(
    stdout_reader: Option<R>,
    stderr_reader: Option<E>,
    stdout_target: Arc<Mutex<Captured>>,
    stderr_target: Arc<Mutex<Captured>>,
    limits: OutputLimits,
) -> OutputReaders
where
    R: AsyncRead + Unpin + Send + 'static,
    E: AsyncRead + Unpin + Send + 'static,
{
    Box::pin(async move {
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
    })
}

/// 在 `timeout` 内等待输出任务结束；超时则显式丢弃任务，让未读完的流被标记为截断。
/// 返回 `true` 表示输出任务在超时内完整结束。
pub(crate) async fn finish_output(
    mut readers: OutputReaders,
    already_done: bool,
    timeout: Duration,
) -> bool {
    if already_done {
        return true;
    }
    let completed = tokio::time::timeout(timeout, readers.as_mut())
        .await
        .is_ok();
    if !completed {
        // 超时后必须在这里丢弃读取任务，Drop guard 才能在调用方读取结果前落下 truncated。
        drop(readers);
    }
    completed
}

/// Unix 进程组的一次性终止状态。`Some(pgid)` 表示树可能仍活跃，只允许消费一次。
#[cfg(unix)]
struct UnixTree {
    pgid: Mutex<Option<u32>>,
    #[cfg(test)]
    kill: Box<dyn Fn(u32) -> bool + Send + Sync>,
}

#[cfg(unix)]
impl UnixTree {
    fn new(pid: u32) -> Self {
        Self {
            pgid: Mutex::new((pid != 0).then_some(pid)),
            #[cfg(test)]
            kill: Box::new(kill_process_group),
        }
    }

    #[cfg(test)]
    fn with_killer(pid: u32, kill: impl Fn(u32) -> bool + Send + Sync + 'static) -> Self {
        Self {
            pgid: Mutex::new((pid != 0).then_some(pid)),
            kill: Box::new(kill),
        }
    }

    fn terminate(&self) -> bool {
        // 取走而非复制 PGID：并发或后续调用看到 None 后，不再对可能被复用的进程组发信号。
        let pgid = self
            .pgid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(pgid) = pgid else {
            return false;
        };
        #[cfg(test)]
        {
            (self.kill)(pgid)
        }
        #[cfg(not(test))]
        {
            kill_process_group(pgid)
        }
    }

    fn disarm(&self) {
        *self
            .pgid
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

/// 一棵受管子进程树；`Drop` 时尝试终止（Unix 至多一次）并关闭 Job 句柄。
pub struct ProcessTree {
    #[cfg(unix)]
    unix: UnixTree,
    #[cfg(all(not(windows), not(unix)))]
    #[allow(dead_code)]
    pid: u32,
    #[cfg(windows)]
    job: Arc<WindowsJob>,
}

impl ProcessTree {
    /// 终止整棵进程树（Windows 幂等；Unix 只对仍活跃的进程组发送一次 SIGKILL）。
    pub fn terminate(&self) {
        #[cfg(windows)]
        {
            // 子进程只会先挂起、加入 Job 后才恢复，且不设 breakaway，后代无法脱离。
            self.job.terminate();
        }
        #[cfg(unix)]
        {
            let _ = self.unix.terminate();
        }
    }

    /// 直接子进程已退出/回收或后台作业已结束：Unix 清空 PGID，之后禁止再次 `killpg`。
    pub(crate) fn disarm(&self) {
        #[cfg(unix)]
        self.unix.disarm();
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fake_for_test(
        pid: u32,
        kill: impl Fn(u32) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            unix: UnixTree::with_killer(pid, kill),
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
    /// 启动子进程并纳入受管进程树。
    ///
    /// Windows 上先创建 Job，子进程必须由 [`shell_command`] / Python 构造器带
    /// `CREATE_SUSPENDED` 启动，加入 Job 成功后才恢复；任何一步失败都会终止子进程并返回
    /// 错误（fail-closed，不存在 `taskkill` 降级路径）。Unix 上使用独立进程组。
    pub fn spawn(command: Command) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let (child, job) = windows::spawn_in_job(command, &windows::SystemJobControl)?;
            Ok(Self {
                child,
                tree: Arc::new(ProcessTree { job }),
            })
        }
        #[cfg(unix)]
        {
            let mut command = command;
            command.kill_on_drop(true);
            let child = command.spawn()?;
            let pid = child.id().unwrap_or(0);
            Ok(Self {
                child,
                tree: Arc::new(ProcessTree {
                    unix: UnixTree::new(pid),
                }),
            })
        }
        #[cfg(all(not(windows), not(unix)))]
        {
            let mut command = command;
            command.kill_on_drop(true);
            let child = command.spawn()?;
            let pid = child.id().unwrap_or(0);
            Ok(Self {
                child,
                tree: Arc::new(ProcessTree { pid }),
            })
        }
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
    /// stdout 是否不完整（超过上限、读取错误或收尾超时）。
    pub stdout_truncated: bool,
    /// stderr 是否不完整（超过上限、读取错误或收尾超时）。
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
    let mut readers = capture_output(
        managed.child.stdout.take(),
        managed.child.stderr.take(),
        Arc::clone(&stdout),
        Arc::clone(&stderr),
        limits,
    );
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);
    let mut readers_done = false;
    let (stop, exit_code) = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break (RunStop::Cancelled, None),
            _ = &mut sleep => break (RunStop::TimedOut, None),
            // 必须与等待子进程同时推进读取：否则大输出会写满管道并让子进程永久阻塞。
            _ = readers.as_mut(), if !readers_done => {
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
    // 直接子进程已回收、进程树已终止：清空 PGID，之后 Drop/重复清理不得再次 killpg。
    managed.tree().disarm();
    // 进程被杀后管道应关闭；兜底超时避免继承管道的失控进程阻塞回合。
    let _ = finish_output(readers, readers_done, OUTPUT_DRAIN_TIMEOUT).await;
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
// Windows：先创建 Job，再以挂起状态启动，加入 Job 后恢复（fail-closed）
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::process::{Command as StdCommand, Stdio};
    use std::sync::Arc;

    use tokio::process::{Child, Command};
    use windows_sys::Win32::Foundation::{CloseHandle as Win32CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    #[link(name = "ntdll")]
    unsafe extern "system" {
        /// 恢复整个进程的所有线程；用于在子进程加入 Job 后解除 `CREATE_SUSPENDED`。
        /// 返回 NTSTATUS（>= 0 表示成功）。
        fn NtResumeProcess(process_handle: RawHandle) -> i32;
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    /// 启动后先挂起主线程，直到加入 Job Object 后才恢复。
    pub(crate) const CREATE_SUSPENDED: u32 = 0x0000_0004;

    fn job_error(operation: &str) -> io::Error {
        let error = io::Error::last_os_error();
        io::Error::new(error.kind(), format!("{operation} failed: {error}"))
    }

    /// 拥有所有权的 Job 句柄；Drop 时关闭，`KILL_ON_JOB_CLOSE` 保证子进程树随之结束。
    pub(crate) struct WindowsJob {
        handle: HANDLE,
    }

    // HANDLE 是内核对象句柄，可跨线程使用；所有调用均通过 Win32 API 完成。
    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl WindowsJob {
        /// 创建 Job 并设置 `KILL_ON_JOB_CLOSE`；失败返回错误，调用方不得启动子进程。
        fn create() -> io::Result<Self> {
            // SAFETY: 空安全描述符/空名字创建匿名 Job；结构体由系统读取，长度匹配。
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return Err(job_error("CreateJobObjectW"));
                }
                let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&information).cast(),
                    u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .unwrap_or(u32::MAX),
                );
                if configured == 0 {
                    let error = job_error("SetInformationJobObject");
                    Win32CloseHandle(handle);
                    return Err(error);
                }
                Ok(Self { handle })
            }
        }

        fn assign(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: 两个句柄都由调用方保证在本调用期间有效。
            if unsafe { AssignProcessToJobObject(self.handle, process) } == 0 {
                Err(job_error("AssignProcessToJobObject"))
            } else {
                Ok(())
            }
        }

        fn resume(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: 进程句柄由调用方保证有效；NtResumeProcess 返回 NTSTATUS。
            let status = unsafe { NtResumeProcess(process) };
            if status < 0 {
                Err(io::Error::other(format!(
                    "NtResumeProcess failed (NTSTATUS 0x{:08X})",
                    status as u32
                )))
            } else {
                Ok(())
            }
        }

        /// 终止 Job 内的全部进程（包括后代）。
        pub(crate) fn terminate(&self) {
            // SAFETY: handle 在 self 存活期间有效。
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }

    impl Drop for WindowsJob {
        fn drop(&mut self) {
            // SAFETY: handle 由本结构独占，且只会在这里关闭一次。
            unsafe {
                Win32CloseHandle(self.handle);
            }
        }
    }

    /// Job 创建 / 分配 / 恢复三步的抽象；生产路径使用 [`SystemJobControl`]，测试可注入失败。
    pub(crate) trait JobControl {
        fn create(&self) -> io::Result<WindowsJob>;
        fn assign(&self, job: &WindowsJob, child: &Child) -> io::Result<()>;
        fn resume(&self, job: &WindowsJob, child: &Child) -> io::Result<()>;
    }

    /// 真实 Win32 实现。
    pub(crate) struct SystemJobControl;

    impl JobControl for SystemJobControl {
        fn create(&self) -> io::Result<WindowsJob> {
            WindowsJob::create()
        }

        fn assign(&self, job: &WindowsJob, child: &Child) -> io::Result<()> {
            let process = child.raw_handle().ok_or_else(|| {
                io::Error::other("child process handle is unavailable for Job Object assignment")
            })?;
            job.assign(process)
        }

        fn resume(&self, job: &WindowsJob, child: &Child) -> io::Result<()> {
            let process = child.raw_handle().ok_or_else(|| {
                io::Error::other("child process handle is unavailable for resume")
            })?;
            job.resume(process)
        }
    }

    /// 先创建 Job，再以挂起状态启动子进程；加入 Job 并成功恢复后才返回。
    ///
    /// 任一步失败都会终止子进程（已分配的连同整个 Job）并返回错误；不会回退为仅 `taskkill`。
    pub(crate) fn spawn_in_job(
        mut command: Command,
        control: &dyn JobControl,
    ) -> io::Result<(Child, Arc<WindowsJob>)> {
        command.kill_on_drop(true);
        let job = control.create()?;
        let mut child = command.spawn()?;
        if let Err(error) = control
            .assign(&job, &child)
            .and_then(|()| control.resume(&job, &child))
        {
            // fail-closed：先终止 Job 内已分配的进程（若已分配），再杀直接子进程并关闭 Job。
            job.terminate();
            let _ = child.start_kill();
            let _ = child.try_wait();
            drop(job);
            return Err(error);
        }
        Ok((child, Arc::new(job)))
    }

    /// 用 Windows 原生命令解释器启动命令（`cmd.exe /D /C <command>`），不经过额外 shell 拼接。
    ///
    /// 带 `CREATE_SUSPENDED`：进程在加入 Job 之前不会执行用户代码。
    pub(crate) fn shell_command(command: &str, cwd: &std::path::Path) -> Command {
        use std::os::windows::process::CommandExt;
        let mut std_command = StdCommand::new("cmd.exe");
        std_command.arg("/D").arg("/C").raw_arg(command);
        std_command
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        Command::from(std_command)
    }

    /// 仅测试使用：进程是否已退出（打不开句柄且错误为“PID 不存在”也视为已退出）。
    #[cfg(test)]
    pub(crate) fn process_exited(pid: u32) -> bool {
        use std::ffi::c_void;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const WAIT_OBJECT_0: u32 = 0;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        // SAFETY: OpenProcess/WaitForSingleObject/CloseHandle 都只使用本函数内取得的有效句柄。
        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER);
            }
            let wait = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            wait == WAIT_OBJECT_0
        }
    }
}

#[cfg(windows)]
use windows::WindowsJob;
#[cfg(windows)]
pub(crate) use windows::{CREATE_SUSPENDED, shell_command};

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

#[cfg(all(test, windows))]
mod tests {
    use std::io;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use tokio::process::{Child, Command};

    use super::windows::{JobControl, SystemJobControl, WindowsJob, process_exited, spawn_in_job};

    fn wait_until_exited(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if process_exited(pid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    struct FailCreate;

    impl JobControl for FailCreate {
        fn create(&self) -> io::Result<WindowsJob> {
            Err(io::Error::other("injected job creation failure"))
        }

        fn assign(&self, _job: &WindowsJob, _child: &Child) -> io::Result<()> {
            unreachable!("assign must not run when Job creation fails")
        }

        fn resume(&self, _job: &WindowsJob, _child: &Child) -> io::Result<()> {
            unreachable!("resume must not run when Job creation fails")
        }
    }

    struct FailAssign {
        spawned: Mutex<Option<u32>>,
    }

    impl JobControl for FailAssign {
        fn create(&self) -> io::Result<WindowsJob> {
            SystemJobControl.create()
        }

        fn assign(&self, _job: &WindowsJob, child: &Child) -> io::Result<()> {
            *self.spawned.lock().expect("spawned pid lock") = child.id();
            Err(io::Error::other("injected Job assignment failure"))
        }

        fn resume(&self, _job: &WindowsJob, _child: &Child) -> io::Result<()> {
            unreachable!("resume must not run when Job assignment fails")
        }
    }

    struct FailResume {
        spawned: Mutex<Option<u32>>,
    }

    impl JobControl for FailResume {
        fn create(&self) -> io::Result<WindowsJob> {
            SystemJobControl.create()
        }

        fn assign(&self, job: &WindowsJob, child: &Child) -> io::Result<()> {
            *self.spawned.lock().expect("spawned pid lock") = child.id();
            SystemJobControl.assign(job, child)
        }

        fn resume(&self, _job: &WindowsJob, _child: &Child) -> io::Result<()> {
            Err(io::Error::other("injected process resume failure"))
        }
    }

    #[tokio::test]
    async fn job_creation_failure_does_not_spawn_the_child() {
        // A missing executable would fail inside spawn; the Job error proves creation happens
        // before any process is started.
        let error = match spawn_in_job(
            Command::new("chiron-definitely-missing-executable-for-job-test"),
            &FailCreate,
        ) {
            Ok(_) => panic!("spawn must fail when the Job Object cannot be created"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("injected job creation failure"),
            "{error}"
        );

        let directory = tempfile::tempdir().expect("create temp directory");
        let marker = directory.path().join("created.txt");
        let command = super::shell_command(
            &format!("echo launched> \"{}\"", marker.display()),
            directory.path(),
        );
        let error = match spawn_in_job(command, &FailCreate) {
            Ok(_) => panic!("spawn must fail when the Job Object cannot be created"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("injected job creation failure"),
            "{error}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !marker.exists(),
            "user code ran although Job creation failed"
        );
    }

    #[tokio::test]
    async fn job_assignment_failure_terminates_the_suspended_child() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let marker = directory.path().join("assigned.txt");
        let command = super::shell_command(
            &format!("echo launched> \"{}\"", marker.display()),
            directory.path(),
        );
        let hooks = FailAssign {
            spawned: Mutex::new(None),
        };
        let error = match spawn_in_job(command, &hooks) {
            Ok(_) => panic!("spawn must fail when Job assignment fails"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("injected Job assignment failure"),
            "{error}"
        );
        let pid = hooks
            .spawned
            .lock()
            .expect("spawned pid lock")
            .expect("child must have been spawned before Job assignment");
        assert!(
            wait_until_exited(pid, Duration::from_secs(3)),
            "child {pid} survived a failed Job assignment"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !marker.exists(),
            "child ran user code before joining the Job Object"
        );
    }

    #[tokio::test]
    async fn job_resume_failure_terminates_the_assigned_child() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let marker = directory.path().join("resumed.txt");
        let command = super::shell_command(
            &format!("echo launched> \"{}\"", marker.display()),
            directory.path(),
        );
        let hooks = FailResume {
            spawned: Mutex::new(None),
        };
        let error = match spawn_in_job(command, &hooks) {
            Ok(_) => panic!("spawn must fail when process resume fails"),
            Err(error) => error,
        };
        assert!(
            error
                .to_string()
                .contains("injected process resume failure"),
            "{error}"
        );
        let pid = hooks
            .spawned
            .lock()
            .expect("spawned pid lock")
            .expect("child must have been spawned before resume");
        assert!(
            wait_until_exited(pid, Duration::from_secs(3)),
            "child {pid} survived a failed resume after joining the Job"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !marker.exists(),
            "child ran user code although resume failed"
        );
    }
}

#[cfg(test)]
mod output_tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::io::{AsyncRead, ReadBuf};

    use super::{Captured, OutputLimits, capture_output, finish_output};

    struct FailingReader;

    impl AsyncRead for FailingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("injected read error")))
        }
    }

    struct PartialThenPending {
        sent: bool,
    }

    impl AsyncRead for PartialThenPending {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.sent {
                self.sent = true;
                buf.put_slice(b"partial");
                return Poll::Ready(Ok(()));
            }
            Poll::Pending
        }
    }

    fn buffers() -> (Arc<Mutex<Captured>>, Arc<Mutex<Captured>>) {
        (
            Arc::new(Mutex::new(Captured::default())),
            Arc::new(Mutex::new(Captured::default())),
        )
    }

    fn limits() -> OutputLimits {
        OutputLimits {
            stdout: 16,
            stderr: 16,
        }
    }

    fn text(captured: &Arc<Mutex<Captured>>) -> String {
        captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .text()
    }

    fn truncated(captured: &Arc<Mutex<Captured>>) -> bool {
        captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .truncated()
    }

    #[tokio::test]
    async fn reader_error_marks_only_the_failed_stream_truncated() {
        let (stdout, stderr) = buffers();
        let readers = capture_output(
            Some(FailingReader),
            Some(&b"complete"[..]),
            Arc::clone(&stdout),
            Arc::clone(&stderr),
            limits(),
        );
        assert!(finish_output(readers, false, Duration::from_secs(1)).await);
        assert!(truncated(&stdout));
        assert_eq!(text(&stderr), "complete");
        assert!(!truncated(&stderr));
    }

    #[tokio::test]
    async fn drain_timeout_marks_the_stalled_stream_truncated_without_losing_its_prefix() {
        let (stdout, stderr) = buffers();
        let readers = capture_output(
            Some(PartialThenPending { sent: false }),
            Some(&b"complete"[..]),
            Arc::clone(&stdout),
            Arc::clone(&stderr),
            limits(),
        );
        assert!(!finish_output(readers, false, Duration::from_millis(25)).await);
        assert_eq!(text(&stdout), "partial");
        assert!(truncated(&stdout));
        assert_eq!(text(&stderr), "complete");
        assert!(!truncated(&stderr));
    }

    #[tokio::test]
    async fn complete_readers_keep_truncation_flags_clear() {
        let (stdout, stderr) = buffers();
        let readers = capture_output(
            Some(&b"out"[..]),
            Some(&b"err"[..]),
            Arc::clone(&stdout),
            Arc::clone(&stderr),
            limits(),
        );
        assert!(finish_output(readers, false, Duration::from_secs(1)).await);
        assert_eq!(text(&stdout), "out");
        assert_eq!(text(&stderr), "err");
        assert!(!truncated(&stdout));
        assert!(!truncated(&stderr));
    }
}

#[cfg(all(test, unix))]
mod unix_tree_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{ProcessTree, UnixTree};

    fn counting_tree(calls: &Arc<AtomicUsize>, killed: bool) -> ProcessTree {
        let calls = Arc::clone(calls);
        ProcessTree {
            unix: UnixTree::with_killer(424_242, move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                killed
            }),
        }
    }

    #[test]
    fn repeated_terminate_and_drop_kill_the_process_group_at_most_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tree = Arc::new(counting_tree(&calls, true));
        tree.terminate();
        tree.terminate();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tree.disarm();
        tree.terminate();
        drop(tree);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a terminated tree must ignore later terminate/disarm/Drop cleanups"
        );
    }

    #[test]
    fn disarmed_tree_is_never_killed_by_terminate_or_drop() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tree = Arc::new(counting_tree(&calls, true));
        tree.disarm();
        tree.terminate();
        drop(tree);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a reaped tree must clear its PGID before any later cleanup"
        );
    }

    #[test]
    fn failed_kill_is_not_retried_against_a_possibly_reused_process_group() {
        let calls = Arc::new(AtomicUsize::new(0));
        let tree = counting_tree(&calls, false);
        tree.terminate();
        tree.terminate();
        drop(tree);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a failed kill must not be retried after the PGID may have been reused"
        );
    }
}
