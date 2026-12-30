//! 基于独占 lock 文件的单实例守卫。
//!
//! 桌面端只允许一个进程持有某个实例名的锁（例如 `chiron-desktop`）。获取锁时先用
//! `OpenOptions::create_new` 原子创建 `<dir>/<name>.lock`，成功后持有同目录持久旁路文件
//! `<dir>/<name>.guard` 上的操作系统级独占 advisory lock，再写入持有者的 PID 与时间戳；
//! [`SingleInstanceGuard`] 被 drop 时在释放旁路锁前删除 `.lock`。
//!
//! 崩溃残留：进程异常退出时 `.lock` 会留下，但操作系统会自动释放 `.guard` 的 advisory lock。
//! [`acquire_in`] 仍保持原语义：已有 lock 一律视为“已被占用”，从不主动抢占。
//! [`acquire_in_recovering_stale`] 是显式选择回收的入口：只有能证明记录中的 PID 已死亡、
//! PID 已被新进程复用，或损坏锁在独占 advisory lock 下确认无持有者且足够陈旧时，才在
//! 重读并比较内容后删除残留并重试一次 `create_new`。活 PID、存活/身份无法确认、内容在
//! 检查期间变化或重试时被其他实例抢先的情况都按活锁处理，不删除任何锁。

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::PlatformError;
use crate::paths;

/// 默认存放 lock 文件的子目录名（位于应用数据目录下）。
pub const LOCK_DIR_NAME: &str = "locks";

/// 实例名允许的最大长度。
const MAX_NAME_LEN: usize = 64;
/// 损坏锁必须至少陈旧这么久，才允许在独占 advisory lock 下确认无持有者后回收。
///
/// 这保护尚未升级到 advisory lock 的旧版本实例在 `create_new` 与 payload 写完之间的
/// 极短窗口；对新版本而言，活跃持有者的 advisory lock 已足以阻止回收。
const CORRUPT_LOCK_GRACE: Duration = Duration::from_secs(2);
/// Windows 上进程创建时间晚于锁创建时间超过该容差，才判定原 PID 已被复用。
///
/// `LockInfo.created_unix_secs` 只有秒级精度；容差只会让极短时间内的 PID 复用延迟回收，
/// 不会把仍由原进程持有的锁误判为残留。
#[cfg(windows)]
const PROCESS_IDENTITY_GRACE_SECS: u64 = 2;
/// 1601-01-01 到 1970-01-01 之间的 100ns 刻度数，用于转换 Windows `FILETIME`。
#[cfg(windows)]
const WINDOWS_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// lock 文件中记录的所有者信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// 持有锁的进程 PID。
    pub pid: u32,
    /// 获取锁的 Unix 时间戳（秒）。
    pub created_unix_secs: u64,
    /// 实例名。
    pub name: String,
}

/// 经确认并移除的陈旧锁原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleLockReason {
    /// 锁记录中的 PID 已不存在。
    OwnerDead,
    /// PID 仍存在，但其进程创建时间晚于锁创建时间，说明原持有者已死亡、PID 已被复用。
    PidReused,
    /// 锁内容无法解析、实例名不匹配或 PID 非法，且已确认无 OS 锁持有者并超过陈旧宽限期。
    CorruptLock,
}

impl StaleLockReason {
    /// 用于日志的稳定原因标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerDead => "owner_dead",
            Self::PidReused => "pid_reused",
            Self::CorruptLock => "corrupt_lock",
        }
    }
}

/// 已从磁盘移除的一份陈旧锁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleLockRecovery {
    /// 被移除的锁文件路径。
    pub path: PathBuf,
    /// 移除前的锁记录；损坏锁为 `None`。
    pub info: Option<LockInfo>,
    /// 判定为陈旧锁的依据。
    pub reason: StaleLockReason,
}

/// 未尝试回收或回收失败后仍保留的锁原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainedLockReason {
    /// 记录的 PID 仍属于原进程。
    LiveOwner,
    /// 无法确认原持有者已退出，包括损坏锁仍被 OS 锁持有、文件过新或内容不可读。
    OwnerUnverified,
    /// 回收重读时锁内容或路径已变化；未删除，按活锁处理。
    LockChanged,
    /// 已移除陈旧锁，但重试 `create_new` 时被并发实例抢先；新锁未被删除。
    ReacquireFailed,
}

impl RetainedLockReason {
    /// 用于日志的稳定原因标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveOwner => "live_owner",
            Self::OwnerUnverified => "owner_unverified",
            Self::LockChanged => "lock_changed",
            Self::ReacquireFailed => "reacquire_failed",
        }
    }
}

/// 获取期间仍被保留、未删除的锁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedLock {
    /// 被保留的锁文件路径。
    pub path: PathBuf,
    /// 当前锁记录；内容损坏或不可读时为 `None`。
    pub info: Option<LockInfo>,
    /// 保留锁的原因。
    pub reason: RetainedLockReason,
}

/// [`acquire_in_recovering_stale`] 的结果。
#[derive(Debug)]
#[must_use = "dropping the acquisition immediately releases the single-instance lock guard"]
pub struct LockAcquisition {
    guard: Option<SingleInstanceGuard>,
    recovered_stale: Option<StaleLockRecovery>,
    retained: Option<RetainedLock>,
}

impl LockAcquisition {
    /// 成功获取的守卫；未获取时为 `None`。
    pub fn guard(&self) -> Option<&SingleInstanceGuard> {
        self.guard.as_ref()
    }

    /// 本次获取实际移除的陈旧锁；未移除时为 `None`。
    pub fn recovered_stale(&self) -> Option<&StaleLockRecovery> {
        self.recovered_stale.as_ref()
    }

    /// 未能获取时仍保留的锁。
    pub fn retained(&self) -> Option<&RetainedLock> {
        self.retained.as_ref()
    }

    /// 取出守卫；其余诊断信息被丢弃，守卫保持单实例锁直到被 drop。
    pub fn into_guard(self) -> Option<SingleInstanceGuard> {
        self.guard
    }

    fn new_acquired(guard: SingleInstanceGuard) -> Self {
        Self {
            guard: Some(guard),
            recovered_stale: None,
            retained: None,
        }
    }

    fn new_retained(retained: RetainedLock) -> Self {
        Self {
            guard: None,
            recovered_stale: None,
            retained: Some(retained),
        }
    }
}

/// 已获取的单实例守卫；drop 时释放锁文件。
#[derive(Debug)]
#[must_use = "dropping the guard immediately releases the single-instance lock"]
pub struct SingleInstanceGuard {
    name: String,
    path: PathBuf,
    info: LockInfo,
    file: Option<File>,
}

impl SingleInstanceGuard {
    /// 实例名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// lock 文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 写入 lock 文件的所有者信息。
    pub fn info(&self) -> &LockInfo {
        &self.info
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // 先在仍持有 OS advisory lock 时删文件，避免回收者看到“锁已释放但文件还在”的
        // 中间状态；std 在 Windows 上以共享删除方式打开文件。若平台/文件系统不允许
        // 删除打开中的文件，再关闭句柄后仅当路径仍是本守卫写入的内容时才重试。
        let removed = fs::remove_file(&self.path).is_ok();
        if let Some(file) = self.file.take() {
            drop(file);
        }
        if !removed {
            let expected = serde_json::to_vec(&self.info).ok();
            let still_ours = expected
                .as_deref()
                .is_some_and(|expected| fs::read(&self.path).ok().as_deref() == Some(expected));
            if still_ours {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// 在应用数据目录的 `locks` 子目录下获取单实例锁。
///
/// 返回 `Ok(Some(guard))` 表示获取成功；`Ok(None)` 表示已有其他实例持有同名锁。
///
/// # 错误
///
/// 实例名非法（[`PlatformError::InvalidInstanceName`]）、数据目录不可用
/// （[`PlatformError::DataDirUnavailable`]）或创建/写入 lock 文件失败时返回错误。
pub fn acquire(name: &str) -> Result<Option<SingleInstanceGuard>, PlatformError> {
    let dir = paths::data_dir()?.join(LOCK_DIR_NAME);
    acquire_in(&dir, name)
}

/// 在显式目录 `dir` 下获取单实例锁（测试与多配置隔离使用）。
///
/// 目录不存在时会被创建。返回 `Ok(None)` 表示已有其他实例持有同名锁；**不会**抢占
/// 残留的 lock 文件。
///
/// # 错误
///
/// 与 [`acquire`] 相同，另加 `dir` 创建失败。
pub fn acquire_in(dir: &Path, name: &str) -> Result<Option<SingleInstanceGuard>, PlatformError> {
    try_acquire_new(dir, name)
}

/// 获取单实例锁；只有能证明已有锁是陈旧残留时，才比较并移除它并重试一次。
///
/// 与 [`acquire_in`] 一样，先以 `create_new` 原子创建锁文件。仅当锁文件已存在，且满足
/// 以下任一条件时才自动清理：
///
/// - 锁记录中的 PID 已不存在（[`StaleLockReason::OwnerDead`]）；
/// - PID 仍存在，但该进程的创建时间晚于锁创建时间超过容差，说明原持有者已死亡、
///   PID 被复用（[`StaleLockReason::PidReused`]，Windows）；
/// - 锁内容损坏/实例名不匹配/PID 非法，文件已超过 `CORRUPT_LOCK_GRACE`，且在支持的
///   平台上取得独占 advisory lock，确认没有存活持有者（[`StaleLockReason::CorruptLock`]）。
///
/// 回收时会在持有 advisory lock 的情况下重读并比较锁文件字节；若内容或路径已变化，
/// 直接按活锁处理。清理成功后只重试一次 `create_new`，若被并发新实例抢先，则不再删除
/// 任何锁。活 PID、存活或身份无法确认、读/锁失败的情况均保持原行为：返回无守卫，并在
/// [`LockAcquisition::retained`] 中说明原因。支持 OS advisory lock 的平台为 Unix 与
/// Windows；其他平台仅保守返回未确认，不自动回收。
///
/// # 错误
///
/// 与 [`acquire_in`] 相同；重试 `create_new` 本身失败时返回该错误（此前已清理的锁不会恢复）。
pub fn acquire_in_recovering_stale(
    dir: &Path,
    name: &str,
) -> Result<LockAcquisition, PlatformError> {
    acquire_in_recovering_stale_with(dir, name, probe_lock_owner, || acquire_in(dir, name))
}

fn acquire_in_recovering_stale_with<P, R>(
    dir: &Path,
    name: &str,
    probe_owner: P,
    retry_acquire: R,
) -> Result<LockAcquisition, PlatformError>
where
    P: Fn(&LockInfo) -> OwnerState,
    R: FnOnce() -> Result<Option<SingleInstanceGuard>, PlatformError>,
{
    let path = lock_file_path(dir, name)?;
    if let Some(guard) = try_acquire_new(dir, name)? {
        return Ok(LockAcquisition::new_acquired(guard));
    }

    let mut existing = match open_existing_lock(&path, name) {
        Ok(Some(existing)) => existing,
        // 锁在 create_new 失败与打开之间被释放；按同样的一次重试处理。
        Ok(None) => return finish_retry(retry_acquire, None, path),
        Err(_) => return Ok(retain(&path, None, RetainedLockReason::OwnerUnverified)),
    };

    let (stale_reason, stale_info) = match &existing.info {
        Some(info) => match probe_owner(info) {
            OwnerState::Alive => {
                return Ok(retain(
                    &path,
                    Some(info.clone()),
                    RetainedLockReason::LiveOwner,
                ));
            }
            OwnerState::Unknown => {
                return Ok(retain(
                    &path,
                    Some(info.clone()),
                    RetainedLockReason::OwnerUnverified,
                ));
            }
            OwnerState::Dead => (StaleLockReason::OwnerDead, Some(info.clone())),
            OwnerState::PidReused => (StaleLockReason::PidReused, Some(info.clone())),
        },
        None => (StaleLockReason::CorruptLock, None),
    };

    if !advisory_locks_supported() {
        return Ok(retain(
            &path,
            existing.info.clone(),
            RetainedLockReason::OwnerUnverified,
        ));
    }

    // 只有可能需要删除时才尝试旁路 advisory lock。用非阻塞 try_lock：同进程的活跃守卫
    // 或并发回收者正持锁时立即按“未确认/活锁”保留，绝不阻塞 UI 启动线程。
    let Some(sidecar_lock) = try_lock_guard_file(dir, name)? else {
        return Ok(retain(
            &path,
            existing.info.clone(),
            RetainedLockReason::OwnerUnverified,
        ));
    };

    if stale_reason == StaleLockReason::CorruptLock && !corrupt_lock_is_old_enough(&existing.file) {
        return Ok(retain(&path, None, RetainedLockReason::OwnerUnverified));
    }

    // 删除前在 advisory lock 下重读句柄与路径；两者都必须仍与首次快照逐字节一致。
    let snapshot_unchanged = read_file_from_start(&mut existing.file)
        .ok()
        .is_some_and(|bytes| bytes == existing.bytes);
    let path_unchanged = fs::read(&path)
        .ok()
        .is_some_and(|bytes| bytes == existing.bytes);
    if !snapshot_unchanged || !path_unchanged {
        return Ok(retain(
            &path,
            existing.info.clone(),
            RetainedLockReason::LockChanged,
        ));
    }

    if let Err(error) = fs::remove_file(&path) {
        let reason = if error.kind() == std::io::ErrorKind::NotFound {
            RetainedLockReason::LockChanged
        } else {
            RetainedLockReason::OwnerUnverified
        };
        return Ok(retain(&path, existing.info.clone(), reason));
    }

    // 释放旁路锁后再重试一次 create_new；若其他实例抢先，绝不删除它的新锁。
    drop(existing);
    drop(sidecar_lock);
    let recovery = StaleLockRecovery {
        path: path.clone(),
        info: stale_info,
        reason: stale_reason,
    };
    finish_retry(retry_acquire, Some(recovery), path)
}

/// 计算实例名对应的 lock 文件路径（不接触文件系统）。
///
/// # 错误
///
/// 实例名为空、过长或含 `[A-Za-z0-9._-]` 之外的字符时返回
/// [`PlatformError::InvalidInstanceName`]。
pub fn lock_file_path(dir: &Path, name: &str) -> Result<PathBuf, PlatformError> {
    Ok(dir.join(format!("{}.lock", sanitize_name(name)?)))
}

/// 读取 lock 文件中的所有者信息；文件不存在时返回 `Ok(None)`。
///
/// 用于诊断残留锁。内容无法解析（截断、非本模块写入）时返回 `Ok(None)`，调用方可据此
/// 视为陈旧锁。
///
/// # 错误
///
/// 文件存在但读取失败时返回 [`PlatformError::Io`]。
pub fn read_lock_info(path: &Path) -> Result<Option<LockInfo>, PlatformError> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    Ok(serde_json::from_slice(&raw).ok())
}

fn write_lock_file(file: &mut File, payload: &[u8]) -> std::io::Result<()> {
    file.write_all(payload)?;
    let _ = file.sync_all();
    Ok(())
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerState {
    Alive,
    Dead,
    PidReused,
    Unknown,
}

#[derive(Debug)]
struct ExistingLock {
    file: File,
    bytes: Vec<u8>,
    info: Option<LockInfo>,
}

fn try_acquire_new(dir: &Path, name: &str) -> Result<Option<SingleInstanceGuard>, PlatformError> {
    let path = lock_file_path(dir, name)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let info = LockInfo {
        pid: std::process::id(),
        created_unix_secs: unix_seconds(),
        name: name.to_string(),
    };
    // 在创建 lock 文件之前完成序列化：避免序列化失败留下一个没人负责清理的 lock 文件。
    let payload = serde_json::to_vec(&info)?;

    let mut file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    // 先由 `create_new` 原子决定唯一赢家；已有锁立即返回，不等待旁路锁（否则同进程的
    // 第二次 acquire 会被自己持有的守卫死锁）。只有赢家取得旁路锁后写入 payload。
    // 旁路文件永不删除：它是所有新版本实例/回收者的共同互斥 inode，删除重建会分裂锁。
    let sidecar_lock = lock_guard_file(dir, name)?;

    if let Err(err) = write_lock_file(&mut file, &payload) {
        let _ = fs::remove_file(&path);
        drop(file);
        return Err(err.into());
    }

    // 确认路径仍指向我们刚写入的锁；若期间被并发回收者移除/替换，不删除新路径。
    match fs::read(&path) {
        Ok(on_disk) if on_disk == payload => {}
        Ok(_) => {
            drop(file);
            return Ok(None);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            drop(file);
            return Ok(None);
        }
        Err(err) => {
            drop(file);
            return Err(err.into());
        }
    }

    Ok(Some(SingleInstanceGuard {
        name: name.to_string(),
        path,
        info,
        file: Some(sidecar_lock),
    }))
}

fn finish_retry<R>(
    retry_acquire: R,
    recovered_stale: Option<StaleLockRecovery>,
    path: PathBuf,
) -> Result<LockAcquisition, PlatformError>
where
    R: FnOnce() -> Result<Option<SingleInstanceGuard>, PlatformError>,
{
    match retry_acquire()? {
        Some(guard) => Ok(LockAcquisition {
            guard: Some(guard),
            recovered_stale,
            retained: None,
        }),
        None => {
            let info = read_lock_info(&path).ok().flatten();
            Ok(LockAcquisition {
                guard: None,
                recovered_stale,
                retained: Some(RetainedLock {
                    path,
                    info,
                    reason: RetainedLockReason::ReacquireFailed,
                }),
            })
        }
    }
}

fn retain(path: &Path, info: Option<LockInfo>, reason: RetainedLockReason) -> LockAcquisition {
    let info = info.or_else(|| read_lock_info(path).ok().flatten());
    LockAcquisition::new_retained(RetainedLock {
        path: path.to_path_buf(),
        info,
        reason,
    })
}

fn open_existing_lock(path: &Path, name: &str) -> Result<Option<ExistingLock>, PlatformError> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let bytes = read_file_from_start(&mut file)?;
    let info = serde_json::from_slice::<LockInfo>(&bytes)
        .ok()
        .filter(|info| info.pid != 0 && info.name == name);
    Ok(Some(ExistingLock { file, bytes, info }))
}

fn read_file_from_start(file: &mut File) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn corrupt_lock_is_old_enough(file: &File) -> bool {
    file.metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= CORRUPT_LOCK_GRACE)
}

const fn advisory_locks_supported() -> bool {
    cfg!(any(unix, windows))
}

fn guard_lock_path(dir: &Path, name: &str) -> Result<PathBuf, PlatformError> {
    Ok(dir.join(format!("{}.guard", sanitize_name(name)?)))
}

fn lock_guard_file(dir: &Path, name: &str) -> Result<File, PlatformError> {
    let path = guard_lock_path(dir, name)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock_guard_exclusively(&file)?;
    Ok(file)
}

fn try_lock_guard_file(dir: &Path, name: &str) -> Result<Option<File>, PlatformError> {
    let path = guard_lock_path(dir, name)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    Ok(if try_lock_guard(&file)? {
        Some(file)
    } else {
        None
    })
}

#[cfg(any(unix, windows))]
fn lock_guard_exclusively(file: &File) -> std::io::Result<()> {
    file.lock()
}

#[cfg(any(unix, windows))]
fn try_lock_guard(file: &File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(not(any(unix, windows)))]
fn lock_guard_exclusively(_file: &File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn try_lock_guard(_file: &File) -> std::io::Result<bool> {
    Ok(false)
}

#[cfg(windows)]
fn probe_lock_owner(info: &LockInfo) -> OwnerState {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    if info.pid == 0 || info.created_unix_secs == 0 {
        return OwnerState::Unknown;
    }
    // SAFETY: `OpenProcess` returns either null or a valid process handle. Every non-null
    // handle below is closed exactly once with `CloseHandle`; all pointers are valid locals.
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            info.pid,
        )
    };
    if handle.is_null() {
        let code = unsafe { GetLastError() };
        return if code == ERROR_INVALID_PARAMETER {
            OwnerState::Dead
        } else {
            OwnerState::Unknown
        };
    }

    let state = unsafe {
        match WaitForSingleObject(handle, 0) {
            WAIT_OBJECT_0 => OwnerState::Dead,
            WAIT_TIMEOUT => {
                let mut creation = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                let mut exit = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                let mut kernel = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                let mut user = FILETIME {
                    dwLowDateTime: 0,
                    dwHighDateTime: 0,
                };
                if GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
                    OwnerState::Unknown
                } else {
                    filetime_to_unix_secs(creation).map_or(OwnerState::Unknown, |started| {
                        if process_started_after_lock(info.created_unix_secs, started) {
                            OwnerState::PidReused
                        } else {
                            OwnerState::Alive
                        }
                    })
                }
            }
            _ => OwnerState::Unknown,
        }
    };
    unsafe {
        CloseHandle(handle);
    }
    state
}

#[cfg(windows)]
fn filetime_to_unix_secs(time: windows_sys::Win32::Foundation::FILETIME) -> Option<u64> {
    let ticks = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    ticks
        .checked_sub(WINDOWS_UNIX_EPOCH_TICKS)
        .map(|since_epoch| since_epoch / 10_000_000)
}

#[cfg(windows)]
fn process_started_after_lock(lock_created_unix_secs: u64, process_started_unix_secs: u64) -> bool {
    process_started_unix_secs > lock_created_unix_secs.saturating_add(PROCESS_IDENTITY_GRACE_SECS)
}

#[cfg(target_os = "linux")]
fn probe_lock_owner(info: &LockInfo) -> OwnerState {
    if info.pid == 0 || !Path::new("/proc/self/stat").is_file() {
        return OwnerState::Unknown;
    }
    let stat_path = Path::new("/proc").join(info.pid.to_string()).join("stat");
    match fs::read_to_string(stat_path) {
        Ok(raw) => match parse_proc_state(&raw) {
            Some('Z' | 'X' | 'x') => OwnerState::Dead,
            Some(_) => OwnerState::Alive,
            None => OwnerState::Unknown,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => OwnerState::Dead,
        Err(_) => OwnerState::Unknown,
    }
}

#[cfg(target_os = "linux")]
fn parse_proc_state(raw: &str) -> Option<char> {
    let end = raw.rfind(')')?;
    raw.get(end + 1..)?.trim_start().chars().next()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn probe_lock_owner(_info: &LockInfo) -> OwnerState {
    // 非 Windows、非 Linux 的 Unix 使用保守策略：不自动判定 PID 死亡。
    OwnerState::Unknown
}

fn sanitize_name(name: &str) -> Result<String, PlatformError> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(PlatformError::InvalidInstanceName(format!(
            "name must be 1..={MAX_NAME_LEN} bytes"
        )));
    }
    if name.starts_with('.') {
        return Err(PlatformError::InvalidInstanceName(
            "name must not start with '.'".to_string(),
        ));
    }
    let allowed = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !allowed {
        return Err(PlatformError::InvalidInstanceName(format!(
            "name contains unsupported characters: {name}"
        )));
    }
    Ok(name.to_string())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_acquire_succeeds_and_second_is_rejected() {
        let temp = tempfile::tempdir().unwrap();

        let guard = acquire_in(temp.path(), "chiron-desktop")
            .unwrap()
            .expect("first acquire must succeed");
        assert_eq!(guard.name(), "chiron-desktop");
        assert_eq!(guard.info().pid, std::process::id());
        assert!(guard.path().exists());

        let second = acquire_in(temp.path(), "chiron-desktop").unwrap();
        assert!(second.is_none(), "second acquire must be rejected");

        drop(guard);
        assert!(!temp.path().join("chiron-desktop.lock").exists());
    }

    #[test]
    fn lock_can_be_reacquired_after_drop() {
        let temp = tempfile::tempdir().unwrap();

        let guard = acquire_in(temp.path(), "chiron-desktop")
            .unwrap()
            .expect("first acquire must succeed");
        drop(guard);

        let again = acquire_in(temp.path(), "chiron-desktop")
            .unwrap()
            .expect("acquire after drop must succeed");
        assert!(again.path().exists());
        drop(again);
    }

    #[test]
    fn distinct_names_do_not_block_each_other() {
        let temp = tempfile::tempdir().unwrap();

        let desktop = acquire_in(temp.path(), "chiron-desktop")
            .unwrap()
            .expect("desktop lock");
        let updater = acquire_in(temp.path(), "chiron-updater")
            .unwrap()
            .expect("updater lock");
        assert_ne!(desktop.path(), updater.path());
    }

    #[test]
    fn lock_file_records_owner_info() {
        let temp = tempfile::tempdir().unwrap();
        let guard = acquire_in(temp.path(), "chiron-desktop")
            .unwrap()
            .expect("acquire");

        let info = read_lock_info(guard.path()).unwrap().expect("lock info");
        assert_eq!(info.pid, std::process::id());
        assert_eq!(info.name, "chiron-desktop");
        assert_eq!(&info, guard.info());
    }

    #[test]
    fn stale_lock_is_reported_but_not_stolen() {
        let temp = tempfile::tempdir().unwrap();
        let path = lock_file_path(temp.path(), "chiron-desktop").unwrap();
        fs::write(&path, b"not json").unwrap();

        assert!(acquire_in(temp.path(), "chiron-desktop").unwrap().is_none());
        assert_eq!(read_lock_info(&path).unwrap(), None);
    }

    #[test]
    fn read_lock_info_is_none_for_missing_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("ghost.lock");
        assert_eq!(read_lock_info(&path).unwrap(), None);
    }

    #[test]
    fn rejects_unsafe_instance_names() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            "",
            "../escape",
            "a/b",
            r"a\b",
            ".hidden",
            "name with space",
            "name:stream",
        ] {
            assert!(
                matches!(
                    acquire_in(temp.path(), name),
                    Err(PlatformError::InvalidInstanceName(_))
                ),
                "name should be rejected: {name:?}"
            );
        }

        let long_name = "x".repeat(MAX_NAME_LEN + 1);
        assert!(matches!(
            acquire_in(temp.path(), &long_name),
            Err(PlatformError::InvalidInstanceName(_))
        ));
    }

    #[test]
    fn creates_lock_directory_on_demand() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("deep").join("nested");
        let guard = acquire_in(&nested, "chiron-desktop")
            .unwrap()
            .expect("acquire in new directory");
        assert!(guard.path().exists());
        assert_eq!(guard.path().parent(), Some(nested.as_path()));
    }

    const NAME: &str = "chiron-desktop";

    fn fake_lock(pid: u32) -> LockInfo {
        LockInfo {
            pid,
            created_unix_secs: unix_seconds(),
            name: NAME.to_owned(),
        }
    }

    fn write_lock(dir: &Path, info: &LockInfo) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = lock_file_path(dir, NAME).unwrap();
        fs::write(&path, serde_json::to_vec(info).unwrap()).unwrap();
        path
    }

    fn recover_with(dir: &Path, probe: impl Fn(&LockInfo) -> OwnerState) -> LockAcquisition {
        acquire_in_recovering_stale_with(dir, NAME, probe, || acquire_in(dir, NAME)).unwrap()
    }

    #[test]
    fn acquire_in_does_not_steal_a_dead_pid_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_lock(temp.path(), &fake_lock(4_000_000));
        let before = fs::read(&path).unwrap();

        assert!(acquire_in(temp.path(), NAME).unwrap().is_none());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn recovering_acquire_keeps_live_or_unverified_owner_locks() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_lock(temp.path(), &fake_lock(4_000_000));
        let before = fs::read(&path).unwrap();

        let live = recover_with(temp.path(), |_| OwnerState::Alive);
        assert!(live.guard().is_none());
        assert!(live.recovered_stale().is_none());
        assert_eq!(
            live.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::LiveOwner)
        );
        assert_eq!(fs::read(&path).unwrap(), before);

        let unknown = recover_with(temp.path(), |_| OwnerState::Unknown);
        assert!(unknown.guard().is_none());
        assert!(unknown.recovered_stale().is_none());
        assert_eq!(
            unknown.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::OwnerUnverified)
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn recovering_acquire_reclaims_dead_and_reused_pid_locks() {
        let temp = tempfile::tempdir().unwrap();
        let dead_dir = temp.path().join("dead");
        let dead_path = write_lock(&dead_dir, &fake_lock(4_000_001));
        let dead = recover_with(&dead_dir, |_| OwnerState::Dead);
        let recovered = dead.recovered_stale().expect("dead lock recovery");
        assert_eq!(recovered.reason, StaleLockReason::OwnerDead);
        assert_eq!(recovered.path, dead_path);
        assert_eq!(
            recovered.info.as_ref().map(|info| info.pid),
            Some(4_000_001)
        );
        let guard = dead.into_guard().expect("dead lock replaced");
        assert_eq!(guard.info().pid, std::process::id());
        assert_eq!(
            read_lock_info(&dead_path).unwrap(),
            Some(guard.info().clone())
        );

        let reused_dir = temp.path().join("reused");
        write_lock(&reused_dir, &fake_lock(4_000_002));
        let reused = recover_with(&reused_dir, |_| OwnerState::PidReused);
        assert_eq!(
            reused.recovered_stale().map(|lock| lock.reason),
            Some(StaleLockReason::PidReused)
        );
        assert!(reused.into_guard().is_some());
    }

    #[test]
    fn recovering_acquire_does_not_delete_when_lock_contents_change() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_lock(temp.path(), &fake_lock(4_000_003));
        let competing = fake_lock(4_000_004);
        let competing_bytes = serde_json::to_vec(&competing).unwrap();
        let changed = recover_with(temp.path(), |_| {
            fs::write(&path, &competing_bytes).unwrap();
            OwnerState::Dead
        });

        assert!(changed.guard().is_none());
        assert!(changed.recovered_stale().is_none());
        assert_eq!(
            changed.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::LockChanged)
        );
        assert_eq!(fs::read(&path).unwrap(), competing_bytes);
    }

    #[test]
    fn retry_loss_keeps_the_competing_instance_lock() {
        let temp = tempfile::tempdir().unwrap();
        let path = write_lock(temp.path(), &fake_lock(4_000_005));
        let competitor = std::cell::RefCell::new(None);
        let lost = acquire_in_recovering_stale_with(
            temp.path(),
            NAME,
            |_| OwnerState::Dead,
            || {
                let guard = acquire_in(temp.path(), NAME)?
                    .expect("competing instance acquires the released lock");
                *competitor.borrow_mut() = Some(guard);
                Ok(None)
            },
        )
        .unwrap();

        assert!(lost.guard().is_none());
        assert_eq!(
            lost.recovered_stale().map(|lock| lock.reason),
            Some(StaleLockReason::OwnerDead)
        );
        assert_eq!(
            lost.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::ReacquireFailed)
        );
        let competing_info = competitor.borrow().as_ref().unwrap().info().clone();
        assert_eq!(
            lost.retained().and_then(|lock| lock.info.as_ref()),
            Some(&competing_info)
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            serde_json::to_vec(&competing_info).unwrap()
        );
        drop(lost);
        drop(competitor);
        assert!(!path.exists());
    }

    #[cfg(any(unix, windows))]
    fn backdate_lock(path: &Path) {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        file.set_modified(SystemTime::now() - CORRUPT_LOCK_GRACE - Duration::from_secs(30))
            .unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn recovering_acquire_only_reclaims_old_unheld_corrupt_locks() {
        let temp = tempfile::tempdir().unwrap();

        let old_dir = temp.path().join("old");
        fs::create_dir_all(&old_dir).unwrap();
        let old_path = lock_file_path(&old_dir, NAME).unwrap();
        fs::write(&old_path, b"not json").unwrap();
        backdate_lock(&old_path);
        let old = acquire_in_recovering_stale(&old_dir, NAME).unwrap();
        let recovery = old.recovered_stale().expect("old corrupt lock recovery");
        assert_eq!(recovery.reason, StaleLockReason::CorruptLock);
        assert!(recovery.info.is_none());
        assert!(old.into_guard().is_some());

        let fresh_dir = temp.path().join("fresh");
        fs::create_dir_all(&fresh_dir).unwrap();
        let fresh_path = lock_file_path(&fresh_dir, NAME).unwrap();
        fs::write(&fresh_path, b"not json").unwrap();
        let fresh = acquire_in_recovering_stale(&fresh_dir, NAME).unwrap();
        assert!(fresh.guard().is_none());
        assert!(fresh.recovered_stale().is_none());
        assert_eq!(
            fresh.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::OwnerUnverified)
        );
        assert_eq!(fs::read(&fresh_path).unwrap(), b"not json");

        let held_dir = temp.path().join("held");
        fs::create_dir_all(&held_dir).unwrap();
        let held_path = lock_file_path(&held_dir, NAME).unwrap();
        fs::write(&held_path, b"not json").unwrap();
        backdate_lock(&held_path);
        let guard_path = guard_lock_path(&held_dir, NAME).unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&guard_path)
            .unwrap();
        holder.try_lock().expect("test holds the sidecar OS lock");
        let held = acquire_in_recovering_stale(&held_dir, NAME).unwrap();
        assert!(held.guard().is_none());
        assert!(held.recovered_stale().is_none());
        assert_eq!(
            held.retained().map(|lock| lock.reason),
            Some(RetainedLockReason::OwnerUnverified)
        );
        assert_eq!(fs::read(&held_path).unwrap(), b"not json");

        drop(holder);
        let released = acquire_in_recovering_stale(&held_dir, NAME).unwrap();
        assert!(released.recovered_stale().is_some());
        assert!(released.into_guard().is_some());
    }

    #[test]
    fn recovering_acquire_creates_lock_directory_on_demand() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("deep").join("nested");
        let acquisition = acquire_in_recovering_stale(&nested, NAME).unwrap();
        let guard = acquisition.into_guard().expect("acquire in new directory");
        assert!(guard.path().exists());
        assert_eq!(guard.path().parent(), Some(nested.as_path()));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn public_recovering_acquire_reclaims_a_definitely_absent_pid() {
        let temp = tempfile::tempdir().unwrap();
        write_lock(temp.path(), &fake_lock(u32::MAX));
        let acquisition = acquire_in_recovering_stale(temp.path(), NAME).unwrap();
        assert_eq!(
            acquisition.recovered_stale().map(|lock| lock.reason),
            Some(StaleLockReason::OwnerDead)
        );
        assert!(acquisition.into_guard().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_filetime_conversion_and_pid_reuse_grace_are_conservative() {
        use windows_sys::Win32::Foundation::FILETIME;

        let secs = 1_700_000_000_u64;
        let ticks = WINDOWS_UNIX_EPOCH_TICKS + secs * 10_000_000;
        let filetime = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        assert_eq!(filetime_to_unix_secs(filetime), Some(secs));
        assert!(!process_started_after_lock(
            secs,
            secs + PROCESS_IDENTITY_GRACE_SECS
        ));
        assert!(process_started_after_lock(
            secs,
            secs + PROCESS_IDENTITY_GRACE_SECS + 1
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_state_parsing_handles_comm_with_spaces_and_parens() {
        let alive = "1234 (chiron (desk) top) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20";
        let zombie = "1234 (chiron desktop) Z 1 2";
        assert_eq!(parse_proc_state(alive), Some('S'));
        assert_eq!(parse_proc_state(zombie), Some('Z'));
        assert_eq!(parse_proc_state("malformed"), None);
    }
}
