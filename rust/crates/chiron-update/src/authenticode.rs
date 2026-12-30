//! Self-contained Authenticode verification against the pinned certificate.
//!
//! `Get-AuthenticodeSignature` / `WinVerifyTrust` depend on the Windows trust
//! store; a clean machine does not trust the project's self-signed certificate
//! until the optional import is performed. This verifier instead supplies the
//! pinned certificate as the only trusted CA to a full PE/CMS verifier. It is
//! used by the release tool's `verify-file` command and is deliberately not on
//! the in-app manifest-verification path (which trusts the signed manifest).

use std::path::Path;

use pesign::PeSign;
use pesign::cert::Algorithm;
use pesign::der::Decode as _;
use pesign::der::asn1::OctetStringRef;
use rsa::Pkcs1v15Sign;
use sha2::{Digest, Sha256};

use crate::error::UpdateError;
use crate::trust::TrustAnchor;

const MESSAGE_DIGEST_OID: &str = "1.2.840.113549.1.9.4";

/// Verifies the PE Authenticode digest, the CMS signature, and the signer
/// chain using only the pinned project certificate as the trust anchor.
pub fn verify_pe_with_pinned_certificate(path: &Path) -> Result<(), UpdateError> {
    let maybe_signature = PeSign::from_pe_path(path)
        .map_err(|error| UpdateError::Apply(format!("cannot parse PE signature: {error}")))?;
    let signature = maybe_signature
        .ok_or_else(|| UpdateError::Apply("PE file has no Authenticode signature".to_owned()))?;
    if signature.authenticode_digest_algorithm != Algorithm::Sha256 {
        return Err(UpdateError::Apply(
            "PE Authenticode digest is not SHA-256".to_owned(),
        ));
    }
    let mut image = pesign::PE::from_path(path)
        .map_err(|error| UpdateError::Apply(format!("cannot parse PE image: {error}")))?;
    let authenticode = image
        .calc_authenticode(Algorithm::Sha256)
        .map_err(|error| UpdateError::Apply(format!("cannot hash PE image: {error}")))?;
    if !authenticode.eq_ignore_ascii_case(&signature.authenticode_digest) {
        return Err(UpdateError::Apply(
            "PE digest does not match the signed digest".to_owned(),
        ));
    }

    let signer = &signature.signed_data.signer_info;
    if signer.digest_alg != Algorithm::Sha256 {
        return Err(UpdateError::Apply(
            "Authenticode signer digest is not SHA-256".to_owned(),
        ));
    }
    let content = &signature.signed_data.encap_content_info.econtent_value;
    let signed_data = match &signer.signed_attrs {
        Some(attributes) => {
            let message_digest = attributes
                .0
                .iter()
                .find(|attribute| attribute.oid == MESSAGE_DIGEST_OID)
                .and_then(|attribute| attribute.values.first())
                .ok_or_else(|| {
                    UpdateError::Apply(
                        "Authenticode signed attributes lack messageDigest".to_owned(),
                    )
                })?;
            let octets = OctetStringRef::from_der(message_digest)
                .map_err(|error| UpdateError::Apply(format!("invalid messageDigest: {error}")))?;
            let actual = Sha256::digest(content);
            if octets.as_bytes() != actual.as_slice() {
                return Err(UpdateError::Apply(
                    "Authenticode messageDigest does not match the signed content".to_owned(),
                ));
            }
            attributes.to_der().map_err(|error| {
                UpdateError::Apply(format!("cannot encode signed attributes: {error}"))
            })?
        }
        None => content.clone(),
    };

    let anchors = TrustAnchor::pinned_anchors()?;
    let digest = Sha256::digest(&signed_data);
    let verified = anchors.iter().any(|anchor| {
        anchor
            .public_key()
            .verify(Pkcs1v15Sign::new::<Sha256>(), &digest, &signer.signature)
            .is_ok()
    });
    if !verified {
        return Err(UpdateError::Apply(
            "Authenticode RSA signature is not signed by the pinned certificate".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_pe_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-pe.bin");
        std::fs::write(&file, b"not a PE").unwrap();
        assert!(verify_pe_with_pinned_certificate(&file).is_err());
    }
}
