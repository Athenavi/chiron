//! 桌面 Provider 回退路径的类型化解析与凭据密封。
//!
//! 模型、base URL 与超时来自 `config.json` 的 `provider_fallback`，不再从多个
//! `CHIRON_OPENAI_*` 参数变量读取。凭据有两个来源：
//! - 配置了 `provider_fallback.credential_ref`：从数据根下的 DPAPI 密封存储读取；
//!   如果条目不存在而旧 `CHIRON_OPENAI_API_KEY` 存在，会把该密钥作为一次显式导入
//!   写入 DPAPI 并继续本次启动。之后可移除环境变量。
//! - 未配置 `credential_ref`：仅可临时使用旧 `CHIRON_OPENAI_API_KEY`，并记录警告。
//!
//! 密钥不会写入 `config.json`、Debug 输出或错误信息。这里的回退 Provider 只在
//! 网关数据库没有可用默认 Provider 时才有机会被使用；数据库 Provider 注册表仍是
//! 首选来源，其自身凭据接入不在本文件范围内。

use std::{env, fmt, path::Path, time::Duration};

use chiron_engine::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, ProviderError};
use chiron_platform::{
    PlatformError,
    secret::{DpapiSecretStore, SecretStore},
};

use crate::config::ProviderFallbackSettings;

/// 旧 Provider 回退的密钥环境变量。只作为过渡来源或首次导入 DPAPI 的输入。
pub const OPENAI_API_KEY_ENV: &str = "CHIRON_OPENAI_API_KEY";
/// `OpenAIProviderConfig` Debug 输出中的密钥占位符。
const REDACTED: &str = "[REDACTED]";

/// 经校验的 OpenAI-compatible Provider 运行配置（Clone，但不实现 Serialize）。
#[derive(Clone)]
pub struct OpenAiProviderConfig {
    base_url: String,
    model: String,
    api_key: String,
    connect_timeout: Duration,
    response_timeout: Duration,
    idle_timeout: Duration,
}

impl OpenAiProviderConfig {
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// 交给网关做错误文案精确脱敏；不得记录或回显。
    pub(crate) fn api_key_for_redaction(&self) -> &str {
        &self.api_key
    }

    pub fn provider_config(&self) -> OpenAiCompatibleConfig {
        OpenAiCompatibleConfig::new(
            self.base_url.clone(),
            self.model.clone(),
            ApiKey::new(self.api_key.clone()),
        )
        .with_connect_timeout(self.connect_timeout)
        .with_response_timeout(self.response_timeout)
        .with_idle_timeout(self.idle_timeout)
    }

    pub fn build_provider(&self) -> Result<OpenAiCompatibleProvider, ProviderError> {
        OpenAiCompatibleProvider::new(self.provider_config())
    }
}

impl fmt::Debug for OpenAiProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProviderConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &REDACTED)
            .field("connect_timeout", &self.connect_timeout)
            .field("response_timeout", &self.response_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum AgentMode {
    /// 缺少配置/凭据或配置非法：Agent 不启用，服务继续可用，`turns` 返回 503。
    /// 原因不含密钥。
    Disabled(String),
    Enabled(OpenAiProviderConfig),
}

#[derive(Debug, Clone)]
pub struct AgentResolution {
    pub mode: AgentMode,
    pub warnings: Vec<String>,
}

/// 生产入口：使用数据根下的 DPAPI 凭据存储和进程环境（仅密钥变量）。
pub fn resolve(settings: &ProviderFallbackSettings, data_dir: &Path) -> AgentResolution {
    let store = DpapiSecretStore::new(data_dir);
    resolve_with_store(settings, &store, |key| env::var(key).ok())
}

/// 可注入的解析实现，供无环境变量/无真实 DPAPI 的测试使用。
pub(crate) fn resolve_with_store<S, F>(
    settings: &ProviderFallbackSettings,
    store: &S,
    lookup: F,
) -> AgentResolution
where
    S: SecretStore,
    F: Fn(&str) -> Option<String>,
{
    let env_key = lookup(OPENAI_API_KEY_ENV)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let mut warnings = Vec::new();

    if !settings.enabled {
        if env_key.is_some() {
            warnings.push(format!(
                "{OPENAI_API_KEY_ENV} is ignored because provider_fallback.enabled is false"
            ));
        }
        return AgentResolution {
            mode: AgentMode::Disabled("provider fallback is disabled".to_owned()),
            warnings,
        };
    }

    let Some(model) = settings
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        if env_key.is_some() {
            warnings.push(format!(
                "{OPENAI_API_KEY_ENV} is ignored because provider_fallback.model is not configured"
            ));
        }
        return AgentResolution {
            mode: AgentMode::Disabled("provider_fallback.model is not configured".to_owned()),
            warnings,
        };
    };

    let (api_key, credential_warnings) =
        resolve_credential(settings.credential_ref.as_deref(), env_key, store);
    warnings.extend(credential_warnings);
    let Some(api_key) = api_key else {
        return AgentResolution {
            mode: AgentMode::Disabled(credential_warnings_reason(settings, &warnings)),
            warnings,
        };
    };

    let config = OpenAiProviderConfig {
        base_url: settings.base_url.trim().to_owned(),
        model: model.to_owned(),
        api_key,
        connect_timeout: Duration::from_secs(settings.connect_timeout_secs),
        response_timeout: Duration::from_secs(settings.response_timeout_secs),
        idle_timeout: Duration::from_secs(settings.idle_timeout_secs),
    };
    match config.provider_config().validate() {
        Ok(()) => AgentResolution {
            mode: AgentMode::Enabled(config),
            warnings,
        },
        Err(error) => AgentResolution {
            mode: AgentMode::Disabled(format!("invalid OpenAI provider configuration: {error}")),
            warnings,
        },
    }
}

fn resolve_credential<S>(
    credential_ref: Option<&str>,
    env_key: Option<String>,
    store: &S,
) -> (Option<String>, Vec<String>)
where
    S: SecretStore,
{
    let mut warnings = Vec::new();
    match credential_ref {
        Some(reference) => match store.load(reference) {
            Ok(Some(bytes)) => {
                if env_key.is_some() {
                    warnings.push(format!(
                        "{OPENAI_API_KEY_ENV} is ignored because secure credential_ref '{reference}' is already stored"
                    ));
                }
                match String::from_utf8(bytes) {
                    Ok(value) if !value.trim().is_empty() => {
                        (Some(value.trim().to_owned()), warnings)
                    }
                    _ => {
                        warnings.push(format!(
                            "secure credential_ref '{reference}' is not valid non-empty UTF-8"
                        ));
                        (None, warnings)
                    }
                }
            }
            Ok(None) => match env_key {
                Some(key) => {
                    warnings.push(format!(
                        "{OPENAI_API_KEY_ENV} is being imported into the DPAPI-backed secure store as credential_ref '{reference}'; remove the environment variable after this run"
                    ));
                    if let Err(error) = store.store(reference, key.as_bytes()) {
                        warnings.push(format!(
                            "could not persist legacy credential under credential_ref '{reference}': {error}; using it for this run only"
                        ));
                    }
                    (Some(key), warnings)
                }
                None => {
                    warnings.push(format!(
                        "credential_ref '{reference}' has no stored value and {OPENAI_API_KEY_ENV} is not set"
                    ));
                    (None, warnings)
                }
            },
            Err(error) if env_key.is_some() && matches!(error, PlatformError::Unsupported(_)) => {
                warnings.push(format!(
                    "secure credential store is unavailable ({error}); using legacy {OPENAI_API_KEY_ENV} for this run only"
                ));
                (env_key, warnings)
            }
            Err(error) => {
                warnings.push(format!(
                    "could not load credential_ref '{reference}' from the secure store: {error}"
                ));
                (None, warnings)
            }
        },
        None => match env_key {
            Some(key) => {
                warnings.push(format!(
                    "using legacy {OPENAI_API_KEY_ENV} for provider fallback; configure provider_fallback.credential_ref and remove the environment variable to use DPAPI"
                ));
                (Some(key), warnings)
            }
            None => {
                warnings.push(format!(
                    "provider_fallback.credential_ref is not configured and {OPENAI_API_KEY_ENV} is not set"
                ));
                (None, warnings)
            }
        },
    }
}

fn credential_warnings_reason(settings: &ProviderFallbackSettings, warnings: &[String]) -> String {
    if let Some(reference) = &settings.credential_ref {
        format!("provider fallback credential_ref '{reference}' is unavailable")
    } else {
        warnings
            .last()
            .cloned()
            .unwrap_or_else(|| "provider fallback credential is unavailable".to_owned())
    }
}

/// 仅测试使用：构造可注入的已启用 Provider 配置，不读取进程环境。
#[cfg(test)]
pub(crate) fn test_enabled_mode() -> AgentMode {
    AgentMode::Enabled(OpenAiProviderConfig {
        base_url: "https://gateway.example.test/v1".to_owned(),
        model: "gpt-test".to_owned(),
        api_key: "sk-desktop-test-fixture".to_owned(),
        connect_timeout: Duration::from_secs(10),
        response_timeout: Duration::from_secs(60),
        idle_timeout: Duration::from_secs(120),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_platform::secret::PlaintextSecretStore;

    const SECRET: &str = "sk-desktop-test-secret-123456";

    fn enabled_settings(credential_ref: Option<&str>) -> ProviderFallbackSettings {
        ProviderFallbackSettings {
            enabled: true,
            model: Some("gpt-test".to_owned()),
            base_url: "https://gateway.example.test/v1".to_owned(),
            credential_ref: credential_ref.map(str::to_owned),
            ..ProviderFallbackSettings::default()
        }
    }

    fn store() -> (tempfile::TempDir, PlaintextSecretStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(dir.path().to_path_buf());
        (dir, store)
    }

    #[test]
    fn disabled_fallback_reports_when_legacy_key_would_be_ignored() {
        let settings = ProviderFallbackSettings::default();
        let (_dir, store) = store();
        let result = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| SECRET.to_owned())
        });
        assert!(matches!(result.mode, AgentMode::Disabled(_)));
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains(OPENAI_API_KEY_ENV))
        );
        assert!(!result.warnings.join(" ").contains(SECRET));
    }

    #[test]
    fn legacy_key_without_ref_still_works_but_warns() {
        let settings = enabled_settings(None);
        let (_dir, store) = store();
        let result = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| SECRET.to_owned())
        });
        let AgentMode::Enabled(config) = result.mode else {
            panic!("legacy env key must still enable the fallback in the transition window");
        };
        assert_eq!(config.base_url(), settings.base_url);
        assert_eq!(config.model(), "gpt-test");
        assert_eq!(config.api_key_for_redaction(), SECRET);
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("credential_ref"))
        );
        assert!(!format!("{config:?}").contains(SECRET));
    }

    #[test]
    fn legacy_key_is_imported_once_and_then_read_from_the_secret_store() {
        let settings = enabled_settings(Some("provider.fallback"));
        let (_dir, store) = store();
        let first = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| SECRET.to_owned())
        });
        assert!(matches!(first.mode, AgentMode::Enabled(_)));
        assert!(
            first
                .warnings
                .iter()
                .any(|warning| warning.contains("imported"))
        );
        assert_eq!(
            store.load("provider.fallback").unwrap().as_deref(),
            Some(SECRET.as_bytes())
        );

        let second = resolve_with_store(&settings, &store, |_| None);
        let AgentMode::Enabled(config) = second.mode else {
            panic!("stored credential must work without the environment");
        };
        assert_eq!(config.api_key_for_redaction(), SECRET);
        assert!(
            !second
                .warnings
                .iter()
                .any(|warning| warning.contains(OPENAI_API_KEY_ENV))
        );
    }

    #[test]
    fn stored_credential_wins_and_env_is_reported_as_ignored() {
        let settings = enabled_settings(Some("provider.fallback"));
        let (_dir, store) = store();
        store.store("provider.fallback", SECRET.as_bytes()).unwrap();
        let result = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| "sk-other-value".to_owned())
        });
        let AgentMode::Enabled(config) = result.mode else {
            panic!("stored credential must enable the fallback");
        };
        assert_eq!(config.api_key_for_redaction(), SECRET);
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("is ignored"))
        );
        assert!(!result.warnings.join(" ").contains("sk-other-value"));
    }

    #[test]
    fn configured_ref_without_secret_or_env_disables_without_leaking() {
        let settings = enabled_settings(Some("provider.fallback"));
        let (_dir, store) = store();
        let result = resolve_with_store(&settings, &store, |_| None);
        assert!(matches!(result.mode, AgentMode::Disabled(_)));
        let text = result.warnings.join(" ");
        assert!(text.contains("provider.fallback"));
        assert!(text.contains(OPENAI_API_KEY_ENV));
    }

    #[test]
    fn invalid_provider_values_degrade_without_echoing_the_key() {
        let mut settings = enabled_settings(None);
        settings.base_url = "ftp://example.test/v1".to_owned();
        let (_dir, store) = store();
        let result = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| SECRET.to_owned())
        });
        assert!(matches!(result.mode, AgentMode::Disabled(_)));
        assert!(!result.warnings.join(" ").contains(SECRET));
    }

    #[test]
    fn resolved_provider_does_not_serialize_the_secret() {
        let settings = enabled_settings(None);
        let (_dir, store) = store();
        let result = resolve_with_store(&settings, &store, |key| {
            (key == OPENAI_API_KEY_ENV).then(|| SECRET.to_owned())
        });
        assert!(matches!(result.mode, AgentMode::Enabled(_)));
        let serialized = serde_json::to_string(&settings).unwrap();
        assert!(!serialized.contains(SECRET));
        assert!(!serialized.contains("api_key"));
    }
}
