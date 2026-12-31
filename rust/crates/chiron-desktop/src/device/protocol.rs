//! Wire types and pure helpers for the desktop side of device-bridge v2.
//!
//! These definitions mirror the server contract in `chiron-server::device_contract` field for
//! field. The server re-validates every frame; the desktop repeats the lexical checks and all
//! cryptographic checks locally so a compromised or buggy server cannot widen the local
//! authority (paths, sizes, consent).

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) const DEVICE_BRIDGE_PROTOCOL_VERSION: u32 = 2;
pub(crate) const DEVICE_PROOF_VERSION: u32 = 2;
pub(crate) const DEVICE_WS_SUBPROTOCOL: &str = "chiron-device.v2";
pub(crate) const DEVICE_TICKET_PATH: &str = "/v1/device-fs/ticket";
pub(crate) const DEVICE_WS_PATH: &str = "/ws/device-fs";
pub(crate) const DEVICE_MAX_MESSAGE_BYTES: u64 = 1024 * 1024;
pub(crate) const DEVICE_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
pub(crate) const DEVICE_HEARTBEAT_MIN_MS: u64 = 10;
pub(crate) const DEVICE_HEARTBEAT_MAX_MS: u64 = 300_000;

pub(crate) const DEVICE_FS_READ_MAX_BYTES: u64 = 512 * 1024;
pub(crate) const DEVICE_FS_LIST_DEFAULT_LIMIT: u16 = 200;
pub(crate) const DEVICE_FS_LIST_MAX_LIMIT: u16 = 500;
pub(crate) const DEVICE_FS_PATH_MAX_CHARS: usize = 1024;
pub(crate) const DEVICE_FS_PATH_MAX_SEGMENTS: usize = 32;
pub(crate) const DEVICE_CUA_ARGUMENTS_MAX_BYTES: usize = 64 * 1024;
pub(crate) const DEVICE_CUA_MAX_TOOLS: usize = 512;
pub(crate) const DEVICE_CUA_TOOL_MAX_CHARS: usize = 128;
pub(crate) const DEVICE_CUA_DESCRIPTION_MAX_CHARS: usize = 8192;
pub(crate) const DEVICE_REQUEST_ID_CHARS: usize = 32;

/// Opaque root id for the single locally configured workspace root.
pub(crate) const WORKSPACE_ROOT_ID: &str = "workspace";

pub(crate) const OP_FS_LIST: &str = "fs.list";
pub(crate) const OP_FS_READ: &str = "fs.read";
pub(crate) const OP_CUA_LIST: &str = "cua.list";
pub(crate) const OP_CUA_CALL: &str = "cua.call";

pub(crate) const WS_CLOSE_PROTOCOL_ERROR: u16 = 4400;
pub(crate) const WS_CLOSE_TOKEN_REVOKED: u16 = 4401;
pub(crate) const WS_CLOSE_DEVICE_REVOKED: u16 = 4403;
pub(crate) const WS_CLOSE_READY_TIMEOUT: u16 = 4408;
pub(crate) const WS_CLOSE_REPLACED: u16 = 4409;

/// Server error-code mirrors kept for wire compatibility; the desktop currently classifies
/// ticket failures by HTTP status and only consumes the revoked/key-mismatch codes.
#[allow(dead_code)]
pub(crate) const ERROR_DEVICE_PROOF_INVALID: &str = "device_proof_invalid";
#[allow(dead_code)]
pub(crate) const ERROR_DEVICE_TICKET_INVALID: &str = "device_ticket_invalid";
pub(crate) const ERROR_DEVICE_REVOKED: &str = "device_revoked";
pub(crate) const ERROR_DEVICE_KEY_MISMATCH: &str = "device_key_mismatch";

/// ASN.1 DER prefix of an Ed25519 SubjectPublicKeyInfo; the raw 32-byte key follows it.
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Canonical UTF-8 proof text signed by the device key (LF-separated, fixed order).
pub(crate) fn canonical_proof_text(
    device_id: &str,
    audience: &str,
    issued_at: i64,
    nonce: &str,
) -> String {
    format!("chiron-device-proof/v2\n{device_id}\n{audience}\n{issued_at}\n{nonce}")
}

/// Encode a raw 32-byte Ed25519 public key as a 44-byte SPKI-DER structure.
pub(crate) fn ed25519_spki_from_raw(raw_public_key: &[u8; 32]) -> [u8; 44] {
    let mut spki = [0u8; 44];
    spki[..ED25519_SPKI_PREFIX.len()].copy_from_slice(&ED25519_SPKI_PREFIX);
    spki[ED25519_SPKI_PREFIX.len()..].copy_from_slice(raw_public_key);
    spki
}

/// Lower-case hex of the first 16 bytes of SHA-256(SPKI).
pub(crate) fn device_key_id(spki: &[u8]) -> String {
    let digest = Sha256::digest(spki);
    let mut key_id = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(&mut key_id, "{byte:02x}");
    }
    key_id
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// `device_id` rule (mirrors the server): 1..=128 ASCII alphanumerics or `-_.:`.
pub(crate) fn valid_identifier(raw: &str, max: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// Server-generated request ids: 32 ASCII hex characters rendered lower-case.
pub(crate) fn valid_request_id(raw: &str) -> bool {
    raw.len() == DEVICE_REQUEST_ID_CHARS
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Validate a relative path forwarded by the server. Stricter than the server's lexical check:
/// also rejects characters Windows cannot represent and reserved DOS device names (including
/// COM0/LPT0 and CONIN$/CONOUT$/CLOCK$) so no path reaches canonicalization or the filesystem.
pub(crate) fn valid_relative_path(raw: &str, allow_current_dir: bool) -> bool {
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
            && !segment
                .chars()
                .any(|ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
            && !reserved_windows_name(segment)
    })
}

fn reserved_windows_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$" => true,
        _ => {
            stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit()
        }
    }
}

/// Canonical compact JSON with object keys sorted recursively (mirrors the server).
pub(crate) fn canonical_json_string(value: &Value) -> String {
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

/// SHA-256 (lower-case hex) of the canonical JSON arguments object.
pub(crate) fn arguments_sha256(arguments: &Value) -> String {
    sha256_hex(canonical_json_string(arguments).as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceProofV2 {
    pub version: u32,
    pub device_id: String,
    pub audience: String,
    pub issued_at: i64,
    pub nonce: String,
    pub signature: String,
    pub public_key: String,
    pub key_id: String,
}

/// Request body of `POST /v1/device-fs/ticket` (field-identical to the server type).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceTicketRequestV2 {
    pub bridge_version: u32,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub proof: DeviceProofV2,
}

/// Ticket response. Deliberately no `Debug`: the ticket value must never reach logs.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceTicketResponseV2 {
    pub ticket: String,
    pub expires_in: u64,
    pub protocol: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceHelloFrame {
    pub v: u32,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub protocol: u32,
    pub device_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub heartbeat_ms: u64,
    pub max_message_bytes: u64,
    #[serde(default)]
    #[allow(dead_code)]
    /// Accepted for wire compatibility; no local policy uses the server's revision yet.
    pub policy_revision: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    /// Informational server capability labels; dispatch is decided from local capabilities.
    pub capabilities: Vec<String>,
}

/// `ready` frame (field-identical to the server's `DeviceReadyFrame`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceReadyFrame {
    pub v: u32,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub protocol: u32,
    pub device_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub client_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cua: Option<Value>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceRequestFrame {
    pub v: u32,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub id: String,
    pub op: String,
    pub deadline_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_id: Option<String>,
    pub params: Value,
}

impl DeviceRequestFrame {
    pub(crate) fn is_valid(&self) -> bool {
        self.v == DEVICE_BRIDGE_PROTOCOL_VERSION
            && self.frame_type == "request"
            && valid_request_id(&self.id)
            && self.deadline_ms > 0
            && self.params.is_object()
    }

    pub(crate) fn is_fs(&self) -> bool {
        matches!(self.op.as_str(), OP_FS_LIST | OP_FS_READ)
    }

    pub(crate) fn is_cua(&self) -> bool {
        matches!(self.op.as_str(), OP_CUA_LIST | OP_CUA_CALL)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceCancelFrame {
    pub v: u32,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub id: String,
}

impl DeviceCancelFrame {
    pub(crate) fn is_valid(&self) -> bool {
        self.v == DEVICE_BRIDGE_PROTOCOL_VERSION
            && self.frame_type == "cancel"
            && valid_request_id(&self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceBridgeError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceResponseFrame {
    pub v: u32,
    #[serde(rename = "type")]
    pub frame_type: String,
    pub id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DeviceBridgeError>,
}

/// Ticket/error envelope. `data` is boxed to keep the ticket out of ordinary error paths.
#[derive(Deserialize)]
pub(crate) struct TicketEnvelope {
    pub success: bool,
    #[serde(default)]
    pub data: Option<DeviceTicketResponseV2>,
    /// Present in error envelopes, but HTTP status/`success` already drive local failure
    /// classification; retained so the envelope still deserializes strict server replies.
    #[serde(default)]
    #[allow(dead_code)]
    pub code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_server::device_contract as server;

    #[test]
    fn proof_text_and_key_id_match_the_server_contract() {
        let text = canonical_proof_text(
            "device-1",
            "https://team.example.test",
            1_700_000_000_000,
            "nonce-0123456789",
        );
        assert_eq!(
            text,
            server::canonical_proof_text(
                "device-1",
                "https://team.example.test",
                1_700_000_000_000,
                "nonce-0123456789"
            )
        );
        let spki = ed25519_spki_from_raw(&[7u8; 32]);
        assert_eq!(
            device_key_id(&spki),
            server::device_key_id(&spki).expect("server key id")
        );
        assert_eq!(spki.len(), 44);
    }

    #[test]
    fn path_rule_rejects_every_foreign_path_form_and_accepts_plain_relative_ones() {
        for good in [
            ".",
            "file.txt",
            "dir/file.txt",
            "a/b/c",
            "CONSOLE.txt/log",
            "conx",
        ] {
            assert!(
                valid_relative_path(good, true),
                "expected valid relative path: {good}"
            );
        }
        assert!(!valid_relative_path(".", false));
        for bad in [
            "",
            "/etc/passwd",
            "../secret",
            "a/../b",
            "a/./b",
            "a//b",
            "C:/Windows",
            "C:\\Windows",
            "\\\\server\\share",
            "\\\\?\\C:\\work",
            "dir\\file",
            "file.txt:stream",
            "file.txt::$DATA",
            "CON",
            "con.txt",
            "NUL",
            "COM1",
            "com1.log",
            "LPT9",
            "COM0",
            "CONIN$",
            "trailing.",
            "trailing ",
            "bad<name",
            "bad|name",
            "bad?name",
            "bad*name",
            "bad\"name",
            "bad\u{0001}name",
        ] {
            assert!(!valid_relative_path(bad, true), "must reject: {bad:?}");
        }
        let long_segment = "a".repeat(256);
        assert!(!valid_relative_path(&long_segment, true));
        let deep = vec!["d"; 33].join("/");
        assert!(!valid_relative_path(&deep, true));
        let too_long = "a".repeat(DEVICE_FS_PATH_MAX_CHARS + 1);
        assert!(!valid_relative_path(&too_long, true));
    }

    #[test]
    fn canonical_argument_hash_matches_the_server_hash_for_nested_objects() {
        let server_value = serde_json::json!({
            "zeta": {"b": [1, 2, {"y": true, "x": null}], "a": "text"},
            "alpha": 7,
            "nested": {"z": {"m": 1}, "a": {"b": -2.5e-3}}
        });
        let client_value: Value = serde_json::from_str(&server_value.to_string()).expect("parse");
        assert_eq!(
            arguments_sha256(&client_value),
            server::arguments_sha256(&server_value)
        );
        // Different key order of the same JSON value hashes identically.
        let reordered: Value =
            serde_json::from_str(r#"{"alpha":7,"zeta":{"a":"text","b":[1,2,{"x":null,"y":true}]},"nested":{"a":{"b":-0.0025},"z":{"m":1}}}"#)
                .expect("parse reordered");
        assert_eq!(
            arguments_sha256(&reordered),
            arguments_sha256(&client_value)
        );
    }

    #[test]
    fn ticket_request_uses_exactly_the_server_v2_fields() {
        let request = DeviceTicketRequestV2 {
            bridge_version: 2,
            device_id: "device-1".to_owned(),
            project_id: None,
            proof: DeviceProofV2 {
                version: 2,
                device_id: "device-1".to_owned(),
                audience: "https://team.example.test".to_owned(),
                issued_at: 1_700_000_000_000,
                nonce: "nonce-0123456789abcdef".to_owned(),
                signature: "c2ln".to_owned(),
                public_key: "cHVi".to_owned(),
                key_id: "0123456789abcdef0123456789abcdef".to_owned(),
            },
        };
        let json = serde_json::to_string(&request).expect("serialize");
        let parsed: server::DeviceTicketRequestV2 =
            serde_json::from_str(&json).expect("server type accepts the body");
        assert_eq!(parsed.bridge_version, 2);
        assert_eq!(parsed.device_id, "device-1");
        assert!(parsed.project_id.is_none());
        assert_eq!(parsed.proof.version, 2);
        assert_eq!(parsed.proof.audience, "https://team.example.test");
        assert!(!json.contains("project_id"));
        let back: DeviceTicketRequestV2 =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(back, request);
    }

    #[test]
    fn ready_frame_matches_the_server_type_and_carries_no_extra_fields() {
        let ready = DeviceReadyFrame {
            v: 2,
            frame_type: "ready".to_owned(),
            protocol: 2,
            device_id: "device-1".to_owned(),
            project_id: None,
            client_version: "V2.270101.1".to_owned(),
            cua: Some(serde_json::json!({"version": "0.73.7"})),
            capabilities: vec![OP_FS_LIST.to_owned(), OP_FS_READ.to_owned()],
        };
        let json = serde_json::to_string(&ready).expect("serialize");
        let parsed: server::DeviceReadyFrame =
            serde_json::from_str(&json).expect("server type accepts ready");
        assert_eq!(parsed.device_id, "device-1");
        assert_eq!(parsed.capabilities, [OP_FS_LIST, OP_FS_READ]);
        assert_eq!(
            parsed.cua.as_ref().and_then(|v| v["version"].as_str()),
            Some("0.73.7")
        );
        assert!(parsed.project_id.is_none());
    }

    #[test]
    fn response_frame_round_trips_through_the_server_type() {
        let response = DeviceResponseFrame {
            v: 2,
            frame_type: "response".to_owned(),
            id: "0123456789abcdef0123456789abcdef".to_owned(),
            ok: false,
            result: None,
            error: Some(DeviceBridgeError {
                code: "fs.outside_root".to_owned(),
                message: "path is outside the approved root".to_owned(),
            }),
        };
        let json = serde_json::to_string(&response).unwrap();
        let parsed: server::DeviceResponseFrame = serde_json::from_str(&json).unwrap();
        assert!(
            parsed.validate().is_ok(),
            "the server accepts this error frame"
        );
        assert!(!parsed.ok);
        assert_eq!(
            parsed.error.as_ref().map(|e| e.code.as_str()),
            Some("fs.outside_root")
        );
    }
}
