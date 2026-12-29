//! Client configuration and base URL validation.

use std::time::Duration;

use url::Url;

use crate::error::ClientError;

/// Default timeout for a complete finite request (connect, send, response body).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for establishing a TCP/TLS connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default maximum buffered response body size, and SSE event size, in bytes (8 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Default delay before reconnecting an SSE stream that the server closed cleanly.
pub const DEFAULT_SSE_RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Validated configuration shared by all Chiron client transports.
///
/// A configuration starts from a gateway base URL. Only `http` and `https` URLs are
/// accepted; userinfo, query strings and fragments are rejected so credentials never end
/// up in URLs. A non-root path is preserved, which lets the client sit behind a reverse
/// proxy that mounts the gateway under a prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    base_url: Url,
    request_timeout: Duration,
    connect_timeout: Duration,
    max_response_bytes: usize,
    sse_reconnect_delay: Duration,
}

impl ClientConfig {
    /// Validate `base_url` and build a configuration with default limits.
    ///
    /// The URL must use `http` or `https`, carry a host, and contain no userinfo (`@`),
    /// query string, or fragment. Trailing slashes are removed from non-root paths in the
    /// normalized [`ClientConfig::base_url`] value; a root URL keeps its single `/`.
    pub fn new(base_url: &str) -> Result<Self, ClientError> {
        Ok(Self {
            base_url: validate_base_url(base_url)?,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            sse_reconnect_delay: DEFAULT_SSE_RECONNECT_DELAY,
        })
    }

    /// Set the timeout for one complete finite request.
    ///
    /// The timeout covers connecting, sending the request, and reading the whole response
    /// body. A zero duration is rejected with [`ClientError::Config`].
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::Config(
                "request timeout must be greater than zero".to_owned(),
            ));
        }
        self.request_timeout = timeout;
        Ok(self)
    }

    /// Set the timeout for establishing a TCP/TLS connection.
    ///
    /// A zero duration is rejected with [`ClientError::Config`]. Native builds apply this
    /// connect timeout to each request; the browser transport has no separate connect phase
    /// and relies on the total request timeout instead.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::Config(
                "connect timeout must be greater than zero".to_owned(),
            ));
        }
        self.connect_timeout = timeout;
        Ok(self)
    }

    /// Set the maximum buffered response body size, and SSE event size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_response_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        if limit == 0 {
            return Err(ClientError::Config(
                "maximum response size must be greater than zero".to_owned(),
            ));
        }
        self.max_response_bytes = limit;
        Ok(self)
    }

    /// Set the delay before reconnecting an SSE stream that the server closed cleanly.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_delay(mut self, delay: Duration) -> Result<Self, ClientError> {
        if delay.is_zero() {
            return Err(ClientError::Config(
                "SSE reconnect delay must be greater than zero".to_owned(),
            ));
        }
        self.sse_reconnect_delay = delay;
        Ok(self)
    }

    /// The normalized base URL, without trailing path slashes (except a root `/`), query,
    /// fragment, or userinfo.
    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    /// Timeout for one complete finite request.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Timeout for establishing a connection.
    ///
    /// Native builds apply this connect timeout to each request; the browser transport has
    /// no separate connect phase and relies on the total request timeout instead.
    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Maximum buffered response body, and SSE event, size in bytes.
    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Delay before reconnecting an SSE stream that ended cleanly.
    pub fn sse_reconnect_delay(&self) -> Duration {
        self.sse_reconnect_delay
    }

    /// Build an endpoint URL under the base URL, percent-encoding every path segment.
    ///
    /// Segments are treated as opaque path segments, so an id containing `/`, `?`, `#`
    /// or spaces can never change the path structure or introduce a query string.
    pub(crate) fn endpoint(&self, segments: &[&str]) -> Url {
        let mut url = self.base_url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }
}

fn validate_base_url(raw: &str) -> Result<Url, ClientError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config("base URL must not be empty".to_owned()));
    }
    if raw_authority_contains_at(trimmed) {
        return Err(ClientError::Config(
            "base URL must not contain userinfo".to_owned(),
        ));
    }

    let url = Url::parse(trimmed)
        .map_err(|_| ClientError::Config("base URL is not a valid absolute URL".to_owned()))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(ClientError::Config(format!(
                "base URL scheme must be http or https, got `{scheme}`"
            )));
        }
    }
    if url.host().is_none() {
        return Err(ClientError::Config(
            "base URL must include a host".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain userinfo".to_owned(),
        ));
    }
    if url.query().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain a query string".to_owned(),
        ));
    }
    if url.fragment().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain a fragment".to_owned(),
        ));
    }

    let canonical = url.as_str().trim_end_matches('/');
    Url::parse(canonical)
        .map_err(|_| ClientError::Config("base URL is not a valid absolute URL".to_owned()))
}

/// Whether the raw `scheme://authority...` part contains a `@` (userinfo separator).
///
/// This runs before parsing so even an empty userinfo such as `http://@host` is rejected.
fn raw_authority_contains_at(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    rest[..end].contains('@')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_and_normalizes_trailing_slashes() {
        let config = ClientConfig::new("http://127.0.0.1:8787").expect("plain http");
        assert_eq!(config.base_url(), "http://127.0.0.1:8787/");
        assert_eq!(config.request_timeout(), DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(config.connect_timeout(), DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(config.max_response_bytes(), DEFAULT_MAX_RESPONSE_BYTES);
        assert_eq!(config.sse_reconnect_delay(), DEFAULT_SSE_RECONNECT_DELAY);

        let config = ClientConfig::new("  https://gateway.example.test/api///  ").expect("https");
        assert_eq!(config.base_url(), "https://gateway.example.test/api");

        let root = ClientConfig::new("http://gateway.example.test/").expect("root");
        assert_eq!(root.base_url(), "http://gateway.example.test/");
    }

    #[test]
    fn rejects_non_http_schemes() {
        for raw in [
            "ftp://gateway.example.test",
            "file:///tmp/gateway",
            "ws://gateway.example.test",
            "javascript:alert(1)",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("scheme")),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn rejects_userinfo_query_fragment_and_garbage() {
        for raw in [
            "http://user:password@gateway.example.test",
            "http://user@gateway.example.test",
            "http://@gateway.example.test",
            "https://user:pw@127.0.0.1:8787/api",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("userinfo")),
                "{raw}: {error}"
            );
        }
        for raw in [
            "http://gateway.example.test/?token=abc",
            "http://gateway.example.test?",
            "http://gateway.example.test/api?x=1",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("query")),
                "{raw}: {error}"
            );
        }
        for raw in [
            "http://gateway.example.test/#fragment",
            "http://gateway.example.test/api#",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("fragment")),
                "{raw}: {error}"
            );
        }
        for raw in ["", "   ", "not a url", "gateway.example.test", "http://"] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(matches!(error, ClientError::Config(_)), "{raw}: {error}");
        }
    }

    #[test]
    fn builder_rejects_zero_limits() {
        let base = ClientConfig::new("http://127.0.0.1:1").expect("base");
        assert!(matches!(
            base.clone().with_request_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_connect_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_max_response_bytes(0),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_sse_reconnect_delay(Duration::ZERO),
            Err(ClientError::Config(_))
        ));

        let configured = base
            .with_request_timeout(Duration::from_millis(250))
            .expect("timeout")
            .with_connect_timeout(Duration::from_millis(100))
            .expect("connect")
            .with_max_response_bytes(1024)
            .expect("limit")
            .with_sse_reconnect_delay(Duration::from_millis(25))
            .expect("delay");
        assert_eq!(configured.request_timeout(), Duration::from_millis(250));
        assert_eq!(configured.connect_timeout(), Duration::from_millis(100));
        assert_eq!(configured.max_response_bytes(), 1024);
        assert_eq!(configured.sse_reconnect_delay(), Duration::from_millis(25));
    }

    #[test]
    fn endpoint_preserves_base_path_and_encodes_segments() {
        let config = ClientConfig::new("https://gateway.example.test/api").expect("config");
        assert_eq!(
            config.endpoint(&["v1", "sessions"]).as_str(),
            "https://gateway.example.test/api/v1/sessions"
        );
        assert_eq!(
            config
                .endpoint(&["v1", "sessions", "sess/a b?c#d"])
                .as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d"
        );

        let root = ClientConfig::new("http://127.0.0.1:8787").expect("config");
        assert_eq!(
            root.endpoint(&["v1", "auth", "session"]).as_str(),
            "http://127.0.0.1:8787/v1/auth/session"
        );
    }
}
