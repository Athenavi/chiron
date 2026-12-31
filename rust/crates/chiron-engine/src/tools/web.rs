//! `web_fetch`：仅 `http`/`https` 的 GET，带 SSRF 守卫、有限重定向、类型/大小限制、超时与取消。
//!
//! 每一跳（初始 URL 与每个 `Location`）都重新走 `chiron-platform` 的 URL 语法/凭据/已知
//! 元数据主机检查，并额外拒绝回环（生产配置）、私网、链路本地、CGNAT、文档/基准网段、
//! IPv6 ULA/链路本地/NAT64/6to4 等非公网地址。域名在请求前解析并检查**所有**返回地址，
//! 然后用 `reqwest::ClientBuilder::resolve_to_addrs` 把该域名钉到已检查的地址，避免 DNS
//! 重绑定。重定向由本工具手动处理：不自动跟随、不携带凭据、不转发 Cookie。
//!
//! 生产默认配置（[`WebFetchConfig::default`]）拒绝一切回环目标。只有显式调用
//! `#[doc(hidden)]` 的 [`WebFetchConfig::for_local_tests_only`] 才允许回环，用于真实本地
//! HTTP stub 测试；工具注册表与 [`WebFetchTool::new`] 从不使用它。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use chiron_platform::url_policy::UrlPolicy;
use futures_util::StreamExt;
use reqwest::Url;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use serde_json::{Map, Value, json};

use crate::client::CancelHandle;
use crate::{Tool, ToolContext, ToolDefinition, ToolError, ToolFuture};

use super::args::{optional_u64, reject_unknown_arguments, required_string};

/// 工具名。
pub const WEB_FETCH_TOOL: &str = "web_fetch";
/// 默认超时（毫秒）。
pub const WEB_FETCH_DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// 允许的最大超时（毫秒）。
pub const WEB_FETCH_MAX_TIMEOUT_MS: u64 = 60_000;
/// 默认响应体上限（字节）。
pub const WEB_FETCH_DEFAULT_MAX_BYTES: usize = 512 * 1024;
/// 允许配置的最大响应体上限（字节）。
pub const WEB_FETCH_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// 默认最大重定向次数。
pub const WEB_FETCH_DEFAULT_MAX_REDIRECTS: usize = 5;

/// `web_fetch` 配置。字段私有，避免调用方误把回环测试开关带进生产。
#[derive(Debug, Clone)]
pub struct WebFetchConfig {
    max_body_bytes: usize,
    timeout: Duration,
    max_redirects: usize,
    allow_loopback_for_tests: bool,
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: WEB_FETCH_DEFAULT_MAX_BYTES,
            timeout: Duration::from_millis(WEB_FETCH_DEFAULT_TIMEOUT_MS),
            max_redirects: WEB_FETCH_DEFAULT_MAX_REDIRECTS,
            allow_loopback_for_tests: false,
        }
    }
}

impl WebFetchConfig {
    /// 生产安全默认配置：拒绝回环与一切非公网目标。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置响应体字节上限（限制在 1 字节到 2 MiB 之间）。
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes.clamp(1, WEB_FETCH_MAX_BODY_BYTES);
        self
    }

    /// 设置整体超时（限制在 1 毫秒到 60 秒之间）。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.clamp(
            Duration::from_millis(1),
            Duration::from_millis(WEB_FETCH_MAX_TIMEOUT_MS),
        );
        self
    }

    /// 设置最大重定向次数（限制在 0 到 20 之间）。
    pub fn with_max_redirects(mut self, redirects: usize) -> Self {
        self.max_redirects = redirects.min(20);
        self
    }

    /// **仅供测试**：允许回环目标（`127.0.0.0/8`、`localhost`、`::1`）以驱动真实本地 stub。
    ///
    /// 该构造器不会出现在生产工具注册表或 [`WebFetchTool::new`] 的配置里。私网、链路本地、
    /// 云元数据等目标即使在此配置下仍被拒绝。绝不能在面向用户的路径中调用。
    #[doc(hidden)]
    pub fn for_local_tests_only() -> Self {
        Self {
            allow_loopback_for_tests: true,
            ..Self::default()
        }
    }
}

/// `web_fetch` 工具。
pub struct WebFetchTool {
    config: WebFetchConfig,
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WebFetchTool {
    /// 生产默认工具：拒绝回环、私网、元数据等目标。
    pub fn new() -> Self {
        Self {
            config: WebFetchConfig::default(),
        }
    }

    /// 使用显式配置构造（例如更小的上限；回环测试开关见
    /// [`WebFetchConfig::for_local_tests_only`]）。
    pub fn with_config(config: WebFetchConfig) -> Self {
        Self { config }
    }

    async fn run(
        &self,
        arguments: Map<String, Value>,
        cancel: &CancelHandle,
    ) -> Result<String, ToolError> {
        reject_unknown_arguments(&arguments, &["url", "timeout_ms"])?;
        let raw_url = required_string(&arguments, "url")?;
        if raw_url.trim().is_empty() {
            return Err(ToolError::new("url must not be empty"));
        }
        let timeout_ms = optional_u64(&arguments, "timeout_ms")?
            .unwrap_or_else(|| self.config.timeout.as_millis() as u64);
        if timeout_ms == 0 || timeout_ms > WEB_FETCH_MAX_TIMEOUT_MS {
            return Err(ToolError::new(format!(
                "timeout_ms must be between 1 and {WEB_FETCH_MAX_TIMEOUT_MS}"
            )));
        }
        let timeout = Duration::from_millis(timeout_ms);
        let fetched = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ToolError::new("web_fetch cancelled")),
            result = tokio::time::timeout(timeout, self.fetch_inner(&raw_url)) => match result {
                Ok(inner) => inner,
                Err(_) => Err(ToolError::new(format!(
                    "web_fetch timed out after {timeout_ms} ms"
                ))),
            },
        }?;
        Ok(fetched.to_string())
    }

    async fn fetch_inner(&self, raw_url: &str) -> Result<Value, ToolError> {
        let allow_loopback = self.config.allow_loopback_for_tests;
        let mut current = validate_url(raw_url, allow_loopback)?;
        let mut redirects = 0usize;
        loop {
            let pinned = resolve_and_check(&current, allow_loopback).await?;
            let client = build_client(&current, pinned)?;
            let response = client.get(current.clone()).send().await.map_err(|error| {
                ToolError::new(format!("web_fetch request failed: {}", error.without_url()))
            })?;
            let status = response.status();
            if status.is_redirection() {
                let Some(location) = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                else {
                    return Err(ToolError::new(
                        "web_fetch redirect response is missing a valid Location header",
                    ));
                };
                if redirects >= self.config.max_redirects {
                    return Err(ToolError::new(format!(
                        "web_fetch exceeded the redirect limit of {}",
                        self.config.max_redirects
                    )));
                }
                let next = current
                    .join(location)
                    .map_err(|_| ToolError::new("web_fetch redirect location is invalid"))?;
                current = validate_url(next.as_str(), allow_loopback)?;
                redirects += 1;
                continue;
            }
            if !status.is_success() {
                return Err(ToolError::new(format!(
                    "web_fetch received HTTP status {}",
                    status.as_u16()
                )));
            }
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolError::new(
                        "web_fetch rejected the response: missing Content-Type; only text and JSON responses are accepted",
                    )
                })?;
            if !is_allowed_content_type(&content_type) {
                return Err(ToolError::new(format!(
                    "web_fetch rejected the response content type '{content_type}'; only text and JSON responses are accepted"
                )));
            }
            let mut body: Vec<u8> = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|error| {
                    ToolError::new(format!(
                        "web_fetch failed while reading the response body: {}",
                        error.without_url()
                    ))
                })?;
                if body.len().saturating_add(chunk.len()) > self.config.max_body_bytes {
                    return Err(ToolError::new(format!(
                        "web_fetch response body exceeds the {} byte limit",
                        self.config.max_body_bytes
                    )));
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(json!({
                "url": current.as_str(),
                "status": status.as_u16(),
                "content_type": content_type,
                "body": String::from_utf8_lossy(&body),
                "bytes": body.len(),
                "redirects": redirects,
            }));
        }
    }
}

impl Tool for WebFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: WEB_FETCH_TOOL.to_owned(),
            description: "Fetch an http/https URL with GET (no credentials, cookies or custom headers). Redirects are followed up to a limit and every hop is validated. Loopback, private, link-local, CGNAT, cloud metadata, documentation and other non-public destinations are rejected, including hostnames that resolve to them; DNS results are pinned for the request. The response must have a text/*, JSON or XML content type and is capped by size. The body is returned as text in JSON. Requires no approval.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Absolute http or https URL to fetch."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": WEB_FETCH_MAX_TIMEOUT_MS,
                        "description": "Optional overall timeout in milliseconds; defaults to 15000 and is capped at 60000."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async move {
            let cancel = CancelHandle::new();
            self.run(arguments, &cancel).await
        })
    }

    fn execute_with_context<'a>(
        &'a self,
        arguments: Map<String, Value>,
        context: &'a ToolContext,
    ) -> ToolFuture<'a> {
        Box::pin(self.run(arguments, &context.cancel))
    }
}

fn validate_url(raw: &str, allow_loopback: bool) -> Result<Url, ToolError> {
    let policy = UrlPolicy { allow_loopback };
    let base = policy
        .validate(raw)
        .map_err(|error| ToolError::new(format!("URL rejected: {error}")))?;
    if host_literal_is_forbidden(&base.host, allow_loopback) {
        return Err(ToolError::new(
            "web_fetch blocked a loopback or non-public destination",
        ));
    }
    let url = Url::parse(raw).map_err(|_| ToolError::new("web_fetch rejected a malformed URL"))?;
    match url.scheme() {
        "http" | "https" => {}
        _ => {
            return Err(ToolError::new(
                "web_fetch only supports http and https URLs",
            ));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ToolError::new(
            "web_fetch rejects URLs containing credentials",
        ));
    }
    if url.host_str().is_none() {
        return Err(ToolError::new("web_fetch URL is missing a host"));
    }
    Ok(url)
}

async fn resolve_and_check(
    url: &Url,
    allow_loopback: bool,
) -> Result<Option<Vec<SocketAddr>>, ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::new("web_fetch URL is missing a host"))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ToolError::new("web_fetch URL is missing a port"))?;
    let normalized = normalize_host(host);
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        if ip_is_forbidden(ip, allow_loopback) {
            return Err(ToolError::new(
                "web_fetch blocked a loopback or non-public destination address",
            ));
        }
        return Ok(None);
    }
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host((normalized.as_str(), port))
        .await
        .map_err(|_| ToolError::new("web_fetch could not resolve the host"))?
        .collect();
    if resolved.is_empty() {
        return Err(ToolError::new(
            "web_fetch could not resolve the host to any address",
        ));
    }
    for address in &resolved {
        if ip_is_forbidden(address.ip(), allow_loopback) {
            return Err(ToolError::new(
                "web_fetch blocked a hostname that resolves to a loopback or non-public address",
            ));
        }
    }
    Ok(Some(resolved))
}

fn build_client(url: &Url, pinned: Option<Vec<SocketAddr>>) -> Result<reqwest::Client, ToolError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .user_agent("chiron-engine web_fetch");
    if let (Some(addresses), Some(host)) = (pinned, url.host_str()) {
        builder = builder.resolve_to_addrs(host, &addresses);
    }
    builder
        .build()
        .map_err(|_| ToolError::new("web_fetch client configuration failed"))
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn host_literal_is_forbidden(host: &str, allow_loopback: bool) -> bool {
    normalize_host(host)
        .parse::<IpAddr>()
        .map(|ip| ip_is_forbidden(ip, allow_loopback))
        .unwrap_or(false)
}

fn ip_is_forbidden(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return !allow_loopback;
            }
            v4_is_non_public(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_forbidden(IpAddr::V4(mapped), allow_loopback);
            }
            if v6.is_loopback() {
                return !allow_loopback;
            }
            v6_is_non_public(v6)
        }
    }
}

fn v4_is_non_public(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0
        || o[0] == 10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 169 && o[1] == 254)
        || (o[0] == 172 && (16..=31).contains(&o[1]))
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2))
        || (o[0] == 192 && o[1] == 88 && o[2] == 99)
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        || o[0] >= 224
}

fn v6_is_non_public(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    if ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    // ::/96（IPv4-compatible，已废弃）、NAT64 与 6to4 可能内嵌 IPv4，整段拒绝。
    if segments[0..6].iter().all(|segment| *segment == 0) {
        return true;
    }
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        return true;
    }
    if segments[0] == 0x2002 || (segments[0] == 0x2001 && segments[1] == 0x0000) {
        return true;
    }
    // 仅允许 2000::/3 全球单播；其中文档前缀 2001:db8::/32 除外。
    if (segments[0] & 0xe000) != 0x2000 {
        return true;
    }
    segments[0] == 0x2001 && segments[1] == 0x0db8
}

fn is_allowed_content_type(value: &str) -> bool {
    let essence = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence.starts_with("text/")
        || essence == "application/json"
        || essence.ends_with("+json")
        || essence == "application/xml"
        || essence.ends_with("+xml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;

    #[derive(Clone)]
    struct StubResponse {
        status: u16,
        content_type: Option<&'static str>,
        location: Option<&'static str>,
        body: Vec<u8>,
        delay: Duration,
    }

    impl StubResponse {
        fn text(body: &str) -> Self {
            Self {
                status: 200,
                content_type: Some("text/plain; charset=utf-8"),
                location: None,
                body: body.as_bytes().to_vec(),
                delay: Duration::ZERO,
            }
        }

        fn redirect(location: &'static str) -> Self {
            Self {
                status: 302,
                content_type: None,
                location: Some(location),
                body: Vec::new(),
                delay: Duration::ZERO,
            }
        }
    }

    struct StubServer {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        accept_task: JoinHandle<()>,
        connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl StubServer {
        async fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> StubResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind loopback stub");
            let addr = listener.local_addr().expect("stub addr");
            let hits = Arc::new(AtomicUsize::new(0));
            let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
            let handler = Arc::new(handler);
            let accept_task = {
                let hits = Arc::clone(&hits);
                let connections = Arc::clone(&connections);
                tokio::spawn(async move {
                    loop {
                        let Ok((mut stream, _)) = listener.accept().await else {
                            break;
                        };
                        let hits = Arc::clone(&hits);
                        let handler = Arc::clone(&handler);
                        let handle = tokio::spawn(async move {
                            serve(&mut stream, &hits, &handler).await;
                        });
                        connections
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(handle);
                    }
                })
            };
            Self {
                addr,
                hits,
                accept_task,
                connections,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{path}", self.addr)
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for StubServer {
        fn drop(&mut self) {
            self.accept_task.abort();
            for handle in self
                .connections
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
            {
                handle.abort();
            }
        }
    }

    async fn serve(
        stream: &mut TcpStream,
        hits: &AtomicUsize,
        handler: &Arc<impl Fn(&str) -> StubResponse + Send + Sync>,
    ) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let Ok(read) = stream.read(&mut chunk).await else {
                return;
            };
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
            if buffer.len() > 64 * 1024 {
                return;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let Some(path) = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .map(str::to_owned)
        else {
            return;
        };
        hits.fetch_add(1, Ordering::SeqCst);
        let response = handler(&path);
        if !response.delay.is_zero() {
            tokio::time::sleep(response.delay).await;
        }
        let reason = match response.status {
            200 => "OK",
            302 => "Found",
            _ => "Stub",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nConnection: close\r\nContent-Length: {}\r\n",
            response.status,
            response.body.len()
        );
        if let Some(content_type) = response.content_type {
            head.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        if let Some(location) = response.location {
            head.push_str(&format!("Location: {location}\r\n"));
        }
        head.push_str("\r\n");
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        if stream.write_all(&response.body).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;
    }

    fn test_tool() -> WebFetchTool {
        WebFetchTool::with_config(
            WebFetchConfig::for_local_tests_only()
                .with_timeout(Duration::from_millis(2_000))
                .with_max_body_bytes(4096),
        )
    }

    async fn call_tool(tool: &WebFetchTool, url: &str) -> Result<Value, ToolError> {
        let cancel = CancelHandle::new();
        let context = ToolContext::new("session-web", "turn-web", cancel);
        let arguments = json!({ "url": url }).as_object().expect("object").clone();
        let output = tool.execute_with_context(arguments, &context).await?;
        serde_json::from_str(&output).map_err(|_| ToolError::new("stub tool output is not JSON"))
    }

    #[tokio::test]
    async fn production_default_rejects_loopback_private_and_metadata_targets() {
        let tool = WebFetchTool::new();
        for url in [
            "http://127.0.0.1:9/",
            "http://localhost:9/",
            "http://[::1]:9/",
            "http://10.0.0.2/",
            "http://172.16.0.2/",
            "http://192.168.1.2/",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://100.100.100.200/latest/meta-data/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "ftp://example.com/file",
            "file:///C:/Windows/win.ini",
            "http://user:pass@example.com/",
            "http://100.64.0.1/",
            "http://198.18.0.1/",
            "http://[64:ff9b::7f00:1]/",
        ] {
            let error = call_tool(&tool, url)
                .await
                .expect_err("production web_fetch must reject this target");
            assert!(
                !error.message.is_empty(),
                "rejection must carry a stable human-readable reason for {url}"
            );
        }
    }

    #[tokio::test]
    async fn loopback_requires_the_explicit_test_only_config_and_still_blocks_private_targets() {
        let server = StubServer::start(|path| match path {
            "/hello" => StubResponse::text("hello from stub"),
            _ => StubResponse::text("other"),
        })
        .await;
        let production = WebFetchTool::new();
        assert!(call_tool(&production, &server.url("/hello")).await.is_err());
        assert_eq!(server.hits(), 0, "production must reject before connecting");

        let test_tool = test_tool();
        assert!(
            call_tool(&test_tool, "http://10.0.0.2/").await.is_err(),
            "private destinations stay blocked even with the loopback test config"
        );
        let fetched = call_tool(&test_tool, &server.url("/hello"))
            .await
            .expect("test-only loopback config must reach the local stub");
        assert_eq!(fetched["status"], 200);
        assert_eq!(fetched["body"], "hello from stub");
        assert_eq!(fetched["content_type"], "text/plain; charset=utf-8");
        assert_eq!(server.hits(), 1);
    }

    #[tokio::test]
    async fn follows_bounded_redirects_and_validates_every_hop() {
        let server = StubServer::start(|path| match path {
            "/start" => StubResponse::redirect("/final"),
            "/final" => StubResponse::text("final body"),
            "/loop" => StubResponse::redirect("/loop"),
            "/to-metadata" => StubResponse::redirect("http://169.254.169.254/latest/meta-data/"),
            "/to-private" => StubResponse::redirect("http://192.168.1.1/admin"),
            _ => StubResponse::text("fallback"),
        })
        .await;
        let tool = test_tool();
        let fetched = call_tool(&tool, &server.url("/start"))
            .await
            .expect("relative redirect should be followed");
        assert_eq!(fetched["body"], "final body");
        assert_eq!(fetched["redirects"], 1);
        assert_eq!(fetched["url"], server.url("/final"));

        assert!(
            call_tool(&tool, &server.url("/to-metadata")).await.is_err(),
            "redirects to cloud metadata must be rejected"
        );
        assert!(call_tool(&tool, &server.url("/to-private")).await.is_err());
        let error = call_tool(&tool, &server.url("/loop"))
            .await
            .expect_err("redirect loop must hit the limit");
        assert!(
            error.message.contains("redirect limit"),
            "{}",
            error.message
        );
        assert_eq!(
            server.hits(),
            1 + 2 + 1 + (WEB_FETCH_DEFAULT_MAX_REDIRECTS + 1),
            "each allowed hop should make exactly one request before the limit"
        );
    }

    #[tokio::test]
    async fn enforces_body_size_content_type_and_json_support() {
        let server = StubServer::start(|path| match path {
            "/big" => StubResponse {
                status: 200,
                content_type: Some("text/plain"),
                location: None,
                body: vec![b'x'; 512],
                delay: Duration::ZERO,
            },
            "/binary" => StubResponse {
                status: 200,
                content_type: Some("application/octet-stream"),
                location: None,
                body: vec![0, 1, 2, 3],
                delay: Duration::ZERO,
            },
            "/json" => StubResponse {
                status: 200,
                content_type: Some("application/json"),
                location: None,
                body: br#"{"ok":true}"#.to_vec(),
                delay: Duration::ZERO,
            },
            "/missing-type" => StubResponse {
                status: 200,
                content_type: None,
                location: None,
                body: b"no type".to_vec(),
                delay: Duration::ZERO,
            },
            _ => StubResponse::text("fallback"),
        })
        .await;
        let tool = WebFetchTool::with_config(
            WebFetchConfig::for_local_tests_only()
                .with_timeout(Duration::from_millis(2_000))
                .with_max_body_bytes(64),
        );
        let error = call_tool(&tool, &server.url("/big"))
            .await
            .expect_err("oversized body must be rejected");
        assert!(error.message.contains("body exceeds"), "{}", error.message);
        let error = call_tool(&tool, &server.url("/binary"))
            .await
            .expect_err("binary content type must be rejected");
        assert!(error.message.contains("content type"), "{}", error.message);
        let error = call_tool(&tool, &server.url("/missing-type"))
            .await
            .expect_err("missing content type must be rejected");
        assert!(error.message.contains("Content-Type"), "{}", error.message);
        let fetched = call_tool(&tool, &server.url("/json"))
            .await
            .expect("JSON responses are accepted");
        assert_eq!(fetched["body"], r#"{"ok":true}"#);
    }

    #[tokio::test]
    async fn times_out_and_honours_cancellation_during_a_real_request() {
        let server = StubServer::start(|_| StubResponse {
            status: 200,
            content_type: Some("text/plain"),
            location: None,
            body: b"too late".to_vec(),
            delay: Duration::from_secs(3),
        })
        .await;
        let timeout_tool = WebFetchTool::with_config(
            WebFetchConfig::for_local_tests_only().with_timeout(Duration::from_millis(150)),
        );
        let started = std::time::Instant::now();
        let error = call_tool(&timeout_tool, &server.url("/slow"))
            .await
            .expect_err("a stalled stub must time out");
        assert!(error.message.contains("timed out"), "{}", error.message);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must not wait for the stalled server"
        );

        let cancel_tool = WebFetchTool::with_config(
            WebFetchConfig::for_local_tests_only().with_timeout(Duration::from_secs(10)),
        );
        let cancel = CancelHandle::new();
        let context = ToolContext::new("session-web", "turn-web", cancel.clone());
        let arguments = json!({ "url": server.url("/slow") })
            .as_object()
            .expect("object")
            .clone();
        let task =
            tokio::spawn(
                async move { cancel_tool.execute_with_context(arguments, &context).await },
            );
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("cancellation must finish promptly")
            .expect("fetch task must not panic");
        let error = result.expect_err("cancelled fetch must fail");
        assert!(error.message.contains("cancelled"), "{}", error.message);
    }

    #[tokio::test]
    async fn hostname_resolution_to_private_addresses_is_blocked_without_network() {
        // `localhost` resolves to loopback; production policy rejects it before any request.
        let production = WebFetchTool::new();
        let error = call_tool(&production, "http://localhost:9/")
            .await
            .expect_err("loopback hostname must be rejected");
        assert!(
            !error.message.is_empty(),
            "rejection must be explicit, got: {}",
            error.message
        );
    }
}
