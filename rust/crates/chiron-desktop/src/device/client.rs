//! Background device-bridge connection loop.
//!
//! One dedicated OS thread owns a small Tokio runtime. It reads the persisted session token
//! from the same DPAPI slot the HTTP client uses, requests one-time tickets over HTTPS (or an
//! explicitly allowed loopback HTTP URL), and keeps at most one authenticated WebSocket open.
//! Requests are answered only on the connection they arrived on; nothing is replayed after a
//! disconnect, cancel, token change, or shutdown.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::{
    AUTHORIZATION, CONTENT_TYPE, SEC_WEBSOCKET_PROTOCOL,
};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, error, info, warn};

use super::cua::{CuaExecutor, DeviceCuaCall, DeviceCuaContext, DeviceOpError};
use super::fs::WorkspaceFs;
use super::identity::{self, DeviceIdentity};
use super::protocol::{
    DEVICE_BRIDGE_PROTOCOL_VERSION, DEVICE_CUA_ARGUMENTS_MAX_BYTES, DEVICE_CUA_TOOL_MAX_CHARS,
    DEVICE_HEARTBEAT_MAX_MS, DEVICE_HEARTBEAT_MIN_MS, DEVICE_MAX_MESSAGE_BYTES,
    DEVICE_READY_TIMEOUT, DEVICE_TICKET_PATH, DEVICE_WS_SUBPROTOCOL, DeviceBridgeError,
    DeviceCancelFrame, DeviceHelloFrame, DeviceReadyFrame, DeviceRequestFrame, DeviceResponseFrame,
    OP_CUA_CALL, OP_CUA_LIST, OP_FS_LIST, OP_FS_READ, TicketEnvelope, WORKSPACE_ROOT_ID,
    WS_CLOSE_DEVICE_REVOKED, WS_CLOSE_PROTOCOL_ERROR, WS_CLOSE_READY_TIMEOUT, WS_CLOSE_REPLACED,
    WS_CLOSE_TOKEN_REVOKED, arguments_sha256, canonical_json_string, sha256_hex,
};
use super::{BridgePhase, BridgeStatus, DeviceBridgeConfig};

type WsSocket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

const TICKET_BODY_LIMIT: usize = 64 * 1024;
const TASKS_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);
const OPERATION_DEADLINE_MS_CAP: u64 = 120_000;

// ---------------------------------------------------------------------------------------------
// Status reporting
// ---------------------------------------------------------------------------------------------

pub(super) struct Reporter {
    tx: watch::Sender<BridgeStatus>,
    status: BridgeStatus,
}

impl Reporter {
    pub(super) fn new(tx: watch::Sender<BridgeStatus>) -> Self {
        let status = tx.borrow().clone();
        Self { tx, status }
    }

    fn publish(&self) {
        let _ = self.tx.send_replace(self.status.clone());
    }

    fn common(&self) -> (&Option<String>, &Option<String>) {
        (&self.status.audience, &self.status.device_id)
    }

    pub(super) fn set_audience(&mut self, audience: &str) {
        self.status.audience = Some(audience.to_owned());
        self.publish();
    }

    pub(super) fn set_identity(&mut self, device_id: &str, key_id: &str) {
        self.status.device_id = Some(device_id.to_owned());
        self.status.key_id = Some(key_id.to_owned());
        self.publish();
        info!(
            audience = ?self.status.audience,
            device_id = %device_id,
            key_id = %key_id,
            "device bridge identity loaded"
        );
    }

    pub(super) fn workspace_mapped(&mut self, root: &Path) {
        self.status.root_id = Some(WORKSPACE_ROOT_ID);
        self.status.root = Some(root.to_path_buf());
        self.publish();
        info!(
            root_id = WORKSPACE_ROOT_ID,
            root = %root.display(),
            "device bridge workspace root mapped (local read-only access only)"
        );
    }

    pub(super) fn workspace_unavailable(&mut self, reason: &'static str) {
        self.status.root_id = None;
        self.status.root = None;
        self.publish();
        warn!(
            reason,
            "workspace root is not authorized for the device bridge; fs requests will fail closed"
        );
    }

    pub(super) fn workspace_not_opted_in(&mut self) {
        self.status.phase = BridgePhase::Starting;
        self.status.root_id = None;
        self.status.root = None;
        self.publish();
        info!(
            env = super::DEVICE_FS_OPT_IN_ENV,
            "workspace sharing is not opted in; fs.* is not exposed by this connection"
        );
    }

    /// The bridge is intentionally off (for example no explicit workspace-sharing opt-in).
    pub(super) fn disabled(&mut self, reason: &'static str, message: &'static str) {
        self.status.phase = BridgePhase::Failed { reason };
        self.status.last_error = Some(reason);
        self.publish();
        info!(reason, "{message}");
    }

    pub(super) fn capabilities(&mut self, capabilities: &[String], cua_reason: &'static str) {
        self.status.capabilities = capabilities.to_vec();
        self.publish();
        info!(
            audience = ?self.status.audience,
            device_id = ?self.status.device_id,
            capabilities = ?capabilities,
            cua = cua_reason,
            "device bridge local capabilities resolved"
        );
    }

    pub(super) fn connecting(&mut self) {
        let changed = self.status.phase != BridgePhase::Connecting;
        self.status.phase = BridgePhase::Connecting;
        self.status.last_error = None;
        self.publish();
        if changed {
            info!(
                audience = ?self.status.audience,
                device_id = ?self.status.device_id,
                "device bridge connecting"
            );
        }
    }

    pub(super) fn not_signed_in(&mut self) {
        let changed =
            self.status.phase != BridgePhase::NotSignedIn || self.status.last_error.is_some();
        self.status.phase = BridgePhase::NotSignedIn;
        self.status.last_error = None;
        self.publish();
        if changed {
            info!("device bridge is not signed in; no connection attempted");
        }
    }

    pub(super) fn token_unreadable(&mut self, reason: &'static str) {
        let changed =
            self.status.phase != BridgePhase::NotSignedIn || self.status.last_error != Some(reason);
        self.status.phase = BridgePhase::NotSignedIn;
        self.status.last_error = Some(reason);
        self.publish();
        if changed {
            warn!(
                reason,
                "session token is not readable; device bridge stays idle"
            );
        }
    }

    pub(super) fn online(&mut self, capabilities: Vec<String>) {
        self.status.phase = BridgePhase::Online {
            capabilities: capabilities.clone(),
        };
        self.status.last_error = None;
        self.publish();
        info!(
            audience = ?self.status.audience,
            device_id = ?self.status.device_id,
            capabilities = ?capabilities,
            "device bridge online"
        );
    }

    pub(super) fn retrying(&mut self, attempt: u32, delay_ms: u64, reason: &'static str) {
        self.status.phase = BridgePhase::Retrying { attempt, delay_ms };
        self.status.last_error = Some(reason);
        self.publish();
        warn!(
            audience = ?self.status.audience,
            device_id = ?self.status.device_id,
            attempt,
            delay_ms,
            reason,
            "device bridge connection failed; backing off"
        );
    }

    pub(super) fn terminal(&mut self, phase: BridgePhase, reason: &'static str) {
        self.status.phase = phase.clone();
        self.status.last_error = Some(reason);
        self.publish();
        match phase {
            BridgePhase::Revoked => warn!(
                audience = ?self.status.audience,
                reason,
                "device bridge stopped: this device was revoked; waiting for a new session token"
            ),
            BridgePhase::Unauthorized => warn!(
                audience = ?self.status.audience,
                reason,
                "device bridge stopped: authentication was rejected; waiting for a new session token"
            ),
            BridgePhase::Replaced => warn!(
                audience = ?self.status.audience,
                reason,
                "device bridge stopped: another connection replaced this device connection"
            ),
            BridgePhase::Incompatible => error!(
                audience = ?self.status.audience,
                reason,
                "device bridge stopped: server or protocol is not compatible"
            ),
            _ => warn!(
                audience = ?self.status.audience,
                reason,
                "device bridge stopped after a terminal error"
            ),
        }
    }

    pub(super) fn config_changed(&mut self) {
        self.status.phase = BridgePhase::ConfigChanged;
        self.status.last_error = Some("configuration_changed");
        self.publish();
        warn!("desktop configuration changed; device bridge stopped until restart");
    }

    pub(super) fn failed(&mut self, reason: &'static str, message: &'static str) {
        self.status.phase = BridgePhase::Failed { reason };
        self.status.last_error = Some(reason);
        self.publish();
        error!(
            audience = ?self.status.audience,
            reason,
            "{message}"
        );
    }

    pub(super) fn stopped(&mut self) {
        if self.status.phase == BridgePhase::ConfigChanged {
            info!("device bridge stopped after the configuration change");
            return;
        }
        self.status.phase = BridgePhase::Stopped;
        self.publish();
        info!("device bridge stopped");
    }
}

// ---------------------------------------------------------------------------------------------
// Backoff
// ---------------------------------------------------------------------------------------------

/// Reconnect delay: base, doubled per consecutive failure, capped, with optional ±jitter.
pub(super) struct Backoff {
    base: Duration,
    max: Duration,
    jitter_percent: u8,
    failures: u32,
}

impl Backoff {
    pub(super) fn new(base: Duration, max: Duration, jitter_percent: u8) -> Self {
        Self {
            base,
            max: max.max(base),
            jitter_percent: jitter_percent.min(95),
            failures: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.failures = 0;
    }

    pub(super) fn failures(&self) -> u32 {
        self.failures
    }

    /// Record one failed attempt and return its (attempt number, delay).
    pub(super) fn next_delay(&mut self) -> (u32, Duration) {
        self.failures = self.failures.saturating_add(1);
        let exponent = self.failures.saturating_sub(1).min(16);
        let base_ms = u64::try_from(self.base.as_millis()).unwrap_or(u64::MAX);
        let max_ms = u64::try_from(self.max.as_millis()).unwrap_or(u64::MAX);
        let raw_ms = base_ms.saturating_mul(1u64 << exponent).min(max_ms);
        let jitter = f64::from(self.jitter_percent) / 100.0;
        let mut delay_ms = raw_ms;
        if jitter > 0.0 && raw_ms > 0 {
            use ring::rand::{SecureRandom as _, SystemRandom};
            let mut bytes = [0u8; 8];
            if SystemRandom::new().fill(&mut bytes).is_ok() {
                let unit = u64::from_le_bytes(bytes) as f64 / u64::MAX as f64;
                let factor = 1.0 + (unit * 2.0 - 1.0) * jitter;
                delay_ms = ((raw_ms as f64) * factor).round().max(0.0) as u64;
                delay_ms = delay_ms.min(max_ms);
            }
        }
        (self.failures, Duration::from_millis(delay_ms))
    }
}

// ---------------------------------------------------------------------------------------------
// Run loop
// ---------------------------------------------------------------------------------------------

/// Entry point run on the bridge thread's Tokio runtime.
pub(super) async fn run_loop(
    config: DeviceBridgeConfig,
    mut shutdown: watch::Receiver<bool>,
    status_tx: watch::Sender<BridgeStatus>,
) {
    let mut reporter = Reporter::new(status_tx);
    let audience = match identity::canonical_audience(&config.api_url) {
        Some(audience) => audience,
        None => {
            reporter.failed(
                "device_audience_invalid",
                "connection.api_url is not a canonical http(s) origin; device bridge disabled",
            );
            return;
        }
    };
    reporter.set_audience(&audience);
    if audience.starts_with("http://") && !config.allow_insecure {
        reporter.failed(
            "insecure_transport_required",
            "plaintext http device bridge requires connection.allow_insecure=true; disabled",
        );
        return;
    }
    // Fail closed before any identity generation, workspace access, or network request: the
    // bridge only runs when it has something real to offer. File sharing needs the explicit
    // local CHIRON_DEVICE_FS=1 opt-in; CUA is only advertised when the production gate
    // (`advertise_cua`) is on AND the executor is genuinely available (it never is in this
    // build: the driver and foreground consent UI are not wired).
    let cua_advertised = config.advertise_cua && config.cua.available();
    if !config.allow_fs && !cua_advertised {
        reporter.disabled(
            "device_fs_not_opted_in",
            "device bridge not started: set CHIRON_DEVICE_FS=1 to explicitly allow read-only workspace sharing (CUA is disabled in this build)",
        );
        config.cua.shutdown().await;
        reporter.stopped();
        return;
    }

    let store = chiron_platform::secret::DpapiSecretStore::new(&config.data_dir);
    let identity = match identity::load_or_create(&store, &audience) {
        Ok(identity) => identity,
        Err(error) => {
            reporter.failed(
                error.class(),
                "device identity could not be loaded from DPAPI storage; device bridge disabled",
            );
            return;
        }
    };
    reporter.set_identity(identity.device_id(), identity.key_id());

    let workspace = if config.allow_fs {
        match WorkspaceFs::open(config.workspace_root.as_deref(), &config.data_dir) {
            Ok(workspace) => {
                if let Some(root) = workspace.root() {
                    reporter.workspace_mapped(root);
                }
                Some(Arc::new(workspace))
            }
            Err(error) => {
                reporter.workspace_unavailable(error.class());
                None
            }
        }
    } else {
        reporter.workspace_not_opted_in();
        None
    };

    let capabilities = advertised_capabilities(
        workspace
            .as_ref()
            .is_some_and(|workspace| workspace.available()),
        cua_advertised,
    );
    let cua_reason = if cua_advertised {
        config.cua.unavailable_reason()
    } else {
        "cua_not_advertised"
    };
    reporter.capabilities(&capabilities, cua_reason);

    let http = match build_http_client(&config.tuning) {
        Ok(http) => http,
        Err(_) => {
            reporter.failed(
                "device_http_client_unavailable",
                "failed to build the device bridge HTTP client; device bridge disabled",
            );
            return;
        }
    };
    let fingerprint = config.config_path.as_deref().and_then(config_fingerprint);
    let mut backoff = Backoff::new(
        config.tuning.base_backoff,
        config.tuning.max_backoff,
        config.tuning.jitter_percent,
    );
    let mut blocked_token: Option<String> = None;
    let mut previous_token: Option<String> = None;
    let mut token_tick = tokio::time::interval(config.tuning.token_poll);
    token_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    token_tick.tick().await;

    loop {
        if *shutdown.borrow() {
            break;
        }
        if config_changed(config.config_path.as_deref(), fingerprint.as_ref()) {
            reporter.config_changed();
            break;
        }
        let loaded = config.token_source.load();
        let token = match loaded {
            Ok(Some(token)) => token,
            Ok(None) => {
                previous_token = None;
                blocked_token = None;
                backoff.reset();
                reporter.not_signed_in();
                if next_tick_or_shutdown(&mut shutdown, &mut token_tick).await {
                    break;
                }
                continue;
            }
            Err(reason) => {
                previous_token = None;
                blocked_token = None;
                backoff.reset();
                reporter.token_unreadable(reason);
                if next_tick_or_shutdown(&mut shutdown, &mut token_tick).await {
                    break;
                }
                continue;
            }
        };
        if blocked_token.as_deref() == Some(token.as_str()) {
            // Terminal for this exact session token; wait for a new login/logout.
            if next_tick_or_shutdown(&mut shutdown, &mut token_tick).await {
                break;
            }
            continue;
        }
        if blocked_token.take().is_some() {
            // The token changed after a terminal state: allow one new attempt.
            previous_token = None;
        }
        if previous_token.as_deref() != Some(token.as_str()) {
            backoff.reset();
            previous_token = Some(token.clone());
        }
        reporter.connecting();
        let outcome = connect_once(
            &config,
            &http,
            &audience,
            &identity,
            workspace.as_ref(),
            &capabilities,
            &token,
            &mut shutdown,
            &mut reporter,
            fingerprint.as_ref(),
        )
        .await;
        match outcome {
            ConnectEnd::Shutdown => break,
            ConnectEnd::ConfigChanged => {
                reporter.config_changed();
                break;
            }
            ConnectEnd::TokenChanged => {
                previous_token = None;
                backoff.reset();
                continue;
            }
            ConnectEnd::Terminal { phase, reason } => {
                blocked_token = Some(token);
                reporter.terminal(phase, reason);
                continue;
            }
            ConnectEnd::Retry { reason, online } => {
                if online {
                    backoff.reset();
                }
                let (attempt, delay) = backoff.next_delay();
                let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                reporter.retrying(attempt, delay_ms, reason);
                if sleep_or_shutdown(&mut shutdown, delay).await {
                    break;
                }
            }
        }
    }

    config.cua.shutdown().await;
    reporter.stopped();
}

/// Local capabilities advertised in `ready`; informational for the server but deliberately
/// truthful: no CUA capability is advertised without a usable local CUA host.
pub(super) fn advertised_capabilities(fs_available: bool, cua_available: bool) -> Vec<String> {
    let mut capabilities = Vec::new();
    if fs_available {
        capabilities.push(OP_FS_LIST.to_owned());
        capabilities.push(OP_FS_READ.to_owned());
    }
    if cua_available {
        capabilities.push(OP_CUA_LIST.to_owned());
        capabilities.push(OP_CUA_CALL.to_owned());
    }
    capabilities
}

fn build_http_client(
    tuning: &super::DeviceBridgeTuning,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(tuning.ticket_timeout)
        .timeout(tuning.ticket_timeout)
        .user_agent(format!("chiron-desktop/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

// ---------------------------------------------------------------------------------------------
// Configuration-change watch
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

fn config_fingerprint(path: &Path) -> Option<ConfigFingerprint> {
    let metadata = fs::metadata(path).ok()?;
    Some(ConfigFingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn config_changed(path: Option<&Path>, baseline: Option<&ConfigFingerprint>) -> bool {
    match (path, baseline) {
        (Some(path), Some(baseline)) => match config_fingerprint(path) {
            Some(current) => current != *baseline,
            None => true,
        },
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Shutdown-aware waiting helpers
// ---------------------------------------------------------------------------------------------

async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    loop {
        if *shutdown.borrow_and_update() {
            return;
        }
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

async fn sleep_or_shutdown(shutdown: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        biased;
        _ = shutdown_requested(shutdown) => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

async fn next_tick_or_shutdown(
    shutdown: &mut watch::Receiver<bool>,
    tick: &mut tokio::time::Interval,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown_requested(shutdown) => true,
        _ = tick.tick() => false,
    }
}

// ---------------------------------------------------------------------------------------------
// One connection attempt
// ---------------------------------------------------------------------------------------------

enum ConnectEnd {
    Shutdown,
    ConfigChanged,
    TokenChanged,
    Terminal {
        phase: BridgePhase,
        reason: &'static str,
    },
    Retry {
        reason: &'static str,
        online: bool,
    },
}

impl ConnectEnd {
    fn retry(reason: &'static str, online: bool) -> Self {
        Self::Retry { reason, online }
    }

    fn terminal(phase: BridgePhase, reason: &'static str) -> Self {
        Self::Terminal { phase, reason }
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    config: &DeviceBridgeConfig,
    http: &reqwest::Client,
    audience: &str,
    identity: &DeviceIdentity,
    workspace: Option<&Arc<WorkspaceFs>>,
    capabilities: &[String],
    token: &str,
    shutdown: &mut watch::Receiver<bool>,
    reporter: &mut Reporter,
    fingerprint: Option<&ConfigFingerprint>,
) -> ConnectEnd {
    // 1. One-time ticket request. The session token is sent only as a Bearer header; the device
    //    never logs it or the returned ticket.
    let issued_at = identity::now_unix_ms();
    let nonce = match identity::random_nonce() {
        Ok(nonce) => nonce,
        Err(error) => {
            return ConnectEnd::terminal(
                BridgePhase::Failed {
                    reason: "identity_random_failed",
                },
                error.class(),
            );
        }
    };
    let body = match identity.build_ticket_request(issued_at, &nonce) {
        Ok(body) => body,
        Err(error) => {
            return ConnectEnd::terminal(
                BridgePhase::Failed {
                    reason: "identity_sign_failed",
                },
                error.class(),
            );
        }
    };
    let Ok(body) = serde_json::to_vec(&body) else {
        return ConnectEnd::terminal(
            BridgePhase::Failed {
                reason: "identity_sign_failed",
            },
            "device_ticket_encode_failed",
        );
    };
    let ticket_url = format!("{audience}{DEVICE_TICKET_PATH}");
    let request = http
        .post(ticket_url)
        .bearer_auth(token)
        .header(CONTENT_TYPE, "application/json")
        .body(body);
    let response = tokio::select! {
        biased;
        _ = shutdown_requested(shutdown) => return ConnectEnd::Shutdown,
        response = tokio::time::timeout(config.tuning.ticket_timeout, request.send()) => response,
    };
    let response = match response {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            return ConnectEnd::retry(
                if error.is_timeout() {
                    "device_ticket_timeout"
                } else if error.is_connect() {
                    "device_ticket_connect_failed"
                } else {
                    "device_ticket_request_failed"
                },
                false,
            );
        }
        Err(_) => return ConnectEnd::retry("device_ticket_timeout", false),
    };
    let status = response.status();
    let Some(bytes) = read_limited(response, TICKET_BODY_LIMIT).await else {
        if status.is_success() {
            return ConnectEnd::terminal(
                BridgePhase::Incompatible,
                "device_ticket_response_too_large",
            );
        }
        return ticket_failure(status, None);
    };
    if !status.is_success() {
        let code = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned));
        return ticket_failure(status, code.as_deref());
    }
    let envelope: TicketEnvelope = match serde_json::from_slice(&bytes) {
        Ok(envelope) => envelope,
        Err(_) => {
            return ConnectEnd::terminal(
                BridgePhase::Incompatible,
                "device_ticket_response_invalid",
            );
        }
    };
    let Some(data) = envelope.data.filter(|_| envelope.success) else {
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ticket_response_invalid");
    };
    if data.protocol != DEVICE_BRIDGE_PROTOCOL_VERSION
        || data.expires_in == 0
        || data.expires_in > 60
        || data.ticket.is_empty()
        || data
            .ticket
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ticket_response_invalid");
    }
    let ticket = data.ticket;

    // 2. WebSocket upgrade. The ticket lives only in the Authorization header together with the
    //    versioned subprotocol; it is never placed in the URL or in any log line.
    let Some(ws_url) = ws_url(audience) else {
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_url_invalid");
    };
    let mut request = match ws_url.as_str().into_client_request() {
        Ok(request) => request,
        Err(_) => return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_url_invalid"),
    };
    let Ok(authorization) = HeaderValue::from_str(&format!("Bearer {ticket}")) else {
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_authorization_invalid");
    };
    drop(ticket);
    request.headers_mut().insert(AUTHORIZATION, authorization);
    request.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(DEVICE_WS_SUBPROTOCOL),
    );
    let connected = tokio::select! {
        biased;
        _ = shutdown_requested(shutdown) => return ConnectEnd::Shutdown,
        connected = tokio::time::timeout(config.tuning.ws_connect_timeout, tokio_tungstenite::connect_async(request)) => connected,
    };
    let (mut socket, response) = match connected {
        Ok(Ok(connected)) => connected,
        Ok(Err(error)) => return ws_connect_failure(error),
        Err(_) => return ConnectEnd::retry("device_ws_connect_timeout", false),
    };
    let selected_protocol = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok());
    if selected_protocol != Some(DEVICE_WS_SUBPROTOCOL) {
        close_socket(&mut socket).await;
        return ConnectEnd::terminal(
            BridgePhase::Incompatible,
            "device_ws_subprotocol_not_selected",
        );
    }

    // 3. hello -> ready handshake. Nothing else is accepted before `hello`.
    let hello = match wait_for_hello(
        &mut socket,
        config.tuning.ready_timeout.max(DEVICE_READY_TIMEOUT),
        shutdown,
    )
    .await
    {
        Ok(Some(hello)) => hello,
        Ok(None) => {
            return ConnectEnd::terminal(BridgePhase::Incompatible, "device_hello_invalid");
        }
        Err(end) => return end,
    };
    if hello.v != DEVICE_BRIDGE_PROTOCOL_VERSION
        || hello.protocol != DEVICE_BRIDGE_PROTOCOL_VERSION
        || hello.frame_type != "hello"
        || hello.device_id != identity.device_id()
        || hello.project_id.is_some()
    {
        close_socket(&mut socket).await;
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_hello_mismatch");
    }
    if hello.max_message_bytes < 64 * 1024 {
        close_socket(&mut socket).await;
        return ConnectEnd::terminal(
            BridgePhase::Incompatible,
            "device_hello_message_limit_invalid",
        );
    }
    let heartbeat_ms = hello
        .heartbeat_ms
        .clamp(DEVICE_HEARTBEAT_MIN_MS, DEVICE_HEARTBEAT_MAX_MS);
    let heartbeat = Duration::from_millis(heartbeat_ms);
    let read_timeout = Duration::from_millis(heartbeat_ms.saturating_mul(3));
    let max_outbound = usize::try_from(hello.max_message_bytes)
        .unwrap_or(usize::MAX)
        .min(usize::try_from(DEVICE_MAX_MESSAGE_BYTES).unwrap_or(usize::MAX));

    let cua = if capabilities.iter().any(|cap| cap == OP_CUA_LIST) {
        Some(json!({ "version": chiron_engine::cua::CUA_DRIVER_VERSION }))
    } else {
        None
    };
    let ready = DeviceReadyFrame {
        v: DEVICE_BRIDGE_PROTOCOL_VERSION,
        frame_type: "ready".to_owned(),
        protocol: DEVICE_BRIDGE_PROTOCOL_VERSION,
        device_id: identity.device_id().to_owned(),
        project_id: None,
        client_version: format!("V{}", env!("CARGO_PKG_VERSION")),
        capabilities: capabilities.to_vec(),
        cua,
    };
    let Ok(ready_text) = serde_json::to_string(&ready) else {
        close_socket(&mut socket).await;
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ready_encode_failed");
    };
    if ready_text.len() > max_outbound {
        close_socket(&mut socket).await;
        return ConnectEnd::terminal(BridgePhase::Incompatible, "device_ready_too_large");
    }
    if socket.send(Message::Text(ready_text.into())).await.is_err() {
        return ConnectEnd::retry("device_ws_send_failed", false);
    }
    reporter.online(capabilities.to_vec());

    let token_digest = sha256_hex(token.as_bytes());
    run_connection(
        config,
        socket,
        shutdown,
        token,
        audience,
        identity.device_id(),
        token_digest,
        workspace.cloned(),
        heartbeat,
        read_timeout,
        max_outbound,
        fingerprint,
    )
    .await
}

fn ticket_failure(status: StatusCode, code: Option<&str>) -> ConnectEnd {
    match code {
        Some("device_revoked") => {
            return ConnectEnd::terminal(BridgePhase::Revoked, "device_revoked");
        }
        Some("device_key_mismatch") => {
            return ConnectEnd::terminal(BridgePhase::Unauthorized, "device_key_mismatch");
        }
        _ => {}
    }
    match status.as_u16() {
        401 => ConnectEnd::terminal(BridgePhase::Unauthorized, "device_ticket_unauthorized"),
        403 => ConnectEnd::terminal(BridgePhase::Unauthorized, "device_ticket_forbidden"),
        400 => ConnectEnd::terminal(BridgePhase::Incompatible, "device_ticket_bad_request"),
        404 | 405 | 501 => ConnectEnd::terminal(
            BridgePhase::Incompatible,
            "device_bridge_endpoint_unavailable",
        ),
        408 => ConnectEnd::retry("device_ticket_timeout", false),
        429 => ConnectEnd::retry("device_ticket_rate_limited", false),
        status if status >= 500 => ConnectEnd::retry("device_ticket_server_error", false),
        _ => ConnectEnd::terminal(BridgePhase::Incompatible, "device_ticket_rejected"),
    }
}

fn ws_connect_failure(error: tokio_tungstenite::tungstenite::Error) -> ConnectEnd {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match error {
        WsError::Http(response) => match response.status().as_u16() {
            401 | 403 => ConnectEnd::terminal(BridgePhase::Unauthorized, "device_ws_unauthorized"),
            400 | 404 | 405 => {
                ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_handshake_rejected")
            }
            408 => ConnectEnd::retry("device_ws_connect_timeout", false),
            429 => ConnectEnd::retry("device_ws_rate_limited", false),
            status if status >= 500 => ConnectEnd::retry("device_ws_server_error", false),
            _ => ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_handshake_failed"),
        },
        WsError::Io(_) => ConnectEnd::retry("device_ws_connect_io", false),
        WsError::Tls(_) => ConnectEnd::retry("device_ws_tls_error", false),
        WsError::Url(_) | WsError::HttpFormat(_) => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_url_invalid")
        }
        _ => ConnectEnd::retry("device_ws_handshake_failed", false),
    }
}

fn ws_read_failure(error: tokio_tungstenite::tungstenite::Error, online: bool) -> ConnectEnd {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match error {
        WsError::Protocol(_) | WsError::Capacity(_) | WsError::AttackAttempt => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_protocol_error")
        }
        WsError::Tls(_) => ConnectEnd::retry("device_ws_tls_error", online),
        _ => ConnectEnd::retry("device_ws_connection_lost", online),
    }
}

fn ws_url(audience: &str) -> Option<String> {
    let mut url = url::Url::parse(audience).ok()?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    url.set_path(super::protocol::DEVICE_WS_PATH);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

async fn read_limited(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Some(body),
            Err(_) => return None,
        }
    }
}

async fn close_socket(socket: &mut WsSocket) {
    let _ = tokio::time::timeout(Duration::from_millis(250), socket.close(None)).await;
}

/// Wait for the server's `hello`. Returns `Ok(None)` for a malformed hello, `Err` for a
/// terminal/retry connection outcome.
async fn wait_for_hello(
    socket: &mut WsSocket,
    timeout: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<DeviceHelloFrame>, ConnectEnd> {
    let deadline = tokio::time::sleep_until(tokio::time::Instant::now() + timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            _ = shutdown_requested(shutdown) => {
                close_socket(socket).await;
                return Err(ConnectEnd::Shutdown);
            }
            _ = &mut deadline => {
                close_socket(socket).await;
                return Err(ConnectEnd::retry("device_hello_timeout", false));
            }
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let hello = serde_json::from_str::<DeviceHelloFrame>(text.as_str()).ok();
                        return Ok(hello);
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            return Err(ConnectEnd::retry("device_ws_send_failed", false));
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|frame| u16::from(frame.code));
                        return Err(close_outcome(code, false));
                    }
                    Some(Ok(Message::Binary(_))) => {
                        close_socket(socket).await;
                        return Err(ConnectEnd::terminal(
                            BridgePhase::Incompatible,
                            "device_ws_binary_frame",
                        ));
                    }
                    Some(Err(error)) => return Err(ws_read_failure(error, false)),
                    None => return Err(ConnectEnd::retry("device_ws_closed", false)),
                }
            }
        }
    }
}

fn close_outcome(code: Option<u16>, online: bool) -> ConnectEnd {
    match code {
        Some(WS_CLOSE_TOKEN_REVOKED) => {
            ConnectEnd::terminal(BridgePhase::Unauthorized, "device_session_token_revoked")
        }
        Some(WS_CLOSE_DEVICE_REVOKED) => {
            ConnectEnd::terminal(BridgePhase::Revoked, "device_revoked")
        }
        Some(WS_CLOSE_PROTOCOL_ERROR) => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_protocol_error")
        }
        Some(WS_CLOSE_READY_TIMEOUT) => ConnectEnd::retry("device_ready_timeout", online),
        Some(WS_CLOSE_REPLACED) => {
            ConnectEnd::terminal(BridgePhase::Replaced, "device_connection_replaced")
        }
        Some(1008) => ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_policy_violation"),
        Some(1009) => ConnectEnd::retry("device_ws_message_too_large", online),
        Some(1010) => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_extension_required")
        }
        Some(1003) => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_unsupported_frame")
        }
        Some(code) if code >= 4000 => {
            ConnectEnd::terminal(BridgePhase::Incompatible, "device_ws_unknown_close_code")
        }
        _ => ConnectEnd::retry("device_ws_closed", online),
    }
}

// ---------------------------------------------------------------------------------------------
// Authenticated connection loop
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct OperationContext {
    cua: Arc<dyn CuaExecutor>,
    workspace: Option<Arc<WorkspaceFs>>,
    audience: String,
    device_id: String,
    token_digest: String,
    cua_lock: Arc<AsyncMutex<()>>,
    fs_semaphore: Arc<Semaphore>,
    out_tx: mpsc::UnboundedSender<TaskOutcome>,
    max_outbound_bytes: usize,
}

struct TaskOutcome {
    id: String,
    op: String,
    outcome: Result<Value, DeviceOpError>,
}

async fn run_connection(
    config: &DeviceBridgeConfig,
    mut socket: WsSocket,
    shutdown: &mut watch::Receiver<bool>,
    token: &str,
    audience: &str,
    device_id: &str,
    token_digest: String,
    workspace: Option<Arc<WorkspaceFs>>,
    heartbeat: Duration,
    read_timeout: Duration,
    max_outbound_bytes: usize,
    fingerprint: Option<&ConfigFingerprint>,
) -> ConnectEnd {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<TaskOutcome>();
    let mut active: HashMap<String, chiron_engine::CancelHandle> = HashMap::new();
    let mut suppressed: HashSet<String> = HashSet::new();
    let mut tasks: JoinSet<()> = JoinSet::new();
    let operation = OperationContext {
        cua: Arc::clone(&config.cua),
        workspace,
        audience: audience.to_owned(),
        device_id: device_id.to_owned(),
        token_digest,
        cua_lock: Arc::new(AsyncMutex::new(())),
        fs_semaphore: Arc::new(Semaphore::new(8)),
        out_tx: out_tx.clone(),
        max_outbound_bytes,
    };
    let mut ping_tick = tokio::time::interval(heartbeat);
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_tick.tick().await;
    let mut token_tick = tokio::time::interval(config.tuning.token_poll);
    token_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    token_tick.tick().await;
    let mut last_inbound = tokio::time::Instant::now();

    let end = loop {
        let read_deadline = tokio::time::sleep_until(last_inbound + read_timeout);
        tokio::pin!(read_deadline);
        tokio::select! {
            biased;
            _ = shutdown_requested(shutdown) => {
                close_socket(&mut socket).await;
                break ConnectEnd::Shutdown;
            }
            _ = token_tick.tick() => {
                if config_changed(config.config_path.as_deref(), fingerprint) {
                    close_socket(&mut socket).await;
                    break ConnectEnd::ConfigChanged;
                }
                match config.token_source.load() {
                    Ok(Some(current)) if current == token => {}
                    _ => {
                        close_socket(&mut socket).await;
                        break ConnectEnd::TokenChanged;
                    }
                }
            }
            _ = ping_tick.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break ConnectEnd::retry("device_ws_send_failed", true);
                }
            }
            _ = &mut read_deadline => {
                break ConnectEnd::retry("device_heartbeat_timeout", true);
            }
            outcome = out_rx.recv() => {
                while tasks.try_join_next().is_some() {}
                let Some(TaskOutcome { id, op, outcome }) = outcome else {
                    continue;
                };
                active.remove(&id);
                if suppressed.remove(&id) {
                    continue;
                }
                if send_outcome(&mut socket, &id, &op, outcome, max_outbound_bytes)
                    .await
                    .is_err()
                {
                    break ConnectEnd::retry("device_ws_send_failed", true);
                }
            }
            incoming = socket.next() => {
                last_inbound = tokio::time::Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        handle_text_frame(
                            text.as_str(),
                            &operation,
                            &mut active,
                            &mut suppressed,
                            &mut tasks,
                            &mut socket,
                            max_outbound_bytes,
                        )
                        .await;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break ConnectEnd::retry("device_ws_send_failed", true);
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        let code = frame.as_ref().map(|frame| u16::from(frame.code));
                        break close_outcome(code, true);
                    }
                    Some(Ok(Message::Binary(_))) => {
                        debug!("device bridge ignored a binary websocket frame");
                    }
                    Some(Err(error)) => break ws_read_failure(error, true),
                    None => break ConnectEnd::retry("device_ws_closed", true),
                }
            }
        }
    };

    drain_operations(active, tasks).await;
    end
}

/// Cancel and (briefly) let in-flight operations observe cancellation before aborting them.
/// Nothing from this connection is ever resent on the next one.
async fn drain_operations(
    mut active: HashMap<String, chiron_engine::CancelHandle>,
    mut tasks: JoinSet<()>,
) {
    for (_, handle) in active.drain() {
        handle.cancel();
    }
    let grace = tokio::time::sleep(TASKS_SHUTDOWN_GRACE);
    tokio::pin!(grace);
    loop {
        tokio::select! {
            biased;
            _ = &mut grace => break,
            joined = tasks.join_next() => {
                if joined.is_none() {
                    break;
                }
            }
        }
    }
    tasks.abort_all();
}

#[allow(clippy::too_many_arguments)]
async fn handle_text_frame(
    text: &str,
    operation: &OperationContext,
    active: &mut HashMap<String, chiron_engine::CancelHandle>,
    suppressed: &mut HashSet<String>,
    tasks: &mut JoinSet<()>,
    socket: &mut WsSocket,
    max_outbound_bytes: usize,
) {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        debug!("device bridge ignored a non-JSON frame");
        return;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("request") => {
            let frame = match serde_json::from_value::<DeviceRequestFrame>(value) {
                Ok(frame) if frame.is_valid() => frame,
                _ => {
                    debug!("device bridge ignored a malformed request frame");
                    return;
                }
            };
            if active.contains_key(&frame.id) {
                debug!("device bridge ignored a duplicate in-flight request id");
                return;
            }
            if !frame.is_fs() && !frame.is_cua() {
                let _ = send_outcome(
                    socket,
                    &frame.id,
                    &frame.op,
                    Err(DeviceOpError::op_unsupported()),
                    max_outbound_bytes,
                )
                .await;
                return;
            }
            spawn_operation(operation, frame, active, tasks, suppressed);
            while tasks.try_join_next().is_some() {}
        }
        Some("cancel") => {
            let cancel = match serde_json::from_value::<DeviceCancelFrame>(value) {
                Ok(cancel) if cancel.is_valid() => cancel,
                _ => {
                    debug!("device bridge ignored a malformed cancel frame");
                    return;
                }
            };
            if let Some(handle) = active.remove(&cancel.id) {
                // Suppress the (possibly already queued) late response for this id.
                suppressed.insert(cancel.id);
                handle.cancel();
            }
        }
        _ => debug!("device bridge ignored an unexpected frame"),
    }
}

fn spawn_operation(
    operation: &OperationContext,
    frame: DeviceRequestFrame,
    active: &mut HashMap<String, chiron_engine::CancelHandle>,
    tasks: &mut JoinSet<()>,
    suppressed: &mut HashSet<String>,
) {
    let id = frame.id.clone();
    if suppressed.contains(&id) {
        debug!("device bridge ignored a request id that was already cancelled");
        return;
    }
    let cancel = chiron_engine::CancelHandle::new();
    active.insert(id.clone(), cancel.clone());
    let context = operation.clone();
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(frame.deadline_ms.clamp(1, OPERATION_DEADLINE_MS_CAP));
    tasks.spawn(async move {
        let op = frame.op.clone();
        let outcome = if frame.is_fs() {
            run_fs_operation(&context, frame, cancel, deadline).await
        } else {
            run_cua_operation(&context, frame, cancel, deadline).await
        };
        let _ = context.out_tx.send(TaskOutcome { id, op, outcome });
    });
}

async fn send_outcome(
    socket: &mut WsSocket,
    id: &str,
    op: &str,
    outcome: Result<Value, DeviceOpError>,
    max_outbound_bytes: usize,
) -> Result<(), ()> {
    let (ok, result, error) = match outcome {
        Ok(result) => (true, Some(result), None),
        Err(error) => (
            false,
            None,
            Some(DeviceBridgeError {
                code: error.code.to_owned(),
                message: error.message.to_owned(),
            }),
        ),
    };
    let frame = DeviceResponseFrame {
        v: DEVICE_BRIDGE_PROTOCOL_VERSION,
        frame_type: "response".to_owned(),
        id: id.to_owned(),
        ok,
        result,
        error,
    };
    let Ok(mut text) = serde_json::to_string(&frame) else {
        return Err(());
    };
    if text.len() > max_outbound_bytes {
        // Only possible with a server advertising a message limit smaller than v2's 1 MiB.
        let error = if op.starts_with("fs.") {
            DeviceOpError::new("fs.too_large", "file exceeds the requested size limit")
        } else {
            DeviceOpError::cua_result_unknown()
        };
        let frame = DeviceResponseFrame {
            v: DEVICE_BRIDGE_PROTOCOL_VERSION,
            frame_type: "response".to_owned(),
            id: id.to_owned(),
            ok: false,
            result: None,
            error: Some(DeviceBridgeError {
                code: error.code.to_owned(),
                message: error.message.to_owned(),
            }),
        };
        text = serde_json::to_string(&frame).map_err(|_| ())?;
        if text.len() > max_outbound_bytes {
            return Err(());
        }
    }
    socket
        .send(Message::Text(text.into()))
        .await
        .map_err(|_| ())
}

async fn run_fs_operation(
    context: &OperationContext,
    frame: DeviceRequestFrame,
    cancel: chiron_engine::CancelHandle,
    deadline: tokio::time::Instant,
) -> Result<Value, DeviceOpError> {
    let Some(workspace) = context.workspace.clone() else {
        return Err(DeviceOpError::new(
            "fs.outside_root",
            "path is outside the approved root",
        ));
    };
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DeviceOpError::new("fs.denied", "the device denied access to this path")),
        _ = &mut sleep => return Err(DeviceOpError::device_timeout()),
        permit = Arc::clone(&context.fs_semaphore).acquire_owned() => {
            permit.map_err(|_| DeviceOpError::new("fs.denied", "the device denied access to this path"))?
        }
    };
    let root_id = frame.root_id;
    let op = frame.op;
    let params = frame.params;
    let join = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        workspace.execute(root_id.as_deref(), &op, &params)
    });
    tokio::pin!(join);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(DeviceOpError::new("fs.denied", "the device denied access to this path")),
        _ = &mut sleep => Err(DeviceOpError::device_timeout()),
        result = &mut join => match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(DeviceOpError::new(error.code, error.message)),
            Err(_) => Err(DeviceOpError::new("fs.denied", "the device denied access to this path")),
        },
    }
}

enum CuaJob {
    List,
    Call(DeviceCuaCall),
}

fn invalid_operation() -> DeviceOpError {
    DeviceOpError::new("device.invalid_request", "invalid device operation request")
}

fn parse_cua_request(
    context: &OperationContext,
    frame: &DeviceRequestFrame,
) -> Result<(CuaJob, DeviceCuaContext), DeviceOpError> {
    let params = frame.params.as_object().ok_or_else(invalid_operation)?;
    let cua_context = DeviceCuaContext {
        audience: context.audience.clone(),
        device_id: context.device_id.clone(),
        project_id: frame.project_id.clone(),
        token_digest: context.token_digest.clone(),
    };
    if frame.op == OP_CUA_LIST {
        return Ok((CuaJob::List, cua_context));
    }
    let tool = match params.get("tool").and_then(Value::as_str) {
        Some(tool)
            if !tool.is_empty()
                && tool.chars().count() <= DEVICE_CUA_TOOL_MAX_CHARS
                && !tool.chars().any(char::is_control) =>
        {
            tool
        }
        _ => return Err(invalid_operation()),
    };
    let arguments = params
        .get("arguments")
        .and_then(Value::as_object)
        .ok_or_else(invalid_operation)?;
    let arguments_value = Value::Object(arguments.clone());
    if canonical_json_string(&arguments_value).len() > DEVICE_CUA_ARGUMENTS_MAX_BYTES {
        return Err(invalid_operation());
    }
    let hash = arguments_sha256(&arguments_value);
    // The server's approval/consent context is only a request for the device's own approval:
    // it must be complete and bound to this exact tool and argument hash. It never grants
    // permission by itself; the local executor still asks its own ConsentGate/prompt.
    let consent = params
        .get("consent")
        .and_then(Value::as_object)
        .ok_or_else(DeviceOpError::cua_consent_denied)?;
    let consent_matches = consent.get("required").and_then(Value::as_bool) == Some(true)
        && consent.get("scope").and_then(Value::as_str) == Some("once")
        && consent.get("tool").and_then(Value::as_str) == Some(tool)
        && consent.get("arguments_sha256").and_then(Value::as_str) == Some(hash.as_str());
    if !consent_matches {
        return Err(DeviceOpError::cua_consent_denied());
    }
    Ok((
        CuaJob::Call(DeviceCuaCall {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            arguments_sha256: hash,
        }),
        cua_context,
    ))
}

async fn run_cua_operation(
    context: &OperationContext,
    frame: DeviceRequestFrame,
    cancel: chiron_engine::CancelHandle,
    deadline: tokio::time::Instant,
) -> Result<Value, DeviceOpError> {
    let (job, cua_context) = parse_cua_request(context, &frame)?;
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    // CUA list/call are serialized locally as well as by the server (max one in flight).
    let _guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DeviceOpError::cua_result_unknown()),
        _ = &mut sleep => return Err(DeviceOpError::cua_timeout()),
        guard = context.cua_lock.lock() => guard,
    };
    match job {
        CuaJob::List => {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(DeviceOpError::cua_result_unknown()),
                _ = &mut sleep => Err(DeviceOpError::cua_timeout()),
                result = context.cua.list(cua_context) => {
                    result.map(|tools| json!({ "tools": tools }))
                },
            }
        }
        CuaJob::Call(request) => {
            // On deadline, cancel the local call through the engine's CancelHandle and let the
            // executor observe cancellation (so a real driver can abort); report cua.timeout.
            let deadline_hit = Arc::new(AtomicBool::new(false));
            let timer = {
                let deadline_hit = Arc::clone(&deadline_hit);
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    tokio::time::sleep_until(deadline).await;
                    deadline_hit.store(true, Ordering::SeqCst);
                    cancel.cancel();
                })
            };
            let result = context.cua.call(cua_context, request, &cancel).await;
            timer.abort();
            if result.is_err() && deadline_hit.load(Ordering::SeqCst) {
                Err(DeviceOpError::cua_timeout())
            } else {
                result
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_exponential_capped_and_reset_by_success() {
        let mut backoff = Backoff::new(Duration::from_secs(3), Duration::from_secs(30), 0);
        let delays: Vec<u64> = (0..7)
            .map(|_| backoff.next_delay().1.as_millis() as u64)
            .collect();
        assert_eq!(
            delays,
            [3_000, 6_000, 12_000, 24_000, 30_000, 30_000, 30_000]
        );
        let (attempt, _) = backoff.next_delay();
        assert_eq!(attempt, 8);
        backoff.reset();
        assert_eq!(backoff.failures(), 0);
        assert_eq!(backoff.next_delay().0, 1);
    }

    #[test]
    fn backoff_jitter_stays_within_twenty_percent_and_within_cap() {
        let mut backoff = Backoff::new(Duration::from_secs(10), Duration::from_secs(15), 20);
        for _ in 0..200 {
            let (_, delay) = backoff.next_delay();
            let ms = delay.as_millis() as u64;
            // First failures: 10s ±20% capped at 15s; later failures cap at 15s.
            assert!(ms <= 15_000, "delay {ms} must not exceed cap");
            assert!(ms >= 10_000 * 80 / 100, "delay {ms} below -20% jitter");
        }
    }

    #[test]
    fn advertised_capabilities_are_truthful_for_workspace_and_cua_availability() {
        assert_eq!(
            advertised_capabilities(true, true),
            ["fs.list", "fs.read", "cua.list", "cua.call"]
        );
        assert_eq!(advertised_capabilities(true, false), ["fs.list", "fs.read"]);
        assert_eq!(
            advertised_capabilities(false, true),
            ["cua.list", "cua.call"]
        );
        assert!(advertised_capabilities(false, false).is_empty());
    }

    #[test]
    fn websocket_url_is_derived_from_the_canonical_audience_without_query() {
        assert_eq!(
            ws_url("https://team.example.test").as_deref(),
            Some("wss://team.example.test/ws/device-fs")
        );
        assert_eq!(
            ws_url("http://127.0.0.1:8080").as_deref(),
            Some("ws://127.0.0.1:8080/ws/device-fs")
        );
        assert_eq!(ws_url("ftp://example.test"), None);
        let url = ws_url("https://team.example.test").unwrap();
        assert!(!url.contains('?') && !url.contains('#'));
    }

    #[test]
    fn config_change_watch_detects_edits_and_disappearance() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, b"{}").expect("seed");
        let baseline = config_fingerprint(&path).expect("fingerprint");
        assert!(!config_changed(Some(&path), Some(&baseline)));
        fs::write(&path, b"{\"changed\":true}").expect("edit");
        assert!(config_changed(Some(&path), Some(&baseline)));
        fs::remove_file(&path).expect("remove");
        assert!(config_changed(Some(&path), Some(&baseline)));
        assert!(!config_changed(None, Some(&baseline)));
        assert!(!config_changed(Some(&path), None));
    }

    #[test]
    fn ticket_and_ws_statuses_classify_terminal_and_retryable_failures() {
        let end = ticket_failure(StatusCode::UNAUTHORIZED, Some("device_revoked"));
        assert!(matches!(
            end,
            ConnectEnd::Terminal {
                phase: BridgePhase::Revoked,
                ..
            }
        ));
        let end = ticket_failure(StatusCode::UNAUTHORIZED, None);
        assert!(matches!(
            end,
            ConnectEnd::Terminal {
                phase: BridgePhase::Unauthorized,
                ..
            }
        ));
        let end = ticket_failure(StatusCode::UNAUTHORIZED, Some("device_key_mismatch"));
        assert!(matches!(
            end,
            ConnectEnd::Terminal {
                phase: BridgePhase::Unauthorized,
                ..
            }
        ));
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::REQUEST_TIMEOUT,
        ] {
            assert!(matches!(
                ticket_failure(status, None),
                ConnectEnd::Retry { online: false, .. }
            ));
        }
        assert!(matches!(
            ticket_failure(StatusCode::NOT_FOUND, None),
            ConnectEnd::Terminal {
                phase: BridgePhase::Incompatible,
                ..
            }
        ));
        assert!(matches!(
            close_outcome(Some(4403), true),
            ConnectEnd::Terminal {
                phase: BridgePhase::Revoked,
                ..
            }
        ));
        assert!(matches!(
            close_outcome(Some(4401), true),
            ConnectEnd::Terminal {
                phase: BridgePhase::Unauthorized,
                ..
            }
        ));
        assert!(matches!(
            close_outcome(Some(4409), true),
            ConnectEnd::Terminal {
                phase: BridgePhase::Replaced,
                ..
            }
        ));
        assert!(matches!(
            close_outcome(Some(4400), true),
            ConnectEnd::Terminal {
                phase: BridgePhase::Incompatible,
                ..
            }
        ));
        assert!(matches!(
            close_outcome(Some(4408), false),
            ConnectEnd::Retry { online: false, .. }
        ));
        assert!(matches!(
            close_outcome(Some(1000), true),
            ConnectEnd::Retry { online: true, .. }
        ));
        assert!(matches!(
            close_outcome(None, true),
            ConnectEnd::Retry { online: true, .. }
        ));
    }
}
