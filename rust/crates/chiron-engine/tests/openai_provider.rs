//! OpenAI-compatible Chat Completions Provider 集成测试：全部使用 `127.0.0.1` 临时端口的
//! 手写 `TcpListener` stub，不访问外网、不引入 mock 库。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::config;
use chiron_engine::{
    AgentRuntime, ApiKey, ApprovalError, ApprovalFuture, ApprovalGate, ApprovalRequest,
    CancelHandle, EventType, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Provider,
    ProviderError, ProviderEvent, ProviderMessage, ProviderRequest, ProviderStream, Tool, ToolCall,
    ToolDefinition, ToolFuture, ToolRegistry, TurnRequest, TurnStatus, Usage,
};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

const API_KEY: &str = "sk-test-secret-0123456789";
const DONE_FRAME: &str = "data: [DONE]\n\n";

// ---------------------------------------------------------------------------
// 本地 OpenAI SSE stub
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|err| panic!("请求体不是合法 JSON: {err}: {}", self.body))
    }
}

enum MockAction {
    /// 写出完整响应后关闭连接。
    Respond(Vec<u8>),
    /// 分段写出响应（强制跨 chunk）后关闭连接。
    RespondChunks { chunks: Vec<Vec<u8>>, gap: Duration },
    /// 写出响应（可为空）后保持连接，直到客户端断开；可选地通知测试。
    HoldOpen {
        bytes: Vec<u8>,
        closed: Option<Arc<Notify>>,
    },
    /// 读到请求后不写任何响应，直接关闭连接。
    Close,
}

type Responder = dyn Fn(u32, &MockRequest) -> MockAction + Send + Sync + 'static;

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    accept_task: JoinHandle<()>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl MockServer {
    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<MockRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.accept_task.abort();
        let handles: Vec<JoinHandle<()>> = self
            .connections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        for handle in handles {
            handle.abort();
        }
    }
}

async fn spawn_mock_server<F>(respond: F) -> MockServer
where
    F: Fn(u32, &MockRequest) -> MockAction + Send + Sync + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("绑定 mock 端口");
    let addr = listener.local_addr().expect("读取 mock 端口");
    let requests: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let respond: Arc<Responder> = Arc::new(respond);
    let accept_task = {
        let requests = Arc::clone(&requests);
        let connections = Arc::clone(&connections);
        tokio::spawn(async move {
            let mut attempt: u32 = 0;
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                attempt += 1;
                let requests = Arc::clone(&requests);
                let respond = Arc::clone(&respond);
                let handle = tokio::spawn(async move {
                    serve_connection(&mut stream, attempt, &requests, &respond).await;
                });
                connections
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(handle);
            }
        })
    };
    MockServer {
        addr,
        requests,
        accept_task,
        connections,
    }
}

async fn serve_connection(
    stream: &mut TcpStream,
    attempt: u32,
    requests: &Arc<Mutex<Vec<MockRequest>>>,
    respond: &Arc<Responder>,
) {
    let Some(request) = read_request(stream).await else {
        return;
    };
    let action = respond(attempt, &request);
    requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(request);
    match action {
        MockAction::Close => {}
        MockAction::Respond(bytes) => {
            let _ = stream.write_all(&bytes).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        }
        MockAction::RespondChunks { chunks, gap } => {
            for chunk in chunks {
                let _ = stream.write_all(&chunk).await;
                let _ = stream.flush().await;
                tokio::time::sleep(gap).await;
            }
            let _ = stream.shutdown().await;
        }
        MockAction::HoldOpen { bytes, closed } => {
            if !bytes.is_empty() {
                let _ = stream.write_all(&bytes).await;
                let _ = stream.flush().await;
            }
            let mut scratch = [0u8; 256];
            loop {
                match stream.read(&mut scratch).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            if let Some(closed) = closed {
                closed.notify_one();
            }
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<MockRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let path = request_line.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_end = (header_end + content_length).min(buffer.len());
    let body = String::from_utf8_lossy(&buffer[header_end..body_end]).into_owned();
    Some(MockRequest {
        method,
        path,
        headers,
        body,
    })
}

fn sse_head() -> &'static str {
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
}

fn sse_body(frames: &[String]) -> Vec<u8> {
    let mut body = String::from(sse_head());
    for frame in frames {
        body.push_str(frame);
    }
    body.into_bytes()
}

fn data_frame(payload: Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(&payload).expect("序列化 SSE 帧")
    )
}

fn text_chunk(text: &str) -> String {
    data_frame(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null
        }]
    }))
}

fn delta_chunk(delta: Value) -> String {
    data_frame(json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": null
        }]
    }))
}

fn finish_chunk(reason: &str) -> String {
    data_frame(json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": reason
        }]
    }))
}

fn usage_chunk(input: u64, output: u64) -> String {
    data_frame(json!({
        "choices": [],
        "usage": {
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output
        }
    }))
}

fn status_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Provider 测试辅助
// ---------------------------------------------------------------------------

fn request(messages: Vec<ProviderMessage>) -> ProviderRequest {
    ProviderRequest {
        messages,
        tools: Vec::new(),
    }
}

fn provider(server: &MockServer) -> OpenAiCompatibleProvider {
    provider_with(OpenAiCompatibleConfig::new(
        server.base_url(),
        "test-model",
        API_KEY,
    ))
}

fn provider_with(config: OpenAiCompatibleConfig) -> OpenAiCompatibleProvider {
    OpenAiCompatibleProvider::new(config).expect("构造 Provider")
}

async fn collect(mut stream: ProviderStream) -> Vec<ProviderEvent> {
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("等待 Provider 事件超时");
        let Some(event) = next else {
            break;
        };
        let terminal = matches!(
            event,
            ProviderEvent::Finished { .. } | ProviderEvent::Failed(_)
        );
        events.push(event);
        if terminal {
            let after = tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .expect("终态事件后流应立即结束");
            assert!(
                after.is_none(),
                "终态事件后不得再产出事件，实际得到 {after:?}"
            );
            break;
        }
    }
    events
}

async fn collect_for(provider: &OpenAiCompatibleProvider, text: &str) -> Vec<ProviderEvent> {
    let stream = provider
        .stream(request(vec![ProviderMessage::User(text.to_owned())]))
        .await
        .expect("打开 Provider 流");
    collect(stream).await
}

fn failed_event(events: &[ProviderEvent]) -> &ProviderError {
    match events.last() {
        Some(ProviderEvent::Failed(error)) => error,
        other => panic!("期望以 Failed 结束，实际得到 {other:?}"),
    }
}

fn finished_event(events: &[ProviderEvent]) -> (Option<String>, Usage) {
    match events.last() {
        Some(ProviderEvent::Finished {
            finish_reason,
            usage,
        }) => (finish_reason.clone(), *usage),
        other => panic!("期望以 Finished 结束，实际得到 {other:?}"),
    }
}

fn assert_redacted(debug: &str) {
    assert!(
        !debug.contains(API_KEY),
        "API key 不得出现在调试输出里: {debug}"
    );
    assert!(
        debug.contains(config::REDACTED_VALUE),
        "调试输出应包含脱敏占位符: {debug}"
    );
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streams_text_usage_and_finish_then_stops_on_done() {
    let server = spawn_mock_server(|_, _| {
        MockAction::Respond(sse_body(&[
            text_chunk("Hel"),
            text_chunk("lo"),
            finish_chunk("stop"),
            usage_chunk(3, 2),
            DONE_FRAME.to_owned(),
        ]))
    })
    .await;

    // 末尾斜杠必须被规整，且不会产生双斜杠。
    let config =
        OpenAiCompatibleConfig::new(format!("{}/", server.base_url()), "test-model", API_KEY);
    assert_eq!(
        config.endpoint(),
        format!("{}/chat/completions", server.base_url())
    );
    config.validate().expect("配置应合法");
    let provider = provider_with(config.clone());
    assert_eq!(
        provider.endpoint(),
        format!("{}/chat/completions", server.base_url())
    );

    let stream = provider
        .stream(request(vec![
            ProviderMessage::System("be brief".to_owned()),
            ProviderMessage::User("hi".to_owned()),
        ]))
        .await
        .expect("打开 Provider 流");
    let events = collect(stream).await;
    assert_eq!(
        events,
        vec![
            ProviderEvent::TextDelta("Hel".to_owned()),
            ProviderEvent::TextDelta("lo".to_owned()),
            ProviderEvent::Finished {
                finish_reason: Some("stop".to_owned()),
                usage: Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                },
            },
        ]
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let recorded = &requests[0];
    assert_eq!(recorded.method, "POST");
    assert_eq!(recorded.path, "/v1/chat/completions");
    let expected_auth = format!("Bearer {API_KEY}");
    assert_eq!(
        recorded.header("Authorization"),
        Some(expected_auth.as_str())
    );
    assert_eq!(recorded.header("Content-Type"), Some("application/json"));
    assert_eq!(recorded.header("Accept"), Some("text/event-stream"));
    let body = recorded.json();
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "hi"},
        ])
    );
    assert!(body.get("tools").is_none());
    assert!(!recorded.body.contains(API_KEY));

    // 配置、Provider 与 ApiKey 的 Debug 输出都不得包含密钥。
    assert_redacted(&format!("{config:?}"));
    assert_redacted(&format!("{provider:?}"));
    assert_redacted(&format!("{:?}", ApiKey::new(API_KEY)));
    assert_eq!(provider.config().model, "test-model");
}

#[tokio::test]
async fn assembles_tool_call_fragments_split_across_network_chunks() {
    let frames = vec![
        data_frame(
            json!({"choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
                {"index": 1, "id": "call_2", "type": "function", "function": {"name": "lookup", "arguments": ""}}
            ]}}]}),
        ),
        data_frame(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Par"}}
        ]}}]})),
        data_frame(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "is\"}"}}
        ]}}]})),
        data_frame(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 1, "function": {"arguments": "{\"q\":1}"}}
        ]}}]})),
        finish_chunk("tool_calls"),
        usage_chunk(11, 7),
        DONE_FRAME.to_owned(),
    ];
    let mut response = sse_head().as_bytes().to_vec();
    for frame in &frames {
        response.extend_from_slice(frame.as_bytes());
    }
    // 切成任意 29 字节的小块，JSON 对象与 SSE 行都会跨 chunk。
    let chunks: Vec<Vec<u8>> = response.chunks(29).map(<[u8]>::to_vec).collect();
    let server = spawn_mock_server(move |_, _| MockAction::RespondChunks {
        chunks: chunks.clone(),
        gap: Duration::from_millis(2),
    })
    .await;

    let provider = provider(&server);
    let events = collect_for(&provider, "weather?").await;
    assert_eq!(
        events,
        vec![
            ProviderEvent::ToolCall(ToolCall::new(
                "call_1",
                "get_weather",
                "{\"city\":\"Paris\"}"
            )),
            ProviderEvent::ToolCall(ToolCall::new("call_2", "lookup", "{\"q\":1}")),
            ProviderEvent::Finished {
                finish_reason: Some("tool_calls".to_owned()),
                usage: Usage {
                    input_tokens: 11,
                    output_tokens: 7,
                },
            },
        ]
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn streams_thinking_deltas_with_content_across_split_chunks() {
    let frames = vec![
        delta_chunk(json!({"reasoning_content": "先想"})),
        delta_chunk(json!({"reasoning_content": "再想"})),
        delta_chunk(json!({"content": "答"})),
        // JSON 里 content 在 reasoning_content 之前，输出仍固定为先思考、后正文。
        delta_chunk(json!({"content": "案", "reasoning_content": "补充"})),
        finish_chunk("stop"),
        usage_chunk(9, 4),
        DONE_FRAME.to_owned(),
    ];
    let mut response = sse_head().as_bytes().to_vec();
    for frame in &frames {
        response.extend_from_slice(frame.as_bytes());
    }
    // 切成任意 23 字节的小块：SSE 行、JSON 与多字节 UTF-8 字符都可能跨网络 chunk。
    let chunks: Vec<Vec<u8>> = response.chunks(23).map(<[u8]>::to_vec).collect();
    let server = spawn_mock_server(move |_, _| MockAction::RespondChunks {
        chunks: chunks.clone(),
        gap: Duration::from_millis(1),
    })
    .await;

    let provider = provider(&server);
    let events = collect_for(&provider, "think").await;
    assert_eq!(
        events,
        vec![
            ProviderEvent::ThinkingDelta("先想".to_owned()),
            ProviderEvent::ThinkingDelta("再想".to_owned()),
            ProviderEvent::TextDelta("答".to_owned()),
            ProviderEvent::ThinkingDelta("补充".to_owned()),
            ProviderEvent::TextDelta("案".to_owned()),
            ProviderEvent::Finished {
                finish_reason: Some("stop".to_owned()),
                usage: Usage {
                    input_tokens: 9,
                    output_tokens: 4,
                },
            },
        ]
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn reasoning_content_takes_priority_and_falls_back_to_reasoning() {
    let server = spawn_mock_server(|attempt, _| {
        let deltas = match attempt {
            1 => vec![json!({"reasoning_content": "primary", "reasoning": "fallback"})],
            2 => vec![json!({"reasoning": "fallback-only"})],
            3 => vec![json!({"reasoning_content": null, "reasoning": "after-null"})],
            4 => vec![json!({"reasoning_content": "", "reasoning": "after-empty"})],
            5 => vec![json!({"reasoning_content": "primary-only", "reasoning": null})],
            6 => vec![json!({"reasoning_content": "", "reasoning": ""})],
            7 => vec![json!({"reasoning_content": null, "reasoning": null})],
            8 => vec![
                json!({"reasoning_content": "primary", "reasoning": "ignored"}),
                json!({"content": "reply"}),
            ],
            _ => vec![json!({})],
        };
        let mut frames: Vec<String> = deltas.into_iter().map(delta_chunk).collect();
        frames.push(finish_chunk("stop"));
        frames.push(DONE_FRAME.to_owned());
        MockAction::Respond(sse_body(&frames))
    })
    .await;
    let provider = provider(&server);
    let finished = ProviderEvent::Finished {
        finish_reason: Some("stop".to_owned()),
        usage: Usage::default(),
    };
    let thinking = |text: &str| ProviderEvent::ThinkingDelta(text.to_owned());

    // 1. 两个字段都有非空值时只取 reasoning_content。
    let events = collect_for(&provider, "1").await;
    assert_eq!(events, vec![thinking("primary"), finished.clone()]);

    // 2. 首选字段缺失时回退到 reasoning。
    let events = collect_for(&provider, "2").await;
    assert_eq!(events, vec![thinking("fallback-only"), finished.clone()]);

    // 3. 首选字段为 null / 空串时同样回退。
    let events = collect_for(&provider, "3").await;
    assert_eq!(events, vec![thinking("after-null"), finished.clone()]);
    let events = collect_for(&provider, "4").await;
    assert_eq!(events, vec![thinking("after-empty"), finished.clone()]);

    // 4. 回退字段为 null 或缺失不影响首选字段。
    let events = collect_for(&provider, "5").await;
    assert_eq!(events, vec![thinking("primary-only"), finished.clone()]);

    // 5. 两个字段都为空串 / null 时忽略，不产生空思考事件。
    let events = collect_for(&provider, "6").await;
    assert_eq!(events, vec![finished.clone()]);
    let events = collect_for(&provider, "7").await;
    assert_eq!(events, vec![finished.clone()]);

    // 6. 后续正文仍按 TextDelta 发出，不会被思考内容替代。
    let events = collect_for(&provider, "8").await;
    assert_eq!(
        events,
        vec![
            thinking("primary"),
            ProviderEvent::TextDelta("reply".to_owned()),
            finished
        ]
    );
    assert_eq!(server.requests().len(), 8);
}

#[tokio::test]
async fn rejects_non_string_reasoning_fields_as_invalid_response() {
    let server = spawn_mock_server(|attempt, _| {
        let delta = match attempt {
            1 => json!({"reasoning_content": 42}),
            2 => json!({"reasoning": ["not", "text"]}),
            3 => json!({"reasoning_content": "ok", "reasoning": 7}),
            _ => json!({}),
        };
        MockAction::Respond(sse_body(&[
            delta_chunk(delta),
            finish_chunk("stop"),
            DONE_FRAME.to_owned(),
        ]))
    })
    .await;
    let provider = provider(&server);

    let cases = [
        (1u32, "reasoning_content"),
        (2, "reasoning"),
        (3, "reasoning"),
    ];
    for (attempt, field) in cases {
        let events = collect_for(&provider, &attempt.to_string()).await;
        assert_eq!(events.len(), 1, "attempt {attempt}: {events:?}");
        let error = failed_event(&events);
        assert_eq!(
            error.code(),
            config::CODE_PROVIDER_RESPONSE_INVALID,
            "attempt {attempt}"
        );
        assert!(!error.retryable, "attempt {attempt}");
        assert!(
            error.message.contains(field),
            "attempt {attempt} 的错误文案应指出字段 {field}: {}",
            error.message
        );
        assert!(
            error.message.contains("string or null"),
            "attempt {attempt}: {}",
            error.message
        );
    }
    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn orders_thinking_content_tool_calls_usage_and_finish() {
    let frames = vec![
        // content 在 JSON 字段顺序里更靠前，但同一 delta 内仍固定先发思考、后发正文。
        delta_chunk(json!({
            "content": "intro",
            "reasoning_content": "plan",
            "tool_calls": [{
                "index": 1,
                "id": "call_b",
                "type": "function",
                "function": {"name": "lookup", "arguments": "{\"q\":"}
            }]
        })),
        delta_chunk(json!({
            "reasoning_content": "more",
            "tool_calls": [{
                "index": 1,
                "function": {"arguments": "1}"}
            }]
        })),
        delta_chunk(json!({
            "tool_calls": [{
                "index": 0,
                "id": "call_a",
                "type": "function",
                "function": {"name": "echo", "arguments": "{}"}
            }]
        })),
        finish_chunk("tool_calls"),
        usage_chunk(21, 8),
        DONE_FRAME.to_owned(),
    ];
    let server = spawn_mock_server(move |_, _| MockAction::Respond(sse_body(&frames))).await;
    let provider = provider(&server);

    let events = collect_for(&provider, "use tools").await;
    assert_eq!(
        events,
        vec![
            ProviderEvent::ThinkingDelta("plan".to_owned()),
            ProviderEvent::TextDelta("intro".to_owned()),
            ProviderEvent::ThinkingDelta("more".to_owned()),
            ProviderEvent::ToolCall(ToolCall::new("call_a", "echo", "{}")),
            ProviderEvent::ToolCall(ToolCall::new("call_b", "lookup", "{\"q\":1}")),
            ProviderEvent::Finished {
                finish_reason: Some("tool_calls".to_owned()),
                usage: Usage {
                    input_tokens: 21,
                    output_tokens: 8,
                },
            },
        ]
    );
}

#[tokio::test]
async fn maps_http_errors_to_provider_errors_without_leaking_key() {
    let cases = [
        (400, "Bad Request", "invalid_request_error", false),
        (401, "Unauthorized", "invalid_request_error", false),
        (429, "Too Many Requests", "rate_limit_error", true),
        (500, "Internal Server Error", "server_error", true),
        (503, "Service Unavailable", "server_error", true),
    ];
    for (status, reason, error_type, retryable) in cases {
        // 故意让上游错误体回显密钥，验证错误文案会脱敏。
        let body = format!(
            r#"{{"error":{{"message":"boom {status} for {API_KEY}","type":"{error_type}"}}}}"#
        );
        let body_for_stub = body.clone();
        let server = spawn_mock_server(move |_, _| {
            MockAction::Respond(status_response(status, reason, &body_for_stub))
        })
        .await;
        let provider = provider(&server);
        let error = match provider
            .stream(request(vec![ProviderMessage::User("hi".to_owned())]))
            .await
        {
            Ok(_) => panic!("HTTP {status} 必须在建流阶段失败"),
            Err(error) => error,
        };
        assert_eq!(
            error.code(),
            config::CODE_PROVIDER_HTTP_STATUS,
            "status {status}"
        );
        assert_eq!(error.retryable, retryable, "status {status}");
        assert!(
            error.message.contains(&status.to_string()),
            "错误文案应包含状态码: {}",
            error.message
        );
        assert!(
            error.message.contains("boom"),
            "错误文案应包含上游细节: {}",
            error.message
        );
        assert!(
            error.message.contains(config::REDACTED_VALUE),
            "回显的密钥应被脱敏: {}",
            error.message
        );
        assert!(
            !error.message.contains(API_KEY),
            "HTTP {status} 错误文案泄露密钥: {}",
            error.message
        );
        assert!(!format!("{error:?}").contains(API_KEY));
        assert_eq!(server.requests().len(), 1, "HTTP 错误不自动重试");
    }
}

#[tokio::test]
async fn maps_closed_connection_to_retryable_transport_error() {
    let server = spawn_mock_server(|_, _| MockAction::Close).await;
    let provider = provider(&server);
    let error = match provider
        .stream(request(vec![ProviderMessage::User("hi".to_owned())]))
        .await
    {
        Ok(_) => panic!("连接被关闭必须在建流阶段失败"),
        Err(error) => error,
    };
    assert_eq!(error.code(), config::CODE_PROVIDER_TRANSPORT);
    assert!(error.retryable);
    assert!(!error.message.contains(API_KEY));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn maps_protocol_and_stream_failures_to_failed_events() {
    let server = spawn_mock_server(|attempt, _| {
        let frames: Vec<String> = match attempt {
            1 => vec!["data: {\"choices\":[".to_owned(), DONE_FRAME.to_owned()],
            2 => vec![
                data_frame(json!({"id": "chatcmpl-no-choices"})),
                DONE_FRAME.to_owned(),
            ],
            3 => vec![data_frame(json!({
                "error": {
                    "message": "overloaded",
                    "type": "server_error",
                    "code": "server_error"
                }
            }))],
            4 => vec![text_chunk("partial")],
            5 => vec![finish_chunk("length")],
            6 => vec![text_chunk("x"), DONE_FRAME.to_owned()],
            _ => vec!["data: {\"choices\":\"nope\"}\n\n".to_owned()],
        };
        MockAction::Respond(sse_body(&frames))
    })
    .await;
    let provider = provider(&server);

    // 1. 非法 JSON：单一 Failed，不可重试，不带 Finished。
    let events = collect_for(&provider, "1").await;
    assert_eq!(events.len(), 1, "events: {events:?}");
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_RESPONSE_INVALID);
    assert!(!error.retryable);
    assert!(
        error.message.contains(config::ERR_PROVIDER_RESPONSE_JSON),
        "{}",
        error.message
    );

    // 2. 缺少 choices。
    let events = collect_for(&provider, "2").await;
    assert_eq!(events.len(), 1, "events: {events:?}");
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_RESPONSE_INVALID);
    assert!(!error.retryable);
    assert!(
        error.message.contains(config::ERR_PROVIDER_MISSING_CHOICES),
        "{}",
        error.message
    );

    // 3. 流内错误对象：保留错误信息，server_error 可重试。
    let events = collect_for(&provider, "3").await;
    assert_eq!(events.len(), 1, "events: {events:?}");
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_STREAM_ERROR);
    assert!(error.retryable);
    assert!(error.message.contains("overloaded"), "{}", error.message);

    // 4. 没有 finish_reason / [DONE] 就断流：已收到的文本先发出，再 Failed。
    let events = collect_for(&provider, "4").await;
    assert_eq!(events.len(), 2, "events: {events:?}");
    assert_eq!(events[0], ProviderEvent::TextDelta("partial".to_owned()));
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_STREAM_INCOMPLETE);
    assert!(error.retryable);
    assert!(
        error
            .message
            .contains(config::ERR_PROVIDER_STREAM_INCOMPLETE),
        "{}",
        error.message
    );

    // 5. 已有 finish_reason 但服务端没发 [DONE] 就关闭：视为正常结束。
    let events = collect_for(&provider, "5").await;
    assert_eq!(
        events,
        vec![ProviderEvent::Finished {
            finish_reason: Some("length".to_owned()),
            usage: Usage::default(),
        }]
    );

    // 6. [DONE] 是显式成功终态，即使没有 finish_reason。
    let events = collect_for(&provider, "6").await;
    assert_eq!(
        events,
        vec![
            ProviderEvent::TextDelta("x".to_owned()),
            ProviderEvent::Finished {
                finish_reason: None,
                usage: Usage::default(),
            },
        ]
    );

    // 7. choices 类型不对。
    let events = collect_for(&provider, "7").await;
    assert_eq!(events.len(), 1, "events: {events:?}");
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_RESPONSE_INVALID);
    assert!(!error.retryable);
}

#[tokio::test]
async fn serializes_history_messages_and_tools() {
    let server = spawn_mock_server(|_, _| {
        MockAction::Respond(sse_body(&[
            text_chunk("ok"),
            finish_chunk("stop"),
            DONE_FRAME.to_owned(),
        ]))
    })
    .await;
    let provider = provider(&server);
    let tools = vec![ToolDefinition {
        name: "echo".to_owned(),
        description: "Echo text".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        }),
    }];
    let full_request = ProviderRequest {
        messages: vec![
            ProviderMessage::System("sys".to_owned()),
            ProviderMessage::User("hello".to_owned()),
            ProviderMessage::Assistant {
                content: "calling tool".to_owned(),
                tool_calls: vec![ToolCall::new("call_1", "echo", "{\"text\":\"hi\"}")],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_1".to_owned(),
                content: "{\"error\":\"denied\"}".to_owned(),
                is_error: true,
            },
            ProviderMessage::Assistant {
                content: "plain".to_owned(),
                tool_calls: Vec::new(),
            },
            ProviderMessage::User("again".to_owned()),
        ],
        tools: tools.clone(),
    };

    let stream = provider
        .stream(full_request)
        .await
        .expect("打开 Provider 流");
    let events = collect(stream).await;
    assert_eq!(finished_event(&events).0.as_deref(), Some("stop"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].json(),
        json!({
            "model": "test-model",
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hello"},
                {
                    "role": "assistant",
                    "content": "calling tool",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"error\":\"denied\"}"},
                {"role": "assistant", "content": "plain"},
                {"role": "user", "content": "again"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "echo",
                    "description": "Echo text",
                    "parameters": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"]
                    }
                }
            }]
        })
    );
    assert!(requests[0].json()["messages"][3].get("is_error").is_none());
    assert!(!requests[0].body.contains(API_KEY));

    // 关闭 include_usage 且无工具时，相应字段被省略。
    let config = OpenAiCompatibleConfig::new(server.base_url(), "test-model", API_KEY)
        .with_include_usage(false)
        .with_api_key("other-key");
    let provider = provider_with(config);
    let events = collect_for(&provider, "hi").await;
    assert_eq!(finished_event(&events).0.as_deref(), Some("stop"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let body = requests[1].json();
    assert!(body.get("stream_options").is_none());
    assert!(body.get("tools").is_none());
    assert_eq!(body["messages"], json!([{"role": "user", "content": "hi"}]));
    assert_eq!(
        requests[1].header("Authorization"),
        Some("Bearer other-key")
    );
}

#[test]
fn config_validation_and_endpoint_joining() {
    assert_eq!(
        OpenAiCompatibleConfig::new("http://127.0.0.1:8080/v1/", "m", "k").endpoint(),
        "http://127.0.0.1:8080/v1/chat/completions"
    );
    assert_eq!(
        OpenAiCompatibleConfig::new("http://127.0.0.1:8080/v1", "m", "k").endpoint(),
        "http://127.0.0.1:8080/v1/chat/completions"
    );
    assert_eq!(
        OpenAiCompatibleConfig::new("https://api.example.com", "m", "k").endpoint(),
        "https://api.example.com/chat/completions"
    );
    assert_eq!(
        OpenAiCompatibleConfig::new("https://api.example.com/v1/chat/completions", "m", "k")
            .endpoint(),
        "https://api.example.com/v1/chat/completions"
    );
    assert_eq!(
        OpenAiCompatibleConfig::new("https://api.example.com/v1/chat/completions/", "m", "k")
            .endpoint(),
        "https://api.example.com/v1/chat/completions"
    );

    OpenAiCompatibleConfig::new("http://127.0.0.1:0", "model", "key")
        .validate()
        .expect("默认配置应合法");
    OpenAiCompatibleConfig::new("http://127.0.0.1:0", "model", "")
        .validate()
        .expect("空 key（无鉴权本地服务）应合法");

    let invalid = [
        OpenAiCompatibleConfig::new("", "model", "key"),
        OpenAiCompatibleConfig::new("not a url", "model", "key"),
        OpenAiCompatibleConfig::new("ftp://127.0.0.1/v1", "model", "key"),
        OpenAiCompatibleConfig::new("http://", "model", "key"),
        OpenAiCompatibleConfig::new("http://user:pass@127.0.0.1/v1", "model", "key"),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1?api-version=1", "model", "key"),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1#frag", "model", "key"),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "   ", "key"),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key")
            .with_connect_timeout(Duration::ZERO),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key")
            .with_response_timeout(Duration::ZERO),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key")
            .with_idle_timeout(Duration::ZERO),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key")
            .with_pool_idle_timeout(Duration::ZERO),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key")
            .with_pool_max_idle_per_host(0),
        OpenAiCompatibleConfig::new("http://127.0.0.1/v1", "model", "key\nInjected: x"),
    ];
    for case in invalid {
        let error = case.validate().expect_err("非法配置必须被拒绝");
        assert_eq!(error.code(), config::CODE_PROVIDER_INVALID_CONFIG);
        assert!(!error.retryable);
        assert!(
            !error.message.contains("Injected"),
            "非法 key 不得进入错误文案: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn reports_response_header_and_stream_idle_timeouts() {
    let server = spawn_mock_server(|attempt, _| match attempt {
        1 => MockAction::HoldOpen {
            bytes: Vec::new(),
            closed: None,
        },
        _ => MockAction::HoldOpen {
            bytes: sse_body(&[text_chunk("slow")]),
            closed: None,
        },
    })
    .await;
    let config = OpenAiCompatibleConfig::new(server.base_url(), "test-model", API_KEY)
        .with_response_timeout(Duration::from_millis(100))
        .with_idle_timeout(Duration::from_millis(100));
    let provider = provider_with(config);

    // 服务端一直不返回响应头。
    let error = match provider
        .stream(request(vec![ProviderMessage::User("hi".to_owned())]))
        .await
    {
        Ok(_) => panic!("缺少响应头必须超时"),
        Err(error) => error,
    };
    assert_eq!(error.code(), config::CODE_PROVIDER_TIMEOUT);
    assert!(error.retryable);
    assert!(
        error.message.contains(config::ERR_PROVIDER_TIMEOUT),
        "{}",
        error.message
    );
    assert!(!error.message.contains(API_KEY));

    // 收到一个文本块后服务端保持沉默：先产出 TextDelta，再因空闲超时 Failed。
    let events = collect_for(&provider, "hi").await;
    assert_eq!(events.len(), 2, "events: {events:?}");
    assert_eq!(events[0], ProviderEvent::TextDelta("slow".to_owned()));
    let error = failed_event(&events);
    assert_eq!(error.code(), config::CODE_PROVIDER_TIMEOUT);
    assert!(error.retryable);
    assert!(!error.message.contains(API_KEY));
}

#[tokio::test]
async fn dropping_the_stream_closes_the_upstream_connection() {
    let closed = Arc::new(Notify::new());
    let closed_for_server = Arc::clone(&closed);
    let server = spawn_mock_server(move |_, _| MockAction::HoldOpen {
        bytes: sse_body(&[text_chunk("first")]),
        closed: Some(Arc::clone(&closed_for_server)),
    })
    .await;
    let provider = provider(&server);
    let mut stream = provider
        .stream(request(vec![ProviderMessage::User("hi".to_owned())]))
        .await
        .expect("打开 Provider 流");
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("等待首个事件超时")
        .expect("流不应提前结束");
    assert_eq!(first, ProviderEvent::TextDelta("first".to_owned()));

    // 丢弃流即取消：不应有后台任务残留，上游连接应观察到断连。
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), closed.notified())
        .await
        .expect("上游应观察到客户端断开");
}

// ---------------------------------------------------------------------------
// 与 AgentRuntime 的端到端垂直切片
// ---------------------------------------------------------------------------

struct EchoTool;

impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_owned(),
            description: "Echo text".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async move {
            let text = arguments
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(format!("echo:{text}"))
        })
    }
}

struct NoApprovals;

impl ApprovalGate for NoApprovals {
    fn request_approval(&self, _request: ApprovalRequest) -> ApprovalFuture<'_> {
        Box::pin(async { Err(ApprovalError::new("approval gate should not be called")) })
    }
}

#[tokio::test]
async fn runtime_runs_tool_loop_against_local_openai_stub() {
    let server = spawn_mock_server(|attempt, _| {
        let frames = match attempt {
            1 => vec![
                data_frame(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
                }]}}]})),
                finish_chunk("tool_calls"),
                DONE_FRAME.to_owned(),
            ],
            _ => vec![
                text_chunk("done"),
                finish_chunk("stop"),
                DONE_FRAME.to_owned(),
            ],
        };
        MockAction::Respond(sse_body(&frames))
    })
    .await;
    let provider = Arc::new(provider(&server));
    let mut tools = ToolRegistry::new();
    tools.register(EchoTool, false).expect("注册 echo 工具");
    let runtime = AgentRuntime::new(provider, Arc::new(tools), Arc::new(NoApprovals));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn(
            TurnRequest {
                session_id: "s1".to_owned(),
                turn_id: "t1".to_owned(),
                messages: vec![ProviderMessage::User("run echo".to_owned())],
            },
            &events_tx,
            &cancel,
        )
        .await
        .expect("回合应完成");
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(outcome.usage, Usage::default());
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::ToolCall)
    );
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::ToolResult)
    );
    assert!(events.iter().any(|event| event.r#type == EventType::Text));
    assert_eq!(
        events.last().map(|event| event.r#type),
        Some(EventType::Done)
    );

    let tool_definition = json!({
        "type": "function",
        "function": {
            "name": "echo",
            "description": "Echo text",
            "parameters": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }
        }
    });
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0].json();
    let second = requests[1].json();
    assert_eq!(first["tools"], json!([tool_definition.clone()]));
    assert_eq!(second["tools"], json!([tool_definition]));
    assert_eq!(
        second["messages"],
        json!([
            {"role": "user", "content": "run echo"},
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "echo", "arguments": "{\"text\":\"hi\"}"}
                }]
            },
            {"role": "tool", "tool_call_id": "call_1", "content": "echo:hi"}
        ])
    );
    assert!(!requests[0].body.contains(API_KEY));
    assert!(!requests[1].body.contains(API_KEY));
}

#[tokio::test]
async fn runtime_maps_thinking_events_and_excludes_them_from_assistant_content() {
    let server = spawn_mock_server(|_, _| {
        MockAction::Respond(sse_body(&[
            delta_chunk(json!({"reasoning_content": "思考"})),
            delta_chunk(json!({"reasoning_content": "过程", "content": "最终"})),
            delta_chunk(json!({"content": "回答"})),
            finish_chunk("stop"),
            usage_chunk(5, 4),
            DONE_FRAME.to_owned(),
        ]))
    })
    .await;
    let runtime = AgentRuntime::new(
        Arc::new(provider(&server)),
        Arc::new(ToolRegistry::new()),
        Arc::new(NoApprovals),
    );
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn(
            TurnRequest {
                session_id: "s1".to_owned(),
                turn_id: "t1".to_owned(),
                messages: vec![ProviderMessage::User("think".to_owned())],
            },
            &events_tx,
            &cancel,
        )
        .await
        .expect("回合应完成");
    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        outcome.usage,
        Usage {
            input_tokens: 5,
            output_tokens: 4,
        }
    );
    assert_eq!(
        events.iter().map(|event| event.r#type).collect::<Vec<_>>(),
        vec![
            EventType::Thinking,
            EventType::Thinking,
            EventType::Text,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ]
    );
    assert_eq!(
        events[0].data_field(config::FIELD_CONTENT),
        Some(&json!("思考"))
    );
    assert_eq!(
        events[1].data_field(config::FIELD_CONTENT),
        Some(&json!("过程"))
    );
    assert_eq!(
        events[2].data_field(config::FIELD_CONTENT),
        Some(&json!("最终"))
    );
    assert_eq!(
        events[3].data_field(config::FIELD_CONTENT),
        Some(&json!("回答"))
    );
    // 最终 assistant 消息只包含 content 增量，不包含思考内容。
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("think".to_owned()),
            ProviderMessage::Assistant {
                content: "最终回答".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}
