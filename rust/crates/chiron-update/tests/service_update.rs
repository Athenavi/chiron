mod common;

use std::fs;
use std::sync::{Arc, Mutex};

use chiron_update::CheckResult;
use chiron_update::apply::{APPLY_PLAN_SCHEMA, ApplyPlan, apply_plan};
use chiron_update::error::{UpdateError, UpdateErrorKind};
use chiron_update::generate::AssetInput;
use chiron_update::hash::sha256_file;
use chiron_update::service::{
    PlanOptions, PrepareProgress, PrepareRequest, PrepareStage, UpdateMethod, UpdateMethodKind,
    UpdateState,
};
use common::{
    DeltaFixture, check_available, delta_fixture, manifest_for, service, signed_envelope,
    tamper_signature, test_key, write_tree,
};

fn assert_tree(root: &std::path::Path, files: &[(String, Vec<u8>)]) {
    for (relative, bytes) in files {
        assert_eq!(
            fs::read(root.join(relative)).expect("tree file"),
            *bytes,
            "tree file differs: {relative}"
        );
    }
}

fn fixture_request(
    _dir: &std::path::Path,
    install_root: &std::path::Path,
    fixture: &DeltaFixture,
) -> PrepareRequest {
    PrepareRequest {
        install_root: install_root.to_path_buf(),
        base_tree: Some(fixture.base_manifest.files.clone()),
        local_full_asset: Some(fixture.target_zip.clone()),
        local_delta_asset: Some(fixture.delta_path.clone()),
        force_full: false,
        plan: PlanOptions::default(),
        progress: None,
    }
}

#[tokio::test]
async fn delta_update_stages_plans_and_applies_only_to_the_temp_install_root() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let envelope = signed_envelope(key, &fixture.target_manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    let mut service = service(key, "2.270101.1", &staging_root);

    let available = check_available(&mut service, &envelope);
    assert_eq!(available.current_version, "2.270101.1");
    assert_eq!(available.version, "2.270101.2");
    assert_eq!(available.notes.as_deref(), Some("test notes"));
    assert_eq!(available.delta_count, 1);
    assert!(available.requires_restart);
    assert!(!available.requires_installer);

    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let mut request = fixture_request(dir.path(), &install_root, &fixture);
    request.progress = Some(Box::new(move |progress: PrepareProgress| {
        sink.lock()
            .unwrap()
            .push((progress.stage, progress.method, progress.asset));
    }));

    let prepared = service.prepare(request).await.expect("stage update");
    assert_eq!(prepared.current_version, "2.270101.1");
    assert_eq!(prepared.version, "2.270101.2");
    assert_eq!(prepared.notes.as_deref(), Some("test notes"));
    assert_eq!(prepared.method.kind(), UpdateMethodKind::Delta);
    assert!(matches!(prepared.method, UpdateMethod::Delta { .. }));
    assert!(prepared.delta_fallback.is_none());
    assert!(prepared.requires_restart);
    assert_eq!(prepared.staged_files, fixture.target_files.len());
    assert_eq!(
        prepared.staged_bytes,
        fixture
            .target_files
            .iter()
            .map(|(_, bytes)| bytes.len() as u64)
            .sum::<u64>()
    );
    assert!(matches!(service.status(), UpdateState::Ready { .. }));
    assert!(service.prepared().is_some());

    let recorded = events.lock().unwrap();
    assert_eq!(
        recorded.first().map(|(stage, method, _)| (*stage, *method)),
        Some((PrepareStage::Downloading, Some(UpdateMethodKind::Delta)))
    );
    assert!(recorded.iter().any(|(stage, method, asset)| {
        *stage == PrepareStage::Staging
            && *method == Some(UpdateMethodKind::Delta)
            && asset.as_deref()
                == Some("chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin")
    }));
    assert_eq!(
        recorded.last().map(|(stage, method, _)| (*stage, *method)),
        Some((PrepareStage::Planning, Some(UpdateMethodKind::Delta)))
    );
    drop(recorded);

    let plan_bytes = fs::read(&prepared.plan_path).expect("plan bytes");
    let (_, plan_sha256) = sha256_file(&prepared.plan_path).expect("plan hash");
    assert_eq!(plan_sha256, prepared.plan_sha256);
    let plan: ApplyPlan = serde_json::from_slice(&plan_bytes).expect("plan json");
    assert_eq!(plan.schema, APPLY_PLAN_SCHEMA);
    assert_eq!(plan.version, "2.270101.2");
    assert_eq!(plan.install_root, fs::canonicalize(&install_root).unwrap());
    assert_eq!(plan.stage_dir, prepared.stage_dir);
    assert_eq!(plan.backup_dir, prepared.backup_dir);
    assert_eq!(
        plan.result_path.as_deref(),
        Some(prepared.result_path.as_path())
    );
    assert!(plan.launch_exe.is_none());
    assert!(plan.launch_args.is_empty());
    assert!(plan.wait_pid.is_none());
    assert_eq!(plan.files.len(), fixture.target_files.len());
    assert_eq!(plan.delete, vec!["resources/old.txt".to_owned()]);
    assert_tree(&prepared.stage_dir, &fixture.target_files);

    // Staging the update must not touch the install root.
    assert_tree(&install_root, &fixture.base_files);
    assert!(!install_root.join("resources/new.txt").exists());
    assert!(install_root.join("resources/old.txt").exists());

    let result = apply_plan(
        &prepared.plan_path,
        &prepared.plan_sha256,
        &prepared.install_root,
    )
    .expect("apply plan");
    assert!(result.ok);
    assert_eq!(result.applied, fixture.target_files.len());
    assert_eq!(result.deleted, 1);
    assert_tree(&install_root, &fixture.target_files);
    assert!(!install_root.join("resources/old.txt").exists());
    assert_eq!(
        fs::read(prepared.backup_dir.join("resources/old.txt")).unwrap(),
        b"old-only"
    );
    assert_eq!(
        fs::read(prepared.backup_dir.join("chiron-desktop.exe")).unwrap(),
        b"old-app-bytes"
    );
}

#[tokio::test]
async fn bad_delta_asset_falls_back_to_the_full_payload_and_records_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let envelope = signed_envelope(key, &fixture.target_manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    let mut service = service(key, "2.270101.1", &staging_root);
    check_available(&mut service, &envelope);

    let mut corrupted = fs::read(&fixture.delta_path).unwrap();
    corrupted[0] ^= 0x01;
    let bad_delta = dir.path().join("bad-delta.bin");
    fs::write(&bad_delta, corrupted).unwrap();
    let mut request = fixture_request(dir.path(), &install_root, &fixture);
    request.local_delta_asset = Some(bad_delta);

    let prepared = service.prepare(request).await.expect("full fallback");
    assert!(matches!(prepared.method, UpdateMethod::Full { .. }));
    assert_eq!(prepared.method.kind(), UpdateMethodKind::Full);
    let fallback = prepared.delta_fallback.expect("fallback reason");
    assert_eq!(fallback.kind, UpdateErrorKind::Integrity);
    assert_tree(&prepared.stage_dir, &fixture.target_files);
    assert_tree(&install_root, &fixture.base_files);

    let plan: ApplyPlan = serde_json::from_slice(&fs::read(&prepared.plan_path).unwrap()).unwrap();
    assert_eq!(plan.delete, vec!["resources/old.txt".to_owned()]);

    let result = apply_plan(
        &prepared.plan_path,
        &prepared.plan_sha256,
        &prepared.install_root,
    )
    .expect("apply full fallback");
    assert!(result.ok);
    assert_tree(&install_root, &fixture.target_files);
    assert!(!install_root.join("resources/old.txt").exists());
}

#[tokio::test]
async fn tampered_install_baseline_disables_delta_and_skips_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let envelope = signed_envelope(key, &fixture.target_manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    // Same length, different bytes: a delta must not use this as its base.
    fs::write(install_root.join("resources/keep.txt"), b"KEEP-ME").unwrap();

    let mut service = service(key, "2.270101.1", &staging_root);
    check_available(&mut service, &envelope);
    let request = fixture_request(dir.path(), &install_root, &fixture);
    let prepared = service.prepare(request).await.expect("full fallback");
    assert_eq!(prepared.method.kind(), UpdateMethodKind::Full);
    let fallback = prepared.delta_fallback.expect("base mismatch reason");
    assert_eq!(fallback.kind, UpdateErrorKind::Delta);
    assert_tree(&prepared.stage_dir, &fixture.target_files);

    let plan: ApplyPlan = serde_json::from_slice(&fs::read(&prepared.plan_path).unwrap()).unwrap();
    assert!(
        plan.delete.is_empty(),
        "old files must not be deleted when the installed baseline was not verified"
    );
    let result = apply_plan(
        &prepared.plan_path,
        &prepared.plan_sha256,
        &prepared.install_root,
    )
    .expect("apply");
    assert!(result.ok);
    assert_eq!(result.deleted, 0);
    assert_tree(&install_root, &fixture.target_files);
    assert!(
        install_root.join("resources/old.txt").exists(),
        "unknown or unverified old files are left in place"
    );
}

#[tokio::test]
async fn delta_for_another_base_version_is_ignored_in_favour_of_full() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let mut manifest = fixture.target_manifest.clone();
    manifest.deltas[0].base_version = "2.270101.0".to_owned();
    manifest.validate().expect("valid synthetic delta metadata");
    let envelope = signed_envelope(key, &manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    let mut service = service(key, "2.270101.1", &staging_root);
    check_available(&mut service, &envelope);
    let request = fixture_request(dir.path(), &install_root, &fixture);

    let prepared = service.prepare(request).await.expect("full fallback");
    assert_eq!(prepared.method.kind(), UpdateMethodKind::Full);
    assert!(
        prepared.delta_fallback.is_none(),
        "an ineligible base is a normal full-only choice, not a failed attempt"
    );
    assert_tree(&prepared.stage_dir, &fixture.target_files);
}

#[tokio::test]
async fn tampered_full_asset_fails_without_mutating_the_install_root_and_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let envelope = signed_envelope(key, &fixture.target_manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    let mut service = service(key, "2.270101.1", &staging_root);
    check_available(&mut service, &envelope);

    let mut corrupted = fs::read(&fixture.target_zip).unwrap();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0x01;
    let bad_full = dir.path().join("bad-full.zip");
    fs::write(&bad_full, corrupted).unwrap();
    let mut request = fixture_request(dir.path(), &install_root, &fixture);
    request.local_full_asset = Some(bad_full);
    request.local_delta_asset = None;
    request.force_full = true;

    let failure = service.prepare(request).await.expect_err("must fail");
    assert_eq!(failure.kind, UpdateErrorKind::Integrity);
    match service.status() {
        UpdateState::Failed {
            version: Some(version),
            error,
        } => {
            assert_eq!(version, "2.270101.2");
            assert_eq!(error.kind, UpdateErrorKind::Integrity);
        }
        other => panic!("unexpected state {other:?}"),
    }
    assert_tree(&install_root, &fixture.base_files);
    assert!(!staging_root.join("2.270101.2/plan.json").exists());
    assert!(service.prepared().is_none());

    let mut retry = fixture_request(dir.path(), &install_root, &fixture);
    retry.force_full = true;
    let prepared = service
        .prepare(retry)
        .await
        .expect("retry with the verified full asset");
    assert_eq!(prepared.method.kind(), UpdateMethodKind::Full);
    assert!(matches!(service.status(), UpdateState::Ready { .. }));
}

#[tokio::test]
async fn installer_required_update_is_visible_but_not_staged_as_plain_files() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let target_dir = dir.path().join("target-tree");
    let installer_path = dir.path().join("setup.exe");
    fs::write(&installer_path, b"installer-bytes").unwrap();
    let manifest = manifest_for(
        "2.270101.2",
        &target_dir,
        &fixture.target_zip,
        vec![],
        Some(AssetInput {
            asset: "chiron-desktop-2.270101.2-win-x64-setup.exe".to_owned(),
            path: installer_path,
        }),
        true,
        Some("needs the installer"),
    );
    let envelope = signed_envelope(key, &manifest);
    let staging_root = dir.path().join("updates");
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);
    let mut service = service(key, "2.270101.1", &staging_root);

    let available = check_available(&mut service, &envelope);
    assert!(available.requires_installer);
    assert!(available.requires_restart);
    let request = PrepareRequest {
        install_root,
        local_full_asset: Some(fixture.target_zip),
        ..PrepareRequest::default()
    };
    let failure = service
        .prepare(request)
        .await
        .expect_err("must not fake file staging");
    assert_eq!(failure.kind, UpdateErrorKind::Unsupported);
    assert!(matches!(
        service.status(),
        UpdateState::Failed {
            version: Some(version),
            ..
        } if version == "2.270101.2"
    ));
}

#[tokio::test]
async fn check_reports_up_to_date_signature_errors_and_failure_classification() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = delta_fixture(dir.path());
    let key = test_key();
    let envelope = signed_envelope(key, &fixture.target_manifest);
    let install_root = dir.path().join("install");
    write_tree(&install_root, &fixture.base_files);

    let mut up_to_date = service(key, "2.270101.2", &dir.path().join("updates-current"));
    match up_to_date.check_envelope(&envelope) {
        CheckResult::UpToDate { current, latest } => {
            assert_eq!(current, "2.270101.2");
            assert_eq!(latest, "2.270101.2");
        }
        other => panic!("expected up to date, got {other:?}"),
    }
    assert!(matches!(up_to_date.status(), UpdateState::UpToDate { .. }));
    let failure = up_to_date
        .prepare(PrepareRequest {
            install_root: install_root.clone(),
            ..PrepareRequest::default()
        })
        .await
        .expect_err("nothing to prepare");
    assert_eq!(failure.kind, UpdateErrorKind::Unsupported);
    assert!(matches!(
        up_to_date.status(),
        UpdateState::Failed { version: None, .. }
    ));

    let mut bad_signature = service(key, "2.270101.1", &dir.path().join("updates-bad"));
    let tampered = tamper_signature(&envelope);
    match bad_signature.check_envelope(&tampered) {
        CheckResult::Error { error } => assert_eq!(error.kind, UpdateErrorKind::Signature),
        other => panic!("expected signature error, got {other:?}"),
    }
    assert!(bad_signature.available().is_none());
    assert!(matches!(
        bad_signature.status(),
        UpdateState::Error { error } if error.kind == UpdateErrorKind::Signature
    ));

    assert_eq!(UpdateError::Signature.kind(), UpdateErrorKind::Signature);
    assert_eq!(
        UpdateError::HttpStatus {
            status: 404,
            url: "https://example.invalid".to_owned()
        }
        .kind(),
        UpdateErrorKind::Network
    );
    assert_eq!(
        UpdateError::DigestMismatch {
            path: "app.exe".into(),
            expected: "a".repeat(64),
            actual: "b".repeat(64),
        }
        .kind(),
        UpdateErrorKind::Integrity
    );
    assert_eq!(
        UpdateError::Delta("bad base".to_owned()).kind(),
        UpdateErrorKind::Delta
    );
    assert_eq!(
        UpdateError::Plan("bad plan".to_owned()).kind(),
        UpdateErrorKind::Apply
    );
    assert_eq!(
        UpdateError::NotApplicable("installer required".to_owned()).kind(),
        UpdateErrorKind::Unsupported
    );
}
