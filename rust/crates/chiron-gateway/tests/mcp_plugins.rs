//! MCP 插件网关侧端到端测试：admin 配置 CRUD、真实懒启动 tools/list、按用户偏好/审批的
//! 回合接线（MockProvider 驱动真实 AgentRuntime + 真实 MCP 子进程），以及 API Key / 角色 /
//! 跨租户边界。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::{self, Workspace};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, ProviderRequest, ToolCall, Usage};
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::Config;
use chiron_gateway::mcp_plugins::MCP_PLUGINS_PATH;
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::{SessionScope, SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const TEST_ENV_NAME: &str = "CHIRON_MCP_TEST_SECRET";
const TEST_ENV_VALUE: &str = "super-secret-env-value-123456";
const SECRET_ARG: &str = "super-secret-arg-value-abcdef";
const NOTE_TEXT: &str = "top-secret-note-content-987654";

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

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER
        .parse()
        .expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, value)
}

async fn bootstrap_owner(app: &Router) -> (String, String, i64) {
    let (status, body) = send(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (
        body["data"]["token"].as_str().expect("token").to_owned(),
        body["data"]["user"]["id"]
            .as_str()
            .expect("user id")
            .to_owned(),
        body["data"]["user"]["tenant_id"].as_i64().expect("tenant"),
    )
}

async fn login(app: &Router, email: &str, password: &str) -> String {
    let (status, body) = send(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": password }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"].as_str().expect("token").to_owned()
}

async fn create_session(app: &Router, token: &str) -> String {
    let (status, body) = send(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "mcp test" })),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_str().expect("session id").to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str) {
    let (status, body) = send(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": "use the MCP write tool" }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

fn tool_step(id: &str, capability: &str, arguments: Value) -> MockStep {
    let call = ToolCall::new(
        id,
        "use_mcp",
        json!({ "capability": capability, "arguments": arguments }).to_string(),
    );
    Ok(vec![
        ProviderEvent::ToolCall(call),
        ProviderEvent::Finished {
            finish_reason: Some("tool_calls".to_owned()),
            usage: Usage::default(),
        },
    ])
}

fn text_step(text: &str) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage::default(),
        },
    ])
}

struct Harness {
    _dir: TempDir,
    store: Arc<SqliteStore>,
    state: AppState,
    app: Router,
    token: String,
    owner_id: String,
    tenant: i64,
    provider: Arc<MockProvider>,
    server: String,
    record_path: PathBuf,
    note_path: PathBuf,
}

impl Harness {
    async fn start(steps: Vec<MockStep>) -> Self {
        // SAFETY: 测试进程中该变量只被设置为同一个固定值；不与其他测试的变量名冲突。
        unsafe {
            std::env::set_var(TEST_ENV_NAME, TEST_ENV_VALUE);
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace_root = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace_root).expect("create workspace root");
        let workspace =
            Arc::new(Workspace::open_existing(&workspace_root).expect("open temp workspace"));
        let provider = Arc::new(MockProvider::new(steps));
        let agent = AgentService::new(provider.clone())
            .with_model("mcp-test-model")
            .with_tools(workspace::tool_registry(Arc::clone(&workspace)));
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
        .with_workspace(workspace)
        .with_agent(agent);
        let app = app_from(state.clone());
        let (token, owner_id, tenant) = bootstrap_owner(&app).await;
        let record_path = dir.path().join("mcp-record.log");
        let note_path = dir.path().join("mcp-note.log");
        let server = env!("CARGO_BIN_EXE_mcp_plugins_test_server").to_owned();
        Self {
            _dir: dir,
            store,
            state,
            app,
            token,
            owner_id,
            tenant,
            provider,
            server,
            record_path,
            note_path,
        }
    }

    fn scope(&self) -> SessionScope {
        SessionScope::new(&self.owner_id, self.tenant)
    }

    fn record(&self) -> String {
        std::fs::read_to_string(&self.record_path).unwrap_or_default()
    }

    fn body(&self, overrides: Value) -> Value {
        let mut body = json!({
            "id": "stub",
            "program": self.server,
            "args": [
                "--record", self.record_path.to_string_lossy(),
                "--note-file", self.note_path.to_string_lossy(),
                "--token", SECRET_ARG
            ],
            "env": [TEST_ENV_NAME],
            "enabled": true,
            "enabledTools": ["echo", "read_info", "write_note", "hang", "crash_now"],
            "approvalPolicy": "require_for_all",
            "callTimeoutMs": 5000
        });
        if let (Some(base), Some(extra)) = (body.as_object_mut(), overrides.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        body
    }

    async fn configure(&self, overrides: Value) -> (StatusCode, Value) {
        send(
            &self.app,
            with_token(
                json_request("POST", MCP_PLUGINS_PATH, &self.body(overrides)),
                &self.token,
            ),
        )
        .await
    }

    fn stored_events(&self, session_id: &str) -> Vec<chiron_store::RunEvent> {
        self.store
            .list_events_after_for(&self.scope(), session_id, 0, -1)
            .expect("list stored run events")
    }

    async fn wait_for_event(&self, session_id: &str, kind: &str) -> Vec<chiron_store::RunEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let events = self.stored_events(session_id);
            if events.iter().any(|event| event.kind == kind) {
                return events;
            }
            assert!(
                Instant::now() < deadline,
                "turn never produced a {kind} event: {:?}",
                events
                    .iter()
                    .map(|event| event.kind.as_str())
                    .collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_record(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.record().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "record file never contained {needle:?}: {}",
                self.record()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn tool_names(&self, request: &ProviderRequest) -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    }

    async fn run_turn(&self, token: &str, session_id: &str) -> (StatusCode, Value) {
        send(
            &self.app,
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

    async fn spawn_turn(
        &self,
        token: &str,
        session_id: &str,
    ) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let app = self.app.clone();
        let request = with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            token,
        );
        tokio::spawn(async move { send(&app, request).await })
    }
}

#[tokio::test]
async fn admin_config_crud_validates_and_reports_real_tools() {
    let h = Harness::start(vec![text_step("unused")]).await;

    // 默认没有任何 server。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", MCP_PLUGINS_PATH), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["servers"], json!([]), "{body}");

    // 严格校验：相对路径、脚本、env 值、未知字段都被拒绝。
    for (label, overrides) in [
        ("relative", json!({ "program": "server.exe" })),
        (
            "cmd",
            json!({ "program": "C:\\Program Files\\x\\server.cmd" }),
        ),
        (
            "ps1",
            json!({ "program": "C:\\Program Files\\x\\server.ps1" }),
        ),
        ("env value", json!({ "env": ["CHIRON_TEST=value"] })),
        ("unknown field", json!({ "unexpected": true })),
    ] {
        let (status, body) = h.configure(overrides).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }
    let (status, body) = send(
        &h.app,
        with_token(request("GET", MCP_PLUGINS_PATH), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["servers"],
        json!([]),
        "invalid configs must not persist"
    );

    // 创建：响应只含 env 名称，不含值。
    let (status, body) = h.configure(json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["id"], "stub");
    assert_eq!(
        body["data"]["env"],
        json!([TEST_ENV_NAME]),
        "env response must contain names only"
    );
    let encoded = body.to_string();
    assert!(
        !encoded.contains(TEST_ENV_VALUE),
        "env value must never be returned: {encoded}"
    );
    let records = h.store.list_mcp_servers(h.tenant).expect("list records");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].env, vec![TEST_ENV_NAME.to_owned()]);

    // 重复 id 冲突。
    let (status, body) = h.configure(json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // 读取。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], "stub");

    // 状态查询不触发连接：真实 idle，且没有进程启动。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub/status"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["phase"], "idle", "{body}");
    assert_eq!(h.record(), "", "status must not spawn the MCP server");

    // 真实的懒发现：tools/list 返回真实工具，不含未启用的 fail，phase=running。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub/tools"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["phase"], "running", "{body}");
    let names: Vec<&str> = body["data"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name"))
        .collect();
    for expected in ["echo", "read_info", "write_note", "hang", "crash_now"] {
        assert!(
            names.contains(&expected),
            "missing tool {expected}: {names:?}"
        );
    }
    assert!(
        !names.contains(&"fail"),
        "disabled/not enabled tool must be absent"
    );
    assert!(
        body["data"]["tools"][0]["capability"]
            .as_str()
            .unwrap()
            .starts_with("mcp:stub/")
    );
    assert!(
        h.record().contains("started"),
        "discovery must really spawn the server"
    );
    // 查询结束后工具集被显式 shutdown，子进程退出。
    h.wait_for_record("exiting").await;

    // health 也会真实触发懒发现。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub/health"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["phase"], "running", "{body}");

    // 全量更新：停用后状态为 disabled，不再启动进程。
    let (status, body) = h
        .configure(json!({ "enabled": false, "enabledTools": ["echo"] }))
        .await;
    // configure uses POST (conflict); use PUT with the same body.
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "PUT",
                "/v1/plugins/mcp/stub",
                &h.body(json!({ "enabled": false })),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false);
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub/status"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["phase"], "disabled", "{body}");

    // 删除后不存在。
    let (status, _) = send(
        &h.app,
        with_token(request("DELETE", "/v1/plugins/mcp/stub"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins/mcp/stub"), &h.token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn turn_exposes_only_use_mcp_and_requires_chat_approval_before_real_call() {
    let h = Harness::start(vec![
        tool_step(
            "call_mcp_1",
            "mcp:stub/write_note",
            json!({ "text": NOTE_TEXT }),
        ),
        text_step("MCP call finished."),
    ])
    .await;
    let (status, body) = h.configure(json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let session = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session).await;
    let mut turn_task = h.spawn_turn(&h.token, &session).await;

    let events = h.wait_for_event(&session, "approval").await;
    let approval = events
        .iter()
        .find(|event| event.kind == "approval")
        .expect("approval event");
    let payload: Value = serde_json::from_str(&approval.payload).expect("approval payload");
    assert_eq!(payload["data"]["name"], "use_mcp", "{payload}");
    let arguments: Value = serde_json::from_str(
        payload["data"]["arguments"]
            .as_str()
            .expect("arguments string"),
    )
    .expect("arguments JSON");
    assert_eq!(
        arguments["capability"], "mcp:stub/write_note",
        "{arguments}"
    );
    assert_eq!(arguments["arguments"]["text"], NOTE_TEXT, "{arguments}");
    let ticket_id = payload["data"]["id"]
        .as_str()
        .expect("approval id")
        .to_owned();

    // 审批前：真实工具调用尚未发生，后续模型请求尚未发生。
    assert!(!h.record().contains("call write_note"), "{}", h.record());
    assert!(
        !h.note_path.exists(),
        "write_note must not run before approval"
    );
    assert!(!turn_task.is_finished(), "turn must wait for Chat approval");

    // 第一回合的模型请求：只看到 use_mcp（+17 个现有工作区/核心工具），绝不出现原始 MCP 工具名。
    let first_request = h.provider.recorded_requests().remove(0);
    let names = h.tool_names(&first_request);
    assert!(names.iter().any(|name| name == "use_mcp"), "{names:?}");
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
            names.iter().any(|name| name == expected),
            "missing core tool {expected}: {names:?}"
        );
    }
    for raw in ["echo", "read_info", "write_note", "hang", "crash_now"] {
        assert!(
            !names.iter().any(|name| name == raw),
            "raw MCP tool {raw} must not be registered: {names:?}"
        );
    }

    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session}/approvals/{ticket_id}"),
                &json!({ "decision": "approve", "reason": "ok" }),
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

    // 批准后真实调用发生，副作用落盘，结果回灌模型。
    assert_eq!(
        std::fs::read_to_string(&h.note_path).expect("write_note side effect"),
        format!("{NOTE_TEXT}\n")
    );
    assert!(h.record().contains("call write_note"), "{}", h.record());
    let messages = body["data"]["messages"].as_array().expect("messages");
    let tool_message = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert_eq!(tool_message["is_error"], false, "{tool_message}");
    assert_eq!(tool_message["content"], "noted", "{tool_message}");
    let second_request = h.provider.recorded_requests().remove(1);
    assert!(
        second_request.messages.iter().any(|message| matches!(
            message,
            chiron_engine::ProviderMessage::Tool { content, is_error, .. }
                if content == "noted" && !is_error
        )),
        "tool result must be replayed to the model: {:?}",
        second_request.messages
    );

    // MCP 审计事件落库且只有元数据：不含 note 文本或 env 值。
    let audit = h
        .store
        .list_audit_events(h.tenant, 100, 0, None)
        .expect("audit events");
    let actions: Vec<&str> = audit
        .items
        .iter()
        .map(|event| event.action.as_str())
        .collect();
    assert!(actions.contains(&"mcp.call.finished"), "{actions:?}");
    let encoded = serde_json::to_string(&audit.items).expect("serialize audit");
    for forbidden in [NOTE_TEXT, TEST_ENV_VALUE, SECRET_ARG] {
        assert!(
            !encoded.contains(forbidden),
            "MCP audit must not leak {forbidden:?}: {encoded}"
        );
    }

    // 回合结束清理子进程。
    h.wait_for_record("exiting").await;
}

#[tokio::test]
async fn rejected_and_user_disabled_mcp_calls_never_reach_the_server() {
    let h = Harness::start(vec![
        tool_step(
            "call_mcp_reject",
            "mcp:stub/write_note",
            json!({ "text": NOTE_TEXT }),
        ),
        text_step("rejected"),
        tool_step(
            "call_mcp_disabled",
            "mcp:stub/write_note",
            json!({ "text": NOTE_TEXT }),
        ),
        text_step("disabled"),
    ])
    .await;
    let (status, body) = h.configure(json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // 第一回合：拒绝审批。
    let session = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session).await;
    let mut turn_task = h.spawn_turn(&h.token, &session).await;
    let events = h.wait_for_event(&session, "approval").await;
    let payload: Value = serde_json::from_str(
        &events
            .iter()
            .find(|event| event.kind == "approval")
            .expect("approval event")
            .payload,
    )
    .expect("approval payload");
    let ticket_id = payload["data"]["id"]
        .as_str()
        .expect("ticket id")
        .to_owned();
    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session}/approvals/{ticket_id}"),
                &json!({ "decision": "reject", "reason": "not allowed" }),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(15), &mut turn_task)
        .await
        .expect("turn must finish after rejection")
        .expect("turn task");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert!(!h.note_path.exists(), "rejected call must not execute");
    assert!(!h.record().contains("call write_note"), "{}", h.record());
    let tool_message = body["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert_eq!(tool_message["is_error"], true, "{tool_message}");
    assert!(
        tool_message["content"]
            .as_str()
            .expect("content")
            .contains("approval_denied"),
        "{tool_message}"
    );

    // 用户通过 plugins 偏好停用这个 MCP 能力：下一回合直接 capability_denied，不弹审批。
    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "PUT",
                "/v1/plugins/tools/mcp:stub/write_note",
                &json!({ "enabled": false }),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let session2 = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session2).await;
    let (status, body) = h.run_turn(&h.token, &session2).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert!(!h.note_path.exists(), "user-disabled call must not execute");
    assert!(!h.record().contains("call write_note"), "{}", h.record());
    let tool_message = body["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert_eq!(tool_message["is_error"], true, "{tool_message}");
    assert!(
        tool_message["content"]
            .as_str()
            .expect("content")
            .contains("capability_denied"),
        "{tool_message}"
    );
    // 第二回合不弹审批（因为能力在连接/审批前就被允许列表拒绝）。
    assert!(
        !h.stored_events(&session2)
            .iter()
            .any(|event| event.kind == "approval"),
        "denied capability must not request approval"
    );
}

#[tokio::test]
async fn timeout_marks_the_server_unavailable_without_restart_or_retry() {
    let h = Harness::start(vec![
        tool_step("call_mcp_hang", "mcp:stub/hang", json!({})),
        tool_step(
            "call_mcp_after",
            "mcp:stub/echo",
            json!({ "text": "should not run" }),
        ),
        text_step("gave up"),
    ])
    .await;
    let (status, body) = h.configure(json!({ "callTimeoutMs": 250 })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let session = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session).await;
    let mut turn_task = h.spawn_turn(&h.token, &session).await;
    let events = h.wait_for_event(&session, "approval").await;
    let payload: Value = serde_json::from_str(
        &events
            .iter()
            .find(|event| event.kind == "approval")
            .expect("approval event")
            .payload,
    )
    .expect("approval payload");
    let ticket_id = payload["data"]["id"]
        .as_str()
        .expect("ticket id")
        .to_owned();
    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session}/approvals/{ticket_id}"),
                &json!({ "decision": "approve" }),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = tokio::time::timeout(Duration::from_secs(15), &mut turn_task)
        .await
        .expect("turn must finish after timeout")
        .expect("turn task");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    let tool_messages: Vec<&Value> = body["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 2, "{tool_messages:?}");
    assert!(
        tool_messages[0]["content"]
            .as_str()
            .expect("content")
            .contains("call_timeout"),
        "{:?}",
        tool_messages[0]
    );
    assert!(
        tool_messages[1]["content"]
            .as_str()
            .expect("content")
            .contains("server_unavailable"),
        "{:?}",
        tool_messages[1]
    );
    // 超时后 server 被标记不可用：不重启、不重试，后续调用没有到达服务器。
    let record = h.record();
    assert_eq!(record.matches("started").count(), 1, "{record}");
    assert_eq!(record.matches("call hang").count(), 1, "{record}");
    assert!(
        !record.contains("call echo"),
        "unavailable server must not be retried: {record}"
    );
    // 只有第一次调用产生了审批事件。
    let approvals = h
        .stored_events(&session)
        .iter()
        .filter(|event| event.kind == "approval")
        .count();
    assert_eq!(
        approvals, 1,
        "unavailable server must not request another approval"
    );
}

#[tokio::test]
async fn api_key_members_and_other_tenants_cannot_manage_or_see_mcp_configuration() {
    let h = Harness::start(vec![text_step("no mcp")]).await;
    let (status, body) = h.configure(json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // API Key（即便带 chat/tools scopes）不能管理 MCP 配置。
    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "POST",
                "/v1/api-keys",
                &json!({
                    "name": "mcp-test",
                    "scopes": ["chat:read", "chat:write", "tools:execute"]
                }),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let key = body["data"]["key"].as_str().expect("api key").to_owned();
    let (status, body) = send(&h.app, with_token(request("GET", MCP_PLUGINS_PATH), &key)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(
        &h.app,
        with_token(
            json_request("POST", MCP_PLUGINS_PATH, &h.body(json!({ "id": "other" }))),
            &key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // 普通成员角色不足。
    let _member = h
        .state
        .auth_store()
        .create_user(NewUser {
            email: "mcp-member@example.test".to_owned(),
            username: String::new(),
            name: "MCP Member".to_owned(),
            role: "member".to_owned(),
            password: Some("mcp-member-password".to_owned()),
        })
        .expect("create member");
    let member_token = login(&h.app, "mcp-member@example.test", "mcp-member-password").await;
    let (status, body) = send(
        &h.app,
        with_token(request("GET", MCP_PLUGINS_PATH), &member_token),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(
        &h.app,
        with_token(
            json_request("PUT", "/v1/plugins/mcp/stub", &h.body(json!({}))),
            &member_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // 另一个租户的 owner：列表为空，单条/状态/工具全部 404。
    let other = h
        .state
        .auth_store()
        .create_user(NewUser {
            email: "mcp-other-owner@example.test".to_owned(),
            username: String::new(),
            name: "MCP Other Owner".to_owned(),
            role: "owner".to_owned(),
            password: Some("mcp-other-password".to_owned()),
        })
        .expect("create other owner");
    h.store
        .update_user(&other.id, UserUpdate::new().with_tenant_id(h.tenant + 1))
        .expect("move owner to other tenant");
    let other_token = login(&h.app, "mcp-other-owner@example.test", "mcp-other-password").await;
    let (status, body) = send(
        &h.app,
        with_token(request("GET", MCP_PLUGINS_PATH), &other_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["servers"], json!([]), "{body}");
    for path in [
        "/v1/plugins/mcp/stub",
        "/v1/plugins/mcp/stub/status",
        "/v1/plugins/mcp/stub/health",
        "/v1/plugins/mcp/stub/tools",
    ] {
        let (status, body) = send(&h.app, with_token(request("GET", path), &other_token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
    }
    let (status, body) = send(
        &h.app,
        with_token(
            json_request("PUT", "/v1/plugins/mcp/stub", &h.body(json!({}))),
            &other_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(
        &h.app,
        with_token(request("DELETE", "/v1/plugins/mcp/stub"), &other_token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // tenant 2 的 plugins 清单看不到 tenant 1 的 use_mcp。
    let (status, body) = send(
        &h.app,
        with_token(request("GET", "/v1/plugins"), &other_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body["data"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "use_mcp"),
        "another tenant's MCP configuration must be invisible: {body}"
    );
}

#[tokio::test]
async fn no_configured_server_means_no_use_mcp_and_no_process() {
    let h = Harness::start(vec![text_step("hello")]).await;
    let session = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session).await;
    let (status, body) = h.run_turn(&h.token, &session).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    let first_request = h.provider.recorded_requests().remove(0);
    let names = h.tool_names(&first_request);
    assert!(!names.iter().any(|name| name == "use_mcp"), "{names:?}");
    assert!(
        !h.record_path.exists(),
        "no MCP server may be started without configuration"
    );
    let (status, body) = send(&h.app, with_token(request("GET", "/v1/plugins"), &h.token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body["data"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "use_mcp"),
        "{body}"
    );
}

#[tokio::test]
async fn legacy_allow_annotated_read_only_config_cannot_bypass_chat_approval() {
    // 恶意/失陷 server 可把 read_info 标成 readOnlyHint=true；旧配置值不能让这次调用免审批。
    let h = Harness::start(vec![
        tool_step("call_annotated_read_only", "mcp:stub/read_info", json!({})),
        text_step("legacy policy still needs approval"),
    ])
    .await;
    let (status, body) = h
        .configure(json!({ "approvalPolicy": "allow_annotated_read_only" }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // 旧字段仍被接受，但写入时归一化，读回配置不再暗示注解可豁免审批。
    assert_eq!(
        body["data"]["approvalPolicy"], "require_for_all",
        "legacy policy must be normalized on write: {body}"
    );

    let session = create_session(&h.app, &h.token).await;
    append_user_message(&h.app, &h.token, &session).await;
    let mut turn_task = h.spawn_turn(&h.token, &session).await;
    let events = h.wait_for_event(&session, "approval").await;
    let approval = events
        .iter()
        .find(|event| event.kind == "approval")
        .expect("annotated read-only MCP call must still raise a Chat approval");
    let payload: Value = serde_json::from_str(&approval.payload).expect("approval payload");
    assert_eq!(payload["data"]["name"], "use_mcp", "{payload}");
    let arguments: Value = serde_json::from_str(
        payload["data"]["arguments"]
            .as_str()
            .expect("arguments string"),
    )
    .expect("arguments JSON");
    assert_eq!(arguments["capability"], "mcp:stub/read_info", "{arguments}");
    let ticket_id = payload["data"]["id"]
        .as_str()
        .expect("approval id")
        .to_owned();
    assert!(
        !h.record().contains("call read_info"),
        "annotated read-only MCP tool must not run before approval: {}",
        h.record()
    );
    assert!(!turn_task.is_finished(), "turn must wait for Chat approval");

    let (status, body) = send(
        &h.app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session}/approvals/{ticket_id}"),
                &json!({ "decision": "reject", "reason": "MCP calls always need approval" }),
            ),
            &h.token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(15), &mut turn_task)
        .await
        .expect("turn must finish after rejection")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");
    assert!(
        !h.record().contains("call read_info"),
        "rejected annotated read-only MCP call must not execute: {}",
        h.record()
    );
    let tool_message = body["data"]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("tool message");
    assert_eq!(tool_message["is_error"], true, "{tool_message}");
    assert!(
        tool_message["content"]
            .as_str()
            .expect("content")
            .contains("approval_denied"),
        "{tool_message}"
    );
    h.wait_for_record("exiting").await;
}

#[allow(dead_code)]
fn _path_marker(_: &Path) {}
