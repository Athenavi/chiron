//! Update orchestration for the desktop UI.
//!
//! The service owns the check result and turns a user-confirmed update into a
//! verified staging tree plus an [`ApplyPlan`]. It never replaces files in the
//! current installation: applying the plan is the job of the offline
//! `chiron-updater` process (or of `chiron-update-tool apply-plan` in a test
//! directory).
//!
//! Flow:
//! `Idle -> Checking -> Available | UpToDate | Error`; after confirmation
//! `Available -> Preparing -> Ready | Failed`. Deltas are considered only when
//! the caller supplies the currently installed baseline tree and the on-disk
//! files still match it. Any delta download/verification/apply failure falls
//! back to the full payload; a failure there is reported as `Failed`, never as
//! success.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::apply::{APPLY_PLAN_SCHEMA, ApplyFile, ApplyPlan};
use crate::archive::extract_zip_to_staging;
use crate::client::{CheckOutcome, UpdateClient, UpdateInfo};
use crate::delta::{apply_delta, select_delta, tree_sha256};
use crate::error::{UpdateError, UpdateFailure};
use crate::hash::{sha256_file, sha256_hex};
use crate::manifest::{
    AssetRef, DeltaRef, FileEntry, Manifest, STABLE_CHANNEL, VerifiedManifest, validate_asset,
    validate_relative_path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMethodKind {
    Full,
    Delta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdateMethod {
    Full {
        asset: String,
        size: u64,
        sha256: String,
    },
    Delta {
        asset: String,
        size: u64,
        sha256: String,
        base_version: String,
        base_tree_sha256: String,
    },
}

impl UpdateMethod {
    pub fn kind(&self) -> UpdateMethodKind {
        match self {
            Self::Full { .. } => UpdateMethodKind::Full,
            Self::Delta { .. } => UpdateMethodKind::Delta,
        }
    }

    pub fn asset(&self) -> &str {
        match self {
            Self::Full { asset, .. } | Self::Delta { asset, .. } => asset,
        }
    }
}

/// The user-visible result of a check. `Error` is part of the result instead
/// of a thrown error so the UI can keep showing the last known state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckResult {
    UpToDate { current: String, latest: String },
    Available { update: AvailableUpdate },
    Error { error: UpdateFailure },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableUpdate {
    pub current_version: String,
    pub version: String,
    pub channel: String,
    pub published_at: Option<String>,
    pub notes: Option<String>,
    /// File-based update: the app must exit and the offline updater restarts it.
    pub requires_restart: bool,
    pub requires_installer: bool,
    pub full_size: u64,
    pub full_sha256: String,
    pub delta_count: usize,
    pub manifest_payload_sha256: String,
    pub trust_anchor_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepareStage {
    Downloading,
    Staging,
    Planning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareProgress {
    pub version: String,
    pub stage: PrepareStage,
    pub method: Option<UpdateMethodKind>,
    pub asset: Option<String>,
}

/// Serializable orchestration state for the desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking {
        current: String,
    },
    UpToDate {
        current: String,
        latest: String,
    },
    Available {
        update: AvailableUpdate,
    },
    Preparing {
        progress: PrepareProgress,
    },
    Ready {
        update: Box<PreparedUpdate>,
    },
    Error {
        error: UpdateFailure,
    },
    Failed {
        version: Option<String>,
        error: UpdateFailure,
    },
}

/// A verified target tree and the plan that can apply it after the app exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedUpdate {
    pub current_version: String,
    pub version: String,
    pub notes: Option<String>,
    pub requires_restart: bool,
    pub requires_installer: bool,
    pub method: UpdateMethod,
    /// Set when an eligible delta was attempted but could not be used and the
    /// full payload succeeded instead.
    pub delta_fallback: Option<UpdateFailure>,
    pub plan_path: PathBuf,
    pub plan_sha256: String,
    pub install_root: PathBuf,
    pub stage_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub result_path: PathBuf,
    pub staged_files: usize,
    pub staged_bytes: u64,
    pub manifest_payload_sha256: String,
    pub trust_anchor_sha256: String,
}

#[derive(Debug, Clone, Default)]
pub struct PlanOptions {
    /// Relative executable to launch after the updater finishes.
    pub launch_exe: Option<String>,
    pub launch_args: Vec<String>,
    /// PID of the app that must exit before files are replaced.
    pub wait_pid: Option<u32>,
}

pub struct PrepareRequest {
    pub install_root: PathBuf,
    /// The installed version's file list. It is verified against the actual
    /// `install_root` before any delta is considered or any old file is
    /// scheduled for deletion. Without it only the full payload is possible.
    pub base_tree: Option<Vec<FileEntry>>,
    /// Offline asset override for tests/tools. Verified against the signed
    /// manifest before use; no network is used when supplied.
    pub local_full_asset: Option<PathBuf>,
    pub local_delta_asset: Option<PathBuf>,
    pub force_full: bool,
    pub plan: PlanOptions,
    /// Coarse progress notifications for the UI. Byte-level progress is not
    /// reported here.
    pub progress: Option<Box<dyn FnMut(PrepareProgress) + Send>>,
}

impl Default for PrepareRequest {
    fn default() -> Self {
        Self {
            install_root: PathBuf::new(),
            base_tree: None,
            local_full_asset: None,
            local_delta_asset: None,
            force_full: false,
            plan: PlanOptions::default(),
            progress: None,
        }
    }
}

impl fmt::Debug for PrepareRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrepareRequest")
            .field("install_root", &self.install_root)
            .field("base_tree", &self.base_tree)
            .field("local_full_asset", &self.local_full_asset)
            .field("local_delta_asset", &self.local_delta_asset)
            .field("force_full", &self.force_full)
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

/// Stateful update service. One instance per running app is enough; the
/// desktop should single-flight `prepare` calls.
pub struct UpdateService {
    client: UpdateClient,
    staging_root: PathBuf,
    state: UpdateState,
    pending: Option<UpdateInfo>,
}

impl UpdateService {
    pub fn new(client: UpdateClient, staging_root: impl Into<PathBuf>) -> Self {
        Self {
            client,
            staging_root: staging_root.into(),
            state: UpdateState::Idle,
            pending: None,
        }
    }

    pub fn production(
        current_version: &str,
        staging_root: impl Into<PathBuf>,
    ) -> Result<Self, UpdateError> {
        Ok(Self::new(
            UpdateClient::production(current_version)?,
            staging_root,
        ))
    }

    pub fn client(&self) -> &UpdateClient {
        &self.client
    }

    pub fn staging_root(&self) -> &Path {
        &self.staging_root
    }

    pub fn status(&self) -> &UpdateState {
        &self.state
    }

    pub fn available(&self) -> Option<&AvailableUpdate> {
        match &self.state {
            UpdateState::Available { update } => Some(update),
            _ => None,
        }
    }

    pub fn prepared(&self) -> Option<&PreparedUpdate> {
        match &self.state {
            UpdateState::Ready { update } => Some(update.as_ref()),
            _ => None,
        }
    }

    /// Fetches the signed production manifest and checks it against the
    /// client's current version. Network and validation failures become
    /// `CheckResult::Error`; they never panic and never download an asset.
    pub async fn check(&mut self) -> CheckResult {
        self.state = UpdateState::Checking {
            current: self.client.current_version().to_string(),
        };
        let outcome = self.client.check().await;
        self.finish_check(outcome)
    }

    /// Verifies a locally saved manifest envelope with the client's trust
    /// anchors and applies the normal check rules. No network access.
    pub fn check_envelope(&mut self, envelope_bytes: &[u8]) -> CheckResult {
        self.state = UpdateState::Checking {
            current: self.client.current_version().to_string(),
        };
        let outcome = self.client.check_envelope(envelope_bytes);
        self.finish_check(outcome)
    }

    /// Offline check for a manifest that was already verified by the caller.
    /// The CLI uses it only for the explicit `--allow-unsigned-payload` test
    /// mode; production callers must use [`Self::check`] or
    /// [`Self::check_envelope`].
    pub fn check_verified(&mut self, verified: VerifiedManifest) -> CheckResult {
        self.state = UpdateState::Checking {
            current: self.client.current_version().to_string(),
        };
        let outcome = self.client.check_verified(verified);
        self.finish_check(outcome)
    }

    fn finish_check(&mut self, outcome: Result<CheckOutcome, UpdateError>) -> CheckResult {
        match outcome {
            Ok(CheckOutcome::UpToDate { current, latest }) => {
                let current = current.to_string();
                let latest = latest.to_string();
                self.pending = None;
                self.state = UpdateState::UpToDate {
                    current: current.clone(),
                    latest: latest.clone(),
                };
                CheckResult::UpToDate { current, latest }
            }
            Ok(CheckOutcome::Available(info)) => {
                let update = AvailableUpdate::from_info(&info);
                self.pending = Some(*info);
                self.state = UpdateState::Available {
                    update: update.clone(),
                };
                CheckResult::Available { update }
            }
            Err(error) => {
                let failure = UpdateFailure::from(&error);
                self.pending = None;
                self.state = UpdateState::Error {
                    error: failure.clone(),
                };
                CheckResult::Error { error: failure }
            }
        }
    }

    /// Performs the user-confirmed download, verification, staging and plan
    /// generation. The install root is only read; it is never mutated here.
    /// A delta failure records `delta_fallback` and retries with the full
    /// payload. A hard failure leaves the service in `Failed` and returns the
    /// classified error instead of a prepared plan.
    pub async fn prepare(
        &mut self,
        mut request: PrepareRequest,
    ) -> Result<PreparedUpdate, UpdateFailure> {
        match self.prepare_inner(&mut request).await {
            Ok(prepared) => {
                self.state = UpdateState::Ready {
                    update: Box::new(prepared.clone()),
                };
                Ok(prepared)
            }
            Err(error) => {
                let failure = UpdateFailure::from(&error);
                self.state = UpdateState::Failed {
                    version: self.pending.as_ref().map(|info| info.latest.to_string()),
                    error: failure.clone(),
                };
                Err(failure)
            }
        }
    }

    async fn prepare_inner(
        &mut self,
        request: &mut PrepareRequest,
    ) -> Result<PreparedUpdate, UpdateError> {
        let info = self.pending.clone().ok_or_else(|| {
            UpdateError::NotApplicable(
                "no available update has been confirmed by a check".to_owned(),
            )
        })?;
        let manifest = &info.manifest;
        manifest.validate()?;
        let target = manifest.version()?;
        if manifest.channel != STABLE_CHANNEL {
            return Err(UpdateError::UnsupportedChannel(manifest.channel.clone()));
        }
        if target <= info.current {
            return Err(UpdateError::NotApplicable(
                "update is not newer than the current version".to_owned(),
            ));
        }
        if let Some(minimum) = manifest.min_updater_version()?
            && minimum > info.current
        {
            return Err(UpdateError::UpdaterTooOld {
                required: minimum.to_string(),
                current: info.current.to_string(),
            });
        }
        if manifest.requires_installer {
            return Err(UpdateError::NotApplicable(
                "this update requires the installer path; file-level staging is not supported"
                    .to_owned(),
            ));
        }

        let staging_root = self.staging_root.clone();
        fs::create_dir_all(&staging_root)?;
        let staging_root = fs::canonicalize(&staging_root)?;
        let install_root = fs::canonicalize(&request.install_root)?;
        if install_root.starts_with(&staging_root) || staging_root.starts_with(&install_root) {
            return Err(UpdateError::NotApplicable(
                "install root and staging root must not contain each other".to_owned(),
            ));
        }
        let version_dir = staging_root.join(target.to_string());
        let downloads = version_dir.join("downloads");
        let stage_dir = version_dir.join("staging");
        let backup_dir = version_dir.join("backup");
        let plan_path = version_dir.join("plan.json");
        let result_path = version_dir.join("result.json");
        fs::create_dir_all(&downloads)?;
        reset_dir(&stage_dir)?;

        let base_tree = request.base_tree.clone();
        let mut verified_base = false;
        let mut delta_ref: Option<DeltaRef> = None;
        let mut delta_fallback: Option<UpdateFailure> = None;
        if let Some(base) = base_tree.as_deref() {
            match verify_base_tree(&install_root, base) {
                Ok(()) => {
                    verified_base = true;
                    if !request.force_full {
                        match select_delta(manifest, &info.current.to_string(), base) {
                            Ok(Some(found)) => delta_ref = Some(found.clone()),
                            Ok(None) => {}
                            Err(error) => delta_fallback = Some(UpdateFailure::from(&error)),
                        }
                    }
                }
                Err(error) => {
                    if !request.force_full {
                        delta_fallback = Some(UpdateFailure::from(&error));
                    }
                }
            }
        }

        let mut method: Option<UpdateMethod> = None;
        if let Some(delta) = delta_ref.as_ref() {
            let asset = AssetRef {
                asset: delta.asset.clone(),
                size: delta.size,
                sha256: delta.sha256.clone(),
            };
            let kind = Some(UpdateMethodKind::Delta);
            self.emit_progress(
                request,
                &target,
                PrepareStage::Downloading,
                kind,
                Some(&asset.asset),
            );
            let obtained = self
                .obtain_asset(
                    &info,
                    &asset,
                    request.local_delta_asset.as_deref(),
                    &downloads,
                )
                .await;
            match obtained {
                Ok(path) => {
                    self.emit_progress(
                        request,
                        &target,
                        PrepareStage::Staging,
                        kind,
                        Some(&asset.asset),
                    );
                    let staged = (|| -> Result<UpdateMethod, UpdateError> {
                        reset_dir(&stage_dir)?;
                        apply_delta(
                            &install_root,
                            base_tree.as_deref().unwrap_or(&[]),
                            &path,
                            delta,
                            manifest,
                            &stage_dir,
                        )?;
                        verify_staged_tree(&stage_dir, manifest)?;
                        Ok(UpdateMethod::Delta {
                            asset: asset.asset.clone(),
                            size: asset.size,
                            sha256: asset.sha256.clone(),
                            base_version: delta.base_version.clone(),
                            base_tree_sha256: delta.base_tree_sha256.clone(),
                        })
                    })();
                    match staged {
                        Ok(found) => method = Some(found),
                        Err(error) => {
                            delta_fallback = Some(UpdateFailure::from(&error));
                            reset_dir(&stage_dir)?;
                        }
                    }
                }
                Err(error) => {
                    delta_fallback = Some(UpdateFailure::from(&error));
                    reset_dir(&stage_dir)?;
                }
            }
        }

        if method.is_none() {
            let full = manifest.full.clone();
            let kind = Some(UpdateMethodKind::Full);
            self.emit_progress(
                request,
                &target,
                PrepareStage::Downloading,
                kind,
                Some(&full.asset),
            );
            let path = self
                .obtain_asset(
                    &info,
                    &full,
                    request.local_full_asset.as_deref(),
                    &downloads,
                )
                .await?;
            self.emit_progress(
                request,
                &target,
                PrepareStage::Staging,
                kind,
                Some(&full.asset),
            );
            let extracted = (|| -> Result<(), UpdateError> {
                reset_dir(&stage_dir)?;
                extract_zip_to_staging(&path, &stage_dir, &manifest.files)?;
                verify_staged_tree(&stage_dir, manifest)
            })();
            if let Err(error) = extracted {
                let _ = reset_dir(&stage_dir);
                return Err(error);
            }
            method = Some(UpdateMethod::Full {
                asset: full.asset.clone(),
                size: full.size,
                sha256: full.sha256.clone(),
            });
        }
        let method = method
            .ok_or_else(|| UpdateError::Apply("update produced no staged method".to_owned()))?;
        self.emit_progress(
            request,
            &target,
            PrepareStage::Planning,
            Some(method.kind()),
            Some(method.asset()),
        );

        let delete = if verified_base {
            compute_delete(base_tree.as_deref(), &manifest.files)
        } else {
            Vec::new()
        };
        let plan = ApplyPlan {
            schema: APPLY_PLAN_SCHEMA,
            version: target.to_string(),
            install_root: install_root.clone(),
            stage_dir: fs::canonicalize(&stage_dir)?,
            backup_dir: backup_dir.clone(),
            launch_exe: request.plan.launch_exe.clone(),
            launch_args: request.plan.launch_args.clone(),
            wait_pid: request.plan.wait_pid,
            result_path: Some(result_path.clone()),
            files: manifest
                .files
                .iter()
                .map(|file| ApplyFile {
                    path: file.path.clone(),
                    size: file.size,
                    sha256: file.sha256.clone(),
                })
                .collect(),
            delete,
        };
        if let Some(executable) = &plan.launch_exe {
            validate_relative_path(executable)?;
        }
        if plan.wait_pid == Some(0) {
            return Err(UpdateError::Plan("wait_pid must be non-zero".to_owned()));
        }
        let plan_bytes = serde_json::to_vec_pretty(&plan)?;
        let plan_sha256 = sha256_hex(&plan_bytes);
        write_atomic(&plan_path, &plan_bytes)?;

        Ok(PreparedUpdate {
            current_version: info.current.to_string(),
            version: target.to_string(),
            notes: manifest.notes.clone(),
            requires_restart: true,
            requires_installer: false,
            method,
            delta_fallback,
            plan_path,
            plan_sha256,
            install_root,
            stage_dir,
            backup_dir,
            result_path,
            staged_files: manifest.files.len(),
            staged_bytes: manifest.files.iter().map(|file| file.size).sum(),
            manifest_payload_sha256: info.payload_sha256.clone(),
            trust_anchor_sha256: info.trust_anchor_sha256.clone(),
        })
    }

    async fn obtain_asset(
        &self,
        info: &UpdateInfo,
        asset: &AssetRef,
        local: Option<&Path>,
        downloads: &Path,
    ) -> Result<PathBuf, UpdateError> {
        validate_asset(asset, "update")?;
        if let Some(path) = local {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.file_type().is_file() {
                return Err(UpdateError::UnsafePath(format!(
                    "local update asset is not a regular file: {}",
                    path.display()
                )));
            }
            let (size, sha256) = sha256_file(path)?;
            if size != asset.size {
                return Err(UpdateError::SizeMismatch {
                    path: path.to_path_buf(),
                    expected: asset.size,
                    actual: size,
                });
            }
            if !sha256.eq_ignore_ascii_case(&asset.sha256) {
                return Err(UpdateError::DigestMismatch {
                    path: path.to_path_buf(),
                    expected: asset.sha256.clone(),
                    actual: sha256,
                });
            }
            return Ok(path.to_path_buf());
        }
        self.client
            .download_asset(&info.manifest.tag, asset, downloads)
            .await
    }

    fn emit_progress(
        &mut self,
        request: &mut PrepareRequest,
        version: &semver::Version,
        stage: PrepareStage,
        method: Option<UpdateMethodKind>,
        asset: Option<&str>,
    ) {
        let progress = PrepareProgress {
            version: version.to_string(),
            stage,
            method,
            asset: asset.map(str::to_owned),
        };
        self.state = UpdateState::Preparing {
            progress: progress.clone(),
        };
        if let Some(callback) = request.progress.as_mut() {
            callback(progress);
        }
    }
}

impl AvailableUpdate {
    fn from_info(info: &UpdateInfo) -> Self {
        Self {
            current_version: info.current.to_string(),
            version: info.latest.to_string(),
            channel: info.manifest.channel.clone(),
            published_at: info.manifest.published_at.clone(),
            notes: info.manifest.notes.clone(),
            requires_restart: true,
            requires_installer: info.manifest.requires_installer,
            full_size: info.manifest.full.size,
            full_sha256: info.manifest.full.sha256.clone(),
            delta_count: info.manifest.deltas.len(),
            manifest_payload_sha256: info.payload_sha256.clone(),
            trust_anchor_sha256: info.trust_anchor_sha256.clone(),
        }
    }
}

fn verify_base_tree(install_root: &Path, base_tree: &[FileEntry]) -> Result<(), UpdateError> {
    if base_tree.is_empty() {
        return Err(UpdateError::Delta("base tree is empty".to_owned()));
    }
    for entry in base_tree {
        validate_relative_path(&entry.path)?;
        let path = install_root.join(&entry.path);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                UpdateError::Delta(format!("base file is missing: {}", entry.path))
            } else {
                UpdateError::Io(error)
            }
        })?;
        if !metadata.file_type().is_file() {
            return Err(UpdateError::UnsafePath(format!(
                "base entry is not a regular file: {}",
                entry.path
            )));
        }
        let (size, sha256) = sha256_file(&path)?;
        if size != entry.size || !sha256.eq_ignore_ascii_case(&entry.sha256) {
            return Err(UpdateError::Delta(format!(
                "base file does not match the installed baseline: {}",
                entry.path
            )));
        }
    }
    Ok(())
}

fn verify_staged_tree(stage_dir: &Path, manifest: &Manifest) -> Result<(), UpdateError> {
    let staged = crate::generate::collect_files(stage_dir)?;
    if staged.len() != manifest.files.len() || tree_sha256(&staged) != tree_sha256(&manifest.files)
    {
        return Err(UpdateError::Apply(
            "staged files do not match the target manifest".to_owned(),
        ));
    }
    Ok(())
}

fn compute_delete(base: Option<&[FileEntry]>, target: &[FileEntry]) -> Vec<String> {
    let Some(base) = base else {
        return Vec::new();
    };
    let target_paths: HashSet<String> = target
        .iter()
        .map(|file| file.path.to_ascii_lowercase())
        .collect();
    let mut delete: Vec<String> = base
        .iter()
        .filter(|file| !target_paths.contains(&file.path.to_ascii_lowercase()))
        .map(|file| file.path.clone())
        .collect();
    delete.sort();
    delete
}

fn reset_dir(path: &Path) -> Result<(), UpdateError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(UpdateError::UnsafePath(format!(
                    "update work path is not a regular directory: {}",
                    path.display()
                )));
            }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let file_type = entry.file_type()?;
                if file_type.is_dir() && !file_type.is_symlink() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fs::create_dir_all(path)?,
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| UpdateError::UnsafePath(path.display().to_string()))?
        .to_string_lossy();
    let temporary = path.with_file_name(format!(".{file_name}.tmp"));
    fs::write(&temporary, bytes)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&temporary, path)?;
    Ok(())
}
