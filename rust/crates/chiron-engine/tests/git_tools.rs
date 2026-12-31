//! Git 工具真实端到端测试：真实临时 git 仓库、系统 git、审批门与运行时。
//!
//! 覆盖 `git_log`（历史/路径/limit/错误）、`git_commit`（审批拒绝与批准、message 校验、
//! 路径/敏感路径拒绝、`--no-verify`、失败回滚 index）、`git_branch`（创建/切换/删除当前与
//! 主分支拒绝）与 `git_restore`（按路径恢复、`reset --hard` 二次确认与敏感路径拒绝）。
//! 不访问网络，不依赖宿主机的 git 全局/系统配置。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chiron_engine::tools::{
    GIT_BRANCH_TOOL, GIT_COMMIT_TOOL, GIT_RESTORE_TOOL, GitBranchTool, GitCommitTool, GitLogTool,
    GitRestoreTool, new_tool_registry,
};
use chiron_engine::workspace::{
    GIT_COMMIT_MESSAGE_MAX_BYTES, GIT_LOG_DEFAULT_LIMIT, GIT_LOG_MAX_LIMIT, Workspace,
};
use chiron_engine::{
    AgentRuntime, ApprovalDecision, ApprovalFuture, ApprovalGate, ApprovalRequest, CancelHandle,
    EventType, MockProvider, MockStep, ProviderEvent, ProviderMessage, RunEvent, Tool,
    ToolApproval, ToolCall, ToolContext, ToolError, TurnOutcome, TurnRequest, TurnStatus, Usage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// 临时工作区与系统 git 辅助
// ---------------------------------------------------------------------------

struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-engine-git-{label}-{}-{}",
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

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture parent directory");
    }
    fs::write(path, content).expect("write fixture file");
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

fn git_stdout(root: &Path, args: &[&str]) -> String {
    git_output(root, args).unwrap_or_else(|| panic!("git {args:?} must succeed"))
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

fn commit_all(root: &Path, message: &str) -> String {
    assert!(git(root, &["add", "-A", "--", "."]), "git add must succeed");
    assert!(
        git(root, &["commit", "-q", "--no-verify", "-m", message]),
        "git commit must succeed"
    );
    git_stdout(root, &["rev-parse", "HEAD"])
}

async fn call_tool(tool: &dyn Tool, arguments: Value) -> Result<String, ToolError> {
    let context = ToolContext::new("session-git-tools", "turn-git-tools", CancelHandle::new());
    tool.execute_with_context(
        arguments.as_object().expect("arguments object").clone(),
        &context,
    )
    .await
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
        turn_id: "turn-git-tools".to_owned(),
        messages: vec![ProviderMessage::User("run the git tools".to_owned())],
    }
}

fn drain(receiver: &mut mpsc::Receiver<RunEvent>) -> Vec<RunEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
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

// ---------------------------------------------------------------------------
// git_log
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_log_reads_real_history_with_limit_and_path_filters() {
    if !git_available() {
        eprintln!("skipping git log test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-log");
    let root_text = root.to_string_lossy().into_owned();
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "a.txt", "a1\n");
    write(&root, "b.txt", "b1\n");
    assert!(git(&root, &["add", "--", "a.txt", "b.txt"]));
    assert!(git(&root, &["commit", "-q", "-m", "first commit"]));
    write(&root, "b.txt", "b2\n");
    assert!(git(&root, &["add", "--", "b.txt"]));
    assert!(git(&root, &["commit", "-q", "-m", "second commit"]));
    write(&root, "a.txt", "a3\n");
    assert!(git(&root, &["add", "--", "a.txt"]));
    assert!(git(&root, &["commit", "-q", "-m", "third commit"]));
    let head = git_stdout(&root, &["rev-parse", "HEAD"]);

    let tool = GitLogTool::new(Arc::clone(&workspace));
    let value: Value = serde_json::from_str(
        &call_tool(&tool, json!({}))
            .await
            .expect("git_log must succeed"),
    )
    .expect("git_log output is JSON");
    assert_eq!(value["limit"], json!(GIT_LOG_DEFAULT_LIMIT));
    let commits = value["commits"].as_array().expect("commits array");
    assert_eq!(commits.len(), 3, "{value}");
    assert_eq!(commits[0]["hash"], head.as_str());
    assert_eq!(commits[0]["subject"], "third commit");
    assert_eq!(commits[1]["subject"], "second commit");
    assert_eq!(commits[2]["subject"], "first commit");
    assert_eq!(commits[0]["author"], "Chiron Test");
    assert_eq!(commits[0]["email"], "chiron-test@example.invalid");
    assert_eq!(commits[0]["hash"].as_str().unwrap().len(), 40);
    assert!(
        commits[0]["short_hash"].as_str().unwrap().len() >= 7,
        "short hash is too short"
    );
    assert!(
        commits[0]["date"].as_str().unwrap().contains('T'),
        "author date must be ISO 8601: {value}"
    );
    assert_eq!(value["truncated"], false);
    assert!(
        !value.to_string().contains(&root_text),
        "host path leaked in git_log output"
    );

    let limited: Value = serde_json::from_str(
        &call_tool(&tool, json!({"limit": 1}))
            .await
            .expect("limited git_log must succeed"),
    )
    .unwrap();
    assert_eq!(limited["commits"].as_array().unwrap().len(), 1);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["commits"][0]["subject"], "third commit");

    let by_path: Value = serde_json::from_str(
        &call_tool(&tool, json!({"path": "a.txt"}))
            .await
            .expect("path-filtered git_log must succeed"),
    )
    .unwrap();
    let subjects: Vec<&str> = by_path["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["subject"].as_str().unwrap())
        .collect();
    assert_eq!(subjects, vec!["third commit", "first commit"]);
    assert_eq!(by_path["path"], "a.txt");
    assert_eq!(by_path["truncated"], false);

    let by_path_limited: Value = serde_json::from_str(
        &call_tool(&tool, json!({"path": "a.txt", "limit": 1}))
            .await
            .expect("limited path-filtered git_log must succeed"),
    )
    .unwrap();
    assert_eq!(by_path_limited["commits"].as_array().unwrap().len(), 1);
    assert_eq!(by_path_limited["truncated"], true);

    let by_b: Value = serde_json::from_str(
        &call_tool(&tool, json!({"path": "b.txt"}))
            .await
            .expect("b.txt history must succeed"),
    )
    .unwrap();
    assert_eq!(by_b["commits"].as_array().unwrap().len(), 2);

    for bad in [
        json!({"limit": 0}),
        json!({"limit": GIT_LOG_MAX_LIMIT + 1}),
        json!({"limit": "5"}),
        json!({"unknown": true}),
    ] {
        let error = call_tool(&tool, bad)
            .await
            .expect_err("invalid git_log arguments must be rejected");
        assert!(error.message.contains("argument"), "{}", error.message);
    }
    for bad in ["../outside.txt", "/etc/passwd", ".env", ".git/config"] {
        let error = call_tool(&tool, json!({"path": bad}))
            .await
            .expect_err("unsafe git_log path must be rejected");
        assert!(
            error.message.contains("git_log failed"),
            "{}",
            error.message
        );
        assert!(!error.message.contains(&root_text), "{}", error.message);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_log_on_empty_repository_returns_no_commits() {
    if !git_available() {
        eprintln!("skipping empty-repository git log test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-log-empty");
    assert!(init_repo(&root), "git init must succeed");
    let tool = GitLogTool::new(workspace);
    let value: Value = serde_json::from_str(
        &call_tool(&tool, json!({}))
            .await
            .expect("empty repository git_log must succeed"),
    )
    .unwrap();
    assert_eq!(value["commits"].as_array().unwrap().len(), 0);
    assert_eq!(value["truncated"], false);
}

// ---------------------------------------------------------------------------
// git_commit
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_commit_is_approval_gated_and_creates_a_real_commit() {
    if !git_available() {
        eprintln!("skipping git commit approval test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-commit-approval");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "tracked.txt", "one\n");
    let first = commit_all(&root, "initial");
    write(&root, "tracked.txt", "two\n");
    let arguments = json!({"message": "second", "paths": ["tracked.txt"]});

    // 拒绝审批：真实运行时不会执行工具，不产生提交也不暂存任何内容。
    let registry = new_tool_registry(Arc::clone(&workspace));
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call(
                "call_commit_reject",
                GIT_COMMIT_TOOL,
                arguments.clone(),
            )],
            (1, 1),
        ),
        text_step(&["denied"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(
        provider,
        Arc::clone(&registry),
        FixedGate::reject("not now"),
    );
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-git-reject"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(git_stdout(&root, &["rev-parse", "HEAD"]), first);
    assert!(
        git(&root, &["diff", "--cached", "--quiet"]),
        "rejected commit must not stage anything"
    );
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::Approval),
        "git_commit must pass through the approval gate"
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

    // 批准审批：真实提交，hash 存在且内容正确。
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call("call_commit_approve", GIT_COMMIT_TOOL, arguments)],
            (1, 1),
        ),
        text_step(&["committed"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::approve());
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-git-approve"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    let head = git_stdout(&root, &["rev-parse", "HEAD"]);
    assert_ne!(head, first, "approved commit must create a new commit");
    let object = format!("{head}^{{commit}}");
    assert!(
        git(&root, &["cat-file", "-e", &object]),
        "the new commit object must exist"
    );
    assert_eq!(git_stdout(&root, &["log", "-1", "--format=%s"]), "second");
    assert_eq!(git_stdout(&root, &["show", "HEAD:tracked.txt"]), "two");
    let tool_result = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("a tool result event");
    let content = tool_result
        .data_field("content")
        .and_then(Value::as_str)
        .expect("tool result content");
    let value: Value = serde_json::from_str(content).expect("commit result is JSON");
    assert_eq!(value["commit"], head.as_str());
    assert!(value["short_commit"].as_str().unwrap().len() >= 7);
    assert_eq!(value["subject"], "second");
    assert_eq!(value["hooks_skipped"], true);
    assert_eq!(
        value["branch"].as_str().unwrap(),
        git_stdout(&root, &["symbolic-ref", "--short", "HEAD"])
    );
    assert!(
        value["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file == "tracked.txt"),
        "{value}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_commit_validates_message_and_requires_explicit_staging() {
    if !git_available() {
        eprintln!("skipping git commit validation test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-commit-validate");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "tracked.txt", "one\n");
    let first = commit_all(&root, "initial");
    write(&root, "tracked.txt", "two\n");
    let tool = GitCommitTool::new(workspace);
    let long_message = "x".repeat(GIT_COMMIT_MESSAGE_MAX_BYTES + 1);
    let bad_arguments = vec![
        json!({"message": "", "paths": ["tracked.txt"]}),
        json!({"message": "   \n\t", "paths": ["tracked.txt"]}),
        json!({"message": long_message, "paths": ["tracked.txt"]}),
        json!({"message": "bad\u{0007}bell", "paths": ["tracked.txt"]}),
        json!({"message": "no selection"}),
        json!({"message": "empty paths", "paths": []}),
        json!({"message": "both", "paths": ["tracked.txt"], "all": true}),
        json!({"paths": ["tracked.txt"]}),
        json!({"message": "bad path", "paths": ["../outside.txt"]}),
        json!({"message": "absolute path", "paths": ["/etc/passwd"]}),
        json!({"message": "sensitive path", "paths": [".env"]}),
        json!({"message": "git dir", "paths": [".git/config"]}),
        json!({"message": "wrong type", "paths": "tracked.txt"}),
        json!({"message": "unknown argument", "paths": ["tracked.txt"], "extra": true}),
    ];
    for arguments in bad_arguments {
        let error = call_tool(&tool, arguments.clone())
            .await
            .expect_err("invalid git_commit arguments must be rejected");
        assert!(!error.message.is_empty());
        assert_eq!(
            git_stdout(&root, &["rev-parse", "HEAD"]),
            first,
            "no commit may be created for {arguments}"
        );
    }
    assert_eq!(
        git_stdout(&root, &["status", "--porcelain"]),
        "M tracked.txt",
        "failed validation must leave the index untouched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_commit_skips_hooks_and_does_not_sign() {
    if !git_available() {
        eprintln!("skipping git commit hooks test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-commit-hooks");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "tracked.txt", "one\n");
    let first = commit_all(&root, "initial");

    // 安装会写标记并失败的 pre-commit / post-commit hooks。
    let hooks = root.join(".git").join("hooks");
    fs::create_dir_all(&hooks).expect("create hooks directory");
    let marker = "hook-ran.txt";
    let hook_body = format!("#!/bin/sh\necho ran > '{marker}'\nexit 1\n");
    for name in ["pre-commit", "post-commit"] {
        let path = hooks.join(name);
        fs::write(&path, &hook_body).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&path).expect("hook metadata").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).expect("chmod hook");
        }
    }
    write(&root, "tracked.txt", "two\n");
    let tool = GitCommitTool::new(workspace);
    let value: Value = serde_json::from_str(
        &call_tool(
            &tool,
            json!({"message": "hookless", "paths": ["tracked.txt"]}),
        )
        .await
        .expect("git_commit must skip hooks and succeed"),
    )
    .unwrap();
    assert_ne!(value["commit"].as_str().unwrap(), first);
    assert_eq!(value["hooks_skipped"], true);
    assert!(
        !root.join(marker).exists(),
        "a git hook must not run during git_commit"
    );
    assert_eq!(git_stdout(&root, &["log", "-1", "--format=%s"]), "hookless");
    assert_eq!(git_stdout(&root, &["show", "HEAD:tracked.txt"]), "two");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_commit_restores_the_index_when_the_commit_fails() {
    if !git_available() {
        eprintln!("skipping git commit rollback test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-commit-rollback");
    let root_text = root.to_string_lossy().into_owned();
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "a.txt", "a1\n");
    write(&root, "b.txt", "b1\n");
    let first = commit_all(&root, "initial");
    write(&root, "a.txt", "a2\n");
    write(&root, "b.txt", "b2\n");
    // 调用前已有 a.txt 处于 staged 状态。
    assert!(git(&root, &["add", "--", "a.txt"]));
    let staged_before = git_stdout(&root, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged_before, "a.txt");
    let status_before = git_stdout(&root, &["status", "--porcelain"]);
    // 强制要求配置身份但移除身份，使 commit 在暂存之后必然失败。
    assert!(git(&root, &["config", "user.useConfigOnly", "true"]));
    assert!(git(&root, &["config", "--unset", "user.name"]));
    assert!(git(&root, &["config", "--unset", "user.email"]));
    let tool = GitCommitTool::new(workspace);
    let error = call_tool(
        &tool,
        json!({"message": "must fail", "paths": ["a.txt", "b.txt"]}),
    )
    .await
    .expect_err("commit without identity must fail");
    assert!(
        error.message.contains("git_commit failed"),
        "{}",
        error.message
    );
    assert!(!error.message.contains(&root_text), "{}", error.message);
    // 提交没有发生；index 恢复到调用前：只有 a.txt 已暂存，b.txt 仍未暂存。
    assert_eq!(git_stdout(&root, &["rev-parse", "HEAD"]), first);
    assert_eq!(
        git_stdout(&root, &["diff", "--cached", "--name-only"]),
        staged_before
    );
    assert_eq!(git_stdout(&root, &["status", "--porcelain"]), status_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_commit_excludes_sensitive_files_for_directories_all_and_prestaged_index() {
    if !git_available() {
        eprintln!("skipping git commit sensitive-path test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-commit-sensitive");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "src/keep.txt", "one\n");
    write(&root, "src/.env", "SECRET=one\n");
    commit_all(&root, "initial");
    write(&root, "src/keep.txt", "two\n");
    write(&root, "src/.env", "SECRET=two\n");
    write(&root, "new.txt", "new\n");
    let tool = GitCommitTool::new(workspace);

    // 目录路径：只提交非敏感改动，.env 不进入提交。
    let value: Value = serde_json::from_str(
        &call_tool(&tool, json!({"message": "dir change", "paths": ["src"]}))
            .await
            .expect("commit of a directory must succeed"),
    )
    .unwrap();
    assert_eq!(value["files"], json!(["src/keep.txt"]));
    assert_eq!(git_stdout(&root, &["show", "HEAD:src/keep.txt"]), "two");
    assert_eq!(git_stdout(&root, &["show", "HEAD:src/.env"]), "SECRET=one");

    // all=true：新文件被提交，敏感改动仍被排除。
    let value: Value = serde_json::from_str(
        &call_tool(&tool, json!({"message": "all change", "all": true}))
            .await
            .expect("commit with all=true must succeed"),
    )
    .unwrap();
    assert_eq!(value["files"], json!(["new.txt"]));
    assert_eq!(git_stdout(&root, &["show", "HEAD:src/.env"]), "SECRET=one");
    assert_eq!(git_stdout(&root, &["status", "--porcelain"]), "M src/.env");

    // 调用前已手工暂存的敏感改动必须阻止提交，且 index 保持调用前状态。
    assert!(git(&root, &["add", "--", "src/.env"]));
    let head_before = git_stdout(&root, &["rev-parse", "HEAD"]);
    let error = call_tool(&tool, json!({"message": "prestaged", "all": true}))
        .await
        .expect_err("pre-staged sensitive files must block the commit");
    assert!(error.message.contains("sensitive"), "{}", error.message);
    assert_eq!(git_stdout(&root, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        git_stdout(&root, &["diff", "--cached", "--name-only"]),
        "src/.env"
    );
}

// ---------------------------------------------------------------------------
// git_branch
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_branch_creates_switches_and_deletes_but_protects_current_and_primary() {
    if !git_available() {
        eprintln!("skipping git branch test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-branch");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "tracked.txt", "one\n");
    commit_all(&root, "initial");
    let base = git_stdout(&root, &["symbolic-ref", "--short", "HEAD"]);
    let tool = GitBranchTool::new(workspace);

    // 创建不切换。
    let created: Value = serde_json::from_str(
        &call_tool(&tool, json!({"action": "create", "name": "feature-x"}))
            .await
            .expect("branch creation must succeed"),
    )
    .unwrap();
    assert_eq!(created["action"], "create");
    assert_eq!(created["branch"], "feature-x");
    assert_eq!(created["current"], base.as_str());
    assert_eq!(created["previous"], base.as_str());
    assert_eq!(created["deleted"], false);
    assert_eq!(
        git_stdout(&root, &["symbolic-ref", "--short", "HEAD"]),
        base
    );
    assert!(git(
        &root,
        &["rev-parse", "--verify", "refs/heads/feature-x"]
    ));

    let error = call_tool(&tool, json!({"action": "create", "name": "feature-x"}))
        .await
        .expect_err("creating an existing branch must fail");
    assert!(
        error.message.contains("already exists"),
        "{}",
        error.message
    );

    // 切换。
    let switched: Value = serde_json::from_str(
        &call_tool(&tool, json!({"action": "switch", "name": "feature-x"}))
            .await
            .expect("branch switch must succeed"),
    )
    .unwrap();
    assert_eq!(switched["action"], "switch");
    assert_eq!(switched["current"], "feature-x");
    assert_eq!(switched["previous"], base.as_str());
    assert_eq!(
        git_stdout(&root, &["symbolic-ref", "--short", "HEAD"]),
        "feature-x"
    );

    // 当前分支不能删。
    let error = call_tool(&tool, json!({"action": "delete", "name": "feature-x"}))
        .await
        .expect_err("deleting the current branch must fail");
    assert!(error.message.contains("current"), "{}", error.message);
    assert!(git(
        &root,
        &["rev-parse", "--verify", "refs/heads/feature-x"]
    ));

    // 在 feature-x 上尝试删除主分支（main/master 若不存在则先创建）。
    for primary in ["main", "master"] {
        let reference = format!("refs/heads/{primary}");
        if !git(&root, &["rev-parse", "--verify", &reference]) {
            assert!(git(&root, &["branch", primary]));
        }
        let error = call_tool(&tool, json!({"action": "delete", "name": primary}))
            .await
            .expect_err("deleting a primary branch must fail");
        assert!(error.message.contains("primary"), "{}", error.message);
        assert!(git(&root, &["rev-parse", "--verify", &reference]));
    }

    // 切回 base 后可以删除已合并的非当前分支。
    let _: Value = serde_json::from_str(
        &call_tool(&tool, json!({"action": "switch", "name": base.as_str()}))
            .await
            .expect("switching back must succeed"),
    )
    .unwrap();
    let deleted: Value = serde_json::from_str(
        &call_tool(&tool, json!({"action": "delete", "name": "feature-x"}))
            .await
            .expect("deleting a merged non-current branch must succeed"),
    )
    .unwrap();
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["current"], base.as_str());
    assert!(!git(
        &root,
        &["rev-parse", "--verify", "refs/heads/feature-x"]
    ));

    // 非法名称/未知 action/不存在的分支。
    for bad in [
        "",
        "-bad",
        "bad name",
        "a..b",
        "HEAD",
        "@",
        "x.lock",
        "a~1",
        "a^b",
        "a:b",
        "a?b",
        "a*b",
        "a[b",
        "a\\b",
        "@{-1}",
        "a//b",
        "a/.hidden",
        ".hidden",
        "a/",
    ] {
        let error = call_tool(&tool, json!({"action": "create", "name": bad}))
            .await
            .expect_err("invalid branch name must be rejected");
        assert!(
            error.message.contains("git_branch failed"),
            "{bad:?}: {}",
            error.message
        );
    }
    let error = call_tool(&tool, json!({"action": "bogus", "name": "x"}))
        .await
        .expect_err("unknown branch action must be rejected");
    assert!(error.message.contains("action"), "{}", error.message);
    let error = call_tool(&tool, json!({"action": "create"}))
        .await
        .expect_err("missing branch name must be rejected");
    assert!(error.message.contains("name"), "{}", error.message);
    let error = call_tool(&tool, json!({"action": "delete", "name": "does-not-exist"}))
        .await
        .expect_err("deleting a missing branch must fail");
    assert!(
        error.message.contains("does not exist"),
        "{}",
        error.message
    );
    let error = call_tool(&tool, json!({"action": "switch", "name": "does-not-exist"}))
        .await
        .expect_err("switching to a missing branch must fail");
    assert!(
        error.message.contains("does not exist"),
        "{}",
        error.message
    );
}

// ---------------------------------------------------------------------------
// git_restore
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_restore_restores_paths_and_reset_hard_needs_explicit_confirmation() {
    if !git_available() {
        eprintln!("skipping git restore test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-restore");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "a.txt", "a-one\n");
    write(&root, "b.txt", "b-one\n");
    let first = commit_all(&root, "first");
    write(&root, "a.txt", "a-two\n");
    write(&root, "b.txt", "b-two\n");
    let second = commit_all(&root, "second");
    let tool = GitRestoreTool::new(workspace);

    // 恢复 a.txt 到 first 提交；b.txt 保持脏状态。
    write(&root, "a.txt", "a-dirty\n");
    write(&root, "b.txt", "b-dirty\n");
    let restored: Value = serde_json::from_str(
        &call_tool(
            &tool,
            json!({"action": "restore", "paths": ["a.txt"], "commit": first.as_str()}),
        )
        .await
        .expect("restore to a specific commit must succeed"),
    )
    .unwrap();
    assert_eq!(restored["action"], "restore");
    assert_eq!(restored["commit"], first.as_str());
    assert_eq!(restored["paths"], json!(["a.txt"]));
    assert_eq!(restored["reset"], false);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a-one\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b-dirty\n");
    assert_eq!(
        git_stdout(&root, &["diff", "--cached", "--name-only"]),
        "a.txt"
    );

    // 缺省 HEAD：恢复 a.txt 与 b.txt，并清除 a.txt 的 staged 差异。
    let restored: Value = serde_json::from_str(
        &call_tool(
            &tool,
            json!({"action": "restore", "paths": ["a.txt", "b.txt"]}),
        )
        .await
        .expect("restore to HEAD must succeed"),
    )
    .unwrap();
    assert_eq!(restored["commit"], second.as_str());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a-two\n");
    assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b-two\n");
    assert_eq!(git_stdout(&root, &["status", "--porcelain"]), "");

    for bad in [
        json!({"action": "restore"}),
        json!({"action": "restore", "paths": []}),
        json!({"action": "restore", "paths": ["../outside.txt"]}),
        json!({"action": "restore", "paths": ["/etc/passwd"]}),
        json!({"action": "restore", "paths": [".env"]}),
        json!({"action": "restore", "paths": [".git/config"]}),
        json!({"action": "restore", "paths": ["a.txt"], "commit": "not-a-commit"}),
        json!({"action": "restore", "paths": ["a.txt"], "commit": "0000000000000000000000000000000000000000"}),
        json!({"action": "restore", "paths": "a.txt"}),
        json!({"action": "reset_hard"}),
        json!({"action": "reset_hard", "paths": ["a.txt"], "confirm": true}),
        json!({"action": "bogus"}),
    ] {
        let error = call_tool(&tool, bad)
            .await
            .expect_err("invalid git_restore arguments must be rejected");
        assert!(
            error.message.contains("git_restore failed") || error.message.contains("argument"),
            "{}",
            error.message
        );
    }
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a-two\n");
    assert_eq!(git_stdout(&root, &["rev-parse", "HEAD"]), second);

    // reset_hard 需要 confirm=true；未确认时不改动工作树。
    write(&root, "a.txt", "a-dirty\n");
    let error = call_tool(&tool, json!({"action": "reset_hard"}))
        .await
        .expect_err("reset_hard without confirm must fail");
    assert!(error.message.contains("confirm"), "{}", error.message);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a-dirty\n");

    let reset: Value = serde_json::from_str(
        &call_tool(&tool, json!({"action": "reset_hard", "confirm": true}))
            .await
            .expect("confirmed reset_hard must succeed"),
    )
    .unwrap();
    assert_eq!(reset["action"], "reset_hard");
    assert_eq!(reset["reset"], true);
    assert_eq!(reset["commit"], second.as_str());
    assert!(reset["paths"].as_array().unwrap().is_empty());
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a-two\n");
    assert_eq!(git_stdout(&root, &["status", "--porcelain"]), "");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_restore_refuses_sensitive_paths_and_reset_when_sensitive_files_are_tracked() {
    if !git_available() {
        eprintln!("skipping git restore sensitive-path test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-restore-sensitive");
    let root_text = root.to_string_lossy().into_owned();
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "dir/safe.txt", "safe-one\n");
    write(&root, "dir/.env", "SECRET=one\n");
    assert!(git(&root, &["add", "--", "dir/safe.txt", "dir/.env"]));
    assert!(git(
        &root,
        &["commit", "-q", "--no-verify", "-m", "tracked sensitive"]
    ));
    write(&root, "dir/safe.txt", "safe-dirty\n");
    write(&root, "dir/.env", "SECRET=dirty\n");
    let tool = GitRestoreTool::new(workspace);

    // 显式敏感路径被拒绝。
    let error = call_tool(&tool, json!({"action": "restore", "paths": ["dir/.env"]}))
        .await
        .expect_err("sensitive path must be rejected");
    assert!(error.message.contains("sensitive"), "{}", error.message);
    assert!(!error.message.contains(&root_text), "{}", error.message);

    // 目录路径在目标树中包含敏感文件时整次拒绝，safe.txt 不被恢复。
    let error = call_tool(&tool, json!({"action": "restore", "paths": ["dir"]}))
        .await
        .expect_err("a directory containing sensitive files must be rejected");
    assert!(error.message.contains("sensitive"), "{}", error.message);
    assert_eq!(
        fs::read_to_string(root.join("dir/safe.txt")).unwrap(),
        "safe-dirty\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("dir/.env")).unwrap(),
        "SECRET=dirty\n"
    );

    // 当前 index 中已暂存、但目标提交树没有的敏感文件：恢复其所在目录同样必须整次拒绝。
    write(&root, "stageonly/.env", "STAGED=secret\n");
    assert!(git(&root, &["add", "--", "stageonly/.env"]));
    let error = call_tool(&tool, json!({"action": "restore", "paths": ["stageonly"]}))
        .await
        .expect_err("a directory with a staged sensitive file must be rejected");
    assert!(error.message.contains("sensitive"), "{}", error.message);
    assert_eq!(
        fs::read_to_string(root.join("stageonly/.env")).unwrap(),
        "STAGED=secret\n"
    );

    // 仓库跟踪敏感路径时 reset --hard 被拒绝，文件不被覆盖。
    let error = call_tool(&tool, json!({"action": "reset_hard", "confirm": true}))
        .await
        .expect_err("reset_hard with tracked sensitive files must be rejected");
    assert!(error.message.contains("sensitive"), "{}", error.message);
    assert_eq!(
        fs::read_to_string(root.join("dir/safe.txt")).unwrap(),
        "safe-dirty\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("dir/.env")).unwrap(),
        "SECRET=dirty\n"
    );
    assert!(!error.message.contains(&root_text), "{}", error.message);
}

// ---------------------------------------------------------------------------
// 非仓库
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_and_restore_are_approval_gated_and_rejected_calls_do_not_mutate() {
    if !git_available() {
        eprintln!("skipping git branch/restore approval test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-write-approval");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "tracked.txt", "one\n");
    commit_all(&root, "initial");
    write(&root, "tracked.txt", "dirty\n");
    let registry = new_tool_registry(workspace);
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![
                call(
                    "call_branch_reject",
                    GIT_BRANCH_TOOL,
                    json!({"action": "create", "name": "feature-y"}),
                ),
                call(
                    "call_restore_reject",
                    GIT_RESTORE_TOOL,
                    json!({"action": "restore", "paths": ["tracked.txt"]}),
                ),
            ],
            (1, 1),
        ),
        text_step(&["denied"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(provider, registry, FixedGate::reject("no writes"));
    let (outcome, events) = run_turn(
        &runtime,
        turn_request("session-git-write-reject"),
        &CancelHandle::new(),
        64,
    )
    .await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert!(
        !git(&root, &["rev-parse", "--verify", "refs/heads/feature-y"]),
        "a rejected branch creation must not run"
    );
    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "dirty\n",
        "a rejected restore must not run"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.r#type == EventType::Approval)
            .count(),
        2,
        "both write tools must pass through the approval gate"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.r#type == EventType::ToolResult)
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_tools_fail_explicitly_outside_a_repository() {
    if !git_available() {
        eprintln!("skipping git non-repository test: system git is unavailable");
        return;
    }
    let (_tree, root, workspace) = fixture("git-tools-nonrepo");
    let root_text = root.to_string_lossy().into_owned();
    write(&root, "file.txt", "one\n");

    let log = GitLogTool::new(Arc::clone(&workspace));
    let error = call_tool(&log, json!({}))
        .await
        .expect_err("git_log outside a repository must fail");
    assert!(error.message.contains("repository"), "{}", error.message);
    assert!(!error.message.contains(&root_text), "{}", error.message);

    let commit = GitCommitTool::new(Arc::clone(&workspace));
    let error = call_tool(&commit, json!({"message": "x", "paths": ["file.txt"]}))
        .await
        .expect_err("git_commit outside a repository must fail");
    assert!(error.message.contains("repository"), "{}", error.message);
    assert!(!error.message.contains(&root_text), "{}", error.message);

    let branch = GitBranchTool::new(Arc::clone(&workspace));
    let error = call_tool(&branch, json!({"action": "create", "name": "x"}))
        .await
        .expect_err("git_branch outside a repository must fail");
    assert!(error.message.contains("repository"), "{}", error.message);
    assert!(!error.message.contains(&root_text), "{}", error.message);

    let restore = GitRestoreTool::new(workspace);
    let error = call_tool(&restore, json!({"action": "reset_hard", "confirm": true}))
        .await
        .expect_err("git_restore outside a repository must fail");
    assert!(error.message.contains("repository"), "{}", error.message);
    assert!(!error.message.contains(&root_text), "{}", error.message);

    assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "one\n");
}
