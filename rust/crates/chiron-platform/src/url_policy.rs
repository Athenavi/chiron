//! 出站 URL 守卫（SSRF 基础防线）。
//!
//! 负责两件事：一是校验 base URL 的语法与 scheme（只允许 `http`/`https`，禁止 userinfo、
//! 空白与控制字符）；二是阻断云元数据等已知危险 host。桌面端本地网关运行在回环地址，
//! 因此默认放行回环，但可通过 [`UrlPolicy`] 关闭。

use std::net::IpAddr;

use crate::PlatformError;

/// 已知的云元数据/内部发现主机名（小写、无尾点）。
const BLOCKED_HOSTS: [&str; 6] = [
    "metadata.google.internal",
    "metadata.goog",
    "metadata",
    "instance-data",
    "metadata.azure.com",
    "metadata.tencentyun.com",
];

/// 阿里云元数据地址。
const ALIYUN_METADATA_IPV4: [u8; 4] = [100, 100, 100, 200];

/// AWS IPv6 元数据地址 `fd00:ec2::254`。
const AWS_METADATA_IPV6: [u16; 8] = [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];

/// 出站 URL 校验策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlPolicy {
    /// 是否允许回环主机（`127.0.0.0/8`、`localhost`、`::1`）。
    ///
    /// 默认 `true`：桌面端的本地网关绑定在 `127.0.0.1`。团队/服务端场景或
    /// `network=offline` 模式下应设为 `false`。
    pub allow_loopback: bool,
}

impl Default for UrlPolicy {
    fn default() -> Self {
        Self {
            allow_loopback: true,
        }
    }
}

impl UrlPolicy {
    /// 返回拒绝一切回环地址的策略。
    pub fn deny_loopback() -> Self {
        Self {
            allow_loopback: false,
        }
    }

    /// 按本策略校验并解析 base URL。
    ///
    /// # 错误
    ///
    /// 语法非法、scheme 不是 http/https、含 userinfo/空白/控制字符/反斜杠时返回
    /// [`PlatformError::InvalidUrl`]；host 命中元数据阻断列表，或回环被策略禁止时返回
    /// [`PlatformError::BlockedHost`]。
    pub fn validate(&self, raw: &str) -> Result<BaseUrl, PlatformError> {
        let (scheme, rest) = split_scheme(raw)?;

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let tail = &rest[authority_end..];

        if authority.is_empty() {
            return Err(PlatformError::InvalidUrl("missing host".to_string()));
        }
        if authority.contains('@') {
            return Err(PlatformError::InvalidUrl(
                "userinfo is not allowed".to_string(),
            ));
        }

        let (host, port) = split_host_port(authority)?;
        validate_host(&host)?;

        if is_blocked_host(&host) {
            return Err(PlatformError::BlockedHost(host));
        }
        if is_loopback_host(&host) && !self.allow_loopback {
            return Err(PlatformError::BlockedHost(format!("loopback host {host}")));
        }

        Ok(BaseUrl {
            scheme,
            host,
            port,
            path: normalize_path(tail),
            raw: raw.to_string(),
        })
    }
}

/// 校验通过的 base URL 组成部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    /// 小写 scheme，只会是 `http` 或 `https`。
    pub scheme: String,
    /// 小写 host；IPv6 字面量不含方括号。
    pub host: String,
    /// 显式端口；未指定时为 `None`。
    pub port: Option<u16>,
    /// 规范化后的路径前缀，始终以 `/` 开头且不含尾部斜杠（根路径为 `/`）。
    pub path: String,
    /// 传给校验函数的原始字符串。
    pub raw: String,
}

impl BaseUrl {
    /// 返回 `scheme://host[:port]` 形式的 origin 字符串。
    pub fn origin(&self) -> String {
        match self.port {
            Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
            None => format!("{}://{}", self.scheme, self.host),
        }
    }
}

/// 使用默认策略（允许回环）校验 base URL。
///
/// # 错误
///
/// 见 [`UrlPolicy::validate`]。
pub fn validate_base_url(raw: &str) -> Result<BaseUrl, PlatformError> {
    UrlPolicy::default().validate(raw)
}

/// 使用显式策略校验 base URL。
///
/// # 错误
///
/// 见 [`UrlPolicy::validate`]。
pub fn validate_base_url_with_policy(
    raw: &str,
    policy: &UrlPolicy,
) -> Result<BaseUrl, PlatformError> {
    policy.validate(raw)
}

/// 判断 `host` 是否属于必须阻断的地址（云元数据、链路本地、未指定地址等）。
///
/// 输入可以是域名、IPv4/IPv6 字面量或带方括号的 IPv6；大小写与尾部点不敏感。
pub fn is_blocked_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host.is_empty() {
        return true;
    }
    if BLOCKED_HOSTS.contains(&host.as_str()) {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(ip) => is_blocked_ip(ip),
        Err(_) => false,
    }
}

/// 判断 `host` 是否为回环地址（`localhost`、`127.0.0.0/8`、`::1`）。
///
/// 输入可以是域名、IPv4/IPv6 字面量或带方括号的 IPv6；大小写与尾部点不敏感。
pub fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
        Err(_) => false,
    }
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            // 169.254.0.0/16：AWS/GCP/Azure/OpenStack 元数据与链路本地。
            v4.is_link_local()
                || v4.octets() == ALIYUN_METADATA_IPV4
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped));
            }
            v6.segments() == AWS_METADATA_IPV6 || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn split_scheme(raw: &str) -> Result<(String, &str), PlatformError> {
    if raw.is_empty() {
        return Err(PlatformError::InvalidUrl("url is empty".to_string()));
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(PlatformError::InvalidUrl(
            "url contains whitespace or control characters".to_string(),
        ));
    }
    if raw.contains('\\') {
        return Err(PlatformError::InvalidUrl(
            "url contains a backslash".to_string(),
        ));
    }

    let (scheme, rest) = raw
        .split_once("://")
        .ok_or_else(|| PlatformError::InvalidUrl("missing scheme".to_string()))?;
    let scheme = scheme.to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" => Ok((scheme, rest)),
        other => Err(PlatformError::InvalidUrl(format!(
            "unsupported scheme: {other}"
        ))),
    }
}

fn split_host_port(authority: &str) -> Result<(String, Option<u16>), PlatformError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| PlatformError::InvalidUrl("unterminated IPv6 literal".to_string()))?;
        let port = match after.strip_prefix(':') {
            Some(text) => Some(parse_port(text)?),
            None if after.is_empty() => None,
            None => {
                return Err(PlatformError::InvalidUrl(format!(
                    "unexpected characters after IPv6 literal: {after}"
                )));
            }
        };
        return Ok((host.to_ascii_lowercase(), port));
    }

    match authority.rsplit_once(':') {
        Some((host, text)) => Ok((host.to_ascii_lowercase(), Some(parse_port(text)?))),
        None => Ok((authority.to_ascii_lowercase(), None)),
    }
}

fn parse_port(text: &str) -> Result<u16, PlatformError> {
    if text.is_empty() {
        return Err(PlatformError::InvalidUrl("empty port".to_string()));
    }
    let port: u16 = text
        .parse()
        .map_err(|_| PlatformError::InvalidUrl(format!("invalid port: {text}")))?;
    if port == 0 {
        return Err(PlatformError::InvalidUrl(
            "port 0 is not allowed".to_string(),
        ));
    }
    Ok(port)
}

fn validate_host(host: &str) -> Result<(), PlatformError> {
    if host.is_empty() {
        return Err(PlatformError::InvalidUrl("missing host".to_string()));
    }
    let allowed = host
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'));
    if !allowed {
        return Err(PlatformError::InvalidUrl(format!(
            "host contains invalid characters: {host}"
        )));
    }
    Ok(())
}

fn normalize_path(tail: &str) -> String {
    let end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = tail[..end].trim_end_matches('/');
    if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_with_hosts() {
        let remote = validate_base_url("https://api.openai.com/v1").unwrap();
        assert_eq!(remote.scheme, "https");
        assert_eq!(remote.host, "api.openai.com");
        assert_eq!(remote.port, None);
        assert_eq!(remote.path, "/v1");
        assert_eq!(remote.origin(), "https://api.openai.com");

        let local = validate_base_url("http://127.0.0.1:8080").unwrap();
        assert_eq!(local.host, "127.0.0.1");
        assert_eq!(local.port, Some(8080));
        assert_eq!(local.path, "/");
        assert_eq!(local.origin(), "http://127.0.0.1:8080");

        let gateway = validate_base_url("http://localhost:11434/v1/").unwrap();
        assert_eq!(gateway.host, "localhost");
        assert_eq!(gateway.port, Some(11434));
        assert_eq!(gateway.path, "/v1");
    }

    #[test]
    fn accepts_ipv6_loopback_literal() {
        let parsed = validate_base_url("http://[::1]:9000/health").unwrap();
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, Some(9000));
        assert_eq!(parsed.path, "/health");
        assert!(is_loopback_host(&parsed.host));
    }

    #[test]
    fn rejects_malformed_or_disallowed_urls() {
        for input in [
            "",
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://",
            "https:///v1",
            "http://user:pass@example.com/v1",
            "http://user@example.com",
            "http://exa mple.com",
            "http://example.com\n",
            "http://example.com\t/v1",
            "https://example.com:0/v1",
            "https://example.com:99999/v1",
            "https://example.com:abc/v1",
            "http://[::1/v1",
            r"http://example.com\@evil.com",
        ] {
            assert!(
                validate_base_url(input).is_err(),
                "input should be rejected: {input:?}"
            );
        }
    }

    #[test]
    fn blocks_cloud_metadata_endpoints() {
        for input in [
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://100.100.100.200/latest/meta-data/",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://0.0.0.0:8080",
        ] {
            let err = validate_base_url(input).expect_err(input);
            assert!(
                matches!(err, PlatformError::BlockedHost(_)),
                "unexpected error for {input}: {err}"
            );
        }
    }

    #[test]
    fn loopback_can_be_denied_by_policy() {
        let policy = UrlPolicy::deny_loopback();
        for input in [
            "http://127.0.0.1:8080",
            "http://localhost:8080/v1",
            "http://[::1]:8080",
        ] {
            assert!(
                validate_base_url_with_policy(input, &policy).is_err(),
                "loopback must be rejected: {input}"
            );
        }
        let public = validate_base_url_with_policy("https://api.openai.com/v1", &policy).unwrap();
        assert_eq!(public.host, "api.openai.com");
    }

    #[test]
    fn blocked_host_detection_is_normalized() {
        assert!(is_blocked_host("169.254.169.254"));
        assert!(is_blocked_host("METADATA.GOOGLE.INTERNAL"));
        assert!(is_blocked_host("metadata.google.internal."));
        assert!(is_blocked_host("[::ffff:169.254.169.254]"));
        assert!(!is_blocked_host("api.openai.com"));
        assert!(!is_blocked_host("100.64.0.1"));
    }

    #[test]
    fn loopback_detection_covers_common_forms() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("prompt.localhost"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.1.2.3"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("example.com"));
        assert!(!is_loopback_host("169.254.169.254"));
    }
}
