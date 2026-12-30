use std::fs;
use std::path::{Path, PathBuf};

use chiron_update::CheckResult;
use chiron_update::apply::apply_plan;
use chiron_update::delta::{DeltaMetadata, generate_delta};
use chiron_update::error::UpdateError;
use chiron_update::generate::{
    AssetInput, DeltaInput, ManifestInput, build_manifest, manifest_payload_bytes,
};
use chiron_update::hash::sha256_hex;
use chiron_update::manifest::{Manifest, VerifiedManifest};
use chiron_update::service::{PlanOptions, PrepareRequest, PreparedUpdate, UpdateService};
use chiron_update::trust::TrustAnchor;
use chiron_update::{
    CheckOutcome, UpdateClient, verify_manifest_envelope, windows_file_version_text,
};

fn usage() -> &'static str {
    "chiron-update-tool emit-manifest --stage-dir <dir> --version <semver> --full-asset <name> --full-path <file> --out <json> [--installer-asset <name> --installer-path <file>] [--delta-metadata <json>]... [--min-updater-version <semver>] [--notes <text>] [--published-at <text>]\n\
     chiron-update-tool generate-delta --asset <name> --base-version <semver> --base-dir <dir> --target-version <semver> --target-dir <dir> --out <bin> --metadata-out <json>\n\
     chiron-update-tool verify --envelope <chiron-update.json>\n\
     chiron-update-tool check --current-version <semver>\n\
     chiron-update-tool verify-file --path <signed.exe>\n\
     chiron-update-tool version --version <semver>\n\
     chiron-update-tool plan-update --current-version <semver> (--online | --manifest <signed.json> | --manifest-payload <unsigned.json> --allow-unsigned-payload) --install-root <dir> --staging-root <dir> [--base-manifest <signed.json> | --base-manifest-payload <unsigned.json>] [--full-asset <file>] [--delta-asset <file>] [--force-full] [--wait-pid <pid>] [--launch-exe <relative>] [--launch-arg <arg>]...\n\
     chiron-update-tool apply-plan --plan <plan.json> --plan-sha256 <hex> --install-root <dir>"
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
            let mut delta_metadata_paths: Vec<PathBuf> = Vec::new();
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
                    "--delta-metadata" => {
                        delta_metadata_paths.push(PathBuf::from(take_value(&mut args, &flag)?))
                    }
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
            let version =
                version.ok_or_else(|| UpdateError::Manifest("missing --version".to_owned()))?;
            let mut deltas = Vec::with_capacity(delta_metadata_paths.len());
            for path in delta_metadata_paths {
                let bytes = fs::read(&path)?;
                let metadata: DeltaMetadata = serde_json::from_slice(&bytes).map_err(|error| {
                    UpdateError::Delta(format!(
                        "invalid delta metadata {}: {error}",
                        path.display()
                    ))
                })?;
                if metadata.target_version != version {
                    return Err(UpdateError::Delta(format!(
                        "delta {} targets {}, but the update version is {version}",
                        path.display(),
                        metadata.target_version
                    )));
                }
                deltas.push(DeltaInput {
                    base_version: metadata.base_version,
                    base_tree_sha256: metadata.base_tree_sha256,
                    algorithm: metadata.algorithm,
                    asset: metadata.asset,
                    path: metadata.asset_path,
                });
            }
            let manifest = build_manifest(ManifestInput {
                version,
                stage_dir: stage_dir
                    .ok_or_else(|| UpdateError::Manifest("missing --stage-dir".to_owned()))?,
                full: AssetInput {
                    asset: full_asset
                        .ok_or_else(|| UpdateError::Manifest("missing --full-asset".to_owned()))?,
                    path: full_path
                        .ok_or_else(|| UpdateError::Manifest("missing --full-path".to_owned()))?,
                },
                installer,
                deltas,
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
        "check" => {
            let mut current_version: Option<String> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--current-version" => current_version = Some(take_value(&mut args, &flag)?),
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let current_version = current_version
                .ok_or_else(|| UpdateError::Manifest("missing --current-version".to_owned()))?;
            let client = UpdateClient::production(&current_version)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| {
                    UpdateError::Http(format!("cannot start update runtime: {error}"))
                })?;
            match runtime.block_on(client.check())? {
                CheckOutcome::UpToDate { current, latest } => {
                    println!("up-to-date current={current} latest={latest}");
                }
                CheckOutcome::Available(info) => {
                    println!(
                        "update-available current={} latest={} tag={} payload_sha256={}",
                        info.current, info.latest, info.manifest.tag, info.payload_sha256
                    );
                }
            }
        }
        "generate-delta" => {
            let mut asset: Option<String> = None;
            let mut base_version: Option<String> = None;
            let mut base_dir: Option<PathBuf> = None;
            let mut target_version: Option<String> = None;
            let mut target_dir: Option<PathBuf> = None;
            let mut out: Option<PathBuf> = None;
            let mut metadata_out: Option<PathBuf> = None;
            while let Some(flag) = args.next() {
                match flag.as_str() {
                    "--asset" => asset = Some(take_value(&mut args, &flag)?),
                    "--base-version" => base_version = Some(take_value(&mut args, &flag)?),
                    "--base-dir" => base_dir = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--target-version" => target_version = Some(take_value(&mut args, &flag)?),
                    "--target-dir" => {
                        target_dir = Some(PathBuf::from(take_value(&mut args, &flag)?))
                    }
                    "--out" => out = Some(PathBuf::from(take_value(&mut args, &flag)?)),
                    "--metadata-out" => {
                        metadata_out = Some(PathBuf::from(take_value(&mut args, &flag)?))
                    }
                    "--help" | "-h" => {
                        println!("{}", usage());
                        return Ok(());
                    }
                    other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
                }
            }
            let asset = asset.ok_or_else(|| UpdateError::Manifest("missing --asset".to_owned()))?;
            let base_version = base_version
                .ok_or_else(|| UpdateError::Manifest("missing --base-version".to_owned()))?;
            let base_dir =
                base_dir.ok_or_else(|| UpdateError::Manifest("missing --base-dir".to_owned()))?;
            let target_version = target_version
                .ok_or_else(|| UpdateError::Manifest("missing --target-version".to_owned()))?;
            let target_dir = target_dir
                .ok_or_else(|| UpdateError::Manifest("missing --target-dir".to_owned()))?;
            let out = out.ok_or_else(|| UpdateError::Manifest("missing --out".to_owned()))?;
            let metadata_out = metadata_out
                .ok_or_else(|| UpdateError::Manifest("missing --metadata-out".to_owned()))?;
            let metadata = generate_delta(
                &asset,
                &base_version,
                &base_dir,
                &target_version,
                &target_dir,
                &out,
            )?;
            let payload = serde_json::to_vec_pretty(&metadata).map_err(|error| {
                UpdateError::Manifest(format!("serialize delta metadata: {error}"))
            })?;
            if let Some(parent) = metadata_out.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&metadata_out, payload)?;
            println!(
                "wrote delta {} (size {}, replaced {}, deleted {}, unchanged {})",
                out.display(),
                metadata.size,
                metadata.replace_files,
                metadata.delete_files,
                metadata.unchanged_files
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
        "plan-update" => run_plan_update(&mut args)?,
        "apply-plan" => run_apply_plan(&mut args)?,
        "help" | "--help" | "-h" => println!("{}", usage()),
        other => return Err(UpdateError::Manifest(format!("unknown command {other}"))),
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct ReadyOutput<'a> {
    status: &'static str,
    #[serde(flatten)]
    prepared: &'a PreparedUpdate,
}

fn parse_unsigned_manifest(path: &Path) -> Result<VerifiedManifest, UpdateError> {
    let bytes = fs::read(path)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|error| {
        UpdateError::Manifest(format!(
            "invalid manifest payload {}: {error}",
            path.display()
        ))
    })?;
    manifest.validate()?;
    Ok(VerifiedManifest {
        manifest,
        payload_sha256: sha256_hex(&bytes),
        trust_anchor_sha256: "unsigned-offline-payload".to_owned(),
    })
}

fn run_plan_update(args: &mut impl Iterator<Item = String>) -> Result<(), UpdateError> {
    let mut current_version: Option<String> = None;
    let mut install_root: Option<PathBuf> = None;
    let mut staging_root: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut manifest_payload: Option<PathBuf> = None;
    let mut base_manifest: Option<PathBuf> = None;
    let mut base_manifest_payload: Option<PathBuf> = None;
    let mut full_asset: Option<PathBuf> = None;
    let mut delta_asset: Option<PathBuf> = None;
    let mut wait_pid: Option<u32> = None;
    let mut launch_exe: Option<String> = None;
    let mut launch_args: Vec<String> = Vec::new();
    let mut online = false;
    let mut allow_unsigned_payload = false;
    let mut force_full = false;

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--current-version" => current_version = Some(take_value(args, &flag)?),
            "--install-root" => install_root = Some(PathBuf::from(take_value(args, &flag)?)),
            "--staging-root" => staging_root = Some(PathBuf::from(take_value(args, &flag)?)),
            "--manifest" => manifest = Some(PathBuf::from(take_value(args, &flag)?)),
            "--manifest-payload" => {
                manifest_payload = Some(PathBuf::from(take_value(args, &flag)?))
            }
            "--base-manifest" => base_manifest = Some(PathBuf::from(take_value(args, &flag)?)),
            "--base-manifest-payload" => {
                base_manifest_payload = Some(PathBuf::from(take_value(args, &flag)?))
            }
            "--full-asset" => full_asset = Some(PathBuf::from(take_value(args, &flag)?)),
            "--delta-asset" => delta_asset = Some(PathBuf::from(take_value(args, &flag)?)),
            "--wait-pid" => {
                let value = take_value(args, &flag)?;
                wait_pid = Some(value.parse::<u32>().map_err(|error| {
                    UpdateError::Plan(format!("invalid --wait-pid {value}: {error}"))
                })?);
            }
            "--launch-exe" => launch_exe = Some(take_value(args, &flag)?),
            "--launch-arg" => launch_args.push(take_value(args, &flag)?),
            "--online" => online = true,
            "--allow-unsigned-payload" => allow_unsigned_payload = true,
            "--force-full" => force_full = true,
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
        }
    }

    let current_version = current_version
        .ok_or_else(|| UpdateError::Manifest("missing --current-version".to_owned()))?;
    let install_root =
        install_root.ok_or_else(|| UpdateError::Manifest("missing --install-root".to_owned()))?;
    let staging_root =
        staging_root.ok_or_else(|| UpdateError::Manifest("missing --staging-root".to_owned()))?;
    if manifest.is_some() as u8 + manifest_payload.is_some() as u8 + online as u8 != 1 {
        return Err(UpdateError::Manifest(
            "supply exactly one of --online, --manifest, or --manifest-payload".to_owned(),
        ));
    }
    if base_manifest.is_some() && base_manifest_payload.is_some() {
        return Err(UpdateError::Manifest(
            "--base-manifest and --base-manifest-payload are mutually exclusive".to_owned(),
        ));
    }
    if (manifest_payload.is_some() || base_manifest_payload.is_some()) && !allow_unsigned_payload {
        return Err(UpdateError::Manifest(
            "unsigned manifest payloads are for offline tests only; pass --allow-unsigned-payload"
                .to_owned(),
        ));
    }

    let mut service = UpdateService::production(&current_version, staging_root)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| UpdateError::Http(format!("cannot start update runtime: {error}")))?;
    let check = if online {
        runtime.block_on(service.check())
    } else if let Some(path) = manifest.as_ref() {
        let bytes = fs::read(path)?;
        service.check_envelope(&bytes)
    } else {
        let path = manifest_payload
            .as_ref()
            .ok_or_else(|| UpdateError::Manifest("missing manifest".to_owned()))?;
        eprintln!(
            "warning: --allow-unsigned-payload is enabled; this manifest was NOT signature-verified"
        );
        let verified = parse_unsigned_manifest(path)?;
        service.check_verified(verified)
    };

    if let CheckResult::UpToDate { current, latest } = &check {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "status": "up_to_date",
                "current_version": current,
                "latest_version": latest,
            }))?
        );
        return Ok(());
    }
    if let CheckResult::Error { error } = &check {
        return Err(UpdateError::Service(error.clone()));
    }

    let base_tree = if let Some(path) = base_manifest.as_ref() {
        let bytes = fs::read(path)?;
        let anchors = TrustAnchor::pinned_anchors()?;
        Some(verify_manifest_envelope(&bytes, &anchors)?.manifest)
    } else if let Some(path) = base_manifest_payload.as_ref() {
        Some(parse_unsigned_manifest(path)?.manifest)
    } else {
        None
    };
    if let Some(base) = base_tree.as_ref()
        && base.version != current_version
    {
        return Err(UpdateError::Manifest(format!(
            "base manifest version {} does not match --current-version {current_version}",
            base.version
        )));
    }

    let request = PrepareRequest {
        install_root,
        base_tree: base_tree.map(|manifest| manifest.files),
        local_full_asset: full_asset,
        local_delta_asset: delta_asset,
        force_full,
        plan: PlanOptions {
            launch_exe,
            launch_args,
            wait_pid,
        },
        progress: None,
    };
    let prepared = runtime
        .block_on(service.prepare(request))
        .map_err(UpdateError::from)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&ReadyOutput {
            status: "ready",
            prepared: &prepared,
        })?
    );
    Ok(())
}

fn run_apply_plan(args: &mut impl Iterator<Item = String>) -> Result<(), UpdateError> {
    let mut plan: Option<PathBuf> = None;
    let mut plan_sha256: Option<String> = None;
    let mut install_root: Option<PathBuf> = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--plan" => plan = Some(PathBuf::from(take_value(args, &flag)?)),
            "--plan-sha256" => plan_sha256 = Some(take_value(args, &flag)?),
            "--install-root" => install_root = Some(PathBuf::from(take_value(args, &flag)?)),
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            other => return Err(UpdateError::Manifest(format!("unknown option {other}"))),
        }
    }
    let plan = plan.ok_or_else(|| UpdateError::Plan("missing --plan".to_owned()))?;
    let plan_sha256 =
        plan_sha256.ok_or_else(|| UpdateError::Plan("missing --plan-sha256".to_owned()))?;
    let install_root =
        install_root.ok_or_else(|| UpdateError::Plan("missing --install-root".to_owned()))?;
    let result = apply_plan(&plan, &plan_sha256, &install_root)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    if let Some(error) = result.relaunch_error {
        return Err(UpdateError::Apply(format!(
            "files were updated but the new version could not be started: {error}"
        )));
    }
    Ok(())
}
