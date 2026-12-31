//! 跨层集成：真实 OpenAI-compatible HTTP 流式 Provider stub → 网关真实回合 → 新核心工具
//! （只读 `git_status` 与需要审批的 `shell_exec`）→ 真实工作区写文件 → 工具结果回灌模型。
//!
//! 链路走完整的 axum 路由、Bearer 认证、临时 SQLite、真实 `AgentService` 工具装配与
//! `AgentRuntime` 审批门；模型请求由测试进程内的回环 HTTP stub 提供，不访问外网。

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::{self, Workspace};
use chiron_engine::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use chiron_gateway::config::Config;
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::{SessionScope, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const API_KEY: &str = "sk-gateway-agent-tools-secret-0123456789";
const MODEL: &str = "stub-gpt-agent-tools";
const GIT_CALL_ID: &str = "call_gateway_git";
const SHELL_CALL_ID: &str = "call_gateway_shell";
const DONE_FRAME: &str = "data: [DONE]\n\n";
const FINAL_TEXT: &str = "Gateway tools approved and executed.";

// ---------------------------------------------------------------------------
// 手写 OpenAI Chat Completions SSE stub（与 real_provider.rs 同样的真实传输形态）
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

/// 单个工具调用的流：先给出 id/name，再以参数分片流式发送 JSON，最后 finish_reason 与 usage。
fn tool_call_frames(call_id: &str, name: &str, argument_fragments: &[&str]) -> Vec<String> {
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
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": ""},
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
    frames.push(usage_chunk(3, 2));
    frames.push(DONE_FRAME.to_owned());
    frames
}

fn text_frames(deltas: &[&str]) -> Vec<String> {
    let mut frames: Vec<String> = deltas.iter().map(|delta| text_chunk(delta)).collect();
    frames.push(finish_chunk("stop"));
    frames.push(usage_chunk(5, 4));
    frames.push(DONE_FRAME.to_owned());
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

async fn create_session(app: &Router, token: &str) -> String {
    let (status, body) = send(
        app,
        with_token(
            post_json("/v1/sessions", &json!({"title": "agent tools e2e"})),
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

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) {
    let (status, body) = send(
        app,
        with_token(
            post_json(
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({"content": content}),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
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

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn git(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn init_repo(root: &Path) -> bool {
    git(root, &["init", "-q"])
        && git(root, &["config", "user.name", "Chiron Test"])
        && git(
            root,
            &["config", "user.email", "chiron-test@example.invalid"],
        )
        && git(root, &["config", "commit.gpgsign", "false"])
        && git(root, &["config", "core.autocrlf", "false"])
        && std::fs::write(root.join("tracked.txt"), "tracked\n").is_ok()
        && git(root, &["add", "tracked.txt"])
        && git(root, &["commit", "-m", "initial"])
}

fn shell_write_command() -> String {
    if cfg!(windows) {
        "echo approved> gateway.txt".to_owned()
    } else {
        "echo approved > gateway.txt".to_owned()
    }
}

struct Harness {
    store: Arc<SqliteStore>,
    state: AppState,
    app: Router,
    token: String,
    owner_id: String,
    owner_tenant: i64,
    session_id: String,
    workspace_root: std::path::PathBuf,
    git_ok: bool,
    server: StubServer,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn start() -> Self {
        let shell_command = shell_write_command();
        let shell_arguments = serde_json::to_string(&json!({"command": shell_command}))
            .expect("shell arguments serialize");
        let server = StubServer::start(move |attempt, _request| match attempt {
            1 => chunked_sse(&tool_call_frames(GIT_CALL_ID, "git_status", &["{", "}"])),
            2 => chunked_sse(&tool_call_frames(
                SHELL_CALL_ID,
                "shell_exec",
                &[shell_arguments.as_str()],
            )),
            _ => chunked_sse(&text_frames(&[
                "Gateway tools ",
                "approved ",
                "and executed.",
            ])),
        })
        .await;
        let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
            server.base_url(),
            MODEL,
            API_KEY,
        ))
        .expect("real OpenAI-compatible provider must construct from the stub config");

        let dir = tempfile::tempdir().expect("tempdir");
        let workspace_root = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace_root).expect("create workspace root");
        let git_ok = git_available() && init_repo(&workspace_root);
        let workspace =
            Arc::new(Workspace::open_existing(&workspace_root).expect("open temp workspace"));
        // 与 CLI/desktop 相同：AgentService 注入既有的五个工作区工具，AppState 注入工作区；
        // 回合执行时网关再把新的核心工具包合并进来（不修改 router）。
        let agent = AgentService::new(Arc::new(provider))
            .with_model(MODEL)
            .with_tools(workspace::tool_registry(Arc::clone(&workspace)))
            .with_redacted_secret(API_KEY);
        let store = Arc::new(
            SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary sqlite store"),
        );
        store.migrate().expect("migrate temporary sqlite store");
        let state = AppState::with_sqlite_store(
            Config {
                turn_timeout: Duration::from_secs(15),
                ..Config::default()
            },
            Arc::clone(&store),
        )
        .with_workspace(Arc::clone(&workspace))
        .with_agent(agent);
        let addr: SocketAddr = LOOPBACK_PEER.parse().expect("loopback peer");
        let app = router(state.clone()).layer(MockConnectInfo(addr));
        let (token, owner) = bootstrap_owner(&app).await;
        let owner_id = owner["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
        let session_id = create_session(&app, &token).await;
        append_user_message(
            &app,
            &token,
            &session_id,
            "Check git status, then run the approved shell command.",
        )
        .await;
        Self {
            store,
            state,
            app,
            token,
            owner_id,
            owner_tenant,
            session_id,
            workspace_root,
            git_ok,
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
}

#[tokio::test]
async fn real_provider_stub_drives_git_status_and_approved_shell_exec_with_result_replay() {
    let h = Harness::start().await;
    let _ = &h.state;
    let gateway_file = h.workspace_root.join("gateway.txt");
    let mut turn_task = spawn_turn(&h.app, &h.token, &h.session_id);

    // 等待审批出现：此前只读 git_status 已执行，shell_exec 尚未获准。
    let deadline = Instant::now() + Duration::from_secs(10);
    let events = loop {
        let events = h.stored_events();
        if events.iter().any(|event| event.kind == "approval") {
            break events;
        }
        assert!(
            Instant::now() < deadline,
            "turn never reached the shell_exec approval: {:?}",
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "usage",
            "tool_call",
            "tool_result",
            "usage",
            "tool_call",
            "approval",
        ],
        "git_status must complete before the approval request; no shell result may exist yet"
    );
    let git_result = events
        .iter()
        .find(|event| event.kind == "tool_result")
        .expect("git_status tool result");
    let git_payload: Value =
        serde_json::from_str(&git_result.payload).expect("stored event payload is JSON");
    assert_eq!(git_payload["data"]["id"], GIT_CALL_ID);
    assert!(git_payload["data"].get("error").is_none(), "{git_payload}");
    let git_content = git_payload["data"]["content"]
        .as_str()
        .expect("git result content");
    if h.git_ok {
        let status: Value = serde_json::from_str(git_content).expect("git_status JSON");
        assert_eq!(status["clean"], true, "temporary repo is clean: {status}");
    }
    let approval = events
        .iter()
        .find(|event| event.kind == "approval")
        .expect("approval event");
    let approval_payload: Value =
        serde_json::from_str(&approval.payload).expect("approval payload JSON");
    assert_eq!(approval_payload["data"]["id"], SHELL_CALL_ID);
    assert_eq!(approval_payload["data"]["name"], "shell_exec");

    // 审批前：文件未创建、第三次模型请求未发生、回合仍在运行。
    assert!(
        !gateway_file.exists(),
        "shell_exec must not run before the approval decision"
    );
    assert_eq!(
        h.server.requests().len(),
        2,
        "the model call after git_status must wait for the shell approval"
    );
    assert!(
        !turn_task.is_finished(),
        "the HTTP turn must remain pending while approval is awaited"
    );

    // 审批前已经发生的两次真实上游请求都收到了核心工具 schema，且没有重复工具名。
    let first_body = h.server.requests()[0].json();
    let tool_names: Vec<&str> = first_body["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["function"]["name"].as_str().expect("tool name"))
        .collect();
    for expected in [
        "list_files",
        "read_file",
        "search_files",
        "write_file",
        "edit_file",
        "shell_exec",
        "web_fetch",
        "git_status",
        "git_diff",
        "git_log",
        "git_commit",
        "git_branch",
        "git_restore",
        "run_in_background",
        "job_output",
        "job_kill",
        "job_list",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool {expected} in provider schema: {tool_names:?}"
        );
    }
    let mut unique = tool_names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), tool_names.len(), "duplicate tool definitions");
    for request in h.server.requests() {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/chat/completions");
        assert_eq!(
            request.header("Authorization"),
            Some(format!("Bearer {API_KEY}").as_str()),
            "the real provider must authenticate upstream"
        );
    }

    // 走真实审批路由批准 shell_exec。
    let (status, body) = send(
        &h.app,
        with_token(
            post_json(
                &format!("/v1/sessions/{}/approvals/{SHELL_CALL_ID}", h.session_id),
                &json!({"decision": "approve", "reason": "inspect workspace"}),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["accepted"], true, "{body}");

    let (status, body) = tokio::time::timeout(Duration::from_secs(15), &mut turn_task)
        .await
        .expect("turn must finish after approval")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert!(body["data"]["error"].is_null(), "{body}");

    // 真实 shell 已在临时工作区写好文件；结果经真实 Provider 的第三次请求回灌给模型。
    assert_eq!(
        std::fs::read_to_string(&gateway_file)
            .expect("approved shell_exec must create the file")
            .trim(),
        "approved"
    );
    let messages = body["data"]["messages"].as_array().expect("turn messages");
    let tool_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2, "{messages:?}");
    assert_eq!(tool_messages[0]["tool_call_id"], GIT_CALL_ID);
    assert_eq!(tool_messages[0]["is_error"], false);
    assert_eq!(tool_messages[1]["tool_call_id"], SHELL_CALL_ID);
    assert_eq!(tool_messages[1]["is_error"], false);
    let shell_result: Value = serde_json::from_str(
        tool_messages[1]["content"]
            .as_str()
            .expect("shell result content"),
    )
    .expect("shell result is JSON");
    assert_eq!(shell_result["exit_code"], 0, "{shell_result}");
    assert_eq!(shell_result["success"], true, "{shell_result}");
    let final_assistant = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "assistant" && message["content"] != "")
        .expect("final assistant message");
    assert_eq!(final_assistant["content"], FINAL_TEXT, "{final_assistant}");

    let requests = h.server.requests();
    assert_eq!(requests.len(), 3, "git call, shell call, final text");
    let second = requests[1].json();
    let second_messages = second["messages"].as_array().expect("messages");
    assert!(
        second_messages
            .iter()
            .any(|message| { message["role"] == "tool" && message["tool_call_id"] == GIT_CALL_ID }),
        "git_status result must be replayed to the model: {second_messages:?}"
    );
    let third = requests[2].json();
    let third_messages = third["messages"].as_array().expect("messages");
    for call_id in [GIT_CALL_ID, SHELL_CALL_ID] {
        assert!(
            third_messages
                .iter()
                .any(|message| message["role"] == "tool" && message["tool_call_id"] == call_id),
            "tool result {call_id} must reach the model: {third_messages:?}"
        );
    }
    let shell_replayed = third_messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == SHELL_CALL_ID)
        .expect("shell tool message");
    assert!(
        shell_replayed["content"]
            .as_str()
            .is_some_and(|content| content.contains("\"exit_code\":0")),
        "shell result must be the real command result: {shell_replayed}"
    );
    assert!(h.stored_events().iter().any(|event| event.kind == "done"));
}
