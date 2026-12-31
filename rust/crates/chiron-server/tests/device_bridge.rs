//! Real HTTP/WebSocket integration tests for the device-bridge v2 lifecycle.
//!
//! These tests start the actual `chiron-server` listener with a real SQLite database and use
//! real Ed25519 keys, real ticket issuance, and real WebSocket upgrades. They do not start
//! cua-driver, a browser, or any desktop/CUA component.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chiron_gateway::auth::NewUser;
use chiron_gateway::{AuthStore, SqliteAuthStore};
use chiron_server::device_contract::{
    DEVICE_BRIDGE_PROTOCOL_VERSION, DEVICE_CUA_ARGUMENTS_MAX_BYTES, DEVICE_FS_LIST_DEFAULT_LIMIT,
    DEVICE_MAX_MESSAGE_BYTES, DEVICE_OP_BODY_MAX_BYTES, DEVICE_PROOF_VERSION,
    DEVICE_WS_CLOSE_DEVICE_REVOKED, DEVICE_WS_CLOSE_PROTOCOL_ERROR, DEVICE_WS_CLOSE_READY_TIMEOUT,
    DEVICE_WS_CLOSE_REPLACED, DEVICE_WS_CLOSE_TOKEN_REVOKED, DeviceCancelFrame, DeviceProofV2,
    DeviceRequestFrame, DeviceTicketRequestV2, arguments_sha256, canonical_proof_text,
    device_key_id, ed25519_spki_from_raw, encode_base64,
};
use chiron_server::{
    DeviceBridgeOptions, Server, ServerConfig, ServerError, ServerOptions, init_admin_with_password,
};
use chiron_store::SqliteStore;
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, StatusCode};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response as WsResponse;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const ADMIN_EMAIL: &str = "admin@example.test";
const ADMIN_PASSWORD: &str = "Chiron-Server-Test-1!";
const SECOND_EMAIL: &str = "second@example.test";
const SECOND_PASSWORD: &str = "Chiron-Second-Test-1!";
const SUBPROTOCOL: &str = "chiron-device.v2";

type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TestServer {
    dir: TempDir,
    base_url: String,
    client: Client,
    shutdown: Option<oneshot::Sender<()>>,
    handle: Option<JoinHandle<Result<(), ServerError>>>,
}

impl TestServer {
    async fn start(options: DeviceBridgeOptions) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let raw = json!({
            "schema_version": 1,
            "network": { "bind": "127.0.0.1:0" },
            "storage": { "data_dir": data_dir }
        })
        .to_string();
        let config = ServerConfig::from_json(&raw).expect("server config");
        init_admin_with_password(&config, ADMIN_EMAIL, "", "Test Admin", ADMIN_PASSWORD)
            .expect("create initial administrator");

        // A second real account in the same tenant, for cross-user scoping tests.
        {
            let store = Arc::new(
                SqliteStore::open(data_dir.join("chiron.db")).expect("open store for second user"),
            );
            let auth = SqliteAuthStore::new(store);
            auth.create_user(NewUser::with_password(SECOND_EMAIL, SECOND_PASSWORD))
                .expect("create second user");
        }

        let server = Server::bind_with_options(
            config,
            ServerOptions {
                device_bridge: options,
            },
        )
        .await
        .expect("bind server");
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
            dir,
            base_url,
            client,
            shutdown: Some(shutdown_tx),
            handle: Some(handle),
        }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.path().join("data").join("chiron.db")
    }

    async fn post_device_op(
        &self,
        token: Option<&str>,
        device_id: &str,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let mut request = self
            .client
            .post(format!("{}/v1/devices/{device_id}/{path}", self.base_url))
            .json(body);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.expect("device operation request");
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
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

struct DeviceKey {
    pair: Ed25519KeyPair,
    public_key: String,
    key_id: String,
}

impl DeviceKey {
    fn generate() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate Ed25519 keypair");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
        let raw: [u8; 32] = pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("raw public key is 32 bytes");
        let spki = ed25519_spki_from_raw(&raw);
        Self {
            pair,
            public_key: encode_base64(&spki),
            key_id: device_key_id(&spki).expect("key id"),
        }
    }
}

fn now_unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("millisecond timestamp fits i64")
}

fn fresh_nonce() -> String {
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("nonce-{counter:032x}")
}

fn ticket_request_at(
    key: &DeviceKey,
    device_id: &str,
    project_id: Option<&str>,
    audience: &str,
    issued_at: i64,
    nonce: &str,
) -> DeviceTicketRequestV2 {
    let text = canonical_proof_text(device_id, audience, issued_at, nonce);
    let signature = key.pair.sign(text.as_bytes());
    DeviceTicketRequestV2 {
        bridge_version: DEVICE_BRIDGE_PROTOCOL_VERSION,
        device_id: device_id.to_owned(),
        project_id: project_id.map(str::to_owned),
        proof: DeviceProofV2 {
            version: DEVICE_PROOF_VERSION,
            device_id: device_id.to_owned(),
            audience: audience.to_owned(),
            issued_at,
            nonce: nonce.to_owned(),
            signature: encode_base64(signature.as_ref()),
            public_key: key.public_key.clone(),
            key_id: key.key_id.clone(),
        },
    }
}

fn fresh_ticket_request(
    key: &DeviceKey,
    device_id: &str,
    project_id: Option<&str>,
    audience: &str,
) -> DeviceTicketRequestV2 {
    ticket_request_at(
        key,
        device_id,
        project_id,
        audience,
        now_unix_ms(),
        &fresh_nonce(),
    )
}

fn ready_frame(device_id: &str, project_id: Option<&str>) -> Value {
    json!({
        "v": DEVICE_BRIDGE_PROTOCOL_VERSION,
        "type": "ready",
        "protocol": DEVICE_BRIDGE_PROTOCOL_VERSION,
        "device_id": device_id,
        "project_id": project_id,
        "client_version": "V2.270101.1",
        "capabilities": ["fs.list", "fs.read", "cua.list", "cua.call"]
    })
}

async fn request_ticket(
    server: &TestServer,
    token: &str,
    request: &DeviceTicketRequestV2,
) -> (StatusCode, Value) {
    let response = server
        .client
        .post(format!("{}/v1/device-fs/ticket", server.base_url))
        .bearer_auth(token)
        .json(request)
        .send()
        .await
        .expect("ticket request");
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn issue_fresh_ticket(
    server: &TestServer,
    token: &str,
    key: &DeviceKey,
    device_id: &str,
    project_id: Option<&str>,
) -> String {
    let request = fresh_ticket_request(key, device_id, project_id, &server.base_url);
    let (status, body) = request_ticket(server, token, &request).await;
    assert_eq!(status, StatusCode::OK, "ticket issuance failed: {body}");
    body["data"]["ticket"]
        .as_str()
        .expect("ticket string")
        .to_owned()
}

async fn handshake_request(
    server: &TestServer,
    bearer: Option<&str>,
    subprotocol: Option<&str>,
    query: &str,
) -> reqwest::Response {
    let mut request = server
        .client
        .get(format!("{}/ws/device-fs{query}", server.base_url))
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    if let Some(subprotocol) = subprotocol {
        request = request.header("sec-websocket-protocol", subprotocol);
    }
    request.send().await.expect("handshake request")
}

async fn connect_ws(server: &TestServer, ticket: &str) -> (WsClient, WsResponse) {
    let ws_url = format!(
        "{}/ws/device-fs",
        server.base_url.replacen("http://", "ws://", 1)
    );
    let mut request = ws_url.as_str().into_client_request().expect("ws request");
    request.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {ticket}")).expect("auth header"),
    );
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_static(SUBPROTOCOL),
    );
    tokio_tungstenite::connect_async(request)
        .await
        .expect("websocket upgrade")
}

async fn send_json(ws: &mut WsClient, value: &Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .expect("send ws json");
}

async fn recv_json(ws: &mut WsClient, timeout: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                return Some(serde_json::from_str(&text).expect("json frame"));
            }
            Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => continue,
            _ => return None,
        }
    }
}

async fn recv_close(ws: &mut WsClient, timeout: Duration) -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                return Some((u16::from(frame.code), frame.reason.to_string()));
            }
            Ok(Some(Ok(Message::Close(None)))) | Ok(None) | Err(_) => return None,
            Ok(Some(Ok(Message::Ping(_))))
            | Ok(Some(Ok(Message::Pong(_))))
            | Ok(Some(Ok(Message::Text(_))))
            | Ok(Some(Ok(Message::Binary(_)))) => continue,
            Ok(Some(Err(_))) => return None,
            Ok(Some(Ok(Message::Frame(_)))) => continue,
        }
    }
}

async fn wait_online(server: &TestServer, token: &str, device_id: &str, expected: bool) {
    for _ in 0..150 {
        let response = server
            .client
            .get(format!("{}/v1/devices", server.base_url))
            .bearer_auth(token)
            .send()
            .await
            .expect("list devices");
        if response.status() == StatusCode::OK {
            let body: Value = response.json().await.expect("devices json");
            let online = body["data"]["devices"]
                .as_array()
                .and_then(|devices| {
                    devices
                        .iter()
                        .find(|device| device["device_id"] == device_id)
                })
                .is_some_and(|device| device["online"] == true);
            if online == expected {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("device {device_id} online did not become {expected}");
}

/// Issue a ticket, upgrade, consume `hello`, and send `ready`. Does not wait for the hub entry
/// (needed when replacing an existing connection: the old entry keeps the device "online").
async fn connect_ready(
    server: &TestServer,
    token: &str,
    key: &DeviceKey,
    device_id: &str,
    project_id: Option<&str>,
) -> WsClient {
    let ticket = issue_fresh_ticket(server, token, key, device_id, project_id).await;
    let (mut ws, _) = connect_ws(server, &ticket).await;
    let hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello frame");
    assert_eq!(hello["type"], "hello");
    assert_eq!(
        hello["capabilities"],
        json!(["fs.list", "fs.read", "cua.list", "cua.call"]),
        "hello advertises exactly the operations the server can dispatch"
    );
    send_json(&mut ws, &ready_frame(device_id, project_id)).await;
    ws
}

/// Issue a ticket, upgrade, consume `hello`, send `ready`, and wait until the hub shows the
/// device online.
async fn open_ready(
    server: &TestServer,
    token: &str,
    key: &DeviceKey,
    device_id: &str,
    project_id: Option<&str>,
) -> WsClient {
    let ws = connect_ready(server, token, key, device_id, project_id).await;
    wait_online(server, token, device_id, true).await;
    ws
}

/// The fake desktop device's view of a server-to-device frame.
#[derive(Debug)]
enum DeviceFrame {
    Request(DeviceRequestFrame),
    Cancel(DeviceCancelFrame),
    Closed,
}

/// Read the next JSON frame from the server, answering WebSocket Pings with Pongs. Returns
/// `None` when nothing arrived within `timeout`.
async fn next_device_frame(ws: &mut WsClient, timeout: Duration) -> Option<DeviceFrame> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let value: Value = serde_json::from_str(&text).expect("server frame json");
                return Some(match value["type"].as_str() {
                    Some("request") => {
                        DeviceFrame::Request(serde_json::from_value(value).expect("request frame"))
                    }
                    Some("cancel") => {
                        DeviceFrame::Cancel(serde_json::from_value(value).expect("cancel frame"))
                    }
                    other => panic!("unexpected server frame type {other:?}: {value}"),
                });
            }
            Ok(Some(Ok(Message::Ping(payload)))) => {
                ws.send(Message::Pong(payload))
                    .await
                    .expect("answer server ping");
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Close(frame)))) => {
                let _ = frame;
                return Some(DeviceFrame::Closed);
            }
            Ok(Some(Ok(Message::Binary(_)))) => panic!("unexpected binary frame from server"),
            Ok(Some(Ok(Message::Frame(_)))) => {}
            Ok(Some(Err(_))) | Ok(None) => return Some(DeviceFrame::Closed),
            Err(_) => return None,
        }
    }
}

/// Wait for the next `request` frame and fail loudly on anything else.
async fn expect_request(ws: &mut WsClient, timeout: Duration) -> DeviceRequestFrame {
    match next_device_frame(ws, timeout).await {
        Some(DeviceFrame::Request(request)) => request,
        other => panic!("expected a device request frame, got {other:?}"),
    }
}

async fn send_ok(ws: &mut WsClient, request: &DeviceRequestFrame, result: Value) {
    send_json(
        ws,
        &json!({
            "v": DEVICE_BRIDGE_PROTOCOL_VERSION,
            "type": "response",
            "id": request.id,
            "ok": true,
            "result": result,
        }),
    )
    .await;
}

async fn send_err(ws: &mut WsClient, request: &DeviceRequestFrame, code: &str, message: &str) {
    send_json(
        ws,
        &json!({
            "v": DEVICE_BRIDGE_PROTOCOL_VERSION,
            "type": "response",
            "id": request.id,
            "ok": false,
            "error": { "code": code, "message": message },
        }),
    )
    .await;
}

/// Start a device operation HTTP request in the background so the test can observe the
/// server-to-device frame while the HTTP call is still pending.
fn spawn_device_op(
    server: &TestServer,
    token: &str,
    device_id: &str,
    path: &str,
    body: Value,
) -> JoinHandle<(StatusCode, Value)> {
    let client = server.client.clone();
    let url = format!("{}/v1/devices/{device_id}/{path}", server.base_url);
    let token = token.to_owned();
    tokio::spawn(async move {
        let response = client
            .post(url)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .expect("device operation request");
        let status = response.status();
        let body = response.json().await.unwrap_or(Value::Null);
        (status, body)
    })
}

fn cua_call_body(tool: &str, arguments: &Value) -> Value {
    json!({
        "tool": tool,
        "arguments": arguments,
        "approval": {
            "scope": "once",
            "tool": tool,
            "arguments_sha256": arguments_sha256(arguments),
        }
    })
}

fn cua_call_body_with_project(tool: &str, arguments: &Value, project_id: &str) -> Value {
    let mut body = cua_call_body(tool, arguments);
    body["project_id"] = json!(project_id);
    body
}

#[tokio::test]
async fn proof_registers_device_and_ticket_bootstraps_truthful_websocket() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-primary";
    let project_id = Some("project-1");

    // Meta and client config are truthful: lifecycle + management + the server-side CUA proxy
    // are real; local CUA policy (cua.enabled) stays disabled.
    let meta: Value = server
        .client
        .get(format!("{}/v1/meta", server.base_url))
        .send()
        .await
        .expect("meta")
        .json()
        .await
        .expect("meta json");
    assert_eq!(meta["data"]["features"]["device_bridge_v2"], true);
    assert_eq!(meta["data"]["features"]["device_management"], true);
    assert_eq!(meta["data"]["features"]["cua_remote"], true);
    let client_config: Value = server
        .client
        .get(format!("{}/v1/client/config", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("client config")
        .json()
        .await
        .expect("client config json");
    assert_eq!(client_config["data"]["device_bridge"]["enabled"], true);
    assert_eq!(
        client_config["data"]["device_bridge"]["writes_enabled"],
        false
    );
    assert_eq!(
        client_config["data"]["device_bridge"]["protocol_version"],
        2
    );
    assert_eq!(client_config["data"]["cua"]["enabled"], false);
    let policy_revision = client_config["data"]["revision"]
        .as_str()
        .expect("revision")
        .to_owned();
    assert_eq!(policy_revision.len(), 64);

    // A fresh proof + ticket binds the Ed25519 public key (TOFU).
    let request = fresh_ticket_request(&key, device_id, project_id, &server.base_url);
    let (status, body) = request_ticket(&server, &token, &request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["protocol"], 2);
    assert!(
        body["data"]["expires_in"]
            .as_u64()
            .is_some_and(|ttl| ttl <= 60)
    );
    let first_ticket = body["data"]["ticket"].as_str().expect("ticket").to_owned();
    assert!(first_ticket.len() >= 32);

    // Device list: owned, visible, offline, and no public key / scope leakage.
    let devices: Value = server
        .client
        .get(format!("{}/v1/devices", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("devices")
        .json()
        .await
        .expect("devices json");
    let items = devices["data"]["devices"]
        .as_array()
        .expect("devices array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["device_id"], device_id);
    assert_eq!(items[0]["key_id"], key.key_id.as_str());
    assert_eq!(items[0]["online"], false);
    assert!(items[0].get("public_key").is_none());
    assert!(items[0].get("tenant_id").is_none());
    assert!(items[0].get("user_id").is_none());

    // Replaying the exact proof (same nonce) is rejected; the shape of the error is generic.
    let (status, body) = request_ticket(&server, &token, &request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");
    assert!(body.get("data").is_none());

    // A new proof from the same bound key continues to work.
    let same_key = fresh_ticket_request(&key, device_id, project_id, &server.base_url);
    let (status, _) = request_ticket(&server, &token, &same_key).await;
    assert_eq!(status, StatusCode::OK);

    // A different key for the same device_id is refused.
    let other_key = DeviceKey::generate();
    let mismatch = fresh_ticket_request(&other_key, device_id, project_id, &server.base_url);
    let (status, body) = request_ticket(&server, &token, &mismatch).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "device_key_mismatch");

    // Wrong audience, expired timestamp, and tampered signature all look the same externally.
    let wrong_audience =
        fresh_ticket_request(&key, device_id, project_id, "https://other.example.test");
    let (status, body) = request_ticket(&server, &token, &wrong_audience).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");

    let expired = ticket_request_at(
        &key,
        device_id,
        project_id,
        &server.base_url,
        now_unix_ms() - 301_000,
        &fresh_nonce(),
    );
    let (status, body) = request_ticket(&server, &token, &expired).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");

    let mut tampered = fresh_ticket_request(&key, device_id, project_id, &server.base_url);
    tampered.proof.signature = encode_base64(&[0u8; 64]);
    let (status, body) = request_ticket(&server, &token, &tampered).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");

    // The WebSocket handshake selects the v2 subprotocol, sends a truthful hello advertising
    // exactly the operations mounted in this build, and accepts a matching ready.
    let ticket = issue_fresh_ticket(&server, &token, &key, device_id, project_id).await;
    let (mut ws, response) = connect_ws(&server, &ticket).await;
    assert_eq!(
        response
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|value| value.to_str().ok()),
        Some(SUBPROTOCOL)
    );
    let hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello frame");
    assert_eq!(hello["v"], 2);
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["protocol"], 2);
    assert_eq!(hello["device_id"], device_id);
    assert_eq!(hello["project_id"], "project-1");
    assert_eq!(hello["heartbeat_ms"], 30_000);
    assert_eq!(hello["max_message_bytes"], DEVICE_MAX_MESSAGE_BYTES);
    assert_eq!(hello["policy_revision"], policy_revision.as_str());
    assert_eq!(
        hello["capabilities"],
        json!(["fs.list", "fs.read", "cua.list", "cua.call"]),
        "hello advertises exactly the implemented operation relays"
    );

    send_json(&mut ws, &ready_frame(device_id, project_id)).await;
    wait_online(&server, &token, device_id, true).await;
    let _ = ws.close(None).await;
    wait_online(&server, &token, device_id, false).await;

    server.stop().await;
}

#[tokio::test]
async fn ticket_is_single_use_expires_and_rejects_url_or_wrong_subprotocol() {
    let options = DeviceBridgeOptions {
        ticket_ttl: Duration::from_millis(1_000),
        ..DeviceBridgeOptions::default()
    };
    let server = TestServer::start(options).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-ticket";
    let ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;

    // Wrong or missing subprotocol is rejected before consuming the ticket.
    let response = handshake_request(&server, Some(&ticket), Some("wrong.v1"), "").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "bad_request");
    let response = handshake_request(&server, Some(&ticket), None, "").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Credentials in the URL are never accepted, and do not consume the header ticket.
    let response = handshake_request(
        &server,
        Some(&ticket),
        Some(SUBPROTOCOL),
        &format!("?ticket={ticket}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "bad_request");

    // The same ticket still works after those pre-consumption rejections.
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    assert_eq!(hello["type"], "hello");

    // A second handshake with the consumed ticket gets the generic invalid-ticket error.
    let response = handshake_request(&server, Some(&ticket), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_ticket_invalid");
    let _ = ws.close(None).await;

    // An expired ticket is also rejected with the same generic invalid-ticket error.
    let expiring = issue_fresh_ticket(&server, &token, &key, device_id, None).await;
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    let response = handshake_request(&server, Some(&expiring), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_ticket_invalid");

    // Missing/invalid bearer ticket values get the same generic error.
    let response = handshake_request(&server, None, Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "unauthorized");
    let response = handshake_request(&server, Some("not-a-ticket"), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_ticket_invalid");

    server.stop().await;
}

#[tokio::test]
async fn devices_proofs_and_ready_are_user_and_device_scoped() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let admin_token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let second_token = server.login(SECOND_EMAIL, SECOND_PASSWORD).await;
    let admin_key = DeviceKey::generate();
    let device_id = "device-shared-id";
    let _ = issue_fresh_ticket(&server, &admin_token, &admin_key, device_id, None).await;

    // The second user neither sees nor can revoke the administrator's device.
    let listed: Value = server
        .client
        .get(format!("{}/v1/devices", server.base_url))
        .bearer_auth(&second_token)
        .send()
        .await
        .expect("second list")
        .json()
        .await
        .expect("second list json");
    assert_eq!(listed["data"]["devices"], json!([]));
    let delete = server
        .client
        .delete(format!("{}/v1/devices/{device_id}", server.base_url))
        .bearer_auth(&second_token)
        .send()
        .await
        .expect("second delete");
    assert_eq!(delete.status(), StatusCode::NOT_FOUND);

    // The second user cannot bind the same device_id with their own key...
    let second_key = DeviceKey::generate();
    let second_attempt = fresh_ticket_request(&second_key, device_id, None, &server.base_url);
    let (status, body) = request_ticket(&server, &second_token, &second_attempt).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");

    // ...nor replay a fresh proof signed by the administrator's device under their own token.
    let captured = fresh_ticket_request(&admin_key, device_id, None, &server.base_url);
    let (status, body) = request_ticket(&server, &second_token, &captured).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "device_proof_invalid");

    // The admin's device is still intact and active.
    let listed: Value = server
        .client
        .get(format!("{}/v1/devices", server.base_url))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("admin list")
        .json()
        .await
        .expect("admin list json");
    let items = listed["data"]["devices"].as_array().expect("array");
    assert_eq!(items.len(), 1);
    assert!(items[0]["revoked_at"].is_null());

    // A session token is not a ticket, so cross-user bearer values cannot open a WebSocket.
    let response = handshake_request(&server, Some(&second_token), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_ticket_invalid");

    // The ready frame must echo the ticket's device_id (and project binding).
    let ticket = issue_fresh_ticket(
        &server,
        &admin_token,
        &admin_key,
        device_id,
        Some("project-a"),
    )
    .await;
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let _hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    send_json(&mut ws, &ready_frame("another-device", Some("project-a"))).await;
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("device mismatch must close the socket");
    assert_eq!(close.0, DEVICE_WS_CLOSE_DEVICE_REVOKED);

    let ticket = issue_fresh_ticket(
        &server,
        &admin_token,
        &admin_key,
        device_id,
        Some("project-a"),
    )
    .await;
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let _hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    send_json(&mut ws, &ready_frame(device_id, Some("project-b"))).await;
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("project mismatch must close the socket");
    assert_eq!(close.0, DEVICE_WS_CLOSE_DEVICE_REVOKED);

    server.stop().await;
}

#[tokio::test]
async fn heartbeat_read_timeout_and_single_connection_replacement() {
    let options = DeviceBridgeOptions {
        heartbeat_interval: Duration::from_millis(40),
        read_timeout: Duration::from_millis(250),
        ready_timeout: Duration::from_secs(2),
        ..DeviceBridgeOptions::default()
    };
    let server = TestServer::start(options).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-heartbeat";

    let mut first = open_ready(&server, &token, &key, device_id, None).await;

    // A second authenticated connection for the same device replaces the first.
    let mut second = open_ready(&server, &token, &key, device_id, None).await;
    let close = recv_close(&mut first, Duration::from_secs(2))
        .await
        .expect("replaced connection must be closed");
    assert_eq!(close.0, DEVICE_WS_CLOSE_REPLACED);
    assert_eq!(close.1, "connection replaced");

    // The replaced connection's cleanup must not remove the new connection from the hub.
    wait_online(&server, &token, device_id, true).await;

    // Polling the new connection answers Pings with Pongs, refreshing the read timeout.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(350);
    let mut pings = 0u32;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, second.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) | Ok(Some(Ok(Message::Pong(_)))) => pings += 1,
            Ok(Some(Ok(Message::Close(frame)))) => {
                panic!("connection closed while answering heartbeats: {frame:?}")
            }
            Ok(Some(Ok(Message::Text(_)))) => {}
            Err(_) => break,
            other => panic!("unexpected websocket item while answering heartbeats: {other:?}"),
        }
    }
    assert!(pings >= 1, "server must send heartbeats");

    // Once the client stops reading/answering, the server enforces the read timeout and drops
    // the connection from the hub. (An unpolled tokio-tungstenite client may observe a
    // transport reset instead of the Close frame because it starts replying to queued Pings
    // after the server has already closed; the server-side hub state is authoritative here.)
    tokio::time::sleep(Duration::from_millis(700)).await;
    wait_online(&server, &token, device_id, false).await;

    server.stop().await;
}

#[tokio::test]
async fn ready_timeout_and_protocol_errors_use_documented_close_codes() {
    let options = DeviceBridgeOptions {
        ready_timeout: Duration::from_millis(150),
        ..DeviceBridgeOptions::default()
    };
    let server = TestServer::start(options).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-ready";

    // Invalid JSON -> 4400.
    let ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let _hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    ws.send(Message::Text("not-json".into()))
        .await
        .expect("send invalid frame");
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("invalid ready must close");
    assert_eq!(close.0, DEVICE_WS_CLOSE_PROTOCOL_ERROR);

    // Wrong protocol version -> 4400.
    let ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let _hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    let mut wrong = ready_frame(device_id, None);
    wrong["protocol"] = json!(3);
    send_json(&mut ws, &wrong).await;
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("protocol mismatch must close");
    assert_eq!(close.0, DEVICE_WS_CLOSE_PROTOCOL_ERROR);

    // No ready in time -> 4408.
    let ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;
    let (mut ws, _) = connect_ws(&server, &ticket).await;
    let _hello = recv_json(&mut ws, Duration::from_secs(2))
        .await
        .expect("hello");
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("ready timeout must close");
    assert_eq!(close.0, DEVICE_WS_CLOSE_READY_TIMEOUT);

    server.stop().await;
}

#[tokio::test]
async fn device_and_token_revocation_close_connections_and_block_reconnect() {
    let options = DeviceBridgeOptions {
        heartbeat_interval: Duration::from_millis(40),
        read_timeout: Duration::from_secs(2),
        ready_timeout: Duration::from_secs(2),
        ..DeviceBridgeOptions::default()
    };
    let server = TestServer::start(options).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-revoke";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    // A ticket issued before revocation must also be rejected afterwards.
    let spare_ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;

    let response = server
        .client
        .delete(format!("{}/v1/devices/{device_id}", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("revoke device");
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.expect("revoke json");
    assert_eq!(body["data"]["revoked"], true);
    assert!(body["data"]["revoked_at"].is_number());

    // The live connection is disconnected promptly with the revoked close code.
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("revoked connection must close");
    assert_eq!(close.0, DEVICE_WS_CLOSE_DEVICE_REVOKED);
    assert_eq!(close.1, "device revoked");

    // The device is visible as revoked/offline and can no longer be used.
    let listed: Value = server
        .client
        .get(format!("{}/v1/devices", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list revoked devices")
        .json()
        .await
        .expect("list revoked json");
    let item = &listed["data"]["devices"][0];
    assert_eq!(item["online"], false);
    assert!(item["revoked_at"].is_number());

    let response = handshake_request(&server, Some(&spare_ticket), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_revoked");

    let revoked_proof = fresh_ticket_request(&key, device_id, None, &server.base_url);
    let (status, body) = request_ticket(&server, &token, &revoked_proof).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "device_revoked");

    // A second device is used to observe session-token revocation on a live connection.
    let second_key = DeviceKey::generate();
    let second_device = "device-token";
    let mut second_ws = open_ready(&server, &token, &second_key, second_device, None).await;
    let spare_second_ticket =
        issue_fresh_ticket(&server, &token, &second_key, second_device, None).await;

    let logout = server
        .client
        .delete(format!("{}/v1/auth/session", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("logout");
    assert_eq!(logout.status(), StatusCode::NO_CONTENT);

    let close = recv_close(&mut second_ws, Duration::from_secs(2))
        .await
        .expect("token-revoked connection must close");
    assert_eq!(close.0, DEVICE_WS_CLOSE_TOKEN_REVOKED);
    assert_eq!(close.1, "session token revoked");

    // Tickets bound to the revoked session cannot be redeemed, and new tickets are refused.
    let response =
        handshake_request(&server, Some(&spare_second_ticket), Some(SUBPROTOCOL), "").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["code"], "device_ticket_invalid");

    let third_proof = fresh_ticket_request(&second_key, second_device, None, &server.base_url);
    let (status, body) = request_ticket(&server, &token, &third_proof).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthorized");

    server.stop().await;
}

#[tokio::test]
async fn fs_and_cua_relays_correlate_requests_and_audit_metadata_only() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-ops";
    let mut ws = open_ready(&server, &token, &key, device_id, Some("project-ops")).await;

    // fs.list: an omitted path defaults to "." and an omitted limit to the contract default.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "project_id": "project-ops", "root_id": "root-1" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.v, 2);
    assert_eq!(request.frame_type, "request");
    assert_eq!(request.op, "fs.list");
    assert_eq!(request.id.len(), 32);
    assert!(request.id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(request.deadline_ms > 0);
    assert_eq!(request.project_id.as_deref(), Some("project-ops"));
    assert_eq!(request.root_id.as_deref(), Some("root-1"));
    assert_eq!(request.params["path"], ".");
    assert_eq!(request.params["limit"], json!(DEVICE_FS_LIST_DEFAULT_LIMIT));
    send_ok(
        &mut ws,
        &request,
        json!({
            "path": ".",
            "entries": [
                { "name": "notes.txt", "kind": "file", "size": 12 },
                { "name": "docs", "kind": "dir" }
            ]
        }),
    )
    .await;
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["device_id"], device_id);
    assert_eq!(body["data"]["op"], "fs.list");
    assert_eq!(body["data"]["result"]["path"], ".");
    assert_eq!(body["data"]["result"]["entries"][0]["name"], "notes.txt");
    assert_eq!(body["data"]["result"]["entries"][1]["kind"], "dir");

    // fs.read: content only travels in the device response and is size/base64 checked.
    let secret_content = b"secret file content";
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/read",
        json!({
            "project_id": "project-ops",
            "root_id": "root-1",
            "path": "docs/notes.txt",
            "max_bytes": 64
        }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.op, "fs.read");
    assert_eq!(request.root_id.as_deref(), Some("root-1"));
    assert_eq!(request.params["path"], "docs/notes.txt");
    assert_eq!(request.params["max_bytes"], 64);
    send_ok(
        &mut ws,
        &request,
        json!({
            "encoding": "base64",
            "data": encode_base64(secret_content),
            "size": secret_content.len(),
        }),
    )
    .await;
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["result"]["encoding"], "base64");
    assert_eq!(
        body["data"]["result"]["data"],
        encode_base64(secret_content)
    );
    assert_eq!(body["data"]["result"]["size"], json!(secret_content.len()));

    // cua.list: tools are sanitized to name/description/inputSchema.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/list",
        json!({ "project_id": "project-ops" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.op, "cua.list");
    assert_eq!(request.project_id.as_deref(), Some("project-ops"));
    assert_eq!(request.root_id, None);
    assert_eq!(request.params, json!({}));
    send_ok(
        &mut ws,
        &request,
        json!({
            "tools": [
                {
                    "name": "click",
                    "description": "Click a control",
                    "inputSchema": { "type": "object" },
                    "server_only": "dropped"
                }
            ]
        }),
    )
    .await;
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["result"]["tools"][0]["name"], "click");
    assert_eq!(
        body["data"]["result"]["tools"][0]["inputSchema"]["type"],
        "object"
    );
    assert!(
        body["data"]["result"]["tools"][0]
            .get("server_only")
            .is_none()
    );

    // cua.call without an approval marker is refused before any frame is sent.
    let (status, body) = server
        .post_device_op(
            Some(&token),
            device_id,
            "cua/call",
            &json!({
                "project_id": "project-ops",
                "tool": "click",
                "arguments": { "x": 1, "y": 2 }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "cua.approval_required");
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(150))
            .await
            .is_none()
    );

    // A marker bound to different arguments is refused too (hash mismatch).
    let (status, body) = server
        .post_device_op(
            Some(&token),
            device_id,
            "cua/call",
            &json!({
                "project_id": "project-ops",
                "tool": "click",
                "arguments": { "x": 1 },
                "approval": {
                    "scope": "once",
                    "tool": "click",
                    "arguments_sha256": "0".repeat(64)
                }
            }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "cua.approval_required");
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(150))
            .await
            .is_none()
    );

    // A valid once-scope marker: argument key order does not matter for the hash, and the
    // device-bound frame carries the local-consent requirement for that exact tool/args hash.
    let arguments = json!({ "y": 2, "x": 1, "text": "hunter2-secret" });
    let hash = arguments_sha256(&arguments);
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        json!({
            "project_id": "project-ops",
            "tool": "click",
            "arguments": { "x": 1, "text": "hunter2-secret", "y": 2 },
            "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
        }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.op, "cua.call");
    assert_eq!(request.params["tool"], "click");
    assert_eq!(request.params["arguments"]["x"], 1);
    assert_eq!(request.params["consent"]["required"], true);
    assert_eq!(request.params["consent"]["scope"], "once");
    assert_eq!(request.params["consent"]["tool"], "click");
    assert_eq!(request.params["consent"]["arguments_sha256"], hash);
    assert_eq!(request.project_id.as_deref(), Some("project-ops"));
    assert_eq!(request.root_id, None);
    send_ok(
        &mut ws,
        &request,
        json!({
            "content": [{ "type": "text", "text": "clicked at screen-coordinate-secret" }]
        }),
    )
    .await;
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["result"]["content"][0]["text"],
        "clicked at screen-coordinate-secret"
    );

    // Audit records real operation metadata but no content, arguments, or screen data.
    let store = SqliteStore::open(server.db_path()).expect("open audit store");
    let page = store
        .list_audit_events(1, 50, 0, Some("device.fs.read"))
        .expect("audit fs.read");
    assert_eq!(page.items.len(), 1, "one fs.read audit event");
    let details = &page.items[0].details;
    assert_eq!(details["op"], "fs.read");
    assert_eq!(details["root_id"], "root-1");
    assert_eq!(details["path"], "docs/notes.txt");
    assert_eq!(details["outcome"], "ok");
    assert!(details.get("data").is_none());
    assert!(!details.to_string().contains("secret file content"));
    assert_eq!(page.items[0].target_id, device_id);
    assert_eq!(page.items[0].target_type, "device");

    let page = store
        .list_audit_events(1, 50, 0, Some("device.cua.call"))
        .expect("audit cua.call");
    assert_eq!(
        page.items.len(),
        1,
        "refused calls are not dispatched and not recorded under the executed action"
    );
    let details = &page.items[0].details;
    assert_eq!(details["tool"], "click");
    assert_eq!(details["approval_scope"], "once");
    assert_eq!(details["arguments_sha256"], hash);
    assert_eq!(details["outcome"], "ok");
    assert!(!details.to_string().contains("hunter2-secret"));
    assert!(!details.to_string().contains("screen-coordinate-secret"));

    let page = store
        .list_audit_events(1, 50, 0, Some("device.fs.list"))
        .expect("audit fs.list");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].details["path"], ".");
    assert_eq!(page.items[0].details["root_id"], "root-1");
    assert!(page.items[0].details.get("entries").is_none());

    let page = store
        .list_audit_events(1, 50, 0, Some("device.cua.list"))
        .expect("audit cua.list");
    assert_eq!(page.items.len(), 1);
    assert!(page.items[0].details.get("tools").is_none());

    let _ = ws.close(None).await;
    server.stop().await;
}

#[tokio::test]
async fn device_operations_are_scoped_to_the_authenticated_owner() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let admin_token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let second_token = server.login(SECOND_EMAIL, SECOND_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-owned";
    let mut ws = open_ready(&server, &admin_token, &key, device_id, Some("project-a")).await;

    let list_body = json!({ "root_id": "root-1", "project_id": "project-a" });
    // No session -> 401.
    let (status, _) = server
        .post_device_op(None, device_id, "fs/list", &list_body)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Another user in the same tenant cannot even see the device: 404, and no frame is sent.
    for (path, body) in [
        ("fs/list", list_body.clone()),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a.txt" }),
        ),
        ("cua/list", json!({ "project_id": "project-a" })),
        ("cua/call", cua_call_body("click", &json!({ "x": 1 }))),
    ] {
        let (status, response) = server
            .post_device_op(Some(&second_token), device_id, path, &body)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {response}");
        assert_eq!(response["code"], "not_found");
    }
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(200))
            .await
            .is_none(),
        "cross-user requests must never reach the device"
    );

    // Malformed device identifiers are treated as unknown devices.
    let (status, response) = server
        .post_device_op(Some(&admin_token), "bad id!", "fs/list", &list_body)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(response["code"], "not_found");

    // The owner can still use the device.
    let pending = spawn_device_op(
        &server,
        &admin_token,
        device_id,
        "fs/list",
        list_body.clone(),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_ok(&mut ws, &request, json!({ "path": ".", "entries": [] })).await;
    let (status, _) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK);

    // After revocation the owner gets a stable 403 and nothing is dispatched.
    let revoked = server
        .client
        .delete(format!("{}/v1/devices/{device_id}", server.base_url))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("revoke");
    assert_eq!(revoked.status(), StatusCode::OK);
    let (status, response) = server
        .post_device_op(Some(&admin_token), device_id, "fs/list", &list_body)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(response["code"], "device_revoked");

    // The other user still learns nothing (404, not the revocation state).
    let (status, _) = server
        .post_device_op(Some(&second_token), device_id, "fs/list", &list_body)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    server.stop().await;
}

#[tokio::test]
async fn offline_device_operations_fail_fast_and_are_not_replayed_after_connect() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-offline";

    // Bind the device (ticket issuance) without opening a WebSocket.
    let _unused_ticket = issue_fresh_ticket(&server, &token, &key, device_id, None).await;
    let (status, body) = server
        .post_device_op(
            Some(&token),
            device_id,
            "fs/list",
            &json!({ "root_id": "root-1" }),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "device.offline");
    assert_eq!(body["success"], false);

    // Connecting later must not deliver the failed request.
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(300))
            .await
            .is_none(),
        "an offline request was queued or replayed"
    );

    // A fresh request works.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_ok(&mut ws, &request, json!({ "path": ".", "entries": [] })).await;
    let (status, _) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK);

    server.stop().await;
}

#[tokio::test]
async fn in_flight_request_fails_when_the_device_disconnects_and_is_not_replayed() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-disconnect";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/read",
        json!({ "root_id": "root-1", "path": "a.txt" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.op, "fs.read");

    // Close the WebSocket without answering the request.
    ws.close(None).await.expect("close device websocket");
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "device.connection_lost");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown")),
        "the caller must learn that the result is unknown: {body}"
    );

    // Reconnecting does not replay the failed request; the new connection is idle.
    let mut reconnected = open_ready(&server, &token, &key, device_id, None).await;
    assert!(
        next_device_frame(&mut reconnected, Duration::from_millis(300))
            .await
            .is_none(),
        "an in-flight request was replayed after reconnect"
    );

    server.stop().await;
}

#[tokio::test]
async fn in_flight_request_fails_when_replaced_and_never_reaches_the_new_connection() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-replace-ops";
    let mut first = open_ready(&server, &token, &key, device_id, None).await;

    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "path": "." }),
    );
    let old_request = expect_request(&mut first, Duration::from_secs(2)).await;
    assert_eq!(old_request.op, "fs.list");

    // A new authenticated connection for the same device takes over.
    let mut second = connect_ready(&server, &token, &key, device_id, None).await;
    let close = recv_close(&mut first, Duration::from_secs(2))
        .await
        .expect("replaced connection must be closed");
    assert_eq!(close.0, DEVICE_WS_CLOSE_REPLACED);
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "device.replaced");

    // The new connection never receives the old request...
    assert!(
        next_device_frame(&mut second, Duration::from_millis(300))
            .await
            .is_none(),
        "a replaced connection's in-flight request leaked to the new connection"
    );
    // ...but a fresh request is dispatched to the new connection and completes normally.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1" }),
    );
    let fresh = expect_request(&mut second, Duration::from_secs(2)).await;
    assert_ne!(fresh.id, old_request.id);
    send_ok(&mut second, &fresh, json!({ "path": ".", "entries": [] })).await;
    let (status, _) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK);

    server.stop().await;
}

#[tokio::test]
async fn in_flight_cua_call_fails_when_the_device_is_revoked() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-revoke-in-flight";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        cua_call_body("click", &json!({ "x": 1 })),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(request.op, "cua.call");

    let revoked = server
        .client
        .delete(format!("{}/v1/devices/{device_id}", server.base_url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("revoke device");
    assert_eq!(revoked.status(), StatusCode::OK);
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("revoked connection must be closed");
    assert_eq!(close.0, DEVICE_WS_CLOSE_DEVICE_REVOKED);
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "device.revoked");

    // The audit record reflects the unknown result of the in-flight call.
    let store = SqliteStore::open(server.db_path()).expect("audit store");
    let page = store
        .list_audit_events(1, 50, 0, Some("device.cua.call"))
        .expect("audit");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].details["outcome"], "device.revoked");

    server.stop().await;
}

#[tokio::test]
async fn timed_out_operation_sends_cancel_and_ignores_the_late_response() {
    let options = DeviceBridgeOptions {
        cua_call_timeout: Duration::from_millis(300),
        heartbeat_interval: Duration::from_millis(40),
        read_timeout: Duration::from_millis(2_000),
        ..DeviceBridgeOptions::default()
    };
    let server = TestServer::start(options).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-timeout";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    let started = tokio::time::Instant::now();
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        cua_call_body("type_text", &json!({ "text": "hello" })),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert_eq!(body["code"], "device.timeout");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the server must wait for the configured deadline, elapsed {:?}",
        started.elapsed()
    );
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("unknown")),
        "{body}"
    );

    // A cancel frame for the same id is sent.
    match next_device_frame(&mut ws, Duration::from_secs(2)).await {
        Some(DeviceFrame::Cancel(cancel)) => {
            assert_eq!(cancel.v, 2);
            assert_eq!(cancel.frame_type, "cancel");
            assert_eq!(cancel.id, request.id);
        }
        other => panic!("expected a cancel frame, got {other:?}"),
    }

    // A late response for the timed-out id is ignored and does not break the connection.
    send_ok(&mut ws, &request, json!({ "content": [] })).await;

    // The connection is still usable and the timed-out operation was never replayed.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1" }),
    );
    let next = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(next.op, "fs.list");
    assert_ne!(next.id, request.id);
    send_ok(&mut ws, &next, json!({ "path": ".", "entries": [] })).await;
    let (status, _) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK);
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(150))
            .await
            .is_none(),
        "the timed-out request must not be replayed"
    );

    server.stop().await;
}

#[tokio::test]
async fn parallel_requests_are_correlated_and_cua_calls_are_serialized() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-parallel";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    // Two file operations may be in flight together; responses are matched by id, not order.
    let first = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "path": "alpha" }),
    );
    let first_request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(first_request.params["path"], "alpha");
    let second = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "path": "beta" }),
    );
    let second_request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(second_request.params["path"], "beta");
    assert_ne!(first_request.id, second_request.id);

    // A response for an id this connection is not waiting for is ignored...
    send_json(
        &mut ws,
        &json!({
            "v": 2,
            "type": "response",
            "id": "f".repeat(32),
            "ok": true,
            "result": { "path": "alpha", "entries": [{ "name": "bogus", "kind": "file" }] }
        }),
    )
    .await;
    // ...and responses may arrive in any order.
    send_ok(
        &mut ws,
        &second_request,
        json!({ "path": "beta", "entries": [{ "name": "b", "kind": "file", "size": 1 }] }),
    )
    .await;
    send_ok(
        &mut ws,
        &first_request,
        json!({ "path": "alpha", "entries": [{ "name": "a", "kind": "file", "size": 2 }] }),
    )
    .await;
    let (first_status, first_body) = first.await.expect("join");
    let (second_status, second_body) = second.await.expect("join");
    assert_eq!(first_status, StatusCode::OK, "{first_body}");
    assert_eq!(second_status, StatusCode::OK, "{second_body}");
    assert_eq!(first_body["data"]["result"]["path"], "alpha");
    assert_eq!(first_body["data"]["result"]["entries"][0]["name"], "a");
    assert_eq!(second_body["data"]["result"]["path"], "beta");
    assert_eq!(second_body["data"]["result"]["entries"][0]["name"], "b");

    // Only one CUA operation may be in flight per device.
    let arguments = json!({ "text": "hello" });
    let first = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        cua_call_body("type_text", &arguments),
    );
    let first_request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_eq!(first_request.op, "cua.call");
    let second = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        cua_call_body("type_text", &arguments),
    );
    let (second_status, second_body) = second.await.expect("join");
    assert_eq!(second_status, StatusCode::CONFLICT, "{second_body}");
    assert_eq!(second_body["code"], "device.busy");
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(200))
            .await
            .is_none(),
        "a second cua.call must not be sent while one is in flight"
    );
    send_ok(&mut ws, &first_request, json!({ "content": [] })).await;
    let (first_status, _) = first.await.expect("join");
    assert_eq!(first_status, StatusCode::OK);

    // Once the first call completes, the slot is released.
    let third = spawn_device_op(
        &server,
        &token,
        device_id,
        "cua/call",
        cua_call_body("type_text", &arguments),
    );
    let third_request = expect_request(&mut ws, Duration::from_secs(2)).await;
    assert_ne!(third_request.id, first_request.id);
    send_ok(&mut ws, &third_request, json!({ "content": [] })).await;
    let (third_status, _) = third.await.expect("join");
    assert_eq!(third_status, StatusCode::OK);

    server.stop().await;
}

#[tokio::test]
async fn operation_inputs_are_bounded_and_device_results_are_validated_and_sanitized() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-bounds";
    let mut ws = open_ready(&server, &token, &key, device_id, Some("project-a")).await;

    let too_long_root = "r".repeat(129);
    let invalid_requests: Vec<(&str, Value, StatusCode, &str)> = vec![
        (
            "fs/list",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "../secret" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/list",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "/abs/path" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/list",
            json!({ "root_id": "root-1", "project_id": "project-a", "limit": 0 }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/list",
            json!({ "root_id": "root-1", "project_id": "project-a", "limit": 501 }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/list",
            json!({ "root_id": too_long_root, "project_id": "project-a" }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/list",
            json!({ "root_id": "root-1", "project_id": "project-a", "extra": true }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "C:/Windows/win.ini" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a\\b.txt" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a.txt:stream" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a\u{0}b" }),
            StatusCode::BAD_REQUEST,
            "fs.invalid_path",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a.txt", "max_bytes": 0 }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-a", "path": "a.txt", "max_bytes": 524289 }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "fs/read",
            json!({ "root_id": "root-1", "project_id": "project-b", "path": "a.txt" }),
            StatusCode::CONFLICT,
            "device.project_mismatch",
        ),
        (
            "cua/list",
            json!({ "project_id": "project-b" }),
            StatusCode::CONFLICT,
            "device.project_mismatch",
        ),
        (
            "cua/call",
            json!({
                "project_id": "project-a",
                "tool": "",
                "arguments": {},
                "approval": { "scope": "once", "tool": "", "arguments_sha256": arguments_sha256(&json!({})) }
            }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "cua/call",
            json!({
                "project_id": "project-a",
                "tool": "click",
                "arguments": [1, 2],
                "approval": { "scope": "once", "tool": "click", "arguments_sha256": arguments_sha256(&json!([1, 2])) }
            }),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            "cua/call",
            json!({
                "project_id": "project-a",
                "tool": "click",
                "arguments": { "x": 1 },
                "approval": { "scope": "session", "tool": "click", "arguments_sha256": arguments_sha256(&json!({ "x": 1 })) }
            }),
            StatusCode::FORBIDDEN,
            "cua.approval_required",
        ),
    ];
    for (path, body, expected_status, expected_code) in &invalid_requests {
        let (status, response) = server
            .post_device_op(Some(&token), device_id, path, body)
            .await;
        assert_eq!(status, *expected_status, "{path} {body}: {response}");
        assert_eq!(
            response["code"], *expected_code,
            "{path} {body}: {response}"
        );
    }
    // A body over the operation body cap (256 KiB) is rejected with the shared 413.
    let huge_body = json!({
        "root_id": "root-1",
        "project_id": "project-a",
        "path": "a.txt",
        "pad": "x".repeat(DEVICE_OP_BODY_MAX_BYTES + 16)
    });
    let (status, response) = server
        .post_device_op(Some(&token), device_id, "fs/read", &huge_body)
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{response}");
    assert_eq!(response["code"], "payload_too_large");
    // CUA arguments over the 64 KiB cap are rejected even though the body fits.
    let oversized_args = json!({ "text": "x".repeat(DEVICE_CUA_ARGUMENTS_MAX_BYTES + 1) });
    let (status, response) = server
        .post_device_op(
            Some(&token),
            device_id,
            "cua/call",
            &cua_call_body_with_project("type_text", &oversized_args, "project-a"),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{response}");
    assert_eq!(response["code"], "device.payload_too_large");
    // None of those requests reached the device.
    assert!(
        next_device_frame(&mut ws, Duration::from_millis(250))
            .await
            .is_none(),
        "invalid requests must not be dispatched"
    );

    // Device results are checked: a read longer than requested is a protocol error.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/read",
        json!({ "root_id": "root-1", "project_id": "project-a", "path": "a.txt", "max_bytes": 8 }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_ok(
        &mut ws,
        &request,
        json!({ "encoding": "base64", "data": encode_base64(b"123456789"), "size": 9 }),
    )
    .await;
    let (status, response) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{response}");
    assert_eq!(response["code"], "device.protocol_error");

    // A list with more entries than requested is a protocol error too.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "project_id": "project-a", "limit": 1 }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_ok(
        &mut ws,
        &request,
        json!({
            "path": ".",
            "entries": [
                { "name": "a", "kind": "file" },
                { "name": "b", "kind": "file" }
            ]
        }),
    )
    .await;
    let (status, response) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{response}");
    assert_eq!(response["code"], "device.protocol_error");

    // Device error messages are never forwarded verbatim; the stable code and server-authored
    // message are returned instead.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "project_id": "project-a" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_err(
        &mut ws,
        &request,
        "fs.outside_root",
        "C:\\Users\\owner\\secret.txt escapes root-1",
    )
    .await;
    let (status, response) = pending.await.expect("join");
    assert_eq!(status, StatusCode::FORBIDDEN, "{response}");
    assert_eq!(response["code"], "fs.outside_root");
    assert_eq!(response["message"], "path is outside the approved root");
    let serialized = response.to_string();
    assert!(!serialized.contains("Users"), "{serialized}");
    assert!(!serialized.contains("secret.txt"), "{serialized}");

    // The connection is still healthy after these per-request failures.
    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1", "project_id": "project-a" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    send_ok(&mut ws, &request, json!({ "path": ".", "entries": [] })).await;
    let (status, _) = pending.await.expect("join");
    assert_eq!(status, StatusCode::OK);

    server.stop().await;
}

#[tokio::test]
async fn malformed_response_frames_fail_in_flight_requests_and_close_the_connection() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-malformed";
    let mut ws = open_ready(&server, &token, &key, device_id, None).await;

    let pending = spawn_device_op(
        &server,
        &token,
        device_id,
        "fs/list",
        json!({ "root_id": "root-1" }),
    );
    let request = expect_request(&mut ws, Duration::from_secs(2)).await;
    // An unknown field in the response envelope violates the contract.
    send_json(
        &mut ws,
        &json!({
            "v": 2,
            "type": "response",
            "id": request.id,
            "ok": true,
            "result": { "path": ".", "entries": [] },
            "unexpected": true
        }),
    )
    .await;
    let close = recv_close(&mut ws, Duration::from_secs(2))
        .await
        .expect("a malformed response must close the connection");
    assert_eq!(close.0, DEVICE_WS_CLOSE_PROTOCOL_ERROR);
    let (status, body) = pending.await.expect("join");
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["code"], "device.protocol_error");

    server.stop().await;
}
