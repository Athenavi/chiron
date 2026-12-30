use std::fs;
use std::path::PathBuf;

use chiron_update::error::UpdateError;
use chiron_update::generate::{AssetInput, ManifestInput, build_manifest, manifest_payload_bytes};
use chiron_update::trust::TrustAnchor;
use chiron_update::{verify_manifest_envelope, windows_file_version_text};

fn usage() -> &'static str {
    "chiron-update-tool emit-manifest --stage-dir <dir> --version <semver> --full-asset <name> --full-path <file> --out <json> [--installer-asset <name> --installer-path <file>] [--min-updater-version <semver>] [--notes <text>] [--published-at <text>]\n\
     chiron-update-tool verify --envelope <chiron-update.json>\n\
     chiron-update-tool verify-file --path <signed.exe>\n\
     chiron-update-tool version --version <semver>"
}

fn main() {
    if let Err(error) = run() {
        eprintln!("chiron-update-tool: {error}");
        std::process::exit(2);
    }
}

fn take_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, UpdateError> {
    args.next()
        .ok_or_else(|| UpdateError::Manifest(format!("missing value for {flag}")))
}

fn run() -> Result<(), UpdateError> {
    let mut args = std::env::args().skip(1);
    let Some(command) = args.next() else {
        return Err(UpdateError::Manifest(usage().to_owned()));
    };
    match command.as_str() {
        "emit-manifest" => {
            let mut stage_dir: Option<PathBuf> = None;
            let mut version: Option<String> = None;
            let mut full_asset: Option<String> = None;
            let mut full_path: Option<PathBuf> = None;
            let mut installer_asset: Option<String> = None;
            let mut installer_path: Option<PathBuf> = None;
            let mut min_updater_version: Option<String> = None;
            let mut notes: Option<String> = None;
            let mut published_at: Option<String> = None;
            let mut out: Option<PathBuf> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--stage-dir" => stage_dir = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--version" => version = Some(take_value(&mut args, &flag)?),
                    "--full-asset" => full_asset = Some(take_value(&mut args, &flag)?),
                    "--full-path" => full_path = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--installer-asset" => installer_asset = Some(take_value(&mut args, &flag)?),
                    "--installer-path" => {
                        installer_path = Some(PathBuf::from(take_value(&mut args, &flag)?))
                    }
                    "--min-updater-version" => {
                        min_updater_version = Some(take_value(&mut args, &flag)?)
                    }
                    "--notes" => notes = Some(take_value(&mut args, &flag)?),
                    "--published-at" => published_at = Some(take_value(&mut args, &flag)?),
                    "--out" => out = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let installer = match (installer_asset, installer_path) {
                (Some(asset), Some(path)) => Some(AssetInput { asset, path }),
                (None, None) => None,
                _ => {
                    return Err(UpdateError::Manifest(
                        "--installer-asset and --installer-path must be supplied together"
                            .to_owned(),
                    ));
                }
            };
            let manifest = build_manifest(ManifestInput {
                version: version
                    .ok_or_else(|| UpdateError::Manifest("missing --version".to_owned()))?,
                stage_dir: stage_dir
                    .ok_or_else(|| UpdateError::Manifest("missing --stage-dir".to_owned()))?,
                full: AssetInput {
                    asset: full_asset
                        .ok_or_else(|| UpdateError::Manifest("missing --full-asset".to_owned()))?,
                    path: full_path
                        .ok_or_else(|| UpdateError::Manifest("missing --full-path".to_owned()))?,
                },
                installer,
                deltas: vec![],
                min_updater_version,
                published_at,
                notes,
                requires_installer: false,
            })?;
            let payload = manifest_payload_bytes(&manifest)?;
            let out = out.ok_or_else(|| UpdateError::Manifest("missing --out".to_owned()))?;
            if let Some(parent) = out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&out, payload)?;
            println!(
                "wrote {} (version {}, files {})",
                out.display(),
                manifest.version,
                manifest.files.len()
            );
        }
        "verify" => {
            let mut envelope: Option<PathBuf> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--envelope" => envelope = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let envelope =
                envelope.ok_or_else(|| UpdateError::Manifest("missing --envelope".to_owned()))?;
            let bytes = fs::read(&envelope)?;
            let anchors = TrustAnchor::pinned_anchors()?;
            let verified = verify_manifest_envelope(&bytes, &anchors)?;
            println!(
                "verified version={} tag={} channel={} files={} full={} anchor={} payload_sha256={}",
                verified.manifest.version,
                verified.manifest.tag,
                verified.manifest.channel,
                verified.manifest.files.len(),
                verified.manifest.full.asset,
                verified.trust_anchor_sha256,
                verified.payload_sha256,
            );
        }
        "verify-file" => {
            let mut path: Option<PathBuf> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--path" => path = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let path = path.ok_or_else(|| UpdateError::Manifest("missing --path".to_owned()))?;
            chiron_update::authenticode::verify_pe_with_pinned_certificate(&path)?;
            println!("verified pinned Authenticode signature: {}", path.display());
        }
        "version" => {
            let mut version: Option<String> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--version" => version = Some(take_value(&mut args, &flag)?),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let version =
                version.ok_or_else(|| UpdateError::Manifest("missing --version".to_owned()))?;
            println!("{}", windows_file_version_text(&version)?);
        }
        "help" | "--help" | "-h" => println!("{}", usage()),
        other => return Err(UpdateError::Manifest(format!("unknown command {other}"))),
    }
    Ok(())
}
