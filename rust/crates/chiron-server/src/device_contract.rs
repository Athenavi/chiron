//! Device-bridge v2 wire contract types, constants, and pure encoding helpers.
//!
//! This slice implements the **server side** of certificate-free device identity and the
//! connection bootstrap: Ed25519 proof verification, TOFU public-key binding, one-time
//! short-lived tickets, and the authenticated `chiron-device.v2` WebSocket hello/ready,
//! heartbeat, read-timeout, single-connection replacement, and revocation lifecycle.
//!
//! Deliberately **not** implemented here (or anywhere in this server build):
//! - no CUA operations (`cua.list` / `cua.call` / consent) and no cua-driver or browser launch;
//! - no filesystem operations (`fs.*`), roots, write leases, or project capability routing;
//! - no desktop device client, DPAPI key storage, or ticket-request helper on the client;
//! - no multi-instance ticket/hub coordination (tickets and connections are process-local, so
//!   this is a single-instance server slice) and no PostgreSQL backend.
//!
//! Server capability truth: [`DEVICE_BRIDGE_IMPLEMENTED`] and
//! [`DEVICE_MANAGEMENT_IMPLEMENTED`] are `true`; [`CUA_REMOTE_IMPLEMENTED`] remains `false`.
//! The WebSocket `hello.capabilities` list is intentionally empty because no device operation
//! can be requested through the bridge yet.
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

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Device-bridge v2 is implemented in this server build.
pub const DEVICE_BRIDGE_IMPLEMENTED: bool = true;
/// Remote CUA is not implemented in this server build.
pub const CUA_REMOTE_IMPLEMENTED: bool = false;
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
/// bridge connection. No HTTP operation endpoint exists in this slice.
pub const DEVICE_ERROR_OFFLINE: &str = "device.offline";
/// Capabilities advertised in `hello`; empty because no device operation is implemented yet.
pub const DEVICE_BRIDGE_CAPABILITIES: &[&str] = &[];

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
/// accepted for forward compatibility but do not enable any operation in this slice.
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
    /// Optional CUA metadata; ignored because remote CUA is not implemented.
    #[serde(default)]
    pub cua: Option<Value>,
    /// Optional adapter capability labels; ignored and not granted by this server.
    #[serde(default)]
    pub capabilities: Vec<String>,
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
        assert!(!std::hint::black_box(CUA_REMOTE_IMPLEMENTED));
        assert!(std::hint::black_box(DEVICE_MANAGEMENT_IMPLEMENTED));
        assert!(DEVICE_BRIDGE_CAPABILITIES.is_empty());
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
}
