//! Offline, backup-first application of a prepared update plan.
//!
//! The parent application has already checked the signed manifest and has
//! staged verified target files. This module never downloads anything. It
//! verifies the plan hash passed on the command line, re-hashes every staged
//! file, backs up replaced/deleted files, applies each replacement through a
//! same-directory temp file, and restores the backup if any step fails.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::UpdateError;
use crate::hash::{is_sha256_hex, sha256_file, sha256_hex};
use crate::manifest::{parse_canonical_version, validate_relative_path};

pub const APPLY_PLAN_SCHEMA: u32 = 1;
const PROCESS_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyPlan {
    pub schema: u32,
    pub version: String,
    pub install_root: PathBuf,
    pub stage_dir: PathBuf,
    pub backup_dir: PathBuf,
    #[serde(default)]
    pub launch_exe: Option<String>,
    #[serde(default)]
    pub launch_args: Vec<String>,
    #[serde(default)]
    pub wait_pid: Option<u32>,
    #[serde(default)]
    pub result_path: Option<PathBuf>,
    pub files: Vec<ApplyFile>,
    #[serde(default)]
    pub delete: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResult {
    pub schema: u32,
    pub ok: bool,
    pub version: String,
    pub install_root: String,
    pub applied: usize,
    pub deleted: usize,
    #[serde(default)]
    pub rolled_back: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub backup_dir: String,
    #[serde(default)]
    pub relaunch_error: Option<String>,
}

struct LockGuard {
    path: PathBuf,
}

impl LockGuard {
    fn acquire(plan_path: &Path) -> Result<Self, UpdateError> {
        let path = plan_path.with_extension("lock");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    UpdateError::Apply(format!("another updater already holds {}", path.display()))
                } else {
                    UpdateError::Io(error)
                }
            })?;
        let _ = writeln!(file, "pid={} version=chiron-updater", std::process::id());
        Ok(Self { path })
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn validate_plan(plan: &ApplyPlan) -> Result<(), UpdateError> {
    if plan.schema != APPLY_PLAN_SCHEMA {
        return Err(UpdateError::Plan("unsupported plan schema".to_owned()));
    }
    parse_canonical_version(&plan.version)?;
    if !plan.install_root.is_absolute()
        || !plan.stage_dir.is_absolute()
        || !plan.backup_dir.is_absolute()
    {
        return Err(UpdateError::Plan("paths must be absolute".to_owned()));
    }
    if plan.wait_pid == Some(0) {
        return Err(UpdateError::Plan("wait_pid must be non-zero".to_owned()));
    }
    if plan.files.is_empty() && plan.delete.is_empty() {
        return Err(UpdateError::Plan("plan has no changes".to_owned()));
    }
    let mut seen = std::collections::HashSet::new();
    for file in &plan.files {
        validate_relative_path(&file.path)?;
        if !seen.insert(file.path.to_ascii_lowercase()) {
            return Err(UpdateError::Plan(format!(
                "duplicate file path {}",
                file.path
            )));
        }
        if file.size == 0 || !is_sha256_hex(&file.sha256) {
            return Err(UpdateError::Plan(format!(
                "invalid file entry {}",
                file.path
            )));
        }
    }
    for path in &plan.delete {
        validate_relative_path(path)?;
        if !seen.insert(path.to_ascii_lowercase()) {
            return Err(UpdateError::Plan(format!("duplicate file path {path}")));
        }
    }
    if let Some(exe) = &plan.launch_exe {
        validate_relative_path(exe)?;
    }
    Ok(())
}

fn target_path(root: &Path, relative: &str) -> Result<PathBuf, UpdateError> {
    validate_relative_path(relative)?;
    Ok(root.join(relative))
}

fn copy_and_verify(src: &Path, dst: &Path, size: u64, sha256: &str) -> Result<(), UpdateError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut input = File::open(src)?;
    let mut output = File::create(dst)?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        written += read as u64;
        hasher.update(&buffer[..read]);
        output.write_all(&buffer[..read])?;
    }
    output.sync_all()?;
    let actual = crate::hash::hex_encode(&hasher.finalize());
    if written != size || !actual.eq_ignore_ascii_case(sha256) {
        let _ = fs::remove_file(dst);
        return Err(UpdateError::DigestMismatch {
            path: src.to_path_buf(),
            expected: sha256.to_owned(),
            actual,
        });
    }
    Ok(())
}

fn temp_path_for(target: &Path) -> Result<PathBuf, UpdateError> {
    let name = target
        .file_name()
        .ok_or_else(|| UpdateError::UnsafePath(target.display().to_string()))?
        .to_string_lossy();
    let parent = target
        .parent()
        .ok_or_else(|| UpdateError::UnsafePath(target.display().to_string()))?;
    Ok(parent.join(format!(".{name}.chiron-update.tmp")))
}

fn replace_file(temp: &Path, target: &Path) -> Result<(), UpdateError> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let temp_wide: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
        let target_wide: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let result = unsafe {
            MoveFileExW(
                temp_wide.as_ptr(),
                target_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            return Err(UpdateError::Io(io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp, target)?;
        Ok(())
    }
}

fn install_file(
    install_root: &Path,
    stage_dir: &Path,
    file: &ApplyFile,
) -> Result<(), UpdateError> {
    let target = target_path(install_root, &file.path)?;
    if fs::symlink_metadata(&target)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(UpdateError::UnsafePath(format!(
            "refusing to replace symlink {}",
            target.display()
        )));
    }
    let source = target_path(stage_dir, &file.path)?;
    inode_file_check(&source)?;
    let temp = temp_path_for(&target)?;
    let _ = fs::remove_file(&temp);
    copy_and_verify(&source, &temp, file.size, &file.sha256)?;
    replace_file(&temp, &target).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn inode_file_check(path: &Path) -> Result<(), UpdateError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        UpdateError::Apply(format!("missing staged file {}: {error}", path.display()))
    })?;
    if !metadata.file_type().is_file() {
        return Err(UpdateError::UnsafePath(format!(
            "staged entry is not a regular file: {}",
            path.display()
        )));
    }
    Ok(())
}

fn restore_file(
    backup_root: &Path,
    install_root: &Path,
    relative: &str,
) -> Result<(), UpdateError> {
    let backup = target_path(backup_root, relative)?;
    let target = target_path(install_root, relative)?;
    let metadata = fs::symlink_metadata(&backup)?;
    let temp = temp_path_for(&target)?;
    let _ = fs::remove_file(&temp);
    copy_and_verify(&backup, &temp, metadata.len(), &sha256_file(&backup)?.1)?;
    replace_file(&temp, &target).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn write_result(path: &Path, result: &ApplyResult) -> Result<(), UpdateError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(result)?;
    fs::write(&temp, bytes)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&temp, path)?;
    Ok(())
}

fn rollback(
    install_root: &Path,
    backup_dir: &Path,
    applied: &[(String, bool)],
    deleted: &[String],
) -> Vec<String> {
    let mut errors = Vec::new();
    for (relative, existed) in applied.iter().rev() {
        let target = install_root.join(relative);
        let restore = if *existed {
            restore_file(backup_dir, install_root, relative)
        } else {
            fs::remove_file(&target).map_err(UpdateError::from)
        };
        if let Err(error) = restore {
            errors.push(format!("{relative}: {error}"));
        }
    }
    for relative in deleted.iter().rev() {
        if let Err(error) = restore_file(backup_dir, install_root, relative) {
            errors.push(format!("{relative}: {error}"));
        }
    }
    errors
}

pub fn apply_plan(
    plan_path: &Path,
    expected_plan_sha256: &str,
    install_root_arg: &Path,
) -> Result<ApplyResult, UpdateError> {
    let plan_path = fs::canonicalize(plan_path)?;
    let plan_bytes = fs::read(&plan_path)?;
    let actual_plan_sha256 = sha256_hex(&plan_bytes);
    if !actual_plan_sha256.eq_ignore_ascii_case(expected_plan_sha256) {
        return Err(UpdateError::Plan(
            "plan sha256 does not match the command-line binding".to_owned(),
        ));
    }
    let plan: ApplyPlan = serde_json::from_slice(&plan_bytes)?;
    validate_plan(&plan)?;

    let install_root = fs::canonicalize(install_root_arg)?;
    let planned_root = fs::canonicalize(&plan.install_root)?;
    if install_root != planned_root {
        return Err(UpdateError::Plan(
            "install root argument differs from the plan".to_owned(),
        ));
    }
    let stage_dir = fs::canonicalize(&plan.stage_dir)?;
    fs::create_dir_all(&plan.backup_dir)?;
    let backup_dir = fs::canonicalize(&plan.backup_dir)?;
    let result_path = plan
        .result_path
        .clone()
        .unwrap_or_else(|| plan_path.with_file_name("result.json"));

    let _lock = LockGuard::acquire(&plan_path)?;
    if let Some(pid) = plan.wait_pid {
        wait_for_pid(pid)?;
    }

    // Hash every staged file before touching the install tree.
    for file in &plan.files {
        let source = target_path(&stage_dir, &file.path)?;
        inode_file_check(&source)?;
        let (size, sha256) = sha256_file(&source)?;
        if size != file.size || !sha256.eq_ignore_ascii_case(&file.sha256) {
            let result = ApplyResult {
                schema: APPLY_PLAN_SCHEMA,
                ok: false,
                version: plan.version.clone(),
                install_root: install_root.display().to_string(),
                applied: 0,
                deleted: 0,
                rolled_back: false,
                error: Some(format!("staged file failed verification: {}", file.path)),
                backup_dir: backup_dir.display().to_string(),
                relaunch_error: None,
            };
            let _ = write_result(&result_path, &result);
            return Err(UpdateError::Apply(result.error.unwrap_or_default()));
        }
    }

    // Back up everything that can be replaced or deleted, before any mutation.
    let mut existed = std::collections::HashMap::new();
    for file in &plan.files {
        let target = target_path(&install_root, &file.path)?;
        let present = fs::symlink_metadata(&target).is_ok();
        if present && !fs::symlink_metadata(&target)?.file_type().is_file() {
            return Err(UpdateError::Apply(format!(
                "target is not a regular file: {}",
                target.display()
            )));
        }
        existed.insert(file.path.clone(), present);
    }
    for relative in &plan.delete {
        let target = target_path(&install_root, relative)?;
        let present = fs::symlink_metadata(&target).is_ok();
        if present && !fs::symlink_metadata(&target)?.file_type().is_file() {
            return Err(UpdateError::Apply(format!(
                "delete target is not a regular file: {}",
                target.display()
            )));
        }
        existed.insert(relative.clone(), present);
    }
    for (relative, present) in &existed {
        if *present {
            let source = target_path(&install_root, relative)?;
            let destination = target_path(&backup_dir, relative)?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&source, &destination)?;
        }
    }

    let mut applied: Vec<(String, bool)> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut failure: Option<UpdateError> = None;

    for file in &plan.files {
        match install_file(&install_root, &stage_dir, file) {
            Ok(()) => applied.push((
                file.path.clone(),
                *existed.get(&file.path).unwrap_or(&false),
            )),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if failure.is_none() {
        for relative in &plan.delete {
            let target = target_path(&install_root, relative)?;
            match fs::remove_file(&target) {
                Ok(()) => deleted.push(relative.clone()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    failure = Some(UpdateError::Io(error));
                    break;
                }
            }
        }
    }

    if let Some(error) = failure {
        let rollback_errors = rollback(&install_root, &backup_dir, &applied, &deleted);
        let rolled_back = rollback_errors.is_empty();
        let message = if rolled_back {
            format!("{error}; rolled back")
        } else {
            format!(
                "{error}; rollback incomplete: {}",
                rollback_errors.join("; ")
            )
        };
        let result = ApplyResult {
            schema: APPLY_PLAN_SCHEMA,
            ok: false,
            version: plan.version.clone(),
            install_root: install_root.display().to_string(),
            applied: applied.len(),
            deleted: deleted.len(),
            rolled_back,
            error: Some(message.clone()),
            backup_dir: backup_dir.display().to_string(),
            relaunch_error: None,
        };
        let _ = write_result(&result_path, &result);
        return Err(UpdateError::Apply(message));
    }

    let mut result = ApplyResult {
        schema: APPLY_PLAN_SCHEMA,
        ok: true,
        version: plan.version.clone(),
        install_root: install_root.display().to_string(),
        applied: applied.len(),
        deleted: deleted.len(),
        rolled_back: false,
        error: None,
        backup_dir: backup_dir.display().to_string(),
        relaunch_error: None,
    };
    write_result(&result_path, &result)?;

    if let Some(exe) = &plan.launch_exe {
        validate_relative_path(exe)?;
        let launch = install_root.join(exe);
        match std::process::Command::new(&launch)
            .args(&plan.launch_args)
            .current_dir(&install_root)
            .spawn()
        {
            Ok(_) => {}
            Err(error) => {
                result.relaunch_error = Some(error.to_string());
                let _ = write_result(&result_path, &result);
            }
        }
    }
    Ok(result)
}

#[cfg(windows)]
fn wait_for_pid(pid: u32) -> Result<(), UpdateError> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, WAIT_FAILED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let timeout_ms = u32::try_from(PROCESS_WAIT_TIMEOUT.as_millis()).unwrap_or(u32::MAX);
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = unsafe { GetLastError() };
        if error == ERROR_INVALID_PARAMETER {
            return Ok(());
        }
        return Err(UpdateError::Apply(format!(
            "cannot wait for process {pid}: Windows error {error}"
        )));
    }
    let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
    unsafe { CloseHandle(handle) };
    match wait {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(UpdateError::Apply(format!(
            "process {pid} did not exit within {} seconds",
            PROCESS_WAIT_TIMEOUT.as_secs()
        ))),
        WAIT_FAILED => Err(UpdateError::Apply(format!(
            "WaitForSingleObject failed: {}",
            io::Error::last_os_error()
        ))),
        _ => Err(UpdateError::Apply(format!(
            "unexpected wait result {wait} for process {pid}"
        ))),
    }
}

#[cfg(not(windows))]
fn wait_for_pid(_pid: u32) -> Result<(), UpdateError> {
    // The supported production target is Windows. Tests on other hosts do not
    // depend on process signaling; keep the plan field explicit.
    Err(UpdateError::Apply(
        "wait_pid is only implemented on Windows".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    fn plan_for(
        root: &Path,
        stage: &Path,
        backup: &Path,
        files: Vec<(&str, &[u8])>,
        delete: Vec<&str>,
    ) -> (PathBuf, String) {
        let plan = ApplyPlan {
            schema: APPLY_PLAN_SCHEMA,
            version: "2.270101.2".to_owned(),
            install_root: root.to_path_buf(),
            stage_dir: stage.to_path_buf(),
            backup_dir: backup.to_path_buf(),
            launch_exe: None,
            launch_args: vec![],
            wait_pid: None,
            result_path: None,
            files: files
                .iter()
                .map(|(path, bytes)| ApplyFile {
                    path: (*path).to_owned(),
                    size: bytes.len() as u64,
                    sha256: sha(bytes),
                })
                .collect(),
            delete: delete.into_iter().map(str::to_owned).collect(),
        };
        let plan_path = root.join("plan.json");
        let bytes = serde_json::to_vec_pretty(&plan).unwrap();
        fs::write(&plan_path, &bytes).unwrap();
        (plan_path, sha(&bytes))
    }

    #[test]
    fn applies_replacements_and_deletes_with_backup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        let stage = dir.path().join("stage");
        let backup = dir.path().join("backup");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(root.join("app.exe"), b"old-app").unwrap();
        fs::write(root.join("old.txt"), b"old-only").unwrap();
        fs::write(root.join("keep-user.txt"), b"user-file").unwrap();
        fs::write(stage.join("app.exe"), b"new-app").unwrap();
        fs::write(stage.join("new.txt"), b"new-file").unwrap();
        let (plan_path, plan_sha) = plan_for(
            &root,
            &stage,
            &backup,
            vec![("app.exe", b"new-app"), ("new.txt", b"new-file")],
            vec!["old.txt"],
        );
        let result = apply_plan(&plan_path, &plan_sha, &root).expect("apply");
        assert!(result.ok);
        assert_eq!(result.applied, 2);
        assert_eq!(result.deleted, 1);
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"new-app");
        assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"new-file");
        assert!(!root.join("old.txt").exists());
        assert_eq!(fs::read(root.join("keep-user.txt")).unwrap(), b"user-file");
        assert_eq!(fs::read(backup.join("app.exe")).unwrap(), b"old-app");
        assert_eq!(fs::read(backup.join("old.txt")).unwrap(), b"old-only");
        assert!(!backup.join("new.txt").exists());
        let saved: ApplyResult =
            serde_json::from_slice(&fs::read(root.join("result.json")).unwrap()).unwrap();
        assert!(saved.ok);
    }

    #[test]
    fn rejects_a_plan_whose_hash_was_not_bound() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        let stage = dir.path().join("stage");
        let backup = dir.path().join("backup");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(root.join("app.exe"), b"old").unwrap();
        fs::write(stage.join("app.exe"), b"new").unwrap();
        let (plan_path, _plan_sha) =
            plan_for(&root, &stage, &backup, vec![("app.exe", b"new")], vec![]);
        let error = apply_plan(&plan_path, &"0".repeat(64), &root).expect_err("must reject");
        assert!(matches!(error, UpdateError::Plan(_)));
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old");
    }

    #[test]
    fn repairs_a_partial_apply_from_backup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        let stage = dir.path().join("stage");
        let backup = dir.path().join("backup");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(root.join("app.exe"), b"old-app").unwrap();
        // A regular file where the second staged file needs a directory makes
        // the second replacement fail after the first one has succeeded.
        fs::write(root.join("blocker"), b"not-a-directory").unwrap();
        fs::write(stage.join("app.exe"), b"new-app").unwrap();
        fs::create_dir_all(stage.join("blocker")).unwrap();
        fs::write(stage.join("blocker").join("nested.txt"), b"nested").unwrap();
        let (plan_path, plan_sha) = plan_for(
            &root,
            &stage,
            &backup,
            vec![("app.exe", b"new-app"), ("blocker/nested.txt", b"nested")],
            vec![],
        );
        let error = apply_plan(&plan_path, &plan_sha, &root).expect_err("second file fails");
        assert!(matches!(error, UpdateError::Apply(_)));
        assert_eq!(fs::read(root.join("app.exe")).unwrap(), b"old-app");
        assert_eq!(fs::read(root.join("blocker")).unwrap(), b"not-a-directory");
        assert!(!root.join("blocker/nested.txt").exists());
        let result: ApplyResult =
            serde_json::from_slice(&fs::read(root.join("result.json")).unwrap()).unwrap();
        assert!(!result.ok);
        assert!(result.rolled_back);
    }
}
