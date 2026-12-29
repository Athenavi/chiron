//! SSE 客户端单测：用本地手写 mock HTTP SSE 服务器（`tokio::net::TcpListener`，
//! 监听 `127.0.0.1:0`），不依赖外网、不占用固定端口、不引入 mock 库。

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chiron_engine::{
    CancelHandle, EventType, SseClient, SseClientConfig, SseClientError, SseError, SseEvent,
    SseStream,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// mock 服务器解析出来的请求。
#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl MockRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// mock 服务器对某次连接的处理方式。
enum MockAction {
    /// 写出响应后关闭连接。
    Respond(Vec<u8>),
    /// 写出响应（可含 SSE 帧）后保持连接，直到客户端断开。
    HoldOpen(Vec<u8>),
    /// 不写任何东西直接关闭连接。
    Close,
}

type Responder = dyn Fn(u32, &MockRequest) -> MockAction + Send + Sync + 'static;

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    accept_task: JoinHandle<()>,
}

impl MockServer {
    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<MockRequest> {
        self.requests.lock().expect("requests 锁").clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

/// 启动 mock 服务器：`respond` 按"第几次连接"（从 1 开始）+ 请求内容决定响应。
async fn spawn_mock_server<F>(respond: F) -> MockServer
where
    F: Fn(u32, &MockRequest) -> MockAction + Send + Sync + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("绑定 mock 端口");
    let addr = listener.local_addr().expect("读取 mock 端口");
    let requests: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let respond: Arc<Responder> = Arc::new(respond);

    let accept_task = tokio::spawn(async move {
        let mut attempt: u32 = 0;
        loop {
            let (mut stream, _peer) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            attempt += 1;
            let recorded = Arc::clone(&recorded);
            let respond = Arc::clone(&respond);
            tokio::spawn(async move {
                let raw = match read_request(&mut stream).await {
                    Ok(raw) if !raw.is_empty() => raw,
                    _ => return,
                };
                let request = parse_request(&raw);
                let action = respond(attempt, &request);
                recorded.lock().expect("requests 锁").push(request);
                match action {
                    MockAction::Close => {}
                    MockAction::Respond(bytes) => {
                        let _ = stream.write_all(&bytes).await;
                        let _ = stream.flush().await;
                        let _ = stream.shutdown().await;
                    }
                    MockAction::HoldOpen(bytes) => {
                        let _ = stream.write_all(&bytes).await;
                        let _ = stream.flush().await;
                        // 保持连接，直到客户端关闭（或测试进程结束）。
                        let mut scratch = [0u8; 128];
                        loop {
                            match stream.read(&mut scratch).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                    }
                }
            });
        }
    });

    MockServer {
        addr,
        requests,
        accept_task,
    }
}

async fn read_request(stream: &mut TcpStream) -> io::Result<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(buffer).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn parse_request(raw: &str) -> MockRequest {
    let mut lines = raw.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    MockRequest {
        method,
        path,
        headers,
    }
}

/// `200 OK` + `text/event-stream`，body 由若干个 SSE 原始帧拼成，写完关闭连接。
fn sse_response(frames: &[&str]) -> Vec<u8> {
    let mut body = String::new();
    for frame in frames {
        body.push_str(frame);
    }
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{body}"
    )
    .into_bytes()
}

/// 非 2xx 响应：带 `Content-Length` 并关闭连接，方便客户端立刻读到状态码。
fn status_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// 一帧合法的契约 `run_event`（`type=text`），带 SSE `id:`。
fn text_event(id: &str, seq: u64, delta: &str) -> String {
    format!(
        "id: {id}\ndata: {{\"id\":\"e{seq}\",\"seq\":{seq},\"type\":\"text\",\"data\":{{\"delta\":\"{delta}\"}}}}\n\n"
    )
}

/// 测试用的快退避配置（关闭抖动，保证断言确定）。
fn fast_config(base_url: String) -> SseClientConfig {
    SseClientConfig::new(base_url, "/v1/sessions/s1/events")
        .with_initial_backoff(Duration::from_millis(10))
        .with_max_backoff(Duration::from_millis(50))
        .with_max_retries(3)
        .with_jitter_ratio(0.0)
}

async fn recv_event(stream: &mut SseStream) -> SseEvent {
    tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("等待事件超时")
        .expect("事件通道已关闭")
}

#[tokio::test]
async fn delivers_events_and_projects_run_event() {
    let server = spawn_mock_server(|_attempt, _| {
        MockAction::HoldOpen(sse_response(&[
            text_event("101", 1, "hello").as_str(),
            ": ping\n\n",
            "event: stream_gap\ndata: {\"reason\":\"replay_incomplete\"}\n\n",
            text_event("102", 2, "world").as_str(),
        ]))
    })
    .await;

    let config = fast_config(server.base_url()).with_header("x-trace-id", "t-1");
    let client = SseClient::new(config).expect("构造客户端");
    let cancel = CancelHandle::new();
    let mut stream = client.open(cancel.clone());

    let first = recv_event(&mut stream).await;
    assert_eq!(first.id.as_deref(), Some("101"));
    assert!(first.is_run_event(), "契约载荷应被投影成 RunEvent");
    let parsed = first.run_event.as_ref().expect("首帧应解析为 RunEvent");
    assert_eq!(parsed.r#type, EventType::Text);
    assert_eq!(parsed.seq, Some(1));
    assert_eq!(
        parsed.data_field("delta").and_then(|value| value.as_str()),
        Some("hello")
    );
    assert!(first.retry_ms.is_none());
    assert_eq!(first.require_run_event().expect("契约事件").seq, Some(1));

    // 网关的 stream_gap 事件不是契约 run_event：宽松模式下不终止流，而是记录 parse_error。
    let second = recv_event(&mut stream).await;
    assert_eq!(second.event.as_deref(), Some("stream_gap"));
    assert!(second.run_event.is_none());
    assert!(second.parse_error.is_some());
    assert!(matches!(
        second.require_run_event(),
        Err(SseClientError::EventParse { .. })
    ));

    let third = recv_event(&mut stream).await;
    assert_eq!(third.id.as_deref(), Some("102"));
    assert_eq!(third.require_run_event().expect("第三帧").seq, Some(2));

    cancel.cancel();
    stream.wait().await.expect("取消后应正常退出");

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "整个过程只应建立一次连接");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/v1/sessions/s1/events");
    assert_eq!(requests[0].header("Accept"), Some("text/event-stream"));
    assert_eq!(requests[0].header("x-trace-id"), Some("t-1"));
    assert_eq!(requests[0].header("Last-Event-ID"), None);
}

#[tokio::test]
async fn reconnects_after_stream_drop_and_sends_last_event_id() {
    let server = spawn_mock_server(|attempt, _| match attempt {
        1 => MockAction::Respond(sse_response(&[text_event("11", 1, "a").as_str()])),
        2 => MockAction::Respond(sse_response(&[text_event("12", 2, "b").as_str()])),
        _ => MockAction::Close,
    })
    .await;

    let client = SseClient::new(fast_config(server.base_url())).expect("构造客户端");
    let cancel = CancelHandle::new();
    let mut stream = client.open(cancel.clone());

    let first = recv_event(&mut stream).await;
    assert_eq!(first.id.as_deref(), Some("11"));
    assert_eq!(first.require_run_event().expect("第一帧").seq, Some(1));

    // 第一条连接在发完事件后关闭：客户端必须自动重连，并带回 Last-Event-ID。
    let second = recv_event(&mut stream).await;
    assert_eq!(second.id.as_deref(), Some("12"));
    assert_eq!(second.require_run_event().expect("第二帧").seq, Some(2));

    cancel.cancel();
    stream.wait().await.expect("取消后应正常退出");

    let requests = server.requests();
    assert!(requests.len() >= 2, "应至少建立两次连接");
    assert_eq!(requests[0].header("Last-Event-ID"), None);
    assert_eq!(requests[1].header("Last-Event-ID"), Some("11"));
}

#[tokio::test]
async fn server_retry_field_shortens_backoff() {
    let server = spawn_mock_server(|attempt, _| match attempt {
        1 => MockAction::Respond(sse_response(&["retry: 5\ndata: {\"type\":\"text\"}\n\n"])),
        2 => MockAction::Respond(sse_response(&["data: {\"type\":\"text\"}\n\n"])),
        _ => MockAction::Close,
    })
    .await;

    // 默认退避 30s；服务端下发 retry: 5（毫秒）必须把它缩短，否则本测试会超时。
    let config = SseClientConfig::new(server.base_url(), "/v1/events")
        .with_initial_backoff(Duration::from_secs(30))
        .with_max_backoff(Duration::from_secs(60))
        .with_max_retries(1)
        .with_jitter_ratio(0.0);
    let client = SseClient::new(config).expect("构造客户端");
    let cancel = CancelHandle::new();
    let mut stream = client.open(cancel.clone());

    let started = Instant::now();
    let first = recv_event(&mut stream).await;
    assert_eq!(first.retry_ms, Some(5));
    let second = recv_event(&mut stream).await;
    assert!(second.is_run_event());
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "服务端 retry 必须缩短退避，实际耗时 {elapsed:?}"
    );

    cancel.cancel();
    stream.wait().await.expect("取消后应正常退出");
    assert!(server.requests().len() >= 2);
}

#[tokio::test]
async fn retries_after_server_error_and_rate_limit_then_succeeds() {
    let server = spawn_mock_server(|attempt, _| match attempt {
        1 => MockAction::Respond(status_response(
            503,
            "Service Unavailable",
            r#"{"message":"boom"}"#,
        )),
        2 => MockAction::Respond(status_response(
            429,
            "Too Many Requests",
            r#"{"message":"slow down"}"#,
        )),
        _ => MockAction::Respond(sse_response(&[text_event("201", 1, "ok").as_str()])),
    })
    .await;

    let client = SseClient::new(fast_config(server.base_url())).expect("构造客户端");
    let cancel = CancelHandle::new();
    let mut stream = client.open(cancel.clone());

    let event = recv_event(&mut stream).await;
    assert_eq!(event.require_run_event().expect("契约事件").seq, Some(1));

    cancel.cancel();
    stream.wait().await.expect("取消后应正常退出");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "503 → 429 → 200 共三次连接");
    assert_eq!(requests[2].header("Last-Event-ID"), None);
}

#[tokio::test]
async fn gives_up_after_max_retries() {
    let server = spawn_mock_server(|_attempt, _| {
        MockAction::Respond(status_response(
            503,
            "Service Unavailable",
            r#"{"message":"down"}"#,
        ))
    })
    .await;

    let config = fast_config(server.base_url()).with_max_retries(2);
    let client = SseClient::new(config).expect("构造客户端");
    let err = client
        .open(CancelHandle::new())
        .wait()
        .await
        .expect_err("重试耗尽必须报错");

    match err {
        SseClientError::RetriesExhausted { attempts, .. } => assert_eq!(attempts, 2),
        other => panic!("期望 RetriesExhausted，得到 {other:?}"),
    }
    assert_eq!(server.requests().len(), 3, "1 次首连 + 2 次重试");
}

#[tokio::test]
async fn client_error_status_is_fatal() {
    let server = spawn_mock_server(|_attempt, _| {
        MockAction::Respond(status_response(
            401,
            "Unauthorized",
            r#"{"message":"nope"}"#,
        ))
    })
    .await;

    let client = SseClient::new(fast_config(server.base_url())).expect("构造客户端");
    let err = client
        .open(CancelHandle::new())
        .wait()
        .await
        .expect_err("401 不可重试");

    match err {
        SseClientError::HttpStatus { status, retryable } => {
            assert_eq!(status, 401);
            assert!(!retryable);
        }
        other => panic!("期望 HttpStatus，得到 {other:?}"),
    }
    assert_eq!(server.requests().len(), 1, "不可重试状态只连一次");
}

#[tokio::test]
async fn cancel_stops_stream_promptly() {
    let server = spawn_mock_server(|_attempt, _| {
        MockAction::HoldOpen(sse_response(&[": ping\n\n"]))
    })
    .await;

    let config = fast_config(server.base_url())
        .with_initial_backoff(Duration::from_secs(30))
        .with_max_backoff(Duration::from_secs(60))
        .with_max_retries(0);
    let client = SseClient::new(config).expect("构造客户端");
    let cancel = CancelHandle::new();
    let stream = client.open(cancel.clone());

    // 给客户端一点时间把连接建起来，再取消。
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    cancel.cancel();
    stream.wait().await.expect("取消后应返回 Ok");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "取消必须快速退出，实际 {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn oversized_frame_is_fatal_and_not_retried() {
    let server = spawn_mock_server(|attempt, _| match attempt {
        1 => {
            let blob = "x".repeat(200);
            let raw = format!("data: {{\"type\":\"text\",\"data\":{{\"blob\":\"{blob}\"}}}}\n\n");
            MockAction::Respond(sse_response(&[raw.as_str()]))
        }
        _ => MockAction::Respond(sse_response(&[text_event("1", 1, "unexpected").as_str()])),
    })
    .await;

    let config = fast_config(server.base_url())
        .with_max_event_bytes(64)
        .with_max_field_bytes(64);
    let client = SseClient::new(config).expect("构造客户端");
    let err = client
        .open(CancelHandle::new())
        .wait()
        .await
        .expect_err("超限必须报错");

    assert!(
        matches!(err, SseClientError::Sse(SseError::FieldTooLarge { .. })),
        "got {err:?}"
    );
    assert_eq!(server.requests().len(), 1, "解析错误不得触发重连");
}

#[tokio::test]
async fn strict_mode_rejects_non_contract_payload() {
    let server = spawn_mock_server(|_attempt, _| {
        MockAction::HoldOpen(sse_response(&["data: [DONE]\n\n"]))
    })
    .await;

    let config = fast_config(server.base_url()).with_strict_run_events(true);
    let client = SseClient::new(config).expect("构造客户端");
    let err = client
        .open(CancelHandle::new())
        .wait()
        .await
        .expect_err("strict 模式必须报错");
    assert!(
        matches!(err, SseClientError::EventParse { .. }),
        "got {err:?}"
    );
}

#[test]
fn config_validation_rejects_bad_input() {
    SseClientConfig::new("http://127.0.0.1:0", "/v1/events")
        .validate()
        .expect("默认配置应合法");

    let cases = [
        SseClientConfig::new("", "/v1/events"),
        SseClientConfig::new("ftp://127.0.0.1", "/v1/events"),
        SseClientConfig::new("http://127.0.0.1", "v1/events"),
        SseClientConfig::new("http://127.0.0.1", "/v1/events")
            .with_initial_backoff(Duration::ZERO),
        SseClientConfig::new("http://127.0.0.1", "/v1/events")
            .with_initial_backoff(Duration::from_millis(10))
            .with_max_backoff(Duration::from_millis(5)),
        SseClientConfig::new("http://127.0.0.1", "/v1/events").with_backoff_multiplier(0),
        SseClientConfig::new("http://127.0.0.1", "/v1/events").with_max_event_bytes(0),
        SseClientConfig::new("http://127.0.0.1", "/v1/events")
            .with_max_event_bytes(8)
            .with_max_field_bytes(16),
        SseClientConfig::new("http://127.0.0.1", "/v1/events")
            .with_connect_timeout(Duration::ZERO),
        SseClientConfig::new("http://127.0.0.1", "/v1/events").with_channel_capacity(0),
        SseClientConfig::new("http://127.0.0.1", "/v1/events").with_jitter_ratio(1.5),
        SseClientConfig::new("http://127.0.0.1", "/v1/events").with_jitter_ratio(f64::NAN),
    ];

    for config in cases {
        let err = config.validate().expect_err("非法配置必须被拒绝");
        assert!(
            matches!(err, SseClientError::InvalidConfig { .. }),
            "got {err:?}"
        );
    }
}

#[test]
fn endpoint_joins_base_url_and_path() {
    let config = SseClientConfig::new("http://127.0.0.1:8080/", "/v1/events");
    assert_eq!(config.endpoint(), "http://127.0.0.1:8080/v1/events");
}

#[tokio::test]
async fn invalid_request_header_is_rejected() {
    let config = fast_config("http://127.0.0.1:1".to_owned()).with_header("bad header", "v");
    let err = SseClient::new(config).expect_err("非法 header 名必须被拒绝");
    assert!(
        matches!(err, SseClientError::InvalidConfig { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn error_projection_matches_contract_fields() {
    let err = SseClientError::HttpStatus {
        status: 503,
        retryable: true,
    };
    assert!(err.is_retryable());
    assert_eq!(err.code(), "sse_http_status");
    let payload = err.to_payload();
    assert_eq!(payload.code.as_deref(), Some("sse_http_status"));
    assert_eq!(payload.retryable, Some(true));
    assert!(payload.message.contains("503"));

    let fatal = SseClientError::Cancelled;
    assert!(!fatal.is_retryable());
    assert_eq!(fatal.to_payload().retryable, Some(false));
}
