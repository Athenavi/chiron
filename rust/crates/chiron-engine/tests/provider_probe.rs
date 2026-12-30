//! Provider 只读描述与真实探活测试。
//!
//! 全部使用 `127.0.0.1:0` 上的手写 OpenAI-compatible HTTP stub，不访问外网；探活走真实的
//! [`OpenAiCompatibleProvider`]（reqwest + SSE 解析），不是 MockProvider 的脚本事件。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::config;
use chiron_engine::{
    ApiKey, MockProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Provider,
    ProviderError, ProviderEvent, ProviderFuture, ProviderInfo, ProviderMessage,
    ProviderProbeStatus, ProviderRequest, ProviderStream,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const KEY: &str = "sk-probe-test-secret-0123456789";
const MODEL: &str = "stub-probe-model";

#[derive(Debug, Clone)]
struct StubRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl StubRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

enum Reply {
    Bytes(Vec<u8>),
    /// 读取请求后不写任何响应，保持连接直到客户端超时或离开。
    Hang,
}

type Responder = dyn Fn(&StubRequest) -> Reply + Send + Sync + 'static;

struct StubServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<StubRequest>>>,
    task: JoinHandle<()>,
}

impl StubServer {
    async fn spawn<F>(respond: F) -> Self
    where
        F: Fn(&StubRequest) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback stub");
        let addr = listener.local_addr().expect("read stub address");
        let requests: Arc<Mutex<Vec<StubRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let respond: Arc<Responder> = Arc::new(respond);
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let respond = Arc::clone(&respond);
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    recorded
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(request.clone());
                    match respond(&request) {
                        Reply::Bytes(bytes) => {
                            let _ = stream.write_all(&bytes).await;
                            let _ = stream.shutdown().await;
                        }
                        Reply::Hang => {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    }
                });
            }
        });
        Self {
            addr,
            requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<StubRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<StubRequest> {
    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some(StubRequest {
        method,
        target,
        headers,
        body: buffer[header_end..buffer.len().min(header_end + content_length)].to_vec(),
    })
}

fn json_response(status: u16, body: &str) -> Reply {
    Reply::Bytes(
        format!(
            "HTTP/1.1 {status} status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn sse_response(body: &str) -> Reply {
    Reply::Bytes(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes(),
    )
}

fn provider(server: &StubServer) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        server.base_url(),
        MODEL,
        ApiKey::new(KEY),
    ))
    .expect("build real OpenAI-compatible provider")
}

struct UnknownProvider;

impl Provider for UnknownProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        Box::pin(async { Err(ProviderError::new("test provider does not stream")) })
    }
}

#[tokio::test]
async fn openai_info_is_secret_free_and_origin_only() {
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        "https://gateway.example.test:8443/private/path/v1",
        MODEL,
        ApiKey::new(KEY),
    ))
    .expect("valid provider");
    let info = provider.info();
    assert_eq!(info.provider_type, config::PROVIDER_TYPE_OPENAI_COMPATIBLE);
    assert_eq!(
        info.protocol,
        config::PROVIDER_PROTOCOL_OPENAI_CHAT_COMPLETIONS
    );
    assert_eq!(info.model.as_deref(), Some(MODEL));
    assert!(info.credentials_configured);
    assert_eq!(
        info.endpoint_origin.as_deref(),
        Some("https://gateway.example.test:8443")
    );
    assert!(info.probe_supported);
    let debug = format!("{info:?}");
    assert!(!debug.contains(KEY), "info leaked the key: {debug}");
    assert!(
        !debug.contains("/private/path"),
        "info leaked the endpoint path: {debug}"
    );
    assert!(!debug.contains("query"));

    let no_key = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        "http://127.0.0.1:9/v1",
        MODEL,
        ApiKey::new(""),
    ))
    .expect("provider without key is allowed");
    assert!(!no_key.info().credentials_configured);
}

#[test]
fn mock_and_unknown_providers_are_not_probeable() {
    let mock = MockProvider::new(Vec::new());
    let info = mock.info();
    assert_eq!(info.provider_type, config::PROVIDER_TYPE_MOCK);
    assert_eq!(info.protocol, config::PROVIDER_PROTOCOL_MOCK);
    assert!(!info.probe_supported);
    assert!(!info.credentials_configured);
    let report = futures_util::FutureExt::now_or_never(mock.probe()).expect("mock probe resolves");
    assert_eq!(report.status, ProviderProbeStatus::Unsupported);
    assert_eq!(report.code, config::PROBE_CODE_UNSUPPORTED);
    assert_ne!(report.status, ProviderProbeStatus::Ok);

    let unknown = UnknownProvider;
    assert_eq!(unknown.info(), ProviderInfo::unknown());
    assert!(!unknown.info().probe_supported);
    let report =
        futures_util::FutureExt::now_or_never(unknown.probe()).expect("default probe resolves");
    assert_eq!(report.status, ProviderProbeStatus::Unsupported);
    assert_eq!(report.code, config::PROBE_CODE_UNSUPPORTED);
}

#[tokio::test]
async fn openai_probe_uses_the_real_chat_completions_path_and_reports_ok() {
    let server = StubServer::spawn(|_| {
        sse_response(
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
    })
    .await;
    let provider = provider(&server);
    let report = provider.probe().await;
    assert_eq!(report.status, ProviderProbeStatus::Ok);
    assert_eq!(report.code, config::PROBE_CODE_OK);
    assert!(!report.retryable);
    assert_eq!(report.http_status, None);
    assert_eq!(report.model.as_deref(), Some(MODEL));
    let debug = format!("{report:?}");
    assert!(!debug.contains(KEY), "probe report leaked the key: {debug}");

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "probe must make exactly one request");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/v1/chat/completions");
    let expected_auth = format!("Bearer {KEY}");
    assert_eq!(
        request.header("authorization"),
        Some(expected_auth.as_str())
    );
    let body: serde_json::Value =
        serde_json::from_slice(&request.body).expect("probe body must be JSON");
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["stream"], true);
    let messages = body["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], config::OPENAI_PROBE_PROMPT);
    assert!(body.get("tools").is_none(), "probe must not send tools");
    assert!(
        !String::from_utf8_lossy(&request.body).contains(KEY),
        "probe request body must not contain the credential"
    );
}

#[tokio::test]
async fn openai_probe_classifies_upstream_http_failures() {
    for (status, expected_code, expected_retryable) in [
        (401, config::PROBE_CODE_UPSTREAM_UNAUTHORIZED, false),
        (403, config::PROBE_CODE_UPSTREAM_FORBIDDEN, false),
        (404, config::PROBE_CODE_UPSTREAM_NOT_FOUND, false),
        (400, config::PROBE_CODE_UPSTREAM_BAD_REQUEST, false),
        (422, config::PROBE_CODE_UPSTREAM_BAD_REQUEST, false),
        (429, config::PROBE_CODE_UPSTREAM_RATE_LIMITED, true),
        (500, config::PROBE_CODE_UPSTREAM_SERVER_ERROR, true),
        (503, config::PROBE_CODE_UPSTREAM_SERVER_ERROR, true),
    ] {
        let body = format!(
            "{{\"error\":{{\"message\":\"upstream rejected {KEY} with status {status}\",\"type\":\"invalid_request_error\"}}}}"
        );
        let server = StubServer::spawn(move |_| json_response(status, &body)).await;
        let provider = provider(&server);
        let report = provider.probe().await;
        assert_eq!(
            report.status,
            ProviderProbeStatus::Failed,
            "status {status}"
        );
        assert_eq!(report.code, expected_code, "status {status}");
        assert_eq!(report.http_status, Some(status), "status {status}");
        assert_eq!(report.retryable, expected_retryable, "status {status}");
        assert_eq!(report.model.as_deref(), Some(MODEL));
        let debug = format!("{report:?}");
        assert!(
            !debug.contains(KEY),
            "report leaked the key for status {status}: {debug}"
        );
        assert!(!debug.contains("upstream rejected"));
    }
}

#[tokio::test]
async fn openai_probe_classifies_stream_error_and_timeout() {
    let server = StubServer::spawn(|_| {
        sse_response(
            "data: {\"error\":{\"message\":\"rate limit reached\",\"type\":\"rate_limit_error\"}}\n\n",
        )
    })
    .await;
    let report = provider(&server).probe().await;
    assert_eq!(report.status, ProviderProbeStatus::Failed);
    assert_eq!(report.code, config::PROBE_CODE_STREAM_ERROR);
    assert!(report.retryable, "rate_limit_error is retryable");
    assert_eq!(report.http_status, None);
    assert_eq!(report.model.as_deref(), Some(MODEL));

    let hanging = StubServer::spawn(|_| Reply::Hang).await;
    let provider = OpenAiCompatibleProvider::new(
        OpenAiCompatibleConfig::new(hanging.base_url(), MODEL, ApiKey::new(KEY))
            .with_response_timeout(Duration::from_millis(120)),
    )
    .expect("provider with short timeout");
    let report = provider.probe().await;
    assert_eq!(report.status, ProviderProbeStatus::Failed);
    assert_eq!(report.code, config::PROBE_CODE_TIMEOUT);
    assert!(report.retryable);
    assert_eq!(report.http_status, None);
    assert!(report.latency_ms >= 100);
}

#[tokio::test]
async fn openai_probe_treats_a_2xx_without_a_usable_stream_as_failure() {
    let server = StubServer::spawn(|_| sse_response("")).await;
    let report = provider(&server).probe().await;
    assert_eq!(report.status, ProviderProbeStatus::Failed);
    assert_eq!(report.code, config::PROBE_CODE_INVALID_RESPONSE);
    assert!(
        report.retryable,
        "an incomplete stream is classified as retryable by the provider layer"
    );
    assert_eq!(report.model.as_deref(), Some(MODEL));
}

#[allow(dead_code)]
fn _assert_provider_object_safe(provider: &dyn Provider) -> ProviderInfo {
    provider.info()
}

#[allow(dead_code)]
fn _assert_types_compile(
    events: Vec<ProviderEvent>,
    stream: ProviderStream,
    message: ProviderMessage,
) {
    let _ = (events, stream, message);
}
