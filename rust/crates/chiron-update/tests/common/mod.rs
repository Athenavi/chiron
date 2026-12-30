#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chiron_update::delta::{DeltaMetadata, generate_delta};
use chiron_update::generate::{AssetInput, DeltaInput, ManifestInput, build_manifest};
use chiron_update::manifest::{ENVELOPE_FORMAT, Manifest};
use chiron_update::trust::MANIFEST_SIGNATURE_DOMAIN;
use chiron_update::{CheckResult, ReleaseSource, UpdateClient, UpdateService};
use rsa::RsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::signature::{SignatureEncoding as _, Signer as _};
use sha2::Sha256;

pub fn test_key() -> &'static RsaPrivateKey {
    static KEY: OnceLock<RsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("RSA test key"))
}

pub fn signed_envelope(key: &RsaPrivateKey, manifest: &Manifest) -> Vec<u8> {
    let payload = chiron_update::generate::manifest_payload_bytes(manifest).expect("payload");
    sign_payload(key, &payload)
}

pub fn sign_payload(key: &RsaPrivateKey, payload: &[u8]) -> Vec<u8> {
    let signing = SigningKey::<Sha256>::new(key.clone());
    let mut signed = MANIFEST_SIGNATURE_DOMAIN.to_vec();
    signed.extend_from_slice(payload);
    let signature = signing.sign(&signed).to_bytes();
    serde_json::to_vec(&serde_json::json!({
        "format": ENVELOPE_FORMAT,
        "payload": STANDARD.encode(payload),
        "signature": STANDARD.encode(signature),
    }))
    .expect("envelope")
}

pub fn tamper_signature(envelope: &[u8]) -> Vec<u8> {
    let mut parsed: serde_json::Value = serde_json::from_slice(envelope).expect("envelope json");
    let mut signature = STANDARD
        .decode(parsed["signature"].as_str().expect("signature"))
        .expect("signature base64");
    signature[0] ^= 0x01;
    parsed["signature"] = serde_json::Value::String(STANDARD.encode(signature));
    serde_json::to_vec(&parsed).expect("tampered envelope")
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Builds a zip with stored entries. Release payloads use deflate, but stored
/// entries exercise the same manifest/path/CRC/SHA checks in service tests;
/// the archive unit tests cover deflate.
pub fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut central = Vec::new();
    for (name, bytes) in files {
        let crc = crc32(bytes);
        let offset = output.len() as u32;
        output.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        output.extend_from_slice(&20u16.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&crc.to_le_bytes());
        output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        output.extend_from_slice(&(name.len() as u16).to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(name.as_bytes());
        output.extend_from_slice(bytes);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = output.len() as u32;
    let central_size = central.len() as u32;
    output.extend_from_slice(&central);
    output.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    output.extend_from_slice(&0u16.to_le_bytes());
    output.extend_from_slice(&0u16.to_le_bytes());
    output.extend_from_slice(&(files.len() as u16).to_le_bytes());
    output.extend_from_slice(&(files.len() as u16).to_le_bytes());
    output.extend_from_slice(&central_size.to_le_bytes());
    output.extend_from_slice(&central_offset.to_le_bytes());
    output.extend_from_slice(&0u16.to_le_bytes());
    output
}

pub fn write_tree(root: &Path, files: &[(String, Vec<u8>)]) {
    fs::create_dir_all(root).expect("create tree");
    for (relative, bytes) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(path, bytes).expect("write tree file");
    }
}

pub fn write_zip(path: &Path, files: &[(String, Vec<u8>)]) {
    let referenced: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    fs::write(path, stored_zip(&referenced)).expect("write zip");
}

pub fn manifest_for(
    version: &str,
    stage: &Path,
    full_zip: &Path,
    deltas: Vec<DeltaInput>,
    installer: Option<AssetInput>,
    requires_installer: bool,
    notes: Option<&str>,
) -> Manifest {
    build_manifest(ManifestInput {
        version: version.to_owned(),
        stage_dir: stage.to_path_buf(),
        full: AssetInput {
            asset: format!("chiron-desktop-{version}-win-x64-payload.zip"),
            path: full_zip.to_path_buf(),
        },
        installer,
        deltas,
        min_updater_version: None,
        published_at: None,
        notes: notes.map(str::to_owned),
        requires_installer,
    })
    .expect("manifest")
}

pub fn delta_input(metadata: &DeltaMetadata) -> DeltaInput {
    DeltaInput {
        base_version: metadata.base_version.clone(),
        base_tree_sha256: metadata.base_tree_sha256.clone(),
        algorithm: metadata.algorithm.clone(),
        asset: metadata.asset.clone(),
        path: metadata.asset_path.clone(),
    }
}

pub struct DeltaFixture {
    pub base_files: Vec<(String, Vec<u8>)>,
    pub target_files: Vec<(String, Vec<u8>)>,
    pub base_manifest: Manifest,
    pub target_manifest: Manifest,
    pub target_zip: PathBuf,
    pub delta_path: PathBuf,
}

pub fn delta_fixture(root: &Path) -> DeltaFixture {
    let mut large = Vec::with_capacity(32 * 1024);
    for index in 0..32 * 1024u32 {
        large.push((index % 251) as u8);
    }
    let base_files = vec![
        ("chiron-desktop.exe".to_owned(), b"old-app-bytes".to_vec()),
        ("resources/keep.txt".to_owned(), b"keep-me".to_vec()),
        ("resources/old.txt".to_owned(), b"old-only".to_vec()),
        ("resources/large.bin".to_owned(), large.clone()),
    ];
    let target_files = vec![
        ("chiron-desktop.exe".to_owned(), b"new-app-bytes".to_vec()),
        ("resources/keep.txt".to_owned(), b"keep-me".to_vec()),
        ("resources/new.txt".to_owned(), b"new-file".to_vec()),
        ("resources/large.bin".to_owned(), large),
    ];
    let base_dir = root.join("base-tree");
    let target_dir = root.join("target-tree");
    write_tree(&base_dir, &base_files);
    write_tree(&target_dir, &target_files);
    let base_zip = root.join("base.zip");
    let target_zip = root.join("target.zip");
    write_zip(&base_zip, &base_files);
    write_zip(&target_zip, &target_files);
    let base_manifest = manifest_for(
        "2.270101.1",
        &base_dir,
        &base_zip,
        vec![],
        None,
        false,
        None,
    );
    let delta_path = root.join("target-delta.bin");
    let metadata = generate_delta(
        "chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin",
        "2.270101.1",
        &base_dir,
        "2.270101.2",
        &target_dir,
        &delta_path,
    )
    .expect("generate delta");
    let target_manifest = manifest_for(
        "2.270101.2",
        &target_dir,
        &target_zip,
        vec![delta_input(&metadata)],
        None,
        false,
        Some("test notes"),
    );
    DeltaFixture {
        base_files,
        target_files,
        base_manifest,
        target_manifest,
        target_zip,
        delta_path,
    }
}

pub fn service(key: &RsaPrivateKey, current: &str, staging_root: &Path) -> UpdateService {
    let client = UpdateClient::with_source(
        current,
        ReleaseSource::for_testing(
            "http://127.0.0.1:1/chiron-update.json",
            "http://127.0.0.1:1/releases/download",
            vec!["127.0.0.1".to_owned()],
        ),
        vec![chiron_update::TrustAnchor::from_parts(
            "test-anchor",
            rsa::RsaPublicKey::from(key),
        )],
    )
    .expect("test client");
    UpdateService::new(client, staging_root)
}

pub fn check_available(
    service: &mut UpdateService,
    envelope: &[u8],
) -> chiron_update::AvailableUpdate {
    match service.check_envelope(envelope) {
        CheckResult::Available { update } => update,
        other => panic!("expected an available update, got {other:?}"),
    }
}
