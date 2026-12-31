//! 应用内更新的桌面宿主：把真实的 `chiron-update` 服务接到 Settings 页。
//!
//! 检查走 [`UpdateService::check`]（固定 GitHub Release 源 + 编译期固定证书验签），
//! 用户确认后的 [`UpdateService::prepare`] 才下载资产、校验大小/SHA-256、解包到
//! staging 并生成 apply plan，最后 [`UpdateHost::install_now`] 校验 plan 未被篡改、
//! 离线更新器存在后启动 `chiron-updater`。更新器负责等待本进程退出、备份、替换、
//! 失败回滚以及重新启动；这里从不假装已经完成替换。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use chiron_ui::pages::settings::{
    SettingsFuture, UpdateAvailable, UpdateCheckResult, UpdateFailureInfo, UpdateFailureKind,
    UpdateInstallStarted, UpdateLastResult, UpdateMethodKind as UiMethodKind,
    UpdatePrepareStage as UiPrepareStage, UpdatePrepared, UpdateProgress, UpdateSettingsSource,
};
use chiron_update::apply::ApplyResult;
use chiron_update::hash::sha256_file;
use chiron_update::service::{
    PlanOptions, PrepareProgress, PrepareRequest, PrepareStage, PreparedUpdate, UpdateMethodKind,
    UpdateService,
};
use chiron_update::{CheckResult, UpdateErrorKind, UpdateFailure};

#[cfg(windows)]
const UPDATER_BINARY: &str = "chiron-updater.exe";
#[cfg(not(windows))]
const UPDATER_BINARY: &str = "chiron-updater";

#[cfg(windows)]
const DESKTOP_BINARY: &str = "chiron-desktop.exe";
#[cfg(not(windows))]
const DESKTOP_BINARY: &str = "chiron-desktop";

/// 读取锁并在中毒时继续使用内部值；更新状态都是可重建的普通数据。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 传给离线更新器的进程调用描述（同时供测试断言与日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdaterInvocation {
    pub updater: PathBuf,
    pub args: Vec<String>,
}

impl UpdaterInvocation {
    fn for_prepared(
        updater: &Path,
        prepared: &PreparedUpdate,
        plan_path: &Path,
        install_root: &Path,
    ) -> Self {
        Self {
            updater: updater.to_path_buf(),
            args: vec![
                "--plan".to_owned(),
                plan_path.display().to_string(),
                "--plan-sha256".to_owned(),
                prepared.plan_sha256.clone(),
                "--install-root".to_owned(),
                install_root.display().to_string(),
            ],
        }
    }
}

/// 启动离线更新器的注入点；生产实现用真实子进程，测试用记录替身。
pub(crate) trait UpdaterLauncher: Send + Sync {
    fn launch(&self, invocation: &UpdaterInvocation) -> Result<(), String>;
}

/// 真实进程启动：更新器在后台运行并等待本进程退出，所以这里不等待也不捕获输出。
struct ProcessLauncher;

impl UpdaterLauncher for ProcessLauncher {
    fn launch(&self, invocation: &UpdaterInvocation) -> Result<(), String> {
        let mut command = Command::new(&invocation.updater);
        command
            .args(&invocation.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            // CREATE_NO_WINDOW：更新器没有控制台；不影响其子进程 chiron-desktop 的窗口。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn().map_err(|error| {
            format!("failed to start {}: {error}", invocation.updater.display())
        })?;
        // 不调用 wait()：更新器会等待本进程退出，阻塞在这里会死锁。丢弃句柄不会结束子进程。
        drop(child);
        Ok(())
    }
}

struct InFlight {
    id: u64,
    abort: tokio::task::AbortHandle,
}

struct Inner {
    service: tokio::sync::Mutex<UpdateService>,
    current_version: String,
    install_root: PathBuf,
    staging_root: PathBuf,
    updater_path: PathBuf,
    launcher: Arc<dyn UpdaterLauncher>,
    progress: Mutex<Option<UpdateProgress>>,
    prepared: Mutex<Option<PreparedUpdate>>,
    startup: Mutex<Option<Result<UpdateCheckResult, UpdateFailureInfo>>>,
    startup_started: AtomicBool,
    operation: Mutex<Option<InFlight>>,
    next_operation: AtomicU64,
}

/// 桌面端真实的更新宿主；可克隆（内部共享同一服务与任务）。
#[derive(Clone)]
pub(crate) struct UpdateHost {
    inner: Arc<Inner>,
}

impl UpdateHost {
    /// 生产宿主：从当前 exe 推导安装根，staging 位于 `%LOCALAPPDATA%\Chiron\updates`。
    pub(crate) fn production() -> Result<Self, String> {
        let install_root = std::env::current_exe()
            .map_err(|error| format!("failed to resolve the running executable: {error}"))?
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "the running executable has no install directory".to_owned())?;
        let staging_root = default_staging_root()?;
        let service = UpdateService::production(env!("CARGO_PKG_VERSION"), &staging_root)
            .map_err(|error| format!("failed to initialize the update service: {error}"))?;
        Ok(Self::with_service(
            service,
            install_root,
            staging_root,
            Arc::new(ProcessLauncher),
        ))
    }

    fn with_service(
        service: UpdateService,
        install_root: PathBuf,
        staging_root: PathBuf,
        launcher: Arc<dyn UpdaterLauncher>,
    ) -> Self {
        let current_version = service.client().current_version().to_string();
        let install_root = std::fs::canonicalize(&install_root).unwrap_or(install_root);
        let updater_path = install_root.join(UPDATER_BINARY);
        Self {
            inner: Arc::new(Inner {
                service: tokio::sync::Mutex::new(service),
                current_version,
                install_root,
                staging_root,
                updater_path,
                launcher,
                progress: Mutex::new(None),
                prepared: Mutex::new(None),
                startup: Mutex::new(None),
                startup_started: AtomicBool::new(false),
                operation: Mutex::new(None),
                next_operation: AtomicU64::new(1),
            }),
        }
    }

    fn next_id(&self) -> u64 {
        self.inner.next_operation.fetch_add(1, Ordering::Relaxed)
    }

    fn register(&self, id: u64, task: &tokio::task::JoinHandle<()>) {
        *lock(&self.inner.operation) = Some(InFlight {
            id,
            abort: task.abort_handle(),
        });
    }

    fn finish(&self, id: u64) {
        let mut operation = lock(&self.inner.operation);
        if operation.as_ref().is_some_and(|current| current.id == id) {
            operation.take();
        }
    }

    fn cancel_current(&self) {
        if let Some(operation) = lock(&self.inner.operation).take() {
            operation.abort.abort();
        }
    }

    /// 启动时静默检查：立即返回，不阻塞 UI；结果由 [`Self::startup_result`] 一次性取走。
    ///
    /// 需要在 Tokio runtime 上下文内调用（桌面在 `UiRuntime::run` 内、UI 启动前调用）。
    /// 失败只记录为结果，不弹窗、不阻止应用启动。
    pub(crate) fn spawn_startup_check(&self) -> bool {
        // 每个进程最多排队一次启动检查；手动检查可以中止它并自行重查。
        if self.inner.startup_started.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.cancel_current();
        let host = self.clone();
        let id = self.next_id();
        let task = tokio::spawn(async move {
            let result = {
                let mut service = host.inner.service.lock().await;
                map_check_result(service.check().await)
            };
            *lock(&host.inner.startup) = Some(result);
            host.finish(id);
        });
        self.register(id, &task);
        true
    }

    async fn run_check(&self) -> Result<UpdateCheckResult, UpdateFailureInfo> {
        self.cancel_current();
        let host = self.clone();
        let id = self.next_id();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let result = {
                let mut service = host.inner.service.lock().await;
                *lock(&host.inner.prepared) = None;
                *lock(&host.inner.progress) = None;
                map_check_result(service.check().await)
            };
            let _ = sender.send(result);
        });
        self.register(id, &task);
        let result = receiver.await.unwrap_or_else(|_| {
            Err(UpdateFailureInfo::new(
                UpdateFailureKind::Other,
                "the update check was cancelled before it completed",
            ))
        });
        self.finish(id);
        result
    }

    async fn run_prepare(&self) -> Result<UpdatePrepared, UpdateFailureInfo> {
        self.cancel_current();
        let host = self.clone();
        let id = self.next_id();
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let result = {
                let mut service = host.inner.service.lock().await;
                *lock(&host.inner.prepared) = None;
                *lock(&host.inner.progress) = None;
                let progress_host = host.clone();
                let request = PrepareRequest {
                    install_root: host.inner.install_root.clone(),
                    // 当前安装没有可信的旧版本文件清单，因此只走完整 payload；
                    // 任何带 delta 的清单仍由服务在无基线时回退到完整更新。
                    base_tree: None,
                    local_full_asset: None,
                    local_delta_asset: None,
                    force_full: true,
                    plan: PlanOptions {
                        launch_exe: Some(DESKTOP_BINARY.to_owned()),
                        launch_args: Vec::new(),
                        wait_pid: Some(std::process::id()),
                    },
                    progress: Some(Box::new(move |progress: PrepareProgress| {
                        *lock(&progress_host.inner.progress) = Some(map_progress(progress));
                    })),
                };
                match service.prepare(request).await {
                    Ok(prepared) => {
                        *lock(&host.inner.prepared) = Some(prepared.clone());
                        Ok(map_prepared(prepared))
                    }
                    Err(failure) => Err(map_failure(failure)),
                }
            };
            let _ = sender.send(result);
        });
        self.register(id, &task);
        let result = receiver.await.unwrap_or_else(|_| {
            Err(UpdateFailureInfo::new(
                UpdateFailureKind::Other,
                "the update preparation was cancelled before it completed",
            ))
        });
        self.finish(id);
        result
    }

    /// 校验已准备好的 plan 并启动离线更新器；不等待更新器完成（它要等本进程退出）。
    fn install_now(&self) -> Result<UpdateInstallStarted, UpdateFailureInfo> {
        let apply_error =
            |message: String| UpdateFailureInfo::new(UpdateFailureKind::Apply, message);
        let Some(prepared) = lock(&self.inner.prepared).clone() else {
            return Err(UpdateFailureInfo::new(
                UpdateFailureKind::Other,
                "no prepared update is ready to install",
            ));
        };
        if prepared.requires_installer {
            return Err(UpdateFailureInfo::new(
                UpdateFailureKind::Unsupported,
                "this update requires the installer path, which the in-app updater doesn't support",
            ));
        }
        if !prepared.requires_restart {
            return Err(apply_error(
                "the prepared update does not require a restart; refusing to start the updater"
                    .to_owned(),
            ));
        }
        let install_root = std::fs::canonicalize(&self.inner.install_root)
            .map_err(|error| apply_error(format!("failed to resolve the install root: {error}")))?;
        if prepared.install_root != install_root {
            return Err(apply_error(
                "the prepared install plan targets a different install root".to_owned(),
            ));
        }
        let staging_root = std::fs::canonicalize(&self.inner.staging_root).map_err(|error| {
            apply_error(format!(
                "failed to resolve the update staging root: {error}"
            ))
        })?;
        let plan_path = std::fs::canonicalize(&prepared.plan_path).map_err(|error| {
            apply_error(format!("the prepared install plan is missing: {error}"))
        })?;
        if !plan_path.starts_with(&staging_root) {
            return Err(apply_error(
                "the prepared install plan is outside the update staging root".to_owned(),
            ));
        }
        // 更新器还会用命令行传入的 hash 校验一次 plan；这里先挡住“准备后被替换”的情况。
        let (_, plan_sha256) = sha256_file(&plan_path)
            .map_err(|error| apply_error(format!("failed to hash the install plan: {error}")))?;
        if !plan_sha256.eq_ignore_ascii_case(&prepared.plan_sha256) {
            return Err(apply_error(
                "the install plan changed after it was verified".to_owned(),
            ));
        }
        if !self.inner.updater_path.is_file() {
            return Err(apply_error(format!(
                "the offline updater is missing at {}; reinstall Chiron with the release installer",
                self.inner.updater_path.display()
            )));
        }
        // 从 staging 的副本执行更新器：安装目录里的 chiron-updater.exe 也要被新版本替换，
        // 直接运行它会锁住目标文件。副本使用当前已安装的更新器，替换完成后下次升级会
        // 使用新安装的版本（与设计中的“首版从 staging 副本运行”一致）。
        let version_dir = plan_path
            .parent()
            .ok_or_else(|| apply_error("the install plan has no parent directory".to_owned()))?;
        if !version_dir.starts_with(&staging_root) {
            return Err(apply_error(
                "the install plan directory is outside the update staging root".to_owned(),
            ));
        }
        let run_updater = version_dir.join(updater_run_file_name());
        if run_updater.exists() {
            std::fs::remove_file(&run_updater).map_err(|error| {
                apply_error(format!(
                    "failed to remove the previous updater run copy {}: {error}",
                    run_updater.display()
                ))
            })?;
        }
        std::fs::copy(&self.inner.updater_path, &run_updater).map_err(|error| {
            apply_error(format!(
                "failed to stage an executable copy of the offline updater: {error}"
            ))
        })?;
        let invocation =
            UpdaterInvocation::for_prepared(&run_updater, &prepared, &plan_path, &install_root);
        self.inner
            .launcher
            .launch(&invocation)
            .map_err(apply_error)?;
        Ok(UpdateInstallStarted {
            version: prepared.version,
        })
    }

    fn read_last_result(&self) -> Option<UpdateLastResult> {
        latest_apply_result(&self.inner.staging_root)
    }
}

impl UpdateSettingsSource for UpdateHost {
    fn current_version(&self) -> String {
        self.inner.current_version.clone()
    }

    fn check<'a>(&'a self) -> SettingsFuture<'a, Result<UpdateCheckResult, UpdateFailureInfo>> {
        let host = self.clone();
        Box::pin(async move { host.run_check().await })
    }

    fn prepare<'a>(&'a self) -> SettingsFuture<'a, Result<UpdatePrepared, UpdateFailureInfo>> {
        let host = self.clone();
        Box::pin(async move { host.run_prepare().await })
    }

    fn progress(&self) -> Option<UpdateProgress> {
        lock(&self.inner.progress).clone()
    }

    fn install<'a>(
        &'a self,
    ) -> SettingsFuture<'a, Result<UpdateInstallStarted, UpdateFailureInfo>> {
        let host = self.clone();
        Box::pin(async move { host.install_now() })
    }

    fn cancel(&self) {
        self.cancel_current();
    }

    fn last_result(&self) -> Option<UpdateLastResult> {
        self.read_last_result()
    }

    fn startup_result(&self) -> Option<Result<UpdateCheckResult, UpdateFailureInfo>> {
        lock(&self.inner.startup).take()
    }
}

/// 安装默认桌面更新源；失败只记录日志并返回 `None`，不阻止应用启动。
pub(crate) fn install_desktop_update_source() -> Option<UpdateHost> {
    let host = match UpdateHost::production() {
        Ok(host) => host,
        Err(error) => {
            tracing::warn!(
                %error,
                "in-app updates are unavailable; Settings will show the update service as unsupported"
            );
            return None;
        }
    };
    match chiron_ui::pages::settings::install_update_source(Arc::new(host.clone())) {
        Ok(()) => Some(host),
        Err(error) => {
            tracing::warn!(%error, "failed to install the update source for Settings");
            None
        }
    }
}

fn default_staging_root() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join("AppData").join("Local"))
        })
        .ok_or_else(|| "cannot resolve LOCALAPPDATA for the update staging root".to_owned())?;
    Ok(base.join("Chiron").join("updates"))
}

/// 运行期更新器副本的文件名；带 PID，避免与旧副本重名占用。
fn updater_run_file_name() -> String {
    #[cfg(windows)]
    {
        format!("chiron-updater-run-{}.exe", std::process::id())
    }
    #[cfg(not(windows))]
    {
        format!("chiron-updater-run-{}", std::process::id())
    }
}

fn map_check_result(result: CheckResult) -> Result<UpdateCheckResult, UpdateFailureInfo> {
    match result {
        CheckResult::UpToDate { latest, .. } => Ok(UpdateCheckResult::UpToDate { latest }),
        CheckResult::Available { update } => Ok(UpdateCheckResult::Available(UpdateAvailable {
            current_version: update.current_version,
            version: update.version,
            channel: update.channel,
            notes: update.notes,
            requires_restart: update.requires_restart,
            requires_installer: update.requires_installer,
            full_size: update.full_size,
            delta_count: update.delta_count,
        })),
        CheckResult::Error { error } => Err(map_failure(error)),
    }
}

fn map_failure(failure: UpdateFailure) -> UpdateFailureInfo {
    let kind = match failure.kind {
        UpdateErrorKind::Network => UpdateFailureKind::Network,
        UpdateErrorKind::Trust => UpdateFailureKind::Trust,
        UpdateErrorKind::Manifest => UpdateFailureKind::Manifest,
        UpdateErrorKind::Signature => UpdateFailureKind::Signature,
        UpdateErrorKind::Unsupported => UpdateFailureKind::Unsupported,
        UpdateErrorKind::Integrity => UpdateFailureKind::Integrity,
        UpdateErrorKind::Delta => UpdateFailureKind::Delta,
        UpdateErrorKind::Apply => UpdateFailureKind::Apply,
        UpdateErrorKind::Io => UpdateFailureKind::Io,
        UpdateErrorKind::Other => UpdateFailureKind::Other,
    };
    UpdateFailureInfo::new(kind, failure.message)
}

fn map_progress(progress: PrepareProgress) -> UpdateProgress {
    UpdateProgress {
        version: progress.version,
        stage: match progress.stage {
            PrepareStage::Downloading => UiPrepareStage::Downloading,
            PrepareStage::Staging => UiPrepareStage::Staging,
            PrepareStage::Planning => UiPrepareStage::Planning,
        },
        method: progress.method.map(|method| match method {
            UpdateMethodKind::Full => UiMethodKind::Full,
            UpdateMethodKind::Delta => UiMethodKind::Delta,
        }),
        asset: progress.asset,
    }
}

fn map_prepared(prepared: PreparedUpdate) -> UpdatePrepared {
    UpdatePrepared {
        current_version: prepared.current_version,
        version: prepared.version,
        notes: prepared.notes,
        requires_restart: prepared.requires_restart,
        requires_installer: prepared.requires_installer,
        method: match prepared.method.kind() {
            UpdateMethodKind::Full => UiMethodKind::Full,
            UpdateMethodKind::Delta => UiMethodKind::Delta,
        },
        method_asset: prepared.method.asset().to_owned(),
        delta_fallback: prepared.delta_fallback.map(map_failure),
        plan_path: prepared.plan_path.display().to_string(),
        plan_sha256: prepared.plan_sha256,
        staged_files: prepared.staged_files,
        staged_bytes: prepared.staged_bytes,
    }
}

fn latest_apply_result(staging_root: &Path) -> Option<UpdateLastResult> {
    let entries = std::fs::read_dir(staging_root).ok()?;
    let mut newest: Option<(SystemTime, UpdateLastResult)> = None;
    for entry in entries.flatten() {
        let result_path = entry.path().join("result.json");
        let Ok(metadata) = std::fs::metadata(&result_path) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&result_path) else {
            continue;
        };
        let Ok(result) = serde_json::from_slice::<ApplyResult>(&bytes) else {
            continue;
        };
        if newest
            .as_ref()
            .is_none_or(|(previous, _)| modified > *previous)
        {
            newest = Some((
                modified,
                UpdateLastResult {
                    version: result.version,
                    ok: result.ok,
                    rolled_back: result.rolled_back,
                    applied: result.applied,
                    deleted: result.deleted,
                    error: result.error,
                    relaunch_error: result.relaunch_error,
                },
            ));
        }
    }
    newest.map(|(_, result)| result)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read as _, Write as _};
    use std::net::{Shutdown, TcpListener};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, OnceLock};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use chiron_update::apply::{APPLY_PLAN_SCHEMA, ApplyPlan, ApplyResult};
    use chiron_update::generate::{AssetInput, ManifestInput, build_manifest};
    use chiron_update::manifest::{ENVELOPE_FORMAT, Manifest};
    use chiron_update::trust::{MANIFEST_SIGNATURE_DOMAIN, TrustAnchor};
    use chiron_update::{ReleaseSource, UpdateClient, UpdateService};
    use rsa::RsaPrivateKey;
    use rsa::pkcs1v15::SigningKey;
    use rsa::signature::{SignatureEncoding as _, Signer as _};
    use sha2::Sha256;

    use chiron_ui::pages::settings::{
        UpdateCheckResult, UpdateMethodKind as UiMethodKind, UpdatePrepareStage as UiPrepareStage,
        UpdatePrepared, UpdateSettingsSource,
    };

    use super::{
        DESKTOP_BINARY, ProcessLauncher, UPDATER_BINARY, UpdateHost, UpdaterInvocation,
        UpdaterLauncher, latest_apply_result, lock, updater_run_file_name,
    };

    struct RecordingLauncher {
        invocations: Mutex<Vec<UpdaterInvocation>>,
    }

    impl RecordingLauncher {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                invocations: Mutex::new(Vec::new()),
            })
        }
    }

    impl UpdaterLauncher for RecordingLauncher {
        fn launch(&self, invocation: &UpdaterInvocation) -> Result<(), String> {
            lock(&self.invocations).push(invocation.clone());
            Ok(())
        }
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

    /// 与 chiron-update 测试相同的 stored zip，足以经过真实的 archive 校验路径。
    fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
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

    fn test_key() -> &'static RsaPrivateKey {
        static KEY: OnceLock<RsaPrivateKey> = OnceLock::new();
        KEY.get_or_init(|| RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("RSA test key"))
    }

    fn signed_envelope(key: &RsaPrivateKey, manifest: &Manifest) -> Vec<u8> {
        let payload = chiron_update::generate::manifest_payload_bytes(manifest).expect("payload");
        let signing = SigningKey::<Sha256>::new(key.clone());
        let mut signed = MANIFEST_SIGNATURE_DOMAIN.to_vec();
        signed.extend_from_slice(&payload);
        let signature = signing.sign(&signed).to_bytes();
        serde_json::to_vec(&serde_json::json!({
            "format": ENVELOPE_FORMAT,
            "payload": STANDARD.encode(payload),
            "signature": STANDARD.encode(signature),
        }))
        .expect("envelope")
    }

    fn spawn_server(routes: HashMap<String, Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let routes = Arc::new(routes);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let routes = Arc::clone(&routes);
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 8192];
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = match routes.get(path) {
                        Some(body) => ("200 OK", body.clone()),
                        None => ("404 Not Found", b"missing".to_vec()),
                    };
                    let mut response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(&body);
                    let _ = stream.write_all(&response);
                    let _ = stream.shutdown(Shutdown::Both);
                });
            }
        });
        format!("http://{address}")
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        install_root: PathBuf,
        staging_root: PathBuf,
        updater_path: PathBuf,
        launcher: Arc<RecordingLauncher>,
        host: UpdateHost,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let install_root = dir.path().join("install");
        let staging_root = dir.path().join("updates");
        let source_tree = dir.path().join("target-tree");
        fs::create_dir_all(&install_root).expect("install root");
        fs::create_dir_all(source_tree.join("resources")).expect("target tree");
        fs::write(
            source_tree.join("chiron-desktop.exe"),
            b"new-desktop-binary",
        )
        .expect("target exe");
        fs::write(
            source_tree.join("resources").join("readme.txt"),
            b"new readme",
        )
        .expect("target resource");
        let zip = stored_zip(&[
            ("chiron-desktop.exe", b"new-desktop-binary"),
            ("resources/readme.txt", b"new readme"),
        ]);
        let zip_path = dir.path().join("payload.zip");
        fs::write(&zip_path, &zip).expect("payload zip");
        let manifest = build_manifest(ManifestInput {
            version: "2.270101.2".to_owned(),
            stage_dir: source_tree,
            full: AssetInput {
                asset: "chiron-desktop-2.270101.2-win-x64-payload.zip".to_owned(),
                path: zip_path,
            },
            installer: None,
            deltas: Vec::new(),
            min_updater_version: None,
            published_at: None,
            notes: Some("desktop test notes".to_owned()),
            requires_installer: false,
        })
        .expect("manifest");
        let key = test_key();
        let envelope = signed_envelope(key, &manifest);
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope);
        routes.insert(
            format!("/releases/download/V2.270101.2/{}", manifest.full.asset),
            zip,
        );
        let base = spawn_server(routes);
        let client = UpdateClient::with_source(
            "2.270101.1",
            ReleaseSource::for_testing(
                format!("{base}/chiron-update.json"),
                format!("{base}/releases/download"),
                vec!["127.0.0.1".to_owned()],
            ),
            vec![TrustAnchor::from_parts(
                "test-anchor",
                rsa::RsaPublicKey::from(key),
            )],
        )
        .expect("test client");
        let service = UpdateService::new(client, &staging_root);
        let launcher = RecordingLauncher::new();
        let host = UpdateHost::with_service(
            service,
            install_root.clone(),
            staging_root.clone(),
            launcher.clone(),
        );
        let updater_path = install_root.join(UPDATER_BINARY);
        // 更新器存在性由宿主检查；测试用一个占位文件，真实启动由 RecordingLauncher 记录。
        fs::write(&updater_path, b"placeholder updater").expect("updater placeholder");
        Fixture {
            _dir: dir,
            install_root,
            staging_root,
            updater_path,
            launcher,
            host,
        }
    }

    async fn check_and_prepare(host: &UpdateHost) -> UpdatePrepared {
        let check = host.check().await.expect("check");
        let UpdateCheckResult::Available(available) = check else {
            panic!("expected an available update");
        };
        assert_eq!(available.current_version, "2.270101.1");
        assert_eq!(available.version, "2.270101.2");
        assert_eq!(available.notes.as_deref(), Some("desktop test notes"));
        assert!(available.requires_restart);
        assert!(!available.requires_installer);
        host.prepare().await.expect("prepare update")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_checks_prepares_plans_and_launches_the_updater_only_after_confirmation() {
        let fixture = fixture();
        assert!(
            lock(&fixture.launcher.invocations).is_empty(),
            "constructing and checking must not launch the updater"
        );

        let check = fixture.host.check().await.expect("check");
        let UpdateCheckResult::Available(available) = check else {
            panic!("expected v2.270101.2 to be offered");
        };
        assert_eq!(available.version, "2.270101.2");
        assert!(lock(&fixture.launcher.invocations).is_empty());
        assert!(fixture.host.progress().is_none());

        // 准备阶段会真实下载、校验 zip、解包并生成 plan；此时仍未启动更新器。
        let prepared = fixture.host.prepare().await.expect("prepare");
        assert_eq!(prepared.current_version, "2.270101.1");
        assert_eq!(prepared.version, "2.270101.2");
        assert_eq!(prepared.method, UiMethodKind::Full);
        assert_eq!(prepared.staged_files, 2);
        assert_eq!(prepared.staged_bytes, 18 + 10);
        assert!(lock(&fixture.launcher.invocations).is_empty());
        let progress = fixture.host.progress().expect("prepare reported progress");
        assert_eq!(progress.version, "2.270101.2");

        let plan_bytes = fs::read(&prepared.plan_path).expect("plan file");
        assert_eq!(
            chiron_update::hash::sha256_hex(&plan_bytes),
            prepared.plan_sha256
        );
        let plan: ApplyPlan = serde_json::from_slice(&plan_bytes).expect("plan json");
        assert_eq!(plan.schema, APPLY_PLAN_SCHEMA);
        assert_eq!(plan.version, "2.270101.2");
        assert_eq!(
            plan.install_root,
            fs::canonicalize(&fixture.install_root).expect("canonical install root")
        );
        assert_eq!(plan.wait_pid, Some(std::process::id()));
        assert_eq!(plan.launch_exe.as_deref(), Some(DESKTOP_BINARY));
        assert!(plan.launch_args.is_empty());
        assert!(plan.result_path.is_some());
        // 准备只写 staging，不碰安装目录。
        assert!(!fixture.install_root.join("chiron-desktop.exe").exists());

        let started = fixture.host.install().await.expect("launch updater");
        assert_eq!(started.version, "2.270101.2");
        let invocations = lock(&fixture.launcher.invocations);
        assert_eq!(invocations.len(), 1, "exactly one updater launch");
        let invocation = &invocations[0];
        let staging_root = fs::canonicalize(&fixture.staging_root).expect("canonical staging root");
        assert!(
            invocation.updater.starts_with(&staging_root),
            "the updater runs from a staging copy, not the file being replaced: {}",
            invocation.updater.display()
        );
        assert_eq!(
            invocation
                .updater
                .file_name()
                .and_then(|name| name.to_str()),
            Some(updater_run_file_name().as_str())
        );
        assert_eq!(
            fs::read(&invocation.updater).expect("staged updater copy"),
            fs::read(&fixture.updater_path).expect("installed updater")
        );
        assert!(
            fixture.updater_path.is_file(),
            "the installed updater is left for the plan to replace"
        );
        assert_eq!(
            invocation.args,
            vec![
                "--plan".to_owned(),
                fs::canonicalize(&prepared.plan_path)
                    .expect("canonical plan")
                    .display()
                    .to_string(),
                "--plan-sha256".to_owned(),
                prepared.plan_sha256.clone(),
                "--install-root".to_owned(),
                fs::canonicalize(&fixture.install_root)
                    .expect("canonical install root")
                    .display()
                    .to_string(),
            ]
        );
        // 更新器尚未运行：宿主不能声称安装成功或已有结果。
        assert!(fixture.host.last_result().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_refuses_to_launch_when_the_plan_changed_or_the_updater_is_missing() {
        let fixture = fixture();
        let prepared = {
            // 先走一次真实的 check/prepare，拿到可篡改的 plan。
            let host = &fixture.host;
            let check = host.check().await.expect("check");
            assert!(matches!(check, UpdateCheckResult::Available(_)));
            host.prepare().await.expect("prepare")
        };

        let original = fs::read(&prepared.plan_path).expect("plan");
        let mut tampered = original.clone();
        tampered.push(b' ');
        fs::write(&prepared.plan_path, tampered).expect("tamper plan");
        let error = fixture
            .host
            .install()
            .await
            .expect_err("a changed plan must be refused");
        assert_eq!(
            error.kind(),
            chiron_ui::pages::settings::UpdateFailureKind::Apply
        );
        assert!(
            error.message().contains("changed after it was verified"),
            "{error:?}"
        );
        assert!(lock(&fixture.launcher.invocations).is_empty());

        fs::write(&prepared.plan_path, original).expect("restore plan");
        fs::remove_file(&fixture.updater_path).expect("remove updater");
        let error = fixture
            .host
            .install()
            .await
            .expect_err("a missing updater must be refused");
        assert!(
            error.message().contains("offline updater is missing"),
            "{error:?}"
        );
        assert!(lock(&fixture.launcher.invocations).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_exposes_the_latest_updater_result_from_staging() {
        let fixture = fixture();
        let prepared = check_and_prepare(&fixture.host).await;
        let result_path = PathBuf::from(&prepared.plan_path).with_file_name("result.json");
        let result = ApplyResult {
            schema: APPLY_PLAN_SCHEMA,
            ok: false,
            version: "2.270101.2".to_owned(),
            install_root: fixture.install_root.display().to_string(),
            applied: 1,
            deleted: 0,
            rolled_back: true,
            error: Some("replace failed; rolled back".to_owned()),
            backup_dir: fixture.install_root.join("backup").display().to_string(),
            relaunch_error: None,
        };
        fs::write(
            &result_path,
            serde_json::to_vec(&result).expect("result json"),
        )
        .expect("write result");
        let last = latest_apply_result(&fixture.staging_root).expect("latest result");
        assert_eq!(last.version, "2.270101.2");
        assert!(!last.ok);
        assert!(last.rolled_back);
        assert_eq!(last.applied, 1);
        assert_eq!(last.error.as_deref(), Some("replace failed; rolled back"));
        assert_eq!(fixture.host.last_result().expect("host result"), last);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_check_resolves_without_blocking_the_caller() {
        // 接受连接但不应答的服务器：check 会等待到超时，因此 cancel 必须中止任务。
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent server");
        let address = listener.local_addr().expect("address");
        let _keep_alive = std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });
        let base = format!("http://{address}");
        let key = test_key();
        let client = UpdateClient::with_source(
            "2.270101.1",
            ReleaseSource::for_testing(
                format!("{base}/chiron-update.json"),
                format!("{base}/releases/download"),
                vec!["127.0.0.1".to_owned()],
            ),
            vec![TrustAnchor::from_parts(
                "test-anchor",
                rsa::RsaPublicKey::from(key),
            )],
        )
        .expect("test client");
        let dir = tempfile::tempdir().expect("tempdir");
        let install_root = dir.path().join("install");
        fs::create_dir_all(&install_root).expect("install root");
        let launcher = RecordingLauncher::new();
        let host = UpdateHost::with_service(
            UpdateService::new(client, dir.path().join("updates")),
            install_root,
            dir.path().join("updates"),
            launcher,
        );
        let checking_host = host.clone();
        let check = tokio::spawn(async move { checking_host.check().await });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        host.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), check)
            .await
            .expect("cancel must complete the wait")
            .expect("check task join");
        let error = result.expect_err("a cancelled check is not a success");
        assert!(error.message().contains("cancelled"), "{error:?}");
        // 取消后还可以开始新的检查（这里服务器仍不应答，只验证任务能重新启动并被取消）。
        let checking_host = host.clone();
        let check = tokio::spawn(async move { checking_host.check().await });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        host.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), check)
            .await
            .expect("second cancel completes")
            .expect("second check task join");
    }

    #[test]
    fn process_launcher_reports_a_missing_executable_as_a_failure() {
        // 不实际启动更新器：只验证真实启动器在路径不存在时返回可读错误而不是伪成功。
        let invocation = UpdaterInvocation {
            updater: std::env::temp_dir().join("chiron-updater-does-not-exist.exe"),
            args: vec!["--plan".to_owned()],
        };
        let error = ProcessLauncher
            .launch(&invocation)
            .expect_err("missing updater must fail");
        assert!(error.contains("failed to start"), "{error}");
    }

    #[test]
    fn host_refuses_to_install_before_a_verified_plan_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let install_root = dir.path().join("install");
        let staging_root = dir.path().join("updates");
        fs::create_dir_all(&install_root).expect("install root");
        let service =
            UpdateService::production("2.270101.1", &staging_root).expect("production service");
        let launcher = RecordingLauncher::new();
        let host = UpdateHost::with_service(service, install_root, staging_root, launcher.clone());
        assert_eq!(host.current_version(), "2.270101.1");
        let error = host
            .install_now()
            .expect_err("install before prepare must fail");
        assert!(error.message().contains("no prepared update"), "{error:?}");
        assert!(lock(&launcher.invocations).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_check_is_silent_and_its_result_is_consumed_once() {
        let fixture = fixture();
        assert!(fixture.host.spawn_startup_check());
        assert!(
            !fixture.host.spawn_startup_check(),
            "startup check runs at most once"
        );
        let mut result = None;
        for _ in 0..200 {
            if let Some(found) = fixture.host.startup_result() {
                result = Some(found);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let result = result.expect("startup check result");
        let UpdateCheckResult::Available(available) = result.expect("available update") else {
            panic!("expected the startup check to find the update");
        };
        assert_eq!(available.version, "2.270101.2");
        assert!(
            fixture.host.startup_result().is_none(),
            "result is consumed once"
        );
        assert!(
            fixture.host.progress().is_none() && fixture.host.last_result().is_none(),
            "a silent check neither prepares nor installs"
        );
    }

    // 让编译器确认 UiPrepareStage 的路径引用是有效的；进度阶段映射在 map_progress 中覆盖。
    #[test]
    fn prepare_stage_variants_are_all_representable_in_the_ui() {
        for stage in [
            UiPrepareStage::Downloading,
            UiPrepareStage::Staging,
            UiPrepareStage::Planning,
        ] {
            assert!(!stage.id().is_empty());
        }
    }
}
