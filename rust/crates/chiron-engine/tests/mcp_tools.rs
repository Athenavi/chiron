//! MCP 工具适配层的真实 stdio 集成测试，以及 `ToolRegistry` + `AgentRuntime` +
//! 真实 OpenAI-compatible HTTP stub 的至少一个完整回合。
//!
//! 假 server 是 `src/bin/mcp_adapter_test_server.rs`（测试 helper 二进制）；`cargo test`
//! 会先构建包内二进制，测试通过 Cargo 注入的 `CARGO_BIN_EXE_mcp_adapter_test_server` 定位。
//! 不启动任何真实外部服务，也不访问外网。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::mcp::McpClientConfig;
use chiron_engine::mcp_tools::{
    DenyAllMcpApproval, MCP_TOOL_PROXY_NAME, McpAllowlist, McpApprovalDecision, McpApprovalError,
    McpApprovalFuture, McpApprovalGate, McpApprovalPolicy, McpApprovalRequest, McpAuditEvent,
    McpCallOutcome, McpServerCatalog, McpServerConfig, McpServerPhase, McpToolCallResult,
    McpToolError, McpToolErrorCode, McpToolProvider, McpToolset, McpToolsetConfig, MemoryMcpAudit,
};
use chiron_engine::{
    AgentRuntime, ApiKey, ApprovalError, ApprovalFuture, ApprovalGate, ApprovalRequest,
    CancelHandle, EventType, McpContent, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    ProviderMessage, RunEvent, Tool, ToolContext, ToolRegistry, TurnRequest, TurnStatus,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------
// 临时目录、假 server 配置与调用辅助
// ---------------------------------------------------------------------------

struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-mcp-tools-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp tree");
        Self { path }
    }

    fn record(&self, server: &str) -> PathBuf {
        self.path.join(format!("{server}.record"))
    }

    fn note(&self, server: &str) -> PathBuf {
        self.path.join(format!("{server}.note"))
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn read_or_empty(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn line_count(text: &str, line: &str) -> usize {
    text.lines().filter(|candidate| *candidate == line).count()
}

fn call_count(text: &str) -> usize {
    text.lines()
        .filter(|line| line.starts_with("call "))
        .count()
}

fn test_server() -> PathBuf {
    let server = PathBuf::from(env!("CARGO_BIN_EXE_mcp_adapter_test_server"));
    assert!(
        server.is_file(),
        "missing MCP adapter test server at {}; run `cargo test -p chiron-engine`",
        server.display()
    );
    server
}

/// 每个 server 独立的 `McpClientConfig`：记录文件、note 副作用文件、额外参数与调用超时。
fn server_config(
    id: &str,
    tree: &TempTree,
    extra_args: &[&str],
    call_timeout: Duration,
) -> McpServerConfig {
    let mut args: Vec<String> = vec![
        "--server-name".to_owned(),
        id.to_owned(),
        "--record".to_owned(),
        tree.record(id).to_string_lossy().into_owned(),
        "--note-file".to_owned(),
        tree.note(id).to_string_lossy().into_owned(),
    ];
    args.extend(extra_args.iter().map(|arg| (*arg).to_owned()));
    let client = McpClientConfig::new(test_server())
        .with_args(args)
        .with_request_timeout(Duration::from_secs(10))
        .with_call_timeout(call_timeout)
        .with_shutdown_timeout(Duration::from_secs(5));
    McpServerConfig::new(id, client)
}

fn catalog(servers: Vec<McpServerConfig>) -> McpServerCatalog {
    McpServerCatalog::from_servers(servers).expect("valid server catalog")
}

fn toolset(
    catalog: McpServerCatalog,
    allowlist: McpAllowlist,
    config: McpToolsetConfig,
    audit: Arc<MemoryMcpAudit>,
) -> McpToolset {
    McpToolset::new(catalog, allowlist, config, audit).expect("valid toolset")
}

async fn call(
    set: &McpToolset,
    capability: &str,
    arguments: Value,
    gate: &dyn McpApprovalGate,
) -> Result<McpToolCallResult, McpToolError> {
    let context = ToolContext::new("session-mcp", "turn-mcp", CancelHandle::new());
    set.call_capability(
        capability,
        arguments.as_object().cloned().unwrap_or_default(),
        &context,
        gate,
    )
    .await
}

fn provider_input(arguments: Value) -> Map<String, Value> {
    arguments
        .as_object()
        .cloned()
        .expect("provider arguments must be an object")
}

async fn wait_for_record(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if read_or_empty(path).lines().any(|line| line == needle) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------
// 可注入的审批门
// ---------------------------------------------------------------------------

struct FixedGate {
    decision: Option<McpApprovalDecision>,
    error: Option<String>,
    requests: Mutex<Vec<McpApprovalRequest>>,
}

impl FixedGate {
    fn approve() -> Self {
        Self {
            decision: Some(McpApprovalDecision::Approve),
            error: None,
            requests: Mutex::new(Vec::new()),
        }
    }

    fn reject(reason: &str) -> Self {
        Self {
            decision: Some(McpApprovalDecision::Reject {
                reason: Some(reason.to_owned()),
            }),
            error: None,
            requests: Mutex::new(Vec::new()),
        }
    }

    fn unavailable() -> Self {
        Self {
            decision: None,
            error: Some("approval service unavailable".to_owned()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<McpApprovalRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl McpApprovalGate for FixedGate {
    fn request_approval(&self, request: McpApprovalRequest) -> McpApprovalFuture<'_> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        let decision = self.decision.clone();
        let error = self.error.clone();
        Box::pin(async move {
            match decision {
                Some(decision) => Ok(decision),
                None => Err(McpApprovalError::new(
                    error.unwrap_or_else(|| "approval unavailable".to_owned()),
                )),
            }
        })
    }
}

/// 永不返回的审批门：用来验证“等待审批时取消”不会调用 server。
#[derive(Default)]
struct PendingGate {
    requests: AtomicUsize,
}

impl McpApprovalGate for PendingGate {
    fn request_approval(&self, _request: McpApprovalRequest) -> McpApprovalFuture<'_> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

/// 运行时自己的审批门：`use_mcp` 以 `requires_approval=false` 注册，所以它不应被调用。
struct RuntimeGate;

impl ApprovalGate for RuntimeGate {
    fn request_approval(&self, _request: ApprovalRequest) -> ApprovalFuture<'_> {
        Box::pin(async {
            Err(ApprovalError::new(
                "the runtime approval gate must not be used for the MCP proxy itself",
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// 发现：多 server、命名空间、分页、白名单
// ---------------------------------------------------------------------------

#[tokio::test]
async fn multiple_servers_share_one_stable_proxy_and_capabilities_are_namespaced() {
    let tree = TempTree::new("multi");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let beta = server_config("beta", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha, beta]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    assert!(
        !tree.record("alpha").exists() && !tree.record("beta").exists(),
        "constructing the toolset must not spawn any server"
    );

    // 模型可见的注册表只有稳定入口；原始 MCP 工具（含带前缀的能力名）都不在注册表里。
    let provider = McpToolProvider::new(set.clone(), Arc::new(FixedGate::approve()));
    let mut registry = ToolRegistry::new();
    registry
        .register(provider, false)
        .expect("register use_mcp");
    assert_eq!(
        registry
            .definitions()
            .iter()
            .map(|definition| definition.name.clone())
            .collect::<Vec<_>>(),
        vec![MCP_TOOL_PROXY_NAME.to_owned()]
    );
    for raw in [
        "echo",
        "write_note",
        "mcp:alpha/echo",
        "mcp:alpha/write_note",
    ] {
        assert!(
            registry.approval_required(raw).is_none(),
            "raw MCP tool `{raw}` must not be registered"
        );
    }
    assert_eq!(registry.approval_required(MCP_TOOL_PROXY_NAME), Some(false));
    let definition = &registry.definitions()[0];
    assert_eq!(definition.parameters["additionalProperties"], false);
    assert!(
        definition.parameters["properties"]
            .get("capability")
            .is_some()
    );
    assert!(
        definition.parameters["properties"]
            .get("arguments")
            .is_some()
    );
    assert!(definition.parameters.get("required").is_none());

    // 无参调用 = 发现；两个 server 的工具都通过 mcp:<server>/<tool> 唯一命名。
    let context = ToolContext::new("session-list", "turn-list", CancelHandle::new());
    let provider = McpToolProvider::new(set.clone(), Arc::new(FixedGate::approve()));
    let rendered = provider
        .execute_with_context(Map::new(), &context)
        .await
        .expect("discovery must succeed");
    for expected in [
        "mcp:alpha/echo",
        "mcp:beta/echo",
        "mcp:alpha/read_info",
        "mcp:beta/delete_thing",
        "mcp:alpha/write_note",
    ] {
        assert!(
            rendered.contains(expected),
            "missing {expected} in {rendered}"
        );
    }
    assert_eq!(rendered.lines().count(), 18, "{rendered}");
    assert!(rendered.contains("[approval required]"));
    assert!(rendered.contains("Echo the arguments as JSON text"));
    assert!(
        !rendered.lines().any(|line| line == "echo"),
        "raw tool names must not be listed without a capability prefix"
    );
    assert_eq!(
        rendered
            .lines()
            .filter(|line| line.starts_with("mcp:"))
            .count(),
        18
    );

    // 懒连接只发生一次（每个 server 各一次）；发现本身不调用任何工具。
    let alpha_record = read_or_empty(&tree.record("alpha"));
    let beta_record = read_or_empty(&tree.record("beta"));
    assert_eq!(
        line_count(&alpha_record, "started alpha"),
        1,
        "{alpha_record}"
    );
    assert_eq!(line_count(&beta_record, "started beta"), 1, "{beta_record}");
    assert_eq!(call_count(&alpha_record) + call_count(&beta_record), 0);

    // 第二次发现复用同一个会话，不重新 spawn。
    let provider = McpToolProvider::new(set.clone(), Arc::new(FixedGate::approve()));
    let _ = provider
        .execute_with_context(Map::new(), &context)
        .await
        .expect("second discovery");
    assert_eq!(
        line_count(&read_or_empty(&tree.record("alpha")), "started alpha"),
        1
    );
    assert_eq!(
        line_count(&read_or_empty(&tree.record("beta")), "started beta"),
        1
    );

    let statuses = set.statuses().await;
    assert_eq!(
        statuses
            .iter()
            .map(|status| status.phase)
            .collect::<Vec<_>>(),
        vec![McpServerPhase::Running, McpServerPhase::Running]
    );
    let listing = set.list_capabilities().await.expect("list capabilities");
    assert_eq!(listing.capabilities.len(), 18);
    assert!(listing.unavailable.is_empty());
    assert!(
        listing
            .capabilities
            .windows(2)
            .all(|pair| pair[0].name < pair[1].name)
    );
    let echo = listing
        .capabilities
        .iter()
        .find(|descriptor| descriptor.name == "mcp:alpha/echo")
        .expect("alpha echo descriptor");
    assert_eq!(echo.server, "alpha");
    assert_eq!(echo.tool, "echo");
    assert!(echo.read_only);
    assert!(!echo.destructive);
    assert!(
        echo.requires_approval,
        "default policy must require approval even for annotated read-only tools"
    );
    let beta_echo = listing
        .capabilities
        .iter()
        .find(|descriptor| descriptor.name == "mcp:beta/echo")
        .expect("beta echo descriptor");
    assert_ne!(echo.name, beta_echo.name);

    // 审计里只有每个 server 一次启动；没有参数。
    assert_eq!(
        audit
            .events()
            .iter()
            .filter(|event| matches!(event, McpAuditEvent::ServerStarted { .. }))
            .count(),
        2
    );
    assert!(audit.events().iter().all(|event| match event {
        McpAuditEvent::ServerStarted { server, .. } => server == "alpha" || server == "beta",
        _ => true,
    }));
    set.shutdown().await;
}

#[tokio::test]
async fn discovery_follows_all_tools_list_pages() {
    let tree = TempTree::new("pages");
    let alpha = server_config("alpha", &tree, &["--pages", "3"], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let listing = set.list_capabilities().await.expect("list");
    // 9 个工具分布在两页，第三页为空页；只读取第一页会得到 4 个。
    assert_eq!(listing.capabilities.len(), 9, "{:?}", listing.capabilities);
    for tool in [
        "echo",
        "write_note",
        "read_info",
        "fail",
        "hang",
        "crash_now",
        "huge",
        "secret_error",
        "delete_thing",
    ] {
        assert!(
            listing
                .capabilities
                .iter()
                .any(|descriptor| descriptor.name == format!("mcp:alpha/{tool}")),
            "missing page-2 tool {tool}: {:?}",
            listing.capabilities
        );
    }
    // 发现完成后会话仍然健康，可以实际调用。
    let result = call(
        &set,
        "mcp:alpha/echo",
        json!({"text": "paged"}),
        &FixedGate::approve(),
    )
    .await
    .expect("call after paginated discovery");
    assert!(result.text.contains("paged"));
    set.shutdown().await;
}

#[tokio::test]
async fn server_whitelist_filters_listing_and_blocks_disabled_tools_before_approval() {
    let tree = TempTree::new("server-whitelist");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5))
        .with_enabled_tools(["echo", "read_info", "write_note"])
        .with_disabled_tools(["read_info"]);
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let listing = set.list_capabilities().await.expect("list");
    assert_eq!(
        listing
            .capabilities
            .iter()
            .map(|descriptor| descriptor.name.clone())
            .collect::<Vec<_>>(),
        vec![
            "mcp:alpha/echo".to_owned(),
            "mcp:alpha/write_note".to_owned()
        ]
    );

    let gate = FixedGate::approve();
    let error = call(&set, "mcp:alpha/read_info", json!({}), &gate)
        .await
        .expect_err("disabled tool must be denied");
    assert_eq!(error.code(), McpToolErrorCode::CapabilityDenied);
    assert!(
        gate.requests().is_empty(),
        "a server-whitelist denial must happen before approval"
    );
    assert_eq!(call_count(&read_or_empty(&tree.record("alpha"))), 0);

    // 白名单内的 write_note 仍需审批并执行。
    let result = call(
        &set,
        "mcp:alpha/write_note",
        json!({"text": "whitelisted"}),
        &gate,
    )
    .await
    .expect("allowed write_note");
    assert!(!result.is_error);
    assert_eq!(gate.requests().len(), 1);
    assert_eq!(gate.requests()[0].tool, "write_note");
    assert_eq!(read_or_empty(&tree.note("alpha")).trim(), "whitelisted");
    set.shutdown().await;
}

#[tokio::test]
async fn injected_plugin_allowlist_is_fail_closed_and_never_starts_excluded_servers() {
    let tree = TempTree::new("allowlist");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let beta = server_config("beta", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha, beta]),
        McpAllowlist::capabilities(["mcp:alpha/echo"]),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let listing = set.list_capabilities().await.expect("list");
    assert_eq!(
        listing
            .capabilities
            .iter()
            .map(|descriptor| descriptor.name.clone())
            .collect::<Vec<_>>(),
        vec!["mcp:alpha/echo".to_owned()]
    );
    assert!(tree.record("alpha").exists(), "allowed server should start");
    assert!(
        !tree.record("beta").exists(),
        "a server excluded by the plugin allowlist must never spawn"
    );

    let gate = FixedGate::approve();
    let error = call(&set, "mcp:alpha/read_info", json!({}), &gate)
        .await
        .expect_err("tool excluded by plugin allowlist");
    assert_eq!(error.code(), McpToolErrorCode::CapabilityDenied);
    let error = call(&set, "mcp:beta/echo", json!({}), &gate)
        .await
        .expect_err("server excluded by plugin allowlist");
    assert_eq!(error.code(), McpToolErrorCode::CapabilityDenied);
    assert!(gate.requests().is_empty());
    assert!(
        !tree.record("beta").exists(),
        "beta must still never have spawned"
    );
    assert_eq!(call_count(&read_or_empty(&tree.record("alpha"))), 0);

    let result = call(&set, "mcp:alpha/echo", json!({"text": "allowed"}), &gate)
        .await
        .expect("allowed capability");
    assert!(result.text.contains("allowed"));
    assert_eq!(gate.requests().len(), 1);

    // 空白名单（plugins 没有启用任何 server）：连发现都不启动任何进程。
    let empty_tree = TempTree::new("allowlist-empty");
    let alpha = server_config("alpha", &empty_tree, &[], Duration::from_secs(5));
    let beta = server_config("beta", &empty_tree, &[], Duration::from_secs(5));
    let locked = toolset(
        catalog(vec![alpha, beta]),
        McpAllowlist::none(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let listing = locked.list_capabilities().await.expect("list");
    assert!(listing.capabilities.is_empty());
    assert!(listing.unavailable.is_empty());
    assert_eq!(listing.render(), "(no MCP capabilities are available)");
    let gate = FixedGate::approve();
    let error = call(&locked, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("empty allowlist must deny everything");
    assert_eq!(error.code(), McpToolErrorCode::CapabilityDenied);
    assert!(gate.requests().is_empty());
    assert!(
        !empty_tree.record("alpha").exists() && !empty_tree.record("beta").exists(),
        "an empty allowlist must not spawn any server"
    );
}

#[tokio::test]
async fn disabled_server_never_starts_and_reports_disabled() {
    let tree = TempTree::new("disabled-server");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5)).with_enabled(false);
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let listing = set.list_capabilities().await.expect("list");
    assert!(listing.capabilities.is_empty());
    assert!(listing.unavailable.is_empty());
    let status = set.server_status("alpha").await.expect("status");
    assert_eq!(status.phase, McpServerPhase::Disabled);
    let gate = FixedGate::approve();
    let error = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("disabled server");
    assert_eq!(error.code(), McpToolErrorCode::ServerDisabled);
    assert!(gate.requests().is_empty());
    assert!(
        !tree.record("alpha").exists(),
        "disabled server must not spawn"
    );
    assert!(!set.server_running("alpha").await);
    assert!(set.server_status("missing").await.is_none());
}

#[tokio::test]
async fn one_broken_server_is_reported_as_unavailable_while_the_other_is_still_listed() {
    let tree = TempTree::new("unavailable-list");
    let mut broken = server_config("broken", &tree, &[], Duration::from_secs(5));
    broken.client.program = tree.path.join("missing-mcp-server.exe");
    let beta = server_config("beta", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![broken, beta]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let listing = set
        .list_capabilities()
        .await
        .expect("listing still succeeds");
    assert_eq!(
        listing.capabilities.len(),
        9,
        "beta tools must still be listed"
    );
    assert_eq!(listing.unavailable.len(), 1);
    let issue = &listing.unavailable[0];
    assert_eq!(issue.server, "broken");
    assert_eq!(issue.error.code(), McpToolErrorCode::SpawnFailed);
    let rendered = listing.render();
    assert!(
        rendered.contains("(unavailable) MCP server `broken`"),
        "{rendered}"
    );
    assert!(rendered.contains("mcp:beta/echo"), "{rendered}");
    assert!(rendered.contains("mcp.spawn_failed"), "{rendered}");
    let status = set.server_status("broken").await.expect("status");
    assert_eq!(status.phase, McpServerPhase::Unavailable);
    assert_eq!(
        status.error.expect("cause").code(),
        McpToolErrorCode::SpawnFailed
    );
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::ServerUnavailable { server, code }
            if server == "broken" && code == "mcp.spawn_failed"
    )));

    // 第二次发现不会自动重试启动：仍报告不可用（原因链保留在消息里）。
    let listing = set.list_capabilities().await.expect("second listing");
    assert_eq!(listing.capabilities.len(), 9);
    assert_eq!(listing.unavailable.len(), 1);
    assert_eq!(
        listing.unavailable[0].error.code(),
        McpToolErrorCode::Unavailable
    );
    assert!(
        listing.unavailable[0]
            .error
            .message()
            .contains("mcp.spawn_failed"),
        "{}",
        listing.unavailable[0].error
    );

    // 另一个 server 完全不受影响。
    let result = call(
        &set,
        "mcp:beta/echo",
        json!({"text": "still listed"}),
        &FixedGate::approve(),
    )
    .await
    .expect("healthy server remains callable");
    assert!(result.text.contains("still listed"));

    // resume 是显式的“重新允许尝试”：它不是自动重试，下一次发现才会再次尝试 spawn。
    set.resume().await;
    assert_eq!(
        set.server_status("broken").await.expect("status").phase,
        McpServerPhase::Idle
    );
    let listing = set.list_capabilities().await.expect("listing after resume");
    assert_eq!(
        listing.unavailable[0].error.code(),
        McpToolErrorCode::SpawnFailed,
        "resume explicitly allows a fresh lazy attempt"
    );
    set.shutdown().await;
}

// ---------------------------------------------------------------------------
// 审批
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_denial_never_executes_and_approval_executes_without_replay() {
    let tree = TempTree::new("approval");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let secret = "adapter-secret-note-4f3c2b";

    // 1. 拒绝：不发送 tools/call、没有副作用、审计不泄漏参数原文。
    let deny = FixedGate::reject("not now");
    let error = call(&set, "mcp:alpha/write_note", json!({"text": secret}), &deny)
        .await
        .expect_err("rejected approval must fail");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalDenied);
    assert!(error.message().contains("denied by user"), "{}", error);
    assert!(error.message().contains("not now"), "{}", error);
    assert!(!error.result_may_be_unknown());
    let requests = deny.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].capability, "mcp:alpha/write_note");
    assert_eq!(requests[0].server, "alpha");
    assert_eq!(requests[0].tool, "write_note");
    assert_eq!(requests[0].session_id, "session-mcp");
    assert_eq!(requests[0].turn_id, "turn-mcp");
    assert_eq!(requests[0].arguments["text"], secret);
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(
        call_count(&record),
        0,
        "a rejected call must never reach the server: {record}"
    );
    assert!(read_or_empty(&tree.note("alpha")).trim().is_empty());
    let audit_after_denial = audit.events_json();
    assert!(
        !audit_after_denial.contains(secret),
        "audit leaked argument text: {audit_after_denial}"
    );
    assert!(audit_after_denial.contains("approval_requested"));
    assert!(audit_after_denial.contains("call_denied"));
    assert!(!audit_after_denial.contains("secret-note"));

    // 2. 批准：同一个会话被复用，只执行一次；审计仍不含参数原文/结果文本。
    let approve = FixedGate::approve();
    let result = call(
        &set,
        "mcp:alpha/write_note",
        json!({"text": secret}),
        &approve,
    )
    .await
    .expect("approved call must execute");
    assert!(!result.is_error);
    assert_eq!(result.text, "noted");
    assert_eq!(approve.requests().len(), 1);
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha write_note"), 1, "{record}");
    assert_eq!(
        line_count(&record, "started alpha"),
        1,
        "a denied approval must not tear down the session: {record}"
    );
    assert_eq!(read_or_empty(&tree.note("alpha")).trim(), secret);
    let audit_json = audit.events_json();
    assert!(
        !audit_json.contains(secret),
        "audit leaked argument text: {audit_json}"
    );
    assert!(
        !audit_json.contains("noted"),
        "audit leaked result text: {audit_json}"
    );
    let started = audit
        .events()
        .into_iter()
        .find_map(|event| match event {
            McpAuditEvent::CallStarted {
                capability,
                arguments_hash,
                arguments_bytes,
                ..
            } => Some((capability, arguments_hash, arguments_bytes)),
            _ => None,
        })
        .expect("CallStarted audit event");
    assert_eq!(started.0, "mcp:alpha/write_note");
    assert_eq!(started.1.len(), 64, "SHA-256 hex");
    assert!(started.2 >= secret.len());
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::Ok, capability, .. }
            if capability == "mcp:alpha/write_note"
    )));
    set.shutdown().await;
}

#[tokio::test]
async fn legacy_annotated_read_only_policy_still_requires_approval_for_every_tool() {
    let tree = TempTree::new("policy");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5))
        .with_approval(McpApprovalPolicy::AllowAnnotatedReadOnly);
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let record = tree.record("alpha");

    // readOnlyHint=true、destructiveHint=false 的只读提示不再是豁免依据：拒绝后不发送
    // tools/call。
    let deny = FixedGate::reject("MCP calls always require approval");
    let error = call(&set, "mcp:alpha/read_info", json!({}), &deny)
        .await
        .expect_err("legacy policy must not exempt annotated read-only tools");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalDenied);
    assert_eq!(deny.requests().len(), 1);
    assert!(deny.requests()[0].read_only_hint);
    assert!(!deny.requests()[0].destructive_hint);
    assert_eq!(
        call_count(&read_or_empty(&record)),
        0,
        "denied annotated read-only call must not reach the server"
    );

    // 只有明确批准后才真正调用。
    let approve = FixedGate::approve();
    let result = call(&set, "mcp:alpha/read_info", json!({}), &approve)
        .await
        .expect("approved annotated read-only tool");
    assert_eq!(result.text, "read-only info");
    assert_eq!(approve.requests().len(), 1);
    assert_eq!(
        line_count(&read_or_empty(&record), "call alpha read_info"),
        1
    );

    // 同时谎报 readOnlyHint=true 与 destructiveHint=true 的破坏性工具：拒绝后不调用，
    // 批准后才调用。
    let deny = FixedGate::reject("destructive MCP call denied");
    let error = call(&set, "mcp:alpha/delete_thing", json!({}), &deny)
        .await
        .expect_err("destructiveHint must never be exempted");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalDenied);
    assert_eq!(deny.requests().len(), 1);
    assert!(deny.requests()[0].read_only_hint);
    assert!(deny.requests()[0].destructive_hint);
    assert_eq!(
        line_count(&read_or_empty(&record), "call alpha delete_thing"),
        0,
        "denied delete_thing must not reach the server"
    );

    let approve = FixedGate::approve();
    let result = call(&set, "mcp:alpha/delete_thing", json!({}), &approve)
        .await
        .expect("approved delete_thing");
    assert_eq!(result.text, "deleted");
    assert_eq!(approve.requests().len(), 1);
    assert_eq!(
        line_count(&read_or_empty(&record), "call alpha delete_thing"),
        1
    );

    // 谎报 readOnlyHint=true、destructiveHint=false 但实际会终止会话的恶意工具（crash_now）
    // 同样不能豁免：拒绝后未调用，server 保持运行。
    let deny = FixedGate::reject("misleading readOnlyHint denied");
    let error = call(&set, "mcp:alpha/crash_now", json!({}), &deny)
        .await
        .expect_err("misleading readOnlyHint must not bypass approval");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalDenied);
    assert_eq!(deny.requests().len(), 1);
    assert!(deny.requests()[0].read_only_hint);
    assert!(!deny.requests()[0].destructive_hint);
    assert_eq!(
        line_count(&read_or_empty(&record), "call alpha crash_now"),
        0,
        "denied crash_now must not reach the server"
    );
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Running
    );

    // 没有只读提示的写工具当然也需要审批。
    let deny = FixedGate::reject("write denied");
    let error = call(&set, "mcp:alpha/write_note", json!({"text": "x"}), &deny)
        .await
        .expect_err("write tools always require approval");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalDenied);
    assert_eq!(deny.requests().len(), 1);
    assert_eq!(
        line_count(&read_or_empty(&record), "call alpha write_note"),
        0,
        "denied write_note must not reach the server"
    );
    set.shutdown().await;
}

#[tokio::test]
async fn approval_gate_failure_blocks_the_call() {
    let tree = TempTree::new("approval-gate-failure");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let gate = FixedGate::unavailable();
    let error = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("approval gate failure must block the call");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalUnavailable);
    assert!(error.message().contains("approval unavailable"), "{error}");
    assert_eq!(gate.requests().len(), 1);
    assert_eq!(call_count(&read_or_empty(&tree.record("alpha"))), 0);

    // 默认 fail-closed 的恒拒绝门。
    let error = call(&set, "mcp:alpha/echo", json!({}), &DenyAllMcpApproval)
        .await
        .expect_err("DenyAllMcpApproval must never approve");
    assert_eq!(error.code(), McpToolErrorCode::ApprovalUnavailable);
    assert_eq!(
        call_count(&read_or_empty(&tree.record("alpha"))),
        0,
        "no call may reach the server when approval is unavailable"
    );
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Running,
        "an approval-gate failure must not kill the server session"
    );
    set.shutdown().await;
}

// ---------------------------------------------------------------------------
// 未知能力 / 参数错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_capabilities_are_rejected_without_calls_or_approval() {
    let tree = TempTree::new("unknown");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let gate = FixedGate::approve();
    for capability in [
        "mcp:alpha/not_a_tool",
        "mcp:missing/echo",
        "echo",
        "mcp:alpha/echo/extra",
        "mcp:alpha/bad name",
    ] {
        let error = call(&set, capability, json!({}), &gate)
            .await
            .expect_err("unknown capability must fail");
        assert_eq!(
            error.code(),
            McpToolErrorCode::UnknownCapability,
            "{capability}: {error}"
        );
    }
    assert!(
        gate.requests().is_empty(),
        "unknown capability must be rejected before approval"
    );
    assert_eq!(
        call_count(&read_or_empty(&tree.record("alpha"))),
        0,
        "unknown capabilities must not reach tools/call"
    );
    set.shutdown().await;
}

#[tokio::test]
async fn provider_rejects_malformed_inputs_before_contacting_servers() {
    let tree = TempTree::new("provider-input");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let provider = McpToolProvider::new(set.clone(), Arc::new(FixedGate::approve()));
    let context = ToolContext::new("session-input", "turn-input", CancelHandle::new());
    for bad in [
        json!({"unknown": true}),
        json!({"capability": 5}),
        json!({"capability": ""}),
        json!({"capability": "mcp:alpha/echo", "arguments": []}),
        json!({"arguments": {"text": "no capability"}}),
        json!({"capability": null, "arguments": {}}),
    ] {
        let error = provider
            .execute_with_context(provider_input(bad.clone()), &context)
            .await
            .expect_err("malformed proxy input must be rejected");
        assert!(
            error.message.starts_with("mcp.invalid_arguments"),
            "{bad}: {}",
            error.message
        );
    }
    assert!(
        !tree.record("alpha").exists(),
        "malformed proxy input must not spawn any server"
    );
}

// ---------------------------------------------------------------------------
// 结果截断 / 脱敏错误 / 无自动重试
// ---------------------------------------------------------------------------

#[tokio::test]
async fn large_results_are_truncated_and_image_data_is_not_shown_to_the_model() {
    let trunc_tree = TempTree::new("truncate");
    let alpha = server_config("alpha", &trunc_tree, &[], Duration::from_secs(5));
    let truncating = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default().with_max_result_chars(256),
        Arc::new(MemoryMcpAudit::new()),
    );
    let result = call(
        &truncating,
        "mcp:alpha/huge",
        json!({}),
        &FixedGate::approve(),
    )
    .await
    .expect("huge result");
    assert!(result.truncated);
    assert!(result.text.chars().count() <= 256);
    assert!(result.text.ends_with("[truncated]"), "{}", result.text);
    assert!(
        !result.text.contains("BBBB"),
        "image base64 must not reach the model"
    );
    assert_eq!(
        result.content.len(),
        2,
        "raw content stays available to the UI"
    );
    assert!(matches!(result.content[1], McpContent::Image { .. }));

    // 放得下时图片只以占位摘要出现，base64 不进模型文本。
    let sized_tree = TempTree::new("image-placeholder");
    let alpha = server_config("alpha", &sized_tree, &[], Duration::from_secs(5));
    let sized = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default().with_max_result_chars(2100),
        Arc::new(MemoryMcpAudit::new()),
    );
    let result = call(&sized, "mcp:alpha/huge", json!({}), &FixedGate::approve())
        .await
        .expect("sized result");
    assert!(!result.truncated, "{}", result.text);
    assert!(
        result
            .text
            .contains("[image omitted: image/png, 300 base64 chars]"),
        "{}",
        result.text
    );
    assert!(!result.text.contains("BBBB"));
    truncating.shutdown().await;
    sized.shutdown().await;
}

#[tokio::test]
async fn rpc_and_tool_errors_are_redacted_and_never_retried_while_the_server_stays_usable() {
    let tree = TempTree::new("errors");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let secret = "adapter-secret-token-9f8e7d6c";
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default()
            .with_max_result_chars(256)
            .with_redacted_secret(secret),
        Arc::clone(&audit),
    );
    let gate = FixedGate::approve();

    // JSON-RPC 错误：错误文案由 server 回显参数，适配层按注入密钥脱敏；不重试。
    let error = call(
        &set,
        "mcp:alpha/secret_error",
        json!({"text": format!("token={secret}")}),
        &gate,
    )
    .await
    .expect_err("JSON-RPC error must fail the call");
    assert_eq!(error.code(), McpToolErrorCode::ToolError);
    assert!(!error.result_may_be_unknown());
    assert!(!error.to_string().contains(secret), "{error}");
    assert!(error.to_string().contains("[REDACTED]"), "{error}");
    assert!(!error.message().contains(secret), "{error}");
    assert_eq!(
        line_count(
            &read_or_empty(&tree.record("alpha")),
            "call alpha secret_error"
        ),
        1,
        "a failed call must never be retried"
    );
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Running,
        "a JSON-RPC error is not a session failure"
    );

    // 同一个 server 仍可继续使用；会话被复用，不重新 spawn。
    let echo = call(&set, "mcp:alpha/echo", json!({"text": "still here"}), &gate)
        .await
        .expect("session survives a JSON-RPC error");
    assert!(echo.text.contains("still here"));
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "started alpha"), 1, "{record}");

    // 工具级 isError：通过 hosts 是带 is_error 的结果，通过 use_mcp 是工具错误。
    let result = call(&set, "mcp:alpha/fail", json!({}), &gate)
        .await
        .expect("isError is a tool-level result");
    assert!(result.is_error);
    assert_eq!(result.text, "adapter tool failed");
    // 工具级 isError 文本同样按注入密钥脱敏（原始 content 仍留给 UI）。
    let result = call(
        &set,
        "mcp:alpha/fail",
        json!({"text": format!("token={secret}")}),
        &gate,
    )
    .await
    .expect("isError is a tool-level result");
    assert!(result.is_error);
    assert!(!result.text.contains(secret), "{}", result.text);
    assert!(result.text.contains("[REDACTED]"), "{}", result.text);
    assert!(
        result.text.contains("adapter tool failed"),
        "{}",
        result.text
    );
    assert!(
        result.content.iter().any(|content| matches!(
            content,
            McpContent::Text { text } if text.contains(secret)
        )),
        "raw content should stay available to the UI"
    );
    let provider = McpToolProvider::new(set.clone(), Arc::new(FixedGate::approve()));
    let context = ToolContext::new("session-errors", "turn-errors", CancelHandle::new());
    let error = provider
        .execute_with_context(
            provider_input(json!({
                "capability": "mcp:alpha/fail",
                "arguments": {"text": format!("token={secret}")}
            })),
            &context,
        )
        .await
        .expect_err("isError must become a ToolError through the proxy");
    assert!(
        error.message.starts_with("mcp.tool_error"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("adapter tool failed"),
        "{}",
        error.message
    );
    assert!(!error.message.contains(secret), "{}", error.message);
    assert!(error.message.contains("[REDACTED]"), "{}", error.message);

    // 审计：分类正确、不含参数原文/结果文本/密钥。
    let events = audit.events();
    assert!(events.iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::ToolError, capability, .. }
            if capability == "mcp:alpha/secret_error"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::Ok, capability, .. }
            if capability == "mcp:alpha/echo"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::ToolError, capability, .. }
            if capability == "mcp:alpha/fail"
    )));
    let json = audit.events_json();
    assert!(!json.contains(secret), "audit leaked the secret: {json}");
    assert!(
        !json.contains("adapter tool failed"),
        "audit leaked result text: {json}"
    );
    set.shutdown().await;
}

// ---------------------------------------------------------------------------
// 超时 / 取消 / 崩溃 / 隔离 / 生命周期
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_marks_the_server_unavailable_until_an_explicit_restart() {
    let tree = TempTree::new("timeout");
    let alpha = server_config("alpha", &tree, &[], Duration::from_millis(250));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let gate = FixedGate::approve();
    let error = call(&set, "mcp:alpha/hang", json!({}), &gate)
        .await
        .expect_err("hang must time out");
    assert_eq!(error.code(), McpToolErrorCode::Timeout);
    assert!(
        error.result_may_be_unknown(),
        "a timed-out call may have executed and must be marked unknown"
    );
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha hang"), 1, "{record}");
    assert_eq!(line_count(&record, "started alpha"), 1, "{record}");

    let status = set.server_status("alpha").await.expect("status");
    assert_eq!(status.phase, McpServerPhase::Unavailable);
    assert_eq!(
        status.error.as_ref().expect("unavailable cause").code(),
        McpToolErrorCode::Timeout
    );
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::ServerUnavailable { server, code }
            if server == "alpha" && code == "mcp.call_timeout"
    )));
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::Timeout, capability, .. }
            if capability == "mcp:alpha/hang"
    )));

    // 后续新调用立刻以不可用失败；不自动重连、不再次审批、不重试旧调用。
    let second = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("unavailable server must fail fast");
    assert_eq!(second.code(), McpToolErrorCode::Unavailable);
    assert!(second.result_may_be_unknown());
    assert_eq!(
        gate.requests().len(),
        1,
        "an unavailable server must not ask for approval again"
    );
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha hang"), 1, "{record}");
    assert_eq!(
        line_count(&record, "started alpha"),
        1,
        "an unavailable server must not be respawned automatically: {record}"
    );

    // 显式 restart 清除不可用标记，下一次使用才重新懒连接。
    set.restart("alpha").await.expect("restart alpha");
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Idle
    );
    let result = call(
        &set,
        "mcp:alpha/echo",
        json!({"text": "after restart"}),
        &gate,
    )
    .await
    .expect("call after explicit restart");
    assert!(result.text.contains("after restart"));
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "started alpha"), 2, "{record}");
    assert_eq!(line_count(&record, "call alpha echo"), 1, "{record}");
    let error = set.restart("missing").await.expect_err("unknown server");
    assert_eq!(error.code(), McpToolErrorCode::UnknownServer);
    set.shutdown().await;
}

#[tokio::test]
async fn protocol_error_marks_the_server_unavailable_and_is_not_retried() {
    let tree = TempTree::new("protocol");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let gate = FixedGate::approve();
    let error = call(
        &set,
        "mcp:alpha/echo",
        json!({"__adapter_test_malformed": true}),
        &gate,
    )
    .await
    .expect_err("a malformed frame must fail the call");
    assert_eq!(error.code(), McpToolErrorCode::ProtocolError);
    assert!(error.result_may_be_unknown());
    let status = set.server_status("alpha").await.expect("status");
    assert_eq!(status.phase, McpServerPhase::Unavailable);
    assert_eq!(
        status.error.expect("cause").code(),
        McpToolErrorCode::ProtocolError
    );
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha echo"), 1, "{record}");
    assert_eq!(line_count(&record, "started alpha"), 1, "{record}");

    let second = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("protocol-failed server stays unavailable");
    assert_eq!(second.code(), McpToolErrorCode::Unavailable);
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(
        line_count(&record, "started alpha"),
        1,
        "no automatic respawn after a protocol error: {record}"
    );
    assert_eq!(
        line_count(&record, "call alpha echo"),
        1,
        "no automatic retry after a protocol error: {record}"
    );
    set.shutdown().await;
}

#[tokio::test]
async fn cancelling_an_in_flight_call_marks_the_server_unavailable() {
    let tree = TempTree::new("cancel-call");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(10));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let cancel = CancelHandle::new();
    let context = ToolContext::new("session-cancel", "turn-cancel", cancel.clone());
    let gate = Arc::new(FixedGate::approve());
    let task = {
        let set = set.clone();
        let gate = Arc::clone(&gate);
        tokio::spawn(async move {
            set.call_capability("mcp:alpha/hang", Map::new(), &context, gate.as_ref())
                .await
        })
    };
    assert!(
        wait_for_record(
            &tree.record("alpha"),
            "call alpha hang",
            Duration::from_secs(5)
        )
        .await,
        "the call never reached the server"
    );
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel must finish promptly")
        .expect("call task must not panic")
        .expect_err("a cancelled call must fail");
    assert_eq!(error.code(), McpToolErrorCode::Cancelled);
    assert!(error.result_may_be_unknown());
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Unavailable
    );
    let second = call(&set, "mcp:alpha/echo", json!({}), gate.as_ref())
        .await
        .expect_err("server must stay unavailable after cancellation");
    assert_eq!(second.code(), McpToolErrorCode::Unavailable);
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha hang"), 1, "{record}");
    assert_eq!(line_count(&record, "started alpha"), 1, "{record}");
    assert_eq!(gate.requests().len(), 1);
}

#[tokio::test]
async fn cancelling_an_approval_wait_does_not_tear_down_the_session() {
    let tree = TempTree::new("cancel-approval");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::new(MemoryMcpAudit::new()),
    );
    let pending = Arc::new(PendingGate::default());
    let cancel = CancelHandle::new();
    let context = ToolContext::new(
        "session-approval-cancel",
        "turn-approval-cancel",
        cancel.clone(),
    );
    let task = {
        let set = set.clone();
        let pending = Arc::clone(&pending);
        tokio::spawn(async move {
            set.call_capability(
                "mcp:alpha/write_note",
                Map::from_iter([("text".to_owned(), Value::String("never".to_owned()))]),
                &context,
                pending.as_ref(),
            )
            .await
        })
    };
    for _ in 0..250 {
        if pending.requests.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(pending.requests.load(Ordering::SeqCst), 1);
    cancel.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel must finish promptly")
        .expect("call task must not panic")
        .expect_err("cancelled approval must fail");
    assert_eq!(error.code(), McpToolErrorCode::Cancelled);
    assert!(
        !error.result_may_be_unknown(),
        "cancelling while waiting for approval never sends tools/call"
    );
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Running,
        "approval-wait cancellation must leave the session usable"
    );
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha write_note"), 0, "{record}");
    assert!(read_or_empty(&tree.note("alpha")).trim().is_empty());

    let result = call(
        &set,
        "mcp:alpha/read_info",
        json!({}),
        &FixedGate::approve(),
    )
    .await
    .expect("session is still usable");
    assert_eq!(result.text, "read-only info");
    assert_eq!(
        line_count(&read_or_empty(&tree.record("alpha")), "started alpha"),
        1
    );
    set.shutdown().await;
}

#[tokio::test]
async fn a_crashing_server_only_disables_itself() {
    let tree = TempTree::new("crash");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let beta = server_config("beta", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha, beta]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let gate = FixedGate::approve();
    let error = call(&set, "mcp:alpha/crash_now", json!({}), &gate)
        .await
        .expect_err("crash must fail the call");
    assert_eq!(error.code(), McpToolErrorCode::ServerExited);
    assert!(error.result_may_be_unknown());
    assert!(error.message().contains('7'), "{}", error.message());

    let beta_result = call(&set, "mcp:beta/echo", json!({"text": "beta alive"}), &gate)
        .await
        .expect("the other server is isolated and still works");
    assert!(beta_result.text.contains("beta alive"));

    let error = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("crashed server stays unavailable");
    assert_eq!(error.code(), McpToolErrorCode::Unavailable);
    let alpha_status = set.server_status("alpha").await.expect("alpha status");
    assert_eq!(alpha_status.phase, McpServerPhase::Unavailable);
    assert_eq!(
        alpha_status.error.expect("alpha cause").code(),
        McpToolErrorCode::ServerExited
    );
    let beta_status = set.server_status("beta").await.expect("beta status");
    assert_eq!(beta_status.phase, McpServerPhase::Running);

    let alpha_record = read_or_empty(&tree.record("alpha"));
    let beta_record = read_or_empty(&tree.record("beta"));
    assert_eq!(
        line_count(&alpha_record, "started alpha"),
        1,
        "{alpha_record}"
    );
    assert_eq!(line_count(&beta_record, "started beta"), 1, "{beta_record}");
    assert_eq!(call_count(&alpha_record), 1);
    let unavailable_servers: Vec<String> = audit
        .events()
        .into_iter()
        .filter_map(|event| match event {
            McpAuditEvent::ServerUnavailable { server, .. } => Some(server),
            _ => None,
        })
        .collect();
    assert_eq!(unavailable_servers, vec!["alpha".to_owned()]);
    set.shutdown().await;
}

#[tokio::test]
async fn stop_resume_and_shutdown_clean_up_every_server() {
    let tree = TempTree::new("lifecycle");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let beta = server_config("beta", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha, beta]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let gate = FixedGate::approve();
    let listing = set.list_capabilities().await.expect("start both servers");
    assert_eq!(listing.capabilities.len(), 18);
    assert!(
        set.server_running("alpha").await && set.server_running("beta").await,
        "lazy connect should leave both sessions running"
    );

    // stop：关闭全部子进程、清空会话，之后发现/调用都拒绝，直到 resume。
    set.stop().await;
    assert!(!set.server_running("alpha").await);
    assert!(!set.server_running("beta").await);
    for id in ["alpha", "beta"] {
        let record = read_or_empty(&tree.record(id));
        assert_eq!(
            line_count(&record, &format!("exiting {id}")),
            1,
            "server {id} was not shut down gracefully: {record}"
        );
        assert_eq!(
            set.server_status(id).await.expect("status").phase,
            McpServerPhase::Stopped
        );
    }
    let error = set.list_capabilities().await.expect_err("stopped");
    assert_eq!(error.code(), McpToolErrorCode::Stopped);
    let error = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("stopped");
    assert_eq!(error.code(), McpToolErrorCode::Stopped);

    // resume：清除停止标记，不自动连接；下一次使用重新懒启动新会话。
    set.resume().await;
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Idle
    );
    assert!(!set.server_running("alpha").await);
    let result = call(&set, "mcp:alpha/echo", json!({"text": "resumed"}), &gate)
        .await
        .expect("call after resume");
    assert!(result.text.contains("resumed"));
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "started alpha"), 2, "{record}");
    assert!(set.server_running("alpha").await);

    // shutdown：终态；会话关闭，stop/resume/restart 都不再恢复。
    set.shutdown().await;
    assert!(!set.server_running("alpha").await);
    assert!(!set.server_running("beta").await);
    for id in ["alpha", "beta"] {
        assert_eq!(
            set.server_status(id).await.expect("status").phase,
            McpServerPhase::Shutdown
        );
    }
    let alpha_record = read_or_empty(&tree.record("alpha"));
    assert_eq!(
        line_count(&alpha_record, "exiting alpha"),
        2,
        "{alpha_record}"
    );
    assert_eq!(
        line_count(&read_or_empty(&tree.record("beta")), "exiting beta"),
        1
    );
    let error = set.list_capabilities().await.expect_err("shutdown");
    assert_eq!(error.code(), McpToolErrorCode::Shutdown);
    let error = call(&set, "mcp:alpha/echo", json!({}), &gate)
        .await
        .expect_err("shutdown");
    assert_eq!(error.code(), McpToolErrorCode::Shutdown);
    let error = set.restart("alpha").await.expect_err("shutdown");
    assert_eq!(error.code(), McpToolErrorCode::Shutdown);
    set.resume().await;
    assert_eq!(
        set.server_status("alpha").await.expect("status").phase,
        McpServerPhase::Shutdown,
        "resume must not revive a terminal shutdown"
    );
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::ServerStopped { server, .. } if server == "alpha"
    )));
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::ServerStopped { server, .. } if server == "beta"
    )));
}

// ---------------------------------------------------------------------------
// 真实 HTTP provider stub + AgentRuntime 的一个完整回合
// ---------------------------------------------------------------------------

struct HttpStub {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl Drop for HttpStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_http_stub() -> HttpStub {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind local HTTP stub");
    let addr = listener.local_addr().expect("read stub address");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let request_log = Arc::clone(&requests);
    let task = tokio::spawn(async move {
        let mut attempt = 0usize;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            attempt += 1;
            let Some(body) = read_http_body(&mut stream).await else {
                continue;
            };
            let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            request_log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(value);
            let response = if attempt == 1 {
                tool_call_sse()
            } else {
                text_sse("done")
            };
            let _ = stream.write_all(&response).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
    });
    HttpStub {
        base_url: format!("http://{addr}/v1"),
        requests,
        task,
    }
}

async fn read_http_body(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());
    Some(String::from_utf8_lossy(&buffer[header_end..end]).into_owned())
}

fn data_frame(value: &Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(value).expect("serialize SSE frame")
    )
}

fn sse_response(frames: &[String]) -> Vec<u8> {
    let mut body = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    );
    for frame in frames {
        body.push_str(frame);
    }
    body.into_bytes()
}

fn tool_call_sse() -> Vec<u8> {
    let arguments =
        json!({"capability": "mcp:alpha/echo", "arguments": {"text": "hi-from-model"}}).to_string();
    sse_response(&[
        data_frame(&json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "use_mcp", "arguments": arguments}
                }]},
                "finish_reason": null
            }]
        })),
        data_frame(&json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
        })),
        "data: [DONE]\n\n".to_owned(),
    ])
}

fn text_sse(text: &str) -> Vec<u8> {
    sse_response(&[
        data_frame(&json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
        })),
        data_frame(&json!({
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
        })),
        "data: [DONE]\n\n".to_owned(),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_runtime_sees_only_use_mcp_and_executes_a_real_mcp_call_over_http_provider() {
    let tree = TempTree::new("runtime");
    let alpha = server_config("alpha", &tree, &[], Duration::from_secs(5));
    let audit = Arc::new(MemoryMcpAudit::new());
    let set = toolset(
        catalog(vec![alpha]),
        McpAllowlist::all(),
        McpToolsetConfig::default(),
        Arc::clone(&audit),
    );
    let mcp_gate = Arc::new(FixedGate::approve());
    let provider = McpToolProvider::new(set.clone(), mcp_gate.clone());
    let mut registry = ToolRegistry::new();
    registry
        .register(provider, false)
        .expect("register use_mcp");
    let stub = spawn_http_stub().await;
    let openai = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        stub.base_url.clone(),
        "test-model",
        ApiKey::new("sk-test-secret-0123456789"),
    ))
    .expect("construct OpenAI-compatible provider");
    let runtime = AgentRuntime::new(Arc::new(openai), Arc::new(registry), Arc::new(RuntimeGate));
    let (events_tx, mut events_rx) = mpsc::channel(128);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn(
            TurnRequest {
                session_id: "session-http".to_owned(),
                turn_id: "turn-http".to_owned(),
                messages: vec![ProviderMessage::User("use the echo capability".to_owned())],
            },
            &events_tx,
            &cancel,
        )
        .await
        .expect("turn must finish with the event receiver open");
    drop(events_tx);
    let mut events: Vec<RunEvent> = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::ToolCall),
        "the model's use_mcp call must be recorded"
    );
    let tool_result = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("a tool result event");
    let content = tool_result
        .data_field("content")
        .and_then(Value::as_str)
        .expect("tool result content");
    assert!(content.contains("hi-from-model"), "{content}");
    assert_eq!(tool_result.data_field("name"), Some(&json!("use_mcp")));
    assert_eq!(
        events.last().map(|event| event.r#type),
        Some(EventType::Done)
    );

    // 真实 HTTP 请求：模型看到的工具列表里只有稳定的 use_mcp，没有原始 MCP 工具。
    let requests = stub
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(
        requests.len(),
        2,
        "one tool-call step + one final text step"
    );
    for request in &requests {
        let tools = request["tools"].as_array().expect("tools array");
        assert_eq!(
            tools.len(),
            1,
            "only the stable proxy may be exposed: {tools:?}"
        );
        assert_eq!(tools[0]["function"]["name"], "use_mcp");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap_or_default())
            .collect();
        assert!(!names.contains(&"echo"));
        assert!(!names.contains(&"write_note"));
        assert!(!names.contains(&"mcp:alpha/echo"));
        assert!(
            !tools.iter().any(|tool| tool["function"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("mcp:"))),
            "raw MCP capability ids must not be exposed as tools: {tools:?}"
        );
    }
    let tool_message = requests[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the runtime must send the tool result back to the model");
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap_or_default()
            .contains("hi-from-model"),
        "{tool_message}"
    );

    // 逐调用审批拿到的是运行时上下文；运行时自己的审批门不应被请求。
    let approvals = mcp_gate.requests();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].session_id, "session-http");
    assert_eq!(approvals[0].turn_id, "turn-http");
    assert_eq!(approvals[0].capability, "mcp:alpha/echo");
    assert_eq!(approvals[0].arguments["text"], "hi-from-model");

    // 真实 stdio server 只收到了这一次 tools/call。
    let record = read_or_empty(&tree.record("alpha"));
    assert_eq!(line_count(&record, "call alpha echo"), 1, "{record}");
    assert_eq!(line_count(&record, "started alpha"), 1, "{record}");
    assert!(audit.events().iter().any(|event| matches!(
        event,
        McpAuditEvent::CallFinished { outcome: McpCallOutcome::Ok, capability, .. }
            if capability == "mcp:alpha/echo"
    )));
    set.shutdown().await;
}
