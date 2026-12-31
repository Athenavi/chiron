use std::{
    env,
    ffi::OsString,
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

use chiron_client::ClientConfig;
use chiron_platform::PlatformError;
use chiron_platform::hotkey::{DEFAULT_FOCUS_CHAT, DEFAULT_QUICK_ASK, Hotkey};
use chiron_platform::paths;
use chiron_platform::secret::validate_secret_key;
use chiron_platform::url_policy::{UrlPolicy, is_loopback_host};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const APP_NAME: &str = "Chiron";
pub const DEFAULT_CONFIG_FILE_NAME: &str = "config.json";
pub const APP_DATA_DIR_NAME: &str = "Chiron";
/// New Rust desktop data namespace. The legacy Electron app used
/// `%APPDATA%\Chiron` directly (including a `config.json`); keeping the v2
/// namespace separate prevents the two applications from overwriting each
/// other's settings. Legacy data is never read, migrated, or deleted.
pub const APP_DATA_DIR_VERSION: &str = "v2";
pub const CONFIG_SCHEMA_VERSION: u32 = 2;
pub const LEGACY_CONFIG_SCHEMA_VERSION: u32 = 1;

pub const CONFIG_PATH_ENV: &str = "CHIRON_CONFIG_PATH";
pub const DATA_DIR_ENV: &str = "CHIRON_DATA_DIR";

/// Legacy product environment variables. They are accepted for one transition
/// window with an explicit warning; they are never required and never persisted
/// as their environment provenance.
pub const API_BASE_URL_ENV: &str = "CHIRON_API_BASE_URL";
pub const REQUEST_TIMEOUT_ENV: &str = "CHIRON_REQUEST_TIMEOUT_SECS";
pub const OPENAI_MODEL_ENV: &str = "CHIRON_OPENAI_MODEL";
pub const OPENAI_BASE_URL_ENV: &str = "CHIRON_OPENAI_BASE_URL";
pub const OPENAI_CONNECT_TIMEOUT_ENV: &str = "CHIRON_OPENAI_CONNECT_TIMEOUT_SECS";
pub const OPENAI_RESPONSE_TIMEOUT_ENV: &str = "CHIRON_OPENAI_RESPONSE_TIMEOUT_SECS";
pub const OPENAI_IDLE_TIMEOUT_ENV: &str = "CHIRON_OPENAI_IDLE_TIMEOUT_SECS";
pub const WORKSPACE_ROOT_ENV: &str = "CHIRON_WORKSPACE_ROOT";
pub const MARKET_INDEX_ENV: &str = "CHIRON_GATEWAY_MARKET_INDEX";
pub const MEDIA_ROOT_ENV: &str = "CHIRON_GATEWAY_MEDIA_ROOT";

pub const APPDATA_ENV: &str = "APPDATA";
pub const HOME_ENV: &str = "HOME";
pub const LOG_DIR_NAME: &str = "logs";
pub const LOG_FILE_NAME: &str = "chiron-desktop.log";
pub const STARTUP_FAILURE_LOG_FILE_NAME: &str = "startup.log";

pub const LEGACY_DEFAULT_API_BASE_URL: &str = "http://127.0.0.1:8000";
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 30;
pub const MIN_REQUEST_TIMEOUT_SECS: u64 = 1;
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = 600;

pub const DEFAULT_READY_TIMEOUT_SECS: u64 = 10;
pub const MIN_READY_TIMEOUT_SECS: u64 = 1;
pub const MAX_READY_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECS: u64 = 5;
pub const MIN_SHUTDOWN_TIMEOUT_SECS: u64 = 1;
pub const MAX_SHUTDOWN_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_RETRY_ATTEMPTS: u32 = 2;
pub const MIN_RETRY_ATTEMPTS: u32 = 1;
pub const MAX_RETRY_ATTEMPTS: u32 = 10;
pub const DEFAULT_RETRY_DELAY_MILLIS: u64 = 250;
pub const MAX_RETRY_DELAY_MILLIS: u64 = 5_000;

pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_AGENT_CONNECT_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_AGENT_RESPONSE_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_AGENT_IDLE_TIMEOUT_SECS: u64 = 120;
pub const MIN_AGENT_TIMEOUT_SECS: u64 = 1;
pub const MAX_AGENT_TIMEOUT_SECS: u64 = 86_400;
pub const DEPLOYMENT_PATH_MAX_BYTES: usize = 4096;

pub const ERR_PATH_EMPTY: &str = "config path is empty";
pub const ERR_PATH_NOT_ABSOLUTE: &str = "config path must be absolute";
pub const ERR_PATH_PARENT: &str = "config path must not contain '..'";
pub const ERR_PATH_NO_FILE: &str = "config path must name a file";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionMode {
    #[default]
    Local,
    Remote,
}

/// 桌面连接配置槽。
///
/// `Local` 连接内嵌回环网关；因此 local 模式下 `api_url` 必须为空、
/// `allow_insecure` 必须为 false。`Remote` 连接显式配置的服务器 URL；
/// 非回环明文 HTTP 必须显式设置 `allow_insecure=true`，失败时不会回退本地。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectionSettings {
    pub mode: ConnectionMode,
    /// 仅远程模式使用；必须是带 host 的绝对 http(s) URL，且不得包含 userinfo、query、fragment。
    pub api_url: Option<String>,
    /// 仅允许“远程模式 + 明文 http”的显式选择。生产远程应使用 HTTPS 和受信任证书。
    pub allow_insecure: bool,
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            mode: ConnectionMode::Local,
            api_url: None,
            allow_insecure: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StartupSettings {
    /// 每次等待内嵌网关就绪的上限（秒）。
    pub ready_timeout_secs: u64,
    /// 退出时等待服务线程结束的上限（秒）；超时后不再阻塞 join。
    pub shutdown_timeout_secs: u64,
    /// 就绪等待的总尝试次数；仅对超时重试，对明确的启动失败立即返回。
    pub retry_attempts: u32,
    /// 就绪等待重试间隔（毫秒）。
    pub retry_delay_millis: u64,
}

impl Default for StartupSettings {
    fn default() -> Self {
        Self {
            ready_timeout_secs: DEFAULT_READY_TIMEOUT_SECS,
            shutdown_timeout_secs: DEFAULT_SHUTDOWN_TIMEOUT_SECS,
            retry_attempts: DEFAULT_RETRY_ATTEMPTS,
            retry_delay_millis: DEFAULT_RETRY_DELAY_MILLIS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingSettings {
    pub level: LogLevel,
    /// 默认启用；设为 false 时只保留 stderr，且 file_path 必须为空。
    pub file_enabled: bool,
    /// 为空时使用 `<data_dir>/logs/chiron-desktop.log`；非空必须是绝对文件路径。
    pub file_path: Option<PathBuf>,
}

impl Default for LoggingSettings {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
            file_enabled: true,
            file_path: None,
        }
    }
}

impl LoggingSettings {
    /// 生效的日志文件路径；没有启用文件日志时返回 `None`。
    pub fn effective_file_path(&self, data_dir: &Path) -> Option<PathBuf> {
        if !self.file_enabled {
            return None;
        }
        Some(
            self.file_path
                .clone()
                .unwrap_or_else(|| data_dir.join(LOG_DIR_NAME).join(LOG_FILE_NAME)),
        )
    }
}

/// 旧的进程内 OpenAI-compatible 回退 Provider 配置。
///
/// 这**不是**网关数据库中的默认 Provider，也不是对 `model_providers` 表的替代。
/// 仅当数据库没有启用的默认 Provider 时，桌面历史上注入的该 Provider 才可能被
/// 网关使用。它保留给尚未迁移到注册表的旧部署；`credential_ref` 指向 DPAPI
/// 秘密存储中的条目，配置文件本身永远不承载 API key。API key 仍可经旧的
/// `CHIRON_OPENAI_API_KEY` 仅作为首次导入/过渡来源，并会明确记录警告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderFallbackSettings {
    pub enabled: bool,
    /// 启用时必须是非空模型名；未启用时允许为空，便于预先准备配置。
    pub model: Option<String>,
    /// 模型端点；采用与客户端相同的安全策略：HTTPS，或回环 HTTP（`ClientConfig::new`）。
    pub base_url: String,
    /// DPAPI secret key（不是秘密值）；为空时只能临时使用旧环境变量。
    pub credential_ref: Option<String>,
    pub connect_timeout_secs: u64,
    pub response_timeout_secs: u64,
    pub idle_timeout_secs: u64,
}

impl Default for ProviderFallbackSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            model: None,
            base_url: DEFAULT_OPENAI_BASE_URL.to_owned(),
            credential_ref: None,
            connect_timeout_secs: DEFAULT_AGENT_CONNECT_TIMEOUT_SECS,
            response_timeout_secs: DEFAULT_AGENT_RESPONSE_TIMEOUT_SECS,
            idle_timeout_secs: DEFAULT_AGENT_IDLE_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeploymentSettings {
    /// 部署级 Market 索引路径（管理员配置）；必须为绝对路径且不超过 4096 字节。
    pub market_index_path: Option<PathBuf>,
    /// 部署级 Media 根目录（管理员配置）；必须为绝对路径且不超过 4096 字节。
    pub media_root_path: Option<PathBuf>,
}

/// 全局快捷键配置。
///
/// `enabled=false` 时不注册任何快捷键；某个字段为空字符串时只禁用该入口。
/// 快捷键规格使用 [`chiron_platform::hotkey::Hotkey`] 的显式语法，例如
/// `Ctrl+Shift+Space`。无效规格在加载配置时就报错，不会静默回退到其他组合。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HotkeySettings {
    pub enabled: bool,
    pub focus_chat: String,
    pub quick_ask: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            focus_chat: DEFAULT_FOCUS_CHAT.to_owned(),
            quick_ask: DEFAULT_QUICK_ASK.to_owned(),
        }
    }
}

impl HotkeySettings {
    /// 解析并校验 `focus_chat`；空白表示禁用该入口。
    pub fn parsed_focus_chat(&self) -> Result<Option<Hotkey>, ConfigError> {
        parse_optional_hotkey("hotkeys.focus_chat", &self.focus_chat)
    }

    /// 解析并校验 `quick_ask`；空白表示禁用该入口。
    pub fn parsed_quick_ask(&self) -> Result<Option<Hotkey>, ConfigError> {
        parse_optional_hotkey("hotkeys.quick_ask", &self.quick_ask)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !self.enabled {
            // A disabled shortcut block must never block startup, even if it still carries an
            // old or hand-edited specification.
            return Ok(());
        }
        let focus = self.parsed_focus_chat()?;
        let quick_ask = self.parsed_quick_ask()?;
        if focus.is_some() && focus == quick_ask {
            return Err(invalid(
                "hotkeys.quick_ask",
                "must differ from hotkeys.focus_chat when both are enabled".to_owned(),
            ));
        }
        Ok(())
    }
}

fn parse_optional_hotkey(field: &'static str, raw: &str) -> Result<Option<Hotkey>, ConfigError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    Hotkey::parse(raw)
        .map(Some)
        .map_err(|error| invalid(field, format!("is not a valid hotkey: {error}")))
}

/// 类型化的 `config.json` schema v2。
///
/// 数据根和配置路径不是该结构中的字段：数据根由配置文件所在目录派生，配置
/// 路径由启动引导决定；若把它们写进同一个文件会形成循环定位或第二份权威。
/// 启动引导与派生关系由 [`ConfigPaths`] 负责。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DesktopSettings {
    pub version: u32,
    pub request_timeout_secs: u64,
    pub connection: ConnectionSettings,
    pub startup: StartupSettings,
    pub logging: LoggingSettings,
    pub provider_fallback: ProviderFallbackSettings,
    /// 为空时使用 `<data_dir>/workspace`。非空必须是安全的绝对目录路径。
    pub workspace_root: Option<PathBuf>,
    pub deployment: DeploymentSettings,
    pub hotkeys: HotkeySettings,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            version: CONFIG_SCHEMA_VERSION,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            connection: ConnectionSettings::default(),
            startup: StartupSettings::default(),
            logging: LoggingSettings::default(),
            provider_fallback: ProviderFallbackSettings::default(),
            workspace_root: None,
            deployment: DeploymentSettings::default(),
            hotkeys: HotkeySettings::default(),
        }
    }
}

/// 配置路径与由它派生的数据根（SQLite、锁、日志、工作区、DPAPI secrets 的父目录）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
}

impl ConfigPaths {
    /// 从进程环境解析启动引导；仅 `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR` 参与，
    /// 优先级为 `CHIRON_CONFIG_PATH` > `CHIRON_DATA_DIR` > `APPDATA` > `HOME` > 临时目录。
    pub fn resolve() -> Result<Self, ConfigError> {
        Self::resolve_from_lookup(|key| env::var_os(key))
    }

    pub fn resolve_from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<OsString>,
    {
        let config_path = if let Some(raw) =
            lookup(CONFIG_PATH_ENV).filter(|value| !is_blank_os(value))
        {
            PathBuf::from(raw)
        } else if let Some(data_dir) = lookup(DATA_DIR_ENV).filter(|value| !is_blank_os(value)) {
            PathBuf::from(data_dir).join(DEFAULT_CONFIG_FILE_NAME)
        } else {
            let base = lookup(APPDATA_ENV)
                .filter(|value| !is_blank_os(value))
                .or_else(|| lookup(HOME_ENV).filter(|value| !is_blank_os(value)))
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir);
            base.join(APP_DATA_DIR_NAME)
                .join(APP_DATA_DIR_VERSION)
                .join(DEFAULT_CONFIG_FILE_NAME)
        };
        Self::from_config_path(config_path)
    }

    /// 由显式配置文件路径派生数据根；配置的父目录就是数据根。
    pub fn from_config_path(config_path: PathBuf) -> Result<Self, ConfigError> {
        validate_config_path(&config_path)?;
        let data_dir = config_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .ok_or(ConfigError::InvalidPath(ERR_PATH_EMPTY))?;
        Ok(Self {
            config_path,
            data_dir,
        })
    }
}

/// 加载结果：设置、派生路径、可展示的警告以及是否需要把旧格式/恢复后的默认值
/// 原子写回为 v2。环境 override 生效时不会自动写回，以免把临时覆盖固化成文件。
#[derive(Debug, Clone)]
pub struct LoadedDesktopConfig {
    pub settings: DesktopSettings,
    pub paths: ConfigPaths,
    pub warnings: Vec<String>,
    pub migrated_from_schema: Option<u32>,
    pub recovered_from_corrupt: Option<PathBuf>,
    pub needs_persist: bool,
}

impl LoadedDesktopConfig {
    /// 如果配置来自旧版本、损坏恢复或不存在，就原子写出当前 v2。
    /// 返回是否实际发生写入。任何写入错误原样返回，不破坏原文件。
    pub fn persist_if_needed(&mut self) -> Result<bool, ConfigError> {
        if !self.needs_persist {
            return Ok(false);
        }
        self.settings.save_to(&self.paths.config_path)?;
        self.needs_persist = false;
        Ok(true)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("config schema error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported config version {0}; this build supports version {CONFIG_SCHEMA_VERSION}")]
    UnsupportedVersion(u32),
    #[error("invalid config field '{field}': {reason}")]
    InvalidSetting { field: &'static str, reason: String },
    #[error("invalid legacy environment variable {key}: {reason}")]
    InvalidEnv { key: &'static str, reason: String },
    #[error("settings are invalid after applying legacy environment override(s) {keys}: {reason}")]
    InvalidLegacyOverrides { keys: String, reason: String },
    #[error("invalid config path: {0}")]
    InvalidPath(&'static str),
    #[error("platform error: {0}")]
    Platform(#[from] PlatformError),
}

impl DesktopSettings {
    /// 从已解析路径加载；`lookup` 只用于兼容旧产品环境变量，便于测试注入。
    pub fn load_from_path<F>(
        paths: &ConfigPaths,
        lookup: F,
    ) -> Result<LoadedDesktopConfig, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        validate_config_path(&paths.config_path)?;
        if paths.data_dir.as_os_str().is_empty() {
            return Err(ConfigError::InvalidPath(ERR_PATH_EMPTY));
        }

        let mut warnings = Vec::new();
        let mut migrated_from_schema = None;
        let mut recovered_from_corrupt = None;
        let mut needs_persist = false;

        let mut settings = match fs::read(&paths.config_path) {
            Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
                Ok(value) => {
                    let (settings, migrated, legacy_notes) = parse_config_value(value)?;
                    if migrated {
                        migrated_from_schema = Some(LEGACY_CONFIG_SCHEMA_VERSION);
                        needs_persist = true;
                        warnings.push(format!(
                            "legacy config schema is being migrated in memory to version {CONFIG_SCHEMA_VERSION}"
                        ));
                        for note in legacy_notes {
                            warnings.push(format!("legacy config migration: {note}"));
                        }
                    }
                    settings
                }
                Err(error) => {
                    let backup = paths::backup_corrupt(&paths.config_path)?;
                    warnings.push(format!(
                        "config was not valid JSON ({error}); moved to {} and defaults were loaded",
                        backup.display()
                    ));
                    recovered_from_corrupt = Some(backup);
                    needs_persist = true;
                    DesktopSettings::default()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                needs_persist = true;
                DesktopSettings::default()
            }
            Err(error) => return Err(ConfigError::Io(error)),
        };

        let env_override_keys = apply_legacy_env_overrides(&mut settings, &lookup, &mut warnings)?;
        let env_overrides_applied = !env_override_keys.is_empty();
        if env_overrides_applied {
            if needs_persist {
                warnings.push(
                    "auto-writing schema v2 is deferred while legacy environment overrides are active"
                        .to_owned(),
                );
            }
            needs_persist = false;
        }
        if let Err(error) = settings.validate() {
            if env_overrides_applied {
                return Err(ConfigError::InvalidLegacyOverrides {
                    keys: env_override_keys.join(", "),
                    reason: error.to_string(),
                });
            }
            return Err(error);
        }

        Ok(LoadedDesktopConfig {
            settings,
            paths: paths.clone(),
            warnings,
            migrated_from_schema,
            recovered_from_corrupt,
            needs_persist,
        })
    }

    /// 检查设置在当前构建中是否可执行。Remote 槽可保存/校验，但本构建没有远程
    /// HTTP 客户端运行时，因此必须在启动时明确拒绝，而不是退回本地。
    pub fn ensure_runtime_supported(&self) -> Result<(), ConfigError> {
        match self.connection.mode {
            ConnectionMode::Local => Ok(()),
            ConnectionMode::Remote => Ok(()),
        }
    }

    /// 对齐字段与交叉字段校验；不访问文件系统或网络。
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != CONFIG_SCHEMA_VERSION {
            return Err(invalid(
                "version",
                format!("must be {CONFIG_SCHEMA_VERSION}"),
            ));
        }
        ensure_range(
            "request_timeout_secs",
            self.request_timeout_secs,
            MIN_REQUEST_TIMEOUT_SECS,
            MAX_REQUEST_TIMEOUT_SECS,
        )?;

        self.validate_connection()?;

        ensure_range(
            "startup.ready_timeout_secs",
            self.startup.ready_timeout_secs,
            MIN_READY_TIMEOUT_SECS,
            MAX_READY_TIMEOUT_SECS,
        )?;
        ensure_range(
            "startup.shutdown_timeout_secs",
            self.startup.shutdown_timeout_secs,
            MIN_SHUTDOWN_TIMEOUT_SECS,
            MAX_SHUTDOWN_TIMEOUT_SECS,
        )?;
        if !(MIN_RETRY_ATTEMPTS..=MAX_RETRY_ATTEMPTS).contains(&self.startup.retry_attempts) {
            return Err(invalid(
                "startup.retry_attempts",
                format!("must be between {MIN_RETRY_ATTEMPTS} and {MAX_RETRY_ATTEMPTS}"),
            ));
        }
        if self.startup.retry_delay_millis > MAX_RETRY_DELAY_MILLIS {
            return Err(invalid(
                "startup.retry_delay_millis",
                format!("must be at most {MAX_RETRY_DELAY_MILLIS}"),
            ));
        }

        if let Some(path) = &self.logging.file_path {
            if !self.logging.file_enabled {
                return Err(invalid(
                    "logging.file_path",
                    "must be null when logging.file_enabled is false".to_owned(),
                ));
            }
            validate_file_path("logging.file_path", path)?;
        }

        self.validate_provider_fallback()?;

        if let Some(path) = &self.workspace_root {
            validate_directory_path("workspace_root", path)?;
            if path.file_name().is_none() || path.parent().is_none() {
                return Err(invalid(
                    "workspace_root",
                    "must not be a filesystem root".to_owned(),
                ));
            }
        }
        if let Some(path) = &self.deployment.market_index_path {
            validate_deployment_path("deployment.market_index_path", path)?;
        }
        if let Some(path) = &self.deployment.media_root_path {
            validate_deployment_path("deployment.media_root_path", path)?;
        }
        self.hotkeys.validate()?;
        Ok(())
    }

    fn validate_connection(&self) -> Result<(), ConfigError> {
        match self.connection.mode {
            ConnectionMode::Local => {
                if self.connection.api_url.is_some() {
                    return Err(invalid(
                        "connection.api_url",
                        "must be null in local mode; local mode always uses the embedded loopback gateway"
                            .to_owned(),
                    ));
                }
                if self.connection.allow_insecure {
                    return Err(invalid(
                        "connection.allow_insecure",
                        "must be false in local mode".to_owned(),
                    ));
                }
            }
            ConnectionMode::Remote => {
                let Some(raw) = &self.connection.api_url else {
                    return Err(invalid(
                        "connection.api_url",
                        "is required in remote mode".to_owned(),
                    ));
                };
                let scheme = validate_url_setting(
                    "connection.api_url",
                    raw,
                    self.connection.allow_insecure,
                )?;
                match (scheme.as_str(), self.connection.allow_insecure) {
                    ("http", false) => {
                        return Err(invalid(
                            "connection.api_url",
                            "plaintext http is rejected for remote mode unless connection.allow_insecure is explicitly true"
                                .to_owned(),
                        ));
                    }
                    ("https", true) => {
                        return Err(invalid(
                            "connection.allow_insecure",
                            "is only valid for a remote http URL; remove it for https".to_owned(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn validate_provider_fallback(&self) -> Result<(), ConfigError> {
        let provider = &self.provider_fallback;
        validate_url_setting("provider_fallback.base_url", &provider.base_url, false)?;
        if let Some(model) = &provider.model {
            if model.trim().is_empty() {
                return Err(invalid(
                    "provider_fallback.model",
                    "must not be blank".to_owned(),
                ));
            }
            if model.trim() != model {
                return Err(invalid(
                    "provider_fallback.model",
                    "must not have leading or trailing whitespace".to_owned(),
                ));
            }
        }
        if provider.enabled && provider.model.as_deref().is_none_or(str::is_empty) {
            return Err(invalid(
                "provider_fallback.model",
                "is required when provider_fallback.enabled is true".to_owned(),
            ));
        }
        if let Some(reference) = &provider.credential_ref {
            validate_secret_key(reference)
                .map_err(|error| invalid("provider_fallback.credential_ref", error.to_string()))?;
        }
        ensure_range(
            "provider_fallback.connect_timeout_secs",
            provider.connect_timeout_secs,
            MIN_AGENT_TIMEOUT_SECS,
            MAX_AGENT_TIMEOUT_SECS,
        )?;
        ensure_range(
            "provider_fallback.response_timeout_secs",
            provider.response_timeout_secs,
            MIN_AGENT_TIMEOUT_SECS,
            MAX_AGENT_TIMEOUT_SECS,
        )?;
        ensure_range(
            "provider_fallback.idle_timeout_secs",
            provider.idle_timeout_secs,
            MIN_AGENT_TIMEOUT_SECS,
            MAX_AGENT_TIMEOUT_SECS,
        )?;
        Ok(())
    }

    /// 原子写出 v2。调用方仍负责确保单实例/初始化顺序；本函数只做校验与写入。
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        validate_config_path(path)?;
        self.validate()?;
        let mut data = serde_json::to_vec_pretty(self)?;
        data.push(b'\n');
        paths::atomic_write(path, &data)?;
        Ok(())
    }
}

fn parse_config_value(value: Value) -> Result<(DesktopSettings, bool, Vec<String>), ConfigError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid("version", "config root must be a JSON object".to_owned()))?;
    let version = match object.get("version") {
        Some(raw) => Some(
            raw.as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| invalid("version", "must be a non-negative integer".to_owned()))?,
        ),
        None => None,
    };

    match version {
        Some(CONFIG_SCHEMA_VERSION) => {
            let settings: DesktopSettings = serde_json::from_value(value)?;
            Ok((settings, false, Vec::new()))
        }
        Some(LEGACY_CONFIG_SCHEMA_VERSION) | None => {
            if version.is_none() {
                let v2_only_fields: Vec<String> = object
                    .keys()
                    .filter(|key| {
                        matches!(
                            key.as_str(),
                            "connection"
                                | "startup"
                                | "logging"
                                | "provider_fallback"
                                | "workspace_root"
                                | "deployment"
                                | "hotkeys"
                        )
                    })
                    .cloned()
                    .collect();
                if !v2_only_fields.is_empty() {
                    return Err(invalid(
                        "version",
                        format!(
                            "missing schema version for v2 field(s): {}",
                            v2_only_fields.join(", ")
                        ),
                    ));
                }
            }
            let mut legacy_value = value;
            if let Some(legacy_object) = legacy_value.as_object_mut() {
                let unknown: Vec<String> = legacy_object
                    .keys()
                    .filter(|key| {
                        !matches!(
                            key.as_str(),
                            "version" | "api_base_url" | "request_timeout_secs"
                        )
                    })
                    .cloned()
                    .collect();
                legacy_object.remove("version");
                let legacy: LegacyConfigV1 = serde_json::from_value(legacy_value)?;
                let mut settings = DesktopSettings::default();
                let mut notes = Vec::new();
                if !unknown.is_empty() {
                    notes.push(format!("ignored field(s): {}", unknown.join(", ")));
                }
                if let Some(url) = legacy.api_base_url {
                    let url = url.trim();
                    if url.is_empty()
                        || url == LEGACY_DEFAULT_API_BASE_URL
                        || legacy_url_is_loopback(url)
                    {
                        notes.push(
                            "the old inert loopback/default api_base_url was dropped; the previous runtime ignored it and local mode always uses the embedded loopback gateway"
                                .to_owned(),
                        );
                    } else {
                        settings.connection.mode = ConnectionMode::Remote;
                        settings.connection.api_url = Some(url.to_owned());
                        notes.push(
                            "api_base_url was moved to connection.api_url with mode=remote; remote mode is not enabled in this build"
                                .to_owned(),
                        );
                    }
                }
                if let Some(timeout) = legacy.request_timeout_secs {
                    settings.request_timeout_secs = timeout;
                }
                return Ok((settings, true, notes));
            }
            unreachable!("config root was checked as object")
        }
        Some(other) => Err(ConfigError::UnsupportedVersion(other)),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LegacyConfigV1 {
    api_base_url: Option<String>,
    request_timeout_secs: Option<u64>,
}

fn apply_legacy_env_overrides<F>(
    settings: &mut DesktopSettings,
    lookup: &F,
    warnings: &mut Vec<String>,
) -> Result<Vec<&'static str>, ConfigError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut applied = Vec::new();
    let mut override_value = |key: &'static str| -> Option<String> {
        let value = legacy_env(lookup, key)?;
        applied.push(key);
        warnings.push(format!(
            "legacy environment override {key} is applied with highest priority; migrate it to config.json (schema {CONFIG_SCHEMA_VERSION})"
        ));
        Some(value)
    };

    if let Some(raw) = override_value(REQUEST_TIMEOUT_ENV) {
        settings.request_timeout_secs =
            raw.parse::<u64>().map_err(|_| ConfigError::InvalidEnv {
                key: REQUEST_TIMEOUT_ENV,
                reason: "must be an unsigned integer number of seconds".to_owned(),
            })?;
    }
    if let Some(raw) = override_value(API_BASE_URL_ENV) {
        settings.connection.mode = ConnectionMode::Remote;
        settings.connection.api_url = Some(raw);
    }

    let mut provider_override = false;
    if let Some(raw) = override_value(OPENAI_MODEL_ENV) {
        settings.provider_fallback.model = Some(raw);
        provider_override = true;
    }
    if let Some(raw) = override_value(OPENAI_BASE_URL_ENV) {
        settings.provider_fallback.base_url = raw;
        provider_override = true;
    }
    if let Some(raw) = override_value(OPENAI_CONNECT_TIMEOUT_ENV) {
        settings.provider_fallback.connect_timeout_secs =
            parse_split_timeout(OPENAI_CONNECT_TIMEOUT_ENV, &raw)?;
        provider_override = true;
    }
    if let Some(raw) = override_value(OPENAI_RESPONSE_TIMEOUT_ENV) {
        settings.provider_fallback.response_timeout_secs =
            parse_split_timeout(OPENAI_RESPONSE_TIMEOUT_ENV, &raw)?;
        provider_override = true;
    }
    if let Some(raw) = override_value(OPENAI_IDLE_TIMEOUT_ENV) {
        settings.provider_fallback.idle_timeout_secs =
            parse_split_timeout(OPENAI_IDLE_TIMEOUT_ENV, &raw)?;
        provider_override = true;
    }
    if provider_override {
        settings.provider_fallback.enabled = true;
    }

    if let Some(raw) = override_value(WORKSPACE_ROOT_ENV) {
        settings.workspace_root = Some(PathBuf::from(raw));
    }
    if let Some(raw) = override_value(MARKET_INDEX_ENV) {
        settings.deployment.market_index_path = Some(PathBuf::from(raw));
    }
    if let Some(raw) = override_value(MEDIA_ROOT_ENV) {
        settings.deployment.media_root_path = Some(PathBuf::from(raw));
    }

    drop(override_value);
    Ok(applied)
}

fn parse_split_timeout(key: &'static str, raw: &str) -> Result<u64, ConfigError> {
    let value = raw.parse::<u64>().map_err(|_| ConfigError::InvalidEnv {
        key,
        reason: "must be an unsigned integer number of seconds".to_owned(),
    })?;
    if !(MIN_AGENT_TIMEOUT_SECS..=MAX_AGENT_TIMEOUT_SECS).contains(&value) {
        return Err(ConfigError::InvalidEnv {
            key,
            reason: format!(
                "must be between {MIN_AGENT_TIMEOUT_SECS} and {MAX_AGENT_TIMEOUT_SECS} seconds"
            ),
        });
    }
    Ok(value)
}

fn legacy_env<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn validate_parameter(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(invalid(field, "must not be empty".to_owned()));
    }
    if !path.is_absolute() {
        return Err(invalid(field, "must be an absolute path".to_owned()));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid(field, "must not contain '..'".to_owned()));
    }
    Ok(())
}

fn validate_file_path(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    validate_parameter(field, path)?;
    if path.file_name().is_none() {
        return Err(invalid(field, "must name a file".to_owned()));
    }
    Ok(())
}

fn validate_directory_path(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    validate_parameter(field, path)?;
    if path.parent().is_none() || path.file_name().is_none() {
        return Err(invalid(field, "must not be a filesystem root".to_owned()));
    }
    Ok(())
}

fn validate_deployment_path(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    validate_directory_path(field, path)?;
    if path.to_string_lossy().len() > DEPLOYMENT_PATH_MAX_BYTES {
        return Err(invalid(
            field,
            format!("must be at most {DEPLOYMENT_PATH_MAX_BYTES} bytes"),
        ));
    }
    Ok(())
}

fn validate_url_setting(
    field: &'static str,
    raw: &str,
    allow_insecure: bool,
) -> Result<String, ConfigError> {
    if raw.is_empty() {
        return Err(invalid(field, "must not be empty".to_owned()));
    }
    if raw.trim() != raw {
        return Err(invalid(
            field,
            "must not have leading or trailing whitespace".to_owned(),
        ));
    }
    let parsed = UrlPolicy::default()
        .validate(raw)
        .map_err(|error| invalid(field, format!("URL policy rejected the value: {error}")))?;
    let validation = if allow_insecure {
        ClientConfig::new_allow_insecure(raw)
    } else {
        ClientConfig::new(raw)
    };
    validation.map_err(|error| {
        invalid(
            field,
            format!("client URL validation rejected the value: {error}"),
        )
    })?;
    Ok(parsed.scheme)
}

fn legacy_url_is_loopback(raw: &str) -> bool {
    UrlPolicy::default()
        .validate(raw)
        .is_ok_and(|base| is_loopback_host(&base.host))
}

fn invalid(field: &'static str, reason: String) -> ConfigError {
    ConfigError::InvalidSetting { field, reason }
}

fn ensure_range(field: &'static str, value: u64, min: u64, max: u64) -> Result<(), ConfigError> {
    if !(min..=max).contains(&value) {
        return Err(invalid(field, format!("must be between {min} and {max}")));
    }
    Ok(())
}

fn validate_config_path(path: &Path) -> Result<(), ConfigError> {
    if path.as_os_str().is_empty() {
        return Err(ConfigError::InvalidPath(ERR_PATH_EMPTY));
    }
    if !path.is_absolute() {
        return Err(ConfigError::InvalidPath(ERR_PATH_NOT_ABSOLUTE));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::InvalidPath(ERR_PATH_PARENT));
    }
    if path.file_name().is_none() {
        return Err(ConfigError::InvalidPath(ERR_PATH_NO_FILE));
    }
    Ok(())
}

fn is_blank_os(value: &OsString) -> bool {
    value.to_string_lossy().trim().is_empty()
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        })
    }
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;

    fn workspace_fixture(tag: &str) -> (tempfile::TempDir, ConfigPaths) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(tag).join(DEFAULT_CONFIG_FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let paths = ConfigPaths::from_config_path(path).unwrap();
        (dir, paths)
    }

    fn load_without_env(paths: &ConfigPaths) -> LoadedDesktopConfig {
        DesktopSettings::load_from_path(paths, |_| None).unwrap()
    }

    #[test]
    fn schema_v2_round_trip_is_atomic_and_carries_version() {
        let (_dir, paths) = workspace_fixture("roundtrip");
        let mut settings = DesktopSettings::default();
        settings.request_timeout_secs = 45;
        settings.startup.retry_attempts = 3;
        settings.logging.level = LogLevel::Debug;
        settings.provider_fallback.enabled = true;
        settings.provider_fallback.model = Some("gpt-test".to_owned());
        settings.save_to(&paths.config_path).unwrap();

        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_path).unwrap()).unwrap();
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["request_timeout_secs"], 45);
        assert_eq!(raw["startup"]["retry_attempts"], 3);
        assert_eq!(raw["provider_fallback"]["model"], "gpt-test");
        assert!(raw.get("data_dir").is_none());
        assert_eq!(
            fs::read_dir(paths.config_path.parent().unwrap())
                .unwrap()
                .count(),
            1
        );

        let loaded = load_without_env(&paths);
        assert_eq!(loaded.settings, settings);
        assert!(loaded.migrated_from_schema.is_none());
        assert!(!loaded.needs_persist);
    }

    #[test]
    fn missing_config_uses_defaults_and_persist_if_needed_creates_v2() {
        let (_dir, paths) = workspace_fixture("missing");
        let mut loaded = load_without_env(&paths);
        assert_eq!(loaded.settings, DesktopSettings::default());
        assert!(loaded.needs_persist);
        assert!(loaded.persist_if_needed().unwrap());
        assert!(!loaded.persist_if_needed().unwrap());
        let raw = fs::read_to_string(&paths.config_path).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["version"], 2);
    }

    #[test]
    fn legacy_v1_default_url_is_dropped_and_timeout_is_migrated() {
        let (_dir, paths) = workspace_fixture("legacy");
        fs::write(
            &paths.config_path,
            br#"{"api_base_url":"http://127.0.0.1:8000","request_timeout_secs":17}"#,
        )
        .unwrap();

        let loaded = load_without_env(&paths);
        assert_eq!(loaded.migrated_from_schema, Some(1));
        assert_eq!(loaded.settings.version, 2);
        assert_eq!(loaded.settings.request_timeout_secs, 17);
        assert_eq!(loaded.settings.connection.mode, ConnectionMode::Local);
        assert!(loaded.settings.connection.api_url.is_none());
        assert!(loaded.needs_persist);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("schema"))
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("api_base_url"))
        );
    }

    #[test]
    fn explicit_version_1_is_still_accepted_during_migration() {
        let (_dir, paths) = workspace_fixture("legacy-explicit-version");
        fs::write(
            &paths.config_path,
            br#"{"version":1,"request_timeout_secs":22}"#,
        )
        .unwrap();

        let loaded = load_without_env(&paths);
        assert_eq!(loaded.migrated_from_schema, Some(1));
        assert_eq!(loaded.settings.request_timeout_secs, 22);
        assert!(loaded.needs_persist);
    }

    #[test]
    fn legacy_v1_custom_url_becomes_remote_and_runtime_rejects_it() {
        let (_dir, paths) = workspace_fixture("legacy-custom");
        fs::write(
            &paths.config_path,
            br#"{"api_base_url":"https://gateway.example.test"}"#,
        )
        .unwrap();

        let loaded = load_without_env(&paths);
        assert_eq!(loaded.settings.connection.mode, ConnectionMode::Remote);
        assert_eq!(
            loaded.settings.connection.api_url.as_deref(),
            Some("https://gateway.example.test")
        );
        loaded
            .settings
            .ensure_runtime_supported()
            .expect("remote mode is supported");
    }

    #[test]
    fn legacy_v1_custom_loopback_url_is_dropped_with_a_migration_note() {
        let (_dir, paths) = workspace_fixture("legacy-custom-loopback");
        fs::write(
            &paths.config_path,
            br#"{"api_base_url":"http://127.0.0.1:9000"}"#,
        )
        .unwrap();

        let loaded = load_without_env(&paths);
        assert_eq!(loaded.settings.connection.mode, ConnectionMode::Local);
        assert!(loaded.settings.connection.api_url.is_none());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("api_base_url"))
        );
        assert!(loaded.settings.validate().is_ok());
    }

    #[test]
    fn legacy_v1_unknown_fields_are_reported_not_silently_reenabled() {
        let (_dir, paths) = workspace_fixture("legacy-unknown");
        fs::write(
            &paths.config_path,
            br#"{"api_base_url":"http://127.0.0.1:8000","old_flag":true}"#,
        )
        .unwrap();

        let loaded = load_without_env(&paths);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("old_flag"))
        );
        assert!(loaded.settings.validate().is_ok());
    }

    #[test]
    fn invalid_json_is_backed_up_and_safe_defaults_are_loaded() {
        let (_dir, paths) = workspace_fixture("corrupt");
        fs::write(&paths.config_path, b"{not valid json").unwrap();

        let mut loaded = load_without_env(&paths);
        assert_eq!(loaded.settings, DesktopSettings::default());
        let backup = loaded.recovered_from_corrupt.clone().unwrap();
        assert!(backup.is_file());
        assert!(
            backup
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("config.json.corrupt-")
        );
        assert!(!paths.config_path.exists());
        assert!(loaded.needs_persist);
        assert!(loaded.persist_if_needed().unwrap());
        assert!(paths.config_path.is_file());
    }

    #[test]
    fn non_utf8_config_is_also_backed_up_as_corrupt() {
        let (_dir, paths) = workspace_fixture("corrupt-bytes");
        fs::write(&paths.config_path, [0xff, 0xfe, 0x00, 0x01]).unwrap();

        let mut loaded = load_without_env(&paths);
        assert_eq!(loaded.settings, DesktopSettings::default());
        let backup = loaded.recovered_from_corrupt.clone().unwrap();
        assert!(backup.is_file());
        assert!(!paths.config_path.exists());
        assert!(loaded.persist_if_needed().unwrap());
        assert!(paths.config_path.is_file());
    }

    #[test]
    fn unsupported_versions_and_schema_errors_do_not_silently_reset_the_file() {
        let (_dir, paths) = workspace_fixture("unsupported");
        fs::write(&paths.config_path, br#"{"version":3}"#).unwrap();
        let error = DesktopSettings::load_from_path(&paths, |_| None).unwrap_err();
        assert!(matches!(error, ConfigError::UnsupportedVersion(3)));
        assert!(paths.config_path.is_file());

        fs::write(&paths.config_path, br#"{"version":2,"unknown":true}"#).unwrap();
        let error = DesktopSettings::load_from_path(&paths, |_| None).unwrap_err();
        assert!(matches!(error, ConfigError::Json(_)));
        assert!(paths.config_path.is_file());
    }

    #[test]
    fn remote_slot_validates_but_requires_explicit_http_opt_in() {
        let mut settings = DesktopSettings::default();
        settings.connection.mode = ConnectionMode::Remote;
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "connection.api_url",
                ..
            })
        ));

        settings.connection.api_url = Some("http://gateway.example.test".to_owned());
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "connection.api_url",
                ..
            })
        ));
        settings.connection.allow_insecure = true;
        settings.validate().unwrap();
        settings
            .ensure_runtime_supported()
            .expect("remote mode is supported with explicit insecure opt-in");

        settings.connection.api_url = Some("https://gateway.example.test".to_owned());
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "connection.allow_insecure",
                ..
            })
        ));

        settings.connection.api_url = Some("https://user:pass@gateway.example.test".to_owned());
        settings.connection.allow_insecure = false;
        assert!(settings.validate().is_err());
        settings.connection.api_url = Some("https://169.254.169.254".to_owned());
        assert!(settings.validate().is_err());
    }

    #[test]
    fn local_slot_rejects_dead_remote_values() {
        let mut settings = DesktopSettings::default();
        settings.connection.api_url = Some("https://gateway.example.test".to_owned());
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "connection.api_url",
                ..
            })
        ));
        settings.connection.api_url = None;
        settings.connection.allow_insecure = true;
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "connection.allow_insecure",
                ..
            })
        ));
    }

    #[test]
    fn field_bounds_and_paths_are_validated() {
        let mut settings = DesktopSettings::default();
        settings.request_timeout_secs = MAX_REQUEST_TIMEOUT_SECS + 1;
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.startup.ready_timeout_secs = 0;
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.startup.shutdown_timeout_secs = MAX_SHUTDOWN_TIMEOUT_SECS + 1;
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.startup.retry_attempts = 0;
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.logging.file_enabled = false;
        settings.logging.file_path = Some(env::temp_dir().join("not-allowed.log"));
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.workspace_root = Some(PathBuf::from("relative/workspace"));
        assert!(settings.validate().is_err());

        let mut settings = DesktopSettings::default();
        settings.deployment.media_root_path = Some(PathBuf::from("relative/media"));
        assert!(settings.validate().is_err());
    }

    #[test]
    fn provider_fallback_validation_keeps_secrets_out_of_config() {
        let mut settings = DesktopSettings::default();
        settings.provider_fallback.enabled = true;
        assert!(settings.validate().is_err());
        settings.provider_fallback.model = Some("gpt-test".to_owned());
        settings.provider_fallback.credential_ref = Some("provider.fallback".to_owned());
        settings.validate().unwrap();

        let serialized = serde_json::to_string(&settings).unwrap();
        assert!(!serialized.contains("api_key"));
        assert!(!serialized.contains("sk-"));

        settings.provider_fallback.base_url = "http://llm.example.test/v1".to_owned();
        assert!(settings.validate().is_err());
        settings.provider_fallback.base_url = "http://127.0.0.1:11434/v1".to_owned();
        settings.validate().unwrap();
        settings.provider_fallback.base_url = DEFAULT_OPENAI_BASE_URL.to_owned();

        settings.provider_fallback.credential_ref = Some("../escape".to_owned());
        assert!(settings.validate().is_err());
        settings.provider_fallback.credential_ref = None;
        settings.provider_fallback.connect_timeout_secs = 0;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn legacy_env_overrides_are_applied_with_warnings_and_not_persisted() {
        let (_dir, paths) = workspace_fixture("legacy-env");
        let workspace = env::temp_dir().join("chiron-config-workspace");
        let market = env::temp_dir().join("chiron-config-market.json");
        let media = env::temp_dir().join("chiron-config-media");
        let loaded = DesktopSettings::load_from_path(&paths, |key| match key {
            REQUEST_TIMEOUT_ENV => Some("45".to_owned()),
            API_BASE_URL_ENV => Some("https://gateway.example.test".to_owned()),
            OPENAI_MODEL_ENV => Some("gpt-test".to_owned()),
            OPENAI_BASE_URL_ENV => Some("https://llm.example.test/v1".to_owned()),
            OPENAI_CONNECT_TIMEOUT_ENV => Some("3".to_owned()),
            OPENAI_RESPONSE_TIMEOUT_ENV => Some("44".to_owned()),
            OPENAI_IDLE_TIMEOUT_ENV => Some("91".to_owned()),
            WORKSPACE_ROOT_ENV => Some(workspace.to_string_lossy().into_owned()),
            MARKET_INDEX_ENV => Some(market.to_string_lossy().into_owned()),
            MEDIA_ROOT_ENV => Some(media.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();

        let settings = &loaded.settings;
        assert_eq!(settings.request_timeout_secs, 45);
        assert_eq!(settings.connection.mode, ConnectionMode::Remote);
        assert_eq!(
            settings.connection.api_url.as_deref(),
            Some("https://gateway.example.test")
        );
        assert!(settings.provider_fallback.enabled);
        assert_eq!(
            settings.provider_fallback.model.as_deref(),
            Some("gpt-test")
        );
        assert_eq!(
            settings.provider_fallback.base_url,
            "https://llm.example.test/v1"
        );
        assert_eq!(settings.provider_fallback.connect_timeout_secs, 3);
        assert_eq!(settings.provider_fallback.response_timeout_secs, 44);
        assert_eq!(settings.provider_fallback.idle_timeout_secs, 91);
        assert_eq!(
            settings.workspace_root.as_deref(),
            Some(workspace.as_path())
        );
        assert_eq!(
            settings.deployment.market_index_path.as_deref(),
            Some(market.as_path())
        );
        assert_eq!(
            settings.deployment.media_root_path.as_deref(),
            Some(media.as_path())
        );
        assert!(!loaded.needs_persist);
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains(REQUEST_TIMEOUT_ENV))
        );
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains(OPENAI_MODEL_ENV))
        );
    }

    #[test]
    fn invalid_legacy_env_reports_the_key_without_echoing_a_value() {
        let (_dir, paths) = workspace_fixture("legacy-env-invalid");
        let error = DesktopSettings::load_from_path(&paths, |key| {
            (key == OPENAI_CONNECT_TIMEOUT_ENV).then(|| "not-a-timeout".to_owned())
        })
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains(OPENAI_CONNECT_TIMEOUT_ENV));
        assert!(!message.contains("not-a-timeout"));

        let error = DesktopSettings::load_from_path(&paths, |key| {
            (key == API_BASE_URL_ENV).then(|| "https://user:do-not-log@example.test".to_owned())
        })
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains(API_BASE_URL_ENV));
        assert!(!message.contains("do-not-log"));
    }

    #[test]
    fn config_paths_are_bootstrap_only_and_preserve_the_data_dir_relation() {
        let base = env::temp_dir().join("chiron-config-paths");
        let config_path = base.join("profile").join(DEFAULT_CONFIG_FILE_NAME);
        let paths = ConfigPaths::resolve_from_lookup(|key| match key {
            CONFIG_PATH_ENV => Some(config_path.clone().into_os_string()),
            DATA_DIR_ENV => Some(base.join("ignored").into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.config_path, config_path);
        assert_eq!(paths.data_dir, base.join("profile"));

        let data_dir = base.join("data");
        let paths = ConfigPaths::resolve_from_lookup(|key| match key {
            DATA_DIR_ENV => Some(data_dir.clone().into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(paths.config_path, data_dir.join(DEFAULT_CONFIG_FILE_NAME));
        assert_eq!(paths.data_dir, data_dir);

        let app_data = base.join("appdata");
        let paths = ConfigPaths::resolve_from_lookup(|key| match key {
            APPDATA_ENV => Some(app_data.clone().into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            paths.config_path,
            app_data
                .join(APP_DATA_DIR_NAME)
                .join(APP_DATA_DIR_VERSION)
                .join(DEFAULT_CONFIG_FILE_NAME)
        );
        assert_eq!(
            paths.data_dir,
            app_data.join(APP_DATA_DIR_NAME).join(APP_DATA_DIR_VERSION)
        );
        assert_ne!(
            paths.config_path,
            app_data
                .join(APP_DATA_DIR_NAME)
                .join(DEFAULT_CONFIG_FILE_NAME)
        );

        let paths = ConfigPaths::resolve_from_lookup(|key| match key {
            APPDATA_ENV => Some(OsString::new()),
            HOME_ENV => Some(base.join("home").into_os_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            paths.data_dir,
            base.join("home")
                .join(APP_DATA_DIR_NAME)
                .join(APP_DATA_DIR_VERSION)
        );
        assert!(matches!(
            ConfigPaths::resolve_from_lookup(|key| {
                (key == CONFIG_PATH_ENV).then(|| OsString::from("relative.json"))
            }),
            Err(ConfigError::InvalidPath(ERR_PATH_NOT_ABSOLUTE))
        ));
    }

    #[test]
    fn logging_path_defaults_under_data_dir() {
        let settings = DesktopSettings::default();
        let data_dir = Path::new("C:\\profile-fake").to_path_buf();
        assert_eq!(
            settings.logging.effective_file_path(&data_dir),
            Some(data_dir.join(LOG_DIR_NAME).join(LOG_FILE_NAME))
        );
        let mut logging = settings.logging.clone();
        logging.file_path = Some(env::temp_dir().join("custom-chiron.log"));
        assert_eq!(
            logging.effective_file_path(&data_dir),
            logging.file_path.clone()
        );
        logging.file_enabled = false;
        assert!(logging.effective_file_path(&data_dir).is_none());
    }

    #[test]
    fn hotkeys_default_to_focus_chat_and_quick_ask() {
        let settings = DesktopSettings::default();
        assert!(settings.hotkeys.enabled);
        assert_eq!(
            settings
                .hotkeys
                .parsed_focus_chat()
                .unwrap()
                .unwrap()
                .to_string(),
            "Ctrl+Shift+Space"
        );
        assert_eq!(
            settings
                .hotkeys
                .parsed_quick_ask()
                .unwrap()
                .unwrap()
                .to_string(),
            "Ctrl+Shift+Q"
        );
        settings.validate().unwrap();
    }

    #[test]
    fn older_v2_config_without_hotkeys_gets_the_defaults() {
        let (_dir, paths) = workspace_fixture("hotkeys-missing");
        fs::write(&paths.config_path, br#"{"version":2}"#).unwrap();
        let loaded = load_without_env(&paths);
        assert_eq!(loaded.settings.hotkeys, HotkeySettings::default());
        assert!(!loaded.needs_persist);
    }

    #[test]
    fn hotkeys_can_be_configured_disabled_or_blanked_per_entry() {
        let (_dir, paths) = workspace_fixture("hotkeys-custom");
        fs::write(
            &paths.config_path,
            br#"{"version":2,"hotkeys":{"enabled":true,"focus_chat":" Alt + Shift + C ","quick_ask":"Ctrl+Alt+Q"}}"#,
        )
        .unwrap();
        let loaded = load_without_env(&paths);
        assert_eq!(
            loaded
                .settings
                .hotkeys
                .parsed_focus_chat()
                .unwrap()
                .unwrap()
                .to_string(),
            "Alt+Shift+C"
        );
        assert_eq!(
            loaded
                .settings
                .hotkeys
                .parsed_quick_ask()
                .unwrap()
                .unwrap()
                .to_string(),
            "Ctrl+Alt+Q"
        );

        let mut settings = DesktopSettings::default();
        settings.hotkeys.enabled = false;
        settings.hotkeys.focus_chat = "Ctrl+Banana".to_owned();
        settings.validate().unwrap();

        settings.hotkeys.enabled = true;
        settings.hotkeys.focus_chat = "  ".to_owned();
        settings.hotkeys.quick_ask = String::new();
        assert!(settings.hotkeys.parsed_focus_chat().unwrap().is_none());
        assert!(settings.hotkeys.parsed_quick_ask().unwrap().is_none());
        settings.validate().unwrap();
    }

    #[test]
    fn invalid_or_duplicate_hotkeys_are_rejected_when_enabled() {
        let (_dir, paths) = workspace_fixture("hotkeys-invalid");
        fs::write(
            &paths.config_path,
            br#"{"version":2,"hotkeys":{"focus_chat":"Ctrl+Banana"}}"#,
        )
        .unwrap();
        let error = DesktopSettings::load_from_path(&paths, |_| None).unwrap_err();
        assert!(matches!(
            error,
            ConfigError::InvalidSetting {
                field: "hotkeys.focus_chat",
                ..
            }
        ));

        let mut settings = DesktopSettings::default();
        settings.hotkeys.quick_ask = settings.hotkeys.focus_chat.clone();
        assert!(matches!(
            settings.validate(),
            Err(ConfigError::InvalidSetting {
                field: "hotkeys.quick_ask",
                ..
            })
        ));
        settings.hotkeys.enabled = false;
        settings.validate().unwrap();
    }

    #[test]
    fn hotkeys_are_written_to_v2_config_for_discoverability() {
        let (_dir, paths) = workspace_fixture("hotkeys-roundtrip");
        let mut settings = DesktopSettings::default();
        settings.hotkeys.focus_chat = "Alt+Shift+C".to_owned();
        settings.hotkeys.quick_ask = "Ctrl+Alt+Q".to_owned();
        settings.save_to(&paths.config_path).unwrap();
        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&paths.config_path).unwrap()).unwrap();
        assert_eq!(raw["hotkeys"]["enabled"], true);
        assert_eq!(raw["hotkeys"]["focus_chat"], "Alt+Shift+C");
        assert_eq!(raw["hotkeys"]["quick_ask"], "Ctrl+Alt+Q");
        let loaded = load_without_env(&paths);
        assert_eq!(loaded.settings.hotkeys, settings.hotkeys);
    }
}
