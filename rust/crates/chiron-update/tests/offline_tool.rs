mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use chiron_update::apply::ApplyResult;
use chiron_update::error::{UpdateErrorKind, UpdateFailure};
use chiron_update::hash::sha256_file;
use chiron_update::service::{PreparedUpdate, UpdateMethod};
use common::{delta_fixture, write_tree};

fn tool(arguments: Vec<String>) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_chiron-update-tool"))
        .args(arguments)
        .output()
        .expect("run chiron-update-tool")
}

fn value(flag: &str, value: impl ToString) -> Vec<String> {
    vec![flag.to_owned(), value.to_string()]
}

fn plan_update_arguments(
    current: &str,
    manifest_payload: &Path,
    base_manifest_payload: &Path,
    install_root: &Path,
    staging_root: &Path,
    full_asset: &Path,
    delta_asset: &Path,
) -> Vec<String> {
    let mut arguments = vec!["plan-update".to_owned()];
    arguments.extend(value("--current-version", current));
    arguments.extend(value("--manifest-payload", manifest_payload.display()));
    arguments.extend(value(
        "--base-manifest-payload",
        base_manifest_payload.display(),
    ));
    arguments.extend(value("--install-root", install_root.display()));
    arguments.extend(value("--staging-root", staging_root.display()));
    arguments.extend(value("--full-asset", full_asset.display()));
    arguments.extend(value("--delta-asset", delta_asset.display()));
    arguments.push("--allow-unsigned-payload".to_owned());
    arguments
}

#[test]
fn offline_plan_update_and_apply_plan_round_trip_on_temp_directories() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let base_manifest_path = dir.path().join("base.payload.json");
    let target_manifest_path = dir.path().join("target.payload.json");
    fs::write(
        &base_manifest_path,
        chiron_update::generate::manifest_payload_bytes(&fixture.base_manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        &target_manifest_path,
        chiron_update::generate::manifest_payload_bytes(&fixture.target_manifest).unwrap(),
    )
    .unwrap();
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);

    let output = tool(plan_update_arguments(
        "2.270101.1",
        &target_manifest_path,
        &base_manifest_path,
        &install_root,
        &dir.path().join("updates"),
        &fixture.target_zip,
        &fixture.delta_path,
    ));
    assert!(
        output.status.success(),
        "plan-update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--allow-unsigned-payload"),
        "the unsigned test mode must announce itself"
    );
    let prepared: PreparedUpdate = serde_json::from_slice(&output.stdout).expect("prepared json");
    assert_eq!(prepared.version, "2.270101.2");
    assert!(matches!(prepared.method, UpdateMethod::Delta { .. }));
    assert!(prepared.delta_fallback.is_none());
    assert!(
        install_root.join("resources/old.txt").exists(),
        "prepare must not mutate the install root"
    );
    let (_, plan_hash) = sha256_file(&prepared.plan_path).unwrap();
    assert_eq!(plan_hash, prepared.plan_sha256);

    let mut arguments = vec!["apply-plan".to_owned()];
    arguments.extend(value("--plan", prepared.plan_path.display()));
    arguments.extend(value("--plan-sha256", &prepared.plan_sha256));
    arguments.extend(value("--install-root", prepared.install_root.display()));
    let applied = tool(arguments);
    assert!(
        applied.status.success(),
        "apply-plan failed: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let result: ApplyResult = serde_json::from_slice(&applied.stdout).expect("apply result json");
    assert!(result.ok);
    assert_eq!(result.applied, fixture.target_files.len());
    assert_eq!(result.deleted, 1);
    for (relative, bytes) in &fixture.target_files {
        assert_eq!(fs::read(install_root.join(relative)).unwrap(), *bytes);
    }
    assert!(!install_root.join("resources/old.txt").exists());

    // Same tool, bad delta asset: the delta attempt must fall back to full.
    let second_install = dir.path().join("install-full-fallback");
    write_tree(&second_install, &fixture.base_files);
    let mut bad_delta = fs::read(&fixture.delta_path).unwrap();
    bad_delta[0] ^= 0x01;
    let bad_delta_path = dir.path().join("bad-delta.bin");
    fs::write(&bad_delta_path, bad_delta).unwrap();
    let fallback = tool(plan_update_arguments(
        "2.270101.1",
        &target_manifest_path,
        &base_manifest_path,
        &second_install,
        &dir.path().join("updates-fallback"),
        &fixture.target_zip,
        &bad_delta_path,
    ));
    assert!(
        fallback.status.success(),
        "plan-update fallback failed: {}",
        String::from_utf8_lossy(&fallback.stderr)
    );
    let prepared: PreparedUpdate =
        serde_json::from_slice(&fallback.stdout).expect("fallback prepared json");
    assert!(matches!(prepared.method, UpdateMethod::Full { .. }));
    let reason: UpdateFailure = prepared.delta_fallback.expect("fallback reason");
    assert_eq!(reason.kind, UpdateErrorKind::Integrity);
    assert_eq!(
        fs::read(second_install.join("chiron-desktop.exe")).unwrap(),
        b"old-app-bytes"
    );

    // A tampered plan hash is refused by the offline apply command.
    let mut arguments = vec!["apply-plan".to_owned()];
    arguments.extend(value("--plan", prepared.plan_path.display()));
    arguments.extend(value("--plan-sha256", "0".repeat(64)));
    arguments.extend(value("--install-root", second_install.display()));
    let rejected = tool(arguments);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("plan sha256 does not match"),
        "unexpected rejection: {}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(
        fs::read(second_install.join("chiron-desktop.exe")).unwrap(),
        b"old-app-bytes"
    );
}
