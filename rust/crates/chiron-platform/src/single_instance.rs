//! 基于独占 lock 文件的单实例守卫。
//!
//! 桌面端只允许一个进程持有某个实例名的锁（例如 `chiron-desktop`）。实现只用标准库：
//! 用 [`OpenOptions::create_new(true)`] 原子创建 `<dir>/<name>.lock`，成功后写入持有者
//! 的 PID 与时间戳，[`SingleInstanceGuard`] 被 drop 时删除该文件。
//!
//! 崩溃残留：进程异常退出时 lock 文件会留下，此时后续进程看到的是“已被占用”。
//! [`read_lock_info`] 可读出 PID/时间供上层判断残留并决定是否提示用户清理；本模块
//! **不会**自动抢占已有锁，避免两个进程同时运行破坏 SQLite 等本地状态。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::PlatformError;
use crate::paths;

/// 默认存放 lock 文件的子目录名（位于应用数据目录下）。
pub const LOCK_DIR_NAME: &str = "locks";

/// 实例名允许的最大长度。
const MAX_NAME_LEN: usize = 64;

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
        // 先关闭句柄再删文件：Windows 上持有打开的文件句柄时删除会失败。
        if let Some(file) = self.file.take() {
            drop(file);
        }
        let _ = fs::remove_file(&self.path);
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

    let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    if let Err(err) = write_lock_file(&mut file, &payload) {
        // 写入失败时不要让残留的 lock 文件假装有人持锁。
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(err.into());
    }

    Ok(Some(SingleInstanceGuard {
        name: name.to_string(),
        path,
        info,
        file: Some(file),
    }))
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
}
