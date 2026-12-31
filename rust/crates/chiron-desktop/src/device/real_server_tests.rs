//! End-to-end tests against a real in-process `chiron-server` (real SQLite, ticket issuance,
//! Ed25519 binding, WebSocket hub, operation relays, and device revocation).

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use chiron_client::TokenPersistence as _;
use chiron_server::device_contract::arguments_sha256;
use chiron_server::{
    DeviceBridgeOptions, Server, ServerConfig, ServerOptions, init_admin_with_password,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::super::cua::FakeCuaExecutor;
use super::super::test_support::wait_until;
use super::super::{
    BridgePhase, CuaExecutor, DeviceBridgeConfig, DeviceBridgeHandle, RealCuaExecutor, TokenSource,
};
use super::fast_tuning;
use crate::token_store::DpapiTokenPersistence;

const ADMIN_EMAIL: &str = "admin@example.test";
const ADMIN_PASSWORD: &str = "Chiron-Device-Client-Test-1!";

struct RealTestServer {
    _dir: tempfile::TempDir,
    base_url: String,
    client: reqwest::Client,
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<Result<(), chiron_server::ServerError>>>,
}

impl RealTestServer {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("server-data");
        let raw = json!({
            "schema_version": 1,
            "network": { "bind": "127.0.0.1:0" },
            "storage": { "data_dir": data_dir },
        })
        .to_string();
        let config = ServerConfig::from_json(&raw).expect("server config");
        init_admin_with_password(&config, ADMIN_EMAIL, "", "Test Admin", ADMIN_PASSWORD)
            .expect("create administrator");
        let server = Server::bind_with_options(
            config,
            ServerOptions {
                device_bridge: DeviceBridgeOptions::default(),
            },
        )
        .await
        .expect("bind real server");
        let base_url = format!("http://{}", server.local_addr());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            server
                .serve(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");
        let mut ready = false;
        for _ in 0..100 {
            if let Ok(response) = client.get(format!("{base_url}/healthz")).send().await
                && response.status().is_success()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ready, "real server did not become ready");
        Self {
            _dir: dir,
            base_url,
            client,
            shutdown: Some(shutdown_tx),
            task: Some(task),
        }
    }

    async fn login(&self, email: &str, password: &str) -> String {
        let response = self
            .client
            .post(format!("{}/v1/auth/session", self.base_url))
            .json(&json!({ "email": email, "password": password }))
            .send()
            .await
            .expect("login request");
        assert_eq!(response.status(), StatusCode::OK, "login must succeed");
        let body: Value = response.json().await.expect("login json");
        body["data"]["token"]
            .as_str()
            .expect("login token")
            .to_owned()
    }

    async fn post_json(&self, token: &str, url: String, body: &Value) -> (StatusCode, Value) {
        let response = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .expect("device operation request");
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(mut task) = self.task.take() {
            match tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                Ok(joined) => joined.expect("server task join").expect("server serve"),
                Err(_) => {
                    task.abort();
                    panic!("real server did not stop within the grace period");
                }
            }
        }
    }
}

fn test_arguments_sha256(arguments: &Value) -> String {
    arguments_sha256(arguments)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_server_fs_cua_and_revocation_end_to_end() {
    let server = RealTestServer::start().await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let base = server.base_url.clone();

    let dir = tempfile::tempdir().expect("desktop tempdir");
    let data_dir = dir.path().join("desktop-data");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(workspace.join("sub")).expect("workspace subdir");
    fs::write(workspace.join("hello.txt"), b"hello real server").expect("write file");
    fs::write(workspace.join("sub").join("nested.txt"), b"nested").expect("write nested");
    let persistence = DpapiTokenPersistence::new(&data_dir, &base);
    persistence.save(&token).expect("persist session token");
    let cua = Arc::new(FakeCuaExecutor::new());
    let config = DeviceBridgeConfig {
        api_url: base.clone(),
        allow_insecure: true,
        data_dir: data_dir.clone(),
        workspace_root: Some(workspace),
        config_path: None,
        cua_install_root: dir.path().to_path_buf(),
        cua: cua.clone(),
        token_source: TokenSource::Dpapi {
            data_dir: data_dir.clone(),
            api_url: base.clone(),
        },
        tuning: fast_tuning(),
        allow_fs: true,
        advertise_cua: true,
    };
    let mut handle = DeviceBridgeHandle::spawn(config).expect("spawn bridge");
    assert!(
        wait_until(
            Duration::from_secs(5),
            || matches!(handle.status().phase, BridgePhase::Online { .. }),
            "bridge online against the real server"
        ),
        "bridge did not come online: {:?}",
        handle.status()
    );
    let device_id = handle.status().device_id.clone().expect("device id");
    assert_eq!(device_id.len(), 36);
    assert_eq!(
        handle.status().capabilities,
        ["fs.list", "fs.read", "cua.list", "cua.call"]
    );

    // Real relay: fs.list -> device workspace -> validated result.
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/fs/list"),
            &json!({ "root_id": "workspace", "path": ".", "limit": 50 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "fs.list failed: {body}");
    assert_eq!(body["success"], true);
    let entries = body["data"]["result"]["entries"]
        .as_array()
        .expect("entries");
    let names: Vec<&str> = entries
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert_eq!(names, ["hello.txt", "sub"]);
    assert!(!body.to_string().contains("desktop-data"));

    // Real relay: fs.read -> base64 of the local file.
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/fs/read"),
            &json!({ "root_id": "workspace", "path": "hello.txt", "max_bytes": 64 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "fs.read failed: {body}");
    assert_eq!(body["data"]["result"]["size"], 17);
    let decoded = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        body["data"]["result"]["data"].as_str().expect("base64"),
    )
    .expect("decode");
    assert_eq!(decoded, b"hello real server");

    // A foreign root id reaches the device and is rejected there; the server maps 403.
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/fs/list"),
            &json!({ "root_id": "not-workspace", "path": ".", "limit": 50 }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "fs.outside_root");

    // Real relay: cua.list.
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/cua/list"),
            &json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "cua.list failed: {body}");
    assert_eq!(
        body["data"]["result"]["tools"][0]["name"],
        "cua-driver_fake_tool"
    );

    // Real relay: cua.call with the server's once approval marker AND the fake local consent.
    cua.allow_next_call();
    let arguments = json!({ "text": "real-server", "nested": { "b": 2, "a": 1 } });
    let hash = test_arguments_sha256(&arguments);
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/cua/call"),
            &json!({
                "tool": "cua-driver_fake_tool",
                "arguments": arguments,
                "approval": {
                    "scope": "once",
                    "tool": "cua-driver_fake_tool",
                    "arguments_sha256": hash,
                },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "cua.call failed: {body}");
    assert_eq!(body["data"]["result"]["capability"], "cua-driver_fake_tool");
    let calls = cua.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].audience, base);
    assert_eq!(calls[0].arguments_sha256, hash);
    assert!(
        calls[0].project_id.is_none(),
        "the ticket is device-wide, so the server must not invent a project binding"
    );

    // Valid server approval, local fake consent denies the second call: no execution.
    let denied_arguments = json!({ "text": "denied" });
    let denied_hash = test_arguments_sha256(&denied_arguments);
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/cua/call"),
            &json!({
                "tool": "cua-driver_fake_tool",
                "arguments": denied_arguments,
                "approval": {
                    "scope": "once",
                    "tool": "cua-driver_fake_tool",
                    "arguments_sha256": denied_hash,
                },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "cua.consent_denied");
    assert_eq!(cua.calls().len(), 1, "denied call must not execute");

    // Without a server approval marker the operation never reaches the device.
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/cua/call"),
            &json!({
                "tool": "cua-driver_fake_tool",
                "arguments": denied_arguments,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "cua.approval_required");
    assert_eq!(cua.calls().len(), 1);

    // Revoke the device through the real management endpoint: the live WebSocket closes with
    // 4403 and the client stops reconnecting.
    let response = server
        .client
        .delete(format!("{base}/v1/devices/{device_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("revoke request");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(wait_until(
        Duration::from_secs(5),
        || handle.status().phase == BridgePhase::Revoked,
        "bridge observes device revocation"
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        handle.status().phase,
        BridgePhase::Revoked,
        "a revoked device must not reconnect"
    );
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id}/fs/list"),
            &json!({ "root_id": "workspace", "path": ".", "limit": 50 }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "device_revoked");
    assert!(handle.shutdown(Duration::from_secs(3)));

    // A second desktop install (new device identity) with the real CUA host but no bundled
    // driver manifest: registration and fs work, while cua.list fails closed with cua.unavailable.
    let dir2 = tempfile::tempdir().expect("desktop tempdir 2");
    let data_dir2 = dir2.path().join("desktop-data");
    let workspace2 = dir2.path().join("workspace");
    fs::create_dir_all(&workspace2).expect("workspace 2");
    fs::write(workspace2.join("second.txt"), b"second device").expect("write second");
    DpapiTokenPersistence::new(&data_dir2, &base)
        .save(&token)
        .expect("persist session token 2");
    let real = Arc::new(RealCuaExecutor::new(dir2.path().to_path_buf()));
    assert!(
        !real.available(),
        "no embedded cua-driver manifest in tests"
    );
    let config2 = DeviceBridgeConfig {
        api_url: base.clone(),
        allow_insecure: true,
        data_dir: data_dir2.clone(),
        workspace_root: Some(workspace2),
        config_path: None,
        cua_install_root: dir2.path().to_path_buf(),
        cua: real,
        token_source: TokenSource::Dpapi {
            data_dir: data_dir2.clone(),
            api_url: base.clone(),
        },
        tuning: fast_tuning(),
        allow_fs: true,
        advertise_cua: false,
    };
    let mut handle2 = DeviceBridgeHandle::spawn(config2).expect("spawn real-CUA bridge");
    assert!(
        wait_until(
            Duration::from_secs(5),
            || matches!(handle2.status().phase, BridgePhase::Online { .. }),
            "second bridge online against the real server"
        ),
        "second bridge did not come online: {:?}",
        handle2.status()
    );
    let device_id2 = handle2.status().device_id.clone().expect("device id 2");
    assert_ne!(device_id2, device_id, "each install has its own identity");
    assert_eq!(handle2.status().capabilities, ["fs.list", "fs.read"]);
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id2}/cua/list"),
            &json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "cua.unavailable");
    let (status, body) = server
        .post_json(
            &token,
            format!("{base}/v1/devices/{device_id2}/fs/list"),
            &json!({ "root_id": "workspace", "path": ".", "limit": 50 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["result"]["entries"][0]["name"], "second.txt");
    assert!(handle2.shutdown(Duration::from_secs(3)));
    server.stop().await;
}
