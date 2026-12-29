//! `health`：请求运行中网关的 `/healthz` 并校验 `{"status":"ok"}`。
//!
//! 只依赖 `reqwest` + `serde_json`，不修改 `chiron-client`；`--url` 是网关基地址，支持保留
//! 路径前缀（反代场景），自动追加 `/healthz`。重定向不跟随（3xx 视为非 2xx 失败），并绕过
//! 系统代理直连目标地址，避免回环健康检查被代理环境变量劫持。

use std::fmt;
use std::time::Duration;

use chiron_gateway::config::{DEFAULT_HEALTH_PATH, HEALTH_STATUS_OK};
use reqwest::Url;
use serde_json::Value;

use crate::error::CliError;

/// 默认网关基地址。
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080";
/// 建立 TCP/TLS 连接的超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 整个健康检查请求（含读取响应体）的超时。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// 成功健康检查的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    /// 实际请求的完整健康检查端点（以 [`DEFAULT_HEALTH_PATH`] 结尾）。
    pub endpoint: String,
    /// HTTP 状态码（一定在 2xx 范围内）。
    pub status: u16,
}

impl fmt::Display for HealthReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "health check passed: {} returned HTTP {} with {{\"status\":\"ok\"}}",
            self.endpoint, self.status
        )
    }
}

/// 把网关基地址规整为健康检查端点 URL。
///
/// 规则：
/// - 只接受 `http://` 或 `https://`，必须带主机；拒绝内嵌凭据、query 与 fragment；
/// - 忽略首尾空白与末尾的 `/`；
/// - 路径已经以 `/healthz` 结尾时直接使用；否则在其后追加 `/healthz`
///   （`http://host:port/prefix` → `http://host:port/prefix/healthz`）。
///
/// 非法输入返回 [`CliError::Usage`]；错误文案不回显原始 URL（可能含敏感 query）。
pub fn health_endpoint(base_url: &str) -> Result<Url, CliError> {
    let raw = base_url.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err(CliError::usage("health URL must not be empty"));
    }
    let mut url = Url::parse(raw)
        .map_err(|error| CliError::usage(format!("health URL is not a valid URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::usage("health URL must use http:// or https://"));
    }
    if url.host_str().is_none() {
        return Err(CliError::usage("health URL must include a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CliError::usage("health URL must not embed credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CliError::usage(
            "health URL must not contain a query string or fragment",
        ));
    }
    if !url.path().ends_with(DEFAULT_HEALTH_PATH) {
        url.path_segments_mut()
            .map_err(|()| CliError::usage("health URL cannot be used as a base URL"))?
            .pop_if_empty()
            .push(DEFAULT_HEALTH_PATH.trim_start_matches('/'));
    }
    Ok(url)
}

/// 请求 `<base_url>/healthz` 并校验响应。
///
/// 成功条件：HTTP 状态码为 2xx，且响应体是 JSON 对象、`status` 字段等于 `"ok"`（允许额外
/// 字段）。以下情况返回 [`CliError::Runtime`]（退出码 1）并带清晰文案：连接失败/超时、
/// 任一非 2xx 状态（含 3xx，不跟随重定向）、响应体不是合法 JSON、`status` 不是 `"ok"`。
/// 校验失败不会把响应体内容写入错误文案。
pub async fn check_health(base_url: &str) -> Result<HealthReport, CliError> {
    let endpoint = health_endpoint(base_url)?;
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent(concat!("chiron-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| CliError::runtime(format!("failed to build HTTP client: {error}")))?;

    let response = client.get(endpoint.clone()).send().await.map_err(|error| {
        CliError::runtime(format!("health check failed: GET {endpoint}: {error}"))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(CliError::runtime(format!(
            "health check failed: GET {endpoint} returned HTTP {status}"
        )));
    }
    let body = response.bytes().await.map_err(|error| {
        CliError::runtime(format!(
            "health check failed: reading response from GET {endpoint}: {error}"
        ))
    })?;
    let payload: Value = serde_json::from_slice(&body).map_err(|error| {
        CliError::runtime(format!(
            "health check failed: GET {endpoint} returned invalid JSON: {error}"
        ))
    })?;
    let healthy = payload
        .as_object()
        .and_then(|object| object.get("status"))
        .and_then(Value::as_str)
        == Some(HEALTH_STATUS_OK);
    if !healthy {
        return Err(CliError::runtime(format!(
            "health check failed: GET {endpoint} returned an unexpected payload; expected {{\"status\":\"ok\"}}"
        )));
    }
    Ok(HealthReport {
        endpoint: endpoint.to_string(),
        status: status.as_u16(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_keeps_prefixes_and_appends_the_health_path() {
        let cases = [
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080/healthz"),
            ("http://127.0.0.1:8080/", "http://127.0.0.1:8080/healthz"),
            (
                "http://127.0.0.1:8080/healthz",
                "http://127.0.0.1:8080/healthz",
            ),
            (
                "http://127.0.0.1:8080/healthz/",
                "http://127.0.0.1:8080/healthz",
            ),
            (
                "  http://127.0.0.1:8080/prefix  ",
                "http://127.0.0.1:8080/prefix/healthz",
            ),
            (
                "http://127.0.0.1:8080/prefix/",
                "http://127.0.0.1:8080/prefix/healthz",
            ),
            (
                "https://gateway.example.test/api/v1/healthz",
                "https://gateway.example.test/api/v1/healthz",
            ),
            (
                "https://gateway.example.test/api/v1/healthz/",
                "https://gateway.example.test/api/v1/healthz",
            ),
            ("http://[::1]:8080/", "http://[::1]:8080/healthz"),
            (
                "http://127.0.0.1:8080/xhealthz",
                "http://127.0.0.1:8080/xhealthz/healthz",
            ),
        ];
        for (input, expected) in cases {
            let endpoint = health_endpoint(input).expect("must normalize");
            assert_eq!(endpoint.as_str(), expected, "input: {input}");
        }
    }

    #[test]
    fn invalid_urls_are_rejected_without_echoing_sensitive_input() {
        for (input, expected) in [
            ("", "must not be empty"),
            ("   ", "must not be empty"),
            ("not a url", "not a valid URL"),
            ("ftp://127.0.0.1:8080", "must use http:// or https://"),
            (
                "http://user:password@127.0.0.1:8080",
                "must not embed credentials",
            ),
            ("http://127.0.0.1:8080?token=secret", "query string"),
            ("http://127.0.0.1:8080#fragment", "query string or fragment"),
            ("http://127.0.0.1:99999", "not a valid URL"),
        ] {
            let error = health_endpoint(input).expect_err("must reject");
            assert!(matches!(error, CliError::Usage(_)), "{input}: {error}");
            let message = error.to_string();
            assert!(message.contains(expected), "{input}: {message}");
            assert!(!message.contains("password"), "{input}: {message}");
            assert!(!message.contains("secret"), "{input}: {message}");
        }
    }
}
