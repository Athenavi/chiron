//! 桌面 Agent Provider 的进程环境配置。
//!
//! 只从环境变量读取，**不**写入 `config.json`：
//! - `CHIRON_OPENAI_API_KEY`（必填）：只用于构造 Authorization 头与网关侧精确脱敏；
//! - `CHIRON_OPENAI_MODEL`（必填）；
//! - `CHIRON_OPENAI_BASE_URL`（可选，默认 [`DEFAULT_OPENAI_BASE_URL`]）；
//! - `CHIRON_OPENAI_CONNECT_TIMEOUT_SECS` / `CHIRON_OPENAI_RESPONSE_TIMEOUT_SECS` /
//!   `CHIRON_OPENAI_IDLE_TIMEOUT_SECS`（可选，默认值见常量）。
//!
//! 密钥 + 模型齐全且 base URL/超时合法时才启用 Provider；否则返回 [`AgentMode::Disabled`]
//! 并说明原因，服务继续可用（`turns` 返回 503）。`OpenAiEnvConfig` 的 `Debug` 只输出占位符，
//! 不在任何日志或错误中输出密钥。

use std::env;
use std::fmt;
use std::time::Duration;

use chiron_engine::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, ProviderError};

/// API key 环境变量名。
pub const OPENAI_API_KEY_ENV: &str = "CHIRON_OPENAI_API_KEY";
/// 模型名环境变量名。
pub const OPENAI_MODEL_ENV: &str = "CHIRON_OPENAI_MODEL";
/// API 基地址环境变量名。
pub const OPENAI_BASE_URL_ENV: &str = "CHIRON_OPENAI_BASE_URL";
/// 建连超时环境变量名（秒）。
pub const OPENAI_CONNECT_TIMEOUT_ENV: &str = "CHIRON_OPENAI_CONNECT_TIMEOUT_SECS";
/// 等待响应头超时环境变量名（秒）。
pub const OPENAI_RESPONSE_TIMEOUT_ENV: &str = "CHIRON_OPENAI_RESPONSE_TIMEOUT_SECS";
/// 流式正文空闲超时环境变量名（秒）。
pub const OPENAI_IDLE_TIMEOUT_ENV: &str = "CHIRON_OPENAI_IDLE_TIMEOUT_SECS";
/// 默认 OpenAI-compatible 基地址（官方 Chat Completions 端点前缀）。
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// 默认建连超时（秒）。
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
/// 默认等待响应头超时（秒）。
pub const DEFAULT_RESPONSE_TIMEOUT_SECS: u64 = 60;
/// 默认流式正文空闲超时（秒）。
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;
/// `OpenAiEnvConfig` 的 `Debug` 中替代密钥的占位符。
const REDACTED: &str = "[REDACTED]";

/// 通过校验的 OpenAI-compatible 环境配置（`Clone` 但不实现 `Serialize`）。
#[derive(Clone)]
pub struct OpenAiEnvConfig {
    base_url: String,
    model: String,
    api_key: String,
    connect_timeout: Duration,
    response_timeout: Duration,
    idle_timeout: Duration,
}

impl OpenAiEnvConfig {
    /// 生效的 API 基地址。
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 生效的模型名。
    pub fn model(&self) -> &str {
        &self.model
    }

    /// 交给网关做错误文案精确脱敏的密钥；调用方不得记录或回显。
    pub(crate) fn api_key_for_redaction(&self) -> &str {
        &self.api_key
    }

    /// 生成 engine 的 Provider 配置（默认连接池参数 + 本配置的超时与 `include_usage`）。
    ///
    /// 密钥被包装为 `ApiKey`，其 `Debug` 只输出占位符。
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

    /// 构造真实 Provider；不发起任何网络请求，但需要在 tokio 运行时上下文中调用
    /// （reqwest 客户端）。
    pub fn build_provider(&self) -> Result<OpenAiCompatibleProvider, ProviderError> {
        OpenAiCompatibleProvider::new(self.provider_config())
    }
}

impl fmt::Debug for OpenAiEnvConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiEnvConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &REDACTED)
            .field("connect_timeout", &self.connect_timeout)
            .field("response_timeout", &self.response_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .finish()
    }
}

/// 启动时解析出的 Agent 模式。
#[derive(Debug, Clone)]
pub enum AgentMode {
    /// 缺少密钥/模型或配置非法：Agent 不启用，服务继续可用，`turns` 返回 503。
    /// 原因不含密钥。
    Disabled(String),
    /// 配置齐全；[`OpenAiEnvConfig::build_provider`] 构造真实 Provider。
    Enabled(OpenAiEnvConfig),
}

/// 从进程环境解析 Agent 配置。
pub fn load() -> AgentMode {
    mode_from_lookup(|key| env::var(key).ok())
}

/// 用自定义查表函数解析 Agent 配置，语义与 [`load`] 完全一致，便于测试。
///
/// 键或模型为空/缺失时返回 `Disabled`（两者都缺、只缺键、只缺模型分别给出原因）；
/// base URL 与超时通过 engine 的 `validate()` 校验，非法配置同样降级为 `Disabled`，
/// 原因不含密钥。
pub fn mode_from_lookup<F>(lookup: F) -> AgentMode
where
    F: Fn(&str) -> Option<String>,
{
    let api_key = trimmed(&lookup, OPENAI_API_KEY_ENV);
    let model = trimmed(&lookup, OPENAI_MODEL_ENV);
    let (api_key, model) = match (api_key, model) {
        (Some(api_key), Some(model)) => (api_key, model),
        (None, None) => {
            return AgentMode::Disabled(format!(
                "{OPENAI_API_KEY_ENV} and {OPENAI_MODEL_ENV} are not set"
            ));
        }
        (None, Some(_)) => {
            return AgentMode::Disabled(format!("{OPENAI_API_KEY_ENV} is not set"));
        }
        (Some(_), None) => {
            return AgentMode::Disabled(format!("{OPENAI_MODEL_ENV} is not set"));
        }
    };
    let base_url =
        trimmed(&lookup, OPENAI_BASE_URL_ENV).unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
    let connect_timeout = match parse_timeout(
        &lookup,
        OPENAI_CONNECT_TIMEOUT_ENV,
        DEFAULT_CONNECT_TIMEOUT_SECS,
    ) {
        Ok(timeout) => timeout,
        Err(reason) => return AgentMode::Disabled(reason),
    };
    let response_timeout = match parse_timeout(
        &lookup,
        OPENAI_RESPONSE_TIMEOUT_ENV,
        DEFAULT_RESPONSE_TIMEOUT_SECS,
    ) {
        Ok(timeout) => timeout,
        Err(reason) => return AgentMode::Disabled(reason),
    };
    let idle_timeout =
        match parse_timeout(&lookup, OPENAI_IDLE_TIMEOUT_ENV, DEFAULT_IDLE_TIMEOUT_SECS) {
            Ok(timeout) => timeout,
            Err(reason) => return AgentMode::Disabled(reason),
        };

    let config = OpenAiEnvConfig {
        base_url,
        model,
        api_key,
        connect_timeout,
        response_timeout,
        idle_timeout,
    };
    // 复用 engine 的校验（base URL 协议/host/内嵌凭据/query、模型非空、超时非零、密钥头合法性）。
    match config.provider_config().validate() {
        Ok(()) => AgentMode::Enabled(config),
        Err(error) => {
            AgentMode::Disabled(format!("invalid OpenAI provider configuration: {error}"))
        }
    }
}

fn trimmed<F: Fn(&str) -> Option<String>>(lookup: &F, key: &str) -> Option<String> {
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn parse_timeout<F: Fn(&str) -> Option<String>>(
    lookup: &F,
    key: &'static str,
    default_secs: u64,
) -> Result<Duration, String> {
    let Some(raw) = trimmed(lookup, key) else {
        return Ok(Duration::from_secs(default_secs));
    };
    let secs = raw
        .parse::<u64>()
        .map_err(|_| format!("{key} must be a positive integer number of seconds"))?;
    if secs == 0 {
        return Err(format!("{key} must be greater than zero"));
    }
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;

    use super::*;
    use crate::config::{Config, DEFAULT_CONFIG_FILE_NAME};

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    const SECRET: &str = "sk-desktop-test-secret-123456";

    #[test]
    fn missing_key_or_model_disables_the_agent_without_leaking_anything() {
        let both_missing = mode_from_lookup(|_| None);
        match both_missing {
            AgentMode::Disabled(reason) => {
                assert!(reason.contains(OPENAI_API_KEY_ENV));
                assert!(reason.contains(OPENAI_MODEL_ENV));
            }
            AgentMode::Enabled(_) => panic!("no env must stay disabled"),
        }

        let key_only = mode_from_lookup(lookup(&[(OPENAI_API_KEY_ENV, SECRET)]));
        match key_only {
            AgentMode::Disabled(reason) => {
                assert!(reason.contains(OPENAI_MODEL_ENV));
                assert!(!reason.contains(SECRET), "reason leaked the key: {reason}");
            }
            AgentMode::Enabled(_) => panic!("missing model must stay disabled"),
        }

        let model_only = mode_from_lookup(lookup(&[(OPENAI_MODEL_ENV, "gpt-test")]));
        match model_only {
            AgentMode::Disabled(reason) => {
                assert!(reason.contains(OPENAI_API_KEY_ENV));
            }
            AgentMode::Enabled(_) => panic!("missing key must stay disabled"),
        }

        // 空白值等同于未设置。
        let blank = mode_from_lookup(lookup(&[
            (OPENAI_API_KEY_ENV, "   "),
            (OPENAI_MODEL_ENV, "\t"),
        ]));
        assert!(matches!(blank, AgentMode::Disabled(reason) if reason.contains("not set")));
    }

    #[test]
    fn complete_env_uses_defaults_and_overrides_without_leaking_the_key() {
        let mode = mode_from_lookup(lookup(&[
            (OPENAI_API_KEY_ENV, SECRET),
            (OPENAI_MODEL_ENV, "gpt-test"),
        ]));
        let AgentMode::Enabled(config) = mode else {
            panic!("key + model must enable the agent");
        };
        assert_eq!(config.base_url(), DEFAULT_OPENAI_BASE_URL);
        assert_eq!(config.model(), "gpt-test");
        let engine_config = config.provider_config();
        assert_eq!(engine_config.connect_timeout, Duration::from_secs(10));
        assert_eq!(engine_config.response_timeout, Duration::from_secs(60));
        assert_eq!(engine_config.idle_timeout, Duration::from_secs(120));
        assert_eq!(
            engine_config.endpoint(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert!(engine_config.include_usage);
        let debug = format!("{config:?}");
        assert!(!debug.contains(SECRET), "Debug leaked the key: {debug}");
        assert!(debug.contains(REDACTED));
        let engine_debug = format!("{engine_config:?}");
        assert!(
            !engine_debug.contains(SECRET),
            "engine config Debug leaked the key: {engine_debug}"
        );

        let overrides = mode_from_lookup(lookup(&[
            (OPENAI_API_KEY_ENV, SECRET),
            (OPENAI_MODEL_ENV, "gpt-override"),
            (OPENAI_BASE_URL_ENV, "https://gateway.example.test/v1"),
            (OPENAI_CONNECT_TIMEOUT_ENV, "3"),
            (OPENAI_RESPONSE_TIMEOUT_ENV, "45"),
            (OPENAI_IDLE_TIMEOUT_ENV, "90"),
        ]));
        let AgentMode::Enabled(config) = overrides else {
            panic!("valid overrides must enable the agent");
        };
        assert_eq!(config.base_url(), "https://gateway.example.test/v1");
        assert_eq!(config.model(), "gpt-override");
        let engine_config = config.provider_config();
        assert_eq!(engine_config.connect_timeout, Duration::from_secs(3));
        assert_eq!(engine_config.response_timeout, Duration::from_secs(45));
        assert_eq!(engine_config.idle_timeout, Duration::from_secs(90));
        assert_eq!(
            engine_config.endpoint(),
            "https://gateway.example.test/v1/chat/completions"
        );
    }

    #[test]
    fn invalid_base_url_or_timeouts_degrade_to_disabled_without_echoing_secrets() {
        for base_url in [
            "ftp://example.test/v1",
            "https://user:password@example.test/v1",
            "https://example.test/v1?api_key=query-secret",
            "not a url",
        ] {
            let mode = mode_from_lookup(lookup(&[
                (OPENAI_API_KEY_ENV, SECRET),
                (OPENAI_MODEL_ENV, "gpt-test"),
                (OPENAI_BASE_URL_ENV, base_url),
            ]));
            match mode {
                AgentMode::Disabled(reason) => {
                    assert!(!reason.contains(SECRET), "reason leaked the key: {reason}");
                    assert!(
                        !reason.contains("query-secret"),
                        "reason leaked URL data: {reason}"
                    );
                    assert!(
                        !reason.contains("password"),
                        "reason leaked URL data: {reason}"
                    );
                }
                AgentMode::Enabled(_) => panic!("invalid base URL {base_url:?} must not enable"),
            }
        }
        for (key, value) in [
            (OPENAI_CONNECT_TIMEOUT_ENV, "abc"),
            (OPENAI_RESPONSE_TIMEOUT_ENV, "0"),
            (OPENAI_IDLE_TIMEOUT_ENV, "-5"),
        ] {
            let mode = mode_from_lookup(lookup(&[
                (OPENAI_API_KEY_ENV, SECRET),
                (OPENAI_MODEL_ENV, "gpt-test"),
                (key, value),
            ]));
            match mode {
                AgentMode::Disabled(reason) => {
                    assert!(reason.contains(key), "reason should name {key}: {reason}");
                    assert!(!reason.contains(SECRET), "reason leaked the key: {reason}");
                }
                AgentMode::Enabled(_) => panic!("invalid {key}={value} must not enable"),
            }
        }
    }

    #[tokio::test]
    async fn enabled_config_builds_a_real_provider_without_sending_requests() {
        let AgentMode::Enabled(config) = mode_from_lookup(lookup(&[
            (OPENAI_API_KEY_ENV, SECRET),
            (OPENAI_MODEL_ENV, "gpt-test"),
            (OPENAI_BASE_URL_ENV, "https://gateway.example.test/v1"),
        ])) else {
            panic!("valid env must enable the agent");
        };
        let provider = config.build_provider().expect("provider must build");
        assert_eq!(
            provider.endpoint(),
            "https://gateway.example.test/v1/chat/completions"
        );
        assert_eq!(provider.config().model, "gpt-test");
        assert!(!provider.config().api_key.is_empty());
        let debug = format!("{provider:?}");
        assert!(
            !debug.contains(SECRET),
            "provider Debug leaked the key: {debug}"
        );
        assert_eq!(
            config.api_key_for_redaction(),
            SECRET,
            "the gateway must receive the key for exact redaction only"
        );
    }

    #[test]
    fn api_key_is_never_written_to_the_desktop_config_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(DEFAULT_CONFIG_FILE_NAME);
        let config = Config::default();
        config.save_to(&path).expect("save desktop config");
        let saved = std::fs::read_to_string(Path::new(&path)).expect("read saved config");
        assert!(
            !saved.contains(SECRET),
            "config.json leaked the key: {saved}"
        );
        assert!(
            !saved.contains("OPENAI"),
            "config.json must not contain agent env: {saved}"
        );
        // 配置结构本身也没有承载密钥的字段。
        let serialized = serde_json::to_string(&config).expect("serialize config");
        assert!(!serialized.contains("openai"));
        assert!(!serialized.contains("api_key"));
    }
}
