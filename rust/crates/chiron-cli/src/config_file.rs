//! 可选的类型化 JSON 启动配置文件。
//!
//! 格式（仅这些字段；未知字段报错）：
//!
//! ```json
//! {
//!   "schemaVersion": 1,
//!   "settings": {
//!     "local_bootstrap": false,
//!     "request_timeout_secs": 30,
//!     "turn_timeout_secs": 600,
//!     "sse_heartbeat_secs": 15,
//!     "max_body_bytes": 131072,
//!     "media_upload_body_max_bytes": 707244,
//!     "cors_origins": ["http://127.0.0.1:5173"],
//!     "login_rate_limit_max_attempts": 10,
//!     "login_rate_limit_window_secs": 900,
//!     "login_rate_limit_max_keys": 10000
//!   },
//!   "marketIndex": "/absolute/path/to/market.json",
//!   "mediaRoot": "/absolute/path/to/media"
//! }
//! ```
//!
//! `settings` 与 `marketIndex`/`mediaRoot` 都可省略；`schemaVersion` 必须为 `1`。键名与
//! 管理 API `/v1/admin/settings` 的白名单完全一致，复用同一套类型/范围校验。环境变量
//! 仍作为过渡覆盖层生效（优先级高于本文件）；`--bind`/`--data-dir`/`--workspace`/
//! `--web-dir` 等启动参数由 CLI 直接管理。文件本身不得存放任何秘密值。

use std::path::{Path, PathBuf};

use chiron_gateway::config::{Config, MARKET_INDEX_MAX_PATH_BYTES, MEDIA_ROOT_MAX_PATH_BYTES};
use chiron_gateway::settings::{SettingKey, apply_setting_to_config};
use serde_json::Value;

use crate::error::CliError;

/// 配置文件最大字节数（避免启动时读取任意大文件）。
const MAX_CONFIG_FILE_BYTES: usize = 64 * 1024;
/// 支持的配置文件 schema 版本。
const CONFIG_SCHEMA_VERSION: u64 = 1;

/// 读取并校验配置文件，把设置叠加到 `config`（调用方先用 `Config::default()`）。
pub(crate) fn apply_file(config: &mut Config, path: &Path) -> Result<(), CliError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        CliError::runtime(format!(
            "failed to read config file '{}': {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(CliError::runtime(format!(
            "config file '{}' is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_CONFIG_FILE_BYTES as u64 {
        return Err(CliError::runtime(format!(
            "config file '{}' exceeds {MAX_CONFIG_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let raw = std::fs::read_to_string(path).map_err(|error| {
        CliError::runtime(format!(
            "failed to read config file '{}': {error}",
            path.display()
        ))
    })?;
    let value: Value = serde_json::from_str(&raw).map_err(|error| {
        CliError::runtime(format!(
            "config file '{}' is not valid JSON: {error}",
            path.display()
        ))
    })?;
    let Some(object) = value.as_object() else {
        return Err(config_error("root must be a JSON object"));
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion" | "settings" | "marketIndex" | "mediaRoot"
        ) {
            return Err(config_error(&format!("unknown top-level field '{key}'")));
        }
    }
    let Some(version) = object.get("schemaVersion").and_then(Value::as_u64) else {
        return Err(config_error("schemaVersion must be integer 1"));
    };
    if version != CONFIG_SCHEMA_VERSION {
        return Err(config_error(&format!(
            "unsupported schemaVersion {version}; expected {CONFIG_SCHEMA_VERSION}"
        )));
    }
    if let Some(settings) = object.get("settings") {
        let Some(settings) = settings.as_object() else {
            return Err(config_error("settings must be a JSON object"));
        };
        for (key, value) in settings {
            if SettingKey::parse(key).is_none() {
                return Err(config_error(&format!("unknown setting key '{key}'")));
            }
            apply_setting_to_config(config, key, value)
                .map_err(|error| config_error(&format!("setting '{key}' is invalid: {error}")))?;
        }
    }
    if let Some(market_index) = object.get("marketIndex") {
        let raw = path_string(market_index, "marketIndex")?;
        validate_path(raw, "marketIndex", MARKET_INDEX_MAX_PATH_BYTES)?;
        config.market_index = Some(PathBuf::from(raw));
    }
    if let Some(media_root) = object.get("mediaRoot") {
        let raw = path_string(media_root, "mediaRoot")?;
        validate_path(raw, "mediaRoot", MEDIA_ROOT_MAX_PATH_BYTES)?;
        config.media_root = Some(PathBuf::from(raw));
    }
    Ok(())
}

fn path_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, CliError> {
    value
        .as_str()
        .ok_or_else(|| config_error(&format!("{field} must be a string")))
}

fn validate_path(raw: &str, field: &str, max_bytes: usize) -> Result<(), CliError> {
    if raw.trim().is_empty() || raw.len() > max_bytes {
        return Err(config_error(&format!(
            "{field} must be a non-empty path of at most {max_bytes} bytes"
        )));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(config_error(&format!("{field} must be an absolute path")));
    }
    Ok(())
}

fn config_error(message: &str) -> CliError {
    CliError::runtime(format!("invalid config file: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<Config, CliError> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("chiron.json");
        std::fs::write(&path, raw).expect("write config");
        let mut config = Config::default();
        apply_file(&mut config, &path)?;
        Ok(config)
    }

    #[test]
    fn typed_config_applies_settings_and_paths() {
        let market = std::env::temp_dir().join("market-index.json");
        let media = std::env::temp_dir().join("media");
        let raw = serde_json::json!({
            "schemaVersion": 1,
            "settings": {
                "local_bootstrap": false,
                "request_timeout_secs": 30,
                "cors_origins": ["https://example.test"],
                "login_rate_limit_max_attempts": 4
            },
            "marketIndex": market.to_string_lossy(),
            "mediaRoot": media.to_string_lossy()
        })
        .to_string();
        let config = parse(&raw).expect("valid config");
        assert!(!config.local_bootstrap);
        assert_eq!(config.request_timeout.as_secs(), 30);
        assert_eq!(config.cors_origins, vec!["https://example.test".to_owned()]);
        assert_eq!(config.login_rate_limit_max_attempts, 4);
        assert_eq!(config.market_index.as_deref(), Some(market.as_path()));
        assert_eq!(config.media_root.as_deref(), Some(media.as_path()));
    }

    #[test]
    fn rejects_unknown_fields_keys_and_invalid_values() {
        for raw in [
            r#"{"schemaVersion":1,"unknown":true}"#.to_owned(),
            r#"{"schemaVersion":2}"#.to_owned(),
            r#"{"settings":{}}"#.to_owned(),
            r#"{"schemaVersion":1,"settings":{"nope":1}}"#.to_owned(),
            r#"{"schemaVersion":1,"settings":{"max_body_bytes":0}}"#.to_owned(),
            r#"{"schemaVersion":1,"marketIndex":"relative.json"}"#.to_owned(),
            r#"{"schemaVersion":1,"mediaRoot":null}"#.to_owned(),
        ] {
            assert!(parse(&raw).is_err(), "raw={raw}");
        }
    }
}
