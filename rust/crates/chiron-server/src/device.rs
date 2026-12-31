//! Server-side device-bridge runtime: proof verification, one-time tickets, the
//! single-connection-per-device hub, and the request/response operation dispatcher.
//!
//! This module is intentionally free of HTTP/WebSocket types so the protocol checks and hub
//! semantics can be unit-tested directly. `http.rs` wires it to the Axum routes; the shared
//! [`chiron_store::SqliteStore`] persists device bindings and proof-nonce hashes via
//! `chiron-store`'s `bind_device` / `consume_proof_nonce` APIs.
//!
//! Scope and limits of this slice:
//! - **Single instance only.** Tickets and live connections live in process memory. A second
//!   server replica has its own ticket table and hub, so multi-replica tickets/connections are
//!   not supported (the design defers them).
//! - **Operation dispatch.** [`DeviceService::dispatch`] mints a fresh 128-bit request id,
//!   validates the per-connection project binding, applies per-kind concurrency slots (CUA
//!   operations are serialized per device; file operations share a bounded pool), writes a
//!   `request` frame through the connection's own command channel, and waits for the matching
//!   `response` frame with the operation deadline. Waiters live in a per-connection pending
//!   table: a response only completes a request on the connection that received it, a late or
//!   unknown id is ignored, and disconnect/replacement/revocation/protocol-error fail every
//!   in-flight request instead of replaying it. Timeout or caller drop removes the waiter and
//!   asks the device to `cancel` the request; the result stays unknown and is never retried.
//! - **No server-side file or CUA execution.** The server never reads local files and never
//!   launches cua-driver; operations are opaque relays constrained by the contract in
//!   [`crate::device_contract`].
//! - **Tickets** are 256-bit CSPRNG values (`getrandom`), stored only by SHA-256 hash, bound to
//!   tenant, user, device, optional project, canonical audience, bound key id, and the issuing
//!   session-token digest, expire at most 60 seconds after issuance, and are removed on first
//!   consumption attempt.
//! - **Proof nonces** are consumed in SQLite globally (see `SqliteStore::consume_proof_nonce`),
//!   so replayed proofs are rejected across restarts and across users.
//! - **Token revocation** is checked through [`AuthStore::is_token_digest_active`]; the WS
//!   loop checks it on each heartbeat tick. Device revocation additionally pushes an immediate
//!   hub command from the revoke handler.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chiron_store::{DeviceRecord, SqliteStore};
use ring::signature::{ED25519, UnparsedPublicKey};
#[cfg(test)]
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, mpsc, oneshot};
use url::Url;

use crate::device_contract::{
    DEVICE_CUA_MAX_IN_FLIGHT, DEVICE_ERROR_BUSY, DEVICE_ERROR_CONNECTION_LOST,
    DEVICE_ERROR_INTERNAL, DEVICE_ERROR_INVALID_REQUEST, DEVICE_ERROR_OFFLINE,
    DEVICE_ERROR_PAYLOAD_TOO_LARGE, DEVICE_ERROR_PROJECT_MISMATCH, DEVICE_ERROR_PROTOCOL,
    DEVICE_ERROR_REPLACED, DEVICE_ERROR_REVOKED, DEVICE_ERROR_TIMEOUT, DEVICE_FS_MAX_CONCURRENCY,
    DEVICE_ID_MAX_CHARS, DEVICE_MAX_MESSAGE_BYTES, DEVICE_NONCE_MAX_CHARS, DEVICE_NONCE_MIN_CHARS,
    DEVICE_PROOF_VERSION, DEVICE_REQUEST_ID_CHARS, DEVICE_TICKET_RANDOM_BYTES,
    DEVICE_TICKET_TTL_SECS, DeviceCancelFrame, DeviceOp, DeviceProofV2, DeviceReply,
    DeviceRequestFrame, canonical_proof_text, decode_base64, device_key_id, ed25519_raw_from_spki,
    encode_base64, validate_cua_call_result, validate_cua_list_result, validate_fs_list_result,
    validate_fs_read_result,
};

/// Runtime tuning for the device bridge. Production uses [`Default`] (the design's 30 s
/// heartbeat / 90 s read timeout / 60 s ticket ceiling / 300 s proof window). Tests and
/// embeddings may shorten timings via [`crate::ServerOptions`].
#[derive(Debug, Clone)]
pub struct DeviceBridgeOptions {
    /// Ticket lifetime, at most 60 s.
    pub ticket_ttl: Duration,
    /// Accepted `issued_at` clock skew in either direction.
    pub proof_max_skew: Duration,
    /// Interval between server WebSocket Pings.
    pub heartbeat_interval: Duration,
    /// Maximum inbound inactivity before the server closes the connection.
    pub read_timeout: Duration,
    /// Maximum time after upgrade to receive a valid `ready`.
    pub ready_timeout: Duration,
    /// Deadline for a dispatched `fs.list` request.
    pub fs_list_timeout: Duration,
    /// Deadline for a dispatched `fs.read` request.
    pub fs_read_timeout: Duration,
    /// Deadline for a dispatched `cua.list` request.
    pub cua_list_timeout: Duration,
    /// Deadline for a dispatched `cua.call` request.
    pub cua_call_timeout: Duration,
}

impl Default for DeviceBridgeOptions {
    fn default() -> Self {
        Self {
            ticket_ttl: Duration::from_secs(DEVICE_TICKET_TTL_SECS),
            proof_max_skew: Duration::from_secs(300),
            heartbeat_interval: Duration::from_millis(30_000),
            read_timeout: Duration::from_millis(90_000),
            ready_timeout: Duration::from_millis(10_000),
            fs_list_timeout: Duration::from_secs(15),
            fs_read_timeout: Duration::from_secs(15),
            cua_list_timeout: Duration::from_secs(10),
            cua_call_timeout: Duration::from_secs(60),
        }
    }
}

impl DeviceBridgeOptions {
    /// Validate tunings against hard safety bounds. Invalid options fail server startup.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.ticket_ttl.is_zero()
            || self.ticket_ttl > Duration::from_secs(DEVICE_TICKET_TTL_SECS)
        {
            return Err("device_bridge.ticket_ttl must be within 1ms..=60s");
        }
        if self.proof_max_skew < Duration::from_millis(1)
            || self.proof_max_skew > Duration::from_secs(600)
        {
            return Err("device_bridge.proof_max_skew must be within 1ms..=600s");
        }
        if self.heartbeat_interval < Duration::from_millis(10)
            || self.heartbeat_interval > Duration::from_secs(300)
        {
            return Err("device_bridge.heartbeat_interval must be within 10ms..=300s");
        }
        if self.read_timeout <= self.heartbeat_interval
            || self.read_timeout > Duration::from_secs(3600)
        {
            return Err(
                "device_bridge.read_timeout must be greater than the heartbeat and at most 1h",
            );
        }
        if self.ready_timeout < Duration::from_millis(10)
            || self.ready_timeout > Duration::from_secs(60)
        {
            return Err("device_bridge.ready_timeout must be within 10ms..=60s");
        }
        for (name, timeout) in [
            ("fs_list_timeout", self.fs_list_timeout),
            ("fs_read_timeout", self.fs_read_timeout),
            ("cua_list_timeout", self.cua_list_timeout),
            ("cua_call_timeout", self.cua_call_timeout),
        ] {
            if timeout < Duration::from_millis(10) || timeout > Duration::from_secs(120) {
                return Err(match name {
                    "fs_list_timeout" => "device_bridge.fs_list_timeout must be within 10ms..=120s",
                    "fs_read_timeout" => "device_bridge.fs_read_timeout must be within 10ms..=120s",
                    "cua_list_timeout" => {
                        "device_bridge.cua_list_timeout must be within 10ms..=120s"
                    }
                    _ => "device_bridge.cua_call_timeout must be within 10ms..=120s",
                });
            }
        }
        Ok(())
    }

    /// Heartbeat interval in whole milliseconds (for the `hello` frame).
    pub fn heartbeat_ms(&self) -> u64 {
        u64::try_from(self.heartbeat_interval.as_millis()).unwrap_or(u64::MAX)
    }

    /// Operation deadline configured for `op`.
    pub fn timeout_for(&self, op: DeviceOp) -> Duration {
        match op {
            DeviceOp::FsList => self.fs_list_timeout,
            DeviceOp::FsRead => self.fs_read_timeout,
            DeviceOp::CuaList => self.cua_list_timeout,
            DeviceOp::CuaCall => self.cua_call_timeout,
        }
    }
}

/// Current Unix time in milliseconds. A pre-epoch clock is treated as `0` (fail-closed for
/// freshness checks rather than panicking).
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// Canonicalize a server audience / API base URL: `scheme://host[:port]` with no trailing
/// slash, credentials, path (other than `/`), query, or fragment. Only `http` and `https` are
/// accepted. Returns `None` for anything else.
pub fn canonical_audience(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path();
    if !path.is_empty() && path != "/" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Whether a WebSocket request `Host` header names the same host and effective port as the
/// ticket's canonical audience. Rejects paths, credentials, queries, and fragments in `Host`.
pub fn host_matches_audience(audience: &str, host: &str) -> bool {
    let Some(audience) = canonical_audience(audience) else {
        return false;
    };
    let Ok(audience_url) = Url::parse(&audience) else {
        return false;
    };
    let host = host.trim();
    if host.is_empty()
        || host.contains('/')
        || host.contains('@')
        || host.contains('?')
        || host.contains('#')
    {
        return false;
    }
    let Ok(host_url) = Url::parse(&format!("{}://{host}", audience_url.scheme())) else {
        return false;
    };
    host_url.host_str() == audience_url.host_str()
        && host_url.port_or_known_default() == audience_url.port_or_known_default()
}

/// Identifier rule for `device_id` / `project_id`: 1..=`max` ASCII alphanumerics or `-_.:`.
pub(crate) fn valid_identifier(raw: &str, max: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// Nonce rule: 16..=128 ASCII characters from the same unreserved set, no line breaks.
pub(crate) fn valid_nonce(raw: &str) -> bool {
    (DEVICE_NONCE_MIN_CHARS..=DEVICE_NONCE_MAX_CHARS).contains(&raw.len())
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn valid_key_id(raw: &str) -> bool {
    raw.len() == 32 && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Result of a successfully verified v2 proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProof {
    /// Canonical padded base64 of the SPKI-DER public key (what gets bound / stored).
    pub public_key: String,
    /// Lower-case hex `key_id` computed from the SPKI.
    pub key_id: String,
    /// Proof `issued_at` (Unix milliseconds).
    pub issued_at: i64,
    /// Single-use proof nonce.
    pub nonce: String,
}

/// Verify an Ed25519 v2 ownership proof.
///
/// All failure variants intentionally collapse to an internal reason string; the HTTP layer
/// maps every `Err` to the same `401 device_proof_invalid` response so callers cannot tell
/// invalid, expired, or replayed proofs apart. `expected_audience` must already be canonical.
/// The signed text uses the canonical audience, not the raw request field.
pub fn verify_device_proof(
    proof: &DeviceProofV2,
    expected_device_id: &str,
    expected_audience: &str,
    now: i64,
    max_skew_ms: i64,
) -> Result<VerifiedProof, &'static str> {
    if proof.version != DEVICE_PROOF_VERSION {
        return Err("proof_version");
    }
    if proof.device_id != expected_device_id
        || !valid_identifier(&proof.device_id, DEVICE_ID_MAX_CHARS)
    {
        return Err("device_id_mismatch");
    }
    if canonical_audience(&proof.audience).as_deref() != Some(expected_audience) {
        return Err("audience_mismatch");
    }
    if proof.issued_at < 0
        || now.saturating_sub(proof.issued_at) > max_skew_ms
        || proof.issued_at.saturating_sub(now) > max_skew_ms
    {
        return Err("issued_at_out_of_window");
    }
    if !valid_nonce(&proof.nonce) {
        return Err("nonce_invalid");
    }
    let spki = decode_base64(&proof.public_key).ok_or("public_key_invalid")?;
    let raw = ed25519_raw_from_spki(&spki).ok_or("public_key_invalid")?;
    let computed_key_id = device_key_id(&spki).ok_or("public_key_invalid")?;
    if !valid_key_id(&proof.key_id) || !proof.key_id.eq_ignore_ascii_case(&computed_key_id) {
        return Err("key_id_mismatch");
    }
    let signature = decode_base64(&proof.signature).ok_or("signature_invalid")?;
    if signature.len() != 64 {
        return Err("signature_invalid");
    }
    let text = canonical_proof_text(
        &proof.device_id,
        expected_audience,
        proof.issued_at,
        &proof.nonce,
    );
    UnparsedPublicKey::new(&ED25519, raw.as_slice())
        .verify(text.as_bytes(), &signature)
        .map_err(|_| "signature_invalid")?;
    Ok(VerifiedProof {
        public_key: encode_base64(&spki),
        key_id: computed_key_id,
        issued_at: proof.issued_at,
        nonce: proof.nonce.clone(),
    })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Mint a fresh 128-bit request id rendered as 32 lower-case hex characters.
fn random_request_id() -> Result<String, DeviceDispatchError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| DeviceDispatchError::Internal)?;
    let mut id = String::with_capacity(DEVICE_REQUEST_ID_CHARS);
    for byte in bytes {
        let _ = write!(&mut id, "{byte:02x}");
    }
    Ok(id)
}

/// Ticket contents kept only in process memory (keyed by the ticket's SHA-256 hash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TicketRecord {
    pub tenant_id: i64,
    pub user_id: String,
    pub device_id: String,
    pub project_id: Option<String>,
    pub audience: String,
    pub key_id: String,
    pub token_digest: String,
    pub expires_at_ms: i64,
}

/// Inputs for issuing a ticket; all values come from the authenticated request and bound
/// device record.
#[derive(Debug, Clone)]
pub(crate) struct TicketClaims {
    pub tenant_id: i64,
    pub user_id: String,
    pub device_id: String,
    pub project_id: Option<String>,
    pub audience: String,
    pub key_id: String,
    pub token_digest: String,
}

/// Freshly issued one-time ticket. `ticket` is returned to the client once and never stored in
/// plaintext or logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IssuedTicket {
    pub ticket: String,
    pub expires_in: u64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TicketStoreError {
    Random,
}

/// Scope key for the single-connection hub: tenant + user + device.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceHubKey {
    /// Tenant id.
    pub tenant_id: i64,
    /// User id.
    pub user_id: String,
    /// Device id.
    pub device_id: String,
}

impl DeviceHubKey {
    /// Construct a hub key for the authenticated scope.
    pub fn new(tenant_id: i64, user_id: impl Into<String>, device_id: impl Into<String>) -> Self {
        Self {
            tenant_id,
            user_id: user_id.into(),
            device_id: device_id.into(),
        }
    }

    /// Construct a hub key from a persisted device record.
    pub fn from_record(record: &DeviceRecord) -> Self {
        Self::new(
            record.tenant_id,
            record.user_id.clone(),
            record.device_id.clone(),
        )
    }
}

/// Commands pushed to a live device connection by the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubCommand {
    /// A newer authenticated connection for the same device took over.
    Replaced,
    /// The device was revoked through the management API.
    DeviceRevoked,
    /// Send one pre-serialized JSON text frame (a request or cancel frame) on this connection.
    Frame(String),
}

struct HubEntry {
    connection_id: u64,
    project_id: Option<String>,
    commands: mpsc::UnboundedSender<HubCommand>,
    pending: PendingTable,
    cua_slots: Arc<Semaphore>,
    fs_slots: Arc<Semaphore>,
}

/// Failure of a server-dispatched device operation, with a stable machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceDispatchError {
    /// No authenticated connection exists for the device.
    Offline,
    /// The device is already running the maximum number of operations of this kind.
    Busy,
    /// The live connection was authenticated for a different project binding.
    ProjectMismatch,
    /// The serialized request does not fit in one bridge message.
    TooLarge,
    /// The server built an invalid operation request (missing/invalid parameters).
    InvalidRequest,
    /// No response arrived before the operation deadline. The result is unknown.
    Timeout,
    /// The connection ended while the request was in flight. The result is unknown.
    ConnectionLost,
    /// A newer connection replaced the one that carried the request. The result is unknown.
    Replaced,
    /// The device was revoked while the request was in flight. The result is unknown.
    Revoked,
    /// The device's response violated the contract.
    Protocol,
    /// The server could not generate a request id.
    Internal,
    /// The device answered with a stable error code.
    Device {
        /// Device-supplied stable code (validated against the contract's code alphabet).
        code: String,
    },
}

impl DeviceDispatchError {
    /// Stable machine-readable code.
    pub fn code(&self) -> &str {
        match self {
            Self::Offline => DEVICE_ERROR_OFFLINE,
            Self::Busy => DEVICE_ERROR_BUSY,
            Self::ProjectMismatch => DEVICE_ERROR_PROJECT_MISMATCH,
            Self::TooLarge => DEVICE_ERROR_PAYLOAD_TOO_LARGE,
            Self::InvalidRequest => DEVICE_ERROR_INVALID_REQUEST,
            Self::Timeout => DEVICE_ERROR_TIMEOUT,
            Self::ConnectionLost => DEVICE_ERROR_CONNECTION_LOST,
            Self::Replaced => DEVICE_ERROR_REPLACED,
            Self::Revoked => DEVICE_ERROR_REVOKED,
            Self::Protocol => DEVICE_ERROR_PROTOCOL,
            Self::Internal => DEVICE_ERROR_INTERNAL,
            Self::Device { code } => code,
        }
    }
}

/// A validated operation the HTTP layer asks the hub to run on one device.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceOperationRequest {
    /// Whitelisted operation.
    pub op: DeviceOp,
    /// Project binding; must equal the live connection's ticket binding.
    pub project_id: Option<String>,
    /// Opaque root id for file operations.
    pub root_id: Option<String>,
    /// Operation-specific JSON object parameters.
    pub params: Value,
}

type DispatchWaiter = oneshot::Sender<Result<Value, DeviceDispatchError>>;

/// Result validator bound to the operation that is waiting for a response.
#[derive(Debug, Clone)]
enum ReplyValidator {
    FsList { path: String, limit: usize },
    FsRead { max_bytes: u64 },
    CuaList,
    CuaCall,
}

impl ReplyValidator {
    fn from_request(request: &DeviceOperationRequest) -> Result<Self, DeviceDispatchError> {
        match request.op {
            DeviceOp::FsList => {
                let path = request
                    .params
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or(".");
                let limit = request
                    .params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::from(
                        crate::device_contract::DEVICE_FS_LIST_DEFAULT_LIMIT,
                    ));
                Ok(Self::FsList {
                    path: path.to_owned(),
                    limit: usize::try_from(limit)
                        .map_err(|_| DeviceDispatchError::InvalidRequest)?,
                })
            }
            DeviceOp::FsRead => {
                let max_bytes = request
                    .params
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .ok_or(DeviceDispatchError::InvalidRequest)?;
                Ok(Self::FsRead { max_bytes })
            }
            DeviceOp::CuaList => Ok(Self::CuaList),
            DeviceOp::CuaCall => Ok(Self::CuaCall),
        }
    }

    fn validate(self, result: &Value) -> Result<Value, DeviceDispatchError> {
        let sanitized = match self {
            Self::FsList { path, limit } => validate_fs_list_result(result, &path, limit),
            Self::FsRead { max_bytes } => validate_fs_read_result(result, max_bytes),
            Self::CuaList => validate_cua_list_result(result),
            Self::CuaCall => validate_cua_call_result(result),
        };
        sanitized.ok_or(DeviceDispatchError::Protocol)
    }
}

#[derive(Default)]
struct PendingInner {
    closed: Option<DeviceDispatchError>,
    waiters: HashMap<String, (ReplyValidator, DispatchWaiter)>,
}

/// Per-connection table of in-flight requests. Cloned via `Arc`; the WebSocket loop, the
/// dispatchers, and the cancel-on-drop guard share it.
#[derive(Clone, Default)]
pub(crate) struct PendingTable {
    inner: Arc<Mutex<PendingInner>>,
}

impl PendingTable {
    fn lock(&self) -> MutexGuard<'_, PendingInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn register(
        &self,
        id: &str,
        validator: ReplyValidator,
        waiter: DispatchWaiter,
    ) -> Result<(), DeviceDispatchError> {
        let mut inner = self.lock();
        if let Some(error) = &inner.closed {
            return Err(error.clone());
        }
        inner.waiters.insert(id.to_owned(), (validator, waiter));
        Ok(())
    }

    fn remove(&self, id: &str) -> bool {
        self.lock().waiters.remove(id).is_some()
    }

    /// Complete the waiter for `id` if it is still pending; late/unknown ids are ignored.
    pub(crate) fn complete(&self, id: &str, reply: DeviceReply) {
        let entry = self.lock().waiters.remove(id);
        let Some((validator, waiter)) = entry else {
            return;
        };
        let outcome = match reply {
            DeviceReply::Error(error) => Err(DeviceDispatchError::Device { code: error.code }),
            DeviceReply::Result(result) => validator.validate(&result),
        };
        let _ = waiter.send(outcome);
    }

    /// Fail every in-flight waiter with `error` and reject any later registration with the first
    /// close reason. Called when the connection loop ends.
    pub(crate) fn fail_all(&self, error: DeviceDispatchError) {
        let waiters = {
            let mut inner = self.lock();
            if inner.closed.is_none() {
                inner.closed = Some(error.clone());
            }
            std::mem::take(&mut inner.waiters)
        };
        for (_, (_, waiter)) in waiters {
            let _ = waiter.send(Err(error.clone()));
        }
    }
}

/// Removes the waiter and asks the device to cancel when a dispatch future ends without a
/// completed response (deadline, caller disconnect, or dropped future). A request that already
/// received a response has been removed from the table, so no cancel is sent for it.
struct PendingGuard {
    pending: PendingTable,
    commands: mpsc::UnboundedSender<HubCommand>,
    id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.pending.remove(&self.id) {
            return;
        }
        if let Ok(text) = serde_json::to_string(&DeviceCancelFrame::new(self.id.clone())) {
            let _ = self.commands.send(HubCommand::Frame(text));
        }
    }
}

/// What `register_connection` hands to the WebSocket loop that owns the connection.
pub(crate) struct ConnectionRegistration {
    pub(crate) connection_id: u64,
    pub(crate) pending: PendingTable,
}

/// Error for server-side callers that need a live device connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceHubError {
    /// The device has no active authenticated bridge connection.
    DeviceOffline,
}

impl DeviceHubError {
    /// Stable machine-readable error code for future server operations.
    pub const fn code(self) -> &'static str {
        match self {
            Self::DeviceOffline => DEVICE_ERROR_OFFLINE,
        }
    }
}

/// Process-local device-bridge state: in-memory ticket table and connection hub.
///
/// Cloned via `Arc` in [`crate::http::ServerState`] (public API is [`crate::Server`]); the
/// maps are protected by short-lived `std::sync::Mutex` critical sections and never held
/// across `.await`.
pub struct DeviceService {
    options: DeviceBridgeOptions,
    tickets: Mutex<HashMap<String, TicketRecord>>,
    hub: Mutex<HashMap<DeviceHubKey, HubEntry>>,
    next_connection_id: AtomicU64,
}

impl DeviceService {
    /// Construct a new empty runtime with validated options.
    pub(crate) fn new(options: DeviceBridgeOptions) -> Self {
        Self {
            options,
            tickets: Mutex::new(HashMap::new()),
            hub: Mutex::new(HashMap::new()),
            next_connection_id: AtomicU64::new(0),
        }
    }

    /// Configured timings.
    pub fn options(&self) -> &DeviceBridgeOptions {
        &self.options
    }

    fn lock_tickets(&self) -> MutexGuard<'_, HashMap<String, TicketRecord>> {
        self.tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_hub(&self) -> MutexGuard<'_, HashMap<DeviceHubKey, HubEntry>> {
        self.hub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Issue a one-time ticket. Only the ticket's SHA-256 hash is retained in memory.
    pub(crate) fn issue_ticket(
        &self,
        claims: TicketClaims,
        now: i64,
    ) -> Result<IssuedTicket, TicketStoreError> {
        let mut random = [0u8; DEVICE_TICKET_RANDOM_BYTES];
        getrandom::fill(&mut random).map_err(|_| TicketStoreError::Random)?;
        let ticket = URL_SAFE_NO_PAD.encode(random);
        let ticket_hash = sha256_hex(ticket.as_bytes());
        let ttl_ms = i64::try_from(self.options.ticket_ttl.as_millis()).unwrap_or(i64::MAX);
        let expires_at_ms = now.saturating_add(ttl_ms.max(1));
        let record = TicketRecord {
            tenant_id: claims.tenant_id,
            user_id: claims.user_id,
            device_id: claims.device_id,
            project_id: claims.project_id,
            audience: claims.audience,
            key_id: claims.key_id,
            token_digest: claims.token_digest,
            expires_at_ms,
        };
        let mut tickets = self.lock_tickets();
        tickets.retain(|_, existing| existing.expires_at_ms > now);
        tickets.insert(ticket_hash, record);
        let ttl_ms = ttl_ms.max(1);
        let expires_in = u64::try_from(ttl_ms.saturating_add(999) / 1000).unwrap_or(60);
        Ok(IssuedTicket {
            ticket,
            expires_in,
            expires_at_ms,
        })
    }

    /// Atomically consume a ticket by value. Returns `None` when the value is unknown, already
    /// consumed, expired, or malformed; callers must not distinguish these cases.
    pub(crate) fn consume_ticket(&self, ticket: &str, now: i64) -> Option<TicketRecord> {
        if ticket.is_empty() || ticket.len() > 256 {
            return None;
        }
        let ticket_hash = sha256_hex(ticket.as_bytes());
        let mut tickets = self.lock_tickets();
        let record = tickets.remove(&ticket_hash)?;
        if record.expires_at_ms <= now {
            return None;
        }
        Some(record)
    }

    /// Remove a just-issued ticket that could not be audited / returned to the caller.
    pub(crate) fn discard_ticket(&self, ticket: &str) {
        let ticket_hash = sha256_hex(ticket.as_bytes());
        self.lock_tickets().remove(&ticket_hash);
    }

    /// Register a fully authenticated connection for `key`, returning this connection's handle
    /// and the command sender of the connection it replaced (if any).
    ///
    /// `project_id` is the ticket's project binding: operations may only be dispatched to this
    /// connection when their `project_id` equals it. The replaced connection must be told to
    /// close; its pending requests are failed by its own loop (or by the closed pending table),
    /// and its cleanup will not remove this newer entry because cleanup is conditional on the
    /// connection id.
    pub(crate) fn register_connection(
        &self,
        key: DeviceHubKey,
        commands: mpsc::UnboundedSender<HubCommand>,
        project_id: Option<String>,
    ) -> (
        ConnectionRegistration,
        Option<mpsc::UnboundedSender<HubCommand>>,
    ) {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed) + 1;
        let pending = PendingTable::default();
        let entry = HubEntry {
            connection_id,
            project_id,
            commands,
            pending: pending.clone(),
            cua_slots: Arc::new(Semaphore::new(DEVICE_CUA_MAX_IN_FLIGHT)),
            fs_slots: Arc::new(Semaphore::new(DEVICE_FS_MAX_CONCURRENCY)),
        };
        let replaced = self.lock_hub().insert(key, entry);
        (
            ConnectionRegistration {
                connection_id,
                pending,
            },
            replaced.map(|entry| entry.commands),
        )
    }

    /// Dispatch one whitelisted operation to the device that currently owns `key`.
    ///
    /// The request id is minted fresh here and the frame is written only to the connection that
    /// is current at the moment of dispatch (the hub lock is held while the pending waiter is
    /// registered and the frame is enqueued, so a concurrent replacement/revocation cannot
    /// redirect the request to another connection). A response completes the waiter only if it
    /// arrives on that same connection with the matching id. On deadline, disconnect,
    /// replacement, revocation, or protocol error the waiter fails; the request is never
    /// retried. On deadline or caller cancellation a best-effort `cancel` frame is sent and the
    /// server-side outcome stays unknown.
    pub async fn dispatch(
        &self,
        key: &DeviceHubKey,
        request: DeviceOperationRequest,
    ) -> Result<Value, DeviceDispatchError> {
        if !request.params.is_object() {
            return Err(DeviceDispatchError::InvalidRequest);
        }
        let timeout = self.options.timeout_for(request.op);
        let timeout_ms =
            u64::try_from(timeout.as_millis()).map_err(|_| DeviceDispatchError::InvalidRequest)?;
        if timeout_ms == 0 {
            return Err(DeviceDispatchError::InvalidRequest);
        }
        let validator = ReplyValidator::from_request(&request)?;
        let id = random_request_id()?;
        let frame = DeviceRequestFrame::new(
            id.clone(),
            request.op,
            timeout_ms,
            request.project_id.clone(),
            request.root_id.clone(),
            request.params.clone(),
        );
        let text = serde_json::to_string(&frame).map_err(|_| DeviceDispatchError::Internal)?;
        if text.len() as u64 > DEVICE_MAX_MESSAGE_BYTES {
            return Err(DeviceDispatchError::TooLarge);
        }

        let (waiter, mut response) = oneshot::channel();
        let (commands, pending, _permit) = {
            let hub = self.lock_hub();
            let Some(entry) = hub.get(key) else {
                return Err(DeviceDispatchError::Offline);
            };
            if entry.project_id != request.project_id {
                return Err(DeviceDispatchError::ProjectMismatch);
            }
            let slots = if request.op.is_cua() {
                &entry.cua_slots
            } else {
                &entry.fs_slots
            };
            let permit = slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| DeviceDispatchError::Busy)?;
            // Register the waiter before the frame can leave the hub, and keep the hub lock
            // until the frame is enqueued on this exact connection.
            entry.pending.register(&id, validator, waiter)?;
            if entry.commands.send(HubCommand::Frame(text)).is_err() {
                entry.pending.remove(&id);
                return Err(DeviceDispatchError::ConnectionLost);
            }
            (entry.commands.clone(), entry.pending.clone(), permit)
        };

        // From here on, any early return without a completed response (timeout, dropped
        // future) removes the waiter and enqueues a cancel frame for this id.
        let _guard = PendingGuard {
            pending,
            commands,
            id,
        };
        tokio::select! {
            biased;
            reply = &mut response => match reply {
                Ok(outcome) => outcome,
                Err(_) => Err(DeviceDispatchError::ConnectionLost),
            },
            _ = tokio::time::sleep(timeout) => Err(DeviceDispatchError::Timeout),
        }
    }

    /// Remove a connection entry only if it still belongs to `connection_id`.
    pub fn remove_connection_if_current(&self, key: &DeviceHubKey, connection_id: u64) {
        let mut hub = self.lock_hub();
        if hub
            .get(key)
            .is_some_and(|entry| entry.connection_id == connection_id)
        {
            hub.remove(key);
        }
    }

    /// Remove the current connection for `key` and ask it to close because the device was
    /// revoked. Returns whether a live connection existed.
    pub fn disconnect_device(&self, key: &DeviceHubKey) -> bool {
        let Some(entry) = self.lock_hub().remove(key) else {
            return false;
        };
        let _ = entry.commands.send(HubCommand::DeviceRevoked);
        true
    }

    /// Whether `key` currently has an authenticated bridge connection.
    pub fn is_online(&self, key: &DeviceHubKey) -> bool {
        self.lock_hub().contains_key(key)
    }

    /// Require a live authenticated connection for `key`. [`Self::dispatch`] is the operation
    /// entry point; this helper is for callers that only need the online check.
    pub fn require_online(&self, key: &DeviceHubKey) -> Result<(), DeviceHubError> {
        if self.is_online(key) {
            Ok(())
        } else {
            Err(DeviceHubError::DeviceOffline)
        }
    }

    /// Number of currently live authenticated connections.
    pub fn online_count(&self) -> usize {
        self.lock_hub().len()
    }

    #[cfg(test)]
    fn ticket_count(&self) -> usize {
        self.lock_tickets().len()
    }
}

/// Touch/read helper used by the WebSocket loop on heartbeat ticks.
pub(crate) fn device_is_revoked(
    store: &SqliteStore,
    tenant_id: i64,
    user_id: &str,
    device_id: &str,
) -> bool {
    // Fail closed on store errors: treat a device whose state cannot be read as unusable.
    !matches!(
        store.get_device(tenant_id, user_id, device_id),
        Ok(Some(record)) if !record.is_revoked()
    )
}

/// Whether the ticket's audience still matches the server's canonical audience and the
/// WebSocket `Host` header. Used at handshake and on the heartbeat re-check.
pub(crate) fn audience_and_host_match(
    expected_audience: &str,
    ticket_audience: &str,
    host: Option<&str>,
) -> bool {
    ticket_audience == expected_audience
        && host.is_some_and(|host| host_matches_audience(expected_audience, host))
}

/// Generate a test-only Ed25519 identity (pair, SPKI base64, key id).
#[cfg(test)]
fn test_identity() -> (ring::signature::Ed25519KeyPair, String, String) {
    use ring::rand::SystemRandom;

    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate Ed25519 keypair");
    let pair = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse keypair");
    let raw: [u8; 32] = pair
        .public_key()
        .as_ref()
        .try_into()
        .expect("raw Ed25519 public key is 32 bytes");
    let spki = crate::device_contract::ed25519_spki_from_raw(&raw);
    let key_id = device_key_id(&spki).expect("key id");
    (pair, encode_base64(&spki), key_id)
}

#[cfg(test)]
fn test_proof(
    pair: &ring::signature::Ed25519KeyPair,
    public_key: &str,
    key_id: &str,
    device_id: &str,
    audience: &str,
    issued_at: i64,
    nonce: &str,
) -> DeviceProofV2 {
    let text = canonical_proof_text(device_id, audience, issued_at, nonce);
    let signature = pair.sign(text.as_bytes());
    DeviceProofV2 {
        version: DEVICE_PROOF_VERSION,
        device_id: device_id.to_owned(),
        audience: audience.to_owned(),
        issued_at,
        nonce: nonce.to_owned(),
        signature: encode_base64(signature.as_ref()),
        public_key: public_key.to_owned(),
        key_id: key_id.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_contract::{DEVICE_ERROR_OFFLINE, DEVICE_ID_MAX_CHARS};
    use chiron_store::{DeviceBindOutcome, DeviceRevokeOutcome};
    use serde_json::json;

    const AUDIENCE: &str = "https://team.example.test";
    const DEVICE: &str = "device-1";
    const NONCE: &str = "0123456789abcdef";

    fn claims(device_id: &str, project_id: Option<&str>) -> TicketClaims {
        TicketClaims {
            tenant_id: 1,
            user_id: "user-1".to_owned(),
            device_id: device_id.to_owned(),
            project_id: project_id.map(str::to_owned),
            audience: AUDIENCE.to_owned(),
            key_id: "0123456789abcdef0123456789abcdef".to_owned(),
            token_digest: "a".repeat(64),
        }
    }

    #[test]
    fn proof_round_trip_and_all_tampering_fail() {
        let (pair, public_key, key_id) = test_identity();
        let proof = test_proof(
            &pair,
            &public_key,
            &key_id,
            DEVICE,
            AUDIENCE,
            1_000_000,
            NONCE,
        );
        let verified =
            verify_device_proof(&proof, DEVICE, AUDIENCE, 1_000_100, 300_000).expect("valid proof");
        assert_eq!(verified.key_id, key_id);
        assert_eq!(verified.public_key, public_key);
        assert_eq!(verified.nonce, NONCE);

        let mut tampered = proof.clone();
        tampered.signature = encode_base64(&[0u8; 64]);
        assert_eq!(
            verify_device_proof(&tampered, DEVICE, AUDIENCE, 1_000_100, 300_000),
            Err("signature_invalid")
        );

        let mut wrong_key_id = proof.clone();
        wrong_key_id.key_id = "0".repeat(32);
        assert_eq!(
            verify_device_proof(&wrong_key_id, DEVICE, AUDIENCE, 1_000_100, 300_000),
            Err("key_id_mismatch")
        );

        let mut wrong_audience = proof.clone();
        wrong_audience.audience = "https://other.example.test".to_owned();
        assert_eq!(
            verify_device_proof(&wrong_audience, DEVICE, AUDIENCE, 1_000_100, 300_000),
            Err("audience_mismatch")
        );

        assert_eq!(
            verify_device_proof(&proof, DEVICE, AUDIENCE, 1_300_001, 300_000),
            Err("issued_at_out_of_window")
        );
        assert_eq!(
            verify_device_proof(&proof, DEVICE, AUDIENCE, 699_999, 300_000),
            Err("issued_at_out_of_window")
        );
        assert_eq!(
            verify_device_proof(&proof, "device-2", AUDIENCE, 1_000_100, 300_000),
            Err("device_id_mismatch")
        );

        // A trailing slash in the audience field canonicalizes to the same server audience,
        // while the signature itself is always over the canonical audience text.
        let mut trailing_slash = proof.clone();
        trailing_slash.audience = format!("{AUDIENCE}/");
        assert_eq!(
            verify_device_proof(&trailing_slash, DEVICE, AUDIENCE, 1_000_100, 300_000)
                .expect("non-canonical spelling of the same audience is accepted")
                .key_id,
            key_id
        );
        // Signing the non-canonical spelling instead fails: the server verifies over the
        // canonical audience text.
        let signed_with_slash = test_proof(
            &pair,
            &public_key,
            &key_id,
            DEVICE,
            &format!("{AUDIENCE}/"),
            1_000_000,
            NONCE,
        );
        assert_eq!(
            verify_device_proof(&signed_with_slash, DEVICE, AUDIENCE, 1_000_100, 300_000),
            Err("signature_invalid")
        );
    }

    #[test]
    fn proof_rejects_bad_nonce_key_version_and_audience_inputs() {
        let (pair, public_key, key_id) = test_identity();
        let base = test_proof(&pair, &public_key, &key_id, DEVICE, AUDIENCE, 1_000, NONCE);

        let mut too_short = base.clone();
        too_short.nonce = "short".to_owned();
        assert_eq!(
            verify_device_proof(&too_short, DEVICE, AUDIENCE, 1_000, 300_000),
            Err("nonce_invalid")
        );

        let mut bad_version = base.clone();
        bad_version.version = 1;
        assert_eq!(
            verify_device_proof(&bad_version, DEVICE, AUDIENCE, 1_000, 300_000),
            Err("proof_version")
        );

        let mut bad_key = base.clone();
        bad_key.public_key = encode_base64(&[0u8; 44]);
        assert_eq!(
            verify_device_proof(&bad_key, DEVICE, AUDIENCE, 1_000, 300_000),
            Err("public_key_invalid")
        );

        let mut bad_id = base;
        bad_id.device_id = "contains space".to_owned();
        assert_eq!(
            verify_device_proof(&bad_id, "contains space", AUDIENCE, 1_000, 300_000),
            Err("device_id_mismatch")
        );
    }

    #[test]
    fn audience_and_host_checks_are_canonical_and_strict() {
        assert_eq!(
            canonical_audience("https://Team.Example.test/"),
            Some(AUDIENCE.to_owned())
        );
        assert_eq!(
            canonical_audience("http://127.0.0.1:8787"),
            Some("http://127.0.0.1:8787".to_owned())
        );
        assert_eq!(
            canonical_audience("https://team.example.test:443"),
            Some(AUDIENCE.to_owned())
        );
        for bad in [
            "",
            "ftp://team.example.test",
            "https://user:pass@team.example.test",
            "https://team.example.test/subpath",
            "https://team.example.test/?x=1",
            "https://team.example.test/#frag",
            "not a url",
        ] {
            assert_eq!(canonical_audience(bad), None, "{bad}");
        }

        assert!(host_matches_audience(AUDIENCE, "team.example.test"));
        assert!(host_matches_audience(AUDIENCE, "TEAM.EXAMPLE.TEST:443"));
        assert!(!host_matches_audience(AUDIENCE, "team.example.test:444"));
        assert!(!host_matches_audience(AUDIENCE, "evil.example.test"));
        assert!(!host_matches_audience(AUDIENCE, "team.example.test/path"));
        assert!(!host_matches_audience(AUDIENCE, "user@team.example.test"));
        assert!(!host_matches_audience(AUDIENCE, ""));
        assert!(host_matches_audience(
            "http://127.0.0.1:8787",
            "127.0.0.1:8787"
        ));
        assert!(!host_matches_audience(
            "http://127.0.0.1:8787",
            "127.0.0.1:8788"
        ));
        assert!(!host_matches_audience(
            "http://127.0.0.1:8787",
            "[::1]:8787"
        ));
    }

    #[test]
    fn identifier_rules_are_ascii_and_bounded() {
        assert!(valid_identifier("device-1", DEVICE_ID_MAX_CHARS));
        assert!(valid_identifier("proj_2.0:x", 128));
        assert!(!valid_identifier("", 128));
        assert!(!valid_identifier("has space", 128));
        assert!(!valid_identifier("line\nbreak", 128));
        assert!(!valid_identifier(&"a".repeat(129), 128));
        assert!(!valid_identifier("设备", 128));
        assert!(valid_nonce(NONCE));
        assert!(!valid_nonce("short"));
        assert!(!valid_nonce(&"n".repeat(129)));
    }

    #[test]
    fn tickets_are_stored_hashed_single_use_and_expire() {
        let options = DeviceBridgeOptions {
            ticket_ttl: Duration::from_millis(50),
            ..DeviceBridgeOptions::default()
        };
        let service = DeviceService::new(options);
        let issued = service
            .issue_ticket(claims(DEVICE, Some("project-1")), 1_000)
            .expect("issue");
        assert_eq!(issued.expires_at_ms, 1_050);
        assert_eq!(issued.expires_in, 1, "advertised lifetime rounds up to 1s");
        assert!(!issued.ticket.is_empty());

        // Only the hash is ever a map key; the plaintext ticket is not stored.
        {
            let tickets = service.lock_tickets();
            assert_eq!(tickets.len(), 1);
            let (stored_hash, record) = tickets.iter().next().expect("stored ticket");
            assert_ne!(stored_hash, &issued.ticket);
            assert_eq!(stored_hash, &sha256_hex(issued.ticket.as_bytes()));
            assert_eq!(record.device_id, DEVICE);
            assert_eq!(record.project_id.as_deref(), Some("project-1"));
            assert_eq!(record.audience, AUDIENCE);
            assert_eq!(record.token_digest, "a".repeat(64));
        }

        let consumed = service
            .consume_ticket(&issued.ticket, 1_049)
            .expect("consume");
        assert_eq!(consumed.device_id, DEVICE);
        assert_eq!(consumed.project_id.as_deref(), Some("project-1"));
        assert_eq!(
            service.consume_ticket(&issued.ticket, 1_049),
            None,
            "ticket is single use"
        );

        let expiring = service
            .issue_ticket(claims(DEVICE, None), 2_000)
            .expect("issue second");
        assert_eq!(
            service.consume_ticket(&expiring.ticket, 2_050),
            None,
            "ticket is invalid at its expiry instant"
        );
        assert_eq!(service.ticket_count(), 0);
        assert_eq!(service.consume_ticket("not-a-ticket", 2_000), None);
        assert_eq!(service.consume_ticket("", 2_000), None);
    }

    #[test]
    fn ticket_store_prunes_expired_entries_on_issue() {
        let options = DeviceBridgeOptions {
            ticket_ttl: Duration::from_millis(10),
            ..DeviceBridgeOptions::default()
        };
        let service = DeviceService::new(options);
        let first = service
            .issue_ticket(claims(DEVICE, None), 100)
            .expect("issue");
        let _second = service
            .issue_ticket(claims(DEVICE, None), 200)
            .expect("issue");
        assert_eq!(
            service.ticket_count(),
            1,
            "expired ticket removed on next issue"
        );
        assert_eq!(service.consume_ticket(&first.ticket, 200), None);
    }

    #[test]
    fn hub_replaces_old_connection_and_only_current_cleanup_wins() {
        let service = DeviceService::new(DeviceBridgeOptions::default());
        let key = DeviceHubKey::new(1, "user-1", DEVICE);
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();

        assert!(service.require_online(&key).is_err());
        assert!(!service.is_online(&key));
        let (first, replaced) = service.register_connection(key.clone(), tx1, None);
        let id1 = first.connection_id;
        assert!(replaced.is_none());
        assert!(service.is_online(&key));
        assert!(service.require_online(&key).is_ok());

        let (second, replaced) = service.register_connection(key.clone(), tx2, None);
        let id2 = second.connection_id;
        assert!(id2 > id1);
        let replaced = replaced.expect("old connection must be signalled");
        replaced.send(HubCommand::Replaced).expect("signal old");
        assert_eq!(rx1.try_recv(), Ok(HubCommand::Replaced));
        assert!(rx2.try_recv().is_err());
        assert_eq!(service.online_count(), 1);

        // Old connection's cleanup must not remove the newer entry.
        service.remove_connection_if_current(&key, id1);
        assert!(service.is_online(&key));

        // Revocation removes the current entry and signals the current connection.
        assert!(service.disconnect_device(&key));
        assert_eq!(rx2.try_recv(), Ok(HubCommand::DeviceRevoked));
        assert!(!service.is_online(&key));
        assert_eq!(
            service.require_online(&key),
            Err(DeviceHubError::DeviceOffline)
        );
        assert_eq!(
            service.require_online(&key).unwrap_err().code(),
            DEVICE_ERROR_OFFLINE
        );
        service.remove_connection_if_current(&key, id2);
        assert!(!service.disconnect_device(&key));
    }

    #[test]
    fn options_validation_enforces_safe_bounds() {
        assert!(DeviceBridgeOptions::default().validate().is_ok());
        let options = DeviceBridgeOptions {
            ticket_ttl: Duration::from_secs(61),
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        let options = DeviceBridgeOptions {
            ticket_ttl: Duration::ZERO,
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        let options = DeviceBridgeOptions {
            proof_max_skew: Duration::ZERO,
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        let options = DeviceBridgeOptions {
            heartbeat_interval: Duration::from_millis(1),
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        let options = DeviceBridgeOptions {
            read_timeout: Duration::from_secs(30),
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        let options = DeviceBridgeOptions {
            ready_timeout: Duration::from_secs(61),
            ..DeviceBridgeOptions::default()
        };
        assert!(options.validate().is_err());
        for invalid in [
            DeviceBridgeOptions {
                fs_list_timeout: Duration::from_millis(1),
                ..DeviceBridgeOptions::default()
            },
            DeviceBridgeOptions {
                fs_read_timeout: Duration::from_secs(121),
                ..DeviceBridgeOptions::default()
            },
            DeviceBridgeOptions {
                cua_list_timeout: Duration::ZERO,
                ..DeviceBridgeOptions::default()
            },
            DeviceBridgeOptions {
                cua_call_timeout: Duration::from_secs(121),
                ..DeviceBridgeOptions::default()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
        let defaults = DeviceBridgeOptions::default();
        assert_eq!(
            defaults.timeout_for(DeviceOp::FsList),
            Duration::from_secs(15)
        );
        assert_eq!(
            defaults.timeout_for(DeviceOp::FsRead),
            Duration::from_secs(15)
        );
        assert_eq!(
            defaults.timeout_for(DeviceOp::CuaList),
            Duration::from_secs(10)
        );
        assert_eq!(
            defaults.timeout_for(DeviceOp::CuaCall),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn binding_outcomes_helpers_compile_with_real_store() {
        // Keeps the store re-exports used by the HTTP layer honest and compiled in tests.
        let store = SqliteStore::open_in_memory().expect("store");
        let now = 1_000;
        let outcome = store
            .bind_device(
                1,
                "user-1",
                DEVICE,
                "0123456789abcdef0123456789abcdef",
                "MCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                now,
            )
            .expect("bind");
        assert!(matches!(outcome, DeviceBindOutcome::Created(_)));
        assert!(!device_is_revoked(&store, 1, "user-1", DEVICE));
        let revoked = store
            .revoke_device(1, "user-1", DEVICE, "user-1", now + 1)
            .expect("revoke");
        assert!(matches!(revoked, Some(DeviceRevokeOutcome::Revoked(_))));
        assert!(device_is_revoked(&store, 1, "user-1", DEVICE));
        assert!(device_is_revoked(&store, 1, "other-user", DEVICE));
    }

    fn fs_list_request(project_id: Option<&str>) -> DeviceOperationRequest {
        DeviceOperationRequest {
            op: DeviceOp::FsList,
            project_id: project_id.map(str::to_owned),
            root_id: Some("root-1".to_owned()),
            params: json!({ "path": ".", "limit": 10 }),
        }
    }

    async fn next_frame(rx: &mut mpsc::UnboundedReceiver<HubCommand>) -> Value {
        let HubCommand::Frame(text) = rx.recv().await.expect("frame") else {
            panic!("expected a frame command");
        };
        serde_json::from_str(&text).expect("frame json")
    }

    #[tokio::test]
    async fn dispatch_is_offline_without_connection_and_checks_project_binding() {
        let service = DeviceService::new(DeviceBridgeOptions::default());
        let key = DeviceHubKey::new(1, "user-1", DEVICE);
        assert_eq!(
            service.dispatch(&key, fs_list_request(None)).await,
            Err(DeviceDispatchError::Offline)
        );
        assert_eq!(DeviceDispatchError::Offline.code(), DEVICE_ERROR_OFFLINE);

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_registration, replaced) =
            service.register_connection(key.clone(), tx, Some("project-a".to_owned()));
        assert!(replaced.is_none());
        assert_eq!(
            service.dispatch(&key, fs_list_request(None)).await,
            Err(DeviceDispatchError::ProjectMismatch)
        );
        assert_eq!(
            service
                .dispatch(&key, fs_list_request(Some("project-b")))
                .await,
            Err(DeviceDispatchError::ProjectMismatch)
        );
    }

    #[tokio::test]
    async fn dispatch_correlates_responses_times_out_and_sends_cancel() {
        let options = DeviceBridgeOptions {
            fs_list_timeout: Duration::from_millis(120),
            ..DeviceBridgeOptions::default()
        };
        let service = Arc::new(DeviceService::new(options));
        let key = DeviceHubKey::new(1, "user-1", DEVICE);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (registration, _) = service.register_connection(key.clone(), tx, None);

        // A matching response completes the dispatch and is sanitized by the validator.
        let handle = tokio::spawn({
            let service = service.clone();
            let key = key.clone();
            async move { service.dispatch(&key, fs_list_request(None)).await }
        });
        let request = next_frame(&mut rx).await;
        let frame: DeviceRequestFrame =
            serde_json::from_value(request.clone()).expect("request frame");
        assert!(frame.is_valid());
        assert_eq!(frame.op, "fs.list");
        assert_eq!(frame.project_id, None);
        assert_eq!(frame.root_id.as_deref(), Some("root-1"));
        assert_eq!(frame.deadline_ms, 120);
        assert_eq!(frame.params["path"], ".");
        assert_eq!(frame.params["limit"], 10);

        // Unknown ids are ignored.
        registration.pending.complete(
            &"0".repeat(32),
            DeviceReply::Result(json!({ "path": ".", "entries": [] })),
        );
        assert!(rx.try_recv().is_err());

        registration.pending.complete(
            &frame.id,
            DeviceReply::Result(json!({
                "path": ".",
                "entries": [{ "name": "a.txt", "kind": "file", "size": 3 }]
            })),
        );
        assert_eq!(
            handle.await.expect("join").expect("dispatch"),
            json!({ "path": ".", "entries": [
                { "name": "a.txt", "kind": "file", "size": 3 }
            ] })
        );

        // A device error resolves with the stable code only.
        let handle = tokio::spawn({
            let service = service.clone();
            let key = key.clone();
            async move { service.dispatch(&key, fs_list_request(None)).await }
        });
        let request = next_frame(&mut rx).await;
        let frame: DeviceRequestFrame = serde_json::from_value(request).expect("request frame");
        registration.pending.complete(
            &frame.id,
            DeviceReply::Error(crate::device_contract::DeviceBridgeError {
                code: "fs.not_found".to_owned(),
                message: "ignored".to_owned(),
            }),
        );
        assert_eq!(
            handle.await.expect("join"),
            Err(DeviceDispatchError::Device {
                code: "fs.not_found".to_owned()
            })
        );

        // A deadline fails the dispatch and enqueues a cancel frame for the same id.
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn({
            let service = service.clone();
            let key = key.clone();
            async move { service.dispatch(&key, fs_list_request(None)).await }
        });
        let request = next_frame(&mut rx).await;
        let frame: DeviceRequestFrame = serde_json::from_value(request).expect("request frame");
        assert_eq!(
            handle.await.expect("join"),
            Err(DeviceDispatchError::Timeout)
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        let cancel = next_frame(&mut rx).await;
        let cancel: DeviceCancelFrame = serde_json::from_value(cancel).expect("cancel frame");
        assert_eq!(cancel.id, frame.id);
        assert_eq!(cancel.frame_type, "cancel");

        // A late response for the timed-out id is ignored and produces no extra frame.
        registration.pending.complete(
            &frame.id,
            DeviceReply::Result(json!({ "path": ".", "entries": [] })),
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn dropped_dispatch_future_removes_waiter_and_sends_cancel() {
        let service = Arc::new(DeviceService::new(DeviceBridgeOptions::default()));
        let key = DeviceHubKey::new(1, "user-1", DEVICE);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_registration, _) = service.register_connection(key.clone(), tx, None);
        let handle = tokio::spawn({
            let service = service.clone();
            let key = key.clone();
            async move {
                service
                    .dispatch(
                        &key,
                        DeviceOperationRequest {
                            op: DeviceOp::FsRead,
                            project_id: None,
                            root_id: Some("root-1".to_owned()),
                            params: json!({ "path": "a.txt", "max_bytes": 8 }),
                        },
                    )
                    .await
            }
        });
        let request = next_frame(&mut rx).await;
        let frame: DeviceRequestFrame = serde_json::from_value(request).expect("request frame");
        handle.abort();
        let _ = handle.await;
        let cancel = next_frame(&mut rx).await;
        let cancel: DeviceCancelFrame = serde_json::from_value(cancel).expect("cancel frame");
        assert_eq!(cancel.id, frame.id);
    }

    #[tokio::test]
    async fn connection_close_fails_in_flight_and_rejects_later_dispatch() {
        let service = Arc::new(DeviceService::new(DeviceBridgeOptions::default()));
        let key = DeviceHubKey::new(1, "user-1", DEVICE);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (registration, _) = service.register_connection(key.clone(), tx, None);
        let handle = tokio::spawn({
            let service = service.clone();
            let key = key.clone();
            async move { service.dispatch(&key, fs_list_request(None)).await }
        });
        let _request = next_frame(&mut rx).await;
        // The WebSocket loop calls fail_all when it exits.
        registration.pending.fail_all(DeviceDispatchError::Replaced);
        assert_eq!(
            handle.await.expect("join"),
            Err(DeviceDispatchError::Replaced)
        );
        // The closed connection's table rejects any request that raced with the close.
        assert_eq!(
            service.dispatch(&key, fs_list_request(None)).await,
            Err(DeviceDispatchError::Replaced)
        );
    }
}
