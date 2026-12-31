//! P0-1 核心工具包的真实端到端测试：真实临时工作区、系统 shell/子进程树、真实 `git`，
//! 以及通过 `AgentRuntime` + 审批门的工具循环。不访问外网。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chiron_engine::tools::{
    GitDiffTool, GitStatusTool, JOB_LIST_TOOL, JOB_MAX_OUTPUT_BYTES, JobKillTool, JobListTool,
    JobManager, JobOutputTool, RunInBackgroundTool, SHELL_MAX_STDOUT_BYTES, ShellExecTool,
    agent_tool_registry, new_tool_registry,
};
use chiron_engine::workspace::Workspace;
use chiron_engine::{
    AgentRuntime, ApprovalDecision, ApprovalFuture, ApprovalGate, ApprovalRequest, CancelHandle,
    EventType, MockProvider, MockStep, ProviderEvent, ProviderMessage, RunEvent, Tool,
    ToolApproval, ToolCall, ToolContext, ToolDefinition, ToolError, ToolFuture, ToolRegistry,
    TurnRequest, TurnStatus, Usage,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// 临时工作区与系统命令辅助
// ---------------------------------------------------------------------------

struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-engine-tools-{label}-{}-{}",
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

async fn call_tool(tool: &dyn Tool, session: &str, arguments: Value) -> Result<String, ToolError> {
    let context = ToolContext::new(session, "turn-tools-test", CancelHandle::new());
    tool.execute_with_context(
        arguments.as_object().expect("arguments object").clone(),
        &context,
    )
    .await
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

fn echo_command(text: &str) -> String {
    format!("echo {text}")
}

fn write_file_command(relative: &str, text: &str) -> String {
    if cfg!(windows) {
        format!("echo {text}> {relative}")
    } else {
        format!("printf '%s' '{text}' > '{relative}'")
    }
}

fn large_output_command() -> &'static str {
    if cfg!(windows) {
        "for /L %i in (1,1,10000) do @echo 0123456789"
    } else {
        "yes 0123456789 | head -c 200000"
    }
}

/// 外层 shell 通过 `start /WAIT`（Windows）或子 `sh`（Unix）启动一个真正的孙进程；孙进程
/// 在约 2 秒后写 `marker.txt`。如果只杀掉直接子进程，这个文件就会出现。
fn delayed_grandchild_marker_command() -> &'static str {
    if cfg!(windows) {
        "start \"\" /B /WAIT cmd.exe /D /C \"ping -n 3 127.0.0.1 >NUL & echo survived> marker.txt\""
    } else {
        "sh -c 'sleep 2; echo survived > marker.txt'"
    }
}

fn delayed_grandchild_with_start_marker_command() -> &'static str {
    if cfg!(windows) {
        "echo started> started.txt & start \"\" /B /WAIT cmd.exe /D /C \"ping -n 3 127.0.0.1 >NUL & echo survived> marker.txt\""
    } else {
        "echo started > started.txt; sh -c 'sleep 2; echo survived > marker.txt'"
    }
}

fn background_ready_command() -> &'static str {
    if cfg!(windows) {
        "echo job-ready & ping -n 30 127.0.0.1 >NUL"
    } else {
        "echo job-ready; sleep 30"
    }
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn git(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn init_repo(root: &Path) -> bool {
    git(root, &["init", "-q"])
        && git(root, &["config", "user.name", "Chiron Test"])
        && git(
            root,
            &["config", "user.email", "chiron-test@example.invalid"],
        )
        && git(root, &["config", "commit.gpgsign", "false"])
        && git(root, &["config", "core.autocrlf", "false"])
}

// ---------------------------------------------------------------------------
// 运行时辅助：MockProvider 步骤、事件与审批门
// ---------------------------------------------------------------------------

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
    }
}

fn tool_step(calls: Vec<ToolCall>, tokens: (u64, u64)) -> MockStep {
    let mut events: Vec<ProviderEvent> = calls.into_iter().map(ProviderEvent::ToolCall).collect();
    events.push(ProviderEvent::Finished {
        finish_reason: Some("tool_calls".to_owned()),
        usage: usage(tokens.0, tokens.1),
    });
    Ok(events)
}

fn text_step(chunks: &[&str], tokens: (u64, u64)) -> MockStep {
    let mut events: Vec<ProviderEvent> = chunks
        .iter()
        .map(|chunk| ProviderEvent::TextDelta((*chunk).to_owned()))
        .collect();
    events.push(ProviderEvent::Finished {
        finish_reason: Some("stop".to_owned()),
        usage: usage(tokens.0, tokens.1),
    });
    Ok(events)
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall::new(id, name, arguments.to_string())
}

fn turn_request(session: &str) -> TurnRequest {
    TurnRequest {
        session_id: session.to_owned(),
        turn_id: "turn-tools".to_owned(),
        messages: vec![ProviderMessage::User("run the tools".to_owned())],
    }
}

fn drain(receiver: &mut mpsc::Receiver<RunEvent>) -> Vec<RunEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn types(events: &[RunEvent]) -> Vec<EventType> {
    events.iter().map(|event| event.r#type).collect()
}

struct FixedGate {
    decision: ApprovalDecision,
    reason: Option<String>,
}

impl FixedGate {
    fn approve() -> Arc<dyn ApprovalGate> {
        Arc::new(Self {
            decision: ApprovalDecision::Approve,
            reason: None,
        })
    }

    fn reject(reason: &str) -> Arc<dyn ApprovalGate> {
        Arc::new(Self {
            decision: ApprovalDecision::Reject,
            reason: Some(reason.to_owned()),
        })
    }
}

impl ApprovalGate for FixedGate {
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
        let mut approval =
            ToolApproval::with_decision(request.session_id, request.call.id, self.decision);
        if let Some(reason) = &self.reason {
            approval = approval.with_reason(reason.clone());
        }
        Box::pin(async move { Ok(approval) })
    }
}

struct RecordingApproveGate {
    requested: Arc<Mutex<Vec<String>>>,
}

impl ApprovalGate for RecordingApproveGate {
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
        self.requested
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.call.id.clone());
        let approval = ToolApproval::with_decision(
            request.session_id,
            request.call.id,
            ApprovalDecision::Approve,
        );
        Box::pin(async move { Ok(approval) })
    }
}

async fn run_turn(
    runtime: &AgentRuntime,
    request: TurnRequest,
    cancel: &CancelHandle,
    capacity: usize,
) -> (chiron_engine::TurnOutcome, Vec<RunEvent>) {
    let (sender, mut receiver) = mpsc::channel(capacity);
    let outcome = runtime
        .run_turn(request, &sender, cancel)
        .await
        .expect("event receiver stays open");
    drop(sender);
    (outcome, drain(&mut receiver))
}

// ---------------------------------------------------------------------------
// shell_exec
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_exec_runs_in_guarded_workspace_cwd_and_caps_each_stream() {
    let (_tree, root, workspace) = fixture("shell-basic");
    fs::create_dir_all(root.join("sub")).expect("create subdirectory");
    let tool = ShellExecTool::new(Arc::clone(&workspace));

    let output = call_tool(
        &tool,
        "session-a",
        json!({"command": echo_command("hello")}),
    )
    .await
    .expect("echo must run");
    let value: Value = serde_json::from_str(&output).expect("shell output is JSON");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["success"], true, "{value}");
    assert!(
        value["stdout"].as_str().unwrap().contains("hello"),
        "{value}"
    );
    assert_eq!(value["stdout_truncated"], false);
    assert_eq!(value["stderr_truncated"], false);
    assert_eq!(value["cwd"], ".");

    // 工作区相对的 cwd 生效，生成的文件落在该子目录。
    let command = write_file_command("made.txt", "made");
    let output = call_tool(
        &tool,
        "session-a",
        json!({"command": command, "cwd": "sub"}),
    )
    .await
    .expect("command with relative cwd must run");
    let value: Value = serde_json::from_str(&output).expect("shell output is JSON");
    assert_eq!(value["cwd"], "sub", "{value}");
    assert_eq!(
        fs::read_to_string(root.join("sub").join("made.txt"))
            .expect("file written in cwd")
            .trim(),
        "made"
    );
    assert!(!root.join("made.txt").exists(), "cwd must be honored");

    // 越界 cwd 一律在启动子进程前拒绝。
    for bad in ["..", "../outside", "sub/../..", "C:\\Windows", "/etc"] {
        let error = call_tool(
            &tool,
            "session-a",
            json!({"command": echo_command("nope"), "cwd": bad}),
        )
        .await
        .expect_err("cwd outside the workspace must be rejected");
        assert!(
            error.message.contains("cwd"),
            "unexpected error for {bad}: {}",
            error.message
        );
    }

    // 超长输出继续排空但只保留上限内的字节，并分别标记截断。
    let output = call_tool(
        &tool,
        "session-a",
        json!({"command": large_output_command(), "timeout_ms": 30_000}),
    )
    .await
    .expect("large output command must finish");
    let value: Value = serde_json::from_str(&output).expect("shell output is JSON");
    assert_eq!(value["stdout_truncated"], true, "{value}");
    assert_eq!(value["stderr_truncated"], false, "{value}");
    assert!(
        value["stdout"].as_str().unwrap().len() <= SHELL_MAX_STDOUT_BYTES,
        "stdout text must stay within the cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_timeout_terminates_the_whole_process_tree_and_stays_within_the_timeout() {
    let (_tree, root, workspace) = fixture("shell-timeout");
    let tool = ShellExecTool::new(workspace);
    let error = call_tool(
        &tool,
        "session-a",
        json!({"command": delayed_grandchild_marker_command(), "timeout_ms": 300}),
    )
    .await
    .expect_err("a timed-out command must be an error, not a silent success");
    assert!(error.message.contains("timed out"), "{}", error.message);
    // 孙进程若存活会在约 2 秒后写出 marker.txt；等待足够久再断言没有孤儿。
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(
        !root.join("marker.txt").exists(),
        "a grandchild process survived the shell timeout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_cancellation_during_approved_shell_kills_the_tree_and_emits_one_terminal() {
    let (_tree, root, workspace) = fixture("shell-cancel");
    let registry = new_tool_registry(workspace);
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call(
                "call_shell_cancel",
                "shell_exec",
                json!({"command": delayed_grandchild_with_start_marker_command(), "timeout_ms": 30_000}),
            )],
            (1, 1),
        ),
        text_step(&["must not be reached"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::approve());
    let cancel = CancelHandle::new();
    let (sender, mut receiver) = mpsc::channel(128);
    let request = turn_request("session-cancel");
    let task = {
        let cancel = cancel.clone();
        tokio::spawn(async move { runtime.run_turn(request, &sender, &cancel).await })
    };
    assert!(
        wait_for_path(&root.join("started.txt"), Duration::from_secs(5)).await,
        "the approved shell command never started"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel must finish promptly")
        .expect("turn task must not panic")
        .expect("event receiver must stay open");
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    let events = drain(&mut receiver);
    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::Cancelled,
        ],
        "cancellation must not emit a tool_result or a done event"
    );
    let last = events.last().expect("terminal event");
    assert_eq!(last.seq, Some(events.len() as u64));
    // 已取消调用的错误工具消息仍然补入回合历史，便于继续对话。
    assert!(
        outcome
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::Tool { is_error: true, .. })),
        "cancelled tool call must be repaired in the message history"
    );
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(
        !root.join("marker.txt").exists(),
        "a grandchild process survived turn cancellation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_approval_never_executes_shell_and_reports_a_denial_to_the_model() {
    let (_tree, root, workspace) = fixture("shell-reject");
    let registry = new_tool_registry(workspace);
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call(
                "call_shell_reject",
                "shell_exec",
                json!({"command": write_file_command("blocked.txt", "blocked")}),
            )],
            (2, 3),
        ),
        text_step(&["understood"], (4, 5)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::reject("not allowed"));
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-reject"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        !root.join("blocked.txt").exists(),
        "rejected command must not run"
    );
    let tool_result = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("a tool result event");
    assert_eq!(tool_result.data_field("error"), Some(&Value::Bool(true)));
    let content = tool_result
        .data_field("content")
        .and_then(Value::as_str)
        .expect("tool result content");
    assert!(content.contains("denied by user"), "{content}");
    assert!(content.contains("not allowed"), "{content}");
    // 审批后模型收到错误结果并继续，最终正常完成。
    assert!(
        outcome
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::Tool { is_error: true, .. }))
    );
}

// ---------------------------------------------------------------------------
// 并行只读工具 / 串行审批工具
// ---------------------------------------------------------------------------

struct DelayTool {
    name: &'static str,
    delay: Duration,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl Tool for DelayTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: format!("delay tool {}", self.name),
            parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        let delay = self.delay;
        let active = Arc::clone(&self.active);
        let max_active = Arc::clone(&self.max_active);
        Box::pin(async move {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(self.name.to_owned())
        })
    }
}

fn delay_tool(
    name: &'static str,
    delay: Duration,
    active: &Arc<AtomicUsize>,
    max_active: &Arc<AtomicUsize>,
) -> DelayTool {
    DelayTool {
        name,
        delay,
        active: Arc::clone(active),
        max_active: Arc::clone(max_active),
    }
}

#[tokio::test]
async fn parallel_read_only_calls_overlap_while_results_and_events_keep_call_order() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            delay_tool(
                "slow_read",
                Duration::from_millis(180),
                &active,
                &max_active,
            ),
            false,
        )
        .expect("register slow read");
    registry
        .register(
            delay_tool("fast_read", Duration::from_millis(10), &active, &max_active),
            false,
        )
        .expect("register fast read");
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![
                call("call_slow", "slow_read", json!({})),
                call("call_fast", "fast_read", json!({})),
            ],
            (1, 1),
        ),
        text_step(&["finished"], (2, 2)),
    ]));
    let runtime = AgentRuntime::new(provider, Arc::new(registry), FixedGate::reject("unused"));
    let started = Instant::now();
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-parallel"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        2,
        "the two read-only calls must actually overlap"
    );
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "overlapping calls should finish near the slowest delay"
    );
    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::ToolCall,
            EventType::ToolResult,
            EventType::ToolResult,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ],
        "no approval event, no lost or duplicated events"
    );
    for (index, event) in events.iter().enumerate() {
        assert_eq!(
            event.seq,
            Some(index as u64 + 1),
            "seq must stay contiguous"
        );
        assert_eq!(event.id, Some(format!("turn-tools:{}", index + 1)));
    }
    let results: Vec<(&str, &str)> = events
        .iter()
        .filter(|event| event.r#type == EventType::ToolResult)
        .map(|event| {
            (
                event.data_field("id").and_then(Value::as_str).unwrap(),
                event.data_field("content").and_then(Value::as_str).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        results,
        vec![("call_slow", "slow_read"), ("call_fast", "fast_read")],
        "results must be emitted in the model's call order"
    );
    let tool_messages: Vec<(String, String)> = outcome
        .messages
        .iter()
        .filter_map(|message| match message {
            ProviderMessage::Tool {
                tool_call_id,
                content,
                ..
            } => Some((tool_call_id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_messages,
        vec![
            ("call_slow".to_owned(), "slow_read".to_owned()),
            ("call_fast".to_owned(), "fast_read".to_owned()),
        ],
        "tool messages must be appended once in call order"
    );
}

#[tokio::test]
async fn approval_tools_stay_serial_even_when_requested_together() {
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            delay_tool(
                "guarded_write",
                Duration::from_millis(60),
                &active,
                &max_active,
            ),
            true,
        )
        .expect("register guarded write");
    let requested = Arc::new(Mutex::new(Vec::new()));
    let gate = Arc::new(RecordingApproveGate {
        requested: Arc::clone(&requested),
    });
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![
                call("call_write_1", "guarded_write", json!({})),
                call("call_write_2", "guarded_write", json!({})),
            ],
            (1, 1),
        ),
        text_step(&["done"], (2, 2)),
    ]));
    let runtime = AgentRuntime::new(provider, Arc::new(registry), gate);
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-serial"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "approval/guarded tools must not run concurrently"
    );
    assert_eq!(
        requested
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone(),
        vec!["call_write_1".to_owned(), "call_write_2".to_owned()]
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.r#type == EventType::Approval)
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.r#type == EventType::ToolResult)
            .count(),
        2
    );
}

// ---------------------------------------------------------------------------
// 后台作业
// ---------------------------------------------------------------------------

async fn wait_job(
    output_tool: &JobOutputTool,
    session: &str,
    job_id: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let text = call_tool(output_tool, session, json!({"job_id": job_id}))
            .await
            .expect("job_output must succeed for the owning session");
        let value: Value = serde_json::from_str(&text).expect("job output is JSON");
        if predicate(&value) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background job state: {value}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_jobs_run_real_processes_isolate_sessions_and_report_output() {
    let (_tree, _root, workspace) = fixture("jobs-basic");
    let manager = Arc::new(JobManager::new());
    let run = RunInBackgroundTool::new(Arc::clone(&manager), Arc::clone(&workspace));
    let output = JobOutputTool::new(Arc::clone(&manager));
    let kill = JobKillTool::new(Arc::clone(&manager));
    let list = JobListTool::new(Arc::clone(&manager));

    let started = call_tool(
        &run,
        "session-a",
        json!({"command": background_ready_command()}),
    )
    .await
    .expect("background job must start");
    let started: Value = serde_json::from_str(&started).expect("start JSON");
    let job_id = started["job_id"].as_str().expect("job id").to_owned();
    assert_eq!(started["status"], "running");

    let value = wait_job(&output, "session-a", &job_id, |value| {
        value["stdout"]
            .as_str()
            .is_some_and(|stdout| stdout.contains("job-ready"))
    })
    .await;
    assert_eq!(value["status"], "running", "{value}");
    assert!(value["exit_code"].is_null(), "{value}");
    assert_eq!(value["stderr_truncated"], false);

    // 另一个会话看不到、读不到也杀不掉这个作业。
    let other = call_tool(&output, "session-b", json!({"job_id": job_id}))
        .await
        .expect_err("cross-session job_output must fail");
    assert!(other.message.contains("not found"), "{}", other.message);
    let other = call_tool(&kill, "session-b", json!({"job_id": job_id}))
        .await
        .expect_err("cross-session job_kill must fail");
    assert!(other.message.contains("not found"), "{}", other.message);
    let other_list: Value =
        serde_json::from_str(&call_tool(&list, "session-b", json!({})).await.unwrap()).unwrap();
    assert_eq!(
        other_list["jobs"].as_array().unwrap().len(),
        0,
        "{other_list}"
    );
    let own_list: Value =
        serde_json::from_str(&call_tool(&list, "session-a", json!({})).await.unwrap()).unwrap();
    assert_eq!(own_list["jobs"][0]["job_id"], job_id.as_str(), "{own_list}");
    assert_eq!(own_list["jobs"][0]["status"], "running");

    let killed: Value = serde_json::from_str(
        &call_tool(&kill, "session-a", json!({"job_id": job_id}))
            .await
            .expect("owning session can kill"),
    )
    .unwrap();
    assert_eq!(killed["status"], "killed", "{killed}");
    assert_eq!(killed["killed"], true);
    let value = wait_job(&output, "session-a", &job_id, |value| {
        value["status"] == "killed"
    })
    .await;
    assert!(value["exit_code"].is_null(), "{value}");

    // 大量输出：真实排空、保留上限并标记截断，进程正常退出。
    let started: Value = serde_json::from_str(
        &call_tool(
            &run,
            "session-a",
            json!({"command": large_output_command(), "cwd": "."}),
        )
        .await
        .expect("large background job must start"),
    )
    .unwrap();
    let big_id = started["job_id"].as_str().expect("job id").to_owned();
    let value = wait_job(&output, "session-a", &big_id, |value| {
        value["status"] != "running"
    })
    .await;
    assert_eq!(value["status"], "exited", "{value}");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["stdout_truncated"], true, "{value}");
    assert_eq!(value["stderr_truncated"], false, "{value}");
    assert!(
        value["stdout"].as_str().unwrap().len() <= JOB_MAX_OUTPUT_BYTES,
        "background stdout must stay within its cap"
    );
    assert!(
        value["stdout_bytes"].as_u64().unwrap() as usize > JOB_MAX_OUTPUT_BYTES,
        "the raw byte total should show that output was dropped"
    );
    // 作业仍在列表中，状态为 exited。
    let own_list: Value =
        serde_json::from_str(&call_tool(&list, "session-a", json!({})).await.unwrap()).unwrap();
    let listed: Vec<&Value> = own_list["jobs"].as_array().unwrap().iter().collect();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .any(|job| job["job_id"] == big_id.as_str() && job["status"] == "exited")
    );
    assert_eq!(own_list["jobs"][0]["job_id"], job_id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_kill_and_turn_end_cleanup_terminate_grandchildren_without_touching_other_sessions() {
    let (_tree, root, workspace) = fixture("jobs-tree");
    let manager = Arc::new(JobManager::new());
    let run = RunInBackgroundTool::new(Arc::clone(&manager), Arc::clone(&workspace));
    let output = JobOutputTool::new(Arc::clone(&manager));
    let kill = JobKillTool::new(Arc::clone(&manager));
    let list = JobListTool::new(Arc::clone(&manager));

    // 会话 A 的作业：孙进程会在约 2 秒后写 marker。杀掉后它绝不能写。
    let started: Value = serde_json::from_str(
        &call_tool(
            &run,
            "session-a",
            json!({"command": delayed_grandchild_marker_command()}),
        )
        .await
        .expect("start tree job"),
    )
    .unwrap();
    let job_a = started["job_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let killed: Value = serde_json::from_str(
        &call_tool(&kill, "session-a", json!({"job_id": job_a}))
            .await
            .expect("kill tree job"),
    )
    .unwrap();
    assert_eq!(killed["status"], "killed");
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(
        !root.join("marker.txt").exists(),
        "background job_kill left a grandchild process alive"
    );

    // 会话 B 的作业在回合结束清理时应被终止，而会话 A 的已完成作业列表不受影响。
    let a_list_before: Value =
        serde_json::from_str(&call_tool(&list, "session-a", json!({})).await.unwrap()).unwrap();
    let started: Value = serde_json::from_str(
        &call_tool(
            &run,
            "session-b",
            json!({"command": delayed_grandchild_marker_command()}),
        )
        .await
        .expect("start session-b tree job"),
    )
    .unwrap();
    let job_b = started["job_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(250)).await;
    run.on_turn_end("session-b");
    let missing = call_tool(&output, "session-b", json!({"job_id": job_b}))
        .await
        .expect_err("turn-end cleanup removes the job");
    assert!(missing.message.contains("not found"), "{}", missing.message);
    let b_list: Value =
        serde_json::from_str(&call_tool(&list, "session-b", json!({})).await.unwrap()).unwrap();
    assert_eq!(b_list["jobs"].as_array().unwrap().len(), 0);
    let a_list_after: Value =
        serde_json::from_str(&call_tool(&list, "session-a", json!({})).await.unwrap()).unwrap();
    assert_eq!(a_list_before["jobs"], a_list_after["jobs"]);
    assert_eq!(a_list_after["jobs"].as_array().unwrap().len(), 1);
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(
        !root.join("marker.txt").exists(),
        "turn-end cleanup left a grandchild process alive"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_cleanup_hook_terminates_background_jobs_at_turn_end() {
    let (_tree, root, workspace) = fixture("jobs-runtime-cleanup");
    // 在后台作业启动后再执行一个耗时的只读工具，确保子进程有机会真正启动；随后回合结束
    // 钩子仍必须把它的整棵进程树清理掉。
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut extra = ToolRegistry::new();
    extra
        .register(
            delay_tool(
                "slow_read",
                Duration::from_millis(450),
                &active,
                &max_active,
            ),
            false,
        )
        .expect("register slow read");
    let registry = Arc::new(new_tool_registry(Arc::clone(&workspace)).merged_with(&extra));
    // 保留一个独立句柄，证明进程是被回合结束钩子杀掉，而不是因为注册表被 drop。
    let kept_registry = Arc::clone(&registry);
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![
                call(
                    "call_bg",
                    "run_in_background",
                    json!({"command": delayed_grandchild_with_start_marker_command()}),
                ),
                call("call_slow", "slow_read", json!({})),
            ],
            (1, 1),
        ),
        text_step(&["started"], (2, 2)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::approve());
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-hook"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::Approval),
        "run_in_background must pass through the approval gate"
    );
    assert!(
        root.join("started.txt").exists(),
        "the background command should have started while the slow read tool was running"
    );
    tokio::time::sleep(Duration::from_millis(2_600)).await;
    assert!(
        !root.join("marker.txt").exists(),
        "the runtime's turn-end hook must terminate background process trees"
    );
    assert_eq!(
        kept_registry
            .definitions()
            .iter()
            .filter(|definition| definition.name == "shell_exec")
            .count(),
        1
    );
}

// ---------------------------------------------------------------------------
// git_status / git_diff
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_tools_return_real_status_and_diff_and_reject_bad_arguments() {
    let (_tree, root, workspace) = fixture("git-tools");
    if !git_available() {
        eprintln!("skipping git tool test: system git is unavailable");
        return;
    }
    assert!(init_repo(&root), "git init must succeed");
    fs::write(root.join("file.txt"), "one\n").expect("write tracked file");
    assert!(git(&root, &["add", "file.txt"]));
    assert!(git(&root, &["commit", "-m", "initial"]));
    let status_tool = GitStatusTool::new(Arc::clone(&workspace));
    let diff_tool = GitDiffTool::new(Arc::clone(&workspace));

    let status: Value = serde_json::from_str(
        &call_tool(&status_tool, "session-git", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status["clean"], true, "{status}");
    assert!(status["branch"].is_string(), "{status}");
    assert!(status["entries"].as_array().unwrap().is_empty());

    fs::write(root.join("file.txt"), "two\n").expect("modify tracked file");
    let status: Value = serde_json::from_str(
        &call_tool(&status_tool, "session-git", json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status["clean"], false, "{status}");
    let entry = &status["entries"][0];
    assert_eq!(entry["path"], "file.txt");
    assert_eq!(entry["untracked"], false);

    let diff: Value = serde_json::from_str(
        &call_tool(&diff_tool, "session-git", json!({"staged": false}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(diff["staged"], false);
    let patch = diff["diff"].as_str().expect("diff text");
    assert!(patch.contains("-one") && patch.contains("+two"), "{patch}");
    assert!(!patch.contains("C:\\"), "diff must not include host paths");

    assert!(git(&root, &["add", "file.txt"]));
    let staged: Value = serde_json::from_str(
        &call_tool(&diff_tool, "session-git", json!({"staged": true}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(staged["staged"], true);
    assert!(
        staged["diff"].as_str().unwrap().contains("+two"),
        "{staged}"
    );

    // 只读校验：工具的调用不改变 HEAD / index。
    let head_before = git_output(&root, &["rev-parse", "HEAD"]);
    assert!(head_before.is_some());
    let _ = call_tool(&status_tool, "session-git", json!({}))
        .await
        .unwrap();
    let _ = call_tool(&diff_tool, "session-git", json!({}))
        .await
        .unwrap();
    assert_eq!(git_output(&root, &["rev-parse", "HEAD"]), head_before);
    assert!(git_output(&root, &["diff", "--cached", "--name-only"]).is_some());

    // 参数类型错误/未知字段不会触发任何 git 操作。
    for bad in [json!({"staged": "yes"}), json!({"unknown": true})] {
        let error = call_tool(&diff_tool, "session-git", bad)
            .await
            .expect_err("invalid git_diff arguments must be rejected");
        assert!(error.message.contains("argument"), "{}", error.message);
    }
    let error = call_tool(&status_tool, "session-git", json!({"staged": true}))
        .await
        .expect_err("git_status takes no arguments");
    assert!(
        error.message.contains("unknown argument"),
        "{}",
        error.message
    );

    // 不是仓库的工作区给出明确失败，而不是空成功。
    let (_plain_tree, _plain_root, plain) = fixture("git-none");
    let plain_status = GitStatusTool::new(plain);
    let error = call_tool(&plain_status, "session-git", json!({}))
        .await
        .expect_err("non-repository status must fail");
    assert!(
        error.message.contains("repository"),
        "unexpected non-repo error: {}",
        error.message
    );
}

fn git_output(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

// ---------------------------------------------------------------------------
// 注册表审批策略
// ---------------------------------------------------------------------------

#[test]
fn tool_registry_marks_shell_background_and_kill_as_approval_required() {
    let (_tree, _root, workspace) = fixture("registry-policy");
    let registry = new_tool_registry(Arc::clone(&workspace));
    let expected = [
        ("shell_exec", true),
        ("web_fetch", false),
        ("git_status", false),
        ("git_diff", false),
        ("git_log", false),
        ("git_commit", true),
        ("git_branch", true),
        ("git_restore", true),
        ("run_in_background", true),
        ("job_output", false),
        ("job_kill", true),
        ("job_list", false),
        ("execute_python", true),
        ("todo_write", false),
    ];
    for (name, requires_approval) in expected {
        assert_eq!(
            registry.approval_required(name),
            Some(requires_approval),
            "unexpected approval policy for {name}"
        );
    }
    assert_eq!(registry.definitions().len(), expected.len());
    assert_eq!(JOB_LIST_TOOL, "job_list");

    let full = agent_tool_registry(workspace);
    for (name, requires_approval) in [
        ("list_files", false),
        ("read_file", false),
        ("search_files", false),
        ("write_file", true),
        ("edit_file", true),
        ("shell_exec", true),
        ("web_fetch", false),
        ("run_in_background", true),
        ("job_kill", true),
        ("job_output", false),
        ("job_list", false),
        ("git_status", false),
        ("git_diff", false),
        ("git_log", false),
        ("git_commit", true),
        ("git_branch", true),
        ("git_restore", true),
        ("execute_python", true),
        ("todo_write", false),
    ] {
        assert_eq!(
            full.approval_required(name),
            Some(requires_approval),
            "unexpected full-registry approval policy for {name}"
        );
    }
    assert_eq!(
        full.definitions().len(),
        19,
        "5 file tools + 8 core tools + execute_python + todo_write + 4 git tools"
    );
}
