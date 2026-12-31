//! 审批恢复的真实闭环集成测试（MockProvider + 临时 SQLite，不访问网络）。
//!
//! 覆盖：approval 前刷新/重开存储仍为 waiting、approve/reject/edit 状态持久且不重复执行、
//! 等待超时/重启恢复为 expired 且审批端点 409 不执行工具、取消/完成更新、
//! 跨用户/租户 404 与 API Key scope 行为。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use chiron_engine::{
    MockProvider, MockStep, ProviderEvent, Tool, ToolCall, ToolDefinition, ToolError, ToolFuture,
    ToolRegistry, Usage,
};
use chiron_gateway::auth::{AuthStore, AuthUser, NewUser};
use chiron_gateway::config::{Config, LOCAL_OWNER_EMAIL, TURN_RECOVERY_REASON};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState, SqliteAuthStore};
use chiron_store::{
    APPROVAL_EXPIRED_WAIT_REASON, ApprovalDecisionOutcome, NewTurn, NewTurnApproval,
    SCHEMA_VERSION, SessionScope, SqliteStore, TurnApprovalRecord, TurnStatus as StoreTurnStatus,
};
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50150";
const EXPIRED_MESSAGE: &str = "the approval has expired; the tool was not executed";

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
    let value = HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_for(state: &AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("loopback peer");
    router(state.clone()).layer(MockConnectInfo(addr))
}

async fn read_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "body must be valid json ({error}): {}",
            String::from_utf8_lossy(&bytes)
        )
    })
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
    (
        body["data"]["token"]
            .as_str()
            .expect("token must be a string")
            .to_owned(),
        body["data"]["user"].clone(),
    )
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = send(
        app,
        with_token(post_json("/v1/sessions", &json!({"title": title})), token),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_str().expect("session id").to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) -> Value {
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
    body["data"].clone()
}

fn text_step(text: &str) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    ])
}

fn tool_call_step(call: ToolCall, input_tokens: u64, output_tokens: u64) -> MockStep {
    Ok(vec![
        ProviderEvent::ToolCall(call),
        ProviderEvent::Finished {
            finish_reason: Some("tool_calls".to_owned()),
            usage: Usage {
                input_tokens,
                output_tokens,
            },
        },
    ])
}

struct RecordingTool {
    name: &'static str,
    result: &'static str,
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
}

impl RecordingTool {
    fn new(
        name: &'static str,
        result: &'static str,
        calls: Arc<Mutex<Vec<Map<String, Value>>>>,
    ) -> Self {
        Self {
            name,
            result,
            calls,
        }
    }
}

impl Tool for RecordingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: "recording test tool".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": { "value": { "type": "string" } },
                "required": ["value"],
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let calls = Arc::clone(&self.calls);
        let result = self.result;
        Box::pin(async move {
            calls.lock().expect("tool calls mutex").push(arguments);
            Ok::<String, ToolError>(result.to_owned())
        })
    }
}

fn guarded_registry(calls: Arc<Mutex<Vec<Map<String, Value>>>>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry
        .register(RecordingTool::new("guarded", "guarded result", calls), true)
        .expect("test tool must register");
    Arc::new(registry)
}

struct ApprovalSetup {
    dir: tempfile::TempDir,
    store: Arc<SqliteStore>,
    app: Router,
    token: String,
    owner: AuthUser,
    session_id: String,
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
    turn_task: tokio::task::JoinHandle<(StatusCode, Value)>,
}

impl ApprovalSetup {
    fn scope(&self) -> SessionScope {
        SessionScope::new(self.owner.id.clone(), self.owner.tenant_id)
    }

    fn approval(&self, call_id: &str) -> Option<TurnApprovalRecord> {
        self.store
            .find_turn_approval_for(&self.scope(), &self.session_id, call_id)
            .expect("find approval")
    }

    fn calls(&self) -> Vec<Value> {
        self.calls
            .lock()
            .expect("tool calls mutex")
            .iter()
            .map(|arguments| Value::Object(arguments.clone()))
            .collect()
    }

    async fn pending(&self) -> (StatusCode, Value) {
        let uri = format!("/v1/sessions/{}/pending-approvals", self.session_id);
        send(&self.app, with_token(request("GET", &uri), &self.token)).await
    }

    async fn submit(&self, call_id: &str, body: &Value) -> (StatusCode, Value) {
        let uri = format!("/v1/sessions/{}/approvals/{call_id}", self.session_id);
        send(&self.app, with_token(post_json(&uri, body), &self.token)).await
    }

    async fn finish_turn(&mut self) -> Value {
        let (status, body) = tokio::time::timeout(Duration::from_secs(5), &mut self.turn_task)
            .await
            .expect("turn must finish")
            .expect("turn task must not panic");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["success"], true, "{body}");
        body["data"].clone()
    }
}

async fn submit_approval(
    app: &Router,
    token: &str,
    session_id: &str,
    tool_call_id: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let uri = format!("/v1/sessions/{session_id}/approvals/{tool_call_id}");
    send(app, with_token(post_json(&uri, body), token)).await
}

/// 创建一个 SQLite 状态 + 需要审批的工具回合，启动后立即返回（不等待审批出现）。
async fn approval_setup(turn_timeout: Duration) -> ApprovalSetup {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = guarded_registry(Arc::clone(&calls));
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_1", "guarded", r#"{"value":"original"}"#),
            3,
            2,
        ),
        text_step("finished after approval"),
    ]));
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout,
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(
        AgentService::new(mock)
            .with_model("approval-model")
            .with_tools(registry),
    );
    let app = app_for(&state);
    let (token, _owner_json) = bootstrap_owner(&app).await;
    let owner = SqliteAuthStore::new(Arc::clone(&store))
        .find_by_identifier(LOCAL_OWNER_EMAIL)
        .expect("local owner must exist after bootstrap");
    let session_id = create_session(&app, &token, "approval recovery").await;
    append_user_message(&app, &token, &session_id, "use the guarded tool").await;
    let turn_uri = format!("/v1/sessions/{session_id}/turns");
    let turn_request = with_token(post_json(&turn_uri, &json!({})), &token);
    let turn_app = app.clone();
    let turn_task = tokio::spawn(async move {
        let response = turn_app.oneshot(turn_request).await.expect("turn request");
        let status = response.status();
        (status, read_json(response).await)
    });
    ApprovalSetup {
        dir,
        store,
        app,
        token,
        owner,
        session_id,
        calls,
        turn_task,
    }
}

async fn wait_for_status(
    setup: &ApprovalSetup,
    call_id: &str,
    expected: &str,
) -> TurnApprovalRecord {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(record) = setup.approval(call_id) {
            if record.status == expected {
                return record;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for approval {call_id} to become {expected}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// 等到 `approval` 运行事件已落库。审批门先同步登记进程内票据、再写 waiting 记录，运行时
/// 随后才发出该事件，因此这里返回时票据与 waiting 记录都必然已就绪，不会在尚未登记的窗口里抢跑。
async fn wait_for_approval_event(setup: &ApprovalSetup) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let events = setup
            .store
            .list_events_after_for(&setup.scope(), &setup.session_id, 0, -1)
            .expect("list stored run events");
        if events.iter().any(|event| event.kind == "approval") {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the persisted approval event"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn create_key(app: &Router, session_token: &str, name: &str, scopes: &[&str]) -> String {
    let (status, body) = send(
        app,
        with_token(
            post_json(
                chiron_gateway::api_keys::API_KEYS_PATH,
                &json!({"name": name, "scopes": scopes}),
            ),
            session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["key"]
        .as_str()
        .expect("plaintext key returned once")
        .to_owned()
}

#[tokio::test]
async fn waiting_approval_is_visible_before_decision_and_survives_refresh_and_store_reopen() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    let waiting = wait_for_status(&setup, "call_1", "waiting_approval").await;
    assert_eq!(waiting.tool_name, "guarded");
    assert_eq!(waiting.arguments, r#"{"value":"original"}"#);
    assert_eq!(
        waiting.recovery_policy,
        chiron_store::APPROVAL_RECOVERY_POLICY_EXPIRE
    );
    assert!(waiting.turn_id.starts_with("turn_"));
    assert!(!waiting.turn_id.is_empty());
    assert!(waiting.decision.is_none());
    assert!(waiting.edited_arguments.is_none());
    assert!(waiting.decided_at.is_none());
    assert!(waiting.finished_at.is_none());
    assert!(
        setup.calls().is_empty(),
        "the guarded tool must not execute before approval"
    );

    // 刷新页面（再次 GET）：真实 waiting 状态。
    let (status, body) = setup.pending().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    let items = body["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["id"], waiting.id);
    assert_eq!(item["turn_id"], waiting.turn_id);
    assert_eq!(item["session_id"], setup.session_id);
    assert_eq!(item["status"], "waiting_approval");
    assert_eq!(item["tool_call_id"], "call_1");
    assert_eq!(item["tool_name"], "guarded");
    assert_eq!(item["arguments"], r#"{"value":"original"}"#);
    assert_eq!(item["recovery_policy"], "expire");
    assert!(item.get("edited_arguments").is_none(), "{item}");
    assert!(item.get("decision").is_none(), "{item}");
    assert!(item.get("decided_at").is_none(), "{item}");
    assert!(item.get("finished_at").is_none(), "{item}");
    assert!(item["expires_at"].as_i64().expect("expires_at") > waiting.created_at);

    // 彻底关闭并重新打开同一数据库（新的 SqliteStore，走幂等迁移但不做启动恢复）：
    // 审批记录仍是 waiting，证明数据真实持久而非进程内缓存。
    let reopened = SqliteStore::open(setup.dir.path().join("chiron.db")).expect("reopen store");
    let listed = reopened
        .list_turn_approvals_for(&setup.scope(), &setup.session_id)
        .expect("list reopened store");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, waiting.id);
    assert_eq!(listed[0].status, "waiting_approval");
    assert_eq!(listed[0].arguments, r#"{"value":"original"}"#);
    assert_eq!(listed[0].tool_name, "guarded");
    drop(reopened);

    // 审批：工具只执行一次，记录进入 completed。
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "approve"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["accepted"], true);
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "completed", "{data}");
    assert_eq!(setup.calls(), vec![json!({"value": "original"})]);
    let record = setup.approval("call_1").expect("record");
    assert_eq!(record.status, "completed");
    assert_eq!(record.decision.as_deref(), Some("approve"));
    assert!(record.decided_at.is_some());
    assert!(record.finished_at.is_some());

    // 已完成的审批不再出现在 pending 列表中。
    let (status, body) = setup.pending().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");
}

#[tokio::test]
async fn approve_reject_edit_persist_and_never_execute_twice() {
    struct Case {
        label: &'static str,
        body: Value,
        expected_decision: &'static str,
        expected_edited: Option<&'static str>,
        expected_calls: Vec<Value>,
    }
    let cases = [
        Case {
            label: "approve",
            body: json!({"decision": "approve", "reason": "looks fine"}),
            expected_decision: "approve",
            expected_edited: None,
            expected_calls: vec![json!({"value": "original"})],
        },
        Case {
            label: "edit",
            body: json!({
                "decision": "edit",
                "arguments": {"value": "edited"},
                "reason": "adjusted"
            }),
            expected_decision: "edit",
            expected_edited: Some(r#"{"value":"edited"}"#),
            expected_calls: vec![json!({"value": "edited"})],
        },
        Case {
            label: "reject",
            body: json!({"decision": "reject", "reason": "no thanks"}),
            expected_decision: "reject",
            expected_edited: None,
            expected_calls: vec![],
        },
    ];
    for case in cases {
        let mut setup = approval_setup(Duration::from_secs(10)).await;
        wait_for_status(&setup, "call_1", "waiting_approval").await;
        let (status, body) = setup.submit("call_1", &case.body).await;
        assert_eq!(status, StatusCode::OK, "{}: {body}", case.label);
        assert_eq!(body["data"]["accepted"], true, "{}", case.label);
        let data = setup.finish_turn().await;
        assert_eq!(data["status"], "completed", "{}: {data}", case.label);
        assert_eq!(setup.calls(), case.expected_calls, "{}", case.label);

        let record = setup.approval("call_1").expect("record");
        assert_eq!(record.status, "completed", "{}", case.label);
        assert_eq!(
            record.decision.as_deref(),
            Some(case.expected_decision),
            "{}",
            case.label
        );
        assert_eq!(
            record.edited_arguments.as_deref(),
            case.expected_edited,
            "{}",
            case.label
        );
        assert_eq!(
            record.arguments, r#"{"value":"original"}"#,
            "{}: original arguments must stay immutable",
            case.label
        );
        assert_eq!(
            record.decision_reason.as_deref(),
            case.body.get("reason").and_then(Value::as_str),
            "{}",
            case.label
        );
        assert!(record.decided_at.is_some(), "{}", case.label);
        assert!(record.finished_at.is_some(), "{}", case.label);

        // 重复提交同一个决定：不再执行、不再改变状态（已消费 -> 404）。
        let (status, body) = setup.submit("call_1", &case.body).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{} repeat: {body}",
            case.label
        );
        assert_eq!(body["code"], "not_found", "{}", case.label);
        assert_eq!(
            setup.calls(),
            case.expected_calls,
            "{}: repeated decision must not execute the tool again",
            case.label
        );
        let after = setup.approval("call_1").expect("record");
        assert_eq!(after.status, "completed", "{}", case.label);
        assert_eq!(
            after.decision.as_deref(),
            Some(case.expected_decision),
            "{}",
            case.label
        );
    }
}

#[tokio::test]
async fn timed_out_approval_expires_and_post_returns_409_without_running_the_tool() {
    let mut setup = approval_setup(Duration::from_millis(300)).await;
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "cancelled", "{data}");
    assert_eq!(data["error"], "turn timed out", "{data}");
    assert!(
        setup.calls().is_empty(),
        "a timed-out approval must never execute the tool"
    );

    let record = setup.approval("call_1").expect("record");
    assert_eq!(record.status, "expired");
    assert!(record.decision.is_none());
    assert!(record.edited_arguments.is_none());
    assert!(record.decided_at.is_none());
    assert!(record.finished_at.is_some());
    assert_eq!(
        record.recovery_reason.as_deref(),
        Some(APPROVAL_EXPIRED_WAIT_REASON)
    );

    // GET 返回真实 expired 状态，供 UI 显示“已过期/需重新发起”。
    let (status, body) = setup.pending().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["status"], "expired");
    assert_eq!(body["data"]["items"][0]["tool_call_id"], "call_1");
    assert_eq!(
        body["data"]["items"][0]["recovery_reason"],
        APPROVAL_EXPIRED_WAIT_REASON
    );

    // 过期后审批端点返回 409 稳定 code，不交付决定、不执行工具。
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "approve"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        json!({
            "success": false,
            "code": "approval_expired",
            "error": EXPIRED_MESSAGE,
            "message": EXPIRED_MESSAGE,
        })
    );
    assert!(setup.calls().is_empty());
    let after = setup.approval("call_1").expect("record");
    assert_eq!(after.status, "expired");
    assert!(after.decision.is_none());
    assert!(after.decided_at.is_none());
}

#[tokio::test]
async fn restart_expires_leftover_waiting_and_running_approvals_and_blocks_decisions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");

    // 第一次“进程”：创建 owner/会话，并留下一个 running 回合与两条审批（waiting + running）。
    let first_state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let first_app = app_for(&first_state);
    let (token, _owner_json) = bootstrap_owner(&first_app).await;
    let owner = SqliteAuthStore::new(Arc::clone(&store))
        .find_by_identifier(LOCAL_OWNER_EMAIL)
        .expect("owner");
    let scope = SessionScope::new(owner.id.clone(), owner.tenant_id);
    let session_id = create_session(&first_app, &token, "restart recovery").await;
    append_user_message(&first_app, &token, &session_id, "wait for approval").await;
    let now = chiron_store::now_ms();
    let turn_id = "turn_leftover".to_owned();
    store
        .create_turn_for(&scope, &session_id, NewTurn::new().with_id(turn_id.clone()))
        .expect("leftover turn");
    store
        .create_turn_approval_for(
            &scope,
            NewTurnApproval::new(
                &turn_id,
                &session_id,
                "call_waiting",
                "guarded",
                r#"{"value":"waiting"}"#,
                now + 60_000,
            ),
        )
        .expect("waiting approval");
    store
        .create_turn_approval_for(
            &scope,
            NewTurnApproval::new(
                &turn_id,
                &session_id,
                "call_running",
                "guarded",
                r#"{"value":"running"}"#,
                now + 60_000,
            ),
        )
        .expect("running approval");
    let ApprovalDecisionOutcome::Decided(claimed) = store
        .decide_turn_approval_for(
            &scope,
            &session_id,
            "call_running",
            "approve",
            None,
            Some("approved before crash"),
        )
        .expect("claim running approval")
    else {
        panic!("approve must be accepted");
    };
    assert_eq!(claimed.status, "running");
    drop(first_app);
    drop(first_state);

    // 第二次“启动”：同一个数据库重新构造 AppState，启动恢复在事务内把遗留回合与审批收敛。
    let calls = Arc::new(Mutex::new(Vec::new()));
    let restarted = AppState::with_sqlite_store(Config::default(), Arc::clone(&store)).with_agent(
        AgentService::new(Arc::new(MockProvider::new(Vec::<MockStep>::new())))
            .with_tools(guarded_registry(Arc::clone(&calls))),
    );
    let app = app_for(&restarted);
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert_eq!(turns[0].error.as_deref(), Some(TURN_RECOVERY_REASON));
    for call in ["call_waiting", "call_running"] {
        let record = store
            .find_turn_approval_for(&scope, &session_id, call)
            .expect("find")
            .expect("record");
        assert_eq!(record.status, "expired", "{call}");
        assert_eq!(
            record.recovery_reason.as_deref(),
            Some(TURN_RECOVERY_REASON),
            "{call}"
        );
        assert!(record.finished_at.is_some(), "{call}");
    }

    // GET 返回真实 expired 状态及 tool_call 信息。
    let uri = format!("/v1/sessions/{session_id}/pending-approvals");
    let (status, body) = send(&app, with_token(request("GET", &uri), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");
    let items = body["data"]["items"].as_array().expect("items");
    assert!(
        items.iter().all(|item| item["status"] == "expired"),
        "{body}"
    );
    let waiting_item = items
        .iter()
        .find(|item| item["tool_call_id"] == "call_waiting")
        .expect("waiting item");
    assert_eq!(waiting_item["tool_name"], "guarded");
    assert_eq!(waiting_item["arguments"], r#"{"value":"waiting"}"#);
    assert_eq!(waiting_item["recovery_reason"], TURN_RECOVERY_REASON);

    // 重启后的过期审批：审批端点 409 approval_expired，不执行工具、不改变状态。
    for call in ["call_waiting", "call_running"] {
        let (status, body) = submit_approval(
            &app,
            &token,
            &session_id,
            call,
            &json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{call}: {body}");
        assert_eq!(body["code"], "approval_expired", "{call}");
        assert_eq!(body["success"], false, "{call}");
        let record = store
            .find_turn_approval_for(&scope, &session_id, call)
            .expect("find")
            .expect("record");
        assert_eq!(record.status, "expired", "{call}");
    }
    let running_record = store
        .find_turn_approval_for(&scope, &session_id, "call_running")
        .expect("find")
        .expect("record");
    assert_eq!(
        running_record.decision.as_deref(),
        Some("approve"),
        "the pre-crash decision is preserved as history but never replayed"
    );
    assert!(
        calls.lock().expect("calls").is_empty(),
        "restart must never replay an old tool call"
    );
}

#[tokio::test]
async fn cancelled_turn_marks_waiting_approval_cancelled_and_invalidates_the_ticket() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    wait_for_status(&setup, "call_1", "waiting_approval").await;
    let cancel_uri = format!("/v1/sessions/{}/cancel", setup.session_id);
    let (status, body) = send(
        &setup.app,
        with_token(post_json(&cancel_uri, &json!({})), &setup.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "cancelled", "{data}");
    assert!(setup.calls().is_empty());

    let record = setup.approval("call_1").expect("record");
    assert_eq!(record.status, "cancelled");
    assert!(record.decision.is_none());
    assert!(record.decided_at.is_none());
    assert!(record.finished_at.is_some());

    // 取消的审批不进入 pending 列表；再次提交决定保持旧的 404 语义（不是 409）。
    let (status, body) = setup.pending().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "approve"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
    assert!(setup.calls().is_empty());
}

#[tokio::test]
async fn pending_approvals_and_decisions_are_scoped_and_api_key_scopes_hold() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    wait_for_status(&setup, "call_1", "waiting_approval").await;
    let auth = SqliteAuthStore::new(Arc::clone(&setup.store));

    // 同租户其他用户（member）。
    let mut bob_new = NewUser::with_password("bob-approval@example.test", "bob-pass");
    bob_new.role = "member".to_owned();
    let bob = auth.create_user(bob_new).expect("create bob");
    let bob_token = auth.try_issue_token(&bob).expect("issue bob token");
    assert_eq!(bob.tenant_id, setup.owner.tenant_id);

    // 同一用户 id 不可跨租户复用，这里用另一个邮箱创建租户 2 用户。
    setup
        .store
        .create_user(
            chiron_store::NewUser::new("carol-approval@example.test", "")
                .with_name("Carol")
                .with_tenant_id(2),
        )
        .expect("create carol");
    let carol = auth
        .find_by_identifier("carol-approval@example.test")
        .expect("carol");
    assert_eq!(carol.tenant_id, 2);
    let carol_token = auth.try_issue_token(&carol).expect("issue carol token");

    // 同租户只读角色。
    let mut readonly_new =
        NewUser::with_password("readonly-approval@example.test", "readonly-pass");
    readonly_new.role = "readonly".to_owned();
    let readonly = auth.create_user(readonly_new).expect("create readonly");
    let readonly_token = auth
        .try_issue_token(&readonly)
        .expect("issue readonly token");

    let uri = format!("/v1/sessions/{}/pending-approvals", setup.session_id);
    // 未认证 / 无效令牌 -> 401；只读角色虽有 chat:read，但会话属于他人 -> 404。
    let (status, body) = send(&setup.app, request("GET", &uri)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = send(
        &setup.app,
        with_token(request("GET", &uri), "chiron_not-a-real-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = send(
        &setup.app,
        with_token(request("GET", &uri), &readonly_token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");

    // 同租户他人 / 其他租户 / 不存在的会话：统一 404，不泄漏审批是否存在。
    for (label, token, target_uri) in [
        ("same tenant other user", bob_token.as_str(), uri.as_str()),
        ("other tenant", carol_token.as_str(), uri.as_str()),
        (
            "missing session",
            setup.token.as_str(),
            "/v1/sessions/sess_missing/pending-approvals",
        ),
    ] {
        let (status, body) = send(&setup.app, with_token(request("GET", target_uri), token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert_eq!(body["code"], "not_found", "{label}");
    }

    // 跨用户/跨租户提交决定：404，且不消费当前用户的票据。
    for (label, token) in [
        ("same tenant other user", bob_token.as_str()),
        ("other tenant", carol_token.as_str()),
    ] {
        let (status, body) = submit_approval(
            &setup.app,
            token,
            &setup.session_id,
            "call_1",
            &json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
    }
    assert!(
        !setup.turn_task.is_finished(),
        "scope failures must not consume the pending approval"
    );
    assert!(setup.calls().is_empty());

    // API Key：chat:read 可读；决定还需要 chat:write + tools:execute。
    let read_only_key = create_key(&setup.app, &setup.token, "read only", &["chat:read"]).await;
    let read_write_key = create_key(
        &setup.app,
        &setup.token,
        "read write",
        &["chat:read", "chat:write"],
    )
    .await;
    let tools_key = create_key(
        &setup.app,
        &setup.token,
        "tools",
        &["chat:read", "chat:write", "tools:execute"],
    )
    .await;

    let (status, body) = send(&setup.app, with_token(request("GET", &uri), &read_only_key)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    for (label, key) in [
        ("chat:read key", read_only_key.as_str()),
        ("chat:read+chat:write key", read_write_key.as_str()),
    ] {
        let (status, body) = submit_approval(
            &setup.app,
            key,
            &setup.session_id,
            "call_1",
            &json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_eq!(body["code"], "forbidden", "{label}");
    }
    assert!(setup.calls().is_empty());

    // 另一个用户的 tools key 仍不能读取或决定本会话的审批。
    let bob_key = create_key(
        &setup.app,
        &bob_token,
        "bob tools",
        &["chat:read", "chat:write", "tools:execute"],
    )
    .await;
    let (status, body) = send(&setup.app, with_token(request("GET", &uri), &bob_key)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = submit_approval(
        &setup.app,
        &bob_key,
        &setup.session_id,
        "call_1",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(setup.calls().is_empty());

    // 当前用户自己的 tools key 可以决定，工具只执行一次。
    let (status, body) = submit_approval(
        &setup.app,
        &tools_key,
        &setup.session_id,
        "call_1",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "completed", "{data}");
    assert_eq!(setup.calls(), vec![json!({"value": "original"})]);
}

/// 失配窗口回归：reject 已经把 SQLite 写成 `completed`、但还没来得及把拒绝交付给内存票据时，
/// 迟到的 approve 看到 store `NotFound`。此时绝不能再回退批准内存票据（旧缺陷会先交付 approve，
/// 造成“持久拒绝但工具已执行”），也不能因此消费/丢弃这张仍在等待的票据。
#[tokio::test]
async fn persisted_reject_blocks_a_later_approve_before_ticket_delivery() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    wait_for_status(&setup, "call_1", "waiting_approval").await;
    wait_for_approval_event(&setup).await;

    // 只消费 store（不经过路由），停在“reject 已持久化、拒绝尚未交付票据”的窗口。
    let ApprovalDecisionOutcome::Decided(rejected) = setup
        .store
        .decide_turn_approval_for(
            &setup.scope(),
            &setup.session_id,
            "call_1",
            "reject",
            None,
            Some("denied"),
        )
        .expect("persisted reject")
    else {
        panic!("the waiting record must accept the reject");
    };
    assert_eq!(rejected.status, "completed");

    // 并发的 approve 看到非 waiting 的终态：404，且不得走内存票据回退。
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "approve"}))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "store NotFound must never fall back to the in-memory ticket: {body}"
    );
    assert_eq!(body["code"], "not_found", "{body}");

    // 若票据被错误批准，内存中的工具会立刻执行并结束回合；给足时间后仍应保持悬挂。
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !setup.turn_task.is_finished(),
        "the pending memory ticket must not be approved while the store record is rejected"
    );
    assert!(
        setup.calls().is_empty(),
        "a persisted reject must never execute the tool"
    );

    // 重复 reject 同样按 NotFound 处理，不改变已终态记录、不再次交付。
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "reject", "reason": "again"}))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let after = setup.approval("call_1").expect("record");
    assert_eq!(after.status, "completed");
    assert_eq!(after.decision.as_deref(), Some("reject"));
    assert_eq!(after.decision_reason.as_deref(), Some("denied"));

    // 收尾：取消仍在等待的回合，工具从未执行，持久终态保持 reject/completed。
    let cancel_uri = format!("/v1/sessions/{}/cancel", setup.session_id);
    let (status, body) = send(
        &setup.app,
        with_token(post_json(&cancel_uri, &json!({})), &setup.token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "cancelled", "{data}");
    assert!(setup.calls().is_empty());
    let after_cancel = setup.approval("call_1").expect("record");
    assert_eq!(after_cancel.status, "completed");
    assert_eq!(after_cancel.decision.as_deref(), Some("reject"));
}

/// 并发 reject 与 approve 由 store 的 IMMEDIATE 事务裁决：最多/恰好一个决定被接受并交付，
/// 持久记录只对应胜出的那个决定；reject 胜出时工具绝不执行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_reject_and_approve_deliver_at_most_one_decision() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    wait_for_status(&setup, "call_1", "waiting_approval").await;
    wait_for_approval_event(&setup).await;

    let (approve_result, reject_result) = {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let spawn_decision = |decision: &'static str| {
            let app = setup.app.clone();
            let token = setup.token.clone();
            let session_id = setup.session_id.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                submit_approval(
                    &app,
                    &token,
                    &session_id,
                    "call_1",
                    &json!({"decision": decision}),
                )
                .await
            })
        };
        let approve_task = spawn_decision("approve");
        let reject_task = spawn_decision("reject");
        let (approve_result, reject_result) = tokio::join!(approve_task, reject_task);
        (
            approve_result.expect("approve task must not panic"),
            reject_result.expect("reject task must not panic"),
        )
    };

    let results = [("approve", approve_result), ("reject", reject_result)];
    let mut accepted = Vec::new();
    for (decision, (status, body)) in &results {
        if *status == StatusCode::OK {
            assert_eq!(body["data"]["accepted"], true, "{decision}: {body}");
            accepted.push(*decision);
        } else {
            assert_eq!(*status, StatusCode::NOT_FOUND, "{decision}: {body}");
            assert_eq!(body["code"], "not_found", "{decision}: {body}");
        }
    }
    assert_eq!(
        accepted.len(),
        1,
        "exactly one concurrent decision may be accepted: {results:?}"
    );
    let winner = accepted[0];

    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "completed", "{data}");
    let record = setup.approval("call_1").expect("record");
    assert_eq!(record.status, "completed");
    assert_eq!(
        record.decision.as_deref(),
        Some(winner),
        "the persisted decision must match the only accepted request"
    );
    match winner {
        "approve" => assert_eq!(setup.calls(), vec![json!({"value": "original"})]),
        "reject" => assert!(
            setup.calls().is_empty(),
            "a persisted reject must never be overridden by a concurrent approve"
        ),
        other => panic!("unexpected winning decision: {other}"),
    }
}

/// 并发决定与“先在内存登记票据、再落 waiting 记录”的窗口竞争：落库前到达的决定只能是
/// 404（不消费票据、不执行工具），落库后重试必定成功交付；已持久化的决定不会落在无人
/// 决定的悬挂票据上，工具也绝不执行两次。多个决定同时到达时由 store 裁决，至多一个被接受。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decisions_racing_approval_registration_never_leave_an_orphaned_ticket() {
    for attempt in 0..3 {
        let mut setup = approval_setup(Duration::from_secs(20)).await;
        let decisions = ["approve", "reject", "approve", "reject"];
        let barrier = Arc::new(tokio::sync::Barrier::new(decisions.len()));
        let mut tasks = Vec::new();
        for decision in decisions {
            let app = setup.app.clone();
            let token = setup.token.clone();
            let session_id = setup.session_id.clone();
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let result = submit_approval(
                    &app,
                    &token,
                    &session_id,
                    "call_1",
                    &json!({"decision": decision}),
                )
                .await;
                (decision, result)
            }));
        }

        let mut accepted = Vec::new();
        for task in tasks {
            let (decision, (status, body)) = task.await.expect("decision task must not panic");
            match status {
                StatusCode::OK => {
                    assert_eq!(
                        body["data"]["accepted"], true,
                        "attempt {attempt} ({decision}): {body}"
                    );
                    accepted.push(decision);
                }
                StatusCode::NOT_FOUND => {
                    assert_eq!(
                        body["code"], "not_found",
                        "attempt {attempt} ({decision}): {body}"
                    );
                }
                other => panic!(
                    "attempt {attempt} ({decision}): unexpected decision status {other}: {body}"
                ),
            }
        }
        assert!(
            accepted.len() <= 1,
            "attempt {attempt}: at most one concurrent decision may be accepted: {accepted:?}"
        );

        if accepted.is_empty() {
            // 所有决定都在 waiting 落库前到达：票据必须仍然登记着并可被再次决定；等记录
            // 出现后重试 approve 必须成功交付（旧实现会因记录被提前消费/放弃而永久失败）。
            wait_for_status(&setup, "call_1", "waiting_approval").await;
            let (status, body) = setup
                .submit("call_1", &json!({"decision": "approve"}))
                .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "attempt {attempt}: retrying after the waiting record persisted must be accepted: {body}"
            );
            assert_eq!(body["data"]["accepted"], true, "attempt {attempt}: {body}");
            accepted.push("approve");
        }

        let data = setup.finish_turn().await;
        assert_eq!(
            data["status"], "completed",
            "attempt {attempt}: the turn must finish after the accepted decision: {data}"
        );
        let record = setup.approval("call_1").expect("record");
        assert_eq!(record.status, "completed", "attempt {attempt}");
        assert_eq!(
            record.decision.as_deref(),
            Some(accepted[0]),
            "attempt {attempt}: the persisted decision must be the only accepted one"
        );
        match accepted[0] {
            "approve" => assert_eq!(
                setup.calls(),
                vec![json!({"value": "original"})],
                "attempt {attempt}: the approved tool must execute exactly once"
            ),
            "reject" => assert!(
                setup.calls().is_empty(),
                "attempt {attempt}: a persisted reject must never execute the tool"
            ),
            other => panic!("unexpected accepted decision: {other}"),
        }
    }
}

/// store 已将记录置为 `expired`（此处模拟交付前的失配窗口）：approve 返回 409，并且仍在
/// 等待的内存票据被撤销，运行时按 fail-closed 结束，工具绝不执行。
#[tokio::test]
async fn store_expired_record_discards_the_pending_ticket_without_executing() {
    let mut setup = approval_setup(Duration::from_secs(10)).await;
    wait_for_status(&setup, "call_1", "waiting_approval").await;
    wait_for_approval_event(&setup).await;

    assert!(
        setup
            .store
            .abandon_turn_approval_for(
                &setup.scope(),
                &setup.session_id,
                "call_1",
                "expired before decision"
            )
            .expect("expire persisted approval"),
        "the waiting record must be expired"
    );
    let (status, body) = setup
        .submit("call_1", &json!({"decision": "approve"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "approval_expired", "{body}");

    // 内存票据被丢弃后，等待中的 runtime 收到关闭错误，工具不会执行，回合可正常收尾。
    let data = setup.finish_turn().await;
    assert_eq!(data["status"], "completed", "{data}");
    assert!(
        setup.calls().is_empty(),
        "an expired approval must never execute the tool"
    );
    let record = setup.approval("call_1").expect("record");
    assert_eq!(record.status, "expired");
    assert!(record.decision.is_none());
    assert!(record.decided_at.is_none());
}
