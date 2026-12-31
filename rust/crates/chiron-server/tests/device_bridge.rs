//! Real HTTP/WebSocket integration tests for the device-bridge v2 lifecycle.
//!
//! These tests start the actual `chiron-server` listener with a real SQLite database and use
//! real Ed25519 keys, real ticket issuance, and real WebSocket upgrades. They do not start
//! cua-driver, a browser, or any desktop/CUA component.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chiron_gateway::auth::NewUser;
use chiron_gateway::{AuthStore, SqliteAuthStore};
use chiron_server::device_contract::{
    DEVICE_BRIDGE_PROTOCOL_VERSION, DEVICE_MAX_MESSAGE_BYTES, DEVICE_PROOF_VERSION,
    DEVICE_WS_CLOSE_DEVICE_REVOKED, DEVICE_WS_CLOSE_PROTOCOL_ERROR, DEVICE_WS_CLOSE_READY_TIMEOUT,
    DEVICE_WS_CLOSE_REPLACED, DEVICE_WS_CLOSE_TOKEN_REVOKED, DeviceProofV2, DeviceTicketRequestV2,
    canonical_proof_text, device_key_id, ed25519_spki_from_raw, encode_base64,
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
    _dir: TempDir,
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
            _dir: dir,
            base_url,
            client,
            shutdown: Some(shutdown_tx),
            handle: Some(handle),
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
        "capabilities": []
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

/// Issue a ticket, upgrade, consume `hello`, send `ready`, and wait until the hub shows the
/// device online.
async fn open_ready(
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
    send_json(&mut ws, &ready_frame(device_id, project_id)).await;
    wait_online(server, token, device_id, true).await;
    ws
}

#[tokio::test]
async fn proof_registers_device_and_ticket_bootstraps_truthful_websocket() {
    let server = TestServer::start(DeviceBridgeOptions::default()).await;
    let token = server.login(ADMIN_EMAIL, ADMIN_PASSWORD).await;
    let key = DeviceKey::generate();
    let device_id = "device-primary";
    let project_id = Some("project-1");

    // Meta and client config are truthful: lifecycle + management are real, CUA is not.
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
    assert_eq!(meta["data"]["features"]["cua_remote"], false);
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

    // The WebSocket handshake selects the v2 subprotocol, sends truthful hello (no ops), and
    // accepts a matching ready.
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
        json!([]),
        "no CUA/fs operation is implemented"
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
