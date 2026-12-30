//! Device-bridge / CUA wire contract types and constants that are defined **before** the
//! implementation lands.
//!
//! Nothing in this module is wired to a live ticket store, cryptographic verifier, WebSocket
//! upgrade, or cua-driver process. The server mounts explicit `501 not_implemented` handlers for
//! these paths; the DTOs exist so a future slice can implement against a reviewed contract and
//! cannot accidentally be mistaken for working functionality. Deliberately:
//!
//! - no proof verification or signing code exists yet;
//! - no tickets are issued or stored;
//! - [`DEVICE_BRIDGE_IMPLEMENTED`], [`CUA_REMOTE_IMPLEMENTED`] and
//!   [`DEVICE_MANAGEMENT_IMPLEMENTED`] remain `false`, and the server's `/v1/meta` and
//!   `/v1/client/config` report those capabilities as `false`.
//!
//! The v2 design (see `reports/production-remote-cua-design.md`) requires: an Ed25519 proof bound
//! to the API base URL (`audience`), a one-time ≤60 s ticket sent in the WebSocket handshake
//! `Authorization` header (not a URL query parameter), the `chiron-device.v2` subprotocol, a
//! server-authenticated device identity (DPAPI on the Windows client), and an explicit local
//! consent gate before any cua-driver call. None of that is implemented in this slice.

use serde::{Deserialize, Serialize};

/// The v2 device-bridge protocol is not implemented in this server build.
pub const DEVICE_BRIDGE_IMPLEMENTED: bool = false;
/// Remote CUA is not implemented in this server build.
pub const CUA_REMOTE_IMPLEMENTED: bool = false;
/// Server-side device listing/revocation is not implemented in this server build.
pub const DEVICE_MANAGEMENT_IMPLEMENTED: bool = false;

/// Proposed v2 WebSocket protocol version.
pub const DEVICE_BRIDGE_PROTOCOL_VERSION: u32 = 2;
/// Proposed v2 device proof version.
pub const DEVICE_PROOF_VERSION: u32 = 2;
/// Proposed one-time ticket lifetime ceiling.
pub const DEVICE_TICKET_TTL_SECS: u64 = 60;
/// WebSocket subprotocol name (sent in `Sec-WebSocket-Protocol`).
pub const DEVICE_WS_SUBPROTOCOL: &str = "chiron-device.v2";
/// Ticket exchange endpoint (also mounted as a 501 stub by this server).
pub const DEVICE_TICKET_PATH: &str = "/v1/device-fs/ticket";
/// Device WebSocket endpoint (also mounted as a 501 stub by this server).
pub const DEVICE_WS_PATH: &str = "/ws/device-fs";
/// Device listing endpoint (also mounted as a 501 stub by this server).
pub const DEVICES_PATH: &str = "/v1/devices";
/// Device deletion route template (axum path-parameter form).
pub const DEVICE_ITEM_PATH: &str = "/v1/devices/{id}";
/// Maximum message size proposed for the v2 bridge.
pub const DEVICE_MAX_MESSAGE_BYTES: u64 = 1024 * 1024;

/// Proof fields proposed for the v2 ticket request.
///
/// `issued_at` is Unix milliseconds. The canonical signature text is intentionally **not**
/// implemented here; adding proof signing/verification without real server and client tests
/// would create a false security surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceProofV2 {
    /// Must be [`DEVICE_PROOF_VERSION`] when implemented.
    pub version: u32,
    /// Stable per-install device identifier (an identifier, not a credential).
    pub device_id: String,
    /// Canonical API base URL this proof is bound to (prevents cross-server replay).
    pub audience: String,
    /// Unix milliseconds.
    pub issued_at: i64,
    /// CSPRNG nonce, single use.
    pub nonce: String,
    /// Ed25519 signature over the canonical proof text, base64.
    pub signature: String,
    /// Ed25519 public key, SPKI-DER base64.
    pub public_key: String,
    /// SHA-256 of the SPKI (first 16 bytes, hex), matching the server's binding key.
    pub key_id: String,
}

/// Proposed v2 ticket exchange request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTicketRequestV2 {
    /// Must be [`DEVICE_BRIDGE_PROTOCOL_VERSION`] when implemented.
    pub bridge_version: u32,
    /// Device identifier, repeated here for binding clarity.
    pub device_id: String,
    /// Ownership proof.
    pub proof: DeviceProofV2,
}

/// Proposed v2 ticket exchange response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceTicketResponseV2 {
    /// One-time ticket value (never logged or persisted in plaintext by the server).
    pub ticket: String,
    /// Ticket lifetime in seconds (≤ [`DEVICE_TICKET_TTL_SECS`]).
    pub expires_in: u64,
    /// Protocol version selected by the server.
    pub protocol: u32,
}

/// Stable error body proposed for device-bridge frames. Not used by the 501 stubs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceBridgeError {
    /// Stable machine-readable code.
    pub code: String,
    /// Short human-readable, redacted message.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_ticket_contract_round_trips_and_carries_audience() {
        let request = DeviceTicketRequestV2 {
            bridge_version: DEVICE_BRIDGE_PROTOCOL_VERSION,
            device_id: "device-1".to_owned(),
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
        assert_eq!(decoded.bridge_version, 2);
        assert_eq!(decoded.proof.version, 2);
    }

    #[test]
    fn unimplemented_flags_are_false_and_paths_match_the_design() {
        assert!(!std::hint::black_box(DEVICE_BRIDGE_IMPLEMENTED));
        assert!(!std::hint::black_box(CUA_REMOTE_IMPLEMENTED));
        assert!(!std::hint::black_box(DEVICE_MANAGEMENT_IMPLEMENTED));
        assert_eq!(DEVICE_WS_SUBPROTOCOL, "chiron-device.v2");
        assert_eq!(DEVICE_TICKET_TTL_SECS, 60);
        assert_eq!(DEVICE_BRIDGE_PROTOCOL_VERSION, 2);
    }
}
