//! 运行时 cua-driver 包清单（manifest.json）解析与逐文件校验的 fail-closed 测试。
//!
//! 合成包用 `DriverPackageTrust::UnpinnedDev`（显式开发/测试注入）；生产固定值用仓库里真实的
//! `resources/cua-driver/` 验证（缺失时跳过）。不启动任何驱动进程。

use std::path::{Path, PathBuf};

use chiron_engine::cua::driver::{
    CUA_DRIVER_EXE_RELATIVE_PATH, CUA_DRIVER_EXE_SHA256, CUA_DRIVER_MANIFEST_BYTES,
    CUA_DRIVER_MANIFEST_FILE, CUA_DRIVER_MANIFEST_SHA256, CUA_DRIVER_UIA_RELATIVE_PATH,
    DriverPackageTrust,
};
use chiron_engine::cua::{CuaErrorCode, DriverPackage, sha256_hex};
use serde_json::{Value, json};

const EXE: &[u8] = b"MZ synthetic cua-driver.exe payload";
const UIA: &[u8] = b"MZ synthetic cua-driver-uia.exe payload";

fn manifest_json(exe: &[u8], uia: &[u8]) -> Value {
    json!({
        "schemaVersion": 1,
        "name": "cua-driver",
        "version": "0.73.7",
        "platform": "win32-x64",
        "versionOutput": "cua-driver 0.73.7",
        "files": [
            {
                "path": "win32-x64/cua-driver.exe",
                "bytes": exe.len(),
                "sha256": sha256_hex(exe)
            },
            {
                "path": "win32-x64/cua-driver-uia.exe",
                "bytes": uia.len(),
                "sha256": sha256_hex(uia)
            }
        ]
    })
}

fn write_package(root: &Path, manifest: &Value) {
    let win = root.join("win32-x64");
    std::fs::create_dir_all(&win).expect("create win32-x64");
    std::fs::write(win.join("cua-driver.exe"), EXE).expect("write exe");
    std::fs::write(win.join("cua-driver-uia.exe"), UIA).expect("write uia");
    std::fs::write(root.join(CUA_DRIVER_MANIFEST_FILE), manifest.to_string())
        .expect("write manifest");
}

fn temp_package() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cua-driver");
    write_package(&root, &manifest_json(EXE, UIA));
    (dir, root)
}

#[test]
fn verified_package_round_trips_manifest_and_host_manifest() {
    let (_dir, root) = temp_package();
    let package =
        DriverPackage::load_verified(&root, DriverPackageTrust::UnpinnedDev).expect("verify");
    assert_eq!(package.manifest().version, "0.73.7");
    assert_eq!(package.manifest().platform, "win32-x64");
    assert_eq!(package.manifest().files.len(), 2);
    assert_eq!(package.manifest_sha256().len(), 64);
    let host = package.driver_manifest().expect("host manifest");
    assert_eq!(host.version, "0.73.7");
    assert_eq!(
        host.relative_path,
        "resources/cua-driver/win32-x64/cua-driver.exe"
    );
    assert_eq!(host.sha256, sha256_hex(EXE));
    assert_eq!(host.size, EXE.len() as u64);
    assert!(package.driver_exe().ends_with("win32-x64/cua-driver.exe"));
    assert!(
        package
            .uia_helper()
            .ends_with("win32-x64/cua-driver-uia.exe")
    );
}

#[test]
fn pinned_trust_rejects_any_manifest_other_than_the_compiled_identity() {
    let (_dir, root) = temp_package();
    let error = DriverPackage::load_verified(&root, DriverPackageTrust::Pinned)
        .expect_err("synthetic manifest is not the shipped pinned manifest");
    assert_eq!(error.code(), CuaErrorCode::DriverIntegrityMismatch);
}

#[test]
fn missing_manifest_or_listed_file_is_driver_missing() {
    let (dir, root) = temp_package();
    std::fs::remove_file(root.join("win32-x64/cua-driver-uia.exe")).expect("remove uia");
    let error = DriverPackage::load_verified(&root, DriverPackageTrust::UnpinnedDev)
        .expect_err("missing helper must fail");
    assert_eq!(error.code(), CuaErrorCode::DriverMissing);

    let _ = dir;
    let (dir2, root2) = temp_package();
    std::fs::remove_file(root2.join(CUA_DRIVER_MANIFEST_FILE)).expect("remove manifest");
    let error = DriverPackage::load_verified(&root2, DriverPackageTrust::UnpinnedDev)
        .expect_err("missing manifest must fail");
    assert_eq!(error.code(), CuaErrorCode::DriverMissing);
    let _ = dir2;
}

#[test]
fn size_and_hash_mismatches_are_integrity_failures() {
    // Same-size, different-content swap.
    let (_dir, root) = temp_package();
    let mut same_size = EXE.to_vec();
    same_size[0] = b'X';
    std::fs::write(root.join("win32-x64/cua-driver.exe"), &same_size).expect("swap exe");
    let error = DriverPackage::load_verified(&root, DriverPackageTrust::UnpinnedDev)
        .expect_err("hash mismatch must fail");
    assert_eq!(error.code(), CuaErrorCode::DriverIntegrityMismatch);

    // Truncated/oversized file.
    let (_dir2, root2) = temp_package();
    let mut longer = EXE.to_vec();
    longer.push(0);
    std::fs::write(root2.join("win32-x64/cua-driver.exe"), &longer).expect("extend exe");
    let error = DriverPackage::load_verified(&root2, DriverPackageTrust::UnpinnedDev)
        .expect_err("size mismatch must fail");
    assert_eq!(error.code(), CuaErrorCode::DriverIntegrityMismatch);
}

#[test]
fn manifest_version_platform_and_required_file_rules_fail_closed() {
    let check = |manifest: Value| {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("cua-driver");
        write_package(&root, &manifest);
        DriverPackage::load_verified(&root, DriverPackageTrust::UnpinnedDev).map(|_| ())
    };

    let mut wrong_version = manifest_json(EXE, UIA);
    wrong_version["version"] = json!("0.73.6");
    assert_eq!(
        check(wrong_version).expect_err("version").code(),
        CuaErrorCode::DriverVersionMismatch
    );

    let mut wrong_platform = manifest_json(EXE, UIA);
    wrong_platform["platform"] = json!("linux-x64");
    assert_eq!(
        check(wrong_platform).expect_err("platform").code(),
        CuaErrorCode::DriverManifestInvalid
    );

    let mut missing_uia_entry = manifest_json(EXE, UIA);
    missing_uia_entry["files"]
        .as_array_mut()
        .expect("files")
        .pop();
    assert_eq!(
        check(missing_uia_entry).expect_err("uia required").code(),
        CuaErrorCode::DriverManifestInvalid
    );

    let mut traversal = manifest_json(EXE, UIA);
    traversal["files"][0]["path"] = json!("win32-x64/../cua-driver.exe");
    assert_eq!(
        check(traversal).expect_err("traversal").code(),
        CuaErrorCode::DriverManifestInvalid
    );

    let mut wrong_platform_dir = manifest_json(EXE, UIA);
    wrong_platform_dir["files"][0]["path"] = json!("linux-x64/cua-driver.exe");
    assert_eq!(
        check(wrong_platform_dir)
            .expect_err("outside win32-x64")
            .code(),
        CuaErrorCode::DriverManifestInvalid
    );

    let mut bad_hash = manifest_json(EXE, UIA);
    bad_hash["files"][0]["sha256"] = json!("not-a-sha256");
    assert_eq!(
        check(bad_hash).expect_err("bad hash").code(),
        CuaErrorCode::DriverManifestInvalid
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("cua-driver");
    std::fs::create_dir_all(root.join("win32-x64")).expect("dirs");
    std::fs::write(root.join(CUA_DRIVER_MANIFEST_FILE), b"{not json").expect("manifest");
    assert_eq!(
        DriverPackage::load_verified(&root, DriverPackageTrust::UnpinnedDev)
            .expect_err("malformed")
            .code(),
        CuaErrorCode::DriverManifestInvalid
    );
}

fn real_repo_package() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("resources")
        .join("cua-driver");
    root.join(CUA_DRIVER_MANIFEST_FILE)
        .is_file()
        .then_some(root)
}

#[test]
fn real_packaged_driver_matches_the_pinned_manifest_and_all_file_hashes() {
    let Some(root) = real_repo_package() else {
        eprintln!("skipping: resources/cua-driver/manifest.json not present");
        return;
    };
    let manifest_bytes =
        std::fs::read(root.join(CUA_DRIVER_MANIFEST_FILE)).expect("read real manifest");
    assert_eq!(manifest_bytes.len() as u64, CUA_DRIVER_MANIFEST_BYTES);
    assert_eq!(sha256_hex(&manifest_bytes), CUA_DRIVER_MANIFEST_SHA256);

    let package = DriverPackage::load_verified(&root, DriverPackageTrust::Pinned)
        .expect("real package must verify against the pinned manifest");
    let manifest = package.manifest();
    assert_eq!(manifest.name, "cua-driver");
    assert_eq!(manifest.version, "0.73.7");
    assert_eq!(manifest.platform, "win32-x64");
    assert_eq!(manifest.files.len(), 6);
    let exe = manifest
        .files
        .iter()
        .find(|file| file.relative_path == CUA_DRIVER_EXE_RELATIVE_PATH)
        .expect("cua-driver.exe entry");
    assert_eq!(exe.bytes, 33_989_968);
    assert_eq!(exe.sha256, CUA_DRIVER_EXE_SHA256);
    let uia = manifest
        .files
        .iter()
        .find(|file| file.relative_path == CUA_DRIVER_UIA_RELATIVE_PATH)
        .expect("cua-driver-uia.exe entry");
    assert_eq!(uia.bytes, 22_693_200);
    let host = package.driver_manifest().expect("host manifest");
    assert_eq!(host.size, 33_989_968);
    assert_eq!(host.sha256, CUA_DRIVER_EXE_SHA256);
}
