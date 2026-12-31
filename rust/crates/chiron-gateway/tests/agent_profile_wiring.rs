//! 跨层集成：Agent Profile 的 `model` / `tools` 与运行时 `context_policy` 真正接入
//! 网关回合执行链。
//!
//! 覆盖：
//! - 运行时设置 `context_policy` 通过管理 API 热更新后，真实回合的 OpenAI-compatible HTTP
//!   请求体被压缩（旧轮次删除、摘要占位、请求体变小），最终回复与落库正常，并且
//!   `compaction` 事件被真实落库；保护内容仍超预算且策略为 `fail` 时回合在 Provider 请求前
//!   稳定失败（`context_budget_exceeded`），不发出上游请求；
//! - Agent Profile 的 `model` 决定真实 Provider 与请求模型：默认 Provider 之外的已启用
//!   Provider 可按模型被选中；空 `model` 沿用默认 Provider；没有任何匹配（或只有停用
//!   Provider）时 503 `provider_unavailable`、不新建会话、不调用任何 Provider，绝不静默
//!   换模型；Profile `instructions` 仍作为首条 system 消息到达 Provider；
//! - Agent Profile 的 `tools` 是注册表级白名单：非空时与用户插件停用偏好取交集，未知 /
//!   未注册工具不会暴露也不能被模型调用（得到 `unknown tool` 错误结果）；空 `tools` 不按
//!   Profile 收窄（仍受用户停用偏好约束）；API Key 的 `tools:execute` 权限仍照常生效。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::{
    OpenAiCompatibleConfig, OpenAiCompatibleProvider, Tool, ToolDefinition, ToolError, ToolFuture,
    ToolRegistry,
};
use chiron_gateway::admin::ADMIN_SETTING_ITEM_PATH;
use chiron_gateway::agents::AGENTS_PATH;
use chiron_gateway::api_keys::API_KEYS_PATH;
use chiron_gateway::config::{Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_PROVIDER_UNAVAILABLE};
use chiron_gateway::router::router;
use chiron_gateway::session::{AgentMessageRole, MessageOutcome};
use chiron_gateway::{AgentService, AppState};
use chiron_store::{NewProvider, SessionScope, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50110";
const STUB_MODEL: &str = "stub-model";
const STUB_API_KEY: &str = "sk-agent-profile-wiring-0123456789";
const BIG_OLD_MARKER: &str = "BIG-OLD-HISTORY-7f3a";

// ---------------------------------------------------------------------------
// 手写 OpenAI Chat Completions SSE stub（与 real_provider / agent_tools 相同的传输形态）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StubRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl StubRequest {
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
    async fn start<F>(respond: F) -> Self
    where
        F: Fn(u32, &StubRequest) -> Vec<Vec<u8>> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stub listener on loopback");
        let addr = listener.local_addr().expect("read stub address");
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

fn chunked_sse(frames: &[String]) -> Vec<Vec<u8>> {
    let mut response = String::from(sse_head());
    for frame in frames {
        response.push_str(frame);
    }
    response.as_bytes().chunks(37).map(<[u8]>::to_vec).collect()
}

fn finish_chunk(reason: &str) -> String {
    data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": STUB_MODEL,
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
        "model": STUB_MODEL,
        "choices": [],
        "usage": {
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output,
        },
    }))
}

fn text_chunk(text: &str) -> String {
    data_frame(json!({
        "id": "chatcmpl-stub",
        "object": "chat.completion.chunk",
        "model": STUB_MODEL,
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": null,
        }],
    }))
}

/// 一条 assistant 工具调用消息：调用 id 与（可选）参数在同一步内全部给出。
fn tool_calls_frames(calls: &[(&str, &str, &str)]) -> Vec<String> {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            })
        })
        .collect();
    vec![
        data_frame(json!({
            "id": "chatcmpl-stub",
            "object": "chat.completion.chunk",
            "model": STUB_MODEL,
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "tool_calls": tool_calls},
                "finish_reason": null,
            }],
        })),
        finish_chunk("tool_calls"),
        usage_chunk(3, 2),
        "data: [DONE]\n\n".to_owned(),
    ]
}

fn text_frames(deltas: &[&str]) -> Vec<String> {
    let mut frames: Vec<String> = deltas.iter().map(|delta| text_chunk(delta)).collect();
    frames.push(finish_chunk("stop"));
    frames.push(usage_chunk(5, 4));
    frames.push("data: [DONE]\n\n".to_owned());
    frames
}

// ---------------------------------------------------------------------------
// 网关 HTTP / 存储辅助
// ---------------------------------------------------------------------------

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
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

async fn bootstrap_owner(app: &Router) -> (String, String, i64) {
    let (status, body) = send(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned();
    let id = body["data"]["user"]["id"]
        .as_str()
        .expect("owner id")
        .to_owned();
    let tenant = body["data"]["user"]["tenant_id"]
        .as_i64()
        .expect("owner tenant");
    (token, id, tenant)
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = send(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({"title": title})),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned()
}

async fn create_agent(app: &Router, token: &str, body: &Value) -> String {
    let (status, response) = send(
        app,
        with_token(json_request("POST", AGENTS_PATH, body), token),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    response["data"]["id"]
        .as_str()
        .expect("agent id must be a string")
        .to_owned()
}

async fn run_agent(
    app: &Router,
    token: &str,
    agent_id: &str,
    message: &str,
) -> (StatusCode, Value) {
    send(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message": message}),
            ),
            token,
        ),
    )
    .await
}

async fn run_turn(app: &Router, token: &str, session_id: &str) -> (StatusCode, Value) {
    send(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            token,
        ),
    )
    .await
}

async fn put_context_policy(
    app: &Router,
    token: &str,
    value: Value,
    expected_revision: u64,
) -> (StatusCode, Value) {
    let uri = ADMIN_SETTING_ITEM_PATH.replace("{key}", "context_policy");
    send(
        app,
        with_token(
            json_request(
                "PUT",
                &uri,
                &json!({"value": value, "expectedRevision": expected_revision}),
            ),
            token,
        ),
    )
    .await
}

async fn create_api_key(app: &Router, token: &str, name: &str, scopes: &[&str]) -> String {
    let (status, body) = send(
        app,
        with_token(
            json_request(
                "POST",
                API_KEYS_PATH,
                &json!({"name": name, "scopes": scopes}),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["key"]
        .as_str()
        .expect("plaintext key must be returned once")
        .to_owned()
}

async fn seed_history(
    app: &Router,
    token: &str,
    state: &AppState,
    user: &chiron_gateway::auth::AuthUser,
    history: &[(&str, &str)],
) -> String {
    let session_id = create_session(app, token, "context policy history").await;
    for (role, content) in history {
        let outcome = match *role {
            "user" => state
                .session_store()
                .try_append_user_message(user, &session_id, *content),
            "assistant" => state.session_store().try_append_agent_message(
                user,
                &session_id,
                AgentMessageRole::Assistant,
                *content,
            ),
            other => panic!("unsupported seeded role: {other}"),
        };
        assert!(
            matches!(outcome, MessageOutcome::Ok(_)),
            "seeding a {role} message must succeed"
        );
    }
    session_id
}

fn stored_events(
    store: &SqliteStore,
    owner_id: &str,
    tenant: i64,
    session_id: &str,
) -> Vec<chiron_store::RunEvent> {
    store
        .list_events_after_for(&SessionScope::new(owner_id, tenant), session_id, 0, -1)
        .expect("list stored run events")
}

fn event_payload(event: &chiron_store::RunEvent) -> Value {
    serde_json::from_str(&event.payload).expect("stored event payload is JSON")
}

fn provider_tool_names(request: &Value) -> Vec<&str> {
    request
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tool| tool["function"]["name"].as_str().expect("tool name"))
        .collect()
}

// ---------------------------------------------------------------------------
// 测试工具
// ---------------------------------------------------------------------------

struct CountingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

impl Tool for CountingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: format!("counting tool {}", self.name),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn execute(&self, _arguments: serde_json::Map<String, Value>) -> ToolFuture<'_> {
        let calls = Arc::clone(&self.calls);
        let name = self.name;
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<String, ToolError>(format!("ran {name}"))
        })
    }
}

/// 构造一个带三种工具（alpha / beta / gamma）的真实注册表，返回注册表与调用计数。
fn counting_registry() -> (
    ToolRegistry,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let alpha = Arc::new(AtomicUsize::new(0));
    let beta = Arc::new(AtomicUsize::new(0));
    let gamma = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            CountingTool {
                name: "alpha",
                calls: Arc::clone(&alpha),
            },
            false,
        )
        .expect("register alpha");
    registry
        .register(
            CountingTool {
                name: "beta",
                calls: Arc::clone(&beta),
            },
            false,
        )
        .expect("register beta");
    registry
        .register(
            CountingTool {
                name: "gamma",
                calls: Arc::clone(&gamma),
            },
            false,
        )
        .expect("register gamma");
    (registry, alpha, beta, gamma)
}

fn tool_message_for<'a>(messages: &'a [Value], call_id: &str) -> &'a Value {
    messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("missing tool message for {call_id}: {messages:?}"))
}

// ---------------------------------------------------------------------------
// 1. ContextPolicy：真实 HTTP Provider 请求被压缩 + 事件兼容 + 超限稳定失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_policy_from_runtime_settings_compacts_real_provider_requests() {
    let server =
        StubServer::start(|_attempt, _request| chunked_sse(&text_frames(&["compacted ", "reply"])))
            .await;
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        server.base_url(),
        STUB_MODEL,
        STUB_API_KEY,
    ))
    .expect("real OpenAI-compatible provider must construct from the stub config");
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary store"));
    store.migrate().expect("migrate temporary store");
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(15),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(
        AgentService::new(Arc::new(provider))
            .with_model(STUB_MODEL)
            .with_redacted_secret(STUB_API_KEY),
    );
    let app = app_for(&state);
    let (token, owner_id, tenant) = bootstrap_owner(&app).await;
    let owner = state
        .auth_store()
        .resolve_token(&token)
        .expect("owner auth user");
    let big_old = format!("{BIG_OLD_MARKER}:{}", "x".repeat(12_000));
    let history = [
        ("user", "old question"),
        ("assistant", big_old.as_str()),
        ("user", "current question"),
    ];

    // ---- Default policy: unlimited, no compaction event, full history reaches the stub. ----
    let baseline_session = seed_history(&app, &token, &state, &owner, &history).await;
    let (status, body) = run_turn(&app, &token, &baseline_session).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert_eq!(
        body["data"]["messages"][0]["content"], "compacted reply",
        "{body}"
    );
    let baseline_request = server.requests()[0].json();
    let baseline_messages = baseline_request["messages"]
        .as_array()
        .expect("messages array");
    assert_eq!(baseline_messages.len(), 3, "{baseline_request}");
    assert!(
        baseline_messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains(BIG_OLD_MARKER))),
        "unlimited default must send the full old history"
    );
    let baseline_body_len = server.requests()[0].body.len();
    let baseline_events = stored_events(&store, &owner_id, tenant, &baseline_session);
    assert!(
        baseline_events
            .iter()
            .all(|event| event.kind != "compaction"),
        "the unlimited default must not emit compaction events"
    );

    // ---- Hot-update the runtime setting through the real admin API. ----
    let (status, body) = put_context_policy(
        &app,
        &token,
        json!({
            "max_total_bytes": 2048,
            "keep_recent_turns": 1,
            "summary_placeholder": true
        }),
        0,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["effective"]["keep_recent_turns"], 1);

    let compacted_session = seed_history(&app, &token, &state, &owner, &history).await;
    let (status, body) = run_turn(&app, &token, &compacted_session).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert!(body["data"]["error"].is_null(), "{body}");
    assert_eq!(
        body["data"]["messages"][0]["content"], "compacted reply",
        "{body}"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "compaction must not add model calls"
    );
    let compacted_request = server.requests()[1].json();
    let compacted_messages = compacted_request["messages"]
        .as_array()
        .expect("messages array");
    assert_eq!(
        compacted_messages.len(),
        2,
        "old round is dropped and replaced by the summary notice: {compacted_request}"
    );
    assert!(
        compacted_messages.iter().all(|message| message["content"]
            .as_str()
            .is_none_or(|content| !content.contains(BIG_OLD_MARKER))),
        "compacted request must not carry the old large message"
    );
    assert_eq!(compacted_messages[0]["role"], "system");
    assert!(
        compacted_messages[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("runtime context notice")),
        "summary placeholder must be an explicit runtime notice: {compacted_request}"
    );
    assert!(
        server.requests()[1].body.len() < baseline_body_len,
        "compacted provider request body must be smaller ({} >= {baseline_body_len})",
        server.requests()[1].body.len()
    );

    // The compaction event is persisted (and therefore published to SSE) with its stats.
    let events = stored_events(&store, &owner_id, tenant, &compacted_session);
    let compaction = events
        .iter()
        .find(|event| event.kind == "compaction")
        .expect("compaction event must be persisted");
    let payload = event_payload(compaction);
    assert_eq!(payload["type"], "compaction");
    assert_eq!(payload["data"]["messages_before"], 3);
    assert_eq!(payload["data"]["messages_after"], 2);
    assert_eq!(payload["data"]["messages_dropped"], 2);
    assert_eq!(payload["data"]["summaries_added"], 1);
    assert_eq!(payload["data"]["budget_bytes"], 2048);
    assert_eq!(payload["data"]["over_budget"], false);
    assert!(
        payload["data"]["bytes_after"]
            .as_u64()
            .expect("bytes_after")
            < payload["data"]["bytes_before"]
                .as_u64()
                .expect("bytes_before")
    );
    assert_eq!(
        events.last().map(|event| event.kind.as_str()),
        Some("done"),
        "the terminal event must remain the last event"
    );

    // ---- Tight budget with overflow_behavior=fail: compaction is reported, but the blocked
    // provider call never happens and the turn ends failed with the stable budget error. ----
    let (status, body) = put_context_policy(
        &app,
        &token,
        json!({"max_total_bytes": 16, "keep_recent_turns": 1}),
        1,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let failed_session = seed_history(&app, &token, &state, &owner, &history).await;
    let requests_before = server.requests().len();
    let (status, body) = run_turn(&app, &token, &failed_session).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "failed", "{body}");
    assert!(
        body["data"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("context")),
        "budget failure must surface the context budget error: {body}"
    );
    assert_eq!(
        server.requests().len(),
        requests_before,
        "overflow_behavior=fail must not call the provider"
    );
    let events = stored_events(&store, &owner_id, tenant, &failed_session);
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert!(kinds.contains(&"compaction"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"error"), "{kinds:?}");
    let error_payload = event_payload(events.last().expect("error event"));
    assert_eq!(
        error_payload["data"]["error"]["code"], "context_budget_exceeded",
        "{error_payload}"
    );
    let compaction = events
        .iter()
        .find(|event| event.kind == "compaction")
        .expect("compaction event");
    assert_eq!(event_payload(compaction)["data"]["over_budget"], true);
}

// ---------------------------------------------------------------------------
// 2. Agent Profile model：按模型选择 Provider、默认回退、无匹配稳定失败
// ---------------------------------------------------------------------------

#[tokio::test]
async fn profile_model_selects_provider_and_missing_model_fails_without_session() {
    let default_server = StubServer::start(|_attempt, _request| {
        chunked_sse(&text_frames(&["reply from default provider"]))
    })
    .await;
    let special_server = StubServer::start(|_attempt, _request| {
        chunked_sse(&text_frames(&["reply from special provider"]))
    })
    .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary store"));
    store.migrate().expect("migrate temporary store");
    let default_provider = store
        .create_provider(NewProvider::new(
            "default-a",
            default_server.base_url(),
            ["model-a"],
        ))
        .expect("create default provider");
    store
        .set_default_provider(&default_provider.id)
        .expect("set default provider");
    store
        .create_provider(NewProvider::new(
            "special-b",
            special_server.base_url(),
            ["model-b"],
        ))
        .expect("create special provider");
    let disabled_provider = store
        .create_provider(
            NewProvider::new("disabled-c", special_server.base_url(), ["model-c"])
                .with_enabled(false),
        )
        .expect("create disabled provider");
    assert!(!disabled_provider.enabled);

    // No environment-variable fallback: only the provider registry can serve turns.
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(15),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(AgentService::new_unconfigured());
    let app = app_for(&state);
    let (token, _owner_id, _tenant) = bootstrap_owner(&app).await;
    let instructions = "MODEL-PROFILE-INSTR: answer with the provider reply.";

    // ---- Profile model picks the non-default enabled provider and sends that model name. ----
    let special_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Special Model Agent",
            "instructions": instructions,
            "model": "model-b",
            "tools": []
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &special_agent, "use special model").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    assert_eq!(
        body["data"]["turn"]["messages"][0]["content"], "reply from special provider",
        "{body}"
    );
    assert_eq!(special_server.requests().len(), 1);
    assert!(
        default_server.requests().is_empty(),
        "the default provider must not be called when the profile model matches another provider"
    );
    let special_wire = &special_server.requests()[0];
    assert_eq!(special_wire.method, "POST");
    assert_eq!(special_wire.path, "/v1/chat/completions");
    assert!(
        special_wire
            .headers
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("authorization")),
        "a keyless provider record must not invent an Authorization header"
    );
    let special_request = special_server.requests()[0].json();
    assert_eq!(special_request["model"], "model-b");
    assert_eq!(special_request["messages"][0]["role"], "system");
    assert_eq!(special_request["messages"][0]["content"], instructions);

    // ---- Empty model keeps the default provider and its default model. ----
    let default_agent = create_agent(
        &app,
        &token,
        &json!({"name": "Default Model Agent", "instructions": instructions}),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &default_agent, "use default").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    assert_eq!(
        body["data"]["turn"]["messages"][0]["content"], "reply from default provider",
        "{body}"
    );
    let default_request = default_server.requests()[0].json();
    assert_eq!(default_request["model"], "model-a");
    assert_eq!(default_request["messages"][0]["content"], instructions);

    // ---- Explicit model equal to the default provider's model also uses the default. ----
    let model_a_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Explicit Default Model",
            "instructions": instructions,
            "model": "model-a"
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &model_a_agent, "explicit model a").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    assert_eq!(default_server.requests().len(), 2);
    assert_eq!(default_server.requests()[1].json()["model"], "model-a");

    // ---- A model with no matching enabled provider fails stably, with no provider call or
    // orphan session. The default provider (which serves other models) must not be substituted. ----
    let sessions_before = {
        let (status, body) = send(
            &app,
            with_token(request("GET", "/v1/sessions?limit=100&offset=0"), &token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"]["total"].as_u64().expect("total")
    };
    let missing_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Missing Model Agent",
            "instructions": instructions,
            "model": "model-missing"
        }),
    )
    .await;
    let special_before = special_server.requests().len();
    let default_before = default_server.requests().len();
    let (status, body) = run_agent(&app, &token, &missing_agent, "no match").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], ERROR_CODE_PROVIDER_UNAVAILABLE);
    assert_eq!(special_server.requests().len(), special_before);
    assert_eq!(default_server.requests().len(), default_before);
    let (status, sessions) = send(
        &app,
        with_token(request("GET", "/v1/sessions?limit=100&offset=0"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    assert_eq!(
        sessions["data"]["total"].as_u64().expect("total"),
        sessions_before,
        "an unmatched model must fail before creating a session"
    );

    // ---- A model offered only by a disabled provider is not selected either. ----
    let disabled_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Disabled Provider Agent",
            "instructions": instructions,
            "model": "model-c"
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &disabled_agent, "disabled provider").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], ERROR_CODE_PROVIDER_UNAVAILABLE);
    assert_eq!(special_server.requests().len(), special_before);
    assert_eq!(default_server.requests().len(), default_before);
}

// ---------------------------------------------------------------------------
// 3. Agent Profile tools：白名单 ∩ 用户停用偏好；未知工具拒绝；空=不额外限制；API Key scope
// ---------------------------------------------------------------------------

#[tokio::test]
async fn profile_tools_whitelist_intersects_user_preferences_and_blocks_unknown_calls() {
    let server = StubServer::start(|attempt, _request| match attempt {
        1 => chunked_sse(&tool_calls_frames(&[
            ("call_alpha_1", "alpha", "{}"),
            ("call_beta_1", "beta", "{}"),
            ("call_gamma_1", "gamma", "{}"),
            ("call_ghost_1", "ghost", "{}"),
        ])),
        2 => chunked_sse(&text_frames(&["whitelist done"])),
        3 => chunked_sse(&tool_calls_frames(&[
            ("call_beta_2", "beta", "{}"),
            ("call_gamma_2", "gamma", "{}"),
        ])),
        4 => chunked_sse(&text_frames(&["default tools done"])),
        5 => chunked_sse(&text_frames(&["only unknown tools"])),
        _ => chunked_sse(&text_frames(&["scope ok"])),
    })
    .await;
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        server.base_url(),
        STUB_MODEL,
        STUB_API_KEY,
    ))
    .expect("real OpenAI-compatible provider must construct from the stub config");
    let (registry, alpha, beta, gamma) = counting_registry();
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary store"));
    store.migrate().expect("migrate temporary store");
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(15),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(
        AgentService::new(Arc::new(provider))
            .with_model(STUB_MODEL)
            .with_tools(Arc::new(registry))
            .with_redacted_secret(STUB_API_KEY),
    );
    let app = app_for(&state);
    let (token, _owner_id, _tenant) = bootstrap_owner(&app).await;

    // User-level plugin preference: beta is disabled for the owner.
    let (status, body) = send(
        &app,
        with_token(
            json_request("PUT", "/v1/plugins/tools/beta", &json!({"enabled": false})),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // ---- Non-empty whitelist: alpha (allowed), beta (whitelisted but user-disabled), ghost
    // (whitelisted but unregistered), gamma (registered but not whitelisted). ----
    let whitelist_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Whitelist Agent",
            "instructions": "TOOLS-PROFILE-INSTR",
            "tools": ["alpha", "beta", "ghost"]
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &whitelist_agent, "call tools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    let messages = body["data"]["turn"]["messages"]
        .as_array()
        .expect("turn messages");
    assert_eq!(
        tool_message_for(messages, "call_alpha_1")["content"],
        "ran alpha"
    );
    for call_id in ["call_beta_1", "call_gamma_1", "call_ghost_1"] {
        let content = tool_message_for(messages, call_id)["content"]
            .as_str()
            .expect("tool content");
        assert!(
            content.contains("unknown tool"),
            "{call_id} must be rejected as unknown: {content}"
        );
    }
    assert_eq!(alpha.load(Ordering::SeqCst), 1);
    assert_eq!(
        beta.load(Ordering::SeqCst),
        0,
        "user-disabled beta must not run"
    );
    assert_eq!(
        gamma.load(Ordering::SeqCst),
        0,
        "non-whitelisted gamma must not run"
    );
    let first_request = server.requests()[0].json();
    assert_eq!(
        provider_tool_names(&first_request),
        vec!["alpha"],
        "provider schema must be the whitelist ∩ user-enabled registry"
    );
    let final_assistant = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "assistant" && message["content"] != "")
        .expect("final assistant");
    assert_eq!(final_assistant["content"], "whitelist done");

    // ---- Empty tools: no profile-level narrowing, so all user-enabled tools remain; the user
    // preference still excludes beta. ----
    let default_tools_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Default Tools Agent",
            "instructions": "TOOLS-PROFILE-INSTR",
            "tools": []
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &default_tools_agent, "call defaults").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    let messages = body["data"]["turn"]["messages"]
        .as_array()
        .expect("turn messages");
    let beta_error = tool_message_for(messages, "call_beta_2")["content"]
        .as_str()
        .expect("beta tool content");
    assert!(beta_error.contains("unknown tool"), "{beta_error}");
    assert_eq!(
        tool_message_for(messages, "call_gamma_2")["content"],
        "ran gamma"
    );
    assert_eq!(alpha.load(Ordering::SeqCst), 1);
    assert_eq!(beta.load(Ordering::SeqCst), 0);
    assert_eq!(gamma.load(Ordering::SeqCst), 1);
    let second_request = server.requests()[2].json();
    assert_eq!(
        provider_tool_names(&second_request),
        vec!["alpha", "gamma"],
        "empty tools must keep every user-enabled registered tool"
    );

    // ---- A whitelist containing only unknown names exposes no tools at all. ----
    let unknown_only_agent = create_agent(
        &app,
        &token,
        &json!({
            "name": "Unknown Tools Agent",
            "instructions": "TOOLS-PROFILE-INSTR",
            "tools": ["ghost"]
        }),
    )
    .await;
    let (status, body) = run_agent(&app, &token, &unknown_only_agent, "no tools").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    let third_request = server.requests()[4].json();
    assert!(
        provider_tool_names(&third_request).is_empty(),
        "unknown-only whitelist must not expose any tool"
    );
    assert_eq!(alpha.load(Ordering::SeqCst), 1);
    assert_eq!(beta.load(Ordering::SeqCst), 0);
    assert_eq!(gamma.load(Ordering::SeqCst), 1);

    // ---- API Key scope still applies on top of the profile whitelist: a key without
    // tools:execute is rejected before the provider, a key with it may run the same profile. ----
    let no_tools_key = create_api_key(
        &app,
        &token,
        "profile read-write only",
        &["chat:read", "chat:write"],
    )
    .await;
    let requests_before = server.requests().len();
    let (status, body) = run_agent(&app, &no_tools_key, &whitelist_agent, "scope denied").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
    assert_eq!(
        server.requests().len(),
        requests_before,
        "a key without tools:execute must not reach the provider"
    );
    assert_eq!(alpha.load(Ordering::SeqCst), 1);

    let tools_key = create_api_key(
        &app,
        &token,
        "profile with tools",
        &["chat:read", "chat:write", "tools:execute"],
    )
    .await;
    let (status, body) = run_agent(&app, &tools_key, &whitelist_agent, "scope allowed").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    assert_eq!(
        server.requests().len(),
        requests_before + 1,
        "the tools:execute key reaches the provider"
    );
    let scoped_request = server.requests()[requests_before].json();
    assert_eq!(provider_tool_names(&scoped_request), vec!["alpha"]);
    assert_eq!(alpha.load(Ordering::SeqCst), 1);
    assert_eq!(beta.load(Ordering::SeqCst), 0);
    assert_eq!(gamma.load(Ordering::SeqCst), 1);
}
