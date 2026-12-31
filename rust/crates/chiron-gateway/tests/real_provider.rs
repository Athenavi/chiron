//! 跨层集成测试：真实 OpenAI-compatible HTTP 流式 Provider → `AgentRuntime` → gateway 回合 /
//! 工具 / 审批 / SSE / 落库，全程不访问外网。
//!
//! # 被测链路
//!
//! - 测试进程内的 `tokio::net::TcpListener`（`127.0.0.1:0`）运行手写 Chat Completions SSE
//!   stub：第一轮校验 `Authorization`、请求体消息与 `tools`，把工具调用拆成多个 SSE 增量帧
//!   （参数 JSON 与 HTTP 响应都跨 TCP 写入块）后以 `finish_reason = "tool_calls"`、`usage`、
//!   `[DONE]` 结束；第二轮记录包含工具结果的 `messages`，流式返回文本增量、`usage`、
//!   `finish_reason = "stop"` 与 `[DONE]`。
//! - 被测 Provider 是真实的 [`OpenAiCompatibleProvider`]（`reqwest` 网络 I/O + SSE 解析），
//!   经 [`AgentService`] 注入 gateway；模型调用不经过 `MockProvider`。
//! - 回合、审批、消息列表与事件流都走完整的 axum 路由（`MockConnectInfo` + Bearer 认证），
//!   存储是临时 SQLite（`chiron-store`），事件经网关 `EventBus` 与会话 SSE 路由读取。
//!
//! # 覆盖
//!
//! - 批准：审批路由 `approve` → 工具执行 → 第二轮真实 Provider 请求携带 assistant(tool_calls)
//!   与 tool 结果 → 最终文本由 SSE 文本增量拼合 → 回合/消息/事件落库，SSE 与总线负载一致。
//! - 拒绝：审批路由 `reject` → 工具不执行 → 拒绝结果以错误 JSON 回灌并持久化
//!   `is_error = true` 的 metadata；第二轮请求的 tool 消息在协议层不带 `is_error` 字段
//!   （Chat Completions 没有该字段，引擎已把错误写进 `content`）。
//! - 错误：上游 HTTP 500 携带回显密钥 → 真实 Provider 建流失败 → 网关 200 + `failed` 回合，
//!   错误脱敏且不落任何成功的 assistant 消息。
//!
//! # 边界
//!
//! stub 只监听回环地址，Provider 的 `base_url` 指向它，不请求外网或任何真实厂商。因此本文件
//! **不覆盖**真实外网 TLS/DNS/代理、真实厂商协议差异（非 Bearer 鉴权、多 choice 合并、非
//! function 工具、`reasoning_content` 等扩展字段）与真实模型的生成行为；这些由 `chiron-engine`
//! 的 Provider 测试和真实环境 smoke 负责。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::{
    OpenAiCompatibleConfig, OpenAiCompatibleProvider, Tool, ToolDefinition, ToolError, ToolFuture,
    ToolRegistry,
};
use chiron_gateway::auth::{AuthStore, AuthUser};
use chiron_gateway::config::{Config, LOCAL_OWNER_EMAIL, SSE_READY_DATA};
use chiron_gateway::events::{EventScope, EventSubscription, EventTryRecvError, ScopedEvent};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState, SqliteAuthStore};
use chiron_store::{SessionScope, SqliteStore, TurnStatus as StoreTurnStatus};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";

const API_KEY: &str = "sk-gateway-e2e-secret-0123456789";
const MODEL: &str = "stub-gpt";
const USER_PROMPT: &str = "Please echo the word approved with the guarded tool.";
const TOOL_NAME: &str = "guarded_echo";
const TOOL_DESCRIPTION: &str = "Echo a guarded value for the integration test.";
const TOOL_CALL_ID: &str = "call_stub_1";
const TOOL_ARGUMENTS: &str = r#"{"value":"approved"}"#;
/// 模型在流里逐片下发的参数分片，拼起来必须等于 [`TOOL_ARGUMENTS`]。
const ARGUMENT_FRAGMENTS: [&str; 3] = [r#"{"value":""#, "appr", r#"oved"}"#];
const TOOL_RESULT: &str = "stub tool result: approved";
const FINAL_DELTAS: [&str; 3] = ["The tool ", "returned: ", "stub tool result: approved."];
const FINAL_TEXT: &str = "The tool returned: stub tool result: approved.";
const REJECT_REASON: &str = "not now";
const REJECT_DELTAS: [&str; 2] = ["Understood. ", "I will not call the tool again."];
const REJECT_FINAL: &str = "Understood. I will not call the tool again.";
const FIRST_USAGE: (u64, u64) = (13, 9);
const SECOND_USAGE: (u64, u64) = (21, 5);
const DONE_FRAME: &str = "data: [DONE]\n\n";

// ---------------------------------------------------------------------------
// 手写 OpenAI Chat Completions SSE stub（tokio TcpListener，127.0.0.1:0）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StubRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl StubRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("stub request body is not JSON: {error}: {}", self.body))
    }
}

type StubResponder = dyn Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static;

struct StubServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<StubRequest>>>,
    accept_task: JoinHandle<()>,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl StubServer {
    async fn spawn<F>(respond: F) -> Self
    where
        F: Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stub listener on loopback");
        let addr = listener.local_addr().expect("read stub listener address");
        let requests: Arc<Mutex<Vec<StubRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let respond: Arc<StubResponder> = Arc::new(respond);
        let accept_task = {
            let requests = Arc::clone(&requests);
            let connections = Arc::clone(&connections);
            tokio::spawn(async move {
                let mut attempt: u32 = 0;
                loop {
                    let Ok((mut stream, _peer)) = listener.accept().await else {
                        break;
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
        Self {
            addr,
            requests,
            accept_task,
            connections,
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

async fn serve_connection(
    stream: &mut TcpStream,
    attempt: u32,
    requests: &Arc<Mutex<Vec<StubRequest>>>,
    respond: &Arc<StubResponder>,
) {
    let Some(request) = read_request(stream).await else {
        return;
    };
    requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(request.clone());
    for chunk in respond(attempt, &request) {
        if stream.write_all(&chunk).await.is_err() || stream.flush().await.is_err() {
            return;
        }
        // 让出调度，让“一个响应拆成多次写入”的流式形态真正发生；不依赖 sleep 赌时序。
        tokio::task::yield_now().await;
    }
    let _ = stream.shutdown().await;
}

async fn read_request(stream: &mut TcpStream) -> Option<StubRequest> {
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
    Some(StubRequest {
        method,
        path,
        headers,
        body,
    })
}

fn sse_head() -> &'static str {
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
}

fn data_frame(payload: Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(&payload).expect("serialize SSE frame")
    )
}

/// 把完整 SSE 响应按固定字节数切成多次 TCP 写入；HTTP 头、SSE 帧与 JSON 都会跨 chunk，
/// 由真实 Provider 的 SSE 解析器重组。
fn chunked_sse(frames: &[String]) -> Vec<Vec<u8>> {
    let mut response = String::from(sse_head());
    for frame in frames {
        response.push_str(frame);
    }
    response.as_bytes().chunks(37).map(<[u8]>::to_vec).collect()
}

fn text_chunk(text: &str) -> String {
    data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null,
        }],
    }))
}

fn finish_chunk(reason: &str) -> String {
    data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": reason,
        }],
    }))
}

fn usage_chunk(input: u64, output: u64) -> String {
    data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [],
        "usage": {
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output,
        },
    }))
}

/// 第一轮：命中工具调用的流（`id`/`name` 先到，参数 JSON 分片后到）。
fn tool_call_frames(argument_fragments: &[&str]) -> Vec<String> {
    debug_assert_eq!(argument_fragments.concat(), TOOL_ARGUMENTS);
    let mut frames = vec![data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": MODEL,
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": TOOL_CALL_ID,
                    "type": "function",
                    "function": {"name": TOOL_NAME, "arguments": ""},
                }],
            },
            "finish_reason": null,
        }],
    }))];
    for fragment in argument_fragments {
        frames.push(data_frame(json!({
            "id": "chatcmpl-stub",
            "object": "chat.completion.chunk",
            "model": MODEL,
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {"arguments": fragment},
                    }],
                },
                "finish_reason": null,
            }],
        })));
    }
    frames.push(finish_chunk("tool_calls"));
    frames.push(usage_chunk(FIRST_USAGE.0, FIRST_USAGE.1));
    frames.push(DONE_FRAME.to_owned());
    frames
}

/// 第二轮：文本增量 + `finish_reason` + `usage` + `[DONE]`。
fn text_frames(deltas: &[&str], usage: (u64, u64)) -> Vec<String> {
    let mut frames: Vec<String> = deltas.iter().map(|delta| text_chunk(delta)).collect();
    frames.push(finish_chunk("stop"));
    frames.push(usage_chunk(usage.0, usage.1));
    frames.push(DONE_FRAME.to_owned());
    frames
}

fn status_response(status: u16, reason: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// 第一次请求返回工具调用流；之后的请求返回给定的最终文本流。
fn tool_then_text(
    final_deltas: &'static [&'static str],
    usage: (u64, u64),
) -> impl Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static {
    move |attempt, _request| {
        if attempt == 1 {
            chunked_sse(&tool_call_frames(&ARGUMENT_FRAGMENTS))
        } else {
            chunked_sse(&text_frames(final_deltas, usage))
        }
    }
}

/// 所有请求都返回 500，并在错误体里回显 API key（用于验证两级脱敏）。
fn http_500_with_echoed_key() -> impl Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static
{
    |_attempt, _request| {
        let body = format!(
            r#"{{"error":{{"message":"upstream exploded for {API_KEY}","type":"server_error"}}}}"#
        );
        vec![status_response(500, "Internal Server Error", &body)]
    }
}

// ---------------------------------------------------------------------------
// 测试工具与装配
// ---------------------------------------------------------------------------

fn guarded_echo_parameters() -> Value {
    json!({
        "type": "object",
        "properties": { "value": { "type": "string" } },
        "required": ["value"],
    })
}

fn expected_tools() -> Value {
    json!([{
        "type": "function",
        "function": {
            "name": TOOL_NAME,
            "description": TOOL_DESCRIPTION,
            "parameters": guarded_echo_parameters(),
        },
    }])
}

/// 需要审批的测试工具：记录调用参数并返回可断言文本，不触碰文件系统或网络。
struct GuardedEchoTool {
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
}

impl Tool for GuardedEchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: TOOL_NAME.to_owned(),
            description: TOOL_DESCRIPTION.to_owned(),
            parameters: guarded_echo_parameters(),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let calls = Arc::clone(&self.calls);
        Box::pin(async move {
            let value = arguments
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(arguments);
            Ok::<String, ToolError>(format!("stub tool result: {value}"))
        })
    }
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn post_json(uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(body).expect("body must serialize"),
        ))
        .expect("request must build")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_for(state: &AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("loopback peer");
    router(state.clone()).layer(MockConnectInfo(addr))
}

async fn read_json(response: axum::response::Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body must be valid json")
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    (status, read_json(response).await)
}

async fn bootstrap_owner(app: &Router) -> (String, Value) {
    let (status, body) = send(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned();
    (token, body["data"]["user"].clone())
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = send(
        app,
        with_token(post_json("/v1/sessions", &json!({ "title": title })), token),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) {
    let (status, body) = send(
        app,
        with_token(
            post_json(
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": content }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn owner_user(store: &Arc<SqliteStore>) -> AuthUser {
    SqliteAuthStore::new(Arc::clone(store))
        .find_by_identifier(LOCAL_OWNER_EMAIL)
        .expect("local owner must exist after bootstrap")
}

/// 等待一条已发布事件；超时只是失败兜底，不用于猜测时序。
async fn next_published_event(subscription: &mut EventSubscription) -> ScopedEvent {
    tokio::time::timeout(Duration::from_secs(5), subscription.recv())
        .await
        .expect("timed out waiting for a published run event")
        .expect("event subscription must remain open")
}

/// 读取 SSE 响应体上的下一帧（`event` 名 + `data` 文本），忽略心跳帧。
async fn next_sse_frame(
    stream: &mut (impl futures_util::Stream<Item = Result<Bytes, axum::Error>> + Unpin),
    buffer: &mut String,
) -> (String, String) {
    loop {
        if let Some(frame_end) = buffer.find("\n\n") {
            let frame: String = buffer.drain(..frame_end + 2).collect();
            let mut event = String::new();
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(value) = line.strip_prefix("event: ") {
                    event = value.to_owned();
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = value.to_owned();
                }
            }
            if event != "heartbeat" {
                return (event, data);
            }
            continue;
        }
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for an SSE frame")
            .expect("SSE stream ended before the expected frame")
            .expect("SSE body chunk must be readable");
        let text = String::from_utf8(chunk.to_vec()).expect("SSE chunk must be utf-8");
        buffer.push_str(&text.replace("\r\n", "\n"));
    }
}

fn spawn_turn(app: &Router, token: &str, session_id: &str) -> JoinHandle<(StatusCode, Value)> {
    let uri = format!("/v1/sessions/{session_id}/turns");
    let request = with_token(post_json(&uri, &json!({})), token);
    let turn_app = app.clone();
    tokio::spawn(async move {
        let response = turn_app.oneshot(request).await.expect("turn request");
        let status = response.status();
        (status, read_json(response).await)
    })
}

async fn post_decision(
    app: &Router,
    token: &str,
    session_id: &str,
    body: &Value,
) -> (StatusCode, Value) {
    send(
        app,
        with_token(
            post_json(
                &format!("/v1/sessions/{session_id}/approvals/{TOOL_CALL_ID}"),
                body,
            ),
            token,
        ),
    )
    .await
}

/// 一条完整链路所需的真实 Provider、stub、临时 SQLite、网关状态与已登录 owner 会话。
///
/// 字段按声明顺序 drop：先释放依赖临时目录的 store/state/app/subscription，最后才删 `_dir`，
/// 避免 Windows 上数据库句柄未关闭导致目录清理失败。
struct Harness {
    store: Arc<SqliteStore>,
    state: AppState,
    app: Router,
    token: String,
    owner: AuthUser,
    owner_id: String,
    owner_tenant: i64,
    session_id: String,
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
    server: StubServer,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn start<F>(respond: F) -> Self
    where
        F: Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static,
    {
        let server = StubServer::spawn(respond).await;
        let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
            server.base_url(),
            MODEL,
            API_KEY,
        ))
        .expect("real OpenAI-compatible provider must construct from the stub config");
        let calls: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry
            .register(
                GuardedEchoTool {
                    calls: Arc::clone(&calls),
                },
                true,
            )
            .expect("guarded test tool must register");
        let agent = AgentService::new(Arc::new(provider))
            .with_model(MODEL)
            .with_tools(Arc::new(registry))
            .with_redacted_secret(API_KEY);

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary sqlite store"),
        );
        store.migrate().expect("migrate temporary sqlite store");
        let state = AppState::with_sqlite_store(
            Config {
                turn_timeout: Duration::from_secs(10),
                ..Config::default()
            },
            Arc::clone(&store),
        )
        .with_agent(agent);
        let app = app_for(&state);
        let (token, owner_json) = bootstrap_owner(&app).await;
        let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
        let owner = owner_user(&store);
        assert_eq!(owner.id, owner_id);
        assert_eq!(owner.tenant_id, owner_tenant);
        let session_id = create_session(&app, &token, "real provider turn").await;
        append_user_message(&app, &token, &session_id, USER_PROMPT).await;
        Self {
            store,
            state,
            app,
            token,
            owner,
            owner_id,
            owner_tenant,
            session_id,
            calls,
            server,
            _dir: dir,
        }
    }

    fn scope(&self) -> SessionScope {
        SessionScope::new(&self.owner_id, self.owner_tenant)
    }

    fn stored_events(&self) -> Vec<chiron_store::RunEvent> {
        self.store
            .list_events_after_for(&self.scope(), &self.session_id, 0, -1)
            .expect("list stored run events")
    }

    fn recorded_calls(&self) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|arguments| Value::Object(arguments.clone()))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 断言辅助
// ---------------------------------------------------------------------------

fn event_kinds(events: &[chiron_store::RunEvent]) -> Vec<&str> {
    events.iter().map(|event| event.kind.as_str()).collect()
}

fn payload_kinds(payloads: &[Value]) -> Vec<&str> {
    payloads
        .iter()
        .map(|payload| payload["type"].as_str().unwrap_or_default())
        .collect()
}

/// 校验一条真实发往 stub 的请求：路径、Bearer 鉴权、标准头、模型、流式选项与工具定义。
fn assert_upstream_request(request: &StubRequest) -> Value {
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/v1/chat/completions");
    let expected_auth = format!("Bearer {API_KEY}");
    assert_eq!(
        request.header("Authorization"),
        Some(expected_auth.as_str()),
        "real provider must send the configured Bearer token"
    );
    assert_eq!(request.header("Content-Type"), Some("application/json"));
    assert_eq!(request.header("Accept"), Some("text/event-stream"));
    assert!(
        !request.body.contains(API_KEY),
        "API key must not be serialized into the request body"
    );
    let body = request.json();
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("request body must be an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["messages", "model", "stream", "stream_options", "tools"]
    );
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["tools"], expected_tools());
    body
}

/// 校验一个回合的两次上游调用：首轮只有 user + tools；次轮回放 assistant(tool_calls) 与
/// tool 结果（`content` 由运行时生成，协议层没有 `is_error` 字段）。
fn assert_tool_turn_requests(h: &Harness, expected_tool_content: &str) {
    let requests = h.server.requests();
    assert_eq!(
        requests.len(),
        2,
        "one turn must make exactly two upstream model calls"
    );
    let first = assert_upstream_request(&requests[0]);
    assert_eq!(
        first["messages"],
        json!([{"role": "user", "content": USER_PROMPT}]),
        "first request must contain only the persisted user message"
    );

    let second = assert_upstream_request(&requests[1]);
    let expected_messages = json!([
        {"role": "user", "content": USER_PROMPT},
        {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": TOOL_CALL_ID,
                "type": "function",
                "function": {"name": TOOL_NAME, "arguments": TOOL_ARGUMENTS},
            }],
        },
        {
            "role": "tool",
            "tool_call_id": TOOL_CALL_ID,
            "content": expected_tool_content,
        },
    ]);
    assert_eq!(
        second["messages"], expected_messages,
        "second request must replay the assistant tool call and the tool result"
    );
    assert_eq!(
        second["messages"][1]["tool_calls"][0]["function"]["arguments"], TOOL_ARGUMENTS,
        "fragmented tool arguments must be reassembled into one JSON string"
    );
    assert!(
        second["messages"][2].get("is_error").is_none(),
        "Chat Completions has no tool-message is_error field; error state lives in content/metadata: {}",
        second["messages"][2]
    );
}

/// 校验回合、运行事件与事件总线负载：先落库再发布，负载逐字节一致且 seq/id 连续。
fn assert_event_log(
    h: &Harness,
    turn_id: &str,
    published: &[String],
    expected_kinds: &[&str],
) -> Vec<Value> {
    let stored = h.stored_events();
    assert_eq!(event_kinds(&stored), expected_kinds);
    assert_eq!(
        published.len(),
        stored.len(),
        "every persisted run event must be published exactly once"
    );
    let mut payloads = Vec::with_capacity(stored.len());
    for (index, event) in stored.iter().enumerate() {
        assert_eq!(event.turn_id.as_deref(), Some(turn_id));
        assert_eq!(
            event.payload, published[index],
            "event bus payload must equal the persisted payload byte for byte"
        );
        let payload: Value =
            serde_json::from_str(&event.payload).expect("stored event payload must be JSON");
        assert_eq!(payload["type"], event.kind);
        assert_eq!(payload["seq"], index as u64 + 1);
        assert_eq!(payload["id"], format!("{turn_id}:{}", index + 1));
        payloads.push(payload);
    }
    payloads
}

fn assert_completed_turn(h: &Harness, turn_id: &str) {
    let turns = h
        .store
        .list_turns_for(&h.scope(), &h.session_id)
        .expect("list turns");
    assert_eq!(turns.len(), 1);
    let turn = &turns[0];
    assert_eq!(turn.id, turn_id);
    assert_eq!(turn.status, StoreTurnStatus::Completed);
    assert_eq!(turn.error, None);
    assert_eq!(turn.model.as_deref(), Some(MODEL));
    assert_eq!(
        turn.input_tokens,
        Some((FIRST_USAGE.0 + SECOND_USAGE.0) as i64)
    );
    assert_eq!(
        turn.output_tokens,
        Some((FIRST_USAGE.1 + SECOND_USAGE.1) as i64)
    );
    assert!(turn.finished_at.is_some());
}

/// 落库消息：user / assistant(tool_calls) / tool / assistant(final)，含内部 metadata。
fn assert_persisted_tool_messages(
    h: &Harness,
    tool_content: &str,
    final_text: &str,
    is_error: bool,
) {
    let stored = h
        .store
        .list_messages_for(&h.scope(), &h.session_id)
        .expect("list stored messages");
    let roles: Vec<&str> = stored.iter().map(|message| message.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    for (index, message) in stored.iter().enumerate() {
        assert_eq!(
            message.seq,
            index as i64 + 1,
            "messages must be stored in run order"
        );
    }
    assert_eq!(stored[0].content, USER_PROMPT);
    assert_eq!(stored[0].metadata, None);
    assert_eq!(stored[1].content, "");
    assert_eq!(
        serde_json::from_str::<Value>(stored[1].metadata.as_deref().expect("assistant metadata"))
            .expect("assistant metadata must be JSON"),
        json!({"tool_calls": [{
            "id": TOOL_CALL_ID,
            "name": TOOL_NAME,
            "arguments": TOOL_ARGUMENTS,
        }]})
    );
    assert_eq!(stored[2].content, tool_content);
    assert_eq!(
        serde_json::from_str::<Value>(stored[2].metadata.as_deref().expect("tool metadata"))
            .expect("tool metadata must be JSON"),
        json!({"tool_call_id": TOOL_CALL_ID, "is_error": is_error})
    );
    assert_eq!(stored[3].content, final_text);
    assert_eq!(
        stored[3].metadata, None,
        "plain assistant messages must not write metadata"
    );
}

async fn assert_public_messages(h: &Harness, expected: &[(&str, &str)], tool_error: Option<bool>) {
    let (status, body) = send(
        &h.app,
        with_token(
            request("GET", &format!("/v1/sessions/{}/messages", h.session_id)),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"]["items"].as_array().expect("message items");
    assert_eq!(items.len(), expected.len());
    for (item, (role, content)) in items.iter().zip(expected) {
        assert_eq!(item["role"], *role);
        assert_eq!(item["content"], *content);
        assert!(
            item.get("metadata").is_none(),
            "internal metadata must not leak to clients: {item}"
        );
        match *role {
            "assistant" if tool_error.is_some() && content.is_empty() => {
                assert_eq!(
                    item["tool_calls"],
                    json!([{
                        "id": TOOL_CALL_ID,
                        "name": TOOL_NAME,
                        "arguments": TOOL_ARGUMENTS,
                    }])
                );
                assert!(item.get("tool_call_id").is_none());
                assert!(item.get("is_error").is_none());
            }
            "tool" => {
                assert_eq!(item["tool_call_id"], TOOL_CALL_ID);
                assert_eq!(
                    item["is_error"],
                    tool_error.expect("tool flow must declare is_error")
                );
                assert!(item.get("tool_calls").is_none());
            }
            _ => assert_eq!(
                item.as_object()
                    .expect("message object")
                    .keys()
                    .map(String::as_str)
                    .filter(|key| matches!(*key, "tool_calls" | "tool_call_id" | "is_error"))
                    .count(),
                0,
                "plain messages must not expose tool fields: {item}"
            ),
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[tokio::test]
async fn real_openai_provider_approval_flow_streams_over_sse_and_persists_tool_history() {
    assert_eq!(
        FINAL_DELTAS.concat(),
        FINAL_TEXT,
        "stub text deltas must concatenate to the expected final reply"
    );
    let h = Harness::start(tool_then_text(&FINAL_DELTAS, SECOND_USAGE)).await;
    let mut subscription = h
        .state
        .event_bus()
        .subscribe_for_session(&h.owner, &h.session_id);

    // 先经完整认证打开会话 SSE 流并消费 ready；之后所有运行事件都从这条真实路由读取。
    let sse_request = with_token(
        request("GET", &format!("/v1/events?session_id={}", h.session_id)),
        &h.token,
    );
    let sse_response = h
        .app
        .clone()
        .oneshot(sse_request)
        .await
        .expect("SSE request must not fail");
    assert_eq!(sse_response.status(), StatusCode::OK);
    let mut sse_body = sse_response.into_body().into_data_stream();
    let mut sse_buffer = String::new();
    let (event, data) = next_sse_frame(&mut sse_body, &mut sse_buffer).await;
    assert_eq!(event, "ready");
    assert_eq!(data, SSE_READY_DATA);

    let mut turn_task = spawn_turn(&h.app, &h.token, &h.session_id);

    // 回合停在审批上：SSE 依次收到 usage / tool_call / approval，之后没有终态事件。
    let mut pre_approval = Vec::new();
    let approval = loop {
        let (event, data) = next_sse_frame(&mut sse_body, &mut sse_buffer).await;
        assert_eq!(event, "message");
        let payload: Value = serde_json::from_str(&data).expect("SSE payload must be JSON");
        let kind = payload["type"].as_str().unwrap_or_default();
        if kind == "approval" {
            break payload;
        }
        assert!(
            !matches!(kind, "done" | "cancelled" | "error"),
            "turn ended before asking for approval: {payload}"
        );
        pre_approval.push(payload);
    };
    assert_eq!(payload_kinds(&pre_approval), vec!["usage", "tool_call"]);
    assert_eq!(
        pre_approval[0]["data"],
        json!({"input_tokens": FIRST_USAGE.0, "output_tokens": FIRST_USAGE.1}),
        "first upstream usage must be visible before approval"
    );
    assert_eq!(
        pre_approval[1]["data"],
        json!({"id": TOOL_CALL_ID, "name": TOOL_NAME, "arguments": TOOL_ARGUMENTS}),
        "fragmented tool call must be reassembled before approval"
    );
    assert_eq!(approval["seq"], 3);
    assert_eq!(
        approval["data"],
        json!({"id": TOOL_CALL_ID, "name": TOOL_NAME, "arguments": TOOL_ARGUMENTS})
    );
    let turn_id = approval["id"]
        .as_str()
        .expect("approval event id")
        .strip_suffix(":3")
        .expect("approval must be the third event of the turn")
        .to_owned();
    assert!(
        turn_id.starts_with("turn_"),
        "unexpected turn id: {turn_id}"
    );

    // 审批未决：工具未执行、第二次模型调用未发生、回合与事件仍处于运行中。
    assert!(
        h.recorded_calls().is_empty(),
        "the guarded tool must not run before approval"
    );
    assert!(
        !turn_task.is_finished(),
        "HTTP turn must stay pending while approval is awaited"
    );
    let requests = h.server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the second model call must wait for approval and tool execution"
    );
    let first_body = assert_upstream_request(&requests[0]);
    assert_eq!(
        first_body["messages"],
        json!([{"role": "user", "content": USER_PROMPT}])
    );
    let pending = h.stored_events();
    assert_eq!(
        event_kinds(&pending),
        vec!["usage", "tool_call", "approval"]
    );
    let running = h
        .store
        .list_turns_for(&h.scope(), &h.session_id)
        .expect("turns while pending");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].status, StoreTurnStatus::Running);
    assert!(running[0].finished_at.is_none());

    // 事件总线与 SSE 负载一致，且此时发布的三条事件都已先落库。
    let mut expected_prefix = pre_approval;
    expected_prefix.push(approval.clone());
    let mut published = Vec::new();
    for expected in &expected_prefix {
        let event = next_published_event(&mut subscription).await;
        assert_eq!(
            event.scope(),
            &EventScope::for_session(&h.owner, &h.session_id)
        );
        let payload: Value = serde_json::from_str(event.payload()).expect("bus payload JSON");
        assert_eq!(
            &payload, expected,
            "SSE and event bus must carry the same event payload"
        );
        published.push(event.payload().to_owned());
    }
    assert!(
        matches!(subscription.try_recv(), Err(EventTryRecvError::Empty)),
        "no additional event may be published while approval is pending"
    );
    let persisted_prefix: Vec<String> = pending.iter().map(|event| event.payload.clone()).collect();
    assert_eq!(
        published, persisted_prefix,
        "events must be persisted before they are published"
    );

    // 走审批路由批准；工具执行后真实 Provider 发起第二次模型调用。
    let (status, body) = post_decision(
        &h.app,
        &h.token,
        &h.session_id,
        &json!({"decision": "approve", "reason": "looks fine"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));

    // 继续从同一条 SSE 流读取 tool_result / text* / usage / done。
    let mut remaining = Vec::new();
    loop {
        let (event, data) = next_sse_frame(&mut sse_body, &mut sse_buffer).await;
        assert_eq!(event, "message");
        let payload: Value = serde_json::from_str(&data).expect("SSE payload must be JSON");
        let kind = payload["type"].as_str().unwrap_or_default().to_owned();
        remaining.push(payload);
        if kind == "done" {
            break;
        }
        assert!(
            !matches!(kind.as_str(), "error" | "cancelled"),
            "turn failed after approval: {remaining:?}"
        );
    }
    drop(sse_body);

    let (status, body) = tokio::time::timeout(Duration::from_secs(10), &mut turn_task)
        .await
        .expect("turn must finish after approval")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = body["data"].clone();
    assert_eq!(data["turn_id"], turn_id.as_str());
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], FIRST_USAGE.0 + SECOND_USAGE.0);
    assert_eq!(data["output_tokens"], FIRST_USAGE.1 + SECOND_USAGE.1);
    assert!(data["error"].is_null());
    let messages = data["messages"].as_array().expect("turn messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "");
    assert_eq!(messages[0]["seq"], 2);
    assert_eq!(
        messages[0]["tool_calls"],
        json!([{
            "id": TOOL_CALL_ID,
            "name": TOOL_NAME,
            "arguments": TOOL_ARGUMENTS,
        }])
    );
    assert!(messages[0].get("metadata").is_none());
    assert!(messages[0].get("tool_call_id").is_none());
    assert!(messages[0].get("is_error").is_none());
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["content"], TOOL_RESULT);
    assert_eq!(messages[1]["seq"], 3);
    assert_eq!(messages[1]["tool_call_id"], TOOL_CALL_ID);
    assert_eq!(messages[1]["is_error"], false);
    assert!(messages[1].get("metadata").is_none());
    assert!(messages[1].get("tool_calls").is_none());
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(
        messages[2]["content"], FINAL_TEXT,
        "final assistant content must be the concatenation of streamed deltas"
    );
    assert_eq!(messages[2]["seq"], 4);
    for key in ["tool_calls", "tool_call_id", "is_error", "metadata"] {
        assert!(
            messages[2].get(key).is_none(),
            "plain assistant messages must not expose {key}: {}",
            messages[2]
        );
    }

    // 收齐事件总线剩余负载，逐个与 SSE 帧对齐。
    for expected in &remaining {
        let event = next_published_event(&mut subscription).await;
        assert_eq!(
            event.scope(),
            &EventScope::for_session(&h.owner, &h.session_id)
        );
        let payload: Value = serde_json::from_str(event.payload()).expect("bus payload JSON");
        assert_eq!(&payload, expected, "SSE and event bus must agree");
        published.push(event.payload().to_owned());
    }
    assert!(matches!(
        subscription.try_recv(),
        Err(EventTryRecvError::Empty)
    ));

    let expected_kinds = [
        "usage",
        "tool_call",
        "approval",
        "tool_result",
        "text",
        "text",
        "text",
        "usage",
        "done",
    ];
    let payloads = assert_event_log(&h, &turn_id, &published, &expected_kinds);
    assert_eq!(
        payload_kinds(&remaining),
        vec!["tool_result", "text", "text", "text", "usage", "done"]
    );
    assert_eq!(
        payloads[2], approval,
        "persisted approval event must equal the live approval payload"
    );
    assert_eq!(
        payloads[3]["data"],
        json!({
            "id": TOOL_CALL_ID,
            "name": TOOL_NAME,
            "content": TOOL_RESULT,
            "bytes": TOOL_RESULT.len(),
        }),
        "tool_result payload"
    );
    assert!(payloads[3]["data"].get("error").is_none());
    for (index, delta) in FINAL_DELTAS.iter().enumerate() {
        assert_eq!(payloads[4 + index]["data"]["content"], *delta);
    }
    assert_eq!(
        payloads[7]["data"],
        json!({"input_tokens": SECOND_USAGE.0, "output_tokens": SECOND_USAGE.1})
    );
    let total_input = FIRST_USAGE.0 + SECOND_USAGE.0;
    let total_output = FIRST_USAGE.1 + SECOND_USAGE.1;
    assert_eq!(payloads[8]["data"]["finish_reason"], "stop");
    assert_eq!(payloads[8]["data"]["input_tokens"], total_input);
    assert_eq!(payloads[8]["data"]["output_tokens"], total_output);
    assert_eq!(
        payloads[8]["data"]["usage"],
        json!({"input_tokens": total_input, "output_tokens": total_output})
    );

    // 真实 Provider 的第二次请求与网关落库。
    assert_tool_turn_requests(&h, TOOL_RESULT);
    assert_eq!(h.recorded_calls(), vec![json!({"value": "approved"})]);
    assert_completed_turn(&h, &turn_id);
    assert_persisted_tool_messages(&h, TOOL_RESULT, FINAL_TEXT, false);
    assert_public_messages(
        &h,
        &[
            ("user", USER_PROMPT),
            ("assistant", ""),
            ("tool", TOOL_RESULT),
            ("assistant", FINAL_TEXT),
        ],
        Some(false),
    )
    .await;
}

#[tokio::test]
async fn real_openai_provider_rejected_tool_result_is_replayed_and_persisted_as_error() {
    assert_eq!(
        REJECT_DELTAS.concat(),
        REJECT_FINAL,
        "stub text deltas must concatenate to the expected rejection reply"
    );
    let h = Harness::start(tool_then_text(&REJECT_DELTAS, SECOND_USAGE)).await;
    let denial = format!(r#"{{"error":"Tool '{TOOL_NAME}' denied by user: {REJECT_REASON}"}}"#);
    assert_eq!(
        serde_json::from_str::<Value>(&denial).expect("denial content must be JSON"),
        json!({"error": format!("Tool '{TOOL_NAME}' denied by user: {REJECT_REASON}")})
    );
    let mut subscription = h
        .state
        .event_bus()
        .subscribe_for_session(&h.owner, &h.session_id);
    let mut turn_task = spawn_turn(&h.app, &h.token, &h.session_id);

    // 从事件总线观察到 approval 之前，只能收到 usage / tool_call / approval。
    let mut published = Vec::new();
    let approval = loop {
        let event = next_published_event(&mut subscription).await;
        assert_eq!(
            event.scope(),
            &EventScope::for_session(&h.owner, &h.session_id)
        );
        let payload: Value = serde_json::from_str(event.payload()).expect("bus payload JSON");
        let kind = payload["type"].as_str().unwrap_or_default().to_owned();
        published.push(event.payload().to_owned());
        if kind == "approval" {
            break payload;
        }
        assert!(
            !matches!(kind.as_str(), "done" | "cancelled" | "error"),
            "turn ended before asking for approval: {payload}"
        );
    };
    assert_eq!(
        published.len(),
        3,
        "usage + tool_call + approval must be published before the decision"
    );
    let first_payload: Value =
        serde_json::from_str(&published[0]).expect("first published payload JSON");
    let second_payload: Value =
        serde_json::from_str(&published[1]).expect("second published payload JSON");
    assert_eq!(first_payload["type"], "usage");
    assert_eq!(second_payload["type"], "tool_call");
    assert_eq!(
        second_payload["data"], approval["data"],
        "tool_call and approval events must describe the same call"
    );
    assert_eq!(approval["data"]["arguments"], TOOL_ARGUMENTS);
    assert!(h.recorded_calls().is_empty());
    assert!(!turn_task.is_finished());
    let requests = h.server.requests();
    assert_eq!(requests.len(), 1);
    let first_body = assert_upstream_request(&requests[0]);
    assert_eq!(
        first_body["messages"],
        json!([{"role": "user", "content": USER_PROMPT}])
    );
    assert!(matches!(
        subscription.try_recv(),
        Err(EventTryRecvError::Empty)
    ));

    // 拒绝：工具不执行，拒绝理由进入 tool 结果并回灌给模型。
    let (status, body) = post_decision(
        &h.app,
        &h.token,
        &h.session_id,
        &json!({"decision": "reject", "reason": REJECT_REASON}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));

    let (status, body) = tokio::time::timeout(Duration::from_secs(10), &mut turn_task)
        .await
        .expect("rejected turn must finish")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = body["data"].clone();
    let turn_id = data["turn_id"].as_str().expect("turn id").to_owned();
    assert_eq!(data["status"], "completed");
    assert!(data["error"].is_null());
    assert_eq!(data["input_tokens"], FIRST_USAGE.0 + SECOND_USAGE.0);
    assert_eq!(data["output_tokens"], FIRST_USAGE.1 + SECOND_USAGE.1);
    let messages = data["messages"].as_array().expect("turn messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "");
    assert_eq!(
        messages[0]["tool_calls"],
        json!([{
            "id": TOOL_CALL_ID,
            "name": TOOL_NAME,
            "arguments": TOOL_ARGUMENTS,
        }])
    );
    assert!(messages[0].get("metadata").is_none());
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["content"], denial.as_str());
    assert_eq!(messages[1]["tool_call_id"], TOOL_CALL_ID);
    assert_eq!(messages[1]["is_error"], true);
    assert!(messages[1].get("metadata").is_none());
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], REJECT_FINAL);
    for key in ["tool_calls", "tool_call_id", "is_error", "metadata"] {
        assert!(
            messages[2].get(key).is_none(),
            "plain assistant messages must not expose {key}: {}",
            messages[2]
        );
    }

    // 回合请求返回时所有事件都已发布到总线。
    while let Ok(event) = subscription.try_recv() {
        assert_eq!(
            event.scope(),
            &EventScope::for_session(&h.owner, &h.session_id)
        );
        published.push(event.payload().to_owned());
    }

    let expected_kinds = [
        "usage",
        "tool_call",
        "approval",
        "tool_result",
        "text",
        "text",
        "usage",
        "done",
    ];
    let payloads = assert_event_log(&h, &turn_id, &published, &expected_kinds);
    assert_eq!(payloads[2], approval);
    assert_eq!(
        payloads[3]["data"],
        json!({
            "id": TOOL_CALL_ID,
            "name": TOOL_NAME,
            "content": denial.as_str(),
            "bytes": denial.len(),
            "error": true,
        }),
        "rejected tool must be recorded as an errored tool_result"
    );
    for (index, delta) in REJECT_DELTAS.iter().enumerate() {
        assert_eq!(payloads[4 + index]["data"]["content"], *delta);
    }
    assert_eq!(
        payloads[6]["data"],
        json!({"input_tokens": SECOND_USAGE.0, "output_tokens": SECOND_USAGE.1})
    );
    assert_eq!(payloads[7]["data"]["finish_reason"], "stop");

    // 拒绝路径的上游请求、落库 metadata 与公开消息列表。
    assert!(
        h.recorded_calls().is_empty(),
        "a rejected tool must never execute"
    );
    assert_tool_turn_requests(&h, &denial);
    assert_completed_turn(&h, &turn_id);
    assert_persisted_tool_messages(&h, &denial, REJECT_FINAL, true);
    assert_public_messages(
        &h,
        &[
            ("user", USER_PROMPT),
            ("assistant", ""),
            ("tool", denial.as_str()),
            ("assistant", REJECT_FINAL),
        ],
        Some(true),
    )
    .await;
}

#[tokio::test]
async fn real_openai_provider_http_error_fails_the_turn_without_persisting_an_assistant_message() {
    let h = Harness::start(http_500_with_echoed_key()).await;
    let mut subscription = h
        .state
        .event_bus()
        .subscribe_for_session(&h.owner, &h.session_id);

    let (status, body) = send(
        &h.app,
        with_token(
            post_json(&format!("/v1/sessions/{}/turns", h.session_id), &json!({})),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = body["data"].clone();
    let turn_id = data["turn_id"].as_str().expect("turn id").to_owned();
    assert_eq!(data["status"], "failed");
    assert_eq!(data["input_tokens"], 0);
    assert_eq!(data["output_tokens"], 0);
    assert!(
        data["messages"]
            .as_array()
            .expect("turn messages")
            .is_empty(),
        "a failed provider call must not produce assistant messages"
    );
    let error = data["error"]
        .as_str()
        .expect("failed turn error")
        .to_owned();
    assert!(
        error.contains("status 500"),
        "status must be visible: {error}"
    );
    assert!(
        error.contains("upstream exploded"),
        "upstream detail should survive sanitization: {error}"
    );
    assert!(
        error.contains("[REDACTED]"),
        "the echoed API key must be redacted: {error}"
    );
    assert!(!error.contains(API_KEY), "raw API key leaked: {error}");
    assert!(
        !body.to_string().contains(API_KEY),
        "API key leaked into the HTTP response: {body}"
    );

    // 真实 Provider 只发一次请求（不自动重试），鉴权与工具定义照常。
    let requests = h.server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the runtime must not retry a failed provider call in the same turn"
    );
    let request_body = assert_upstream_request(&requests[0]);
    assert_eq!(
        request_body["messages"],
        json!([{"role": "user", "content": USER_PROMPT}])
    );

    // 落库：failed 回合、仅 user 消息、唯一 error 事件且不含密钥。
    let turns = h
        .store
        .list_turns_for(&h.scope(), &h.session_id)
        .expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, turn_id);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert_eq!(turns[0].error.as_deref(), Some(error.as_str()));
    assert_eq!(turns[0].input_tokens, Some(0));
    assert_eq!(turns[0].output_tokens, Some(0));
    assert!(turns[0].finished_at.is_some());

    let stored_messages = h
        .store
        .list_messages_for(&h.scope(), &h.session_id)
        .expect("messages");
    assert_eq!(
        stored_messages.len(),
        1,
        "a failed turn must not persist an assistant message"
    );
    assert_eq!(stored_messages[0].role, "user");
    assert_eq!(stored_messages[0].content, USER_PROMPT);
    assert_eq!(stored_messages[0].metadata, None);
    assert!(
        h.recorded_calls().is_empty(),
        "no tool may run when the provider call itself fails"
    );

    let stored = h.stored_events();
    assert_eq!(event_kinds(&stored), vec!["error"]);
    let payload: Value =
        serde_json::from_str(&stored[0].payload).expect("error event payload must be JSON");
    assert_eq!(payload["type"], "error");
    assert_eq!(payload["data"]["error"]["message"], error.as_str());
    assert_eq!(
        payload["data"]["error"]["code"], "provider_http_status",
        "the real provider's stable error code must reach the gateway event"
    );
    assert_eq!(payload["data"]["error"]["retryable"], true);
    assert_eq!(payload["data"]["content"], error.as_str());
    assert!(
        !stored[0].payload.contains(API_KEY) && !stored[0].payload.contains("sk-gateway-e2e"),
        "persisted error event leaked the API key: {}",
        stored[0].payload
    );

    let event = next_published_event(&mut subscription).await;
    assert_eq!(
        event.scope(),
        &EventScope::for_session(&h.owner, &h.session_id)
    );
    assert_eq!(event.payload(), stored[0].payload.as_str());
    assert!(matches!(
        subscription.try_recv(),
        Err(EventTryRecvError::Empty)
    ));
    assert_public_messages(&h, &[("user", USER_PROMPT)], None).await;
}
