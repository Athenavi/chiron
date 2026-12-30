//! Compile-time trust root for the production update chain.
//!
//! The project owns one RSA-3072 self-signed code-signing certificate. Its
//! public DER and SHA-256 fingerprint are committed; the private key is kept
//! outside the repository (GitHub release environment secret or offline).
//! Runtime trust comes from this pin, never from an environment variable or a
//! user-editable config file.

use sha2::{Digest, Sha256};
use x509_parser::parse_x509_certificate;

use crate::error::UpdateError;
use crate::hash::sha256_hex;

pub const MANIFEST_SIGNATURE_DOMAIN: &[u8] = b"chiron-update-manifest-v1:";
pub const TRUSTED_CERT_DER: &[u8] = include_bytes!("../trust/chiron-release-codesign.cer");
pub const TRUST_ANCHOR_SHA256_TEXT: &str = include_str!("../trust/chiron-release-codesign.sha256");

#[derive(Clone)]
pub struct TrustAnchor {
    cert_sha256: String,
    public_key: rsa::RsaPublicKey,
}

impl TrustAnchor {
    /// Loads the committed certificate and refuses to proceed unless its
    /// SHA-256 matches the committed pin list.
    pub fn pinned_anchors() -> Result<Vec<Self>, UpdateError> {
        let actual = sha256_hex(TRUSTED_CERT_DER);
        let pins: Vec<&str> = TRUST_ANCHOR_SHA256_TEXT
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        if !pins.iter().any(|pin| pin.eq_ignore_ascii_case(&actual)) {
            return Err(UpdateError::TrustAnchorMismatch {
                expected: pins.join(","),
                actual,
            });
        }
        let (_, certificate) = parse_x509_certificate(TRUSTED_CERT_DER).map_err(|error| {
            UpdateError::Trust(format!("cannot parse pinned certificate: {error}"))
        })?;
        use rsa::pkcs8::DecodePublicKey as _;
        let public_key = rsa::RsaPublicKey::from_public_key_der(certificate.public_key().raw)
            .map_err(|error| {
                UpdateError::Trust(format!("pinned certificate is not RSA: {error}"))
            })?;
        Ok(vec![Self {
            cert_sha256: actual,
            public_key,
        }])
    }

    /// Test-only/injected construction. Production wiring must use
    /// [`TrustAnchor::pinned_anchors`]; no runtime configuration exposes this.
    pub fn from_parts(cert_sha256: impl Into<String>, public_key: rsa::RsaPublicKey) -> Self {
        Self {
            cert_sha256: cert_sha256.into(),
            public_key,
        }
    }

    pub fn cert_sha256(&self) -> &str {
        &self.cert_sha256
    }

    pub fn public_key(&self) -> &rsa::RsaPublicKey {
        &self.public_key
    }

    pub fn verify_manifest_bytes(&self, payload: &[u8], signature: &[u8]) -> bool {
        let mut signed = Vec::with_capacity(MANIFEST_SIGNATURE_DOMAIN.len() + payload.len());
        signed.extend_from_slice(MANIFEST_SIGNATURE_DOMAIN);
        signed.extend_from_slice(payload);
        let digest = Sha256::digest(&signed);
        self.public_key
            .verify(rsa::Pkcs1v15Sign::new::<Sha256>(), &digest, signature)
            .is_ok()
    }
}

pub fn verify_any_anchor(
    anchors: &[TrustAnchor],
    payload: &[u8],
    signature: &[u8],
) -> Option<String> {
    anchors
        .iter()
        .find(|anchor| anchor.verify_manifest_bytes(payload, signature))
        .map(|anchor| anchor.cert_sha256.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::extensions::ParsedExtension;

    #[test]
    fn committed_certificate_matches_committed_pin_and_is_code_signing_only() {
        let actual = sha256_hex(TRUSTED_CERT_DER);
        assert!(
            TRUST_ANCHOR_SHA256_TEXT
                .trim()
                .eq_ignore_ascii_case(&actual)
        );
        let (_, certificate) = parse_x509_certificate(TRUSTED_CERT_DER).expect("certificate");
        let subject = certificate.subject().to_string();
        assert!(subject.contains("CN=Chiron Release Signing"));
        assert!(subject.contains("O=Athenavi"));
        assert_eq!(
            certificate.subject().to_string(),
            certificate.issuer().to_string()
        );

        let mut saw_code_signing = false;
        for extension in certificate.extensions() {
            if let ParsedExtension::ExtendedKeyUsage(usage) = extension.parsed_extension() {
                saw_code_signing = usage.code_signing;
                assert!(usage.code_signing);
                assert!(!usage.server_auth && !usage.client_auth);
            }
            if let ParsedExtension::KeyUsage(usage) = extension.parsed_extension() {
                assert!(usage.digital_signature());
                assert!(!usage.key_encipherment());
            }
        }
        assert!(
            saw_code_signing,
            "certificate must carry the code-signing EKU"
        );
    }

    #[test]
    fn pinned_anchors_load_and_detect_a_different_signature() {
        let anchors = TrustAnchor::pinned_anchors().expect("pinned anchor");
        assert_eq!(anchors.len(), 1);
        assert!(anchors[0].cert_sha256().len() == 64);
        assert!(!anchors[0].verify_manifest_bytes(b"payload", b"not-a-signature"));
    }
}
