//! Models 只读配置与真实探活路由。
//!
//! 路由由 [`crate::router`] 注册：
//! - `GET <models_path>`：返回当前注入 Provider 的安全只读描述，需要 `chat:read`；
//! - `POST <models_path>/probe`：对已注入 Provider 做一次最小真实探活，需要 `chat:write`。
//!
//! 安全边界：
//! - 描述只包含 provider 家族、协议、模型名、凭据是否已配置（布尔）、端点 origin 与是否
//!   支持探活；不包含 API key、`Authorization` 头、带用户信息/路径/query 的完整端点；
//! - 探活结果只包含稳定状态、分类码、是否可重试、可选上游 HTTP 状态、耗时与模型名，
//!   不转发上游错误正文；
//! - 未注入 Provider 时 `GET /v1/models` 返回 200 + `configured:false`（明确未配置状态），
//!   探活返回 503 `provider_unavailable`；探活失败（上游 401/403/500/超时）以 200 的
//!   `status:"failed"` 分类返回，绝不伪装为 ok；
//! - 探活有整体超时（[`crate::config::MODELS_PROBE_TIMEOUT`] 与 `request_timeout` 取小），
//!   同一时间全进程只允许一个探活请求，并发请求返回 429 `probe_in_progress`；
//! - 不提供 Provider 增删改、密钥写入或模型目录；这些能力尚未实现。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_engine::{ProviderInfo, ProviderProbeReport};
use serde::Serialize;

use crate::AppState;
use crate::config::{
    ERROR_CODE_PROBE_IN_PROGRESS, ERROR_CODE_PROVIDER_UNAVAILABLE, ERROR_MESSAGE_PROBE_IN_PROGRESS,
    ERROR_MESSAGE_PROVIDER_UNAVAILABLE, MODELS_PROBE_TIMEOUT, MODELS_REASON_NOT_CONFIGURED,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{require_permission, success_json};

/// 全进程探活闸门：同一时刻最多一个真实上游探活请求。
#[derive(Default)]
pub(crate) struct ProbeGate {
    in_flight: AtomicBool,
}

impl ProbeGate {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 原子占用探活名额；已有探活进行中时返回 `None`。
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<ProbePermit> {
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(ProbePermit {
            gate: Arc::clone(self),
        })
    }
}

/// 探活名额守卫；释放（含取消/超时返回）时清除占用。
pub(crate) struct ProbePermit {
    gate: Arc<ProbeGate>,
}

impl Drop for ProbePermit {
    fn drop(&mut self) {
        self.gate.in_flight.store(false, Ordering::Release);
    }
}

/// `GET /v1/models` 的 `data`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsResponse {
    /// 网关是否注入了 Provider。
    pub configured: bool,
    /// Provider 的安全只读描述；未配置时为 `None`。
    pub provider: Option<ProviderView>,
    /// 未配置原因码；已配置时为 `None`。
    pub reason: Option<&'static str>,
}

impl ModelsResponse {
    fn not_configured() -> Self {
        Self {
            configured: false,
            provider: None,
            reason: Some(MODELS_REASON_NOT_CONFIGURED),
        }
    }
}

/// Provider 的安全只读描述（不含密钥/完整端点）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderView {
    /// Provider 家族。
    pub provider_type: &'static str,
    /// 协议。
    pub protocol: &'static str,
    /// 模型名。
    pub model: Option<String>,
    /// 是否已配置凭据（仅布尔值）。
    pub credentials_configured: bool,
    /// 端点 origin（`scheme://host[:port]`）。
    pub endpoint_origin: Option<String>,
    /// 是否支持真实探活。
    pub probe_supported: bool,
}

impl From<ProviderInfo> for ProviderView {
    fn from(info: ProviderInfo) -> Self {
        Self {
            provider_type: info.provider_type,
            protocol: info.protocol,
            model: info.model,
            credentials_configured: info.credentials_configured,
            endpoint_origin: info.endpoint_origin,
            probe_supported: info.probe_supported,
        }
    }
}

/// `POST /v1/models/probe` 的 `data`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeResponse {
    /// `ok` / `failed` / `unsupported`。
    pub status: &'static str,
    /// 稳定结果码。
    pub code: &'static str,
    /// 重试同一请求是否可能成功。
    pub retryable: bool,
    /// 上游 HTTP 状态码（仅非 2xx 失败时存在）。
    pub http_status: Option<u16>,
    /// 探活耗时（毫秒）。
    pub latency_ms: u64,
    /// 被探测的模型名。
    pub model: Option<String>,
}

impl From<ProviderProbeReport> for ModelProbeResponse {
    fn from(report: ProviderProbeReport) -> Self {
        Self {
            status: report.status.as_str(),
            code: report.code,
            retryable: report.retryable,
            http_status: report.http_status,
            latency_ms: report.latency_ms,
            model: report.model,
        }
    }
}

/// `GET <models_path>`：读取当前注入 Provider 的只读配置。
///
/// 状态码：200（含 `configured:false` 的明确未配置状态）；401 未认证；403 缺少 `chat:read`。
pub(crate) async fn read_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let payload = match state.agent() {
        Some(agent) => ModelsResponse {
            configured: true,
            provider: Some(ProviderView::from(agent.provider_info())),
            reason: None,
        },
        None => ModelsResponse::not_configured(),
    };
    success_json(StatusCode::OK, payload)
}

/// `POST <models_path>/probe`：对注入 Provider 做一次最小真实探活。
///
/// 状态码：
/// - 200：探活已执行，`data.status` 为真实 `ok` / `failed` / `unsupported`；
/// - 401 / 403：网关鉴权失败（未认证/缺少 `chat:write`）；
/// - 429 `probe_in_progress`：已有探活进行中；
/// - 503 `provider_unavailable`：没有注入 Provider。
pub(crate) async fn probe_models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        return response;
    }
    let Some(agent) = state.agent().cloned() else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_PROVIDER_UNAVAILABLE,
            ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
        );
    };
    let info = agent.provider_info();
    if !info.probe_supported {
        return success_json(
            StatusCode::OK,
            ModelProbeResponse::from(ProviderProbeReport::unsupported(info.model)),
        );
    }
    let Some(_permit) = state.model_probe_gate().try_acquire() else {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            ERROR_CODE_PROBE_IN_PROGRESS,
            ERROR_MESSAGE_PROBE_IN_PROGRESS,
        );
    };
    let timeout = state.config().request_timeout.min(MODELS_PROBE_TIMEOUT);
    let started = Instant::now();
    let report = match tokio::time::timeout(timeout, agent.probe_provider()).await {
        Ok(report) => report,
        Err(_) => {
            let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            ProviderProbeReport::timeout(info.model, elapsed)
        }
    };
    success_json(StatusCode::OK, ModelProbeResponse::from(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_engine::ProviderProbeStatus;

    #[test]
    fn probe_gate_allows_only_one_in_flight_probe() {
        let gate = Arc::new(ProbeGate::new());
        let first = gate.try_acquire().expect("first probe is admitted");
        assert!(
            gate.try_acquire().is_none(),
            "second probe must be rejected"
        );
        drop(first);
        assert!(
            gate.try_acquire().is_some(),
            "gate must reopen after the probe ends"
        );
    }

    #[test]
    fn probe_response_maps_status_and_keeps_only_safe_fields() {
        let response = ModelProbeResponse::from(ProviderProbeReport::failed(
            &chiron_engine::ProviderError::new("upstream secret sk-test do not expose")
                .with_code("provider_http_status")
                .with_http_status(401)
                .with_retryable(false),
            Some("gpt-test".to_owned()),
            42,
        ));
        assert_eq!(response.status, "failed");
        assert_eq!(
            response.code,
            chiron_engine::config::PROBE_CODE_UPSTREAM_UNAUTHORIZED
        );
        assert_eq!(response.http_status, Some(401));
        assert!(!response.retryable);
        assert_eq!(response.latency_ms, 42);
        assert_eq!(response.model.as_deref(), Some("gpt-test"));

        let unsupported = ModelProbeResponse::from(ProviderProbeReport::unsupported(None));
        assert_eq!(
            unsupported.status,
            ProviderProbeStatus::Unsupported.as_str()
        );
        assert_eq!(
            unsupported.code,
            chiron_engine::config::PROBE_CODE_UNSUPPORTED
        );

        // 结果 DTO 不包含自由的错误文案或密钥字段。
        let serialized = serde_json::to_string(&response).expect("serialize probe response");
        assert!(!serialized.contains("sk-test"));
        assert!(!serialized.contains("do not expose"));
        assert!(!serialized.contains("message"));
        assert!(!serialized.contains("apiKey"));
    }

    #[test]
    fn unconfigured_models_response_is_explicit_and_has_no_provider() {
        let payload = ModelsResponse::not_configured();
        assert!(!payload.configured);
        assert!(payload.provider.is_none());
        assert_eq!(payload.reason, Some(MODELS_REASON_NOT_CONFIGURED));
    }
}
