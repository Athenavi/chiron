//! Real-HTTP integration tests for the standalone server first slice.
//!
//! These tests start the actual `chiron-server` listener on an ephemeral loopback port with a
//! real SQLite database, log in with the real account store, and exercise the shared gateway
//! client as well as the new server-only endpoints. They do not touch the desktop, browser,
//! CUA, or the legacy Go/Python stacks.

use std::time::Duration;

use chiron_client::{ChironClient, ClientConfig, CreateSessionRequest, HttpChironClient};
use chiron_contract::ContractBundle;
use chiron_gateway::settings::{SETTINGS_DB_PREFIX, SETTINGS_SCHEMA_VERSION};
use chiron_server::{Server, ServerConfig, ServerError, init_admin_with_password};
use chiron_store::SqliteStore;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const ADMIN_EMAIL: &str = "admin@example.test";
const ADMIN_PASSWORD: &str = "Chiron-Server-Test-1!";

struct TestServer {
    _dir: TempDir,
    base_url: String,
    client: Client,
    shutdown: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<Result<(), ServerError>>>,
}

impl TestServer {
    async fn start(persisted_local_bootstrap: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let raw = serde_json::json!({
            "schema_version": 1,
            "network": { "bind": "127.0.0.1:0" },
            "storage": { "data_dir": data_dir }
        })
        .to_string();
        let config = ServerConfig::from_json(&raw).expect("server config");
        init_admin_with_password(&config, ADMIN_EMAIL, "", "Test Admin", ADMIN_PASSWORD)
            .expect("create initial administrator");

        if persisted_local_bootstrap {
            let store = SqliteStore::open(data_dir.join("chiron.db")).expect("open store");
            store.migrate().expect("migrate store");
            store
                .set_setting(
                    &format!("{SETTINGS_DB_PREFIX}local_bootstrap"),
                    json!({
                        "schemaVersion": SETTINGS_SCHEMA_VERSION,
                        "revision": 41,
                        "value": true,
                    }),
                )
                .expect("seed local_bootstrap=true");
        }

        let server = Server::bind(config).await.expect("bind server");
        let base_url = format!("http://{}", server.local_addr());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            server
                .serve(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("http client");

        // The listener is bound before the task starts accepting. Poll the real endpoint so the
        // tests never rely on an arbitrary sleep.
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
        assert!(ready, "server did not become ready");

        Self {
            _dir: dir,
            base_url,
            client,
            shutdown: Some(shutdown_tx),
            handle: Some(handle),
        }
    }

    async fn login_token(&self) -> String {
        let response = self
            .client
            .post(format!("{}/v1/auth/session", self.base_url))
            .json(&json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD }))
            .send()
            .await
            .expect("login request");
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.expect("login json");
        assert_eq!(body["success"], true);
        body["data"]["token"]
            .as_str()
            .expect("login token")
            .to_owned()
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(mut handle) = self.handle.take() {
            match tokio::time::timeout(Duration::from_secs(5), &mut handle).await {
                Ok(joined) => {
                    joined.expect("server task join").expect("server serve");
                }
                Err(_) => {
                    handle.abort();
                    panic!("server did not stop within the grace period");
                }
            }
        }
    }
}

#[tokio::test]
async fn health_meta_and_contract_are_live_and_truthful_without_an_agent() {
    let server = TestServer::start(false).await;

    let health = server
        .client
        .get(format!("{}/healthz", server.base_url))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), StatusCode::OK);
    let health_body: Value = health.json().await.expect("health json");
    assert_eq!(health_body["status"], "ok");

    let response = server
        .client
        .get(format!("{}/v1/meta", server.base_url))
        .send()
        .await
        .expect("meta request");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("meta json");
    assert_eq!(body["success"], true);
    let data = &body["data"];
    assert_eq!(data["server_name"], "chiron-server");
    assert_eq!(data["server_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(data["protocol_version"], 1);
    assert_eq!(
        data["contract_version"],
        ContractBundle::load()
            .expect("embedded contracts")
            .sse_families
            .version
    );
    assert_eq!(data["auth"]["required"], true);
    assert_eq!(data["auth"]["local_owner_bootstrap"], false);
    assert_eq!(data["bootstrap"]["local_owner_bootstrap"], false);
    assert_eq!(
        data["bootstrap"]["administrator_initialization"],
        "operator_cli"
    );

    let features = &data["features"];
    for expected_true in [
        "auth_password",
        "sessions",
        "messages",
        "events_sse",
        "client_config",
        "device_bridge_v2",
        "device_management",
    ] {
        assert_eq!(features[expected_true], true, "{expected_true}");
    }
    for expected_false in [
        "turns",
        "approvals",
        "tools",
        "workspace_api",
        "cua_remote",
        "postgres",
        "multi_tenant",
        "team",
        "web_ui",
        "api_key_login",
        "local_owner_bootstrap",
    ] {
        assert_eq!(features[expected_false], false, "{expected_false}");
    }

    server.stop().await;
}

#[tokio::test]
async fn password_login_sessions_and_messages_work_with_the_shared_client() {
    let server = TestServer::start(false).await;
    let config = ClientConfig::new(&server.base_url).expect("client config");
    let client = HttpChironClient::new(config).expect("shared HTTP client");

    let user = client
        .login(ADMIN_EMAIL, ADMIN_PASSWORD)
        .await
        .expect("login");
    assert_eq!(user.email, ADMIN_EMAIL);
    assert_eq!(user.role, "admin");

    let session = client
        .create_session(&CreateSessionRequest::new("first-slice"))
        .await
        .expect("create session");
    assert_eq!(session.title, "first-slice");

    let listed = client.list_sessions(20, 0).await.expect("list sessions");
    assert!(listed.sessions.iter().any(|item| item.id == session.id));

    let loaded = client.get_session(&session.id).await.expect("get session");
    assert_eq!(loaded.id, session.id);

    let messages = client
        .list_messages(&session.id)
        .await
        .expect("list messages");
    assert!(
        messages.messages.is_empty(),
        "a new session has no messages"
    );

    client
        .delete_session(&session.id)
        .await
        .expect("delete session");

    server.stop().await;
}

#[tokio::test]
async fn client_config_requires_a_real_bearer_and_never_claims_unimplemented_features() {
    let server = TestServer::start(false).await;

    let anonymous = server
        .client
        .get(format!("{}/v1/client/config", server.base_url))
        .send()
        .await
        .expect("anonymous client config");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let anonymous_body: Value = anonymous.json().await.expect("error json");
    assert_eq!(anonymous_body["success"], false);
    assert_eq!(anonymous_body["code"], "unauthorized");

    let token = server.login_token().await;
    let response = server
        .client
        .get(format!("{}/v1/client/config", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("client config");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("client config json");
    assert_eq!(body["success"], true);
    let data = &body["data"];
    assert_eq!(data["policy_version"], 1);
    let revision = data["revision"].as_str().expect("revision");
    assert_eq!(revision.len(), 64);
    assert!(
        revision
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    );

    assert_eq!(data["auth"]["required"], true);
    assert_eq!(data["auth"]["scheme"], "bearer");
    assert_eq!(data["auth"]["header"], "Authorization");
    assert_eq!(data["auth"]["login_methods"], json!(["password"]));
    assert_eq!(data["auth"]["local_owner_bootstrap"], false);

    assert_eq!(data["features"]["turns"], false);
    assert_eq!(data["features"]["device_bridge_v2"], true);
    assert_eq!(data["features"]["device_management"], true);
    assert_eq!(data["features"]["cua_remote"], false);
    assert_eq!(data["features"]["postgres"], false);
    assert_eq!(data["features"]["team"], false);
    assert_eq!(data["features"]["multi_tenant"], false);

    assert_eq!(data["cua"]["enabled"], false);
    assert_eq!(data["cua"]["allowed_tools"], json!([]));
    assert_eq!(data["cua"]["allowed_scopes"], json!([]));
    assert_eq!(data["device_bridge"]["enabled"], true);
    assert_eq!(data["device_bridge"]["writes_enabled"], false);
    assert_eq!(data["device_bridge"]["protocol_version"], 2);

    assert_eq!(data["transport"]["tls_termination"], "reverse_proxy");
    assert_eq!(data["transport"]["public_url"], Value::Null);
    assert_eq!(data["web_client"]["served"], false);
    assert_eq!(data["web_client"]["csp"], Value::Null);
    assert_eq!(data["compat"]["min_client_version"], Value::Null);
    assert_eq!(data["compat"]["required_client_capabilities"], json!([]));
    assert_eq!(data["limits"]["message_content_max_bytes"], 49_152);
    assert_eq!(data["limits"]["max_body_bytes"], 65_536);

    let bad_token = server
        .client
        .get(format!("{}/v1/client/config", server.base_url))
        .bearer_auth("not-a-real-token")
        .send()
        .await
        .expect("bad token client config");
    assert_eq!(bad_token.status(), StatusCode::UNAUTHORIZED);

    // The guard must not alter normal gateway semantics for half-credential requests.
    let half = server
        .client
        .post(format!("{}/v1/auth/session", server.base_url))
        .json(&json!({ "email": ADMIN_EMAIL }))
        .send()
        .await
        .expect("half credential login");
    assert_eq!(half.status(), StatusCode::BAD_REQUEST);

    server.stop().await;
}

#[tokio::test]
async fn local_owner_bootstrap_is_unreachable_even_with_a_persisted_override() {
    let server = TestServer::start(true).await;

    // Empty and credential-less bodies must fail before reaching the gateway bootstrap branch.
    for request in [
        server
            .client
            .post(format!("{}/v1/auth/session", server.base_url)),
        server
            .client
            .post(format!("{}/v1/auth/session", server.base_url))
            .json(&json!({})),
        server
            .client
            .post(format!("{}/v1/auth/session", server.base_url))
            .json(&json!({ "email": " ", "password": null })),
    ] {
        let response = request.send().await.expect("credential-less login");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body: Value = response.json().await.expect("login error json");
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "unauthorized");
        assert!(body.get("data").is_none());
    }

    // Password login still works.
    let token = server.login_token().await;
    assert!(!token.is_empty());

    // Startup repaired the seeded setting and the admin view must agree.
    let settings = server
        .client
        .get(format!("{}/v1/admin/settings", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("admin settings");
    assert_eq!(settings.status(), StatusCode::OK);
    let settings_body: Value = settings.json().await.expect("settings json");
    let local_bootstrap = settings_body["data"]["settings"]
        .as_array()
        .expect("settings array")
        .iter()
        .find(|setting| setting["key"] == "local_bootstrap")
        .expect("local_bootstrap setting");
    assert_eq!(local_bootstrap["effective"], false);

    // A running server must refuse attempts to re-enable it.
    let enable = server
        .client
        .put(format!(
            "{}/v1/admin/settings/local_bootstrap",
            server.base_url
        ))
        .bearer_auth(&token)
        .json(&json!({ "value": true, "expectedRevision": 42 }))
        .send()
        .await
        .expect("enable local bootstrap");
    assert_eq!(enable.status(), StatusCode::FORBIDDEN);
    let enable_body: Value = enable.json().await.expect("forbidden json");
    assert_eq!(enable_body["code"], "forbidden");

    server.stop().await;
}

#[tokio::test]
async fn device_bridge_routes_are_live_and_reject_invalid_requests() {
    let server = TestServer::start(false).await;
    let token = server.login_token().await;

    let anonymous = server
        .client
        .post(format!("{}/v1/device-fs/ticket", server.base_url))
        .json(&json!({ "bridge_version": 2 }))
        .send()
        .await
        .expect("anonymous ticket");
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let ticket = server
        .client
        .post(format!("{}/v1/device-fs/ticket", server.base_url))
        .bearer_auth(&token)
        .json(&json!({ "bridge_version": 2, "probe": true }))
        .send()
        .await
        .expect("invalid ticket request");
    assert_eq!(ticket.status(), StatusCode::BAD_REQUEST);
    let ticket_body: Value = ticket.json().await.expect("ticket error json");
    assert_eq!(ticket_body["code"], "bad_request");
    assert!(ticket_body.get("ticket").is_none());
    assert!(ticket_body.get("data").is_none());

    let devices = server
        .client
        .get(format!("{}/v1/devices", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("devices list");
    assert_eq!(devices.status(), StatusCode::OK);
    let devices_body: Value = devices.json().await.expect("devices json");
    assert_eq!(devices_body["success"], true);
    assert_eq!(devices_body["data"]["devices"], json!([]));

    let delete = server
        .client
        .delete(format!("{}/v1/devices/device-1", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("device delete missing");
    assert_eq!(delete.status(), StatusCode::NOT_FOUND);

    // A session token is not a device ticket: the upgrade is rejected with 401 and never 101.
    let ws = server
        .client
        .get(format!("{}/ws/device-fs", server.base_url))
        .bearer_auth(&token)
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-protocol", "chiron-device.v2")
        .send()
        .await
        .expect("websocket handshake");
    assert_eq!(ws.status(), StatusCode::UNAUTHORIZED);
    let ws_body: Value = ws.json().await.expect("websocket error json");
    assert_eq!(ws_body["code"], "device_ticket_invalid");

    server.stop().await;
}

#[test]
fn init_admin_enforces_policy_uniqueness_and_never_creates_a_passwordless_owner() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("admin-data");
    let raw = serde_json::json!({
        "schema_version": 1,
        "storage": { "data_dir": data_dir }
    })
    .to_string();
    let config = ServerConfig::from_json(&raw).expect("config");

    let weak = init_admin_with_password(&config, ADMIN_EMAIL, "", "", "weak");
    assert!(matches!(weak, Err(ServerError::AdminPassword(_))));

    let created = init_admin_with_password(&config, ADMIN_EMAIL, "", "Admin", ADMIN_PASSWORD)
        .expect("initial admin");
    assert_eq!(created.email, ADMIN_EMAIL);
    assert_eq!(created.role, "admin");
    assert!(created.database_path.ends_with("chiron.db"));

    let duplicate = init_admin_with_password(&config, ADMIN_EMAIL, "", "Admin", ADMIN_PASSWORD);
    assert!(matches!(duplicate, Err(ServerError::AdminExists(_))));

    let store = SqliteStore::open(&created.database_path).expect("open store");
    let audit = store
        .list_audit_events(1, 10, 0, Some("server.admin.bootstrap"))
        .expect("audit page");
    assert_eq!(audit.total, 1, "initial admin creation must be audited");
}
