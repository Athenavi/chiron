use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fmt, fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

pub const APP_NAME: &str = "Chiron";
pub const DEFAULT_CONFIG_FILE_NAME: &str = "config.json";
pub const APP_DATA_DIR_NAME: &str = "Chiron";
pub const CONFIG_PATH_ENV: &str = "CHIRON_CONFIG_PATH";
pub const DATA_DIR_ENV: &str = "CHIRON_DATA_DIR";
pub const API_BASE_URL_ENV: &str = "CHIRON_API_BASE_URL";
pub const REQUEST_TIMEOUT_ENV: &str = "CHIRON_REQUEST_TIMEOUT_SECS";
pub const APPDATA_ENV: &str = "APPDATA";
pub const HOME_ENV: &str = "HOME";
pub const DEFAULT_API_BASE_URL: &str = "http://127.0.0.1:8000";
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;
pub const MIN_REQUEST_TIMEOUT_SECS: u64 = 1;
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = 600;
pub const CORRUPT_FILE_PREFIX: &str = "config.corrupt-";
pub const TEMP_FILE_SUFFIX: &str = ".tmp";
pub const HTTP_SCHEME_PREFIX: &str = "http://";
pub const HTTPS_SCHEME_PREFIX: &str = "https://";
pub const ERR_PATH_EMPTY: &str = "config path is empty";
pub const ERR_PATH_NOT_ABSOLUTE: &str = "config path must be absolute";
pub const ERR_PATH_PARENT: &str = "config path must not contain '..'";
pub const CORRUPT_LOG_PREFIX: &str = "unreadable config moved to ";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub api_base_url: String,
    pub request_timeout_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_base_url: DEFAULT_API_BASE_URL.to_owned(),
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Io(io::Error),
    Json(serde_json::Error),
    InvalidEnv { key: &'static str, value: String },
    InvalidBaseUrl,
    InvalidTimeout,
    InvalidPath(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "config io error: {err}"),
            Self::Json(err) => write!(f, "config json error: {err}"),
            Self::InvalidEnv { key, value } => write!(f, "invalid env {key}={value}"),
            Self::InvalidBaseUrl => write!(f, "api_base_url must start with http:// or https://"),
            Self::InvalidTimeout => write!(f, "request_timeout_secs is out of range"),
            Self::InvalidPath(msg) => write!(f, "invalid config path: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<io::Error> for ConfigError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for ConfigError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl Config {
    pub fn load() -> Result<(Self, PathBuf), ConfigError> {
        let path = config_path_from_env()?;
        let config = Self::load_from(&path)?;
        Ok((config, path))
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        Self::load_from_lookup(path, |key| env::var(key).ok())
    }

    /// 配置文件所在目录；桌面本地数据（SQLite、单实例锁）都放在这里。
    pub fn data_dir_for(config_path: &Path) -> Result<PathBuf, ConfigError> {
        validate_config_path(config_path)?;
        config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or(ConfigError::InvalidPath(ERR_PATH_EMPTY))
    }

    fn load_from_lookup<F: Fn(&str) -> Option<String>>(
        path: &Path,
        lookup: F,
    ) -> Result<Self, ConfigError> {
        validate_config_path(path)?;
        let mut config = match fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<Self>(&raw) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let backup = backup_path(path);
                    fs::rename(path, &backup)?;
                    eprintln!(
                        "{}: {CORRUPT_LOG_PREFIX}{} ({err})",
                        APP_NAME,
                        backup.display()
                    );
                    Self::default()
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(ConfigError::Io(err)),
        };
        config.apply_env_lookup(lookup)?;
        Ok(config)
    }

    pub fn apply_env_lookup<F: Fn(&str) -> Option<String>>(
        &mut self,
        lookup: F,
    ) -> Result<(), ConfigError> {
        if let Some(value) = lookup(API_BASE_URL_ENV).filter(|v| !v.trim().is_empty()) {
            self.api_base_url = value.trim().to_owned();
        }
        if let Some(value) = lookup(REQUEST_TIMEOUT_ENV).filter(|v| !v.trim().is_empty()) {
            self.request_timeout_secs =
                value.trim().parse().map_err(|_| ConfigError::InvalidEnv {
                    key: REQUEST_TIMEOUT_ENV,
                    value,
                })?;
        }
        self.validate()
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(self.api_base_url.starts_with(HTTP_SCHEME_PREFIX)
            || self.api_base_url.starts_with(HTTPS_SCHEME_PREFIX))
        {
            return Err(ConfigError::InvalidBaseUrl);
        }
        if !(MIN_REQUEST_TIMEOUT_SECS..=MAX_REQUEST_TIMEOUT_SECS)
            .contains(&self.request_timeout_secs)
        {
            return Err(ConfigError::InvalidTimeout);
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        validate_config_path(path)?;
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = temp_path_for(path);
        let data = serde_json::to_vec_pretty(self)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(ConfigError::Io(err));
        }
        Ok(())
    }
}

fn config_path_from_env() -> Result<PathBuf, ConfigError> {
    if let Some(raw) = env::var(CONFIG_PATH_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        let path = PathBuf::from(raw);
        validate_config_path(&path)?;
        return Ok(path);
    }
    Ok(default_config_path())
}

fn default_config_path() -> PathBuf {
    default_config_path_from_lookup(|key| env::var_os(key))
}

fn default_config_path_from_lookup<F>(lookup: F) -> PathBuf
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(data_dir) = lookup(DATA_DIR_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(data_dir).join(DEFAULT_CONFIG_FILE_NAME);
    }
    let base = lookup(APPDATA_ENV)
        .filter(|value| !value.is_empty())
        .or_else(|| lookup(HOME_ENV).filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    base.join(APP_DATA_DIR_NAME).join(DEFAULT_CONFIG_FILE_NAME)
}

fn validate_config_path(path: &Path) -> Result<(), ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::InvalidPath(ERR_PATH_EMPTY));
    }
    if !path.is_absolute() {
        return Err(ConfigError::InvalidPath(ERR_PATH_NOT_ABSOLUTE));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ConfigError::InvalidPath(ERR_PATH_PARENT));
    }
    Ok(())
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        "{CORRUPT_FILE_PREFIX}{}-{}.json",
        now_secs(),
        process::id()
    ))
}

fn temp_path_for(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(
        "{name}.{}.{}{TEMP_FILE_SUFFIX}",
        process::id(),
        now_nanos()
    ))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "chiron-desktop-test-{tag}-{}-{}",
            process::id(),
            now_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join(DEFAULT_CONFIG_FILE_NAME)
    }

    fn cleanup(path: &Path) {
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn atomic_save_round_trip() {
        let path = temp_path("roundtrip");
        let config = Config {
            api_base_url: "https://example.test".into(),
            request_timeout_secs: 12,
        };
        config.save_to(&path).unwrap();
        let loaded = Config::load_from_lookup(&path, |_| None).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        assert!(matches!(
            config.save_to(Path::new(DEFAULT_CONFIG_FILE_NAME)),
            Err(ConfigError::InvalidPath(_))
        ));
        cleanup(&path);
    }

    #[test]
    fn corrupt_config_is_backed_up() {
        let path = temp_path("corrupt");
        fs::write(&path, "{not valid json").unwrap();
        let loaded = Config::load_from_lookup(&path, |_| None).unwrap();
        assert_eq!(loaded, Config::default());
        let has_backup = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(CORRUPT_FILE_PREFIX)
            });
        assert!(has_backup);
        cleanup(&path);
    }

    #[test]
    fn env_overrides_are_validated() {
        let mut config = Config::default();
        config
            .apply_env_lookup(|key| match key {
                API_BASE_URL_ENV => Some("https://example.test".into()),
                REQUEST_TIMEOUT_ENV => Some("45".into()),
                _ => None,
            })
            .unwrap();
        assert_eq!(config.api_base_url, "https://example.test");
        assert_eq!(config.request_timeout_secs, 45);
        let err = Config::default()
            .apply_env_lookup(|key| match key {
                REQUEST_TIMEOUT_ENV => Some("nope".into()),
                _ => None,
            })
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidEnv { .. }));
        let err = Config::default()
            .apply_env_lookup(|key| match key {
                API_BASE_URL_ENV => Some("ftp://example.test".into()),
                _ => None,
            })
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidBaseUrl));
        let err = Config::default()
            .apply_env_lookup(|key| match key {
                REQUEST_TIMEOUT_ENV => Some("601".into()),
                _ => None,
            })
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidTimeout));
        let mut untouched = Config::default();
        untouched
            .apply_env_lookup(|key| match key {
                API_BASE_URL_ENV => Some("  ".into()),
                REQUEST_TIMEOUT_ENV => Some(String::new()),
                _ => None,
            })
            .unwrap();
        assert_eq!(untouched, Config::default());
    }

    #[test]
    fn rejects_unsafe_paths_and_urls() {
        let traversal = env::temp_dir().join("..").join("evil.json");
        assert!(matches!(
            Config::load_from_lookup(&traversal, |_| None),
            Err(ConfigError::InvalidPath(_))
        ));
        assert!(matches!(
            Config::load_from_lookup(Path::new(DEFAULT_CONFIG_FILE_NAME), |_| None),
            Err(ConfigError::InvalidPath(_))
        ));
        let bad = Config {
            api_base_url: "ftp://example.test".into(),
            ..Config::default()
        };
        assert!(matches!(bad.validate(), Err(ConfigError::InvalidBaseUrl)));
    }

    #[test]
    fn data_dir_is_derived_from_config_path() {
        let root = env::temp_dir().join(format!(
            "chiron-desktop-data-dir-{}-{}",
            process::id(),
            now_nanos()
        ));
        let config_path = root.join("profile").join(DEFAULT_CONFIG_FILE_NAME);
        let data_dir = Config::data_dir_for(&config_path).unwrap();
        assert_eq!(data_dir, root.join("profile"));
        assert!(matches!(
            Config::data_dir_for(Path::new(DEFAULT_CONFIG_FILE_NAME)),
            Err(ConfigError::InvalidPath(_))
        ));
    }

    #[test]
    fn default_config_path_respects_data_dir_override() {
        let base = env::temp_dir().join("chiron-desktop-default-path");
        let override_dir = base.join("custom-data");
        let path = default_config_path_from_lookup(|key| match key {
            DATA_DIR_ENV => Some(override_dir.clone().into_os_string()),
            _ => None,
        });
        assert_eq!(path, override_dir.join(DEFAULT_CONFIG_FILE_NAME));

        let app_data = base.join("appdata");
        let path = default_config_path_from_lookup(|key| match key {
            APPDATA_ENV => Some(app_data.clone().into_os_string()),
            _ => None,
        });
        assert_eq!(
            path,
            app_data
                .join(APP_DATA_DIR_NAME)
                .join(DEFAULT_CONFIG_FILE_NAME)
        );

        let home = base.join("home");
        let path = default_config_path_from_lookup(|key| match key {
            HOME_ENV => Some(home.clone().into_os_string()),
            _ => None,
        });
        assert_eq!(
            path,
            home.join(APP_DATA_DIR_NAME).join(DEFAULT_CONFIG_FILE_NAME)
        );

        let path = default_config_path_from_lookup(|key| match key {
            DATA_DIR_ENV => Some(OsString::new()),
            APPDATA_ENV => Some(app_data.clone().into_os_string()),
            _ => None,
        });
        assert_eq!(
            path,
            app_data
                .join(APP_DATA_DIR_NAME)
                .join(DEFAULT_CONFIG_FILE_NAME)
        );
    }
}
