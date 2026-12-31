//! 真实 `cua-driver 0.73.7` 的端到端验证（显式运行）。
//!
//! 默认测试套件不启动真实驱动：只有 `CHIRON_CUA_REAL_DRIVER_TEST=1` 时才运行，且仅在
//! `resources/cua-driver/` 存在时执行；否则打印 skip 并返回。验证内容：
//!
//! 1. 仓库驱动包对固定清单的哈希校验（`DriverPackage::load_verified(Pinned)`）；
//! 2. 直接运行 `cua-driver.exe --version`，必须是 `cua-driver 0.73.7`；
//! 3. 经 `McpClient` 做真实 `initialize` + `tools/list`，与 `CUA_DRIVER_0_73_7_TOOLS` 快照比对；
//! 4. 经 `CuaHost`（先 `telemetry disable`，再 `mcp`）列能力，并由本地允许一次 prompt 调用
//!    只读的 `cua-driver_get_screen_size`；
//! 5. `stop()` 后确认没有本进程启动的 cua-driver / cua-driver-uia 进程残留。

#![cfg(windows)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chiron_engine::CancelHandle;
use chiron_engine::cua::{
    AuditSink, CUA_DRIVER_0_73_7_TOOLS, CallScope, ConsentDecision, ConsentFuture, ConsentGate,
    ConsentPrompt, ConsentPromptRequest, ConsentScope, CuaHost, CuaHostConfig, DriverPackage,
    DriverPackageTrust, IsolationPolicy, MemoryAudit, MemoryConsentStore, default_driver_policy,
};
use chiron_engine::mcp::{McpClient, McpClientConfig};
use serde_json::{Map, Value};

struct AllowOncePrompt {
    requests: AtomicUsize,
}

impl ConsentPrompt for AllowOncePrompt {
    fn request_consent(&self, _request: ConsentPromptRequest) -> ConsentFuture<'_> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { ConsentDecision::Allow(ConsentScope::Once) })
    }
}

fn repo_package() -> Option<PathBuf> {
    let package = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("resources")
        .join("cua-driver");
    package.join("manifest.json").is_file().then_some(package)
}

fn enabled() -> bool {
    std::env::var_os("CHIRON_CUA_REAL_DRIVER_TEST").is_some()
}

/// All currently running cua-driver processes (main executable and UIA helper).
fn cua_driver_pids() -> BTreeSet<u32> {
    let output = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
        .expect("run tasklist");
    let text = String::from_utf8_lossy(&output.stdout);
    let mut pids = BTreeSet::new();
    for line in text.lines() {
        let mut fields = line.split("\",\"");
        let image = fields.next().unwrap_or_default().trim_matches('"');
        let pid = fields.next().unwrap_or_default().trim_matches('"');
        if matches!(
            image.to_ascii_lowercase().as_str(),
            "cua-driver.exe" | "cua-driver-uia.exe"
        ) && let Ok(pid) = pid.parse::<u32>()
        {
            pids.insert(pid);
        }
    }
    pids
}

fn wait_for_no_new_driver_processes(before: &BTreeSet<u32>) -> BTreeSet<u32> {
    let mut remaining = BTreeSet::new();
    for _ in 0..60 {
        remaining = cua_driver_pids()
            .into_iter()
            .filter(|pid| !before.contains(pid))
            .collect();
        if remaining.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    remaining
}

#[test]
fn real_driver_version_is_0737() {
    if !enabled() {
        eprintln!(
            "skipping: set CHIRON_CUA_REAL_DRIVER_TEST=1 to run the real cua-driver verification"
        );
        return;
    }
    let Some(package) = repo_package() else {
        eprintln!("skipping: resources/cua-driver/manifest.json not present");
        return;
    };
    let exe = package.join("win32-x64").join("cua-driver.exe");
    let output = Command::new(&exe)
        .arg("--version")
        .output()
        .expect("run cua-driver --version");
    assert!(
        output.status.success(),
        "--version exit status: {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "cua-driver 0.73.7");
}

#[tokio::test]
async fn real_driver_mcp_handshake_tools_list_and_one_cua_host_call() {
    if !enabled() {
        eprintln!(
            "skipping: set CHIRON_CUA_REAL_DRIVER_TEST=1 to run the real cua-driver verification"
        );
        return;
    }
    let Some(package_root) = repo_package() else {
        eprintln!("skipping: resources/cua-driver/manifest.json not present");
        return;
    };
    let before = cua_driver_pids();

    // 1. Pinned package verification (manifest bytes + every win32-x64 file).
    let package = DriverPackage::load_verified(&package_root, DriverPackageTrust::Pinned)
        .expect("real package must verify against the pinned manifest");
    assert_eq!(package.manifest().version, "0.73.7");
    assert_eq!(package.manifest().files.len(), 6);

    // 2. Direct McpClient handshake and tools/list against the real driver.
    let direct = McpClient::connect(
        McpClientConfig::new(package.driver_exe())
            .with_args(["mcp"])
            .with_request_timeout(Duration::from_secs(30))
            .with_call_timeout(Duration::from_secs(30))
            .with_shutdown_timeout(Duration::from_secs(5)),
    )
    .await
    .expect("real driver initialize handshake");
    assert_eq!(direct.server_info().name, "cua-driver");
    assert_eq!(direct.server_info().version, "0.73.7");
    println!(
        "real driver handshake ok: server={} {} protocol={}",
        direct.server_info().name,
        direct.server_info().version,
        direct.protocol_version()
    );
    let tools = direct.list_tools().await.expect("real driver tools/list");
    let names: BTreeSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let known: BTreeSet<&str> = CUA_DRIVER_0_73_7_TOOLS.into_iter().collect();
    assert_eq!(
        names, known,
        "driver tools/list must match the reviewed 0.73.7 snapshot"
    );
    println!("real driver tools/list ok: {} tools", tools.len());
    direct.shutdown().await;
    drop(direct);

    // 3. Through CuaHost: telemetry disable + mcp + list + one local allow-once call.
    let audit_sink: Arc<dyn AuditSink> = Arc::new(MemoryAudit::new());
    let gate = Arc::new(
        ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            default_driver_policy(),
            audit_sink.clone(),
        )
        .expect("consent gate"),
    );
    let config = CuaHostConfig::new(package_root.clone())
        .with_driver_root(package_root.clone())
        .with_manifest(package.driver_manifest().expect("host manifest"))
        .with_enabled(true)
        .with_isolation(IsolationPolicy::Standard)
        .with_request_timeout(Duration::from_secs(30))
        .with_call_timeout(Duration::from_secs(30));
    let host = CuaHost::new(config, gate, audit_sink).expect("real CuaHost");
    let capabilities = host
        .list_capabilities()
        .await
        .expect("real CuaHost list_capabilities");
    assert!(!capabilities.is_empty());
    assert!(
        capabilities
            .iter()
            .any(|c| c.name == "cua-driver_get_screen_size")
    );
    assert!(
        !capabilities
            .iter()
            .any(|c| c.name == "cua-driver_run_script")
    );
    assert!(
        !capabilities
            .iter()
            .any(|c| c.name == "cua-driver_launch_app")
    );
    println!(
        "real CuaHost list_capabilities ok: {} allowed capabilities",
        capabilities.len()
    );

    let prompt = AllowOncePrompt {
        requests: AtomicUsize::new(0),
    };
    let scope = CallScope::local("device-real", "session-real", "project-real");
    let arguments = Map::<String, Value>::new();
    let result = tokio::time::timeout(
        Duration::from_secs(70),
        host.call_capability(
            "cua-driver_get_screen_size",
            arguments,
            &scope,
            &prompt,
            &CancelHandle::new(),
        ),
    )
    .await
    .expect("real call completed in time")
    .expect("real get_screen_size call (allow once)");
    assert_eq!(prompt.requests.load(Ordering::SeqCst), 1);
    println!(
        "real CuaHost call ok: is_error={} text={:?}",
        result.is_error,
        result.text.chars().take(300).collect::<String>()
    );
    assert!(
        !result.is_error,
        "get_screen_size returned a tool error: {}",
        result.text
    );

    // 4. Stop and verify no new cua-driver / cua-driver-uia process remains.
    host.stop().await;
    for _ in 0..100 {
        if !host.driver_running().await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !host.driver_running().await,
        "driver session must be stopped"
    );
    let leftover = wait_for_no_new_driver_processes(&before);
    assert!(
        leftover.is_empty(),
        "cua-driver processes survived stop: {leftover:?}"
    );
}
