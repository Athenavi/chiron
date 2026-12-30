//! Strict update manifest schema and signed-envelope verification.
//!
//! The signature covers an exact payload byte string:
//! `"chiron-update-manifest-v1:" || payload`. The payload is base64 inside a
//! small JSON envelope and is parsed only after the signature is verified. No
//! URL, host, trust anchor, or certificate is read from the envelope.

use std::collections::HashSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::UpdateError;
use crate::hash::{is_sha256_hex, sha256_hex};
use crate::trust::{TrustAnchor, verify_any_anchor};

pub const MANIFEST_SCHEMA: u32 = 1;
pub const MANIFEST_KIND: &str = "chiron.update.manifest";
pub const ENVELOPE_FORMAT: &str = "chiron-update-envelope/1";
pub const APP_ID: &str = "chiron-desktop";
pub const STABLE_CHANNEL: &str = "stable";
pub const BETA_CHANNEL: &str = "beta";
pub const DELTA_FORMAT_CDC_V1: &str = "chrdelta-v1";
pub const MAX_ENVELOPE_BYTES: usize = 1024 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 512 * 1024;
pub const MAX_NOTES_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AssetRef {
    pub asset: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeltaRef {
    pub base_version: String,
    pub base_tree_sha256: String,
    pub algorithm: String,
    pub asset: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub kind: String,
    pub app: String,
    pub channel: String,
    pub version: String,
    pub tag: String,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub min_updater_version: Option<String>,
    pub files: Vec<FileEntry>,
    pub full: AssetRef,
    #[serde(default)]
    pub deltas: Vec<DeltaRef>,
    #[serde(default)]
    pub installer: Option<AssetRef>,
    #[serde(default)]
    pub requires_installer: bool,
    #[serde(default)]
    pub notes: Option<String>,
}

impl Manifest {
    pub fn version(&self) -> Result<Version, UpdateError> {
        parse_canonical_version(&self.version)
    }

    pub fn min_updater_version(&self) -> Result<Option<Version>, UpdateError> {
        self.min_updater_version
            .as_deref()
            .map(parse_canonical_version)
            .transpose()
    }

    pub fn validate(&self) -> Result<(), UpdateError> {
        let fail = |message: &str| Err(UpdateError::Manifest(message.to_owned()));
        if self.schema != MANIFEST_SCHEMA {
            return fail("unsupported manifest schema");
        }
        if self.kind != MANIFEST_KIND {
            return fail("unexpected manifest kind");
        }
        if self.app != APP_ID {
            return fail("manifest is for a different application");
        }
        if self.channel != STABLE_CHANNEL && self.channel != BETA_CHANNEL {
            return fail("unsupported channel");
        }
        let version = parse_canonical_version(&self.version)
            .map_err(|_| UpdateError::Manifest("version is not canonical semver".to_owned()))?;
        if self.tag != format!("V{version}") {
            return fail("tag does not match version");
        }
        if let Some(min) = &self.min_updater_version {
            parse_canonical_version(min)
                .map_err(|_| UpdateError::Manifest("min_updater_version is invalid".to_owned()))?;
        }
        if self.files.is_empty() {
            return fail("manifest has no files");
        }
        let mut seen = HashSet::new();
        for file in &self.files {
            validate_relative_path(&file.path)?;
            if !seen.insert(file.path.to_ascii_lowercase()) {
                return fail("duplicate file path");
            }
            if file.size == 0 {
                return fail("empty files are not supported");
            }
            if !is_sha256_hex(&file.sha256) {
                return fail("invalid file sha256");
            }
        }
        validate_asset(&self.full, "full")?;
        for delta in &self.deltas {
            validate_delta(delta, &version)?;
        }
        if let Some(installer) = &self.installer {
            validate_asset(installer, "installer")?;
        }
        if self.requires_installer && self.installer.is_none() {
            return fail("requires_installer without installer asset");
        }
        if let Some(notes) = &self.notes
            && notes.len() > MAX_NOTES_BYTES
        {
            return fail("release notes are too large");
        }
        Ok(())
    }
}

fn validate_delta(delta: &DeltaRef, target_version: &Version) -> Result<(), UpdateError> {
    let base = parse_canonical_version(&delta.base_version)
        .map_err(|_| UpdateError::Manifest("delta base_version is invalid".to_owned()))?;
    if base >= *target_version {
        return Err(UpdateError::Manifest(
            "delta base_version must be older than target".to_owned(),
        ));
    }
    if delta.algorithm != DELTA_FORMAT_CDC_V1 {
        return Err(UpdateError::Manifest(format!(
            "unsupported delta algorithm {}",
            delta.algorithm
        )));
    }
    if !is_sha256_hex(&delta.base_tree_sha256) {
        return Err(UpdateError::Manifest(
            "invalid delta base_tree_sha256".to_owned(),
        ));
    }
    validate_asset(
        &AssetRef {
            asset: delta.asset.clone(),
            size: delta.size,
            sha256: delta.sha256.clone(),
        },
        "delta",
    )
}

pub fn validate_asset(asset: &AssetRef, label: &str) -> Result<(), UpdateError> {
    if asset.size == 0 {
        return Err(UpdateError::Manifest(format!("{label} asset is empty")));
    }
    if !is_safe_asset_name(&asset.asset) {
        return Err(UpdateError::Manifest(format!(
            "{label} asset name is unsafe"
        )));
    }
    if !is_sha256_hex(&asset.sha256) {
        return Err(UpdateError::Manifest(format!(
            "{label} asset sha256 is invalid"
        )));
    }
    Ok(())
}

pub fn parse_canonical_version(raw: &str) -> Result<Version, UpdateError> {
    let version =
        Version::parse(raw).map_err(|error| UpdateError::Version(format!("{raw}: {error}")))?;
    if version.to_string() != raw {
        return Err(UpdateError::Version(format!(
            "{raw} is not in canonical semver form"
        )));
    }
    Ok(version)
}

pub fn is_safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
        && validate_relative_path(name).is_ok()
}

pub fn validate_relative_path(path: &str) -> Result<(), UpdateError> {
    let unsafe_path = || UpdateError::UnsafePath(path.to_owned());
    if path.is_empty() || path.len() > 1024 || path.starts_with('/') || path.contains('\\') {
        return Err(unsafe_path());
    }
    if path.as_bytes().contains(&0) {
        return Err(unsafe_path());
    }
    if path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic() {
        return Err(unsafe_path());
    }
    for component in path.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.len() > 255
            || component.ends_with('.')
            || component.ends_with(' ')
            || component
                .chars()
                .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(unsafe_path());
        }
        let stem = component.split('.').next().unwrap_or(component);
        let stem = stem.trim_end_matches(' ');
        let reserved = matches!(
            stem.to_ascii_lowercase().as_str(),
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        );
        if reserved {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedEnvelope {
    pub format: String,
    pub payload: String,
    pub signature: String,
}

#[derive(Debug, Clone)]
pub struct VerifiedManifest {
    pub manifest: Manifest,
    pub payload_sha256: String,
    pub trust_anchor_sha256: String,
}

pub fn verify_manifest_envelope(
    envelope_bytes: &[u8],
    anchors: &[TrustAnchor],
) -> Result<VerifiedManifest, UpdateError> {
    if envelope_bytes.len() > MAX_ENVELOPE_BYTES {
        return Err(UpdateError::Envelope(format!(
            "envelope exceeds {MAX_ENVELOPE_BYTES} bytes"
        )));
    }
    let envelope: SignedEnvelope = serde_json::from_slice(envelope_bytes)
        .map_err(|error| UpdateError::Envelope(error.to_string()))?;
    if envelope.format != ENVELOPE_FORMAT {
        return Err(UpdateError::Envelope(format!(
            "unexpected envelope format {}",
            envelope.format
        )));
    }
    let payload = STANDARD
        .decode(envelope.payload.trim())
        .map_err(|error| UpdateError::Envelope(format!("payload base64: {error}")))?;
    let signature = STANDARD
        .decode(envelope.signature.trim())
        .map_err(|error| UpdateError::Envelope(format!("signature base64: {error}")))?;
    if payload.len() > MAX_PAYLOAD_BYTES {
        return Err(UpdateError::Envelope(format!(
            "payload exceeds {MAX_PAYLOAD_BYTES} bytes"
        )));
    }
    let anchor_sha256 =
        verify_any_anchor(anchors, &payload, &signature).ok_or(UpdateError::Signature)?;
    let manifest: Manifest = serde_json::from_slice(&payload)
        .map_err(|error| UpdateError::Manifest(format!("payload json: {error}")))?;
    manifest.validate()?;
    Ok(VerifiedManifest {
        manifest,
        payload_sha256: sha256_hex(&payload),
        trust_anchor_sha256: anchor_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;

    fn manifest() -> Manifest {
        Manifest {
            schema: 1,
            kind: MANIFEST_KIND.to_owned(),
            app: APP_ID.to_owned(),
            channel: STABLE_CHANNEL.to_owned(),
            version: "2.270101.2".to_owned(),
            tag: "V2.270101.2".to_owned(),
            published_at: Some("2027-01-02T00:00:00Z".to_owned()),
            min_updater_version: Some("2.270101.1".to_owned()),
            files: vec![FileEntry {
                path: "chiron-desktop.exe".to_owned(),
                size: 12,
                sha256: sha256_hex(b"hello-chiron"),
            }],
            full: AssetRef {
                asset: "chiron-desktop-2.270101.2-win-x64-payload.zip".to_owned(),
                size: 34,
                sha256: "a".repeat(64),
            },
            deltas: vec![],
            installer: None,
            requires_installer: false,
            notes: Some("fixes".to_owned()),
        }
    }

    #[test]
    fn valid_manifest_passes_and_version_helpers_work() {
        let value = manifest();
        value.validate().expect("valid");
        assert_eq!(value.version().unwrap().to_string(), "2.270101.2");
        assert_eq!(
            value.min_updater_version().unwrap().unwrap().to_string(),
            "2.270101.1"
        );
    }

    #[test]
    fn unsafe_paths_asset_names_and_duplicate_files_are_rejected() {
        for bad in [
            "../escape",
            "a/../../b",
            "C:/windows/system32",
            "a\\b",
            "/absolute",
            "dir/con.txt",
            "dir/trailing.",
            "dir/trailing ",
            "dir/bad:name",
            "",
            "a//b",
        ] {
            assert!(
                validate_relative_path(bad).is_err(),
                "{bad} must be rejected"
            );
        }
        for good in [
            "chiron-desktop.exe",
            "resources/app.asar.unpacked/x.txt",
            "LICENSE",
        ] {
            validate_relative_path(good).expect("safe path");
        }
        for bad in ["../x", "dir/x", "C:x", "a\\b", "", "con"] {
            assert!(!is_safe_asset_name(bad), "{bad} must be rejected");
        }
        assert!(is_safe_asset_name(
            "chiron-desktop-2.270101.2-win-x64-payload.zip"
        ));

        let mut value = manifest();
        value.files.push(value.files[0].clone());
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));

        let mut value = manifest();
        value.files[0].path = "CHIRON-DESKTOP.EXE".to_owned();
        value.files.push(FileEntry {
            path: "chiron-desktop.exe".to_owned(),
            size: 12,
            sha256: sha256_hex(b"hello-chiron"),
        });
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));
    }

    #[test]
    fn tag_version_channel_delta_and_installer_constraints_are_enforced() {
        let mut value = manifest();
        value.tag = "V2.270101.3".to_owned();
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));

        let mut value = manifest();
        value.channel = "nightly".to_owned();
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));

        let mut value = manifest();
        value.deltas.push(DeltaRef {
            base_version: "2.270101.2".to_owned(),
            base_tree_sha256: "b".repeat(64),
            algorithm: DELTA_FORMAT_CDC_V1.to_owned(),
            asset: "chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.2.bin".to_owned(),
            size: 10,
            sha256: "c".repeat(64),
        });
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));

        let mut value = manifest();
        value.deltas.push(DeltaRef {
            base_version: "2.270101.1".to_owned(),
            base_tree_sha256: "b".repeat(64),
            algorithm: DELTA_FORMAT_CDC_V1.to_owned(),
            asset: "chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin".to_owned(),
            size: 10,
            sha256: "c".repeat(64),
        });
        value.validate().expect("valid delta metadata");

        let mut value = manifest();
        value.requires_installer = true;
        assert!(matches!(value.validate(), Err(UpdateError::Manifest(_))));
    }
}
