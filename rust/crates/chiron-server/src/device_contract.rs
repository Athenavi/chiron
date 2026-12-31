//! Device-bridge v2 wire contract types, constants, and pure encoding helpers.
//!
//! This slice implements the **server side** of certificate-free device identity, the
//! authenticated connection lifecycle, and the server-side operation proxy:
//! - Ed25519 proof verification, TOFU public-key binding, one-time short-lived tickets;
//! - authenticated `chiron-device.v2` WebSocket hello/ready, heartbeat, read-timeout,
//!   single-connection replacement, and revocation;
//! - bidirectional operation frames (`request` / `cancel` from the server, `response` from the
//!   device) for the whitelisted operations `fs.list`, `fs.read`, `cua.list`, and `cua.call`.
//!
//! Deliberately **not** implemented here (or anywhere in this server build):
//! - no local filesystem access on the server and no cua-driver/browser launch: operations
//!   are only relayed over the bridge to an authenticated device, and the server validates
//!   parameters and sanitizes/bounds results without reading files itself;
//! - no device-side root authorization store, path canonicalization, CUA ConsentGate, or
//!   desktop device client in this crate (the device must re-validate roots/paths, apply its
//!   own local consent, and enforce the size/entry limits it is asked for);
//! - no write operations (`fs.write` etc.), browser operations, or CUA consent management
//!   APIs beyond the per-call server-side approval marker and forwarded `consent` context;
//! - no multi-instance ticket/hub coordination (tickets, connections, pending requests, and
//!   operation slots are process-local, so this is a single-instance server slice).
//!
//! Server capability truth: [`DEVICE_BRIDGE_IMPLEMENTED`], [`DEVICE_MANAGEMENT_IMPLEMENTED`],
//! and [`CUA_REMOTE_IMPLEMENTED`] are `true` because the server-side proxy for
//! `fs.list`/`fs.read`/`cua.list`/`cua.call` is mounted and covered by WebSocket integration
//! tests. `CUA_REMOTE_IMPLEMENTED` describes this server build only: the desktop device client
//! and cua-driver host are **not** part of this crate.
//!
//! Security-relevant protocol rules:
//! - The proof signature covers [`canonical_proof_text`], which binds `device_id`, the
//!   canonical server `audience`, `issued_at` (Unix milliseconds), and a single-use nonce.
//! - A ticket is sent only in the WebSocket `Authorization: Bearer <ticket>` header together
//!   with `Sec-WebSocket-Protocol: chiron-device.v2`; it is never accepted from a URL query.
//! - Tickets are at most [`DEVICE_TICKET_TTL_SECS`] seconds old, are single-use, are bound to
//!   the tenant/user/device/project/audience plus the issuing session-token digest, and the
//!   server stores only their SHA-256 hash in memory.
//! - Revocation is terminal for a device identity: re-proving with the same key does not
//!   un-revoke it. A reset must use a fresh `device_id` and key.
//! - `request.id` is a fresh 128-bit hex value per request; only the connection it was sent on
//!   may answer it, and stale/unknown ids are ignored. `cua.call` always carries a server-side
//!   `consent` context that requires the device's local approval for that exact tool and
//!   argument hash.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Device-bridge v2 is implemented in this server build.
pub const DEVICE_BRIDGE_IMPLEMENTED: bool = true;
/// The server-side remote CUA proxy (`cua.list` / `cua.call` over the device bridge) is
/// implemented and mounted in this server build. The desktop device client, its local
/// ConsentGate, and the cua-driver host are **not** part of this crate.
pub const CUA_REMOTE_IMPLEMENTED: bool = true;
/// Server-side device listing and revocation are implemented in this server build.
pub const DEVICE_MANAGEMENT_IMPLEMENTED: bool = true;

/// Device-bridge WebSocket protocol version implemented by this server.
pub const DEVICE_BRIDGE_PROTOCOL_VERSION: u32 = 2;
/// Device proof version accepted by this server.
pub const DEVICE_PROOF_VERSION: u32 = 2;
/// One-time ticket lifetime ceiling; server options may use a shorter TTL.
pub const DEVICE_TICKET_TTL_SECS: u64 = 60;
/// WebSocket subprotocol name (sent in `Sec-WebSocket-Protocol`).
pub const DEVICE_WS_SUBPROTOCOL: &str = "chiron-device.v2";
/// Ticket exchange endpoint.
pub const DEVICE_TICKET_PATH: &str = "/v1/device-fs/ticket";
/// Device WebSocket endpoint.
pub const DEVICE_WS_PATH: &str = "/ws/device-fs";
/// Device listing endpoint.
pub const DEVICES_PATH: &str = "/v1/devices";
/// Device deletion/revocation route template (axum path-parameter form).
pub const DEVICE_ITEM_PATH: &str = "/v1/devices/{id}";
/// Maximum message / frame size accepted on the v2 bridge.
pub const DEVICE_MAX_MESSAGE_BYTES: u64 = 1024 * 1024;
/// Default Ed25519 proof clock window (accepted `issued_at` skew).
pub const DEVICE_PROOF_WINDOW_SECS: u64 = 300;
/// Default server heartbeat (Ping) interval.
pub const DEVICE_HEARTBEAT_DEFAULT_MS: u64 = 30_000;
/// Default server read timeout (three heartbeats).
pub const DEVICE_READ_TIMEOUT_DEFAULT_MS: u64 = 90_000;
/// Default time a freshly upgraded connection may take to send `ready`.
pub const DEVICE_READY_TIMEOUT_DEFAULT_MS: u64 = 10_000;
/// Maximum accepted device identifier length (ASCII identifier characters).
pub const DEVICE_ID_MAX_CHARS: usize = 128;
/// Maximum accepted project identifier length (ASCII identifier characters).
pub const DEVICE_PROJECT_ID_MAX_CHARS: usize = 128;
/// Minimum proof nonce length.
pub const DEVICE_NONCE_MIN_CHARS: usize = 16;
/// Maximum proof nonce length.
pub const DEVICE_NONCE_MAX_CHARS: usize = 128;
/// Entropy bytes in a ticket (256 bits, well above the 128-bit minimum).
pub const DEVICE_TICKET_RANDOM_BYTES: usize = 32;
/// Stable server error code for invalid / expired / replayed device proofs.
pub const DEVICE_ERROR_PROOF_INVALID: &str = "device_proof_invalid";
/// Stable server error code for invalid / expired / already-used device tickets.
pub const DEVICE_ERROR_TICKET_INVALID: &str = "device_ticket_invalid";
/// Stable server error code for a revoked device.
pub const DEVICE_ERROR_DEVICE_REVOKED: &str = "device_revoked";
/// Stable server error code for a public key that differs from the bound key.
pub const DEVICE_ERROR_KEY_MISMATCH: &str = "device_key_mismatch";
/// Stable error code a future server-side caller must surface when the device has no active
/// bridge connection.
pub const DEVICE_ERROR_OFFLINE: &str = "device.offline";
/// Stable code when the device bridge is already handling the maximum number of operations of
/// that kind (CUA operations are serialized per device; file operations are bounded).
pub const DEVICE_ERROR_BUSY: &str = "device.busy";
/// Stable code when the serialized request does not fit in one bridge message.
pub const DEVICE_ERROR_PAYLOAD_TOO_LARGE: &str = "device.payload_too_large";
/// Stable code when the device did not answer before the operation deadline. The operation
/// may already have run on the device; it is never replayed.
pub const DEVICE_ERROR_TIMEOUT: &str = "device.timeout";
/// Stable code when the connection died while a request was in flight. The result is unknown
/// and the request is never replayed.
pub const DEVICE_ERROR_CONNECTION_LOST: &str = "device.connection_lost";
/// Stable code when a newer authenticated connection for the same device replaced the one
/// that carried an in-flight request.
pub const DEVICE_ERROR_REPLACED: &str = "device.replaced";
/// Stable code when the device was revoked while a request was in flight.
pub const DEVICE_ERROR_REVOKED: &str = "device.revoked";
/// Stable code when the live device connection was authenticated for a different project
/// binding than the operation requested.
pub const DEVICE_ERROR_PROJECT_MISMATCH: &str = "device.project_mismatch";
/// Stable code when the device sent a response frame that violates the contract.
pub const DEVICE_ERROR_PROTOCOL: &str = "device.protocol_error";
/// Stable code for a malformed server-side operation request.
pub const DEVICE_ERROR_INVALID_REQUEST: &str = "device.invalid_request";
/// Stable code for an internal server failure (for example CSPRNG failure).
pub const DEVICE_ERROR_INTERNAL: &str = "internal_error";
/// Stable code when `cua.call` is missing a valid server-side approval marker.
pub const DEVICE_ERROR_APPROVAL_REQUIRED: &str = "cua.approval_required";

/// Whitelisted device operation names, in the order advertised to devices.
pub const DEVICE_BRIDGE_CAPABILITIES: &[&str] = &[
    DEVICE_OP_FS_LIST,
    DEVICE_OP_FS_READ,
    DEVICE_OP_CUA_LIST,
    DEVICE_OP_CUA_CALL,
];

/// Read-only file listing operation.
pub const DEVICE_OP_FS_LIST: &str = "fs.list";
/// Read-only bounded file read operation.
pub const DEVICE_OP_FS_READ: &str = "fs.read";
/// List the CUA tools available on the device.
pub const DEVICE_OP_CUA_LIST: &str = "cua.list";
/// Call one CUA tool on the device (requires a server approval marker and device consent).
pub const DEVICE_OP_CUA_CALL: &str = "cua.call";

/// HTTP route template for `fs.list` (axum path-parameter form).
pub const DEVICE_FS_LIST_PATH: &str = "/v1/devices/{id}/fs/list";
/// HTTP route template for `fs.read`.
pub const DEVICE_FS_READ_PATH: &str = "/v1/devices/{id}/fs/read";
/// HTTP route template for `cua.list`.
pub const DEVICE_CUA_LIST_PATH: &str = "/v1/devices/{id}/cua/list";
/// HTTP route template for `cua.call`.
pub const DEVICE_CUA_CALL_PATH: &str = "/v1/devices/{id}/cua/call";

/// Hard cap on the JSON body of one device operation HTTP request.
pub const DEVICE_OP_BODY_MAX_BYTES: usize = 256 * 1024;
/// Hard cap on the canonical JSON size of `cua.call` arguments.
pub const DEVICE_CUA_ARGUMENTS_MAX_BYTES: usize = 64 * 1024;
/// Maximum number of CUA tools returned by `cua.list`.
pub const DEVICE_CUA_LIST_MAX_TOOLS: usize = 512;
/// Maximum length of a CUA tool name.
pub const DEVICE_CUA_TOOL_MAX_CHARS: usize = 128;
/// Maximum length of a CUA tool description proxied from the device.
pub const DEVICE_CUA_DESCRIPTION_MAX_CHARS: usize = 8192;
/// Maximum raw bytes returned by one `fs.read` (base64 fits comfortably in one 1 MiB message).
pub const DEVICE_FS_READ_MAX_BYTES: u64 = 512 * 1024;
/// Default number of entries requested from `fs.list`.
pub const DEVICE_FS_LIST_DEFAULT_LIMIT: u16 = 200;
/// Maximum number of entries requested from `fs.list`.
pub const DEVICE_FS_LIST_MAX_LIMIT: u16 = 500;
/// Maximum character length of a relative path sent to the device.
pub const DEVICE_FS_PATH_MAX_CHARS: usize = 1024;
/// Maximum number of path segments in a relative path.
pub const DEVICE_FS_PATH_MAX_SEGMENTS: usize = 32;
/// Maximum character length of an opaque `root_id`.
pub const DEVICE_ROOT_ID_MAX_CHARS: usize = 128;
/// Maximum concurrently in-flight CUA operations per device connection.
pub const DEVICE_CUA_MAX_IN_FLIGHT: usize = 1;
/// Maximum concurrently in-flight file operations per device connection.
pub const DEVICE_FS_MAX_CONCURRENCY: usize = 8;
/// Request id length: 128-bit values rendered as lower-case hex.
pub const DEVICE_REQUEST_ID_CHARS: usize = 32;

/// WebSocket close code: malformed / unsupported protocol frame or version.
pub const DEVICE_WS_CLOSE_PROTOCOL_ERROR: u16 = 4400;
/// WebSocket close code: the bound session token was revoked or expired.
pub const DEVICE_WS_CLOSE_TOKEN_REVOKED: u16 = 4401;
/// WebSocket close code: the device was revoked (also used for forbidden ready mismatches).
pub const DEVICE_WS_CLOSE_DEVICE_REVOKED: u16 = 4403;
/// WebSocket close code: the connection did not send a valid `ready` in time.
pub const DEVICE_WS_CLOSE_READY_TIMEOUT: u16 = 4408;
/// WebSocket close code: this connection was replaced by a newer one for the same device.
pub const DEVICE_WS_CLOSE_REPLACED: u16 = 4409;
/// WebSocket close code: no inbound frame arrived within the server read timeout.
pub const DEVICE_WS_CLOSE_HEARTBEAT_TIMEOUT: u16 = 4410;

/// ASN.1 DER prefix of an Ed25519 SubjectPublicKeyInfo; the raw 32-byte key follows it.
pub const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Canonical UTF-8 proof text signed by the device's Ed25519 key.
///
/// Format (LF-separated, fixed order): `chiron-device-proof/v2`, `device_id`, `audience`,
/// `issued_at` as decimal Unix milliseconds, `nonce`. Callers must reject fields containing
/// line breaks or control characters before constructing this text.
pub fn canonical_proof_text(
    device_id: &str,
    audience: &str,
    issued_at: i64,
    nonce: &str,
) -> String {
    format!("chiron-device-proof/v2\n{device_id}\n{audience}\n{issued_at}\n{nonce}")
}

/// Encode a raw 32-byte Ed25519 public key as a 44-byte SPKI-DER structure.
pub fn ed25519_spki_from_raw(raw_public_key: &[u8; 32]) -> [u8; 44] {
    let mut spki = [0u8; 44];
    spki[..ED25519_SPKI_PREFIX.len()].copy_from_slice(&ED25519_SPKI_PREFIX);
    spki[ED25519_SPKI_PREFIX.len()..].copy_from_slice(raw_public_key);
    spki
}

/// Extract the raw 32-byte Ed25519 public key from a strictly-shaped SPKI-DER structure.
///
/// Returns `None` for any other algorithm, length, or trailing data.
pub fn ed25519_raw_from_spki(spki: &[u8]) -> Option<[u8; 32]> {
    if spki.len() != 44 || spki[..ED25519_SPKI_PREFIX.len()] != ED25519_SPKI_PREFIX {
        return None;
    }
    let mut raw = [0u8; 32];
    raw.copy_from_slice(&spki[ED25519_SPKI_PREFIX.len()..]);
    Some(raw)
}

/// Compute the device binding `key_id`: lower-case hex of the first 16 bytes of SHA-256(SPKI).
pub fn device_key_id(spki: &[u8]) -> Option<String> {
    ed25519_raw_from_spki(spki)?;
    let digest = Sha256::digest(spki);
    let mut key_id = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(&mut key_id, "{byte:02x}");
    }
    Some(key_id)
}

/// Decode standard base64, accepting either padded or unpadded input. No whitespace is allowed.
pub fn decode_base64(raw: &str) -> Option<Vec<u8>> {
    STANDARD
        .decode(raw)
        .or_else(|_| STANDARD_NO_PAD.decode(raw))
        .ok()
}

/// Encode bytes as canonical padded standard base64.
pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Proof fields sent in the v2 ticket request.
///
/// `issued_at` is Unix milliseconds. `signature` covers [`canonical_proof_text`] and
/// `public_key` is Ed25519 SPKI-DER base64. `key_id` must equal [`device_key_id`] of the
/// decoded SPKI. The service rejects malformed base64, wrong lengths, wrong `key_id`, and a
/// signature that does not verify against the submitted key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProofV2 {
    /// Must be [`DEVICE_PROOF_VERSION`].
    pub version: u32,
    /// Stable per-install device identifier (an identifier, not a credential).
    pub device_id: String,
    /// Canonical API base URL this proof is bound to (prevents cross-server replay).
    pub audience: String,
    /// Unix milliseconds.
    pub issued_at: i64,
    /// CSPRNG nonce, single use (stored by hash in the server database).
    pub nonce: String,
    /// Ed25519 signature over the canonical proof text, base64.
    pub signature: String,
    /// Ed25519 public key, SPKI-DER base64.
    pub public_key: String,
    /// SHA-256 of the SPKI (first 16 bytes, hex), matching the server's binding key.
    pub key_id: String,
}

/// v2 ticket exchange request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTicketRequestV2 {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub bridge_version: u32,
    /// Device identifier, repeated here for binding clarity.
    pub device_id: String,
    /// Optional project binding carried by the ticket, `hello`, and verified against `ready`.
    /// `None` means the ticket is device-wide only (no project scope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Ownership proof.
    pub proof: DeviceProofV2,
}

/// v2 ticket exchange response (inside the server's `{"success":true,"data":...}` envelope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTicketResponseV2 {
    /// One-time ticket value (never logged or stored in plaintext by the server).
    pub ticket: String,
    /// Advertised ticket lifetime in whole seconds (rounded up, ≤ [`DEVICE_TICKET_TTL_SECS`]).
    pub expires_in: u64,
    /// Protocol version selected by the server.
    pub protocol: u32,
}

/// Stable error body used for device-bridge frames. The HTTP surface uses the server's shared
/// `{success,code,error,message}` envelope instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBridgeError {
    /// Stable machine-readable code.
    pub code: String,
    /// Short human-readable, redacted message.
    pub message: String,
}

/// Client-to-server `ready` frame sent after the server's `hello`.
///
/// The device must echo the ticket's `device_id` and (if present) `project_id`; a mismatch is
/// rejected with close code [`DEVICE_WS_CLOSE_DEVICE_REVOKED`]. `cua` and `capabilities` are
/// informational only: the server does not grant operations from them (the server-side
/// whitelist in [`DEVICE_BRIDGE_CAPABILITIES`] is authoritative).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceReadyFrame {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub v: u32,
    /// Must be `"ready"`.
    #[serde(rename = "type")]
    pub frame_type: String,
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub protocol: u32,
    /// Must equal the ticket's device id.
    pub device_id: String,
    /// Must equal the ticket's project id (including `None`).
    #[serde(default)]
    pub project_id: Option<String>,
    /// Client build/version label (non-empty, at most 128 characters).
    pub client_version: String,
    /// Optional CUA metadata; informational only.
    #[serde(default)]
    pub cua: Option<Value>,
    /// Optional adapter capability labels; informational only and never trusted for dispatch.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Operation names the server may dispatch over the bridge. Anything else is rejected before a
/// request id is minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceOp {
    /// `fs.list`.
    FsList,
    /// `fs.read`.
    FsRead,
    /// `cua.list`.
    CuaList,
    /// `cua.call`.
    CuaCall,
}

impl DeviceOp {
    /// Every whitelisted operation.
    pub const ALL: [Self; 4] = [Self::FsList, Self::FsRead, Self::CuaList, Self::CuaCall];

    /// Stable wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FsList => DEVICE_OP_FS_LIST,
            Self::FsRead => DEVICE_OP_FS_READ,
            Self::CuaList => DEVICE_OP_CUA_LIST,
            Self::CuaCall => DEVICE_OP_CUA_CALL,
        }
    }

    /// Parse a wire name; unknown names return `None` (whitelist enforcement).
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.as_str() == raw)
    }

    /// CUA operations share one per-device execution slot; file operations share a bounded pool.
    pub const fn is_cua(self) -> bool {
        matches!(self, Self::CuaList | Self::CuaCall)
    }
}

/// Server-to-client `request` frame.
///
/// Wire shape (design §3.3):
/// `{"v":2,"type":"request","id":"<32 hex>","op":"fs.read","deadline_ms":15000,`
/// `"project_id":"…","root_id":"…","params":{…}}`. `project_id` and `root_id` are omitted when
/// `None`. The device must answer on the same connection with a `response` frame carrying the
/// same `id`; it must not answer after `deadline_ms` and must not apply the operation to another
/// connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequestFrame {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub v: u32,
    /// Always `"request"`.
    #[serde(rename = "type")]
    pub frame_type: String,
    /// 128-bit random request id rendered as 32 lower-case hex characters.
    pub id: String,
    /// One of [`DEVICE_BRIDGE_CAPABILITIES`].
    pub op: String,
    /// Server-side deadline in milliseconds; the device aborts when it elapses.
    pub deadline_ms: u64,
    /// Project binding of the operation (must match the connection's ticket binding).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Opaque device root id for file operations (never an absolute server-side path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    /// Operation parameters (JSON object).
    pub params: Value,
}

impl DeviceRequestFrame {
    /// Construct a request frame for a whitelisted operation.
    pub fn new(
        id: String,
        op: DeviceOp,
        deadline_ms: u64,
        project_id: Option<String>,
        root_id: Option<String>,
        params: Value,
    ) -> Self {
        Self {
            v: DEVICE_BRIDGE_PROTOCOL_VERSION,
            frame_type: "request".to_owned(),
            id,
            op: op.as_str().to_owned(),
            deadline_ms,
            project_id,
            root_id,
            params,
        }
    }

    /// Whether this frame is a well-formed whitelisted request.
    pub fn is_valid(&self) -> bool {
        self.v == DEVICE_BRIDGE_PROTOCOL_VERSION
            && self.frame_type == "request"
            && valid_request_id(&self.id)
            && DeviceOp::parse(&self.op).is_some()
            && self.deadline_ms > 0
            && self.params.is_object()
    }
}

/// Server-to-client `cancel` frame. Sent when an in-flight request timed out or the caller went
/// away before a response arrived. A cancel is best-effort: the operation may already have run
/// and a late response for the same id is ignored by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceCancelFrame {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub v: u32,
    /// Always `"cancel"`.
    #[serde(rename = "type")]
    pub frame_type: String,
    /// The request id being cancelled.
    pub id: String,
}

impl DeviceCancelFrame {
    /// Construct a cancel frame for one request id.
    pub fn new(id: String) -> Self {
        Self {
            v: DEVICE_BRIDGE_PROTOCOL_VERSION,
            frame_type: "cancel".to_owned(),
            id,
        }
    }
}

/// Client-to-server `response` frame. The device echoes the request id and reports either a
/// result object (`ok: true`) or a stable error (`ok: false`). Fields are mutually exclusive and
/// unknown fields are rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceResponseFrame {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`].
    pub v: u32,
    /// Always `"response"`.
    #[serde(rename = "type")]
    pub frame_type: String,
    /// The id of the request being answered.
    pub id: String,
    /// Whether the operation succeeded on the device.
    pub ok: bool,
    /// Result object when `ok` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Stable error when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DeviceBridgeError>,
}

/// Validated content of a `response` frame.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceReply {
    /// `ok: true` with an object result.
    Result(Value),
    /// `ok: false` with a syntactically valid stable error (the message is never forwarded
    /// verbatim; the server uses [`device_error_message`]).
    Error(DeviceBridgeError),
}

impl DeviceResponseFrame {
    /// Validate the frame against the contract. Returns a short internal reason on violation;
    /// the connection is closed with [`DEVICE_WS_CLOSE_PROTOCOL_ERROR`] and in-flight requests
    /// fail.
    pub fn validate(&self) -> Result<DeviceReply, &'static str> {
        if self.v != DEVICE_BRIDGE_PROTOCOL_VERSION || self.frame_type != "response" {
            return Err("unsupported response frame");
        }
        if !valid_request_id(&self.id) {
            return Err("invalid response request id");
        }
        match (self.ok, self.result.as_ref(), self.error.as_ref()) {
            (true, Some(Value::Object(_)), None) => Ok(DeviceReply::Result(
                self.result.clone().unwrap_or(Value::Null),
            )),
            (false, None, Some(error)) if valid_bridge_error(error) => {
                Ok(DeviceReply::Error(error.clone()))
            }
            _ => Err("inconsistent response frame"),
        }
    }
}

/// Whether `raw` is a syntactically valid server-generated request id.
pub fn valid_request_id(raw: &str) -> bool {
    raw.len() == DEVICE_REQUEST_ID_CHARS && raw.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_bridge_error(error: &DeviceBridgeError) -> bool {
    let code = error.code.as_bytes();
    !code.is_empty()
        && code.len() <= 64
        && code.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
        && !error.message.chars().any(char::is_control)
        && error.message.chars().count() <= 200
}

/// Stable, server-authored message for a device error code. Device-supplied message text is
/// never forwarded (it could contain absolute paths or other local details).
pub fn device_error_message(code: &str) -> &'static str {
    match code {
        "fs.not_found" => "file or directory not found",
        "fs.outside_root" => "path is outside the approved root",
        "fs.too_large" => "file exceeds the requested size limit",
        "fs.invalid_path" => "path is not a valid relative path",
        "fs.denied" => "the device denied access to this path",
        "cua.consent_denied" => "the cua call was not approved on the device",
        "cua.timeout" => "the cua call timed out on the device",
        "cua.unavailable" => "cua is unavailable on the device",
        "cua.result_unknown" => "the cua result is unknown",
        "op.unsupported" => "the device does not support this operation",
        _ => "device operation failed",
    }
}

/// Validate a relative file path sent to the device. Only forward-slash separated relative
/// paths are accepted: no absolute/drive/UNC/`\\?\` forms, no backslashes, no ADS colons, no
/// control characters, no `.`/`..` segments, no trailing dots/spaces, no Windows reserved device
/// names, and bounded length/segments. The device must run its own canonicalization and
/// root-containment check in addition to this lexical check.
///
/// `allow_current_dir` additionally permits the single path `.` (used by `fs.list`).
pub fn valid_relative_path(raw: &str, allow_current_dir: bool) -> bool {
    if raw.is_empty() || raw.chars().count() > DEVICE_FS_PATH_MAX_CHARS {
        return false;
    }
    if raw == "." {
        return allow_current_dir;
    }
    if raw.starts_with('/')
        || raw.contains('\\')
        || raw.contains('\0')
        || raw.contains(':')
        || raw.chars().any(char::is_control)
    {
        return false;
    }
    let segments: Vec<&str> = raw.split('/').collect();
    if segments.len() > DEVICE_FS_PATH_MAX_SEGMENTS {
        return false;
    }
    segments.iter().all(|segment| {
        !segment.is_empty()
            && *segment != "."
            && *segment != ".."
            && segment.chars().count() <= 255
            && !segment.ends_with('.')
            && !segment.ends_with(' ')
            && !reserved_windows_name(segment)
    })
}

fn reserved_windows_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        _ => {
            stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit()
                && stem.as_bytes()[3] != b'0'
        }
    }
}

/// Canonical compact JSON with object keys sorted recursively. Used only for hashing operation
/// arguments so semantically identical objects hash identically regardless of key order.
pub fn canonical_json_string(value: &Value) -> String {
    let mut output = String::new();
    write_canonical_json(&mut output, value);
    output
}

fn write_canonical_json(output: &mut String, value: &Value) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            output.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(key) {
                    output.push_str(&encoded);
                }
                output.push(':');
                if let Some(inner) = map.get(key) {
                    write_canonical_json(output, inner);
                }
            }
            output.push('}');
        }
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical_json(output, item);
            }
            output.push(']');
        }
        other => {
            if let Ok(encoded) = serde_json::to_string(other) {
                output.push_str(&encoded);
            }
        }
    }
}

/// SHA-256 (lower-case hex) of the canonical JSON of `cua.call` arguments. This is the value the
/// HTTP caller must put in `approval.arguments_sha256` and that the server forwards in the
/// device-bound `consent.arguments_sha256`.
pub fn arguments_sha256(arguments: &Value) -> String {
    let digest = Sha256::digest(canonical_json_string(arguments).as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Validate and sanitize an `fs.list` result: the path must echo the request, entries must not
/// exceed the requested limit, and only `name`/`kind`/`size` are kept. Returns `None` for any
/// violation (surfaced as a protocol error for that request).
pub fn validate_fs_list_result(
    result: &Value,
    requested_path: &str,
    limit: usize,
) -> Option<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        path: String,
        entries: Vec<Entry>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        name: String,
        kind: String,
        #[serde(default)]
        size: Option<u64>,
    }
    let wire = Wire::deserialize(result).ok()?;
    if wire.path != requested_path || wire.entries.len() > limit {
        return None;
    }
    let mut entries = Vec::with_capacity(wire.entries.len());
    for entry in wire.entries {
        if entry.name.is_empty()
            || entry.name.chars().count() > 255
            || entry.name == "."
            || entry.name == ".."
            || entry.name.contains('/')
            || entry.name.contains('\\')
            || entry.name.contains(':')
            || entry.name.chars().any(char::is_control)
        {
            return None;
        }
        let kind = match entry.kind.as_str() {
            "file" | "dir" | "symlink" | "other" => entry.kind.as_str(),
            _ => return None,
        };
        if entry.size.is_some() && kind != "file" {
            return None;
        }
        entries.push(serde_json::json!({
            "name": entry.name,
            "kind": kind,
            "size": entry.size,
        }));
    }
    Some(serde_json::json!({ "path": requested_path, "entries": entries }))
}

/// Validate and sanitize an `fs.read` result: standard base64, declared size equals the decoded
/// length, and both stay within the caller's `max_bytes` and the server hard cap.
pub fn validate_fs_read_result(result: &Value, max_bytes: u64) -> Option<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        encoding: String,
        data: String,
        size: u64,
    }
    let wire = Wire::deserialize(result).ok()?;
    if wire.encoding != "base64" {
        return None;
    }
    let decoded = decode_base64(&wire.data)?;
    if decoded.len() as u64 != wire.size
        || wire.size > max_bytes
        || wire.size > DEVICE_FS_READ_MAX_BYTES
    {
        return None;
    }
    Some(serde_json::json!({
        "encoding": "base64",
        "data": wire.data,
        "size": wire.size,
    }))
}

/// Validate and sanitize a `cua.list` result: at most [`DEVICE_CUA_LIST_MAX_TOOLS`] tools, each
/// with a bounded control-free name, optional bounded description, and optional object
/// `inputSchema`. Unknown tool fields are dropped.
pub fn validate_cua_list_result(result: &Value) -> Option<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        tools: Vec<Value>,
    }
    let wire = Wire::deserialize(result).ok()?;
    if wire.tools.len() > DEVICE_CUA_LIST_MAX_TOOLS {
        return None;
    }
    let mut tools = Vec::with_capacity(wire.tools.len());
    for tool in &wire.tools {
        let object = tool.as_object()?;
        let name = object.get("name")?.as_str()?;
        if name.is_empty()
            || name.chars().count() > DEVICE_CUA_TOOL_MAX_CHARS
            || name.chars().any(char::is_control)
        {
            return None;
        }
        let mut sanitized = serde_json::Map::new();
        sanitized.insert("name".to_owned(), Value::String(name.to_owned()));
        if let Some(description) = object.get("description") {
            let description = description.as_str()?;
            if description.chars().count() > DEVICE_CUA_DESCRIPTION_MAX_CHARS {
                return None;
            }
            sanitized.insert(
                "description".to_owned(),
                Value::String(description.to_owned()),
            );
        }
        if let Some(schema) = object.get("inputSchema") {
            if !schema.is_object() {
                return None;
            }
            sanitized.insert("inputSchema".to_owned(), schema.clone());
        }
        tools.push(Value::Object(sanitized));
    }
    Some(serde_json::json!({ "tools": tools }))
}

/// Validate a `cua.call` result: it must be a JSON object (content stays opaque to the server;
/// the WebSocket message size cap bounds it).
pub fn validate_cua_call_result(result: &Value) -> Option<Value> {
    result.is_object().then(|| result.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_ticket_contract_round_trips_and_carries_audience() {
        let request = DeviceTicketRequestV2 {
            bridge_version: DEVICE_BRIDGE_PROTOCOL_VERSION,
            device_id: "device-1".to_owned(),
            project_id: Some("project-1".to_owned()),
            proof: DeviceProofV2 {
                version: DEVICE_PROOF_VERSION,
                device_id: "device-1".to_owned(),
                audience: "https://team.example.test".to_owned(),
                issued_at: 1_700_000_000_000,
                nonce: "nonce".to_owned(),
                signature: "sig".to_owned(),
                public_key: "pub".to_owned(),
                key_id: "key".to_owned(),
            },
        };
        let encoded = serde_json::to_string(&request).expect("serialize");
        let decoded: DeviceTicketRequestV2 = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, request);
        assert_eq!(decoded.proof.audience, "https://team.example.test");
        assert_eq!(decoded.project_id.as_deref(), Some("project-1"));
        assert_eq!(decoded.bridge_version, 2);
        assert_eq!(decoded.proof.version, 2);

        // `project_id` stays optional for older v2 requests.
        let legacy: DeviceTicketRequestV2 = serde_json::from_str(
            r#"{
                "bridge_version": 2,
                "device_id": "device-1",
                "proof": {
                    "version": 2,
                    "device_id": "device-1",
                    "audience": "https://team.example.test",
                    "issued_at": 1,
                    "nonce": "0123456789abcdef",
                    "signature": "sig",
                    "public_key": "pub",
                    "key_id": "key"
                }
            }"#,
        )
        .expect("request without project_id");
        assert_eq!(legacy.project_id, None);
    }

    #[test]
    fn implementation_flags_match_the_real_surface() {
        assert!(std::hint::black_box(DEVICE_BRIDGE_IMPLEMENTED));
        assert!(std::hint::black_box(CUA_REMOTE_IMPLEMENTED));
        assert!(std::hint::black_box(DEVICE_MANAGEMENT_IMPLEMENTED));
        assert_eq!(
            DEVICE_BRIDGE_CAPABILITIES,
            ["fs.list", "fs.read", "cua.list", "cua.call"]
        );
        assert_eq!(
            DeviceOp::ALL.map(DeviceOp::as_str).as_slice(),
            DEVICE_BRIDGE_CAPABILITIES
        );
        assert_eq!(DeviceOp::parse("fs.read"), Some(DeviceOp::FsRead));
        assert_eq!(DeviceOp::parse("cua.call"), Some(DeviceOp::CuaCall));
        for unsupported in ["fs.write", "cua.consent", "browser.click", "", "FS.READ"] {
            assert_eq!(DeviceOp::parse(unsupported), None, "{unsupported}");
        }
        assert!(DeviceOp::CuaCall.is_cua());
        assert!(DeviceOp::CuaList.is_cua());
        assert!(!DeviceOp::FsList.is_cua());
        assert_eq!(DEVICE_WS_SUBPROTOCOL, "chiron-device.v2");
        assert_eq!(DEVICE_TICKET_TTL_SECS, 60);
        assert_eq!(DEVICE_BRIDGE_PROTOCOL_VERSION, 2);
        assert_eq!(DEVICE_PROOF_VERSION, 2);
    }

    #[test]
    fn canonical_proof_text_is_fixed_order_lf_separated() {
        assert_eq!(
            canonical_proof_text(
                "device-1",
                "https://team.example.test",
                1_700_000_000_000,
                "nonce"
            ),
            "chiron-device-proof/v2\ndevice-1\nhttps://team.example.test\n1700000000000\nnonce"
        );
    }

    #[test]
    fn ed25519_spki_helpers_are_strict_and_key_id_is_spki_hash_prefix() {
        let raw = [7u8; 32];
        let spki = ed25519_spki_from_raw(&raw);
        assert_eq!(spki.len(), 44);
        assert_eq!(ed25519_raw_from_spki(&spki), Some(raw));
        let key_id = device_key_id(&spki).expect("key id");
        assert_eq!(key_id.len(), 32);
        assert!(key_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(key_id, {
            let digest = Sha256::digest(spki);
            digest[..16]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        });

        // Wrong prefix, wrong length, and trailing bytes are rejected.
        let mut wrong_algorithm = spki;
        wrong_algorithm[4] = 0x05;
        assert_eq!(ed25519_raw_from_spki(&wrong_algorithm), None);
        assert_eq!(ed25519_raw_from_spki(&spki[..43]), None);
        let mut trailing = spki.to_vec();
        trailing.push(0);
        assert_eq!(ed25519_raw_from_spki(&trailing), None);
        assert_eq!(device_key_id(&spki[..43]), None);
    }

    #[test]
    fn base64_decoder_accepts_padded_and_unpadded_but_not_whitespace() {
        assert_eq!(decode_base64("AQID"), Some(vec![1, 2, 3]));
        assert_eq!(decode_base64("AQI="), Some(vec![1, 2]));
        assert_eq!(decode_base64("AQI"), Some(vec![1, 2]));
        assert_eq!(decode_base64("AQ ID"), None);
        assert_eq!(decode_base64("***"), None);
    }

    #[test]
    fn ready_frame_parses_documented_shape_and_rejects_unknown_fields() {
        let ready: DeviceReadyFrame = serde_json::from_str(
            r#"{
                "v": 2,
                "type": "ready",
                "protocol": 2,
                "device_id": "device-1",
                "project_id": "project-1",
                "client_version": "V2.270101.1",
                "cua": {"version": "0.73.7"},
                "capabilities": ["fs.read", "cua"]
            }"#,
        )
        .expect("ready");
        assert_eq!(ready.frame_type, "ready");
        assert_eq!(ready.device_id, "device-1");
        assert_eq!(ready.project_id.as_deref(), Some("project-1"));
        assert_eq!(ready.client_version, "V2.270101.1");
        assert_eq!(ready.capabilities, vec!["fs.read", "cua"]);
        assert!(ready.cua.is_some());

        let unknown = serde_json::from_str::<DeviceReadyFrame>(
            r#"{
                "v": 2,
                "type": "ready",
                "protocol": 2,
                "device_id": "device-1",
                "client_version": "v",
                "unexpected": true
            }"#,
        );
        assert!(unknown.is_err());
    }

    #[test]
    fn request_and_cancel_frames_round_trip_and_enforce_the_whitelist() {
        let id = "0123456789abcdef0123456789abcdef".to_owned();
        let frame = DeviceRequestFrame::new(
            id.clone(),
            DeviceOp::FsRead,
            15_000,
            Some("project-1".to_owned()),
            Some("root-1".to_owned()),
            serde_json::json!({ "path": "docs/a.txt", "max_bytes": 16 }),
        );
        let encoded = serde_json::to_string(&frame).expect("serialize request");
        let value: Value = serde_json::from_str(&encoded).expect("request json");
        assert_eq!(value["v"], 2);
        assert_eq!(value["type"], "request");
        assert_eq!(value["id"], id.as_str());
        assert_eq!(value["op"], "fs.read");
        assert_eq!(value["deadline_ms"], 15_000);
        assert_eq!(value["project_id"], "project-1");
        assert_eq!(value["root_id"], "root-1");
        assert_eq!(value["params"]["path"], "docs/a.txt");
        let decoded: DeviceRequestFrame = serde_json::from_str(&encoded).expect("decode request");
        assert_eq!(decoded, frame);
        assert!(decoded.is_valid());

        let scopedless = DeviceRequestFrame::new(
            id.clone(),
            DeviceOp::CuaList,
            1_000,
            None,
            None,
            serde_json::json!({}),
        );
        assert!(
            serde_json::to_value(&scopedless)
                .expect("value")
                .get("project_id")
                .is_none()
        );
        assert!(scopedless.is_valid());

        let mut unsupported = frame.clone();
        unsupported.op = "fs.write".to_owned();
        assert!(!unsupported.is_valid());
        let mut bad_id = frame.clone();
        bad_id.id = "short".to_owned();
        assert!(!bad_id.is_valid());
        let mut zero_deadline = frame;
        zero_deadline.deadline_ms = 0;
        assert!(!zero_deadline.is_valid());

        let cancel = DeviceCancelFrame::new(id.clone());
        assert_eq!(
            serde_json::to_value(&cancel).expect("cancel json"),
            serde_json::json!({ "v": 2, "type": "cancel", "id": id })
        );
    }

    #[test]
    fn response_frames_require_exactly_one_of_result_or_error() {
        let id = "abcdefabcdefabcdefabcdefabcdefab".to_owned();
        let ok: DeviceResponseFrame = serde_json::from_value(serde_json::json!({
            "v": 2, "type": "response", "id": id, "ok": true, "result": { "x": 1 }
        }))
        .expect("ok response");
        assert_eq!(
            ok.validate(),
            Ok(DeviceReply::Result(serde_json::json!({ "x": 1 })))
        );

        let error: DeviceResponseFrame = serde_json::from_value(serde_json::json!({
            "v": 2, "type": "response", "id": id, "ok": false,
            "error": { "code": "fs.not_found", "message": "C:\\Users\\secret" }
        }))
        .expect("error response");
        assert_eq!(
            error.validate(),
            Ok(DeviceReply::Error(DeviceBridgeError {
                code: "fs.not_found".to_owned(),
                message: "C:\\Users\\secret".to_owned(),
            }))
        );
        // Device-supplied text is never forwarded; the server uses a fixed message.
        assert!(!device_error_message("fs.not_found").contains("secret"));
        assert_eq!(
            device_error_message("unknown.code"),
            "device operation failed"
        );

        let both = DeviceResponseFrame {
            ok: true,
            result: Some(serde_json::json!({})),
            error: Some(DeviceBridgeError {
                code: "x".to_owned(),
                message: "y".to_owned(),
            }),
            ..ok.clone()
        };
        assert!(both.validate().is_err());
        let neither = DeviceResponseFrame {
            result: None,
            error: None,
            ..ok.clone()
        };
        assert!(neither.validate().is_err());
        let non_object = DeviceResponseFrame {
            result: Some(serde_json::json!([1, 2])),
            ..ok.clone()
        };
        assert!(non_object.validate().is_err());
        let wrong_type = DeviceResponseFrame {
            frame_type: "event".to_owned(),
            ..ok.clone()
        };
        assert!(wrong_type.validate().is_err());
        let mut wrong_version = ok.clone();
        wrong_version.v = 1;
        assert!(wrong_version.validate().is_err());
        let mut bad_id = ok.clone();
        bad_id.id = "not-hex".to_owned();
        assert!(bad_id.validate().is_err());
        let mut uppercase_error_code: DeviceResponseFrame = error;
        uppercase_error_code.error.as_mut().expect("error").code = "FS.Secret".to_owned();
        assert!(uppercase_error_code.validate().is_err());

        // Unknown and missing fields are rejected by the deserializer.
        assert!(
            serde_json::from_value::<DeviceResponseFrame>(serde_json::json!({
                "v": 2, "type": "response", "id": id, "ok": true, "result": {}, "extra": 1
            }))
            .is_err()
        );
        let missing_result: DeviceResponseFrame = serde_json::from_value(serde_json::json!({
            "v": 2, "type": "response", "id": id, "ok": true
        }))
        .expect("optional fields deserialize");
        assert!(missing_result.validate().is_err());
    }

    #[test]
    fn canonical_arguments_hash_is_key_order_independent() {
        let first = serde_json::json!({
            "b": 2,
            "a": 1,
            "nested": { "z": [1, { "q": true, "p": null }], "y": "x" }
        });
        let second = serde_json::json!({
            "nested": { "y": "x", "z": [1, { "p": null, "q": true }] },
            "a": 1,
            "b": 2
        });
        assert_eq!(
            canonical_json_string(&first),
            canonical_json_string(&second)
        );
        assert_eq!(
            canonical_json_string(&first),
            r#"{"a":1,"b":2,"nested":{"y":"x","z":[1,{"p":null,"q":true}]}}"#
        );
        assert_eq!(arguments_sha256(&first), arguments_sha256(&second));
        assert_eq!(arguments_sha256(&first).len(), 64);
        assert_ne!(arguments_sha256(&first), arguments_sha256(&second["a"]));
        assert_eq!(
            arguments_sha256(&serde_json::json!({})),
            Sha256::digest(b"{}")
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
    }

    #[test]
    fn relative_paths_reject_escapes_absolute_and_windows_forms() {
        for allowed in [
            "a.txt",
            "docs/readme.md",
            "a/b/c",
            "naïve.txt",
            "file with space.txt",
            "COM10",
            "con2.txt",
        ] {
            assert!(valid_relative_path(allowed, false), "{allowed}");
        }
        assert!(valid_relative_path(".", true));
        assert!(!valid_relative_path(".", false));

        let long_segment = "a".repeat(256);
        let too_many_segments = vec!["dir"; 33].join("/");
        let mut rejected: Vec<&str> = vec![
            "",
            "..",
            "../x",
            "a/../b",
            "a/./b",
            "/abs",
            "//server/share",
            "C:/x",
            "C:\\x",
            "a\\b",
            "a//b",
            "a/",
            "a:b",
            "a\0b",
            "a\nb",
            "CON",
            "con.txt",
            "NUL",
            "COM1",
            "LPT9",
            "a.",
            "a ",
            &long_segment,
            &too_many_segments,
        ];
        let long_path = "a".repeat(1025);
        rejected.push(&long_path);
        for bad in rejected {
            assert!(!valid_relative_path(bad, true), "{bad:?}");
        }
    }

    #[test]
    fn file_and_cua_results_are_sanitized_and_bounded() {
        let listed = validate_fs_list_result(
            &serde_json::json!({
                "path": ".",
                "entries": [
                    { "name": "a.txt", "kind": "file", "size": 3 },
                    { "name": "docs", "kind": "dir" }
                ]
            }),
            ".",
            2,
        )
        .expect("valid list");
        assert_eq!(listed["entries"].as_array().expect("entries").len(), 2);
        assert_eq!(listed["entries"][1]["size"], Value::Null);

        for bad in [
            serde_json::json!({ "path": "other", "entries": [] }),
            serde_json::json!({ "path": ".", "entries": [{ "name": "a", "kind": "file", "size": 1, "extra": 1 }] }),
            serde_json::json!({ "path": ".", "entries": [
                { "name": "a", "kind": "file" }, { "name": "b", "kind": "file" }, { "name": "c", "kind": "file" }
            ] }),
            serde_json::json!({ "path": ".", "entries": [{ "name": "..", "kind": "dir" }] }),
            serde_json::json!({ "path": ".", "entries": [{ "name": "a/b", "kind": "file" }] }),
            serde_json::json!({ "path": ".", "entries": [{ "name": "d", "kind": "dir", "size": 1 }] }),
            serde_json::json!({ "path": ".", "entries": [{ "name": "a", "kind": "weird" }] }),
            serde_json::json!({ "path": ".", "entries": "not-an-array" }),
        ] {
            assert!(validate_fs_list_result(&bad, ".", 2).is_none(), "{bad}");
        }

        let data = encode_base64(b"abc");
        let read = validate_fs_read_result(
            &serde_json::json!({ "encoding": "base64", "data": data, "size": 3 }),
            3,
        )
        .expect("valid read");
        assert_eq!(read["size"], 3);
        assert_eq!(read["data"], data);
        assert_eq!(
            validate_fs_read_result(
                &serde_json::json!({ "encoding": "base64", "data": "", "size": 0 }),
                0
            )
            .expect("empty read")["size"],
            0
        );
        assert!(
            validate_fs_read_result(
                &serde_json::json!({ "encoding": "base64", "data": data, "size": 3 }),
                2
            )
            .is_none(),
            "result larger than the requested max_bytes is rejected"
        );
        for bad in [
            serde_json::json!({ "encoding": "base64", "data": data, "size": 4 }),
            serde_json::json!({ "encoding": "utf8", "data": data, "size": 3 }),
            serde_json::json!({ "encoding": "base64", "data": "***", "size": 3 }),
            serde_json::json!({ "encoding": "base64", "data": data, "size": 3, "extra": 1 }),
        ] {
            assert!(validate_fs_read_result(&bad, 3).is_none(), "{bad}");
        }

        let tools = validate_cua_list_result(&serde_json::json!({
            "tools": [
                { "name": "click", "description": "d", "inputSchema": { "type": "object" }, "extra": "x" },
                { "name": "type" }
            ]
        }))
        .expect("valid tools");
        assert!(tools["tools"][0].get("extra").is_none());
        assert_eq!(tools["tools"][0]["inputSchema"]["type"], "object");
        for bad in [
            serde_json::json!({ "tools": [{ "name": "" }] }),
            serde_json::json!({ "tools": [{ "name": "x", "inputSchema": 1 }] }),
            serde_json::json!({ "tools": [{ "name": "x" }], "extra": true }),
            serde_json::json!({ "tools": "nope" }),
        ] {
            assert!(validate_cua_list_result(&bad).is_none(), "{bad}");
        }

        assert!(validate_cua_call_result(&serde_json::json!({ "content": [] })).is_some());
        assert!(validate_cua_call_result(&serde_json::json!([1, 2])).is_none());
    }
}
