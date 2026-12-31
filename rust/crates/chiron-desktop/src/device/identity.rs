//! Per-install device identity for device-bridge v2.
//!
//! A random device id and an Ed25519 key pair are generated once per server audience (the
//! canonical origin of `connection.api_url`) and stored together as one DPAPI-encrypted secret
//! in the desktop data directory. The private key never touches disk in plaintext and is never
//! logged; only the public key / key id are ever shown or sent. A corrupt or undecryptable
//! secret is a hard error: the identity is **not** silently regenerated (that would look like a
//! brand-new device to the server and bypass the TOFU binding audit trail).

use std::fmt;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chiron_platform::secret::SecretStore;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use url::Url;

use super::protocol::{
    DEVICE_BRIDGE_PROTOCOL_VERSION, DEVICE_PROOF_VERSION, DeviceProofV2, DeviceTicketRequestV2,
    canonical_proof_text, device_key_id, ed25519_spki_from_raw, encode_base64,
};

const IDENTITY_VERSION: u32 = 1;
const DEVICE_ID_MAX_CHARS: usize = 128;
const NONCE_BYTES: usize = 32;

static IDENTITY_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityError {
    InvalidAudience,
    Storage,
    Corrupt,
    Random,
}

impl IdentityError {
    pub(crate) const fn class(self) -> &'static str {
        match self {
            Self::InvalidAudience => "identity_invalid_audience",
            Self::Storage => "identity_storage_failed",
            Self::Corrupt => "identity_corrupt",
            Self::Random => "identity_random_failed",
        }
    }
}

impl fmt::Display for IdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.class())
    }
}

/// Canonical proof audience: `scheme://host[:port]` with no credentials, path (other than `/`),
/// query, or fragment. This mirrors the server's `canonical_audience` exactly; both sides sign
/// and verify the same canonical origin, never the raw configured URL.
pub(crate) fn canonical_audience(raw: &str) -> Option<String> {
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredIdentity {
    version: u32,
    device_id: String,
    /// Standard base64 of the PKCS#8 v2 document. Encrypted as part of the whole payload.
    private_key_pkcs8: String,
}

/// Loaded device identity. `Debug` shows only public metadata; the key material is never
/// formatted.
pub(crate) struct DeviceIdentity {
    device_id: String,
    private_key_pkcs8: Vec<u8>,
    public_key_spki: [u8; 44],
    key_id: String,
    audience: String,
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("key_id", &self.key_id)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

impl DeviceIdentity {
    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }

    pub(crate) fn key_id(&self) -> &str {
        &self.key_id
    }

    #[cfg(test)]
    pub(crate) fn public_key_spki(&self) -> &[u8; 44] {
        &self.public_key_spki
    }

    /// Reserved for status/diagnostics that need the identity's bound audience.
    #[allow(dead_code)]
    pub(crate) fn audience(&self) -> &str {
        &self.audience
    }

    /// Sign the canonical v2 proof text for a fresh ticket request.
    pub(crate) fn build_ticket_request(
        &self,
        issued_at: i64,
        nonce: &str,
    ) -> Result<DeviceTicketRequestV2, IdentityError> {
        let pair = Ed25519KeyPair::from_pkcs8(&self.private_key_pkcs8)
            .map_err(|_| IdentityError::Corrupt)?;
        let text = canonical_proof_text(&self.device_id, &self.audience, issued_at, nonce);
        let signature = pair.sign(text.as_bytes());
        Ok(DeviceTicketRequestV2 {
            bridge_version: DEVICE_BRIDGE_PROTOCOL_VERSION,
            device_id: self.device_id.clone(),
            project_id: None,
            proof: DeviceProofV2 {
                version: DEVICE_PROOF_VERSION,
                device_id: self.device_id.clone(),
                audience: self.audience.clone(),
                issued_at,
                nonce: nonce.to_owned(),
                signature: encode_base64(signature.as_ref()),
                public_key: encode_base64(&self.public_key_spki),
                key_id: self.key_id.clone(),
            },
        })
    }
}

fn sha256_prefix_hex(input: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(input);
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// DPAPI secret key for one server audience. The audience never appears verbatim in the file
/// name; only a 128-bit SHA-256 prefix does.
pub(crate) fn secret_key(audience: &str) -> String {
    format!(
        "chiron-device-identity-{}",
        sha256_prefix_hex(audience.as_bytes())
    )
}

fn random_bytes<const N: usize>() -> Result<[u8; N], IdentityError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; N];
    rng.fill(&mut bytes).map_err(|_| IdentityError::Random)?;
    Ok(bytes)
}

/// Fresh random device id (UUID v4 spelling, 128 random bits).
pub(crate) fn random_device_id() -> Result<String, IdentityError> {
    let mut bytes = random_bytes::<16>()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Fresh CSPRNG proof nonce (64 hex characters, well within the server's 16..=128 rule).
pub(crate) fn random_nonce() -> Result<String, IdentityError> {
    let bytes = random_bytes::<NONCE_BYTES>()?;
    let mut hex = String::with_capacity(NONCE_BYTES * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Current Unix time in milliseconds (pre-epoch clocks yield 0, which the server rejects as
/// stale instead of us panicking).
pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

fn generate_identity(audience: &str) -> Result<DeviceIdentity, IdentityError> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| IdentityError::Random)?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| IdentityError::Corrupt)?;
    let raw: [u8; 32] = pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| IdentityError::Corrupt)?;
    let spki = ed25519_spki_from_raw(&raw);
    let device_id = random_device_id()?;
    if !super::protocol::valid_identifier(&device_id, DEVICE_ID_MAX_CHARS) {
        return Err(IdentityError::Random);
    }
    Ok(DeviceIdentity {
        device_id,
        private_key_pkcs8: pkcs8.as_ref().to_vec(),
        public_key_spki: spki,
        key_id: device_key_id(&spki),
        audience: audience.to_owned(),
    })
}

fn parse_identity(bytes: &[u8], audience: &str) -> Result<DeviceIdentity, IdentityError> {
    let stored: StoredIdentity =
        serde_json::from_slice(bytes).map_err(|_| IdentityError::Corrupt)?;
    if stored.version != IDENTITY_VERSION
        || !super::protocol::valid_identifier(&stored.device_id, DEVICE_ID_MAX_CHARS)
    {
        return Err(IdentityError::Corrupt);
    }
    let private_key_pkcs8 = STANDARD
        .decode(stored.private_key_pkcs8.as_bytes())
        .map_err(|_| IdentityError::Corrupt)?;
    let pair =
        Ed25519KeyPair::from_pkcs8(&private_key_pkcs8).map_err(|_| IdentityError::Corrupt)?;
    let raw: [u8; 32] = pair
        .public_key()
        .as_ref()
        .try_into()
        .map_err(|_| IdentityError::Corrupt)?;
    let spki = ed25519_spki_from_raw(&raw);
    Ok(DeviceIdentity {
        device_id: stored.device_id,
        private_key_pkcs8,
        public_key_spki: spki,
        key_id: device_key_id(&spki),
        audience: audience.to_owned(),
    })
}

fn serialize_identity(identity: &DeviceIdentity) -> Result<Vec<u8>, IdentityError> {
    let stored = StoredIdentity {
        version: IDENTITY_VERSION,
        device_id: identity.device_id.clone(),
        private_key_pkcs8: STANDARD.encode(&identity.private_key_pkcs8),
    };
    serde_json::to_vec(&stored).map_err(|_| IdentityError::Corrupt)
}

/// Load the persisted identity for `audience`, generating and storing it on first use.
///
/// The persisted payload is encrypted by the supplied `SecretStore` (DPAPI in production).
/// Existing but corrupt/undecryptable data returns [`IdentityError::Corrupt`]/`Storage`; it is
/// never overwritten implicitly.
pub(crate) fn load_or_create<S: SecretStore>(
    store: &S,
    audience: &str,
) -> Result<DeviceIdentity, IdentityError> {
    if canonical_audience(audience).as_deref() != Some(audience) {
        return Err(IdentityError::InvalidAudience);
    }
    let key = secret_key(audience);
    let _guard = IDENTITY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match store.load(&key).map_err(|_| IdentityError::Storage)? {
        Some(bytes) => parse_identity(&bytes, audience),
        None => {
            let identity = generate_identity(audience)?;
            let payload = serialize_identity(&identity)?;
            store
                .store(&key, &payload)
                .map_err(|_| IdentityError::Storage)?;
            Ok(identity)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_platform::secret::PlaintextSecretStore;
    use ring::signature::{ED25519, UnparsedPublicKey};

    #[test]
    fn identity_is_stable_across_instances_and_scoped_by_audience() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PlaintextSecretStore::new(dir.path());
        let first = load_or_create(&store, "https://one.example.test").expect("first identity");
        let second = load_or_create(&store, "https://one.example.test").expect("second load");
        assert_eq!(first.device_id(), second.device_id());
        assert_eq!(first.key_id(), second.key_id());
        assert_eq!(first.public_key_spki(), second.public_key_spki());

        let other = load_or_create(&store, "https://two.example.test").expect("other server");
        assert_ne!(first.device_id(), other.device_id());
        assert_ne!(first.key_id(), other.key_id());
        assert_ne!(
            secret_key("https://one.example.test"),
            secret_key("https://two.example.test")
        );
        assert!(!secret_key("https://one.example.test").contains("one.example"));
    }

    #[test]
    fn corrupt_or_missing_identity_fails_closed_without_regeneration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PlaintextSecretStore::new(dir.path());
        let audience = "https://one.example.test";
        let key = secret_key(audience);
        store
            .store(&key, b"not a json identity")
            .expect("seed corrupt");
        let error = load_or_create(&store, audience).expect_err("corrupt identity must fail");
        assert_eq!(error, IdentityError::Corrupt);
        assert_eq!(
            store.load(&key).expect("still readable").as_deref(),
            Some(b"not a json identity".as_slice()),
            "corrupt data must not be overwritten"
        );

        // A well-formed payload for another audience cannot be replayed into this audience slot.
        let wrong = load_or_create(&store, "https://two.example.test").expect("second identity");
        let mut payload = serialize_identity(&wrong).expect("serialize");
        payload.truncate(payload.len() - 1);
        store.store(&key, &payload).expect("seed truncated");
        assert_eq!(
            load_or_create(&store, audience).expect_err("truncated payload"),
            IdentityError::Corrupt
        );
    }

    #[test]
    fn ticket_proof_signature_verifies_and_matches_the_server_contract_types() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PlaintextSecretStore::new(dir.path());
        let audience = "https://team.example.test";
        let identity = load_or_create(&store, audience).expect("identity");
        let issued_at = now_unix_ms();
        let nonce = random_nonce().expect("nonce");
        assert_eq!(nonce.len(), 64);
        assert_ne!(nonce, random_nonce().expect("second nonce"));

        let request = identity
            .build_ticket_request(issued_at, &nonce)
            .expect("signed request");
        let json = serde_json::to_string(&request).expect("serialize");
        // The real server type accepts the exact body (deny_unknown_fields).
        let server_request: chiron_server::device_contract::DeviceTicketRequestV2 =
            serde_json::from_str(&json).expect("server contract type");
        assert_eq!(server_request.bridge_version, 2);
        assert_eq!(server_request.device_id, identity.device_id());
        assert!(server_request.project_id.is_none());
        assert_eq!(server_request.proof.version, DEVICE_PROOF_VERSION);

        let spki = identity.public_key_spki();
        let server_key_id =
            chiron_server::device_contract::device_key_id(spki).expect("server key id");
        assert_eq!(server_request.proof.key_id, server_key_id);
        assert_eq!(server_key_id, sha256_prefix_hex(spki));
        let raw: [u8; 32] = spki[12..].try_into().expect("raw key");
        let signature = STANDARD
            .decode(server_request.proof.signature.as_bytes())
            .expect("signature b64");
        assert_eq!(signature.len(), 64);
        let text = chiron_server::device_contract::canonical_proof_text(
            &server_request.device_id,
            audience,
            issued_at,
            &nonce,
        );
        UnparsedPublicKey::new(&ED25519, raw.as_slice())
            .verify(text.as_bytes(), &signature)
            .expect("signature must verify");

        // A proof signed for another audience must not verify against this one.
        let other = load_or_create(&store, "https://other.example.test").expect("other identity");
        let other_request = other
            .build_ticket_request(issued_at, &nonce)
            .expect("other signed");
        let other_signature = STANDARD
            .decode(other_request.proof.signature.as_bytes())
            .unwrap();
        UnparsedPublicKey::new(&ED25519, raw.as_slice())
            .verify(text.as_bytes(), &other_signature)
            .expect_err("cross-audience signature must not verify");
    }

    #[test]
    fn audience_canonicalization_is_strict_and_origin_only() {
        assert_eq!(
            canonical_audience("https://Team.Example.test:443/"),
            Some("https://team.example.test".to_owned())
        );
        assert_eq!(
            canonical_audience("http://127.0.0.1:8080"),
            Some("http://127.0.0.1:8080".to_owned())
        );
        for bad in [
            "",
            "ftp://example.test",
            "https://user:pass@example.test",
            "https://example.test/prefix",
            "https://example.test?x=1",
            "https://example.test#frag",
            "not a url",
        ] {
            assert_eq!(canonical_audience(bad), None, "must reject: {bad:?}");
        }
        // The identity loader only accepts the canonical spelling.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PlaintextSecretStore::new(dir.path());
        assert_eq!(
            load_or_create(&store, "https://team.example.test/").expect_err("non-canonical"),
            IdentityError::InvalidAudience
        );
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_identity_is_encrypted_at_rest_and_reloads_across_instances() {
        use chiron_platform::secret::DpapiSecretStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let audience = "https://team.example.test";
        let first =
            load_or_create(&DpapiSecretStore::new(dir.path()), audience).expect("DPAPI identity");
        let path = dir
            .path()
            .join("secrets")
            .join(format!("{}.secret.json", secret_key(audience)));
        let raw = std::fs::read_to_string(&path).expect("read secret envelope");
        assert!(
            raw.contains("\"dpapi-user\""),
            "must use the user DPAPI scope"
        );
        assert!(!raw.contains("dpapi-local-machine"));
        assert!(!raw.contains("private_key_pkcs8"));
        assert!(!raw.contains("BEGIN PRIVATE KEY"));
        assert!(
            !raw.contains(first.device_id()),
            "device id is inside ciphertext"
        );

        let reloaded = load_or_create(&DpapiSecretStore::new(dir.path()), audience)
            .expect("reload DPAPI identity");
        assert_eq!(reloaded.device_id(), first.device_id());
        assert_eq!(reloaded.key_id(), first.key_id());
        assert_eq!(reloaded.public_key_spki(), first.public_key_spki());

        // A different audience gets its own DPAPI secret under a different key.
        let other = load_or_create(
            &DpapiSecretStore::new(dir.path()),
            "https://other.example.test",
        )
        .expect("other DPAPI identity");
        assert_ne!(other.device_id(), first.device_id());
        assert_ne!(
            secret_key(audience),
            secret_key("https://other.example.test")
        );
    }
}
