//! 桌面日志：stderr + 可选文件的最小持久化，以及初始化前失败也能落盘的启动日志。

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;

use crate::config::{DesktopSettings, LOG_DIR_NAME, STARTUP_FAILURE_LOG_FILE_NAME};

#[derive(Debug, thiserror::Error)]
pub enum LoggingError {
    #[error("failed to open or prepare the configured log file: {0}")]
    Io(#[from] io::Error),
    #[error("global tracing subscriber is already initialized: {0}")]
    AlreadyInitialized(String),
}

/// 安装桌面全局 tracing subscriber。文件启用时同时写 stderr 和文件；返回生效的文件路径。
pub fn init(settings: &DesktopSettings, data_dir: &Path) -> Result<Option<PathBuf>, LoggingError> {
    let path = settings.logging.effective_file_path(data_dir);
    let file = match &path {
        Some(path) => Some(open_log_file(path)?),
        None => None,
    };
    let subscriber = subscriber(level(settings.logging.level), file);
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|error| LoggingError::AlreadyInitialized(error.to_string()))?;
    Ok(path)
}

/// 初始化日志之前（例如配置损坏/不可读/日志目录无法创建）也要留下可见记录：
/// 固定写到 `<data_dir>/logs/startup.log`，不依赖任何配置项。调用方同时负责向
/// stderr 输出；这里只做最小、逐行、可刷新的文件追加。
pub fn record_startup_failure(data_dir: &Path, message: &str) -> io::Result<PathBuf> {
    let path = startup_failure_log_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    writeln!(
        file,
        "[unix={timestamp}] {}",
        message
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .trim()
    )?;
    file.flush()?;
    Ok(path)
}

pub fn startup_failure_log_path(data_dir: &Path) -> PathBuf {
    data_dir
        .join(LOG_DIR_NAME)
        .join(STARTUP_FAILURE_LOG_FILE_NAME)
}

fn level(level: crate::config::LogLevel) -> Level {
    match level {
        crate::config::LogLevel::Error => Level::ERROR,
        crate::config::LogLevel::Warn => Level::WARN,
        crate::config::LogLevel::Info => Level::INFO,
        crate::config::LogLevel::Debug => Level::DEBUG,
        crate::config::LogLevel::Trace => Level::TRACE,
    }
}

fn open_log_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn subscriber(level: Level, file: Option<File>) -> impl tracing::Subscriber + Send + Sync {
    let writer = TeeMakeWriter {
        file: file.map(|file| Arc::new(Mutex::new(file))),
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(writer)
        .finish()
}

#[derive(Clone)]
struct TeeMakeWriter {
    file: Option<Arc<Mutex<File>>>,
}

struct TeeWriter<'a> {
    file: Option<std::sync::MutexGuard<'a, File>>,
    stderr: io::Stderr,
}

impl<'a> MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self
                .file
                .as_ref()
                .map(|file| file.lock().unwrap_or_else(|poisoned| poisoned.into_inner())),
            stderr: io::stderr(),
        }
    }
}

impl Write for TeeWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if let Some(file) = self.file.as_mut() {
            // stderr 是主反馈通道；文件写失败不能反过来让日志调用失败或吞掉 stderr。
            let _ = file.write_all(buffer);
        }
        self.stderr.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
        self.stderr.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LOG_FILE_NAME;

    #[test]
    fn file_logging_persists_events_and_respects_the_configured_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOG_DIR_NAME).join(LOG_FILE_NAME);
        let file = open_log_file(&path).unwrap();
        let subscriber = subscriber(Level::INFO, Some(file));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(answer = 42, "desktop-log-sentinel");
            tracing::debug!("desktop-debug-must-be-filtered");
        });

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("desktop-log-sentinel"));
        assert!(text.contains("answer=42"));
        assert!(!text.contains("desktop-debug-must-be-filtered"));
    }

    #[test]
    fn startup_failure_log_is_always_under_data_dir_and_flushes_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = record_startup_failure(dir.path(), "first line\nsecond line").unwrap();
        assert_eq!(
            path,
            dir.path()
                .join(LOG_DIR_NAME)
                .join(STARTUP_FAILURE_LOG_FILE_NAME)
        );
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("first line second line"));
        assert!(!text.contains("first line\nsecond line"));
    }

    #[test]
    fn init_returns_the_effective_default_and_custom_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = DesktopSettings::default();
        assert_eq!(
            settings.logging.effective_file_path(dir.path()),
            Some(dir.path().join(LOG_DIR_NAME).join(LOG_FILE_NAME))
        );
        settings.logging.file_path = Some(dir.path().join("custom.log"));
        assert_eq!(
            settings.logging.effective_file_path(dir.path()),
            Some(dir.path().join("custom.log"))
        );
        settings.logging.file_enabled = false;
        assert!(settings.logging.effective_file_path(dir.path()).is_none());
    }
}
