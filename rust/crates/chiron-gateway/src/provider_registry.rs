//! 持久化 Provider 记录 → 可运行 `chiron-engine` Provider 的构造与运行时解析。
//!
//! 凭据**只**来自记录中保存的环境变量名引用：构造时从进程环境读取，不回写数据库、不进入
//! 日志或响应；`Debug` 不实现 Provider 的密钥细节。当前仅支持 OpenAI-compatible
//! Chat Completions，模型取记录的 `default_model`。

use std::fmt;
use std::sync::Arc;

use chiron_engine::{
    ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Provider, ProviderError,
    ProviderFuture, ProviderInfo, ProviderRequest,
};
use chiron_store::{ProviderKind, ProviderRecord};

use crate::{AgentService, AppState};

/// 已构造好的、可用于一次真实 Provider 调用的运行配置。
pub(crate) struct BuiltProvider {
    /// 真实 Provider 实例。
    pub(crate) provider: Arc<dyn Provider>,
    /// 本轮使用的模型名（记录的 `default_model`）。
    pub(crate) model: String,
    /// 需要在错误/事件中精确脱敏的密钥（仅进程内使用）。
    pub(crate) redacted_secrets: Vec<String>,
}

/// 无可用 Provider 时的占位实现。
///
/// 仅用于让 Agent 运行时（会话占用、工具注册、审批登记等）在尚未配置 Provider 时仍然
/// 存在；真实回合选择 Provider 时若数据库注册表无默认、且没有环境变量回退，调用方在
/// 构造 Provider 前就会拒绝，不会调用本占位实现的 `stream`。直接调用时明确失败，不伪造
/// 任何模型输出。
struct UnconfiguredProvider;

impl Provider for UnconfiguredProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        Box::pin(async { Err(ProviderError::new("no model provider is configured")) })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo::unknown()
    }
}

/// 构造“无回退 Provider”的占位实例。
pub(crate) fn unconfigured_provider() -> Arc<dyn Provider> {
    Arc::new(UnconfiguredProvider)
}

impl fmt::Debug for BuiltProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BuiltProvider")
            .field("provider", &"<provider>")
            .field("model", &self.model)
            .field("redacted_secrets", &self.redacted_secrets.len())
            .finish()
    }
}

/// 构造 Provider 失败的原因；不包含密钥或完整端点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderBuildError {
    /// 记录中的 kind 不是当前支持的协议。
    UnsupportedKind,
    /// 引用的环境变量缺失或为空。
    CredentialUnavailable,
    /// base URL / 模型等配置未通过引擎校验。
    InvalidConfig,
}

/// 运行时解析默认 Provider 的失败类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderResolveError {
    /// 读取注册表失败（数据库不可用/损坏）。
    Store,
    /// 默认 Provider 存在但当前无法构造（例如引用的环境变量缺失）。
    Provider(ProviderBuildError),
    /// Agent Profile 指定了模型名，但没有任何启用的 Provider 提供该模型，且旧环境变量
    /// Provider 也不是为该模型配置的。调用方必须失败，不能静默改用默认 Provider / 其它模型。
    NoProviderForModel,
}

/// 客户端安全描述“凭据是否已配置”：有环境变量引用且当前进程环境中非空。
///
/// 无环境变量引用（keyless 端点）返回 `false`；这只表示没有配置凭据引用，不表示端点不可用。
pub(crate) fn credential_configured(record: &ProviderRecord) -> bool {
    record
        .api_key_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

/// 用进程环境解析凭据并构造真实 Provider。
pub(crate) fn build_provider(record: &ProviderRecord) -> Result<BuiltProvider, ProviderBuildError> {
    build_provider_with_lookup(record, |name| std::env::var(name).ok())
}

/// 与 [`build_provider`] 相同，但用显式查表函数读取凭据（便于无环境变量污染的测试）。
pub(crate) fn build_provider_with_lookup<F>(
    record: &ProviderRecord,
    lookup: F,
) -> Result<BuiltProvider, ProviderBuildError>
where
    F: Fn(&str) -> Option<String>,
{
    build_provider_for_model_with_lookup(record, &record.default_model, lookup)
}

/// 用记录中除模型外的配置与**指定的模型名**构造真实 Provider。
///
/// 用于 Agent Profile 指定 `model` 的运行：Provider 的 Chat Completions 请求必须发送
/// Profile 选择的模型，而不是该记录的 `default_model`。凭据解析规则与 [`build_provider`] 相同。
pub(crate) fn build_provider_with_model(
    record: &ProviderRecord,
    model: &str,
) -> Result<BuiltProvider, ProviderBuildError> {
    build_provider_for_model_with_lookup(record, model, |name| std::env::var(name).ok())
}

fn build_provider_for_model_with_lookup<F>(
    record: &ProviderRecord,
    model: &str,
    lookup: F,
) -> Result<BuiltProvider, ProviderBuildError>
where
    F: Fn(&str) -> Option<String>,
{
    if record.kind != ProviderKind::OpenAiCompatible {
        return Err(ProviderBuildError::UnsupportedKind);
    }
    let api_key = match record.api_key_env.as_deref() {
        Some(name) => lookup(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .ok_or(ProviderBuildError::CredentialUnavailable)?,
        None => String::new(),
    };
    let config = OpenAiCompatibleConfig::new(
        record.base_url.clone(),
        model.to_owned(),
        ApiKey::new(api_key.clone()),
    );
    let provider =
        OpenAiCompatibleProvider::new(config).map_err(|_| ProviderBuildError::InvalidConfig)?;
    let redacted_secrets = if api_key.is_empty() {
        Vec::new()
    } else {
        vec![api_key]
    };
    Ok(BuiltProvider {
        provider: Arc::new(provider),
        model: model.to_owned(),
        redacted_secrets,
    })
}

/// 解析本轮应使用的默认 Provider。
///
/// 没有注册表（非 SQLite 状态）或没有启用中的默认 Provider 时返回 `Ok(None)`，调用方继续
/// 使用旧的环境变量 Provider；读取存储失败返回 `Err(Store)`（不静默回退）；默认记录存在但
/// 构造失败返回 `Err(Provider(..))`（不静默回退）。
pub(crate) fn resolve_turn_provider(
    state: &AppState,
) -> Result<Option<BuiltProvider>, ProviderResolveError> {
    let Some(store) = state.model_provider_store() else {
        return Ok(None);
    };
    let record = store
        .get_default_provider()
        .map_err(|_| ProviderResolveError::Store)?;
    let Some(record) = record else {
        return Ok(None);
    };
    build_provider(&record)
        .map(Some)
        .map_err(ProviderResolveError::Provider)
}

/// 解析一次 Agent Profile 运行应使用的 Provider 与模型。
///
/// - `requested_model` 为空（Profile 未配置 `model`）：语义与 [`resolve_turn_provider`]
///   完全相同——启用中的默认 Provider 优先；没有时返回 `Ok(None)`，由调用方沿用旧环境变量
///   Provider；
/// - `requested_model` 非空：只接受**启用的、`models` 列表包含该模型名**的注册表 Provider，
///   默认 Provider 优先（`list_providers` 已按默认优先、名称排序），否则按该顺序取第一个。
///   命中的记录以请求的模型名构造（不是记录的 `default_model`）；构造失败直接返回
///   `Provider(..)`，不尝试下一个匹配项；
/// - 注册表没有匹配时：只有当旧环境变量 Provider 已配置且其模型就是这个模型名
///   （[`AgentService::model`] 或 Provider 自报的模型）才返回 `Ok(None)` 沿用旧 Provider；
///   否则返回 [`ProviderResolveError::NoProviderForModel`]，绝不静默换模型或改用默认 Provider。
pub(crate) fn resolve_profile_provider(
    state: &AppState,
    agent: &AgentService,
    requested_model: Option<&str>,
) -> Result<Option<BuiltProvider>, ProviderResolveError> {
    let Some(model) = requested_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return resolve_turn_provider(state);
    };
    if let Some(store) = state.model_provider_store() {
        let records = store
            .list_providers()
            .map_err(|_| ProviderResolveError::Store)?;
        if let Some(record) = records
            .into_iter()
            .find(|record| record.enabled && record.models.iter().any(|item| item == model))
        {
            return build_provider_with_model(&record, model)
                .map(Some)
                .map_err(ProviderResolveError::Provider);
        }
    }
    if legacy_provider_matches_model(agent, model) {
        Ok(None)
    } else {
        Err(ProviderResolveError::NoProviderForModel)
    }
}

/// 旧环境变量 Provider 是否正是为 `model` 配置的（未配置回退 Provider 时恒为 false）。
fn legacy_provider_matches_model(agent: &AgentService, model: &str) -> bool {
    agent.has_fallback_provider()
        && (agent.model() == Some(model) || agent.provider().info().model.as_deref() == Some(model))
}

#[cfg(test)]
mod tests {
    use chiron_store::{ProviderKind, ProviderRecord};

    use super::{ProviderBuildError, build_provider_with_lookup};

    fn record(api_key_env: Option<&str>, base_url: &str) -> ProviderRecord {
        ProviderRecord {
            id: "prov_test".to_owned(),
            name: "Test".to_owned(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: base_url.to_owned(),
            api_key_env: api_key_env.map(str::to_owned),
            models: vec!["model-test".to_owned()],
            default_model: "model-test".to_owned(),
            enabled: true,
            is_default: false,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[tokio::test]
    async fn env_reference_is_resolved_without_storing_the_key_in_the_record() {
        let record = record(Some("TEST_PROVIDER_KEY"), "http://127.0.0.1:9/v1");
        let missing =
            build_provider_with_lookup(&record, |_| None).expect_err("missing env must fail");
        assert_eq!(missing, ProviderBuildError::CredentialUnavailable);

        let built = build_provider_with_lookup(&record, |name| {
            (name == "TEST_PROVIDER_KEY").then(|| "sk-unit-secret-0123456789".to_owned())
        })
        .expect("env credential builds provider");
        assert_eq!(built.model, "model-test");
        assert_eq!(built.redacted_secrets.len(), 1);
        let info = built.provider.info();
        assert!(info.credentials_configured);
        assert_eq!(info.endpoint_origin.as_deref(), Some("http://127.0.0.1:9"));
        let debug = format!("{info:?}");
        assert!(!debug.contains("sk-unit-secret"));
        let generic_debug = format!("{built:?}");
        assert!(!generic_debug.contains("sk-unit-secret"));
        // 记录本身只含环境变量名。
        let record_debug = format!("{record:?}");
        assert!(record_debug.contains("TEST_PROVIDER_KEY"));
        assert!(!record_debug.contains("sk-unit-secret"));
    }

    #[tokio::test]
    async fn keyless_and_invalid_config_are_classified() {
        let keyless = build_provider_with_lookup(&record(None, "http://127.0.0.1:9/v1"), |_| {
            panic!("keyless provider must not read any environment variable")
        })
        .expect("keyless provider");
        assert!(keyless.redacted_secrets.is_empty());
        assert!(!keyless.provider.info().credentials_configured);

        let invalid = build_provider_with_lookup(&record(None, "ftp://example.test/v1"), |_| None)
            .expect_err("unsupported scheme must fail");
        assert_eq!(invalid, ProviderBuildError::InvalidConfig);

        let with_credentials = build_provider_with_lookup(
            &record(Some("EMPTY_PROVIDER_KEY"), "http://127.0.0.1:9/v1"),
            |_| Some("   ".to_owned()),
        )
        .expect_err("blank env value must fail");
        assert_eq!(with_credentials, ProviderBuildError::CredentialUnavailable);
    }
}
