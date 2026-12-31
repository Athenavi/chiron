//! Server-side device-bridge runtime: proof verification, one-time tickets, and the
//! single-connection-per-device hub.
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
//! - **No operations.** The hub authenticates and tracks connections so device list/online
//!   status and revocation are truthful, but this slice implements no `fs.*` or `cua.*`
//!   request. `require_online` returns the stable `device.offline` error for future callers.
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chiron_store::{DeviceRecord, SqliteStore};
use ring::signature::{ED25519, UnparsedPublicKey};
#[cfg(test)]
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use url::Url;

use crate::device_contract::{
    DEVICE_ERROR_OFFLINE, DEVICE_ID_MAX_CHARS, DEVICE_NONCE_MAX_CHARS, DEVICE_NONCE_MIN_CHARS,
    DEVICE_PROOF_VERSION, DEVICE_TICKET_RANDOM_BYTES, DEVICE_TICKET_TTL_SECS, DeviceProofV2,
    canonical_proof_text, decode_base64, device_key_id, ed25519_raw_from_spki, encode_base64,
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
}

impl Default for DeviceBridgeOptions {
    fn default() -> Self {
        Self {
            ticket_ttl: Duration::from_secs(DEVICE_TICKET_TTL_SECS),
            proof_max_skew: Duration::from_secs(300),
            heartbeat_interval: Duration::from_millis(30_000),
            read_timeout: Duration::from_millis(90_000),
            ready_timeout: Duration::from_millis(10_000),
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
        Ok(())
    }

    /// Heartbeat interval in whole milliseconds (for the `hello` frame).
    pub fn heartbeat_ms(&self) -> u64 {
        u64::try_from(self.heartbeat_interval.as_millis()).unwrap_or(u64::MAX)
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubCommand {
    /// A newer authenticated connection for the same device took over.
    Replaced,
    /// The device was revoked through the management API.
    DeviceRevoked,
}

struct HubEntry {
    connection_id: u64,
    commands: mpsc::UnboundedSender<HubCommand>,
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

    /// Register a fully authenticated connection for `key`, returning this connection's id and
    /// the command sender of the connection it replaced (if any).
    ///
    /// The replaced connection must be told to close; its later cleanup will not remove this
    /// newer entry because cleanup is conditional on the connection id.
    pub fn register_connection(
        &self,
        key: DeviceHubKey,
        commands: mpsc::UnboundedSender<HubCommand>,
    ) -> (u64, Option<mpsc::UnboundedSender<HubCommand>>) {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut hub = self.lock_hub();
        let replaced = hub.insert(
            key,
            HubEntry {
                connection_id,
                commands,
            },
        );
        (connection_id, replaced.map(|entry| entry.commands))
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

    /// Require a live authenticated connection for `key` before future server-side work is
    /// dispatched. There is no device operation endpoint in this slice; the engine-facing
    /// dispatch code that will call this is intentionally not implemented yet.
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
        let (id1, replaced) = service.register_connection(key.clone(), tx1);
        assert!(replaced.is_none());
        assert!(service.is_online(&key));
        assert!(service.require_online(&key).is_ok());

        let (id2, replaced) = service.register_connection(key.clone(), tx2);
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
}
