//! 本地 CUA 宿主的真实子进程集成测试。
//!
//! 假驱动是 `src/bin/mcp_test_server.rs`（测试 helper 二进制，被复制成
//! `<temp>/resources/cua-driver/win32-x64/cua-driver.exe` 后当作“内置驱动”）。不启动真实
//! `cua-driver`、不访问网络。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::cua::{
    AuditEvent, AuditSink, Authorization, CallOutcome, CallScope, ConsentDecision, ConsentFuture,
    ConsentGate, ConsentPrompt, ConsentPromptRequest, ConsentScope, ConsentStore,
    ConsentStoreError, ConsentSubject, CuaErrorCode, CuaHost, CuaHostConfig, CuaPolicy,
    DenyAllPrompt, DriverManifest, GrantRecord, IsolationPolicy, MemoryAudit, MemoryConsentStore,
    NoopAudit, UseCapabilityTool, build_consent_preview, sha256_hex,
};
use chiron_engine::{
    AgentRuntime, ApprovalDecision, ApprovalFuture, ApprovalGate, ApprovalRequest, CancelHandle,
    MockProvider, MockStep, ProviderEvent, ProviderMessage, ToolApproval, ToolCall, ToolRegistry,
    TurnOutcome, TurnRequest, TurnStatus, Usage,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::time::sleep;

const TELEMETRY_DISABLED_FLAG: &str = "cua-telemetry-disabled.flag";
const MCP_STARTED_FLAG: &str = "cua-mcp-started.flag";
const CALLS_LOG: &str = "cua-calls.log";
const TELEMETRY_FAIL_MARKER: &str = "telemetry-fail";
const TELEMETRY_SLEEP_MARKER: &str = "telemetry-sleep";

/// 假驱动 `tools/list` 的三页结果（`mcp_test_server` 的默认场景）。
const ALL_CAPABILITIES: [&str; 11] = [
    "cua-driver_echo",
    "cua-driver_fail",
    "cua-driver_crash_now",
    "cua-driver_hang",
    "cua-driver_slow",
    "cua-driver_env",
    "cua-driver_malformed",
    "cua-driver_empty",
    "cua-driver_oversize",
    "cua-driver_noise",
    "cua-driver_probe",
];

// ---------------------------------------------------------------------------
// 假驱动安装（每个测试独立临时目录）
// ---------------------------------------------------------------------------

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

struct FakeDriver {
    root: PathBuf,
    driver_dir: PathBuf,
    manifest: DriverManifest,
}

impl FakeDriver {
    fn install() -> Self {
        let serial = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("chiron-cua-test-{}-{serial}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let driver_dir = root.join("resources").join("cua-driver").join("win32-x64");
        std::fs::create_dir_all(&driver_dir).expect("create fake driver directory");
        // 固定相对路径的末尾是 cua-driver.exe；在非 Windows 平台上复制出的文件保留可执行位，
        // 仍然可以按该文件名执行。
        let driver = driver_dir.join("cua-driver.exe");
        std::fs::copy(
            PathBuf::from(env!("CARGO_BIN_EXE_mcp_test_server")),
            &driver,
        )
        .expect("copy fake driver");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&driver)
                .expect("fake driver metadata")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&driver, permissions).expect("make fake driver executable");
        }
        let bytes = std::fs::read(&driver).expect("read fake driver");
        let manifest = DriverManifest::pinned(sha256_hex(&bytes), bytes.len() as u64);
        Self {
            root,
            driver_dir,
            manifest,
        }
    }

    fn config(&self) -> CuaHostConfig {
        CuaHostConfig::new(self.root.clone())
            .with_enabled(true)
            .with_isolation(IsolationPolicy::Standard)
            .with_manifest(self.manifest.clone())
            .with_request_timeout(Duration::from_secs(10))
            .with_call_timeout(Duration::from_secs(10))
            .with_telemetry_timeout(Duration::from_secs(2))
            .with_shutdown_timeout(Duration::from_secs(2))
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.driver_dir.join(name)
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.marker(CALLS_LOG))
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn mcp_started(&self) -> Option<String> {
        std::fs::read_to_string(self.marker(MCP_STARTED_FLAG)).ok()
    }
}

impl Drop for FakeDriver {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---------------------------------------------------------------------------
// 同意 UI / 持久化 fakes
// ---------------------------------------------------------------------------

struct ScriptedPrompt {
    decisions: Mutex<Vec<ConsentDecision>>,
    requests: Mutex<Vec<ConsentPromptRequest>>,
}

impl ScriptedPrompt {
    fn new(decisions: impl IntoIterator<Item = ConsentDecision>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("prompt requests lock").len()
    }

    fn requests(&self) -> Vec<ConsentPromptRequest> {
        self.requests.lock().expect("prompt requests lock").clone()
    }
}

impl ConsentPrompt for ScriptedPrompt {
    fn request_consent(&self, request: ConsentPromptRequest) -> ConsentFuture<'_> {
        self.requests
            .lock()
            .expect("prompt requests lock")
            .push(request);
        let decision = {
            let mut decisions = self.decisions.lock().expect("prompt decisions lock");
            if decisions.is_empty() {
                ConsentDecision::Deny
            } else {
                decisions.remove(0)
            }
        };
        Box::pin(async move { decision })
    }
}

struct PendingPrompt;

impl ConsentPrompt for PendingPrompt {
    fn request_consent(&self, _request: ConsentPromptRequest) -> ConsentFuture<'_> {
        Box::pin(std::future::pending())
    }
}

struct FailingStore;

impl ConsentStore for FailingStore {
    fn load(&self) -> Result<Vec<GrantRecord>, ConsentStoreError> {
        Ok(Vec::new())
    }

    fn save(&self, _records: &[GrantRecord]) -> Result<(), ConsentStoreError> {
        Err(ConsentStoreError::new("simulated persistence failure"))
    }
}

struct LoadFailingStore;

impl ConsentStore for LoadFailingStore {
    fn load(&self) -> Result<Vec<GrantRecord>, ConsentStoreError> {
        Err(ConsentStoreError::new("simulated load failure"))
    }

    fn save(&self, _records: &[GrantRecord]) -> Result<(), ConsentStoreError> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 共用 helpers
// ---------------------------------------------------------------------------

fn memory_store() -> Arc<dyn ConsentStore> {
    Arc::new(MemoryConsentStore::new())
}

fn policy_all() -> CuaPolicy {
    CuaPolicy::allowing(ALL_CAPABILITIES)
        .with_scopes(ConsentScope::ALL)
        .with_approval_timeout(Duration::from_secs(5))
}

fn make_gate(policy: CuaPolicy, audit: Arc<MemoryAudit>) -> Arc<ConsentGate> {
    Arc::new(ConsentGate::new(memory_store(), policy, audit).expect("consent gate"))
}

fn audit_sink(audit: &Arc<MemoryAudit>) -> Arc<dyn AuditSink> {
    audit.clone()
}

fn test_scope() -> CallScope {
    CallScope::local("device-1", "session-1", "project-1")
}

fn subject(capability: &str) -> ConsentSubject {
    test_scope().subject(capability)
}

/// 直接调用 `authorize_with_prompt` 的测试使用空参数预览；真实宿主会传入按实际参数生成的预览。
fn preview_for(capability: &str) -> chiron_engine::cua::ConsentPreview {
    build_consent_preview(capability, &Map::new(), false)
}

fn echo_args(text: &str) -> Map<String, Value> {
    match json!({ "text": text }) {
        Value::Object(map) => map,
        _ => unreachable!("json object"),
    }
}

fn args_json(arguments: &Map<String, Value>) -> String {
    Value::Object(arguments.clone()).to_string()
}

async fn wait_for_call(driver: &FakeDriver, name: &str) {
    for _ in 0..250 {
        if driver.calls().iter().any(|call| call == name) {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "fake driver never received the `{name}` call; calls={:?}",
        driver.calls()
    );
}

async fn wait_for_driver_stop(host: &CuaHost) {
    for _ in 0..250 {
        if !host.driver_running().await {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("CUA driver session did not stop in time");
}

// ---------------------------------------------------------------------------
// 宿主：发现、调用、遥测顺序、应急停止
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cua_host_lists_and_calls_over_real_stdio_with_telemetry_disabled_first() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(driver.config(), gate, audit_sink(&audit)).expect("host");

    let capabilities = host.list_capabilities().await.expect("list capabilities");
    assert_eq!(capabilities.len(), 11, "4 + 4 + 3 tools across three pages");
    let names: Vec<&str> = capabilities
        .iter()
        .map(|capability| capability.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "capability listing is sorted by name");
    assert!(names.contains(&"cua-driver_echo"));
    assert!(names.iter().all(|name| name.starts_with("cua-driver_")));
    assert!(
        capabilities
            .iter()
            .all(|capability| !capability.description.is_empty())
    );
    let echo = capabilities
        .iter()
        .find(|capability| capability.name == "cua-driver_echo")
        .expect("echo capability");
    assert_eq!(echo.local_name, "echo");
    assert_eq!(echo.input_schema["type"], "object");
    assert!(!echo.high_risk);

    assert!(
        driver.marker(TELEMETRY_DISABLED_FLAG).is_file(),
        "telemetry disable must run before the first MCP start"
    );
    assert!(
        driver
            .mcp_started()
            .expect("mcp started marker")
            .contains("telemetry=yes"),
        "telemetry disable must precede MCP startup"
    );
    assert!(driver.calls().is_empty(), "listing must not call any tool");

    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let arguments = echo_args("hello");
    let result = host
        .call_capability(
            "cua-driver_echo",
            arguments.clone(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("echo call");
    assert!(!result.is_error);
    assert!(!result.truncated);
    assert_eq!(result.capability, "cua-driver_echo");
    assert_eq!(result.text, args_json(&arguments));
    assert_eq!(result.content.len(), 1);
    assert_eq!(
        prompt.count(),
        1,
        "the first call must ask for consent exactly once"
    );
    let request = &prompt.requests()[0];
    assert_eq!(request.subject.capability, "cua-driver_echo");
    assert_eq!(request.subject.session_id, "session-1");
    assert_eq!(request.default_scope, ConsentScope::Once);
    assert_eq!(request.argument_keys, vec!["text".to_owned()]);
    assert!(!request.high_risk, "fake echo tool is not high risk");
    assert_eq!(request.action_preview.tool, "echo");
    assert_eq!(
        request.action_preview.summary,
        "Action: echo — {text: \"hello\"}"
    );
    assert_eq!(
        request.arguments_hash,
        sha256_hex(args_json(&arguments).as_bytes())
    );
    assert_eq!(driver.calls(), vec!["echo".to_owned()]);

    let events = audit.events();
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::ConsentGranted {
            scope: ConsentScope::Once,
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AuditEvent::CallStarted { .. }))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::CallFinished {
            outcome: CallOutcome::Ok,
            ..
        }
    )));

    // 应急停止：终止驱动并拒绝后续调用，直到显式 resume（重新授权后）。
    host.stop().await;
    assert!(!host.driver_running().await);
    let error = host
        .call_capability(
            "cua-driver_echo",
            echo_args("blocked"),
            &test_scope(),
            &DenyAllPrompt,
            &CancelHandle::new(),
        )
        .await
        .expect_err("stopped host must reject calls");
    assert_eq!(error.code(), CuaErrorCode::Stopped);
    assert_eq!(
        driver.calls(),
        vec!["echo".to_owned()],
        "a stopped host must not send more calls"
    );

    host.resume().await;
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let after_resume = host
        .call_capability(
            "cua-driver_echo",
            echo_args("resumed"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("call after resume");
    assert_eq!(after_resume.text, r#"{"text":"resumed"}"#);
    host.stop().await;
}

#[tokio::test]
async fn host_consent_preview_is_redacted_and_audit_keeps_only_metadata() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(driver.config(), gate, audit_sink(&audit)).expect("host");
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let arguments = match json!({"text": "hello", "password": "hunter2-very-secret"}) {
        Value::Object(map) => map,
        _ => unreachable!("json object"),
    };
    let result = host
        .call_capability(
            "cua-driver_echo",
            arguments.clone(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("echo call");
    assert!(!result.is_error);

    let request = &prompt.requests()[0];
    assert!(request.action_preview.redacted);
    assert!(request.action_preview.sensitive_input);
    assert!(
        !request
            .action_preview
            .summary
            .contains("hunter2-very-secret")
    );
    assert!(
        request
            .action_preview
            .summary
            .contains("password: <redacted>")
    );
    assert!(
        request
            .action_preview
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("password/secret/token/key"))
    );

    // 审计/授权记录只保留能力名、调用 id、参数哈希/长度；预览与原始敏感值都不进入。
    let audit_json = audit.events_json();
    assert!(!audit_json.contains("hunter2-very-secret"));
    assert!(!audit_json.contains("<redacted>"));
    assert!(!audit_json.contains("action_preview"));
    assert!(audit_json.contains(&sha256_hex(args_json(&arguments).as_bytes())));
    assert_eq!(driver.calls(), vec!["echo".to_owned()]);
    host.stop().await;
}

#[tokio::test]
async fn cua_host_isolation_and_default_disabled_fail_closed_before_any_process_starts() {
    for (isolation, expected) in [
        (
            IsolationPolicy::CredentialIsolated,
            CuaErrorCode::IsolationCredentialDenied,
        ),
        (
            IsolationPolicy::NetworkOffline,
            CuaErrorCode::IsolationNetworkDenied,
        ),
        (
            IsolationPolicy::Unresolved,
            CuaErrorCode::IsolationPolicyUnavailable,
        ),
    ] {
        let driver = FakeDriver::install();
        let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
        let host = CuaHost::new(
            driver.config().with_isolation(isolation),
            gate,
            Arc::new(MemoryAudit::new()),
        )
        .expect("host");
        assert_eq!(
            host.list_capabilities()
                .await
                .expect_err("isolated listing must be denied")
                .code(),
            expected
        );
        let error = host
            .call_capability(
                "cua-driver_echo",
                Map::new(),
                &test_scope(),
                &DenyAllPrompt,
                &CancelHandle::new(),
            )
            .await
            .expect_err("isolated call must be denied");
        assert_eq!(error.code(), expected);
        assert!(
            !driver.marker(MCP_STARTED_FLAG).exists(),
            "{isolation:?} must not start the driver"
        );
        assert!(!driver.marker(TELEMETRY_DISABLED_FLAG).exists());
        assert!(!driver.marker(CALLS_LOG).exists());
    }

    // 默认配置（enabled=false）即使带合法清单也不启动任何进程。
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let disabled = CuaHostConfig::new(driver.root.clone())
        .with_isolation(IsolationPolicy::Standard)
        .with_manifest(driver.manifest.clone());
    let host = CuaHost::new(disabled, gate, Arc::new(MemoryAudit::new())).expect("disabled host");
    assert_eq!(
        host.list_capabilities().await.expect_err("disabled").code(),
        CuaErrorCode::Disabled
    );
    assert!(!driver.marker(MCP_STARTED_FLAG).exists());
}

#[tokio::test]
async fn cua_host_fails_closed_for_manifest_path_version_and_broken_drivers() {
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));

    // 加载时：清单路径不是内置固定位置 → fail-closed。
    let bad_path = DriverManifest {
        relative_path: "../cua-driver.exe".to_owned(),
        ..driver.manifest.clone()
    };
    let error = CuaHost::new(
        driver.config().with_manifest(bad_path),
        Arc::clone(&gate),
        Arc::new(MemoryAudit::new()),
    )
    .expect_err("manifest path must be rejected at load");
    assert_eq!(error.code(), CuaErrorCode::DriverPathInvalid);

    // 加载时：嵌入清单版本与本构建固定的 0.73.7 不符 → fail-closed。
    let bad_version = DriverManifest {
        version: "0.73.6".to_owned(),
        ..driver.manifest.clone()
    };
    let error = CuaHost::new(
        driver.config().with_manifest(bad_version),
        Arc::clone(&gate),
        Arc::new(MemoryAudit::new()),
    )
    .expect_err("manifest version must be rejected at load");
    assert_eq!(error.code(), CuaErrorCode::DriverVersionMismatch);

    // 加载时：enabled=true 但没有嵌入清单 → fail-closed。
    let error = CuaHost::new(
        CuaHostConfig::new(driver.root.clone())
            .with_enabled(true)
            .with_isolation(IsolationPolicy::Standard),
        Arc::clone(&gate),
        Arc::new(MemoryAudit::new()),
    )
    .expect_err("manifest is required when enabled");
    assert_eq!(error.code(), CuaErrorCode::DriverMissing);

    // 启动前：驱动文件不存在。
    let missing_root = driver.root.join("no-such-install");
    let missing_host = CuaHost::new(
        driver.config().with_install_root(missing_root),
        Arc::clone(&gate),
        Arc::new(MemoryAudit::new()),
    )
    .expect("host with missing driver still constructs");
    let error = missing_host
        .list_capabilities()
        .await
        .expect_err("missing driver must be unavailable");
    assert_eq!(error.code(), CuaErrorCode::DriverMissing);
    assert!(!driver.marker(MCP_STARTED_FLAG).exists());

    // 启动前：哈希与嵌入清单不符（篡改/替换）。
    let tampered = DriverManifest {
        sha256: "0".repeat(64),
        ..driver.manifest.clone()
    };
    let tampered_host = CuaHost::new(
        driver.config().with_manifest(tampered),
        Arc::clone(&gate),
        Arc::new(MemoryAudit::new()),
    )
    .expect("tampered-manifest host constructs");
    let error = tampered_host
        .call_capability(
            "cua-driver_echo",
            echo_args("x"),
            &test_scope(),
            &DenyAllPrompt,
            &CancelHandle::new(),
        )
        .await
        .expect_err("tampered driver must be rejected");
    assert_eq!(error.code(), CuaErrorCode::DriverIntegrityMismatch);
    assert!(!driver.marker(MCP_STARTED_FLAG).exists());

    // telemetry disable 失败 → 不启动 MCP。
    let failing = FakeDriver::install();
    std::fs::write(failing.marker(TELEMETRY_FAIL_MARKER), b"1").expect("write fail marker");
    let failing_gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let failing_host =
        CuaHost::new(failing.config(), failing_gate, Arc::new(MemoryAudit::new())).expect("host");
    let error = failing_host
        .list_capabilities()
        .await
        .expect_err("telemetry disable failure must block startup");
    assert_eq!(error.code(), CuaErrorCode::TelemetryDisableFailed);
    assert!(
        !failing.marker(MCP_STARTED_FLAG).exists(),
        "MCP must not start when telemetry disable fails"
    );

    // telemetry disable 超时 → 不启动 MCP。
    let slow = FakeDriver::install();
    std::fs::write(slow.marker(TELEMETRY_SLEEP_MARKER), b"1").expect("write sleep marker");
    let slow_gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let slow_host = CuaHost::new(
        slow.config()
            .with_telemetry_timeout(Duration::from_millis(150)),
        slow_gate,
        Arc::new(MemoryAudit::new()),
    )
    .expect("host");
    let error = slow_host
        .list_capabilities()
        .await
        .expect_err("telemetry disable timeout must block startup");
    assert_eq!(error.code(), CuaErrorCode::TelemetryDisableFailed);
    assert!(!slow.marker(MCP_STARTED_FLAG).exists());
}

#[tokio::test]
async fn cua_host_denies_unknown_policy_denied_and_builtin_capabilities_without_prompting() {
    let driver = FakeDriver::install();
    let mut policy = CuaPolicy::allowing([
        "cua-driver_echo",
        "cua-driver_fail",
        "cua-driver_missing_tool",
    ])
    .with_scopes(ConsentScope::ALL);
    policy.denied_tools.insert("cua-driver_fail".to_owned());
    let gate = make_gate(policy, Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let prompt = ScriptedPrompt::new([]);

    // 内置工具不能经 use_capability 代理。
    let error = host
        .call_capability(
            "read_file",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("built-in tools must not be proxied");
    assert_eq!(error.code(), CuaErrorCode::NotACapability);

    // denylist 优先于 allowlist。
    let error = host
        .call_capability(
            "cua-driver_fail",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("denylisted capability");
    assert_eq!(error.code(), CuaErrorCode::CapabilityDenied);

    // 不在 allowlist。
    let error = host
        .call_capability(
            "cua-driver_crash_now",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("capability outside the allowlist");
    assert_eq!(error.code(), CuaErrorCode::CapabilityDenied);

    // allowlist 里有、但驱动没有发现。
    let error = host
        .call_capability(
            "cua-driver_missing_tool",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("undiscovered capability");
    assert_eq!(error.code(), CuaErrorCode::UnknownCapability);
    assert_eq!(
        prompt.count(),
        0,
        "unknown/denied capabilities must not prompt the user"
    );
    assert!(
        driver.calls().is_empty(),
        "denied calls must never reach the driver"
    );

    let names: Vec<String> = host
        .list_capabilities()
        .await
        .expect("list")
        .into_iter()
        .map(|capability| capability.name)
        .collect();
    assert_eq!(names, vec!["cua-driver_echo".to_owned()]);
    assert!(driver.calls().is_empty());
}

#[tokio::test]
async fn cua_host_consent_denial_and_revocation_block_execution_until_a_new_grant() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(driver.config(), Arc::clone(&gate), audit_sink(&audit)).expect("host");

    // 拒绝：未执行，驱动没有收到 tools/call。
    let prompt = ScriptedPrompt::new([ConsentDecision::Deny]);
    let error = host
        .call_capability(
            "cua-driver_echo",
            echo_args("denied"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("user denied");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(prompt.count(), 1);
    assert!(
        driver.calls().is_empty(),
        "a denied call must not reach the driver"
    );

    // 本会话允许（session），之后同绑定不再询问。
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Session)]);
    let first = host
        .call_capability(
            "cua-driver_echo",
            echo_args("before-revoke"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("session-granted call");
    assert!(!first.is_error);
    assert_eq!(prompt.count(), 1);
    let second_prompt = ScriptedPrompt::new([]);
    let second = host
        .call_capability(
            "cua-driver_echo",
            echo_args("still-granted"),
            &test_scope(),
            second_prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("session grant reuse");
    assert!(!second.is_error);
    assert_eq!(
        second_prompt.count(),
        0,
        "a session grant must not prompt again"
    );
    assert_eq!(driver.calls(), vec!["echo".to_owned(), "echo".to_owned()]);

    // 撤销后立即阻止新调用（仍会询问；这里脚本为空 → 拒绝），驱动调用次数不再增长。
    let grants = gate.grants();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].scope, ConsentScope::Session);
    assert!(gate.revoke(&grants[0].id).expect("revoke session grant"));
    let after_revoke = ScriptedPrompt::new([]);
    let error = host
        .call_capability(
            "cua-driver_echo",
            echo_args("after-revoke"),
            &test_scope(),
            after_revoke.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("revoked grant must not execute");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(after_revoke.count(), 1);
    assert_eq!(
        driver.calls(),
        vec!["echo".to_owned(), "echo".to_owned()],
        "a revoked call must not reach the driver"
    );

    // 再次明确允许（once）才重新执行。
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let third = host
        .call_capability(
            "cua-driver_echo",
            echo_args("new-grant"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("new once grant");
    assert!(!third.is_error);
    assert_eq!(
        driver.calls(),
        vec!["echo".to_owned(), "echo".to_owned(), "echo".to_owned()]
    );

    let events = audit.events();
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::ConsentDenied { reason, .. } if reason == "user_denied"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::ConsentRevoked {
            scope: ConsentScope::Session,
            ..
        }
    )));
    host.stop().await;
}

#[tokio::test]
async fn cua_host_permanent_grant_survives_gate_and_host_restart() {
    let driver = FakeDriver::install();
    let memory = Arc::new(MemoryConsentStore::new());
    let store: Arc<dyn ConsentStore> = memory.clone();
    let audit1 = Arc::new(MemoryAudit::new());
    let gate1 = Arc::new(
        ConsentGate::new(Arc::clone(&store), policy_all(), audit_sink(&audit1))
            .expect("first gate"),
    );
    let host1 = CuaHost::new(driver.config(), gate1, audit_sink(&audit1)).expect("first host");
    let scope1 = CallScope::local("device-1", "session-a", "project-1");
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Permanent)]);
    let first = host1
        .call_capability(
            "cua-driver_echo",
            echo_args("first"),
            &scope1,
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("permanent-granted call");
    assert!(!first.is_error);
    assert_eq!(prompt.count(), 1);
    assert_eq!(memory.records().len(), 1);
    assert_eq!(memory.records()[0].scope, ConsentScope::Permanent);
    host1.stop().await;
    drop(host1);
    drop(scope1);

    // 会话重启：新 gate 用同一个 store 恢复永久授权；新的 session id 不应要求重新同意。
    let audit2 = Arc::new(MemoryAudit::new());
    let gate2 = Arc::new(
        ConsentGate::new(Arc::clone(&store), policy_all(), audit_sink(&audit2))
            .expect("second gate"),
    );
    assert_eq!(gate2.grants().len(), 1, "permanent grant must be restored");
    let host2 = CuaHost::new(driver.config(), gate2, audit_sink(&audit2)).expect("second host");
    let scope2 = CallScope::local("device-1", "session-b", "project-1");
    let prompt = ScriptedPrompt::new([]);
    let second = host2
        .call_capability(
            "cua-driver_echo",
            echo_args("second"),
            &scope2,
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("permanent grant reuse across sessions");
    assert_eq!(second.text, r#"{"text":"second"}"#);
    assert_eq!(
        prompt.count(),
        0,
        "a restored permanent grant must not prompt again"
    );

    // 其他项目/用户/设备/服务器不复用永久授权（会重新询问，被拒绝）。
    for different in [
        CallScope::local("device-1", "session-b", "project-2"),
        CallScope {
            user: "other-user".to_owned(),
            ..scope2.clone()
        },
        CallScope {
            device_id: "device-2".to_owned(),
            ..scope2.clone()
        },
        CallScope {
            server: "https://other.invalid".to_owned(),
            ..scope2.clone()
        },
    ] {
        let prompt = ScriptedPrompt::new([ConsentDecision::Deny]);
        let error = host2
            .call_capability(
                "cua-driver_echo",
                echo_args("cross-scope"),
                &different,
                prompt.as_ref(),
                &CancelHandle::new(),
            )
            .await
            .expect_err("permanent grant must be binding-scoped");
        assert_eq!(error.code(), CuaErrorCode::ConsentDenied, "{different:?}");
        assert_eq!(prompt.count(), 1);
    }

    // 另一能力不复用 echo 的永久授权。
    let prompt = ScriptedPrompt::new([ConsentDecision::Deny]);
    let error = host2
        .call_capability(
            "cua-driver_env",
            Map::new(),
            &scope2,
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("another capability must ask again");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(prompt.count(), 1);
    assert_eq!(
        driver.calls(),
        vec!["echo".to_owned(), "echo".to_owned()],
        "only the two authorized echo calls may reach the driver"
    );
    host2.stop().await;
}

#[tokio::test]
async fn cua_host_call_timeout_is_structured_and_next_call_lazily_restarts_the_driver() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(
        driver
            .config()
            .with_call_timeout(Duration::from_millis(150)),
        gate,
        audit_sink(&audit),
    )
    .expect("host");
    let prompt = ScriptedPrompt::new([
        ConsentDecision::Allow(ConsentScope::Once),
        ConsentDecision::Allow(ConsentScope::Once),
    ]);

    let error = host
        .call_capability(
            "cua-driver_hang",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("hang must time out");
    assert_eq!(error.code(), CuaErrorCode::CallTimeout);
    assert!(error.result_may_be_unknown());
    assert!(error.to_string().contains("cua.call_timeout"));
    wait_for_driver_stop(&host).await;

    // 后续的新调用懒启动一个新驱动；失败的 hang 不会被重放。
    let result = host
        .call_capability(
            "cua-driver_echo",
            echo_args("after-timeout"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("call after timeout");
    assert_eq!(result.text, r#"{"text":"after-timeout"}"#);
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|name| name.as_str() == "hang")
            .count(),
        1,
        "a timed-out call must not be replayed"
    );
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|name| name.as_str() == "echo")
            .count(),
        1
    );
    assert!(audit.events().iter().any(|event| matches!(
        event,
        AuditEvent::CallFinished {
            outcome: CallOutcome::Timeout,
            ..
        }
    )));
    host.stop().await;
}

#[tokio::test]
async fn cua_host_cancellation_propagates_to_the_driver_process() {
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let cancel = CancelHandle::new();
    let trigger = cancel.clone();
    let caller = host.clone();
    let task = tokio::spawn(async move {
        let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
        let scope = test_scope();
        caller
            .call_capability(
                "cua-driver_hang",
                Map::new(),
                &scope,
                prompt.as_ref(),
                &trigger,
            )
            .await
    });
    wait_for_call(&driver, "hang").await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel wait timed out")
        .expect("cancel task panicked");
    let error = result.expect_err("a cancelled call must fail");
    assert_eq!(error.code(), CuaErrorCode::CallCancelled);
    assert!(error.result_may_be_unknown());
    wait_for_driver_stop(&host).await;

    // 取消后新的调用可以懒启动新驱动（需重新同意），不会重放被取消的 hang。
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let result = host
        .call_capability(
            "cua-driver_echo",
            echo_args("after-cancel"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("call after cancel");
    assert_eq!(result.text, r#"{"text":"after-cancel"}"#);
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|name| name.as_str() == "hang")
            .count(),
        1
    );
    host.stop().await;
}

#[tokio::test]
async fn cua_host_driver_crash_is_structured_and_not_retried() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(driver.config(), gate, audit_sink(&audit)).expect("host");
    let prompt = ScriptedPrompt::new([
        ConsentDecision::Allow(ConsentScope::Once),
        ConsentDecision::Allow(ConsentScope::Once),
    ]);

    let error = host
        .call_capability(
            "cua-driver_crash_now",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("crash must fail the call");
    assert_eq!(error.code(), CuaErrorCode::DriverCrashed);
    assert!(error.result_may_be_unknown());
    assert!(
        error.message().contains("exit code 7"),
        "unexpected message: {}",
        error.message()
    );
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|name| name.as_str() == "crash_now")
            .count(),
        1,
        "a crashed call must not be retried automatically"
    );

    let result = host
        .call_capability(
            "cua-driver_echo",
            echo_args("after-crash"),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("next call lazily restarts the driver");
    assert_eq!(result.text, r#"{"text":"after-crash"}"#);
    assert_eq!(prompt.count(), 2, "each call consumed its own once grant");
    host.stop().await;
}

#[tokio::test]
async fn cua_host_truncates_model_output_and_audit_contains_no_raw_arguments() {
    let driver = FakeDriver::install();
    let audit = Arc::new(MemoryAudit::new());
    let gate = make_gate(policy_all(), Arc::clone(&audit));
    let host = CuaHost::new(
        driver.config().with_max_result_chars(96),
        gate,
        audit_sink(&audit),
    )
    .expect("host");
    let secret = format!("SECRET-ARG-{}", "x".repeat(400));
    let arguments = echo_args(&secret);
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let result = host
        .call_capability(
            "cua-driver_echo",
            arguments.clone(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("echo");
    assert!(result.truncated);
    assert!(result.text.chars().count() <= 96);
    assert!(result.text.ends_with("[truncated]"));
    assert_eq!(
        result.content.len(),
        1,
        "raw content blocks remain available"
    );

    let audit_json = audit.events_json();
    assert!(
        !audit_json.contains("SECRET-ARG"),
        "audit events must not contain raw argument values: {audit_json}"
    );
    assert!(audit_json.contains(&sha256_hex(args_json(&arguments).as_bytes())));
    let prompt_debug = format!("{:?}", prompt.requests());
    assert!(
        !prompt_debug.contains("SECRET-ARG"),
        "consent prompt metadata must not contain raw argument values"
    );
    host.stop().await;
}

#[tokio::test]
async fn cua_host_child_environment_is_allowlisted() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "test precondition: the parent has CARGO_MANIFEST_DIR"
    );
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let result = host
        .call_capability(
            "cua-driver_env",
            Map::new(),
            &test_scope(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("env tool");
    let keys: Vec<&str> = result.text.lines().collect();
    assert!(
        !keys
            .iter()
            .any(|key| key.eq_ignore_ascii_case("CARGO_MANIFEST_DIR")),
        "parent env leaked into the driver: {keys:?}"
    );
    assert!(
        !keys
            .iter()
            .any(|key| key.eq_ignore_ascii_case("CARGO_PKG_VERSION")),
        "parent env leaked into the driver: {keys:?}"
    );
    assert!(
        keys.len() < 32,
        "child environment is not minimal: {keys:?}"
    );
    host.stop().await;
}

// ---------------------------------------------------------------------------
// ConsentGate：状态机（不经过宿主）
// ---------------------------------------------------------------------------

#[test]
fn consent_gate_once_grants_are_single_use_and_argument_bound() {
    let gate = ConsentGate::new(
        memory_store(),
        CuaPolicy::allowing(["cua-driver_echo"]).with_scopes([ConsentScope::Once]),
        Arc::new(NoopAudit),
    )
    .expect("gate");
    let subject = subject("cua-driver_echo");
    let grant = gate
        .grant_once(&subject, "call-1", "hash-a")
        .expect("once grant");
    assert_eq!(grant.scope, ConsentScope::Once);
    assert_eq!(grant.call_id.as_deref(), Some("call-1"));
    assert_eq!(grant.arguments_hash.as_deref(), Some("hash-a"));
    assert!(grant.expires_at_ms.is_some());

    // 参数哈希/调用 id 不匹配 → 不能使用，也不会消耗原授权。
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash-b")
            .expect_err("wrong argument hash")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    assert_eq!(
        gate.authorize(&subject, "call-2", "hash-a")
            .expect_err("wrong call id")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    // 当前策略只允许 once。
    assert_eq!(
        gate.grant(ConsentScope::Session, &subject)
            .expect_err("session not allowed")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    assert_eq!(
        gate.grant(ConsentScope::Permanent, &subject)
            .expect_err("permanent not allowed")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    // 正确绑定只消费一次。
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash-a")
            .expect("consume once"),
        Authorization::Once
    );
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash-a")
            .expect_err("once must be consumed")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    assert!(gate.grants().is_empty());
}

#[test]
fn consent_gate_session_authorization_is_binding_scoped_and_clearable() {
    let memory = Arc::new(MemoryConsentStore::new());
    let store: Arc<dyn ConsentStore> = memory.clone();
    let gate =
        ConsentGate::new(Arc::clone(&store), policy_all(), Arc::new(NoopAudit)).expect("gate");
    let subject = subject("cua-driver_echo");
    let grant = gate
        .grant(ConsentScope::Session, &subject)
        .expect("session grant");
    assert!(grant.expires_at_ms.is_some());
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash")
            .expect("session match"),
        Authorization::Session
    );

    for different in [
        ConsentSubject {
            session_id: "session-2".to_owned(),
            ..subject.clone()
        },
        ConsentSubject {
            project_id: "project-2".to_owned(),
            ..subject.clone()
        },
        ConsentSubject {
            user: "other-user".to_owned(),
            ..subject.clone()
        },
        ConsentSubject {
            device_id: "device-2".to_owned(),
            ..subject.clone()
        },
        ConsentSubject {
            server: "https://other.invalid".to_owned(),
            ..subject.clone()
        },
        ConsentSubject {
            capability: "cua-driver_env".to_owned(),
            ..subject.clone()
        },
    ] {
        assert_eq!(
            gate.authorize(&different, "call-1", "hash")
                .expect_err("must not match")
                .code(),
            CuaErrorCode::ConsentRequired,
            "{different:?}"
        );
    }
    assert!(
        memory.records().is_empty(),
        "session grants must not be persisted"
    );

    // 会话结束清 session。
    assert_eq!(gate.clear_session(), 1);
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash")
            .expect_err("cleared")
            .code(),
        CuaErrorCode::ConsentRequired
    );
}

#[test]
fn consent_gate_permanent_grant_survives_restart_and_is_binding_scoped() {
    let memory = Arc::new(MemoryConsentStore::new());
    let store: Arc<dyn ConsentStore> = memory.clone();
    let gate =
        ConsentGate::new(Arc::clone(&store), policy_all(), Arc::new(NoopAudit)).expect("gate");
    let subject = subject("cua-driver_echo");
    let permanent = gate
        .grant(ConsentScope::Permanent, &subject)
        .expect("permanent grant");
    assert_eq!(permanent.expires_at_ms, None);
    assert_eq!(
        memory.records().len(),
        1,
        "only permanent grants are persisted"
    );
    assert_eq!(memory.records()[0].scope, ConsentScope::Permanent);

    // 同绑定、不同 session → 永久授权仍有效。
    let next_session = ConsentSubject {
        session_id: "session-9000".to_owned(),
        ..subject.clone()
    };
    assert_eq!(
        gate.authorize(&next_session, "call-new", "hash")
            .expect("permanent across sessions"),
        Authorization::Permanent
    );
    drop(gate);

    // 重建 gate（会话/进程重启）→ 从同一个 store 恢复。
    let restored = ConsentGate::new(Arc::clone(&store), policy_all(), Arc::new(NoopAudit))
        .expect("restored gate");
    assert_eq!(restored.grants().len(), 1);
    assert_eq!(
        restored
            .authorize(&next_session, "call-2", "hash")
            .expect("restored permanent"),
        Authorization::Permanent
    );
    for different in [
        ConsentSubject {
            project_id: "project-2".to_owned(),
            ..next_session.clone()
        },
        ConsentSubject {
            user: "other-user".to_owned(),
            ..next_session.clone()
        },
        ConsentSubject {
            device_id: "device-2".to_owned(),
            ..next_session.clone()
        },
        ConsentSubject {
            server: "https://other.invalid".to_owned(),
            ..next_session.clone()
        },
        ConsentSubject {
            tenant: "other-tenant".to_owned(),
            ..next_session.clone()
        },
        ConsentSubject {
            capability: "cua-driver_env".to_owned(),
            ..next_session.clone()
        },
    ] {
        assert_eq!(
            restored
                .authorize(&different, "call-2", "hash")
                .expect_err("permanent grant must be binding-scoped")
                .code(),
            CuaErrorCode::ConsentRequired,
            "{different:?}"
        );
    }

    // 撤销永久授权立即生效并持久化。
    let id = restored.grants()[0].id.clone();
    assert!(restored.revoke(&id).expect("revoke permanent"));
    assert!(memory.records().is_empty());
    assert_eq!(
        restored
            .authorize(&next_session, "call-3", "hash")
            .expect_err("revoked")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    let after_restart = ConsentGate::new(Arc::clone(&store), policy_all(), Arc::new(NoopAudit))
        .expect("restored again");
    assert!(after_restart.grants().is_empty());
    assert_eq!(
        after_restart
            .authorize(&next_session, "call-4", "hash")
            .expect_err("revocation must persist")
            .code(),
        CuaErrorCode::ConsentRequired
    );
}

#[tokio::test]
async fn consent_gate_prompt_decisions_and_session_deny_rule() {
    let audit = Arc::new(MemoryAudit::new());
    let gate = ConsentGate::new(memory_store(), policy_all(), audit_sink(&audit)).expect("gate");
    let echo_subject = subject("cua-driver_echo");
    let cancel = CancelHandle::new();

    // DenyForSession → 拒绝并创建会话拒绝规则。
    let prompt = ScriptedPrompt::new([ConsentDecision::DenyForSession]);
    let error = gate
        .authorize_with_prompt(
            &echo_subject,
            "call-1",
            "hash",
            2,
            vec!["text".to_owned()],
            preview_for("cua-driver_echo"),
            prompt.as_ref(),
            &cancel,
        )
        .await
        .expect_err("deny for session");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(prompt.count(), 1);
    assert!(gate.grants().is_empty());
    assert_eq!(gate.deny_rules().len(), 1);

    // 拒绝规则生效：再次请求不弹窗、直接拒绝。
    let second = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let error = gate
        .authorize_with_prompt(
            &echo_subject,
            "call-2",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_echo"),
            second.as_ref(),
            &cancel,
        )
        .await
        .expect_err("deny rule");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(
        second.count(),
        0,
        "a session deny rule must suppress the prompt"
    );

    // 撤销拒绝规则后才会重新询问；此次 Allow(Session) 成功。
    let rule_id = gate.deny_rules()[0].id.clone();
    assert!(gate.revoke(&rule_id).expect("revoke deny rule"));
    let third = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Session)]);
    assert_eq!(
        gate.authorize_with_prompt(
            &echo_subject,
            "call-3",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_echo"),
            third.as_ref(),
            &cancel,
        )
        .await
        .expect("allow session"),
        Authorization::Session
    );
    assert_eq!(third.count(), 1);

    // 单纯 Deny 只拒绝当前请求，不创建拒绝规则。
    let other = subject("cua-driver_env");
    let fourth = ScriptedPrompt::new([ConsentDecision::Deny]);
    let error = gate
        .authorize_with_prompt(
            &other,
            "call-4",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_env"),
            fourth.as_ref(),
            &cancel,
        )
        .await
        .expect_err("single deny");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert!(gate.deny_rules().is_empty());
    let fifth = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    assert_eq!(
        gate.authorize_with_prompt(
            &other,
            "call-5",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_env"),
            fifth.as_ref(),
            &cancel,
        )
        .await
        .expect("retry after single deny"),
        Authorization::Once
    );
    assert_eq!(fifth.count(), 1);

    let events = audit.events();
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::ConsentDenied { reason, .. } if reason == "user_denied_for_session"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AuditEvent::ConsentDenied { reason, .. } if reason == "user_denied"
    )));
}

#[tokio::test]
async fn consent_gate_approval_timeout_is_a_denial_and_records_audit() {
    let audit = Arc::new(MemoryAudit::new());
    let policy = policy_all().with_approval_timeout(Duration::from_millis(60));
    let gate = ConsentGate::new(memory_store(), policy, audit_sink(&audit)).expect("gate");
    let subject = subject("cua-driver_echo");
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        gate.authorize_with_prompt(
            &subject,
            "call-1",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_echo"),
            &PendingPrompt,
            &CancelHandle::new(),
        ),
    )
    .await
    .expect("the gate must not hang forever")
    .expect_err("timeout means denied");
    assert_eq!(error.code(), CuaErrorCode::ConsentTimeout);
    assert!(error.message().contains("60 ms"));
    assert!(gate.grants().is_empty());
    assert!(audit.events().iter().any(|event| matches!(
        event,
        AuditEvent::ConsentDenied { reason, .. } if reason == "approval_timeout"
    )));
}

#[tokio::test]
async fn consent_gate_prompt_cancel_is_a_structured_failure() {
    let gate = ConsentGate::new(memory_store(), policy_all(), Arc::new(NoopAudit)).expect("gate");
    let cancel = CancelHandle::new();
    cancel.cancel();
    let error = gate
        .authorize_with_prompt(
            &subject("cua-driver_echo"),
            "call-1",
            "hash",
            2,
            Vec::new(),
            preview_for("cua-driver_echo"),
            &PendingPrompt,
            &cancel,
        )
        .await
        .expect_err("cancelled consent request");
    assert_eq!(error.code(), CuaErrorCode::ConsentCancelled);
    assert!(gate.grants().is_empty());
}

#[test]
fn consent_gate_policy_tightening_pauses_stored_grants_and_high_risk_is_once_only() {
    let gate = ConsentGate::new(memory_store(), policy_all(), Arc::new(NoopAudit)).expect("gate");
    let echo_subject = subject("cua-driver_echo");
    gate.grant(ConsentScope::Session, &echo_subject)
        .expect("session grant");
    assert_eq!(
        gate.authorize(&echo_subject, "call-1", "hash")
            .expect("session match"),
        Authorization::Session
    );

    // 策略收紧：不再允许 session → 记录仍保留（审计），但不再用于放行。
    let mut tightened = policy_all();
    tightened.allowed_scopes = [ConsentScope::Once, ConsentScope::Permanent]
        .into_iter()
        .collect();
    gate.set_policy(tightened).expect("set policy");
    assert_eq!(
        gate.authorize(&echo_subject, "call-2", "hash")
            .expect_err("session paused")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    assert_eq!(gate.grants().len(), 1, "the stored grant stays for audit");
    gate.set_policy(policy_all()).expect("restore local policy");
    assert_eq!(
        gate.authorize(&echo_subject, "call-3", "hash")
            .expect("session usable again once policy allows it"),
        Authorization::Session
    );

    // 把工具从 allowlist 移除 → capability_denied。
    let mut removed = policy_all();
    removed.allowed_tools.remove("cua-driver_echo");
    gate.set_policy(removed).expect("set policy");
    assert_eq!(
        gate.authorize(&echo_subject, "call-4", "hash")
            .expect_err("tool removed")
            .code(),
        CuaErrorCode::CapabilityDenied
    );

    // 高风险工具只允许 once；permanent/session 被明确拒绝。
    let risk_policy = policy_all().with_high_risk(["cua-driver_hang"]);
    let risk_gate =
        ConsentGate::new(memory_store(), risk_policy, Arc::new(NoopAudit)).expect("risk gate");
    let risky = subject("cua-driver_hang");
    assert_eq!(
        risk_gate
            .grant(ConsentScope::Permanent, &risky)
            .expect_err("high-risk permanent")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    assert_eq!(
        risk_gate
            .grant(ConsentScope::Session, &risky)
            .expect_err("high-risk session")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    let once = risk_gate
        .grant_once(&risky, "call-5", "hash")
        .expect("high-risk once");
    assert_eq!(once.scope, ConsentScope::Once);
    assert_eq!(
        risk_gate
            .authorize(&risky, "call-5", "hash")
            .expect("consume high-risk once"),
        Authorization::Once
    );
}

#[test]
fn consent_gate_fails_closed_when_permanent_grants_cannot_be_persisted_or_loaded() {
    let gate = ConsentGate::new(Arc::new(FailingStore), policy_all(), Arc::new(NoopAudit))
        .expect("gate with failing store still constructs");
    let subject = subject("cua-driver_echo");
    let error = gate
        .grant(ConsentScope::Permanent, &subject)
        .expect_err("save failure must fail the grant");
    assert_eq!(error.code(), CuaErrorCode::ConsentStoreFailed);
    assert!(
        gate.grants().is_empty(),
        "no in-memory grant may be installed when persistence failed"
    );
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash")
            .expect_err("no grant")
            .code(),
        CuaErrorCode::ConsentRequired
    );

    let error = ConsentGate::new(
        Arc::new(LoadFailingStore),
        policy_all(),
        Arc::new(NoopAudit),
    )
    .expect_err("load failure must fail closed");
    assert_eq!(error.code(), CuaErrorCode::ConsentStoreFailed);
}

// ---------------------------------------------------------------------------
// 工具层真实接线：ToolRegistry + AgentRuntime + 真实 stdio 假驱动
// ---------------------------------------------------------------------------

struct ApproveAll;

impl ApprovalGate for ApproveAll {
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
        let approval = ToolApproval::with_decision(
            request.session_id,
            request.call.id,
            ApprovalDecision::Approve,
        );
        Box::pin(async move { Ok(approval) })
    }
}

fn usage() -> Usage {
    Usage {
        input_tokens: 1,
        output_tokens: 1,
    }
}

fn text_step(text: &str) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: usage(),
        },
    ])
}

fn tool_step(call: ToolCall) -> MockStep {
    Ok(vec![
        ProviderEvent::ToolCall(call),
        ProviderEvent::Finished {
            finish_reason: Some("tool_calls".to_owned()),
            usage: usage(),
        },
    ])
}

fn turn_request() -> TurnRequest {
    TurnRequest {
        session_id: "session-1".to_owned(),
        turn_id: "turn-1".to_owned(),
        messages: vec![ProviderMessage::User("do the thing".to_owned())],
    }
}

async fn run_turn(runtime: &AgentRuntime) -> TurnOutcome {
    let (sender, mut receiver) = mpsc::channel(64);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn(turn_request(), &sender, &cancel)
        .await
        .expect("runtime turn");
    while receiver.try_recv().is_ok() {}
    outcome
}

#[tokio::test]
async fn use_capability_is_the_only_registered_tool_and_runs_through_the_engine_runtime() {
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let tool = UseCapabilityTool::new(host.clone(), test_scope(), prompt.clone());
    let mut registry = ToolRegistry::new();
    registry
        .register(tool, false)
        .expect("register use_capability");
    assert_eq!(UseCapabilityTool::NAME, "use_capability");

    let definitions = registry.definitions();
    assert_eq!(
        definitions.len(),
        1,
        "raw CUA tools must not be registered in the model-visible registry"
    );
    let definition = &definitions[0];
    assert_eq!(definition.name, "use_capability");
    let schema = &definition.parameters;
    assert_eq!(schema["properties"]["capability"]["type"], "string");
    assert_eq!(schema["properties"]["arguments"]["type"], "object");
    assert!(
        schema.get("required").is_none(),
        "the fixed schema must not require fields"
    );
    let mut property_names: Vec<&str> = schema["properties"]
        .as_object()
        .expect("properties object")
        .keys()
        .map(String::as_str)
        .collect();
    property_names.sort_unstable();
    assert_eq!(property_names, vec!["arguments", "capability"]);
    let schema_text = serde_json::to_string(schema).expect("schema text");
    assert!(
        !schema_text.contains("cua-driver_"),
        "the fixed schema must not embed CUA tool names"
    );

    let provider = Arc::new(MockProvider::new(vec![
        tool_step(ToolCall::new(
            "call-1",
            "use_capability",
            r#"{"capability":"cua-driver_echo","arguments":{"text":"via-runtime"}}"#,
        )),
        text_step("done"),
    ]));
    let runtime = AgentRuntime::new(provider.clone(), Arc::new(registry), Arc::new(ApproveAll));
    let outcome = run_turn(&runtime).await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    let tool_message = outcome
        .messages
        .iter()
        .find_map(|message| match message {
            ProviderMessage::Tool {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result message");
    assert_eq!(tool_message.0, r#"{"text":"via-runtime"}"#);
    assert!(!tool_message.1);

    // 第二次模型请求只看得到 use_capability，看不到任何原始 CUA 工具。
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].tools.len(), 1);
    assert_eq!(requests[1].tools[0].name, "use_capability");
    assert_eq!(prompt.count(), 1, "consent was requested exactly once");
    assert_eq!(driver.calls(), vec!["echo".to_owned()]);
    host.stop().await;
}

#[tokio::test]
async fn use_capability_lists_without_consent_and_reports_consent_denial_to_the_model() {
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let prompt = ScriptedPrompt::new([]); // 任何询问都会得到 Deny
    let tool = UseCapabilityTool::new(host.clone(), test_scope(), prompt.clone());
    let mut registry = ToolRegistry::new();
    registry
        .register(tool, false)
        .expect("register use_capability");

    let provider = Arc::new(MockProvider::new(vec![
        tool_step(ToolCall::new("call-1", "use_capability", "{}")),
        tool_step(ToolCall::new(
            "call-2",
            "use_capability",
            r#"{"capability":"cua-driver_echo","arguments":{"text":"not-allowed"}}"#,
        )),
        text_step("done"),
    ]));
    let runtime = AgentRuntime::new(provider.clone(), Arc::new(registry), Arc::new(ApproveAll));
    let outcome = run_turn(&runtime).await;
    assert_eq!(outcome.status, TurnStatus::Completed);

    let tool_messages: Vec<(String, bool)> = outcome
        .messages
        .iter()
        .filter_map(|message| match message {
            ProviderMessage::Tool {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_messages.len(), 2);
    assert!(
        !tool_messages[0].1 && tool_messages[0].0.contains("cua-driver_echo"),
        "listing must return the visible capabilities: {}",
        tool_messages[0].0
    );
    assert!(
        tool_messages[1].1 && tool_messages[1].0.contains("cua.consent_denied"),
        "a denied call must be an error tool result naming the consent code: {}",
        tool_messages[1].0
    );
    assert_eq!(
        prompt.count(),
        1,
        "listing must not prompt; only the capability call prompts"
    );
    assert!(
        driver.calls().is_empty(),
        "a denied capability call must not reach the driver"
    );
    host.stop().await;
}

#[tokio::test]
async fn runtime_cancellation_drops_the_tool_call_and_kills_the_driver() {
    let driver = FakeDriver::install();
    let gate = make_gate(policy_all(), Arc::new(MemoryAudit::new()));
    let host = CuaHost::new(driver.config(), gate, Arc::new(MemoryAudit::new())).expect("host");
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let tool = UseCapabilityTool::new(host.clone(), test_scope(), prompt.clone());
    let mut registry = ToolRegistry::new();
    registry
        .register(tool, false)
        .expect("register use_capability");

    // 模型请求一个永不返回的 CUA 调用；回合随后被取消，运行时会 drop 工具 future。
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(ToolCall::new(
            "call-1",
            "use_capability",
            r#"{"capability":"cua-driver_hang"}"#,
        )),
        text_step("unused"),
    ]));
    let runtime = AgentRuntime::new(provider, Arc::new(registry), Arc::new(ApproveAll));
    let (sender, mut receiver) = mpsc::channel(64);
    let cancel = CancelHandle::new();
    let trigger = cancel.clone();
    let runner =
        tokio::spawn(async move { runtime.run_turn(turn_request(), &sender, &cancel).await });
    wait_for_call(&driver, "hang").await;
    trigger.cancel();

    let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("runtime cancel wait timed out")
        .expect("runtime task panicked")
        .expect("turn outcome");
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    while receiver.try_recv().is_ok() {}

    // 工具 future 被丢弃后，取消通过内部句柄传给 MCP 客户端并终止驱动进程。
    wait_for_driver_stop(&host).await;
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|name| name.as_str() == "hang")
            .count(),
        1,
        "the cancelled call must not be replayed"
    );
    assert_eq!(prompt.count(), 1);
    host.stop().await;
}
