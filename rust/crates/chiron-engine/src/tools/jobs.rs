//! 最小后台作业闭环：`run_in_background` / `job_output` / `job_kill` / `job_list`。
//!
//! 每个作业都是真实子进程（与 `shell_exec` 相同的 shell 与工作区 cwd 守卫），stdout/stderr
//! 分别捕获并限制大小，超限后继续排空但只保留前 N 字节；超限、读取错误或收尾超时都会标记
//! `truncated`。作业按创建它的会话隔离：其他会话既看不到也读不到、杀不掉；回合结束时运行时调用 [`Tool::on_turn_end`]，
//! 清理该会话名下的全部后台进程树。
//!
//! 作业不会因为读取输出而阻塞或被提前回收；只有进程退出、被 `job_kill` 终止、回合结束清理
//! 或 [`JobManager`] 释放时，才会结束整棵进程树（见 `process` 模块）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::workspace::Workspace;
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{optional_string, reject_unknown_arguments, required_string};
use super::process::{
    Captured, KillFlag, ManagedChild, OUTPUT_DRAIN_TIMEOUT, OutputLimits, ProcessTree,
    capture_output, finish_output,
};
use super::shell::{build_shell_command, resolve_workspace_cwd, validate_command};

/// 工具名。
pub const RUN_IN_BACKGROUND_TOOL: &str = "run_in_background";
/// 工具名。
pub const JOB_OUTPUT_TOOL: &str = "job_output";
/// 工具名。
pub const JOB_KILL_TOOL: &str = "job_kill";
/// 工具名。
pub const JOB_LIST_TOOL: &str = "job_list";
/// 每个输出流（stdout/stderr 各自）保留的最大字节数。
pub const JOB_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// 后台作业状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// 进程仍在运行。
    Running,
    /// 进程已自行退出（退出码见输出中的 `exit_code`，可能非零）。
    Exited,
    /// 进程树已被终止（`job_kill`、取消或回合结束清理）。
    Killed,
    /// 启动后等待/读取失败。
    Failed,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Killed => "killed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
struct JobState {
    status: JobStatus,
    exit_code: Option<i32>,
    error: Option<String>,
}

struct JobRecord {
    id: String,
    session_id: String,
    command: String,
    cwd: String,
    seq: u64,
    tree: Arc<ProcessTree>,
    stdout: Arc<Mutex<Captured>>,
    stderr: Arc<Mutex<Captured>>,
    state: Mutex<JobState>,
    kill_requested: KillFlag,
}

impl JobRecord {
    fn finish(&self, status: JobStatus, exit_code: Option<i32>, error: Option<String>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status == JobStatus::Running {
                state.status = status;
                state.exit_code = exit_code;
                state.error = error;
            }
        }
        // 进入终态后清空 Unix PGID；之后的 job_kill、回合清理或管理器 Drop 都不得再 killpg。
        self.tree.disarm();
    }

    fn output_value(&self) -> Value {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let stdout = self
            .stdout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stderr = self
            .stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        json!({
            "job_id": self.id,
            "status": state.status.as_str(),
            "exit_code": state.exit_code,
            "error": state.error,
            "stdout": stdout.text(),
            "stderr": stderr.text(),
            "stdout_truncated": stdout.truncated(),
            "stderr_truncated": stderr.truncated(),
            "stdout_bytes": stdout.total(),
            "stderr_bytes": stderr.total(),
            "stdout_limit_bytes": JOB_MAX_OUTPUT_BYTES,
            "stderr_limit_bytes": JOB_MAX_OUTPUT_BYTES,
            "cwd": self.cwd,
        })
    }

    fn summary_value(&self) -> Value {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let stdout = self
            .stdout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stderr = self
            .stderr
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        json!({
            "job_id": self.id,
            "status": state.status.as_str(),
            "exit_code": state.exit_code,
            "error": state.error,
            "command": self.command,
            "cwd": self.cwd,
            "stdout_bytes": stdout.total(),
            "stderr_bytes": stderr.total(),
            "stdout_truncated": stdout.truncated(),
            "stderr_truncated": stderr.truncated(),
        })
    }
}

struct JobManagerInner {
    jobs: Mutex<HashMap<String, Arc<JobRecord>>>,
    next_seq: AtomicU64,
}

impl Drop for JobManagerInner {
    fn drop(&mut self) {
        let jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for job in jobs.values() {
            job.kill_requested.request();
            job.tree.terminate();
            job.finish(JobStatus::Killed, None, None);
        }
    }
}

/// 进程内后台作业管理器；克隆共享同一批作业，[`JobManager`] 释放时终止全部子进程树。
///
/// 工具注册表每次构造都会创建独立的管理器，因此不同回合/注册表互不共享作业。即使被共享，
/// 每个作业仍绑定创建它的会话 id，跨会话读写一律按“作业不存在”失败。
#[derive(Clone)]
pub struct JobManager {
    inner: Arc<JobManagerInner>,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    /// 新建空管理器。
    pub fn new() -> Self {
        Self {
            inner: Arc::new(JobManagerInner {
                jobs: Mutex::new(HashMap::new()),
                next_seq: AtomicU64::new(0),
            }),
        }
    }

    fn find(&self, session_id: &str, job_id: &str) -> Result<Arc<JobRecord>, ToolError> {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match jobs.get(job_id) {
            Some(job) if job.session_id == session_id => Ok(Arc::clone(job)),
            // 不区分“不存在”和“属于其他会话”，避免探测其他会话的作业 id。
            _ => Err(ToolError::new("job not found in this session")),
        }
    }

    fn spawn_command(
        &self,
        session_id: &str,
        workspace: &Workspace,
        command: &str,
        cwd: Option<&str>,
    ) -> Result<String, ToolError> {
        validate_command(command)?;
        let (resolved_cwd, relative_cwd) = resolve_workspace_cwd(workspace, cwd)?;
        let command_line = build_shell_command(command, &resolved_cwd);
        let managed = ManagedChild::spawn(command_line).map_err(|error| {
            ToolError::new(format!("failed to start background command: {error}"))
        })?;
        let seq = self.inner.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let id = format!(
            "job_{}_{}_{}",
            std::process::id(),
            seq,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        let record = Arc::new(JobRecord {
            id: id.clone(),
            session_id: session_id.to_owned(),
            command: summarize_command(command),
            cwd: relative_cwd.clone(),
            seq,
            tree: managed.tree(),
            stdout: Arc::new(Mutex::new(Captured::default())),
            stderr: Arc::new(Mutex::new(Captured::default())),
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                exit_code: None,
                error: None,
            }),
            kill_requested: KillFlag::default(),
        });
        self.inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.clone(), Arc::clone(&record));
        tokio::spawn(run_job(managed, record));
        Ok(json!({
            "job_id": id,
            "status": "running",
            "cwd": relative_cwd,
            "stdout_limit_bytes": JOB_MAX_OUTPUT_BYTES,
            "stderr_limit_bytes": JOB_MAX_OUTPUT_BYTES,
            "note": "Use job_output to read output, job_kill to stop the process tree, job_list to list this session's jobs. Jobs are cleaned up when the turn ends.",
        })
        .to_string())
    }

    fn output(&self, session_id: &str, job_id: &str) -> Result<String, ToolError> {
        let job = self.find(session_id, job_id)?;
        Ok(job.output_value().to_string())
    }

    fn kill(&self, session_id: &str, job_id: &str) -> Result<String, ToolError> {
        let job = self.find(session_id, job_id)?;
        let was_running = {
            let state = job
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.status == JobStatus::Running
        };
        if was_running {
            job.kill_requested.request();
            job.tree.terminate();
            job.finish(JobStatus::Killed, None, None);
        }
        let status = job
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .status;
        Ok(json!({
            "job_id": job.id,
            "status": status.as_str(),
            "killed": was_running,
        })
        .to_string())
    }

    fn list(&self, session_id: &str) -> String {
        let jobs = self
            .inner
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut records: Vec<Arc<JobRecord>> = jobs
            .values()
            .filter(|job| job.session_id == session_id)
            .map(Arc::clone)
            .collect();
        records.sort_by_key(|job| job.seq);
        let entries: Vec<Value> = records.iter().map(|job| job.summary_value()).collect();
        json!({
            "jobs": entries,
            "count": entries.len(),
            "output_limit_bytes": JOB_MAX_OUTPUT_BYTES,
        })
        .to_string()
    }

    fn kill_session(&self, session_id: &str) {
        let removed: Vec<Arc<JobRecord>> = {
            let mut jobs = self
                .inner
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ids: Vec<String> = jobs
                .iter()
                .filter(|(_, job)| job.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter().filter_map(|id| jobs.remove(&id)).collect()
        };
        for job in removed {
            job.kill_requested.request();
            job.tree.terminate();
            job.finish(JobStatus::Killed, None, None);
        }
    }
}

fn summarize_command(command: &str) -> String {
    const MAX_CHARS: usize = 200;
    let mut summary: String = command.chars().take(MAX_CHARS).collect();
    if command.chars().count() > MAX_CHARS {
        summary.push('…');
    }
    summary
}

async fn run_job(mut managed: ManagedChild, record: Arc<JobRecord>) {
    let limits = OutputLimits {
        stdout: JOB_MAX_OUTPUT_BYTES,
        stderr: JOB_MAX_OUTPUT_BYTES,
    };
    let mut readers = capture_output(
        managed.child.stdout.take(),
        managed.child.stderr.take(),
        Arc::clone(&record.stdout),
        Arc::clone(&record.stderr),
        limits,
    );
    let mut readers_done = false;
    let status = tokio::select! {
        status = managed.child.wait() => status,
        _ = readers.as_mut() => {
            readers_done = true;
            managed.child.wait().await
        }
    };
    // 直接子进程已退出或被终止：清理可能仍占有管道的后代，再排空输出。
    managed.tree().terminate();
    let _ = managed.child.start_kill();
    // 子进程已回收、进程树已终止：清空 PGID，之后的清理与 Drop 不得再次 killpg。
    managed.tree().disarm();
    let _ = finish_output(readers, readers_done, OUTPUT_DRAIN_TIMEOUT).await;
    match status {
        Ok(status) => {
            if record.kill_requested.requested() {
                record.finish(JobStatus::Killed, None, None);
            } else {
                record.finish(JobStatus::Exited, status.code(), None);
            }
        }
        Err(_) => {
            if record.kill_requested.requested() {
                record.finish(JobStatus::Killed, None, None);
            } else {
                record.finish(
                    JobStatus::Failed,
                    None,
                    Some("failed to wait for background process".to_owned()),
                );
            }
        }
    }
}

/// 启动后台作业（需要审批）。
pub struct RunInBackgroundTool {
    manager: Arc<JobManager>,
    workspace: Arc<Workspace>,
}

impl RunInBackgroundTool {
    /// 构造工具；manager 与工作区由调用方共享。
    pub fn new(manager: Arc<JobManager>, workspace: Arc<Workspace>) -> Self {
        Self { manager, workspace }
    }
}

impl Tool for RunInBackgroundTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: RUN_IN_BACKGROUND_TOOL.to_owned(),
            description: "Start a shell command in the background after user approval. The command runs in the workspace root or a workspace-relative cwd with stdin closed and is not awaited. Returns a job_id immediately; use job_output to poll stdout/stderr and status, job_kill to terminate the whole process tree, and job_list to enumerate this session's jobs. stdout and stderr are each capped at 64 KiB with truncation flags. Background processes are terminated when the turn ends. Requires approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command line to run in the background. Max 16 KiB. Requires approval."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional directory relative to the workspace root. Defaults to the root."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async {
            Err(ToolError::new(
                "run_in_background requires an active turn context",
            ))
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["command", "cwd"])?;
            let command = required_string(&arguments, "command")?;
            let cwd = optional_string(&arguments, "cwd")?;
            self.manager.spawn_command(
                &context.session_id,
                &self.workspace,
                &command,
                cwd.as_deref(),
            )
        })
    }

    fn on_turn_end(&self, session_id: &str) {
        self.manager.kill_session(session_id);
    }
}

/// 读取后台作业状态与输出（不需要审批）。
pub struct JobOutputTool {
    manager: Arc<JobManager>,
}

impl JobOutputTool {
    /// 构造工具。
    pub fn new(manager: Arc<JobManager>) -> Self {
        Self { manager }
    }
}

impl Tool for JobOutputTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: JOB_OUTPUT_TOOL.to_owned(),
            description: "Read the current status, exit code, stdout and stderr of a background job created in this session. Output is capped at 64 KiB per stream with truncation flags. Does not wait; poll again while status is running. A job id from another session is rejected as not found. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job id returned by run_in_background."
                    }
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("job_output requires an active turn context")) })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["job_id"])?;
            let job_id = required_string(&arguments, "job_id")?;
            self.manager.output(&context.session_id, &job_id)
        })
    }

    fn on_turn_end(&self, session_id: &str) {
        self.manager.kill_session(session_id);
    }
}

/// 终止本会话的后台作业进程树（需要审批）。
pub struct JobKillTool {
    manager: Arc<JobManager>,
}

impl JobKillTool {
    /// 构造工具。
    pub fn new(manager: Arc<JobManager>) -> Self {
        Self { manager }
    }
}

impl Tool for JobKillTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: JOB_KILL_TOOL.to_owned(),
            description: "Terminate a background job's entire process tree in this session after user approval. Returns JSON with job_id, the resulting status and whether a running process was killed. Killing an already finished job is not an error. A job id from another session is rejected as not found. Requires approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "job_id": {
                        "type": "string",
                        "description": "Job id returned by run_in_background."
                    }
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("job_kill requires an active turn context")) })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &["job_id"])?;
            let job_id = required_string(&arguments, "job_id")?;
            self.manager.kill(&context.session_id, &job_id)
        })
    }

    fn on_turn_end(&self, session_id: &str) {
        self.manager.kill_session(session_id);
    }
}

/// 列出本会话的后台作业（不需要审批）。
pub struct JobListTool {
    manager: Arc<JobManager>,
}

impl JobListTool {
    /// 构造工具。
    pub fn new(manager: Arc<JobManager>) -> Self {
        Self { manager }
    }
}

impl Tool for JobListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: JOB_LIST_TOOL.to_owned(),
            description: "List background jobs created in this session, ordered by creation, with job_id, status (running/exited/killed/failed), exit_code, captured output sizes and truncation flags. Jobs from other sessions are never shown. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("job_list requires an active turn context")) })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            reject_unknown_arguments(&arguments, &[])?;
            Ok(self.manager.list(&context.session_id))
        })
    }

    fn on_turn_end(&self, session_id: &str) {
        self.manager.kill_session(session_id);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use super::*;

    fn fake_job(
        manager: &JobManager,
        session_id: &str,
        job_id: &str,
        kill_calls: &Arc<AtomicUsize>,
    ) -> Arc<JobRecord> {
        let calls = Arc::clone(kill_calls);
        let tree = Arc::new(ProcessTree::fake_for_test(999_999, move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        }));
        let record = Arc::new(JobRecord {
            id: job_id.to_owned(),
            session_id: session_id.to_owned(),
            command: "fake job".to_owned(),
            cwd: ".".to_owned(),
            seq: 1,
            tree,
            stdout: Arc::new(Mutex::new(Captured::default())),
            stderr: Arc::new(Mutex::new(Captured::default())),
            state: Mutex::new(JobState {
                status: JobStatus::Running,
                exit_code: None,
                error: None,
            }),
            kill_requested: KillFlag::default(),
        });
        manager
            .inner
            .jobs
            .lock()
            .expect("jobs lock")
            .insert(job_id.to_owned(), Arc::clone(&record));
        record
    }

    #[test]
    fn finished_job_ignores_repeated_kill_and_turn_end_cleanup() {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = JobManager::new();
        let record = fake_job(&manager, "session-finished", "job-finished", &calls);
        record.finish(JobStatus::Exited, Some(0), None);

        let killed: Value = serde_json::from_str(
            &manager
                .kill("session-finished", "job-finished")
                .expect("killing a finished job is not an error"),
        )
        .expect("kill JSON");
        assert_eq!(killed["status"], "exited", "{killed}");
        assert_eq!(killed["killed"], false, "{killed}");

        manager.kill_session("session-finished");
        drop(record);
        drop(manager);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "a finished job must not kill its old process group on kill, turn end, or Drop"
        );
    }

    #[test]
    fn dropping_manager_does_not_terminate_a_finished_job() {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = JobManager::new();
        let record = fake_job(&manager, "session-drop", "job-drop", &calls);
        record.finish(JobStatus::Exited, Some(0), None);
        drop(record);
        drop(manager);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "JobManagerInner::drop must not kill a finished job's old process group"
        );
    }

    #[test]
    fn killing_running_job_terminates_once_and_disarms_later_cleanup() {
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = JobManager::new();
        let _record = fake_job(&manager, "session-kill", "job-kill", &calls);

        let first: Value = serde_json::from_str(
            &manager
                .kill("session-kill", "job-kill")
                .expect("first kill must succeed"),
        )
        .expect("kill JSON");
        assert_eq!(first["status"], "killed", "{first}");
        assert_eq!(first["killed"], true, "{first}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let second: Value = serde_json::from_str(
            &manager
                .kill("session-kill", "job-kill")
                .expect("repeated kill must be a no-op"),
        )
        .expect("kill JSON");
        assert_eq!(second["status"], "killed", "{second}");
        assert_eq!(second["killed"], false, "{second}");
        manager.kill_session("session-kill");
        drop(manager);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "later kill/turn-end/Drop cleanup must not kill the process group again"
        );
    }
}
