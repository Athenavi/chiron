//! OpenAI-compatible Provider 的环境变量配置（沿用桌面端的变量名）。
//!
//! 只解析 `CHIRON_OPENAI_API_KEY`、`CHIRON_OPENAI_MODEL` 与可选的
//! `CHIRON_OPENAI_BASE_URL`；连接/响应/流空闲超时沿用 `chiron-engine` 的默认值。配置只存在
//! 于进程内存中，不写入任何文件；API key 从不进入 `Debug` 输出、日志或错误文案。

use std::fmt;

use chiron_engine::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, ProviderError};

/// API key 环境变量名。
pub const ENV_API_KEY: &str = "CHIRON_OPENAI_API_KEY";
/// 模型名环境变量名。
pub const ENV_MODEL: &str = "CHIRON_OPENAI_MODEL";
/// 可选基地址环境变量名。
pub const ENV_BASE_URL: &str = "CHIRON_OPENAI_BASE_URL";
/// 默认 OpenAI-compatible Chat Completions 基地址。
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// `ProviderSettings` 的 `Debug` 中替代 API key 的占位符。
const REDACTED: &str = "[REDACTED]";

/// 已通过 `chiron-engine` 校验的 OpenAI-compatible Provider 配置。
///
/// `Clone` 但不实现 `Serialize`；`Debug` 中的 API key 永远是占位符。
#[derive(Clone)]
pub struct ProviderSettings {
    base_url: String,
    model: String,
    api_key: String,
}

impl ProviderSettings {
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

    /// 生成 `chiron-engine` 的 Provider 配置（不发起网络请求）。
    pub fn engine_config(&self) -> OpenAiCompatibleConfig {
        OpenAiCompatibleConfig::new(
            self.base_url.clone(),
            self.model.clone(),
            ApiKey::new(self.api_key.clone()),
        )
    }

    /// 校验配置并构造 `OpenAiCompatibleProvider`。
    ///
    /// 不发起网络请求，但需要处于 tokio 运行时上下文（构造底层 HTTP 客户端）。
    pub fn build_provider(&self) -> Result<OpenAiCompatibleProvider, ProviderError> {
        OpenAiCompatibleProvider::new(self.engine_config())
    }
}

impl fmt::Debug for ProviderSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSettings")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &REDACTED)
            .finish()
    }
}

/// 启动时的 Agent 配置结果。
#[derive(Debug, Clone)]
pub enum AgentMode {
    /// 配置缺失或非法：服务继续启动，Agent 不启用，`/v1/sessions/{id}/turns` 返回 503。
    /// 原因文案不含 API key 或原始 base URL。
    Disabled(String),
    /// 配置齐全且通过校验；[`ProviderSettings::build_provider`] 可构造真实 Provider。
    Enabled(ProviderSettings),
}

impl AgentMode {
    /// 是否启用 Agent。
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled(_))
    }

    /// 未启用时的原因；启用时为 `None`。
    pub fn disabled_reason(&self) -> Option<&str> {
        match self {
            Self::Disabled(reason) => Some(reason),
            Self::Enabled(_) => None,
        }
    }
}

/// 从进程环境变量解析 Agent 配置。
pub fn load_agent_mode() -> AgentMode {
    agent_mode_from_lookup(|key| std::env::var(key).ok())
}

/// 用自定义查表函数解析 Agent 配置，语义与 [`load_agent_mode`] 一致，便于测试。
///
/// 只有 key 与 model 都非空（去除首尾空白后）才尝试启用 Agent；base URL 未设置（或为空白）
/// 时使用 [`DEFAULT_BASE_URL`]。最终配置交给
/// `OpenAiCompatibleConfig::validate` 校验（协议、主机、内嵌凭据、query/fragment、模型与
/// 密钥头合法性等），失败时返回 [`AgentMode::Disabled`]，原因不含密钥或原始 base URL。
pub fn agent_mode_from_lookup<F>(lookup: F) -> AgentMode
where
    F: Fn(&str) -> Option<String>,
{
    let api_key = trimmed(&lookup, ENV_API_KEY);
    let model = trimmed(&lookup, ENV_MODEL);
    let (api_key, model) = match (api_key, model) {
        (Some(api_key), Some(model)) => (api_key, model),
        (None, None) => {
            return AgentMode::Disabled(format!(
                "{ENV_API_KEY} and {ENV_MODEL} are not set; agent disabled"
            ));
        }
        (None, Some(_)) => {
            return AgentMode::Disabled(format!("{ENV_API_KEY} is not set; agent disabled"));
        }
        (Some(_), None) => {
            return AgentMode::Disabled(format!("{ENV_MODEL} is not set; agent disabled"));
        }
    };
    let base_url = trimmed(&lookup, ENV_BASE_URL).unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    let settings = ProviderSettings {
        base_url,
        model,
        api_key,
    };
    match settings.engine_config().validate() {
        Ok(()) => AgentMode::Enabled(settings),
        Err(error) => AgentMode::Disabled(format!(
            "invalid OpenAI-compatible provider configuration: {error}; agent disabled"
        )),
    }
}

fn trimmed<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const SECRET: &str = "sk-cli-test-secret-123456";

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn missing_key_or_model_disables_the_agent_without_leaking_anything() {
        let both_missing = agent_mode_from_lookup(lookup(&[]));
        let reason = both_missing.disabled_reason().expect("must be disabled");
        assert!(reason.contains(ENV_API_KEY), "{reason}");
        assert!(reason.contains(ENV_MODEL), "{reason}");
        assert!(!both_missing.is_enabled());

        let key_only = agent_mode_from_lookup(lookup(&[(ENV_API_KEY, SECRET)]));
        let reason = key_only.disabled_reason().expect("must be disabled");
        assert!(reason.contains(ENV_MODEL), "{reason}");
        assert!(!reason.contains(SECRET), "reason leaked the key: {reason}");

        let model_only = agent_mode_from_lookup(lookup(&[(ENV_MODEL, "gpt-test")]));
        let reason = model_only.disabled_reason().expect("must be disabled");
        assert!(reason.contains(ENV_API_KEY), "{reason}");

        let blank = agent_mode_from_lookup(lookup(&[
            (ENV_API_KEY, "   "),
            (ENV_MODEL, "\t"),
            (ENV_BASE_URL, "  "),
        ]));
        let reason = blank.disabled_reason().expect("must be disabled");
        assert!(reason.contains("not set"), "{reason}");
    }

    #[test]
    fn complete_env_enables_the_agent_with_defaults_or_overrides() {
        let mode =
            agent_mode_from_lookup(lookup(&[(ENV_API_KEY, SECRET), (ENV_MODEL, " gpt-test ")]));
        assert!(mode.is_enabled());
        assert!(mode.disabled_reason().is_none());
        let AgentMode::Enabled(settings) = &mode else {
            panic!("key + model must enable the agent");
        };
        assert_eq!(settings.base_url(), DEFAULT_BASE_URL);
        assert_eq!(settings.model(), "gpt-test");
        assert_eq!(settings.api_key_for_redaction(), SECRET);
        let engine_config = settings.engine_config();
        assert_eq!(
            engine_config.endpoint(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert!(engine_config.include_usage);

        let debug = format!("{settings:?}");
        assert!(!debug.contains(SECRET), "Debug leaked the key: {debug}");
        assert!(debug.contains(REDACTED), "{debug}");
        let mode_debug = format!("{mode:?}");
        assert!(
            !mode_debug.contains(SECRET),
            "AgentMode Debug leaked the key: {mode_debug}"
        );
        let engine_debug = format!("{:?}", engine_config);
        assert!(
            !engine_debug.contains(SECRET),
            "engine config Debug leaked the key: {engine_debug}"
        );

        let overrides = agent_mode_from_lookup(lookup(&[
            (ENV_API_KEY, SECRET),
            (ENV_MODEL, "gpt-override"),
            (ENV_BASE_URL, "http://127.0.0.1:9000/v1"),
        ]));
        let AgentMode::Enabled(settings) = overrides else {
            panic!("valid override must enable the agent");
        };
        assert_eq!(settings.base_url(), "http://127.0.0.1:9000/v1");
        assert_eq!(settings.model(), "gpt-override");
        assert_eq!(
            settings.engine_config().endpoint(),
            "http://127.0.0.1:9000/v1/chat/completions"
        );
    }

    #[test]
    fn invalid_base_url_or_key_disables_the_agent_without_echoing_secrets() {
        for base_url in [
            "ftp://example.test/v1",
            "https://user:password@example.test/v1",
            "https://example.test/v1?api_key=query-secret",
            "not a url",
        ] {
            let mode = agent_mode_from_lookup(lookup(&[
                (ENV_API_KEY, SECRET),
                (ENV_MODEL, "gpt-test"),
                (ENV_BASE_URL, base_url),
            ]));
            let reason = mode.disabled_reason().expect("must be disabled");
            assert!(!reason.contains(SECRET), "reason leaked the key: {reason}");
            assert!(
                !reason.contains("query-secret"),
                "reason leaked URL data: {reason}"
            );
            assert!(
                !reason.contains("password"),
                "reason leaked URL data: {reason}"
            );
            assert!(
                reason.contains("invalid OpenAI-compatible provider configuration"),
                "{reason}"
            );
        }

        let mode = agent_mode_from_lookup(lookup(&[
            (ENV_API_KEY, "sk-bad\nInjected: value"),
            (ENV_MODEL, "gpt-test"),
        ]));
        let reason = mode.disabled_reason().expect("must be disabled");
        assert!(
            !reason.contains("Injected"),
            "reason leaked the key: {reason}"
        );
        assert!(
            !reason.contains("sk-bad"),
            "reason leaked the key: {reason}"
        );
    }
}
