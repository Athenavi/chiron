//! 网关基地址解析：`health` 与 `settings` 共用同一套校验。
//!
//! 只接受 `http://` 或 `https://`，必须带主机；拒绝内嵌凭据、query 与 fragment。
//! 错误文案不回显原始 URL（可能含敏感 query）。

use reqwest::Url;

use crate::error::CliError;

/// 解析并规整网关基地址：忽略首尾空白与末尾 `/`。
///
/// `label` 只用于错误文案（如 `"health"`、`"gateway"`）。返回的 URL 已通过安全校验，
/// 调用方可直接追加 API 路径。
pub(crate) fn parse_base_url(base_url: &str, label: &str) -> Result<Url, CliError> {
    let raw = base_url.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Err(CliError::usage(format!("{label} URL must not be empty")));
    }
    let url = Url::parse(raw)
        .map_err(|error| CliError::usage(format!("{label} URL is not a valid URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::usage(format!(
            "{label} URL must use http:// or https://"
        )));
    }
    if url.host_str().is_none() {
        return Err(CliError::usage(format!("{label} URL must include a host")));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CliError::usage(format!(
            "{label} URL must not embed credentials"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CliError::usage(format!(
            "{label} URL must not contain a query string or fragment"
        )));
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_trailing_slashes_and_keeps_path_prefixes() {
        let url = parse_base_url("  http://127.0.0.1:8080/prefix///  ", "gateway")
            .expect("valid gateway URL");
        assert_eq!(url.as_str(), "http://127.0.0.1:8080/prefix");
    }

    #[test]
    fn rejects_unsafe_urls_without_echoing_credentials_or_queries() {
        for (input, expected) in [
            (" ", "must not be empty"),
            ("not a url", "not a valid URL"),
            ("ftp://127.0.0.1:8080", "must use http:// or https://"),
            (
                "http://user:password@127.0.0.1:8080",
                "must not embed credentials",
            ),
            ("http://127.0.0.1:8080/?token=secret", "query string"),
            ("http://127.0.0.1:8080#secret", "query string or fragment"),
        ] {
            let error = parse_base_url(input, "gateway").expect_err("must reject");
            assert_eq!(error.exit_code(), crate::EXIT_USAGE, "input: {input}");
            let message = error.to_string();
            assert!(message.contains(expected), "input: {input}: {message}");
            assert!(!message.contains("password"), "input: {input}: {message}");
            assert!(!message.contains("secret"), "input: {input}: {message}");
        }
    }
}
