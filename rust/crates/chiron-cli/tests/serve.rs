//! 真实 HTTP 集成测试：绑定 `127.0.0.1:0`（端口由系统分配），不启动 GUI、不访问外网。
//!
//! 覆盖：`/healthz`、经 `ConnectInfo` 的本地 owner 引导、创建会话/消息、无 Agent 时 turns 503、
//! 启动时注入 Provider（对本地 mock 返回 500 时得到 200 + failed 回合而非 503）、
//! 跨重启持久化、注入 shutdown 通道后的优雅退出，以及 `check_health` 的失败分支。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_cli::{AgentMode, CliError, ServerOptions, agent_mode_from_lookup, bind, check_health};
use chiron_gateway::config::{DEFAULT_HEALTH_PATH, ERROR_CODE_AGENT_UNAVAILABLE};
use chiron_store::{NewProvider, SqliteStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(10);
const INDEX_MARKER: &str = "chiron-web-index-fixture";
const SECRET_MARKER: &str = "TOP-SECRET-OUTSIDE-WEB-ROOT";

fn disabled_agent() -> AgentMode {
    AgentMode::Disabled("test fixture: agent intentionally disabled".to_owned())
}

fn server_options(dir: &TempDir, agent: AgentMode) -> ServerOptions {
    ServerOptions {
        data_dir: dir.path().to_path_buf(),
        config: None,
        workspace: None,
        web_dir: None,
        bind: "127.0.0.1:0".parse().expect("valid loopback address"),
        allow_non_loopback: false,
        agent,
    }
}

fn web_server_options(data_dir: &TempDir, web_dir: &Path) -> ServerOptions {
    let mut options = server_options(data_dir, disabled_agent());
    options.web_dir = Some(web_dir.to_path_buf());
    options
}

/// Minimal `chiron-web`-shaped dist: index, JS, WASM, and a font under `assets/fonts`.
fn write_web_fixture(web_dir: &Path) {
    std::fs::create_dir_all(web_dir.join("assets/fonts")).expect("create web assets directory");
    std::fs::write(
        web_dir.join("index.html"),
        format!("<!doctype html><html><body>{INDEX_MARKER}</body></html>"),
    )
    .expect("write index.html");
    std::fs::write(
        web_dir.join("chiron_web.js"),
        "export default function init() {}",
    )
    .expect("write chiron_web.js");
    std::fs::write(web_dir.join("chiron_web_bg.wasm"), b"\0asm\x01\0\0\0")
        .expect("write chiron_web_bg.wasm");
    std::fs::write(
        web_dir.join("assets/fonts/IBMPlexSans-Regular.ttf"),
        b"fake-font",
    )
    .expect("write font");
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// Send one raw HTTP/1.1 GET so the request target reaches the server verbatim (no client-side
/// URL dot-segment normalization), which is required to test path traversal.
async fn raw_http_get(addr: SocketAddr, target: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect raw HTTP client");
    let request = format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw HTTP request");
    let mut response = Vec::new();
    tokio::time::timeout(WAIT, stream.read_to_end(&mut response))
        .await
        .expect("raw HTTP response timeout")
        .expect("read raw HTTP response");
    String::from_utf8_lossy(&response).into_owned()
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("HTTP client")
}

/// 已启动的测试服务器与用于优雅关闭的句柄。
struct RunningServer {
    addr: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), CliError>>,
}

async fn start(gateway: chiron_cli::Gateway) -> RunningServer {
    let addr = gateway.local_addr();
    let (shutdown, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        gateway
            .serve(async move {
                let _ = rx.await;
            })
            .await
    });
    RunningServer {
        addr,
        shutdown,
        task,
    }
}

async fn stop(server: RunningServer) {
    let RunningServer {
        addr,
        shutdown,
        task,
    } = server;
    let _ = shutdown.send(());
    let result = tokio::time::timeout(WAIT, task)
        .await
        .unwrap_or_else(|_| panic!("server at {addr} did not stop within {WAIT:?}"));
    result
        .expect("server task must not panic")
        .expect("server must stop cleanly");
}

async fn read_json(response: reqwest::Response) -> Value {
    let status = response.status();
    let bytes = response.bytes().await.expect("read response body");
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "invalid JSON in HTTP {status} response: {error}: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

/// 通过真实回环 TCP 连接做本地 owner 免口令引导；成功依赖网关的 `ConnectInfo`。
async fn bootstrap_token(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/v1/auth/session"))
        .send()
        .await
        .expect("bootstrap request");
    assert_eq!(
        response.status(),
        200,
        "local loopback bootstrap must succeed through ConnectInfo"
    );
    let body = read_json(response).await;
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["data"]["user"]["role"], json!("owner"));
    assert_eq!(body["data"]["user"]["email"], json!("owner@chiron.local"));
    body["data"]["token"]
        .as_str()
        .expect("bootstrap token string")
        .to_owned()
}

/// 极简本地 HTTP 服务：接受一个连接、读取请求后写死响应；仅用于模拟 Provider/健康检查对端。
fn spawn_raw_http(status: &'static str, body: &'static str) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind raw HTTP listener");
    let addr = listener.local_addr().expect("raw HTTP listener address");
    std::thread::spawn(move || {
        use std::io::{Read, Write};

        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

// ---------------------------------------------------------------------------
// 本地 OpenAI-compatible SSE stub（只绑定回环地址，供 CLI workspace 工具 E2E）
// ---------------------------------------------------------------------------

const STUB_API_KEY: &str = "sk-cli-workspace-e2e-secret";
const STUB_MODEL: &str = "cli-test-model";
const STUB_TOOL_CALL_ID: &str = "call_cli_ws_1";

fn sse_frame(payload: Value) -> String {
    format!(
        "data: {}\n\n",
        serde_json::to_string(&payload).expect("serialize SSE frame")
    )
}

fn stub_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    sse_frame(json!({
        "id": "chatcmpl-cli-stub",
        "object": "chat.completion.chunk",
        "model": STUB_MODEL,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }],
    }))
}

fn stub_usage() -> String {
    sse_frame(json!({
        "id": "chatcmpl-cli-stub",
        "object": "chat.completion.chunk",
        "model": STUB_MODEL,
        "choices": [],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3, "total_tokens": 10},
    }))
}

/// 第一次上游响应：一个完整参数的工具调用 + 结束 + usage + `[DONE]`。
fn tool_call_sse(name: &str, arguments: &str) -> String {
    let mut body = stub_chunk(
        json!({
            "role": "assistant",
            "tool_calls": [{
                "index": 0,
                "id": STUB_TOOL_CALL_ID,
                "type": "function",
                "function": {"name": name, "arguments": ""},
            }],
        }),
        None,
    );
    body.push_str(&stub_chunk(
        json!({
            "tool_calls": [{
                "index": 0,
                "function": {"arguments": arguments},
            }],
        }),
        None,
    ));
    body.push_str(&stub_chunk(json!({}), Some("tool_calls")));
    body.push_str(&stub_usage());
    body.push_str("data: [DONE]\n\n");
    body
}

/// 最终回复：文本增量 + 结束 + usage + `[DONE]`。
fn text_sse(text: &str) -> String {
    let mut body = stub_chunk(json!({"role": "assistant", "content": text}), None);
    body.push_str(&stub_chunk(json!({}), Some("stop")));
    body.push_str(&stub_usage());
    body.push_str("data: [DONE]\n\n");
    body
}

fn read_http_request_body(stream: &mut std::net::TcpStream) -> Option<String> {
    use std::io::Read;

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).ok()?;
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
    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());
    Some(String::from_utf8_lossy(&buffer[header_end..end]).into_owned())
}

struct OpenAiStub {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OpenAiStub {
    /// 按顺序为每次 Chat Completions 请求返回一个完整 SSE 响应，并记录请求 JSON。
    fn spawn(responses: Vec<String>) -> Self {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind OpenAI stub");
        listener
            .set_nonblocking(true)
            .expect("stub listener must be nonblocking");
        let addr = listener.local_addr().expect("stub listener address");
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut responses = responses.into_iter();
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let Some(body) = read_http_request_body(&mut stream) else {
                            continue;
                        };
                        let request: Value = match serde_json::from_str(&body) {
                            Ok(request) => request,
                            Err(error) => panic!("stub request must be JSON: {error}: {body}"),
                        };
                        thread_requests
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(request);
                        let Some(response) = responses.next() else {
                            break;
                        };
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
                            response.len()
                        );
                        if stream.write_all(reply.as_bytes()).is_err() || stream.flush().is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}/v1"),
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for OpenAiStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn agent_for_stub(stub: &OpenAiStub) -> AgentMode {
    let env: HashMap<&str, String> = HashMap::from([
        ("CHIRON_OPENAI_API_KEY", STUB_API_KEY.to_owned()),
        ("CHIRON_OPENAI_MODEL", STUB_MODEL.to_owned()),
        ("CHIRON_OPENAI_BASE_URL", stub.base_url.clone()),
    ]);
    let agent = agent_mode_from_lookup(|key| env.get(key).cloned());
    assert!(
        agent.is_enabled(),
        "stub env must enable the agent: {}",
        agent.disabled_reason().unwrap_or_default()
    );
    agent
}

/// 引导本地 owner、创建会话并追加一条 user 消息，返回 `(token, session_id)`。
async fn authenticated_session(
    client: &reqwest::Client,
    base: &str,
    title: &str,
    prompt: &str,
) -> (String, String) {
    let token = bootstrap_token(client, base).await;
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": title}))
        .send()
        .await
        .expect("create session request");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    let message = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .json(&json!({"content": prompt}))
        .send()
        .await
        .expect("create message request");
    assert_eq!(message.status(), 201);
    (token, session_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_persists_auth_sessions_and_messages_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let client = http_client();

    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway");
    let database_path = gateway.database_path().to_path_buf();
    assert!(database_path.ends_with("chiron.db"));
    assert!(!gateway.agent_enabled());
    assert_ne!(gateway.local_addr().port(), 0);

    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);

    // 1. /healthz：网关原始响应与 CLI 的 check_health 都通过
    let health = client
        .get(format!("{base}{DEFAULT_HEALTH_PATH}"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    assert_eq!(read_json(health).await, json!({"status": "ok"}));
    let report = check_health(&base).await.expect("CLI health check passes");
    assert_eq!(report.endpoint, format!("{base}/healthz"));
    assert_eq!(report.status, 200);

    // 2. 本地 owner 引导（真实来源地址必须是回环）
    let token = bootstrap_token(&client, &base).await;
    assert!(token.starts_with("chiron_"));

    // 3. 创建会话
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": "cli integration"}))
        .send()
        .await
        .expect("create session request");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    assert_eq!(created["data"]["title"], json!("cli integration"));

    // 4. 追加消息
    let message = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .json(&json!({"content": "hello from chiron-cli"}))
        .send()
        .await
        .expect("create message request");
    assert_eq!(message.status(), 201);
    let message = read_json(message).await;
    assert_eq!(message["data"]["role"], json!("user"));
    assert_eq!(message["data"]["content"], json!("hello from chiron-cli"));
    assert_eq!(message["data"]["seq"], json!(1));

    // 5. 读回消息（按 seq 升序）
    let listed = client
        .get(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list messages request");
    assert_eq!(listed.status(), 200);
    let listed = read_json(listed).await;
    assert_eq!(listed["data"]["total"], json!(1));
    assert_eq!(
        listed["data"]["items"][0]["content"],
        json!("hello from chiron-cli")
    );

    // 6. 没有注入 Agent：turns 返回 503 service_unavailable，但服务继续可用
    let turn = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(turn.status(), 503);
    let turn = read_json(turn).await;
    assert_eq!(turn["code"], json!(ERROR_CODE_AGENT_UNAVAILABLE));

    stop(server).await;

    // 7. 跨重启：同一 SQLite 重新装配，旧 token、会话与消息仍然有效
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("rebind gateway");
    assert_eq!(gateway.database_path(), database_path.as_path());
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);

    let sessions = client
        .get(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list sessions after restart");
    assert_eq!(sessions.status(), 200);
    let sessions = read_json(sessions).await;
    assert_eq!(sessions["data"]["total"], json!(1));
    assert_eq!(sessions["data"]["items"][0]["id"], json!(session_id));

    let messages = client
        .get(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list messages after restart");
    assert_eq!(messages.status(), 200);
    let messages = read_json(messages).await;
    assert_eq!(messages["data"]["total"], json!(1));
    assert_eq!(
        messages["data"]["items"][0]["content"],
        json!("hello from chiron-cli")
    );

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabled_agent_is_injected_and_provider_failure_is_a_failed_turn_not_503() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock_provider = spawn_raw_http("500 Internal Server Error", "{}");
    let env: HashMap<&str, String> = HashMap::from([
        ("CHIRON_OPENAI_API_KEY", "sk-cli-test-secret".to_owned()),
        ("CHIRON_OPENAI_MODEL", "cli-test-model".to_owned()),
        (
            "CHIRON_OPENAI_BASE_URL",
            format!("http://{mock_provider}/v1"),
        ),
    ]);
    let agent = agent_mode_from_lookup(|key| env.get(key).cloned());
    assert!(
        agent.is_enabled(),
        "fixture env must enable the agent: {}",
        agent.disabled_reason().unwrap_or_default()
    );

    let gateway = bind(&server_options(&dir, agent))
        .await
        .expect("bind gateway with agent");
    assert!(gateway.agent_enabled());
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();

    let token = bootstrap_token(&client, &base).await;
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": "agent turn"}))
        .send()
        .await
        .expect("create session request");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    let message = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .json(&json!({"content": "ping"}))
        .send()
        .await
        .expect("create message request");
    assert_eq!(message.status(), 201);

    // Provider 指向本地 mock 并收到 500：网关把 Provider 失败收尾为 200 + failed 回合，
    // 而不是未注入 Agent 时的 503。整个测试只访问 127.0.0.1。
    let turn = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(
        turn.status(),
        200,
        "provider failure must be a failed turn, not 503"
    );
    let turn = read_json(turn).await;
    assert_eq!(turn["success"], json!(true));
    assert_eq!(turn["data"]["status"], json!("failed"));

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_workspace_tools_run_tool_call_approval_write_and_final_reply() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace_dir = dir.path().join("explicit-workspace");
    std::fs::create_dir(&workspace_dir).expect("create explicit workspace");
    let stub = OpenAiStub::spawn(vec![
        tool_call_sse(
            "write_file",
            r#"{"path":"notes/from-cli.txt","content":"written by cli workspace tool"}"#,
        ),
        text_sse("CLI workspace tool finished."),
    ]);
    let mut options = server_options(&dir, agent_for_stub(&stub));
    options.workspace = Some(workspace_dir.clone());

    let gateway = bind(&options)
        .await
        .expect("bind gateway with workspace tools");
    let canonical_workspace =
        std::fs::canonicalize(&workspace_dir).expect("canonicalize explicit workspace");
    assert_eq!(gateway.workspace_dir(), Some(canonical_workspace.as_path()));
    assert!(
        gateway.workspace_tools_enabled(),
        "workspace tools must be injected when the agent is enabled"
    );
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();
    let (token, session_id) = authenticated_session(
        &client,
        &base,
        "cli workspace tool turn",
        "write a note into the workspace",
    )
    .await;

    // 回合在审批前保持阻塞；后台等待响应，随后反复尝试审批路由直到票据就绪。
    let turn_client = client.clone();
    let turn_base = base.clone();
    let turn_token = token.clone();
    let turn_session = session_id.clone();
    let turn_task = tokio::spawn(async move {
        let response = turn_client
            .post(format!("{turn_base}/v1/sessions/{turn_session}/turns"))
            .bearer_auth(&turn_token)
            .json(&json!({}))
            .send()
            .await
            .expect("turn request");
        let status = response.status();
        (status, read_json(response).await)
    });

    let approval_url = format!("{base}/v1/sessions/{session_id}/approvals/{STUB_TOOL_CALL_ID}");
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut approved = false;
    while tokio::time::Instant::now() < deadline {
        let response = client
            .post(&approval_url)
            .bearer_auth(&token)
            .json(&json!({"decision": "approve", "reason": "cli workspace e2e"}))
            .send()
            .await
            .expect("approval request");
        if response.status() == 200 {
            let body = read_json(response).await;
            assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));
            approved = true;
            break;
        }
        assert_eq!(
            response.status(),
            404,
            "an approval may only be missing until the turn asks for it"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        approved,
        "the write_file approval ticket never became pending"
    );

    let (status, body) = tokio::time::timeout(WAIT, turn_task)
        .await
        .expect("turn must finish after approval")
        .expect("turn task must not panic");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["success"], json!(true), "{body}");
    let data = &body["data"];
    assert_eq!(data["status"], json!("completed"), "{body}");
    let messages = data["messages"].as_array().expect("turn messages");
    assert!(
        messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("\"path\":\"notes/from-cli.txt\""))
        }),
        "the approved write_file result must be returned to the model: {body}"
    );
    assert!(
        messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "CLI workspace tool finished."
        }),
        "the final assistant reply must be persisted and returned: {body}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_dir.join("notes/from-cli.txt"))
            .expect("approved write_file must create the file inside the workspace"),
        "written by cli workspace tool"
    );

    let requests = stub.requests();
    assert_eq!(
        requests.len(),
        2,
        "a tool call turn must make exactly two upstream model requests"
    );
    for request in &requests {
        let tools = request["tools"]
            .as_array()
            .expect("the CLI must send the engine workspace tool definitions");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "edit_file",
                "execute_python",
                "git_branch",
                "git_commit",
                "git_diff",
                "git_log",
                "git_restore",
                "git_status",
                "job_kill",
                "job_list",
                "job_output",
                "list_files",
                "read_file",
                "run_in_background",
                "search_files",
                "shell_exec",
                "todo_write",
                "web_fetch",
                "write_file"
            ]
        );
        assert!(
            !request.to_string().contains(STUB_API_KEY),
            "the API key must not be serialized into the provider request body"
        );
    }
    assert_eq!(
        requests[0]["messages"],
        json!([{"role": "user", "content": "write a note into the workspace"}])
    );
    let second_messages = requests[1]["messages"]
        .as_array()
        .expect("second request messages");
    assert!(
        second_messages.iter().any(|message| {
            message["role"] == "assistant"
                && message["content"] == ""
                && message["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
        }),
        "second request must replay the assistant tool call: {}",
        requests[1]
    );
    assert!(
        second_messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("\"path\":\"notes/from-cli.txt\""))
        }),
        "second request must carry the executed tool result: {}",
        requests[1]
    );

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabled_agent_without_workspace_has_no_tools_and_creates_no_default_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = OpenAiStub::spawn(vec![text_sse("plain CLI reply")]);
    let options = server_options(&dir, agent_for_stub(&stub));

    let gateway = bind(&options)
        .await
        .expect("bind gateway without workspace");
    assert!(gateway.agent_enabled(), "the provider is enabled");
    assert!(
        !gateway.workspace_tools_enabled(),
        "without --workspace the agent must have no workspace tools"
    );
    assert_eq!(gateway.workspace_dir(), None);
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();
    let (token, session_id) =
        authenticated_session(&client, &base, "cli text only turn", "hello without tools").await;

    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(response.status(), 200);
    let body = read_json(response).await;
    assert_eq!(body["data"]["status"], json!("completed"), "{body}");
    let messages = body["data"]["messages"].as_array().expect("turn messages");
    assert!(
        messages.iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "plain CLI reply"
        }),
        "{body}"
    );
    assert!(
        !options.data_dir.join("workspace").exists(),
        "the CLI must not silently use the desktop default workspace"
    );
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].get("tools").is_none(),
        "without --workspace the provider request must not carry tools: {}",
        requests[0]
    );

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_is_validated_and_tools_stay_ready_for_a_database_provider() {
    let dir = tempfile::tempdir().expect("tempdir");
    let workspace_dir = dir.path().join("explicit-workspace");
    std::fs::create_dir(&workspace_dir).expect("create explicit workspace");
    let mut options = server_options(&dir, disabled_agent());
    options.workspace = Some(workspace_dir.clone());
    std::fs::write(workspace_dir.join("hello.txt"), "hello workspace\n")
        .expect("write workspace fixture");

    let gateway = bind(&options)
        .await
        .expect("a valid workspace is accepted even when the agent is disabled");
    let canonical_workspace =
        std::fs::canonicalize(&workspace_dir).expect("canonicalize explicit workspace");
    assert_eq!(gateway.workspace_dir(), Some(canonical_workspace.as_path()));
    assert!(!gateway.agent_enabled());
    assert!(
        gateway.workspace_tools_enabled(),
        "tools must be ready for a database default provider even when the env fallback is absent"
    );

    // 工作区 API 不依赖 Agent：真实 HTTP + CLI 注入后可以列出并预览配置的根目录。
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();
    let token = bootstrap_token(&client, &base).await;
    let tree = client
        .get(format!("{base}/v1/workspace/tree"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("workspace tree request");
    assert_eq!(tree.status(), 200);
    let body = read_json(tree).await;
    assert_eq!(body["data"]["path"], ".");
    assert_eq!(body["data"]["entries"][0]["name"], "hello.txt");
    assert_eq!(body["data"]["entries"][0]["path"], "hello.txt");

    let file = client
        .get(format!("{base}/v1/workspace/file?path=hello.txt"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("workspace file request");
    assert_eq!(file.status(), 200);
    let body = read_json(file).await;
    assert_eq!(body["data"]["content"], "hello workspace\n");
    assert!(
        !body
            .to_string()
            .contains(&canonical_workspace.to_string_lossy().into_owned()),
        "the workspace API must not expose the host absolute root"
    );

    let unauthenticated = client
        .get(format!("{base}/v1/workspace/tree"))
        .send()
        .await
        .expect("unauthenticated workspace request");
    assert_eq!(unauthenticated.status(), 401);

    stop(server).await;
}

#[tokio::test]
async fn bind_rejects_invalid_workspace_before_binding_or_creating_the_data_dir() {
    let parent = tempfile::tempdir().expect("tempdir");
    let file = parent.path().join("workspace-file");
    std::fs::write(&file, b"not a workspace").expect("write blocking file");
    let root = std::env::temp_dir()
        .ancestors()
        .last()
        .expect("temp dir has a filesystem root")
        .to_path_buf();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy loopback port");
    let bind_addr: SocketAddr = format!("127.0.0.1:{}", occupied.local_addr().unwrap().port())
        .parse()
        .expect("loopback bind address");

    let cases = [
        (
            parent.path().join("missing"),
            "workspace directory does not exist",
        ),
        (file, "not a directory"),
        (root, "filesystem root"),
    ];
    for (index, (workspace, needle)) in cases.into_iter().enumerate() {
        let data_dir = parent.path().join(format!("never-created-{index}"));
        let options = ServerOptions {
            data_dir: data_dir.clone(),
            config: None,
            workspace: Some(workspace.clone()),
            web_dir: None,
            bind: bind_addr,
            allow_non_loopback: false,
            agent: disabled_agent(),
        };
        let error = bind(&options)
            .await
            .err()
            .expect("an invalid workspace must be refused");
        assert!(
            matches!(error, CliError::Usage(_)),
            "{workspace:?}: {error:?}"
        );
        assert_eq!(error.exit_code(), 2, "{workspace:?}");
        let message = error.to_string();
        assert!(message.contains("--workspace"), "{message}");
        assert!(message.contains(needle), "{message}");
        assert!(
            !message.contains("failed to bind"),
            "workspace validation must happen before binding: {message}"
        );
        assert!(
            !message.contains(&workspace.to_string_lossy().into_owned()),
            "workspace errors must not echo the absolute path: {message}"
        );
        assert!(
            !data_dir.exists(),
            "an invalid workspace must not create the data directory or database"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_signal_stops_the_server_and_closes_the_listener() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway");
    let addr = gateway.local_addr();
    let (shutdown, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        gateway
            .serve(async move {
                let _ = rx.await;
            })
            .await
    });

    let response = http_client()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .expect("health request before shutdown");
    assert_eq!(response.status(), 200);

    shutdown.send(()).expect("shutdown receiver must be alive");
    tokio::time::timeout(WAIT, task)
        .await
        .expect("server must stop promptly after the shutdown signal")
        .expect("server task must not panic")
        .expect("server must stop cleanly");

    // 监听 socket 已释放：新连接应失败，而不是继续有机会被处理。
    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "listener at {addr} must be closed after shutdown"
    );
}

#[tokio::test]
async fn bind_rejects_non_loopback_before_touching_the_filesystem() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("never-created");
    let options = ServerOptions {
        data_dir: data_dir.clone(),
        config: None,
        workspace: None,
        web_dir: None,
        bind: "0.0.0.0:0".parse().expect("valid non-loopback address"),
        allow_non_loopback: false,
        agent: disabled_agent(),
    };
    let error = bind(&options)
        .await
        .err()
        .expect("non-loopback bind must be refused");
    assert!(matches!(error, CliError::Usage(_)));
    assert_eq!(error.exit_code(), 2);
    let message = error.to_string();
    assert!(message.contains("non-loopback"), "{message}");
    assert!(message.contains("--allow-non-loopback"), "{message}");
    assert!(
        !data_dir.exists(),
        "a refused bind must not create the data directory"
    );
}

#[tokio::test]
async fn health_check_fails_on_non_2xx_invalid_json_and_unexpected_payloads() {
    let status_500 = spawn_raw_http("500 Internal Server Error", "{\"status\":\"ok\"}");
    let error = check_health(&format!("http://{status_500}"))
        .await
        .expect_err("HTTP 500 must fail");
    assert_eq!(error.exit_code(), 1);
    let message = error.to_string();
    assert!(message.contains("HTTP 500"), "{message}");

    let redirect = spawn_raw_http("302 Found", "{\"status\":\"ok\"}");
    let error = check_health(&format!("http://{redirect}"))
        .await
        .expect_err("redirects must not be followed");
    assert!(error.to_string().contains("HTTP 302"), "{error}");

    let invalid_json = spawn_raw_http("200 OK", "definitely not json");
    let error = check_health(&format!("http://{invalid_json}"))
        .await
        .expect_err("invalid JSON must fail");
    let message = error.to_string();
    assert!(message.contains("invalid JSON"), "{message}");
    assert!(
        !message.contains("definitely"),
        "body must not leak: {message}"
    );

    let wrong_status = spawn_raw_http("200 OK", "{\"status\":\"down\"}");
    let error = check_health(&format!("http://{wrong_status}"))
        .await
        .expect_err("status != ok must fail");
    let message = error.to_string();
    assert!(message.contains("unexpected payload"), "{message}");

    let non_string_status = spawn_raw_http("200 OK", "{\"status\":1}");
    let error = check_health(&format!("http://{non_string_status}"))
        .await
        .expect_err("non-string status must fail");
    assert!(error.to_string().contains("unexpected payload"), "{error}");

    let not_an_object = spawn_raw_http("200 OK", "[\"ok\"]");
    let error = check_health(&format!("http://{not_an_object}"))
        .await
        .expect_err("non-object JSON must fail");
    assert!(error.to_string().contains("unexpected payload"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_web_dir_non_api_paths_keep_the_gateway_json_404() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway");
    assert_eq!(gateway.web_dir(), None);
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();

    for path in [
        "/",
        "/index.html",
        "/chiron_web.js",
        "/some/spa/route",
        "/v1/unknown",
    ] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("unknown path request");
        assert_eq!(response.status(), 404, "{path}");
        assert!(
            header(&response, "content-type").starts_with("application/json"),
            "{path}: {}",
            header(&response, "content-type")
        );
        let body = read_json(response).await;
        assert_eq!(body["success"], json!(false), "{path}");
        assert_eq!(body["code"], json!("not_found"), "{path}");
    }

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_rejects_invalid_web_dir_before_creating_the_data_dir() {
    let parent = tempfile::tempdir().expect("tempdir");

    let no_index = parent.path().join("no-index");
    std::fs::create_dir(&no_index).expect("create no-index web dir");
    let index_is_dir = parent.path().join("index-is-dir");
    std::fs::create_dir_all(index_is_dir.join("index.html")).expect("create index directory");
    let file_as_dir = parent.path().join("file-as-dir");
    std::fs::write(&file_as_dir, "not a directory").expect("write file");

    let cases = [
        (parent.path().join("missing"), "invalid web directory"),
        (no_index, "index.html"),
        (index_is_dir, "not a regular file"),
        (file_as_dir, "not a directory"),
    ];
    for (position, (web_dir, needle)) in cases.into_iter().enumerate() {
        let data_dir = parent.path().join(format!("never-created-{position}"));
        let options = ServerOptions {
            data_dir: data_dir.clone(),
            config: None,
            workspace: None,
            web_dir: Some(web_dir.clone()),
            bind: "127.0.0.1:0".parse().expect("loopback address"),
            allow_non_loopback: false,
            agent: disabled_agent(),
        };
        let error = bind(&options)
            .await
            .err()
            .expect("invalid web dir must be refused");
        assert!(
            matches!(error, CliError::Usage(_)),
            "{web_dir:?}: {error:?}"
        );
        assert_eq!(error.exit_code(), 2, "{web_dir:?}");
        let message = error.to_string();
        assert!(message.contains(needle), "{web_dir:?}: {message}");
        assert!(
            !data_dir.exists(),
            "invalid web dir must not create the data dir: {data_dir:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_dir_serves_static_spa_and_gateway_routes_on_the_same_origin() {
    let data_dir = tempfile::tempdir().expect("data tempdir");
    let web_parent = tempfile::tempdir().expect("web tempdir");
    let web_dir = web_parent.path().join("web");
    write_web_fixture(&web_dir);
    std::fs::write(web_parent.path().join("secret.txt"), SECRET_MARKER)
        .expect("write outside secret");

    let gateway = bind(&web_server_options(&data_dir, &web_dir))
        .await
        .expect("bind web gateway");
    let canonical_web_dir = std::fs::canonicalize(&web_dir).expect("canonical web dir");
    assert_eq!(gateway.web_dir(), Some(canonical_web_dir.as_path()));
    let address = gateway.local_addr();
    let server = start(gateway).await;
    let base = format!("http://{address}");
    let client = http_client();

    // index/html + cache/security headers
    let index = client.get(format!("{base}/")).send().await.expect("GET /");
    assert_eq!(index.status(), 200);
    assert!(header(&index, "content-type").starts_with("text/html"));
    assert_eq!(header(&index, "cache-control"), "no-cache");
    assert_eq!(header(&index, "x-content-type-options"), "nosniff");
    assert_eq!(header(&index, "referrer-policy"), "no-referrer");
    assert_eq!(header(&index, "x-frame-options"), "DENY");
    assert!(
        index
            .text()
            .await
            .expect("read index body")
            .contains(INDEX_MARKER)
    );

    // JS / WASM / font MIME types
    let js = client
        .get(format!("{base}/chiron_web.js"))
        .send()
        .await
        .expect("GET js");
    assert_eq!(js.status(), 200);
    assert_eq!(header(&js, "content-type"), "text/javascript");
    assert_eq!(header(&js, "cache-control"), "no-cache");
    assert!(js.text().await.expect("read js body").contains("init"));

    let wasm = client
        .get(format!("{base}/chiron_web_bg.wasm"))
        .send()
        .await
        .expect("GET wasm");
    assert_eq!(wasm.status(), 200);
    assert_eq!(header(&wasm, "content-type"), "application/wasm");
    assert_eq!(
        wasm.bytes().await.expect("read wasm body").as_ref(),
        b"\0asm\x01\0\0\0"
    );

    let font = client
        .get(format!("{base}/assets/fonts/IBMPlexSans-Regular.ttf"))
        .send()
        .await
        .expect("GET font");
    assert_eq!(font.status(), 200);
    assert_eq!(header(&font, "content-type"), "font/ttf");
    assert_eq!(font.text().await.expect("read font body"), "fake-font");

    // Unknown non-/v1 GET/HEAD paths fall back to index.html with 200.
    for path in [
        "/some/spa/route",
        "/missing-file.js",
        "/assets/fonts/missing.ttf",
    ] {
        let response = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("SPA fallback request");
        assert_eq!(response.status(), 200, "{path}");
        assert!(header(&response, "content-type").starts_with("text/html"));
        assert_eq!(header(&response, "cache-control"), "no-cache");
        assert!(
            response
                .text()
                .await
                .expect("read SPA body")
                .contains(INDEX_MARKER),
            "{path}"
        );
    }

    // HEAD works and has no body.
    let head = client
        .head(format!("{base}/"))
        .send()
        .await
        .expect("HEAD /");
    assert_eq!(head.status(), 200);
    assert!(header(&head, "content-type").starts_with("text/html"));
    assert_eq!(header(&head, "cache-control"), "no-cache");
    assert!(head.bytes().await.expect("read HEAD body").is_empty());

    // Non-GET/HEAD static paths are rejected, while unknown API paths remain JSON 404.
    let post = client
        .post(format!("{base}/some/spa/route"))
        .body("data")
        .send()
        .await
        .expect("POST static path");
    assert_eq!(post.status(), 405);
    assert_eq!(header(&post, "allow"), "GET,HEAD");

    let unknown_api = client
        .get(format!("{base}/v1/not-a-route"))
        .send()
        .await
        .expect("unknown API route");
    assert_eq!(unknown_api.status(), 404);
    assert!(header(&unknown_api, "content-type").starts_with("application/json"));
    assert!(unknown_api.headers().get("cache-control").is_none());
    let unknown_api = read_json(unknown_api).await;
    assert_eq!(unknown_api["success"], json!(false));
    assert_eq!(unknown_api["code"], json!("not_found"));

    // Health, loopback bootstrap, and an authenticated session write all still work, with
    // ConnectInfo preserved through the outer static/API dispatch.
    let health = client
        .get(format!("{base}/healthz"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), 200);
    assert_eq!(read_json(health).await, json!({"status": "ok"}));

    let token = bootstrap_token(&client, &base).await;
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": "web hosting"}))
        .send()
        .await
        .expect("create session");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    assert_eq!(created["data"]["title"], json!("web hosting"));

    // SSE is streamed by the gateway unchanged: the ready event arrives before the stream ends.
    let mut sse = client
        .get(format!("{base}/v1/events?session_id={session_id}"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("SSE handshake");
    assert_eq!(sse.status(), 200);
    assert!(header(&sse, "content-type").starts_with("text/event-stream"));
    let first = tokio::time::timeout(WAIT, sse.chunk())
        .await
        .expect("SSE ready frame timeout")
        .expect("read SSE chunk")
        .expect("SSE stream ended before the ready frame");
    assert!(
        String::from_utf8_lossy(&first).contains("ready"),
        "SSE first chunk did not contain ready: {}",
        String::from_utf8_lossy(&first)
    );
    drop(sse);

    // Traversal / encoded dots / backslash / NUL must never read outside the web root, and
    // the raw request target is not normalized by reqwest.
    for target in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/..%2fsecret.txt",
        "/%2e%2e%5csecret.txt",
        "/%00secret.txt",
    ] {
        let response = raw_http_get(address, target).await;
        assert!(
            response.starts_with("HTTP/1.1 404"),
            "{target}: {}",
            response.lines().next().unwrap_or_default()
        );
        assert!(!response.contains(SECRET_MARKER), "{target}: {response}");
    }
    let absolute = raw_http_get(address, "/C:/Windows/win.ini").await;
    assert!(!absolute.contains("[fonts]"), "{absolute}");
    assert!(!absolute.contains(SECRET_MARKER), "{absolute}");

    // Shutdown closes the listener.
    stop(server).await;
    assert!(
        tokio::net::TcpStream::connect(address).await.is_err(),
        "listener at {address} must be closed after shutdown"
    );
    assert!(data_dir.path().join("chiron.db").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_default_provider_runs_turns_and_models_view_without_openai_env() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = OpenAiStub::spawn(vec![text_sse("database provider reply")]);
    let database = chiron_cli::database_path(dir.path());
    {
        let store = SqliteStore::open(&database).expect("seed store");
        let provider = store
            .create_provider(NewProvider::new(
                "Local DB provider",
                stub.base_url.clone(),
                ["db-model"],
            ))
            .expect("create keyless provider");
        store
            .set_default_provider(&provider.id)
            .expect("set default provider");
    }

    // No CHIRON_OPENAI_* or other process env is set for this agent mode.
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway with an existing database provider");
    assert!(
        gateway.agent_enabled(),
        "the database default provider must make the agent usable without env"
    );
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();
    let (token, session_id) =
        authenticated_session(&client, &base, "db provider", "hello db provider").await;

    let models = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("models request");
    assert_eq!(models.status(), 200);
    let models = read_json(models).await;
    assert_eq!(models["data"]["configured"], true, "{models}");
    assert_eq!(models["data"]["provider"]["model"], "db-model", "{models}");
    assert_eq!(
        models["data"]["provider"]["credentialsConfigured"], false,
        "{models}"
    );

    let turn = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(turn.status(), 200);
    let turn = read_json(turn).await;
    assert_eq!(turn["data"]["status"], "completed", "{turn}");
    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "turn must use the database provider");
    assert_eq!(requests[0]["model"], "db-model", "{}", requests[0]);
    assert!(
        turn["data"]["messages"]
            .as_array()
            .is_some_and(|messages| messages
                .iter()
                .any(|message| message["content"] == "database provider reply")),
        "{turn}"
    );
    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_config_file_can_disable_local_bootstrap_without_env() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("chiron-config.json");
    std::fs::write(
        &config_path,
        serde_json::to_string(&json!({
            "schemaVersion": 1,
            "settings": {
                "local_bootstrap": false,
                "request_timeout_secs": 30
            }
        }))
        .expect("config json"),
    )
    .expect("write config file");
    let mut options = server_options(&dir, disabled_agent());
    options.config = Some(config_path);
    let gateway = bind(&options).await.expect("bind with typed config file");
    assert!(!gateway.agent_enabled());
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();

    let bootstrap = client
        .post(format!("{base}/v1/auth/session"))
        .send()
        .await
        .expect("bootstrap request");
    assert_eq!(
        bootstrap.status(),
        401,
        "local_bootstrap=false from the config file must take effect"
    );
    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_bootstrap_env_false_is_honored_by_the_cli_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("pick free port");
    let port = probe.local_addr().expect("probe address").port();
    drop(probe);
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_chiron-cli"))
        .args([
            "serve",
            "--data-dir",
            dir.path().to_str().expect("utf-8 temp path"),
            "--bind",
            &format!("127.0.0.1:{port}"),
        ])
        .env("CHIRON_GATEWAY_LOCAL_BOOTSTRAP", "false")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn chiron-cli serve");
    let base = format!("http://127.0.0.1:{port}");
    let client = http_client();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Ok(response) = client.get(format!("{base}/healthz")).send().await
            && response.status() == 200
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("chiron-cli did not become healthy at {base}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let bootstrap = client
        .post(format!("{base}/v1/auth/session"))
        .send()
        .await
        .expect("bootstrap request");
    let status = bootstrap.status();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        status, 401,
        "CHIRON_GATEWAY_LOCAL_BOOTSTRAP=false must disable passwordless bootstrap"
    );
}
