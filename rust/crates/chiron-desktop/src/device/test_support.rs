//! Test-only fake device-bridge server (real HTTP + WebSocket over loopback).
//!
//! It enforces the same ticket request/ready frame shapes by deserializing with the real
//! `chiron-server::device_contract` types, verifies the Ed25519 proof itself, consumes tickets
//! once, and lets tests drive server->client requests/cancels/closes through a command channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::header::{AUTHORIZATION, HOST, SEC_WEBSOCKET_PROTOCOL};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chiron_server::device_contract::{
    DEVICE_BRIDGE_PROTOCOL_VERSION, DeviceReadyFrame, DeviceTicketRequestV2, canonical_proof_text,
    decode_base64, device_key_id, ed25519_raw_from_spki,
};
use futures_util::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

pub(crate) const TEST_TOKEN: &str = "chiron_test_session_token_0123456789abcdef";
pub(crate) const TEST_TOKEN_TWO: &str = "chiron_test_second_session_token_9876543210";

#[derive(Debug, Clone)]
pub(crate) struct HandshakeRecord {
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) authorization_present: bool,
    pub(crate) subprotocols: Vec<String>,
    pub(crate) host: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum TicketMode {
    Accept,
    Http { status: u16, code: &'static str },
}

enum Command {
    Text(Value),
    Close(u16),
    /// Test helper path for dropping a connection without a close handshake.
    #[allow(dead_code)]
    Abrupt,
}

struct FakeInner {
    expected_token: Mutex<Option<String>>,
    tickets: Mutex<HashMap<String, String>>,
    tickets_issued: AtomicUsize,
    ticket_attempts: AtomicUsize,
    ticket_attempt_times: Mutex<Vec<Instant>>,
    valid_ticket_requests: Mutex<Vec<DeviceTicketRequestV2>>,
    invalid_ticket_requests: AtomicUsize,
    ticket_mode: Mutex<TicketMode>,
    handshakes: Mutex<Vec<HandshakeRecord>>,
    readys: Mutex<Vec<DeviceReadyFrame>>,
    inbound: Mutex<Vec<Value>>,
    connections: AtomicUsize,
    active_connections: AtomicUsize,
    max_active_connections: AtomicUsize,
    closed_connections: AtomicUsize,
    active: Mutex<Option<(u64, mpsc::UnboundedSender<Command>)>>,
    next_connection_id: AtomicU64,
    close_immediately: AtomicUsize,
    close_code: AtomicU16,
    heartbeat_ms: AtomicU64,
}

#[derive(Clone)]
pub(crate) struct FakeBridgeState {
    inner: Arc<FakeInner>,
}

impl FakeBridgeState {
    fn new(token: Option<&str>) -> Self {
        Self {
            inner: Arc::new(FakeInner {
                expected_token: Mutex::new(token.map(str::to_owned)),
                tickets: Mutex::new(HashMap::new()),
                tickets_issued: AtomicUsize::new(0),
                ticket_attempts: AtomicUsize::new(0),
                ticket_attempt_times: Mutex::new(Vec::new()),
                valid_ticket_requests: Mutex::new(Vec::new()),
                invalid_ticket_requests: AtomicUsize::new(0),
                ticket_mode: Mutex::new(TicketMode::Accept),
                handshakes: Mutex::new(Vec::new()),
                readys: Mutex::new(Vec::new()),
                inbound: Mutex::new(Vec::new()),
                connections: AtomicUsize::new(0),
                active_connections: AtomicUsize::new(0),
                max_active_connections: AtomicUsize::new(0),
                closed_connections: AtomicUsize::new(0),
                active: Mutex::new(None),
                next_connection_id: AtomicU64::new(1),
                close_immediately: AtomicUsize::new(0),
                close_code: AtomicU16::new(1011),
                heartbeat_ms: AtomicU64::new(30_000),
            }),
        }
    }

    pub(crate) fn set_token(&self, token: Option<&str>) {
        *self.inner.expected_token.lock().unwrap() = token.map(str::to_owned);
    }

    pub(crate) fn set_ticket_mode(&self, mode: TicketMode) {
        *self.inner.ticket_mode.lock().unwrap() = mode;
    }

    /// Make the next `count` accepted connections close with `code` right after `ready`.
    #[allow(dead_code)]
    pub(crate) fn set_close_immediately(&self, count: usize, code: u16) {
        self.inner.close_immediately.store(count, Ordering::SeqCst);
        self.inner.close_code.store(code, Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub(crate) fn set_heartbeat_ms(&self, heartbeat_ms: u64) {
        self.inner
            .heartbeat_ms
            .store(heartbeat_ms, Ordering::SeqCst);
    }

    pub(crate) fn ticket_attempts(&self) -> usize {
        self.inner.ticket_attempts.load(Ordering::SeqCst)
    }

    pub(crate) fn ticket_attempt_times(&self) -> Vec<Instant> {
        self.inner.ticket_attempt_times.lock().unwrap().clone()
    }

    pub(crate) fn tickets_issued(&self) -> usize {
        self.inner.tickets_issued.load(Ordering::SeqCst)
    }

    pub(crate) fn invalid_ticket_requests(&self) -> usize {
        self.inner.invalid_ticket_requests.load(Ordering::SeqCst)
    }

    pub(crate) fn valid_ticket_requests(&self) -> Vec<DeviceTicketRequestV2> {
        self.inner.valid_ticket_requests.lock().unwrap().clone()
    }

    pub(crate) fn handshakes(&self) -> Vec<HandshakeRecord> {
        self.inner.handshakes.lock().unwrap().clone()
    }

    pub(crate) fn readys(&self) -> Vec<DeviceReadyFrame> {
        self.inner.readys.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub(crate) fn inbound(&self) -> Vec<Value> {
        self.inner.inbound.lock().unwrap().clone()
    }

    pub(crate) fn responses_for(&self, id: &str) -> Vec<Value> {
        self.inner
            .inbound
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| {
                frame.get("type").and_then(Value::as_str) == Some("response")
                    && frame.get("id").and_then(Value::as_str) == Some(id)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn connections(&self) -> usize {
        self.inner.connections.load(Ordering::SeqCst)
    }

    pub(crate) fn active_connections(&self) -> usize {
        self.inner.active_connections.load(Ordering::SeqCst)
    }

    pub(crate) fn max_active_connections(&self) -> usize {
        self.inner.max_active_connections.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub(crate) fn closed_connections(&self) -> usize {
        self.inner.closed_connections.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub(crate) fn has_active_connection(&self) -> bool {
        self.inner.active.lock().unwrap().is_some()
    }

    /// Send a text frame to the current connection. Returns false when no connection is active.
    pub(crate) fn send_frame(&self, value: Value) -> bool {
        let guard = self.inner.active.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|(_, tx)| tx.send(Command::Text(value)).is_ok())
    }

    pub(crate) fn send_close(&self, code: u16) -> bool {
        let guard = self.inner.active.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|(_, tx)| tx.send(Command::Close(code)).is_ok())
    }

    /// Drop the TCP connection without a WebSocket close handshake.
    #[allow(dead_code)]
    pub(crate) fn close_abruptly(&self) -> bool {
        let guard = self.inner.active.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|(_, tx)| tx.send(Command::Abrupt).is_ok())
    }
}

pub(crate) struct FakeBridgeServer {
    pub(crate) state: FakeBridgeState,
    pub(crate) base_url: String,
    shutdown: Option<oneshot::Sender<()>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl FakeBridgeServer {
    pub(crate) fn start() -> Self {
        Self::start_with_token(Some(TEST_TOKEN))
    }

    pub(crate) fn start_with_token(token: Option<&str>) -> Self {
        let state = FakeBridgeState::new(token);
        let app = Router::new()
            .route("/v1/device-fs/ticket", post(ticket_handler))
            .route("/ws/device-fs", get(ws_handler))
            .with_state(state.clone());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("fake server runtime");
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await })
            .expect("bind fake server");
        let addr = listener.local_addr().expect("fake server address");
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        runtime.spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            shutdown: Some(shutdown_tx),
            runtime: Some(runtime),
        }
    }
}

impl Drop for FakeBridgeServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        drop(self.runtime.take());
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

fn error_response(status: u16, code: &'static str) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(json!({
            "success": false,
            "code": code,
            "error": code,
            "message": "fake bridge server rejection",
        })),
    )
        .into_response()
}

fn header_str<'a>(headers: &'a HeaderMap, name: &axum::http::HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn verify_proof(proof: &chiron_server::device_contract::DeviceProofV2, audience: &str) -> bool {
    if proof.version != 2 || proof.device_id.is_empty() || proof.audience != audience {
        return false;
    }
    if proof.nonce.len() < 16 || proof.nonce.len() > 128 {
        return false;
    }
    let Some(issued_at) = Some(proof.issued_at) else {
        return false;
    };
    if issued_at.abs_diff(now_ms()) > 300_000 {
        return false;
    }
    let Some(spki) = decode_base64(&proof.public_key) else {
        return false;
    };
    let Some(raw) = ed25519_raw_from_spki(&spki) else {
        return false;
    };
    let Some(key_id) = device_key_id(&spki) else {
        return false;
    };
    if !key_id.eq_ignore_ascii_case(&proof.key_id) {
        return false;
    }
    let Some(signature) = decode_base64(&proof.signature) else {
        return false;
    };
    if signature.len() != 64 {
        return false;
    }
    let text = canonical_proof_text(&proof.device_id, audience, proof.issued_at, &proof.nonce);
    UnparsedPublicKey::new(&ED25519, raw.as_slice())
        .verify(text.as_bytes(), &signature)
        .is_ok()
}

async fn ticket_handler(
    State(state): State<FakeBridgeState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let inner = &state.inner;
    inner.ticket_attempts.fetch_add(1, Ordering::SeqCst);
    inner
        .ticket_attempt_times
        .lock()
        .unwrap()
        .push(Instant::now());
    let mode = *inner.ticket_mode.lock().unwrap();
    if let TicketMode::Http { status, code } = mode {
        return error_response(status, code);
    }
    let expected_token = inner.expected_token.lock().unwrap().clone();
    let expected_header = expected_token.map(|token| format!("Bearer {token}"));
    if expected_header.is_none()
        || header_str(&headers, &AUTHORIZATION).map(str::to_owned) != expected_header
    {
        inner.invalid_ticket_requests.fetch_add(1, Ordering::SeqCst);
        return error_response(401, "unauthorized");
    }
    let Ok(request) = serde_json::from_slice::<DeviceTicketRequestV2>(&body) else {
        inner.invalid_ticket_requests.fetch_add(1, Ordering::SeqCst);
        return error_response(400, "bad_request");
    };
    let host = header_str(&headers, &HOST).unwrap_or("").to_owned();
    let audience = format!("http://{host}");
    let verified = request.bridge_version == DEVICE_BRIDGE_PROTOCOL_VERSION
        && request.project_id.is_none()
        && request.device_id == request.proof.device_id
        && verify_proof(&request.proof, &audience);
    if !verified {
        inner.invalid_ticket_requests.fetch_add(1, Ordering::SeqCst);
        return error_response(401, "device_proof_invalid");
    }
    inner
        .valid_ticket_requests
        .lock()
        .unwrap()
        .push(request.clone());
    let ticket = format!(
        "ticket-{:08x}-{:016x}",
        inner.tickets_issued.fetch_add(1, Ordering::SeqCst),
        now_ms() as u64
    );
    inner
        .tickets
        .lock()
        .unwrap()
        .insert(ticket.clone(), request.device_id);
    Json(json!({
        "success": true,
        "data": { "ticket": ticket, "expires_in": 60, "protocol": 2 },
    }))
    .into_response()
}

async fn ws_handler(
    State(state): State<FakeBridgeState>,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().map(str::to_owned);
    let subprotocols: Vec<String> = headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect();
    let authorization = header_str(&headers, &AUTHORIZATION).map(str::to_owned);
    let host = header_str(&headers, &HOST).map(str::to_owned);
    state
        .inner
        .handshakes
        .lock()
        .unwrap()
        .push(HandshakeRecord {
            path: path.clone(),
            query: query.clone(),
            authorization_present: authorization
                .as_deref()
                .is_some_and(|value| value.starts_with("Bearer ")),
            subprotocols: subprotocols.clone(),
            host,
        });
    if query.is_some() {
        return error_response(400, "query_not_allowed");
    }
    if !subprotocols.iter().any(|value| value == "chiron-device.v2") {
        return error_response(400, "subprotocol_required");
    }
    let Some(authorization) = authorization else {
        return error_response(401, "unauthorized");
    };
    let Some(ticket) = authorization.strip_prefix("Bearer ") else {
        return error_response(401, "unauthorized");
    };
    // Single-use: the ticket is removed before the upgrade completes.
    let Some(device_id) = state.inner.tickets.lock().unwrap().remove(ticket) else {
        return error_response(401, "device_ticket_invalid");
    };
    let state_for_socket = state.clone();
    ws.protocols(["chiron-device.v2"])
        .on_upgrade(move |socket| connection_task(socket, state_for_socket, device_id))
        .into_response()
}

async fn connection_task(mut socket: WebSocket, state: FakeBridgeState, device_id: String) {
    let connection_id = state
        .inner
        .next_connection_id
        .fetch_add(1, Ordering::SeqCst);
    state.inner.connections.fetch_add(1, Ordering::SeqCst);
    let active = state
        .inner
        .active_connections
        .fetch_add(1, Ordering::SeqCst)
        + 1;
    state
        .inner
        .max_active_connections
        .fetch_max(active, Ordering::SeqCst);
    let (command_tx, mut command_rx) = mpsc::unbounded_channel::<Command>();
    *state.inner.active.lock().unwrap() = Some((connection_id, command_tx));

    let hello = json!({
        "v": 2,
        "type": "hello",
        "protocol": 2,
        "device_id": device_id,
        "project_id": null,
        "heartbeat_ms": state.inner.heartbeat_ms.load(Ordering::SeqCst),
        "max_message_bytes": 1_048_576u64,
        "policy_revision": "test",
        "capabilities": ["fs.list", "fs.read", "cua.list", "cua.call"],
    });
    if socket
        .send(WsMessage::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        cleanup_connection(&state, connection_id);
        return;
    }

    // Wait for the first valid `ready` frame.
    loop {
        match socket.next().await {
            Some(Ok(WsMessage::Text(text))) => {
                let Ok(ready) = serde_json::from_str::<DeviceReadyFrame>(text.as_str()) else {
                    let _ = socket
                        .send(WsMessage::Close(Some(CloseFrame {
                            code: 4400,
                            reason: "invalid ready frame".into(),
                        })))
                        .await;
                    cleanup_connection(&state, connection_id);
                    return;
                };
                if ready.v != 2
                    || ready.protocol != 2
                    || ready.frame_type != "ready"
                    || ready.device_id != device_id
                    || ready.project_id.is_some()
                {
                    let _ = socket
                        .send(WsMessage::Close(Some(CloseFrame {
                            code: 4403,
                            reason: "binding mismatch".into(),
                        })))
                        .await;
                    cleanup_connection(&state, connection_id);
                    return;
                }
                state.inner.readys.lock().unwrap().push(ready);
                break;
            }
            Some(Ok(WsMessage::Ping(payload))) => {
                let _ = socket.send(WsMessage::Pong(payload)).await;
            }
            Some(Ok(WsMessage::Pong(_))) => {}
            Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => {
                cleanup_connection(&state, connection_id);
                return;
            }
            Some(Ok(WsMessage::Binary(_))) => {
                cleanup_connection(&state, connection_id);
                return;
            }
        }
    }

    // Optional auto-close immediately after `ready` (used for reconnect tests).
    let close_count = state.inner.close_immediately.load(Ordering::SeqCst);
    if close_count > 0
        && state
            .inner
            .close_immediately
            .compare_exchange(
                close_count,
                close_count - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    {
        let code = state.inner.close_code.load(Ordering::SeqCst);
        let _ = socket
            .send(WsMessage::Close(Some(CloseFrame {
                code,
                reason: "test close".into(),
            })))
            .await;
        cleanup_connection(&state, connection_id);
        return;
    }

    loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(Command::Text(value)) => {
                        if socket.send(WsMessage::Text(value.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Some(Command::Close(code)) => {
                        let _ = socket
                            .send(WsMessage::Close(Some(CloseFrame {
                                code,
                                reason: "test close".into(),
                            })))
                            .await;
                        break;
                    }
                    Some(Command::Abrupt) | None => break,
                }
            }
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(text))) => {
                        if let Ok(value) = serde_json::from_str::<Value>(text.as_str()) {
                            state.inner.inbound.lock().unwrap().push(value);
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = socket.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(WsMessage::Pong(_))) => {}
                    Some(Ok(WsMessage::Binary(_))) => {}
                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }
    cleanup_connection(&state, connection_id);
}

fn cleanup_connection(state: &FakeBridgeState, connection_id: u64) {
    {
        let mut guard = state.inner.active.lock().unwrap();
        if guard
            .as_ref()
            .is_some_and(|(current, _)| *current == connection_id)
        {
            *guard = None;
        }
    }
    state
        .inner
        .active_connections
        .fetch_sub(1, Ordering::SeqCst);
    state
        .inner
        .closed_connections
        .fetch_add(1, Ordering::SeqCst);
}

/// Poll a synchronous condition until it holds or the timeout elapses.
pub(crate) fn wait_until<F: FnMut() -> bool>(
    timeout: Duration,
    mut condition: F,
    _what: &str,
) -> bool {
    let start = Instant::now();
    loop {
        if condition() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
