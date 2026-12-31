//! `execute_python` / `todo_write` 的真实测试：真实本机 Python 3 子进程、进程树清理、审批拒绝、
//! 会话隔离、非法输入与可观察状态。Python 用例依赖本机可用的 Python 3；无解释器用例使用空的
//! 候选列表以保持确定性。

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chiron_engine::tools::{
    EXECUTE_PYTHON_MAX_CODE_BYTES, EXECUTE_PYTHON_MAX_STDERR_BYTES,
    EXECUTE_PYTHON_MAX_STDOUT_BYTES, EXECUTE_PYTHON_MAX_TIMEOUT_MS, EXECUTE_PYTHON_TOOL,
    ExecutePythonTool, PythonInterpreter, TODO_MAX_CONTENT_BYTES, TODO_MAX_ITEMS,
    TODO_MAX_SESSIONS, TODO_WRITE_TOOL, TodoItem, TodoStatus, TodoStore, TodoWriteTool,
    agent_tool_registry, new_tool_registry,
};
use chiron_engine::workspace::Workspace;
use chiron_engine::{
    AgentRuntime, ApprovalDecision, ApprovalFuture, ApprovalGate, ApprovalRequest, CancelHandle,
    EventType, MockProvider, MockStep, ProviderEvent, ProviderMessage, RunEvent, Tool,
    ToolApproval, ToolCall, ToolContext, ToolError, TurnOutcome, TurnRequest, TurnStatus, Usage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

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
            "chiron-engine-code-tools-{label}-{}-{}",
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
        "code-tools-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

async fn call_tool(tool: &dyn Tool, session: &str, arguments: Value) -> Result<String, ToolError> {
    let context = ToolContext::new(session, "turn-code-tools-test", CancelHandle::new());
    tool.execute_with_context(
        arguments.as_object().expect("arguments object").clone(),
        &context,
    )
    .await
}

async fn call_python(
    tool: &ExecutePythonTool,
    session: &str,
    arguments: Value,
) -> Result<Value, ToolError> {
    let output = call_tool(tool, session, arguments).await?;
    let value: Value = serde_json::from_str(&output).expect("execute_python output is JSON");
    Ok(value)
}

async fn call_todo(tool: &TodoWriteTool, session: &str, todos: Value) -> Result<Value, ToolError> {
    let output = call_tool(tool, session, json!({ "todos": todos })).await?;
    let value: Value = serde_json::from_str(&output).expect("todo_write output is JSON");
    Ok(value)
}

// ---------------------------------------------------------------------------
// execute_python
// ---------------------------------------------------------------------------

#[test]
fn execute_python_contract_declares_real_python_risk_limits_and_approval_policy() {
    let (_tree, _root, workspace) = fixture("python-contract");
    let registry = new_tool_registry(Arc::clone(&workspace));
    assert_eq!(registry.approval_required(EXECUTE_PYTHON_TOOL), Some(true));
    assert_eq!(registry.approval_required(TODO_WRITE_TOOL), Some(false));
    let names: Vec<String> = registry
        .definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(
        names
            .iter()
            .any(|name| name.as_str() == EXECUTE_PYTHON_TOOL)
    );
    assert!(names.iter().any(|name| name.as_str() == TODO_WRITE_TOOL));

    let tool = ExecutePythonTool::new(Arc::clone(&workspace));
    let definition = tool.definition();
    let description = definition.description.to_lowercase();
    assert!(
        description.contains("not a sandbox"),
        "{}",
        definition.description
    );
    assert!(
        description.contains("network"),
        "{}",
        definition.description
    );
    assert!(description.contains("files"), "{}", definition.description);
    assert!(
        description.contains("approval"),
        "{}",
        definition.description
    );
    assert_eq!(definition.parameters["additionalProperties"], false);
    assert_eq!(definition.parameters["required"], json!(["code"]));
    let code_description = definition.parameters["properties"]["code"]["description"]
        .as_str()
        .expect("code description");
    assert!(code_description.contains("files"), "{code_description}");
    assert_eq!(
        definition.parameters["properties"]["timeout_ms"]["maximum"],
        json!(EXECUTE_PYTHON_MAX_TIMEOUT_MS)
    );

    let full = agent_tool_registry(workspace);
    assert_eq!(
        full.definitions().len(),
        19,
        "5 file tools + 8 core tools + 2 new tools + 4 git tools"
    );
    assert_eq!(full.approval_required(EXECUTE_PYTHON_TOOL), Some(true));
    assert_eq!(full.approval_required(TODO_WRITE_TOOL), Some(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_python_runs_real_python_in_workspace_cwd_with_a_minimal_environment() {
    let (_tree, root, workspace) = fixture("python-basic");
    fs::create_dir_all(root.join("sub")).expect("create subdirectory");
    let tool = ExecutePythonTool::new(Arc::clone(&workspace));
    let session = unique_session("python-basic");

    let code = r#"
import os, sys
print("sum", 6 * 7)
print("cwd_base", os.path.basename(os.getcwd()))
print("github_token", os.environ.get("GITHUB_TOKEN", "absent"))
print("openai_key", os.environ.get("OPENAI_API_KEY", "absent"))
print("user_profile", os.environ.get("USERPROFILE" if os.name == "nt" else "USER", "absent"))
print("to_err", file=sys.stderr)
"#;
    let value = call_python(&tool, &session, json!({ "code": code }))
        .await
        .expect("real Python must run");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["success"], true, "{value}");
    let stdout = value["stdout"].as_str().expect("stdout string");
    assert!(stdout.contains("sum 42"), "{stdout}");
    assert!(stdout.contains("cwd_base workspace"), "{stdout}");
    assert!(stdout.contains("github_token absent"), "{stdout}");
    assert!(stdout.contains("openai_key absent"), "{stdout}");
    assert!(stdout.contains("user_profile absent"), "{stdout}");
    assert!(
        value["stderr"].as_str().unwrap().contains("to_err"),
        "{value}"
    );
    assert_eq!(value["stdout_truncated"], false);
    assert_eq!(value["stderr_truncated"], false);
    assert_eq!(value["truncated"], false);
    assert_eq!(value["cwd"], ".", "{value}");

    // 工作区相对 cwd 生效。
    let value = call_python(
        &tool,
        &session,
        json!({
            "code": "import os; print(os.path.basename(os.getcwd()))",
            "cwd": "sub"
        }),
    )
    .await
    .expect("relative cwd must work");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["cwd"], "sub", "{value}");
    assert_eq!(value["stdout"].as_str().unwrap().trim(), "sub");

    // 越界 cwd 在启动 Python 前拒绝。
    for bad in ["..", "../outside", "sub/../..", "C:\\Windows", "/etc"] {
        let error = call_python(&tool, &session, json!({ "code": "print(1)", "cwd": bad }))
            .await
            .expect_err("cwd outside the workspace must be rejected");
        assert!(
            error.message.contains("cwd"),
            "unexpected error for {bad}: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn execute_python_rejects_invalid_arguments_and_reports_missing_python_clearly() {
    let (_tree, _root, workspace) = fixture("python-invalid");
    let tool = ExecutePythonTool::new(Arc::clone(&workspace));
    let session = unique_session("python-invalid");
    let oversized = format!("x = '{}'", "a".repeat(EXECUTE_PYTHON_MAX_CODE_BYTES));
    let cases: Vec<(Value, &str)> = vec![
        (json!({}), "missing required argument"),
        (json!({ "code": "" }), "must not be empty"),
        (json!({ "code": "  \n\t" }), "must not be empty"),
        (json!({ "code": 42 }), "must be a string"),
        (json!({ "code": "print(1)", "timeout_ms": 0 }), "timeout_ms"),
        (
            json!({ "code": "print(1)", "timeout_ms": EXECUTE_PYTHON_MAX_TIMEOUT_MS + 1 }),
            "timeout_ms",
        ),
        (
            json!({ "code": "print(1)", "extra": true }),
            "unknown argument",
        ),
        (json!({ "code": oversized }), "byte limit"),
    ];
    for (arguments, needle) in cases {
        let error = call_python(&tool, &session, arguments.clone())
            .await
            .expect_err("invalid arguments must be rejected");
        assert!(
            error.message.contains(needle),
            "arguments {arguments}: {}",
            error.message
        );
    }

    // 没有可用解释器：明确报错，不伪造结果。
    let missing = ExecutePythonTool::with_interpreters(
        Arc::clone(&workspace),
        vec![PythonInterpreter::new("chiron-definitely-missing-python")],
    );
    let error = call_python(&missing, &session, json!({ "code": "print(1)" }))
        .await
        .expect_err("a missing interpreter must be an explicit error");
    assert!(
        error.message.contains("Python interpreter unavailable"),
        "{}",
        error.message
    );

    let empty = ExecutePythonTool::with_interpreters(Arc::clone(&workspace), Vec::new());
    let error = call_python(&empty, &session, json!({ "code": "print(1)" }))
        .await
        .expect_err("no candidates must be an explicit error");
    assert!(
        error.message.contains("Python interpreter unavailable"),
        "{}",
        error.message
    );
    assert!(error.message.contains("CHIRON_PYTHON"), "{}", error.message);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_python_caps_stdout_and_stderr_with_truncation_flags() {
    let (_tree, _root, workspace) = fixture("python-truncate");
    let tool = ExecutePythonTool::new(workspace);
    let code = r#"
import sys
sys.stdout.write("x" * 200000)
sys.stdout.flush()
sys.stderr.write("y" * 200000)
sys.stderr.flush()
"#;
    let value = call_python(
        &tool,
        &unique_session("python-truncate"),
        json!({ "code": code }),
    )
    .await
    .expect("large output must still exit successfully");
    assert_eq!(value["exit_code"], 0, "{value}");
    assert_eq!(value["stdout_truncated"], true);
    assert_eq!(value["stderr_truncated"], true);
    assert_eq!(value["truncated"], true);
    let stdout = value["stdout"].as_str().unwrap();
    let stderr = value["stderr"].as_str().unwrap();
    assert_eq!(stdout.len(), EXECUTE_PYTHON_MAX_STDOUT_BYTES);
    assert_eq!(stderr.len(), EXECUTE_PYTHON_MAX_STDERR_BYTES);
    assert!(stdout.bytes().all(|byte| byte == b'x'));
    assert!(stderr.bytes().all(|byte| byte == b'y'));
    assert_eq!(value["stdout_limit_bytes"], EXECUTE_PYTHON_MAX_STDOUT_BYTES);
    assert_eq!(value["stderr_limit_bytes"], EXECUTE_PYTHON_MAX_STDERR_BYTES);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_python_timeout_terminates_the_whole_process_tree() {
    let (_tree, root, workspace) = fixture("python-timeout");
    let tool = ExecutePythonTool::new(workspace);
    let code = r#"
import subprocess, sys, time
subprocess.Popen(
    [sys.executable, "-c", "import time; time.sleep(3); open('survived.txt','w').write('x')"],
    cwd=".",
)
print("spawned", flush=True)
time.sleep(30)
"#;
    let started = Instant::now();
    let error = call_python(
        &tool,
        &unique_session("python-timeout"),
        json!({ "code": code, "timeout_ms": 2000 }),
    )
    .await
    .expect_err("a timed-out Python run must be an error");
    assert!(error.message.contains("timed out"), "{}", error.message);
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "timeout must not wait for the sleeping Python process"
    );
    // 孙进程若存活会在约 3 秒后写出 marker；等待足够久再断言没有孤儿。
    tokio::time::sleep(Duration::from_millis(3600)).await;
    assert!(
        !root.join("survived.txt").exists(),
        "a Python grandchild process survived the timeout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_python_cancellation_stops_the_process_tree_and_reports_cancelled() {
    let (_tree, _root, workspace) = fixture("python-cancel");
    let tool = Arc::new(ExecutePythonTool::new(workspace));
    let cancel = CancelHandle::new();
    let session = unique_session("python-cancel");
    let task = {
        let tool = Arc::clone(&tool);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let context = ToolContext::new(&session, "turn-cancel", cancel);
            tool.execute_with_context(
                json!({
                    "code": "import time; print('started', flush=True); time.sleep(30)",
                    "timeout_ms": 30_000
                })
                .as_object()
                .expect("arguments object")
                .clone(),
                &context,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancellation must finish promptly")
        .expect("cancellation task must not panic");
    let error = result.expect_err("cancelled Python must be an error");
    assert!(error.message.contains("cancelled"), "{}", error.message);
}

// ---------------------------------------------------------------------------
// execute_python 通过运行时审批门
// ---------------------------------------------------------------------------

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
        turn_id: "turn-code-tools".to_owned(),
        messages: vec![ProviderMessage::User("run the tool".to_owned())],
    }
}

fn drain(receiver: &mut mpsc::Receiver<RunEvent>) -> Vec<RunEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

async fn run_turn(
    runtime: &AgentRuntime,
    request: TurnRequest,
    cancel: &CancelHandle,
    capacity: usize,
) -> (TurnOutcome, Vec<RunEvent>) {
    let (sender, mut receiver) = mpsc::channel(capacity);
    let outcome = runtime
        .run_turn(request, &sender, cancel)
        .await
        .expect("event receiver stays open");
    drop(sender);
    (outcome, drain(&mut receiver))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_execute_python_approval_never_launches_python() {
    let (_tree, root, workspace) = fixture("python-reject");
    let registry = new_tool_registry(workspace);
    let code = "open('blocked.txt', 'w').write('should never run')";
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call(
                "call_python_reject",
                EXECUTE_PYTHON_TOOL,
                json!({ "code": code }),
            )],
            (1, 1),
        ),
        text_step(&["understood"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::reject("python not allowed"));
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-python-reject"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        !root.join("blocked.txt").exists(),
        "rejected Python code must not run"
    );

    let approval = events
        .iter()
        .find(|event| event.r#type == EventType::Approval)
        .expect("an approval event before execution");
    let arguments = approval
        .data_field("arguments")
        .and_then(Value::as_str)
        .expect("approval arguments");
    assert!(arguments.contains("blocked.txt"), "{arguments}");
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::ToolResult)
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
    assert!(content.contains("python not allowed"), "{content}");
    assert!(
        outcome
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::Tool { is_error: true, .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_execute_python_runs_through_the_tool_registry() {
    let (_tree, _root, workspace) = fixture("python-approve");
    let registry = new_tool_registry(workspace);
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call(
                "call_python_ok",
                EXECUTE_PYTHON_TOOL,
                json!({ "code": "print('python-ok', 6 * 7)" }),
            )],
            (1, 1),
        ),
        text_step(&["done"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::approve());
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-python-approve"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::Approval),
        "execute_python must pass through the approval gate"
    );
    let tool_result = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("a tool result event");
    assert_ne!(
        tool_result.data_field("error"),
        Some(&Value::Bool(true)),
        "approved execute_python must not fail: {:?}",
        tool_result.data_field("content")
    );
    let content = tool_result
        .data_field("content")
        .and_then(Value::as_str)
        .expect("tool result content");
    let payload: Value = serde_json::from_str(content).expect("execute_python result is JSON");
    assert_eq!(payload["exit_code"], 0, "{payload}");
    assert!(
        payload["stdout"]
            .as_str()
            .unwrap_or_default()
            .contains("python-ok 42"),
        "{payload}"
    );
}

// ---------------------------------------------------------------------------
// todo_write
// ---------------------------------------------------------------------------

#[tokio::test]
async fn todo_write_adds_updates_removes_and_reports_observable_state() {
    let store = TodoStore::new();
    let tool = TodoWriteTool::new(store.clone());
    let session = unique_session("todo-lifecycle");

    let value = call_todo(
        &tool,
        &session,
        json!([
            { "content": "read the code", "status": "pending" },
            { "content": "write the fix", "status": "pending" }
        ]),
    )
    .await
    .expect("initial list must be accepted");
    assert_eq!(value["count"], 2, "{value}");
    assert_eq!(value["revision"], 1, "{value}");
    assert_eq!(
        value["summary"],
        json!({"pending": 2, "in_progress": 0, "completed": 0})
    );
    assert_eq!(value["rendered"], "[ ] read the code\n[ ] write the fix");
    assert_eq!(value["todos"][0]["content"], "read the code");
    assert_eq!(value["todos"][0]["status"], "pending");

    // 增加第三项、开始第一项、完成第二项（整份替换）。
    let value = call_todo(
        &tool,
        &session,
        json!([
            { "content": "read the code", "status": "in_progress" },
            { "content": "write the fix", "status": "completed" },
            { "content": "verify tests", "status": "pending" }
        ]),
    )
    .await
    .expect("updated list must be accepted");
    assert_eq!(value["count"], 3, "{value}");
    assert_eq!(value["revision"], 2, "{value}");
    assert_eq!(
        value["summary"],
        json!({"pending": 1, "in_progress": 1, "completed": 1})
    );
    assert_eq!(
        value["rendered"],
        "[~] read the code\n[x] write the fix\n[ ] verify tests"
    );
    assert_eq!(value["todos"][1]["status"], "completed");

    // 删除“write the fix”，完成第一项。
    let value = call_todo(
        &tool,
        &session,
        json!([
            { "content": "read the code", "status": "completed" },
            { "content": "verify tests", "status": "in_progress" }
        ]),
    )
    .await
    .expect("removal via full replacement must be accepted");
    assert_eq!(value["count"], 2, "{value}");
    assert_eq!(value["revision"], 3, "{value}");
    let listed = value["todos"].as_array().expect("todos array");
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["status"], "completed");
    assert_eq!(listed[1]["content"], "verify tests");
    assert!(listed.iter().all(|item| item["content"] != "write the fix"));

    let snapshot = store.snapshot(&session).expect("stored snapshot");
    assert_eq!(snapshot.revision, 3);
    assert_eq!(snapshot.count, 2);
    assert_eq!(
        snapshot.todos,
        vec![
            TodoItem {
                content: "read the code".to_owned(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                content: "verify tests".to_owned(),
                status: TodoStatus::InProgress,
            },
        ]
    );
}

#[tokio::test]
async fn todo_write_rejects_invalid_input_atomically_without_changing_the_previous_list() {
    let store = TodoStore::new();
    let tool = TodoWriteTool::new(store.clone());
    let session = unique_session("todo-invalid");

    call_todo(
        &tool,
        &session,
        json!([
            { "content": "keep me", "status": "pending" },
            { "content": "and me", "status": "completed" }
        ]),
    )
    .await
    .expect("baseline list must be accepted");

    let too_many: Vec<Value> = (0..=TODO_MAX_ITEMS)
        .map(|index| json!({ "content": format!("item {index}"), "status": "pending" }))
        .collect();
    let oversized = "x".repeat(TODO_MAX_CONTENT_BYTES + 1);
    let cases: Vec<(Value, &str)> = vec![
        (json!([]), "non-empty"),
        (json!("not a list"), "array"),
        (json!(null), "array"),
        (json!(["not an object"]), "must be an object"),
        (
            json!([{ "status": "pending" }]),
            "missing required field 'content'",
        ),
        (
            json!([{ "content": "x" }]),
            "missing required field 'status'",
        ),
        (
            json!([{ "content": "", "status": "pending" }]),
            "must not be empty",
        ),
        (
            json!([{ "content": "   ", "status": "pending" }]),
            "must not be empty",
        ),
        (
            json!([{ "content": 5, "status": "pending" }]),
            "content must be a string",
        ),
        (
            json!([{ "content": "x", "status": 1 }]),
            "status must be a string",
        ),
        (
            json!([{ "content": "x", "status": "blocked" }]),
            "must be one of pending",
        ),
        (
            json!([{ "content": "x", "status": "pending", "owner": "me" }]),
            "unknown field",
        ),
        (
            json!([{ "content": oversized, "status": "pending" }]),
            "byte limit",
        ),
        (json!(too_many), "at most"),
    ];
    for (todos, needle) in cases {
        let error = call_todo(&tool, &session, todos.clone())
            .await
            .expect_err("invalid todos must be rejected");
        assert!(
            error.message.contains(needle),
            "todos {todos}: {}",
            error.message
        );

        // 整份拒绝：校验失败后已保存的清单与修订号保持不变。
        let snapshot = store.snapshot(&session).expect("previous snapshot stays");
        assert_eq!(
            snapshot.revision, 1,
            "revision changed after invalid todos: {todos}"
        );
        assert_eq!(snapshot.count, 2);
        assert_eq!(snapshot.todos[0].content, "keep me");
    }

    let error = call_tool(
        &tool,
        &session,
        json!({ "todos": [{ "content": "x", "status": "pending" }], "extra": 1 }),
    )
    .await
    .expect_err("unknown top-level arguments must be rejected");
    assert!(
        error.message.contains("unknown argument"),
        "{}",
        error.message
    );

    let error = call_tool(&tool, &session, json!({}))
        .await
        .expect_err("missing todos must be rejected");
    assert!(
        error.message.contains("missing required argument"),
        "{}",
        error.message
    );

    let snapshot = store.snapshot(&session).expect("previous snapshot stays");
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.todos.len(), 2);

    // 非法的整份替换后，合法替换仍然从原修订号继续递增。
    let value = call_todo(
        &tool,
        &session,
        json!([{ "content": "recovered", "status": "in_progress" }]),
    )
    .await
    .expect("a valid replacement after failures must succeed");
    assert_eq!(value["revision"], 2);
    assert_eq!(value["count"], 1);
}

#[tokio::test]
async fn todo_write_isolates_sessions_and_shares_state_only_through_the_store() {
    let store = TodoStore::new();
    let tool_a = TodoWriteTool::new(store.clone());
    let tool_b = TodoWriteTool::new(store.clone());
    let session_a = unique_session("todo-a");
    let session_b = unique_session("todo-b");

    let a1 = call_todo(
        &tool_a,
        &session_a,
        json!([{ "content": "a first", "status": "pending" }]),
    )
    .await
    .expect("session a");
    let b1 = call_todo(
        &tool_b,
        &session_b,
        json!([{ "content": "b first", "status": "in_progress" }]),
    )
    .await
    .expect("session b");
    assert_eq!(a1["revision"], 1);
    assert_eq!(b1["revision"], 1);

    // 更新 session b 不影响 session a。
    let b2 = call_todo(
        &tool_b,
        &session_b,
        json!([{ "content": "b second", "status": "completed" }]),
    )
    .await
    .expect("session b update");
    assert_eq!(b2["revision"], 2);
    let a_snapshot = store.snapshot(&session_a).expect("session a snapshot");
    assert_eq!(a_snapshot.revision, 1);
    assert_eq!(a_snapshot.todos.len(), 1);
    assert_eq!(a_snapshot.todos[0].content, "a first");
    assert_eq!(a_snapshot.todos[0].status, TodoStatus::Pending);

    // 共享同一个 store 的新工具实例能看到并继续更新 session a。
    let tool_c = TodoWriteTool::new(store.clone());
    let a2 = call_todo(
        &tool_c,
        &session_a,
        json!([
            { "content": "a first", "status": "completed" },
            { "content": "a second", "status": "pending" }
        ]),
    )
    .await
    .expect("session a update through another tool instance");
    assert_eq!(a2["revision"], 2);
    assert_eq!(a2["count"], 2);

    // 全局 store：新的工具实例（模拟网关下一回合的新注册表）仍能读取并替换上一回合的清单。
    let global_session = unique_session("todo-global");
    let first = TodoWriteTool::new(TodoStore::global());
    call_todo(
        &first,
        &global_session,
        json!([{ "content": "persist across turns", "status": "pending" }]),
    )
    .await
    .expect("global store first write");
    let second = TodoWriteTool::new(TodoStore::global());
    let updated = call_todo(
        &second,
        &global_session,
        json!([{ "content": "persist across turns", "status": "completed" }]),
    )
    .await
    .expect("global store update from a fresh tool instance");
    assert_eq!(updated["revision"], 2, "{updated}");
    assert_eq!(updated["todos"][0]["status"], "completed");
    assert!(TodoStore::global().clear(&global_session));
}

#[tokio::test]
async fn todo_write_normalizes_status_aliases_into_canonical_values() {
    let store = TodoStore::new();
    let tool = TodoWriteTool::new(store.clone());
    let session = unique_session("todo-aliases");
    let value = call_todo(
        &tool,
        &session,
        json!([
            { "content": "todo item", "status": "todo" },
            { "content": "doing item", "status": "进行中" },
            { "content": "done item", "status": "已完成" },
            { "content": "trimmed", "status": " In-Progress " }
        ]),
    )
    .await
    .expect("status aliases must be normalized");
    assert_eq!(
        value["summary"],
        json!({"pending": 1, "in_progress": 2, "completed": 1})
    );
    assert_eq!(value["todos"][0]["status"], "pending");
    assert_eq!(value["todos"][1]["status"], "in_progress");
    assert_eq!(value["todos"][2]["status"], "completed");
    assert_eq!(value["todos"][3]["status"], "in_progress");
    assert_eq!(
        value["todos"][3]["content"], "trimmed",
        "content must be trimmed"
    );
    assert_eq!(
        value["rendered"],
        "[ ] todo item\n[~] doing item\n[x] done item\n[~] trimmed"
    );
    let snapshot = store.snapshot(&session).expect("snapshot");
    assert_eq!(snapshot.summary.completed, 1);
    assert_eq!(snapshot.todos[2].status, TodoStatus::Completed);
}

#[tokio::test]
async fn todo_write_without_turn_context_fails_instead_of_faking_success() {
    let tool = TodoWriteTool::new(TodoStore::new());
    let error = tool
        .execute(
            json!({ "todos": [{ "content": "x", "status": "pending" }] })
                .as_object()
                .expect("arguments object")
                .clone(),
        )
        .await
        .expect_err("todo_write requires a turn context");
    assert!(
        error.message.contains("requires an active turn context"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn todo_store_bounds_retained_sessions_and_evicts_the_oldest() {
    let store = TodoStore::new();
    let tool = TodoWriteTool::new(store.clone());
    let prefix = format!("code-tools-cap-{}", std::process::id());
    for index in 0..TODO_MAX_SESSIONS + 5 {
        call_todo(
            &tool,
            &format!("{prefix}-{index}"),
            json!([{ "content": format!("item {index}"), "status": "pending" }]),
        )
        .await
        .expect("capacity test writes must succeed");
    }
    assert_eq!(store.session_count(), TODO_MAX_SESSIONS);
    assert!(
        store.snapshot(&format!("{prefix}-0")).is_none(),
        "the oldest session must be evicted"
    );
    assert!(
        store
            .snapshot(&format!("{prefix}-{}", TODO_MAX_SESSIONS + 4))
            .is_some(),
        "the newest session must be retained"
    );
}
