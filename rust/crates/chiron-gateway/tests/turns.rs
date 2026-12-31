//! Agent 回合集成测试：MockProvider + 临时 SQLite，不访问网络。
//!
//! 覆盖：成功回合的消息/回合/事件落库与响应形状、Provider 失败与流中断的软失败与脱敏、
//! 请求校验与 503、认证/授权与跨用户/租户隔离、EventBus 作用域、重启持久化、回合超时取消。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::{
    EDIT_FILE_TOOL, LIST_FILES_TOOL, READ_FILE_TOOL, SEARCH_FILES_TOOL, WRITE_FILE_TOOL, Workspace,
    tool_registry as workspace_tool_registry,
};
use chiron_engine::{
    MockProvider, MockStep, Provider, ProviderError, ProviderEvent, ProviderFuture,
    ProviderMessage, ProviderRequest, ProviderStream, Tool, ToolCall, ToolDefinition, ToolError,
    ToolFuture, ToolRegistry, Usage,
};
use chiron_gateway::auth::{AuthStore, AuthUser, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_TURN_CONFLICT, ERROR_MESSAGE_TURN_CONFLICT, LOCAL_OWNER_EMAIL,
    SSE_READY_DATA, TURN_RECOVERY_REASON,
};
use chiron_gateway::events::{EventScope, EventSubscription, EventTryRecvError, ScopedEvent};
use chiron_gateway::router::router;
use chiron_gateway::session::{
    AgentMessageRecord, AgentMessageRole, MessageList, MessageOutcome, MessageRecord, NewSession,
    SessionPage, SessionRecord, SessionStore, TurnFinish, TurnTerminalStatus,
};
use chiron_gateway::{AgentService, AppState, SqliteAuthStore, SqliteSessionStore};
use chiron_store::{
    NewMessage as StoreNewMessage, NewTurn as StoreNewTurn, NewUser as StoreNewUser, SessionScope,
    SqliteStore, TurnOutcome as StoreTurnOutcome, TurnStatus as StoreTurnStatus,
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, oneshot};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";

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

fn post_raw_json(uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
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

fn sorted_keys(value: &Value) -> Vec<&str> {
    let mut keys = value
        .as_object()
        .expect("message object")
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys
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

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) -> Value {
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
    body["data"].clone()
}

async fn run_turn(
    app: &Router,
    token: &str,
    session_id: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let uri = format!("/v1/sessions/{session_id}/turns");
    let request = match body {
        Some(value) => post_json(&uri, &value),
        None => request("POST", &uri),
    };
    send(app, with_token(request, token)).await
}

async fn turns_ok(app: &Router, token: &str, session_id: &str) -> Value {
    let (status, body) = run_turn(app, token, session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    body["data"].clone()
}

fn text_step(text: &str, input_tokens: u64, output_tokens: u64) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens,
                output_tokens,
            },
        },
    ])
}

fn sqlite_state(
    agent: Option<AgentService>,
    turn_timeout: Duration,
) -> (tempfile::TempDir, Arc<SqliteStore>, AppState) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary sqlite store"),
    );
    store.migrate().expect("migrate temporary sqlite store");
    let mut state = AppState::with_sqlite_store(
        Config {
            turn_timeout,
            ..Config::default()
        },
        Arc::clone(&store),
    );
    if let Some(agent) = agent {
        state = state.with_agent(agent);
    }
    (dir, store, state)
}

fn auth_store(store: &Arc<SqliteStore>) -> SqliteAuthStore {
    SqliteAuthStore::new(Arc::clone(store))
}

fn owner_user(store: &Arc<SqliteStore>) -> AuthUser {
    auth_store(store)
        .find_by_identifier(LOCAL_OWNER_EMAIL)
        .expect("local owner must exist after bootstrap")
}

fn seed_password_user(
    store: &Arc<SqliteStore>,
    email: &str,
    password: &str,
    role: &str,
) -> (AuthUser, String) {
    let auth = auth_store(store);
    let mut new_user = NewUser::with_password(email, password);
    new_user.role = role.to_owned();
    let user = auth.create_user(new_user).expect("create seeded user");
    let token = auth.try_issue_token(&user).expect("issue seeded token");
    (user, token)
}

fn seed_tenant_user(store: &Arc<SqliteStore>, email: &str, tenant_id: i64) -> (AuthUser, String) {
    let auth = auth_store(store);
    store
        .create_user(
            StoreNewUser::new(email, "")
                .with_name("Tenant User")
                .with_tenant_id(tenant_id),
        )
        .expect("create tenant user");
    let user = auth
        .find_by_identifier(email)
        .expect("tenant user must be findable");
    assert_eq!(user.tenant_id, tenant_id);
    let token = auth.try_issue_token(&user).expect("issue tenant token");
    (user, token)
}

fn stored_events(
    store: &SqliteStore,
    scope: &SessionScope,
    session_id: &str,
) -> Vec<chiron_store::RunEvent> {
    store
        .list_events_after_for(scope, session_id, 0, -1)
        .expect("list stored run events")
}

/// 等待一条已发布事件；用超时兜底失败，不靠 sleep 猜测时序。
async fn next_published_event(subscription: &mut EventSubscription) -> ScopedEvent {
    tokio::time::timeout(Duration::from_secs(2), subscription.recv())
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
        let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("timed out waiting for an SSE frame")
            .expect("SSE stream ended before the expected frame")
            .expect("SSE body chunk must be readable");
        let text = String::from_utf8(chunk.to_vec()).expect("SSE chunk must be utf-8");
        buffer.push_str(&text.replace("\r\n", "\n"));
    }
}

/// 先发第一段文本，随后等待测试通过 oneshot 放行 gate，再发第二段文本与 `Finished`。
struct GatedProvider {
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl GatedProvider {
    fn new(gate: oneshot::Receiver<()>) -> Self {
        Self {
            gate: Mutex::new(Some(gate)),
        }
    }
}

impl Provider for GatedProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        let gate = self
            .gate
            .lock()
            .expect("gate mutex must not be poisoned")
            .take()
            .expect("gated provider must only be called once");
        Box::pin(async move {
            let stream = futures_util::stream::unfold(
                (Some(gate), 0u8),
                |(mut gate, stage): (Option<oneshot::Receiver<()>>, u8)| async move {
                    match stage {
                        0 => Some((ProviderEvent::TextDelta("first ".to_owned()), (gate, 1))),
                        1 => {
                            let _ = gate.as_mut().expect("gate receiver").await;
                            Some((ProviderEvent::TextDelta("second".to_owned()), (None, 2)))
                        }
                        2 => Some((
                            ProviderEvent::Finished {
                                finish_reason: Some("stop".to_owned()),
                                usage: Usage {
                                    input_tokens: 4,
                                    output_tokens: 2,
                                },
                            },
                            (None, 3),
                        )),
                        _ => None,
                    }
                },
            );
            Ok(Box::pin(stream) as ProviderStream)
        })
    }
}

/// 发出第一段文本后永远挂起的 Provider：验证事件存储失败会取消仍在运行的 runtime。
struct FirstDeltaThenPendingProvider;

impl Provider for FirstDeltaThenPendingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        Box::pin(async {
            let first = futures_util::stream::iter([ProviderEvent::TextDelta("first ".to_owned())]);
            let pending = futures_util::stream::pending::<ProviderEvent>();
            Ok(Box::pin(first.chain(pending)) as ProviderStream)
        })
    }
}

/// 委托 SQLite 会话存储，但在第 N 次运行事件落库时返回不可用。
struct FailingEventStore {
    inner: SqliteSessionStore,
    fail_on_append: usize,
    appends: AtomicUsize,
}

impl SessionStore for FailingEventStore {
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage {
        self.inner.list(user, limit, offset)
    }

    fn try_list(&self, user: &AuthUser, limit: usize, offset: usize) -> Option<SessionPage> {
        self.inner.try_list(user, limit, offset)
    }

    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord {
        self.inner.create(user, input)
    }

    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        self.inner.try_create(user, input)
    }

    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord> {
        self.inner.get(user, id)
    }

    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord> {
        self.inner.rename(user, id, title)
    }

    fn delete(&self, user: &AuthUser, id: &str) -> bool {
        self.inner.delete(user, id)
    }

    fn try_list_messages(&self, user: &AuthUser, session_id: &str) -> MessageOutcome<MessageList> {
        self.inner.try_list_messages(user, session_id)
    }

    fn try_append_user_message(
        &self,
        user: &AuthUser,
        session_id: &str,
        content: &str,
    ) -> MessageOutcome<MessageRecord> {
        self.inner
            .try_append_user_message(user, session_id, content)
    }

    fn try_append_agent_message(
        &self,
        user: &AuthUser,
        session_id: &str,
        role: AgentMessageRole,
        content: &str,
    ) -> MessageOutcome<MessageRecord> {
        self.inner
            .try_append_agent_message(user, session_id, role, content)
    }

    fn try_create_turn(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        model: Option<&str>,
    ) -> MessageOutcome<()> {
        self.inner.try_create_turn(user, session_id, turn_id, model)
    }

    fn try_finish_turn(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        finish: &TurnFinish<'_>,
    ) -> MessageOutcome<()> {
        self.inner
            .try_finish_turn(user, session_id, turn_id, finish)
    }

    fn try_append_run_event(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        kind: &str,
        payload: &str,
    ) -> MessageOutcome<()> {
        let attempt = self.appends.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt == self.fail_on_append {
            MessageOutcome::Unavailable
        } else {
            self.inner
                .try_append_run_event(user, session_id, turn_id, kind, payload)
        }
    }
}

#[tokio::test]
async fn turn_runs_mock_provider_and_persists_only_new_messages() {
    let mock = Arc::new(MockProvider::new(vec![text_step("Hello, world", 11, 7)]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("mock-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    assert_eq!(owner.id, owner_id);
    assert_eq!(owner.tenant_id, owner_tenant);

    let session_id = create_session(&app, &token, "turn test").await;
    let first = append_user_message(&app, &token, &session_id, "first question").await;
    assert_eq!(first["seq"], 1);
    let scope = SessionScope::new(&owner_id, owner_tenant);
    // 预置一条历史 assistant 消息：它属于 Provider 上下文，但不能出现在本回合响应里。
    store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("assistant", "earlier answer"),
        )
        .expect("seed earlier assistant message");
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let data = turns_ok(&app, &token, &session_id).await;

    let turn_id = data["turn_id"].as_str().expect("turn id").to_owned();
    assert!(
        turn_id.starts_with("turn_"),
        "unexpected turn id: {turn_id}"
    );
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], 11);
    assert_eq!(data["output_tokens"], 7);
    assert!(data["error"].is_null());
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(
        messages.len(),
        1,
        "only newly generated messages are returned"
    );
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "Hello, world");
    assert_eq!(messages[0]["session_id"], session_id);
    assert_eq!(messages[0]["seq"], 3);
    let created_at = messages[0]["created_at"].as_str().expect("created_at");
    assert!(
        created_at.ends_with('Z'),
        "created_at must be UTC: {created_at}"
    );
    assert_eq!(created_at.len(), 20);

    // 再次 list_messages 能看到落库的新 assistant 消息。
    let (status, list) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = list["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 3);
    assert_eq!(items[2]["role"], "assistant");
    assert_eq!(items[2]["content"], "Hello, world");
    assert_eq!(
        items[2]["id"],
        messages[0]["id"].as_str().unwrap().to_owned()
    );

    // Provider 只收到映射后的历史，且本轮没有注册任何工具。
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![
            ProviderMessage::User("first question".to_owned()),
            ProviderMessage::Assistant {
                content: "earlier answer".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
    assert!(requests[0].tools.is_empty());

    // 回合落库：终态、用量、模型与结束时间。
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, turn_id);
    assert_eq!(turns[0].status, StoreTurnStatus::Completed);
    assert_eq!(turns[0].error, None);
    assert_eq!(turns[0].model.as_deref(), Some("mock-model"));
    assert_eq!(turns[0].input_tokens, Some(11));
    assert_eq!(turns[0].output_tokens, Some(7));
    assert!(turns[0].finished_at.is_some());

    // 运行事件：kind = 事件类型，payload = 完整事件 JSON；顺序与事件总线负载一致。
    let events = stored_events(&store, &scope, &session_id);
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, vec!["text", "usage", "done"]);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.turn_id.as_deref(), Some(turn_id.as_str()));
        let payload: Value = serde_json::from_str(&event.payload).expect("event payload json");
        assert_eq!(payload["type"], event.kind);
        assert_eq!(payload["seq"], index as u64 + 1);
        assert_eq!(payload["id"], format!("{turn_id}:{}", index + 1));
    }

    let mut published = Vec::new();
    loop {
        match subscription.try_recv() {
            Ok(event) => {
                assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
                published.push(event.payload().to_owned());
            }
            Err(EventTryRecvError::Empty) => break,
            Err(error) => panic!("unexpected subscription state: {error:?}"),
        }
    }
    assert_eq!(
        published,
        events
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn provider_failures_are_persisted_as_failed_turns_with_redacted_errors() {
    let mock = Arc::new(MockProvider::new(vec![
        Err(ProviderError::new(
            "upstream rejected registered-plain-secret and sk-test-supersecret-123456 with Bearer leaked.token",
        )),
        Ok(vec![ProviderEvent::TextDelta(
            "partial before the stream broke".to_owned(),
        )]),
        text_step("recovered", 3, 2),
    ]));
    let agent = AgentService::new(mock.clone())
        .with_model("mock-model")
        .with_redacted_secret("registered-plain-secret");
    let (_dir, store, state) = sqlite_state(Some(agent), Duration::from_secs(5));
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let session_id = create_session(&app, &token, "failure test").await;
    append_user_message(&app, &token, &session_id, "please fail").await;

    // 1) 建流失败：200 + failed，错误脱敏，不产生 assistant 消息。
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let first = body["data"].clone();
    assert_eq!(first["status"], "failed");
    assert_eq!(first["input_tokens"], 0);
    assert_eq!(first["output_tokens"], 0);
    let error = first["error"]
        .as_str()
        .expect("failed turn must carry an error");
    for secret in [
        "registered-plain-secret",
        "sk-test-supersecret-123456",
        "leaked.token",
    ] {
        assert!(!error.contains(secret), "error leaked {secret}: {error}");
    }
    assert!(
        error.contains("[REDACTED]"),
        "error must show redaction: {error}"
    );
    assert!(first["messages"].as_array().expect("messages").is_empty());
    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user");

    // 2) 流中断（只有 TextDelta、没有 Finished）：仍为 200 + failed；半截 assistant 文本
    //    不落成消息，但保留在 text 运行事件里。
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let second = body["data"].clone();
    assert_eq!(second["status"], "failed");
    assert!(second["messages"].as_array().expect("messages").is_empty());
    assert!(
        second["error"]
            .as_str()
            .expect("error")
            .contains("finish event")
    );
    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(
        messages.len(),
        1,
        "interrupted stream must not add an assistant message"
    );

    // 3) 失败不粘滞：后续调用可以成功，历史里仍只有 user 消息。
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let third = body["data"].clone();
    assert_eq!(third["status"], "completed");
    assert_eq!(third["input_tokens"], 3);
    assert_eq!(third["output_tokens"], 2);
    assert!(third["error"].is_null());
    let replies = third["messages"].as_array().expect("messages");
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["role"], "assistant");
    assert_eq!(replies[0]["content"], "recovered");

    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert!(turns[0].finished_at.is_some());
    assert_eq!(turns[0].error.as_deref(), first["error"].as_str());
    assert_eq!(turns[1].status, StoreTurnStatus::Failed);
    assert!(turns[1].finished_at.is_some());
    assert_eq!(turns[2].status, StoreTurnStatus::Completed);
    assert_eq!(turns[2].error, None);

    // 落库事件（含 error 事件）同样不含任何密钥。
    let events = stored_events(&store, &scope, &session_id);
    let serialized = events
        .iter()
        .map(|event| event.payload.clone())
        .collect::<Vec<_>>()
        .join("\n");
    for secret in [
        "registered-plain-secret",
        "sk-test-supersecret-123456",
        "leaked.token",
    ] {
        assert!(
            !serialized.contains(secret),
            "persisted run event leaked {secret}"
        );
    }
    let first_turn_events: Vec<_> = events
        .iter()
        .filter(|event| event.turn_id.as_deref() == first["turn_id"].as_str())
        .collect();
    assert_eq!(first_turn_events.len(), 1);
    assert_eq!(first_turn_events[0].kind, "error");
    let second_turn_events: Vec<_> = events
        .iter()
        .filter(|event| event.turn_id.as_deref() == second["turn_id"].as_str())
        .collect();
    let second_kinds: Vec<&str> = second_turn_events
        .iter()
        .map(|event| event.kind.as_str())
        .collect();
    assert_eq!(second_kinds, vec!["text", "error"]);
    assert!(
        second_turn_events[0]
            .payload
            .contains("partial before the stream broke"),
        "partial text must still be recorded as a run event"
    );
    let error_event: Value =
        serde_json::from_str(&second_turn_events[1].payload).expect("error event json");
    assert_eq!(error_event["type"], "error");
    assert!(
        error_event["data"]["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "error event must carry a message"
    );

    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant"]
    );
    assert_eq!(messages[1].content, "recovered");
    assert_eq!(mock.recorded_requests().len(), 3);
}

#[tokio::test]
async fn turns_validate_the_body_user_message_and_provider_availability() {
    // 无 Provider：空会话先报 400（没有 user 消息），加上 user 消息后报 503。
    let (_dir, _store, state) = sqlite_state(None, Duration::from_secs(5));
    let app = app_for(&state);
    let (token, _owner) = bootstrap_owner(&app).await;
    let session_id = create_session(&app, &token, "no provider").await;
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "bad_request");
    assert_eq!(body["message"], "session has no user message");
    append_user_message(&app, &token, &session_id, "hello").await;
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], "service_unavailable");
    assert_eq!(body["error"], "agent service is not configured");
    assert_eq!(body["message"], body["error"]);

    // 有 Provider：只有 assistant 消息（没有 user）仍为 400，不调用 Provider、不建回合。
    let mock = Arc::new(MockProvider::new(vec![text_step("unused", 1, 1)]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("mock-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let session_id = create_session(&app, &token, "assistant only").await;
    store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("assistant", "seeded without a user"),
        )
        .expect("seed assistant message");
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["message"], "session has no user message");
    assert!(mock.recorded_requests().is_empty());
    assert!(
        store
            .list_turns_for(&scope, &session_id)
            .expect("turns")
            .is_empty()
    );

    // 无效请求体：400，且不建回合、不调用 Provider。
    append_user_message(&app, &token, &session_id, "now valid").await;
    let uri = format!("/v1/sessions/{session_id}/turns");
    for invalid in [
        json!({ "content": "hello" }),
        json!({ "unexpected": true }),
        json!([]),
        json!("hi"),
        json!(null),
        json!(42),
    ] {
        let (status, body) = run_turn(&app, &token, &session_id, Some(invalid.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {invalid}: {body}");
        assert_eq!(body["code"], "bad_request");
    }
    let (status, body) = send(&app, with_token(post_raw_json(&uri, "{not json"), &token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // 空体不是 `{}`。
    let (status, body) = send(&app, with_token(request("POST", &uri), &token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        store
            .list_turns_for(&scope, &session_id)
            .expect("turns")
            .is_empty()
    );
    assert!(mock.recorded_requests().is_empty());

    // 唯一合法的请求体 `{}`（允许空白）才会执行回合。
    let (status, body) = send(&app, with_token(post_raw_json(&uri, " { } "), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(mock.recorded_requests().len(), 1);
}

#[tokio::test]
async fn turns_enforce_auth_rbac_and_conversation_isolation() {
    let mock = Arc::new(MockProvider::new(vec![
        text_step("bob answer", 2, 1),
        text_step("owner answer", 4, 2),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("mock-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (owner_token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner_session = create_session(&app, &owner_token, "owner session").await;
    append_user_message(&app, &owner_token, &owner_session, "owner secret").await;

    let (readonly, readonly_token) =
        seed_password_user(&store, "readonly@example.com", "readonly-pass", "readonly");
    assert_eq!(readonly.role, "readonly");
    let (bob, bob_token) = seed_password_user(&store, "bob@example.com", "bob-pass", "member");
    let (carol, _carol_token) = seed_tenant_user(&store, "carol@example.com", 2);
    assert_eq!(bob.tenant_id, owner_tenant);
    assert_eq!(carol.tenant_id, 2);

    let turns_uri = format!("/v1/sessions/{owner_session}/turns");
    // 未认证 / 无效令牌 → 401；readonly → 403。
    let (status, body) = send(&app, post_json(&turns_uri, &json!({}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["code"], "unauthorized");
    let (status, body) = send(
        &app,
        with_token(post_json(&turns_uri, &json!({})), "chiron_not-a-real-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = run_turn(&app, &readonly_token, &owner_session, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden");

    // 同租户他人 / 跨租户 / 不存在的会话 → 404，且不调用 Provider、不建回合。
    for token in [&bob_token, &_carol_token] {
        let (status, body) = run_turn(&app, token, &owner_session, Some(json!({}))).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "not_found");
    }
    let (status, body) = run_turn(&app, &owner_token, "sess_missing", Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(mock.recorded_requests().is_empty());
    let owner_scope = SessionScope::new(&owner_id, owner_tenant);
    assert!(
        store
            .list_turns_for(&owner_scope, &owner_session)
            .expect("turns")
            .is_empty()
    );

    // Bob 的会话与消息只有 Bob 能发起回合；Provider 收到的历史不包含 owner 的消息。
    let bob_session = create_session(&app, &bob_token, "bob session").await;
    append_user_message(&app, &bob_token, &bob_session, "bob secret").await;
    let (status, body) = run_turn(&app, &owner_token, &bob_session, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let data = turns_ok(&app, &bob_token, &bob_session).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "bob answer");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![ProviderMessage::User("bob secret".to_owned())]
    );

    // Owner 自己的回合只看到自己的消息。
    let data = turns_ok(&app, &owner_token, &owner_session).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "owner answer");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        vec![ProviderMessage::User("owner secret".to_owned())]
    );
    let owner_messages = store
        .list_messages_for(&owner_scope, &owner_session)
        .expect("owner messages");
    assert_eq!(
        owner_messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant"]
    );
    let bob_scope = SessionScope::new(&bob.id, bob.tenant_id);
    let bob_messages = store
        .list_messages_for(&bob_scope, &bob_session)
        .expect("bob messages");
    assert_eq!(
        bob_messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        vec!["bob secret", "bob answer"]
    );
}

#[tokio::test]
async fn turns_persist_messages_turns_and_events_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("chiron.db");
    let mock = Arc::new(MockProvider::new(vec![text_step("first reply", 5, 4)]));
    let (owner_id, owner_tenant, session_id, turn_id, first_assistant_id, first_event_count) = {
        let store = Arc::new(SqliteStore::open(&db_path).expect("open store"));
        store.migrate().expect("migrate");
        let state = AppState::with_sqlite_store(
            Config {
                turn_timeout: Duration::from_secs(5),
                ..Config::default()
            },
            Arc::clone(&store),
        )
        .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
        let app = app_for(&state);
        let (token, owner) = bootstrap_owner(&app).await;
        let owner_id = owner["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
        let session_id = create_session(&app, &token, "persisted turn").await;
        append_user_message(&app, &token, &session_id, "remember me").await;
        let data = turns_ok(&app, &token, &session_id).await;
        let scope = SessionScope::new(&owner_id, owner_tenant);
        let events = stored_events(&store, &scope, &session_id);
        (
            owner_id,
            owner_tenant,
            session_id,
            data["turn_id"].as_str().expect("turn id").to_owned(),
            data["messages"][0]["id"]
                .as_str()
                .expect("assistant id")
                .to_owned(),
            events.len(),
        )
    };

    // 重新打开同一 SQLite 文件（模拟进程重启）。
    let store = Arc::new(SqliteStore::open(&db_path).expect("reopen store"));
    store.migrate().expect("migrate is idempotent");
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored_messages = store
        .list_messages_for(&scope, &session_id)
        .expect("persisted messages");
    assert_eq!(
        stored_messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant"]
    );
    assert_eq!(stored_messages[1].content, "first reply");
    assert_eq!(stored_messages[1].id, first_assistant_id);
    let stored_turns = store
        .list_turns_for(&scope, &session_id)
        .expect("persisted turns");
    assert_eq!(stored_turns.len(), 1);
    assert_eq!(stored_turns[0].id, turn_id);
    assert_eq!(stored_turns[0].status, StoreTurnStatus::Completed);
    assert_eq!(stored_turns[0].input_tokens, Some(5));
    assert_eq!(stored_turns[0].output_tokens, Some(4));
    let persisted_events = stored_events(&store, &scope, &session_id);
    assert_eq!(persisted_events.len(), first_event_count);
    assert_eq!(
        persisted_events.last().expect("terminal event").kind,
        "done"
    );

    // 重启后 owner 仍是同一账号，并能基于旧历史继续发起新回合。
    let mock2 = Arc::new(MockProvider::new(vec![text_step("second reply", 6, 3)]));
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(AgentService::new(mock2.clone()).with_model("mock-model"));
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    assert_eq!(owner["id"], owner_id.as_str());
    assert_eq!(owner["tenant_id"], owner_tenant);
    let (status, list) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["data"]["items"][1]["content"], "first reply");

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    let new_messages = data["messages"].as_array().expect("messages");
    assert_eq!(new_messages.len(), 1);
    assert_eq!(new_messages[0]["content"], "second reply");
    let requests = mock2.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![
            ProviderMessage::User("remember me".to_owned()),
            ProviderMessage::Assistant {
                content: "first reply".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
    assert_eq!(
        store
            .list_turns_for(&scope, &session_id)
            .expect("turns after restart")
            .len(),
        2
    );
    assert_eq!(
        store
            .list_messages_for(&scope, &session_id)
            .expect("messages after restart")
            .len(),
        3
    );
    assert!(
        stored_events(&store, &scope, &session_id).len() > first_event_count,
        "new run events must append to the persisted log"
    );
}

#[tokio::test]
async fn run_events_are_published_only_to_the_owner_session_subscribers() {
    let mock = Arc::new(MockProvider::new(vec![text_step("scoped", 1, 1)]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("mock-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (owner_token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let (bob, _bob_token) = seed_password_user(&store, "bob@example.com", "bob-pass", "member");
    let (carol, _carol_token) = seed_tenant_user(&store, "carol@example.com", 2);
    let session_id = create_session(&app, &owner_token, "scoped session").await;
    append_user_message(&app, &owner_token, &session_id, "only mine").await;

    let mut owner_session = state.event_bus().subscribe_for_session(&owner, &session_id);
    let mut owner_other_session = state
        .event_bus()
        .subscribe_for_session(&owner, "sess_other");
    let mut bob_user = state.event_bus().subscribe_for(&bob);
    let mut bob_same_session = state.event_bus().subscribe_for_session(&bob, &session_id);
    let mut carol_user = state.event_bus().subscribe_for(&carol);

    let data = turns_ok(&app, &owner_token, &session_id).await;
    assert_eq!(data["status"], "completed");
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(stored.len(), 3, "text + usage + done");

    let mut visible = Vec::new();
    while let Ok(event) = owner_session.try_recv() {
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        visible.push(event.payload().to_owned());
    }
    assert_eq!(
        visible,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
    for (name, subscription) in [
        ("owner other session", &mut owner_other_session),
        ("same-tenant other user", &mut bob_user),
        (
            "same-tenant other user's same-session view",
            &mut bob_same_session,
        ),
        ("other tenant", &mut carol_user),
    ] {
        assert!(
            matches!(subscription.try_recv(), Err(EventTryRecvError::Empty)),
            "{name} must not receive another user's session events"
        );
    }
}

#[tokio::test]
async fn turn_run_events_are_published_live_before_the_http_response_returns() {
    let (gate_tx, gate_rx) = oneshot::channel();
    let provider = Arc::new(GatedProvider::new(gate_rx));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(provider).with_model("live-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let (bob, _bob_token) =
        seed_password_user(&store, "bob-live@example.com", "bob-pass", "member");
    let (carol, _carol_token) = seed_tenant_user(&store, "carol-live@example.com", 2);
    let session_id = create_session(&app, &token, "live events").await;
    append_user_message(&app, &token, &session_id, "stream please").await;

    let mut owner_session = state.event_bus().subscribe_for_session(&owner, &session_id);
    let mut owner_other_session = state
        .event_bus()
        .subscribe_for_session(&owner, "sess_other");
    let mut bob_user = state.event_bus().subscribe_for(&bob);
    let mut bob_same_session = state.event_bus().subscribe_for_session(&bob, &session_id);
    let mut carol_user = state.event_bus().subscribe_for(&carol);

    let uri = format!("/v1/sessions/{session_id}/turns");
    let request = with_token(post_json(&uri, &json!({})), &token);
    let turn_app = app.clone();
    let mut turn_task = tokio::spawn(async move {
        let response = turn_app.oneshot(request).await.expect("turn request");
        let status = response.status();
        let body = read_json(response).await;
        (status, body)
    });

    // gate 未释放时 Provider 停在第一段文本之后，HTTP 回合请求必须仍处于挂起状态。
    let first = next_published_event(&mut owner_session).await;
    assert_eq!(first.scope(), &EventScope::for_session(&owner, &session_id));
    let first_payload: Value = serde_json::from_str(first.payload()).expect("event json");
    assert_eq!(first_payload["type"], "text");
    assert_eq!(first_payload["data"]["content"], "first ");
    assert_eq!(first_payload["seq"], 1);
    let turn_id = first_payload["id"]
        .as_str()
        .expect("event id")
        .strip_suffix(":1")
        .expect("event id must end with :1")
        .to_owned();
    assert!(
        turn_id.starts_with("turn_"),
        "unexpected turn id: {turn_id}"
    );
    assert!(
        !turn_task.is_finished(),
        "HTTP turn must still be pending while the provider gate is closed"
    );

    // 事件先落库再发布：收到第一段 text 时，库里已有同名事件且回合仍是 running。
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let persisted = stored_events(&store, &scope, &session_id);
    assert_eq!(
        persisted.len(),
        1,
        "published event must already be persisted"
    );
    assert_eq!(persisted[0].payload, first.payload());
    assert_eq!(persisted[0].turn_id.as_deref(), Some(turn_id.as_str()));
    let running = store
        .list_turns_for(&scope, &session_id)
        .expect("turn rows");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].status, StoreTurnStatus::Running);
    assert!(running[0].finished_at.is_none());

    // 其他会话、同租户他人、跨租户订阅都不能看到实时事件。
    for (name, subscription) in [
        ("owner other session", &mut owner_other_session),
        ("same-tenant other user", &mut bob_user),
        (
            "same-tenant other user's same-session view",
            &mut bob_same_session,
        ),
        ("other tenant", &mut carol_user),
    ] {
        assert!(
            matches!(subscription.try_recv(), Err(EventTryRecvError::Empty)),
            "{name} must not receive live turn events"
        );
    }

    gate_tx
        .send(())
        .expect("gate receiver must still be waiting");
    let mut kinds = vec!["text"];
    let mut published = vec![first.payload().to_owned()];
    for (expected_type, expected_seq) in [("text", 2u64), ("usage", 3u64), ("done", 4u64)] {
        let event = next_published_event(&mut owner_session).await;
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        let payload: Value = serde_json::from_str(event.payload()).expect("event json");
        assert_eq!(payload["type"], expected_type);
        assert_eq!(payload["seq"], expected_seq);
        assert_eq!(
            payload["id"],
            format!("{turn_id}:{expected_seq}"),
            "event ids must follow seq order"
        );
        if expected_type == "text" {
            assert_eq!(payload["data"]["content"], "second");
        }
        kinds.push(expected_type);
        published.push(event.payload().to_owned());
    }

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), &mut turn_task)
        .await
        .expect("turn must finish once the gate is released")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = body["data"].clone();
    assert_eq!(data["turn_id"], turn_id.as_str());
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], 4);
    assert_eq!(data["output_tokens"], 2);
    assert!(data["error"].is_null());
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "first second");

    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(stored.len(), 4);
    assert_eq!(
        stored
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        kinds
    );
    assert_eq!(
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>(),
        published,
        "bus payloads must match persisted event payloads byte for byte"
    );
    for (index, event) in stored.iter().enumerate() {
        let payload: Value = serde_json::from_str(&event.payload).expect("event json");
        assert_eq!(payload["seq"], index as u64 + 1);
        assert_eq!(payload["id"], format!("{turn_id}:{}", index + 1));
        assert_eq!(event.turn_id.as_deref(), Some(turn_id.as_str()));
    }
    assert!(
        matches!(owner_session.try_recv(), Err(EventTryRecvError::Empty)),
        "no run event may be published after the HTTP response"
    );
}

#[tokio::test]
async fn turn_text_events_stream_over_the_session_sse_route_while_the_request_is_pending() {
    let (gate_tx, gate_rx) = oneshot::channel();
    let provider = Arc::new(GatedProvider::new(gate_rx));
    let (_dir, _store, state) = sqlite_state(
        Some(AgentService::new(provider).with_model("sse-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, _owner) = bootstrap_owner(&app).await;
    let session_id = create_session(&app, &token, "sse live").await;
    append_user_message(&app, &token, &session_id, "stream over sse").await;

    let sse_request = with_token(
        request("GET", &format!("/v1/events?session_id={session_id}")),
        &token,
    );
    let sse_response = app
        .clone()
        .oneshot(sse_request)
        .await
        .expect("SSE request must not fail");
    assert_eq!(sse_response.status(), StatusCode::OK);
    let mut sse_body = sse_response.into_body().into_data_stream();
    let mut buffer = String::new();
    let (event, data) = next_sse_frame(&mut sse_body, &mut buffer).await;
    assert_eq!(event, "ready");
    assert_eq!(data, SSE_READY_DATA);

    let uri = format!("/v1/sessions/{session_id}/turns");
    let turn_request = with_token(post_json(&uri, &json!({})), &token);
    let turn_app = app.clone();
    let mut turn_task = tokio::spawn(async move {
        let response = turn_app.oneshot(turn_request).await.expect("turn request");
        let status = response.status();
        let body = read_json(response).await;
        (status, body)
    });

    let (event, data) = next_sse_frame(&mut sse_body, &mut buffer).await;
    assert_eq!(event, "message");
    let payload: Value = serde_json::from_str(&data).expect("SSE payload must be event json");
    assert_eq!(payload["type"], "text");
    assert_eq!(payload["data"]["content"], "first ");
    assert_eq!(payload["seq"], 1);
    assert!(
        !turn_task.is_finished(),
        "the SSE text event must arrive while the HTTP turn is still pending"
    );

    gate_tx
        .send(())
        .expect("gate receiver must still be waiting");
    for (expected_type, expected_seq) in [("text", 2u64), ("usage", 3u64), ("done", 4u64)] {
        let (event, data) = next_sse_frame(&mut sse_body, &mut buffer).await;
        assert_eq!(event, "message");
        let payload: Value = serde_json::from_str(&data).expect("SSE payload must be event json");
        assert_eq!(payload["type"], expected_type);
        assert_eq!(payload["seq"], expected_seq);
        if expected_type == "text" {
            assert_eq!(payload["data"]["content"], "second");
        }
    }

    let (status, body) = tokio::time::timeout(Duration::from_secs(5), &mut turn_task)
        .await
        .expect("turn must finish once the gate is released")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(body["data"]["messages"][0]["content"], "first second");
}

#[tokio::test]
async fn turn_drains_more_events_than_the_channel_capacity_without_deadlock() {
    const DELTAS: usize = 80;
    let mut events = Vec::new();
    for index in 0..DELTAS {
        events.push(ProviderEvent::TextDelta(format!("d{index} ")));
    }
    events.push(ProviderEvent::Finished {
        finish_reason: Some("stop".to_owned()),
        usage: Usage {
            input_tokens: 1,
            output_tokens: 1,
        },
    });
    let mock = Arc::new(MockProvider::new(vec![Ok(events)]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock).with_model("burst-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let session_id = create_session(&app, &token, "burst").await;
    append_user_message(&app, &token, &session_id, "burst please").await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let (status, body) = tokio::time::timeout(
        Duration::from_secs(5),
        run_turn(&app, &token, &session_id, Some(json!({}))),
    )
    .await
    .expect("event drain must run concurrently with the runtime to avoid mpsc backpressure");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    let content = body["data"]["messages"][0]["content"]
        .as_str()
        .expect("assistant content");
    assert!(content.starts_with("d0 "));
    assert!(content.ends_with(&format!("d{} ", DELTAS - 1)));

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(stored.len(), DELTAS + 2, "text deltas + usage + done");
    let mut published = Vec::new();
    while let Ok(event) = subscription.try_recv() {
        published.push(event.payload().to_owned());
    }
    assert_eq!(
        published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
    for (index, event) in stored.iter().enumerate() {
        let payload: Value = serde_json::from_str(&event.payload).expect("event json");
        assert_eq!(payload["seq"], index as u64 + 1);
        if index < DELTAS {
            assert_eq!(payload["type"], "text");
            assert_eq!(payload["data"]["content"], format!("d{index} "));
        }
    }
    assert_eq!(stored[DELTAS].kind, "usage");
    assert_eq!(stored[DELTAS + 1].kind, "done");
}

#[tokio::test]
async fn run_event_storage_failure_is_fail_closed_and_never_publishes_unpersisted_events() {
    for (fail_on, expected_published, expected_kinds) in [
        (1usize, 0usize, Vec::<&str>::new()),
        (2usize, 1usize, vec!["text"]),
    ] {
        let mock = Arc::new(MockProvider::new(vec![text_step("would-be reply", 3, 2)]));
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
        store.migrate().expect("migrate");
        let state = AppState::with_sqlite_store(
            Config {
                turn_timeout: Duration::from_secs(5),
                ..Config::default()
            },
            Arc::clone(&store),
        )
        .with_session_store(Arc::new(FailingEventStore {
            inner: SqliteSessionStore::new(Arc::clone(&store)),
            fail_on_append: fail_on,
            appends: AtomicUsize::new(0),
        }))
        .with_agent(AgentService::new(mock).with_model("mock-model"));
        let app = app_for(&state);
        let (token, owner_json) = bootstrap_owner(&app).await;
        let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
        let session_id = create_session(&app, &token, "storage failure").await;
        append_user_message(&app, &token, &session_id, "please persist").await;
        let owner = owner_user(&store);
        let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

        let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "fail_on={fail_on}: {body}"
        );
        assert_eq!(body["code"], "internal_error");

        let scope = SessionScope::new(&owner_id, owner_tenant);
        let stored = stored_events(&store, &scope, &session_id);
        assert_eq!(stored.len(), expected_published, "fail_on={fail_on}");
        assert_eq!(
            stored
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            expected_kinds,
            "fail_on={fail_on}"
        );
        let mut published = Vec::new();
        while let Ok(event) = subscription.try_recv() {
            assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
            published.push(event.payload().to_owned());
        }
        assert_eq!(published.len(), expected_published, "fail_on={fail_on}");
        assert_eq!(
            published,
            stored
                .iter()
                .map(|event| event.payload.clone())
                .collect::<Vec<_>>(),
            "fail_on={fail_on}: only persisted events may be published"
        );
        assert!(matches!(
            subscription.try_recv(),
            Err(EventTryRecvError::Empty)
        ));

        let turns = store.list_turns_for(&scope, &session_id).expect("turns");
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].status,
            StoreTurnStatus::Failed,
            "fail_on={fail_on}"
        );
        assert_eq!(
            turns[0].error.as_deref(),
            Some("failed to persist turn output"),
            "fail_on={fail_on}"
        );
        assert!(
            turns[0].finished_at.is_some(),
            "fail_on={fail_on}: failed turn must not remain running"
        );
        let messages = store
            .list_messages_for(&scope, &session_id)
            .expect("messages");
        assert_eq!(messages[0].role, "user", "fail_on={fail_on}");
    }
}

#[tokio::test]
async fn run_event_storage_failure_cancels_a_running_provider_and_finishes_the_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    let state = AppState::with_sqlite_store(
        Config {
            // 远大于测试超时：若存储失败没有取消 runtime，请求会一直挂到回合超时才返回。
            turn_timeout: Duration::from_secs(30),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_session_store(Arc::new(FailingEventStore {
        inner: SqliteSessionStore::new(Arc::clone(&store)),
        fail_on_append: 1,
        appends: AtomicUsize::new(0),
    }))
    .with_agent(
        AgentService::new(Arc::new(FirstDeltaThenPendingProvider)).with_model("hanging-model"),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "cancel on storage failure").await;
    append_user_message(&app, &token, &session_id, "hang after first delta").await;
    let owner = owner_user(&store);
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let (status, body) = tokio::time::timeout(
        Duration::from_secs(3),
        run_turn(&app, &token, &session_id, Some(json!({}))),
    )
    .await
    .expect("storage failure must cancel the runtime instead of hanging until turn_timeout");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "internal_error");

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert_eq!(
        turns[0].error.as_deref(),
        Some("failed to persist turn output")
    );
    assert!(
        turns[0].finished_at.is_some(),
        "failed turn must not remain running"
    );
    assert!(stored_events(&store, &scope, &session_id).is_empty());
    assert!(matches!(
        subscription.try_recv(),
        Err(EventTryRecvError::Empty)
    ));
    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(
        messages.len(),
        1,
        "cancelled partial assistant text must not be persisted"
    );
}

#[tokio::test]
async fn provider_injection_is_ignored_without_sqlite_store() {
    let mock = Arc::new(MockProvider::new(vec![text_step("unused", 1, 1)]));
    let state = AppState::new(Config::default())
        .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
    assert!(!state.has_agent());
    assert!(state.agent().is_none());
    let app = app_for(&state);
    let (token, _owner) = bootstrap_owner(&app).await;
    let session_id = create_session(&app, &token, "in memory").await;
    append_user_message(&app, &token, &session_id, "hello").await;
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], "service_unavailable");
    assert!(mock.recorded_requests().is_empty());
}

/// 永不返回的 Provider：用来验证回合超时会被取消并落成 `cancelled`。
struct PendingProvider;

impl Provider for PendingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        Box::pin(std::future::pending())
    }
}

/// 在建流时 panic 的 Provider：验证执行任务异常时回合仍被收成 `failed`。
struct PanickingProvider;

impl Provider for PanickingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        panic!("provider panic for test");
    }
}

#[tokio::test]
async fn panicking_provider_does_not_leave_a_running_turn() {
    let agent = AgentService::new(Arc::new(PanickingProvider)).with_model("panic-model");
    let (_dir, store, state) = sqlite_state(Some(agent), Duration::from_secs(5));
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "panic").await;
    append_user_message(&app, &token, &session_id, "boom").await;

    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "internal_error");

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert_eq!(turns[0].error.as_deref(), Some("agent runtime failed"));
    assert!(turns[0].finished_at.is_some());
}

#[tokio::test]
async fn turn_timeout_cancels_the_run_and_persists_a_cancelled_turn() {
    let agent = AgentService::new(Arc::new(PendingProvider)).with_model("pending-model");
    let (_dir, store, state) = sqlite_state(Some(agent), Duration::from_millis(50));
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "timeout").await;
    append_user_message(&app, &token, &session_id, "hang").await;

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "cancelled");
    assert_eq!(data["error"], "turn timed out");
    assert_eq!(data["input_tokens"], 0);
    assert_eq!(data["output_tokens"], 0);
    assert!(data["messages"].as_array().expect("messages").is_empty());

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Cancelled);
    assert_eq!(turns[0].error.as_deref(), Some("turn timed out"));
    assert!(turns[0].finished_at.is_some());
    let events = stored_events(&store, &scope, &session_id);
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        vec!["cancelled"]
    );
    assert_eq!(
        store
            .list_messages_for(&scope, &session_id)
            .expect("messages")
            .len(),
        1,
        "a timed-out turn must not add an assistant message"
    );
}

#[test]
fn sqlite_agent_store_extensions_are_scoped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    let auth = SqliteAuthStore::new(Arc::clone(&store));
    let alice = auth
        .create_user(NewUser::with_password("alice@example.com", "alice-pass"))
        .expect("create alice");
    let bob = auth
        .create_user(NewUser::with_password("bob@example.com", "bob-pass"))
        .expect("create bob");
    let sessions = SqliteSessionStore::new(Arc::clone(&store));
    let session = sessions
        .try_create(
            &alice,
            NewSession {
                title: "alice".to_owned(),
            },
        )
        .expect("create alice session");
    assert!(matches!(
        sessions.try_append_user_message(&alice, &session.id, "hi"),
        MessageOutcome::Ok(_)
    ));
    let alice_scope = SessionScope::new(&alice.id, alice.tenant_id);

    // Bob 的回合/消息/事件写入全部按不可见处理，不产生任何行。
    let finish = TurnFinish {
        status: TurnTerminalStatus::Completed,
        error: None,
        input_tokens: 0,
        output_tokens: 0,
    };
    assert_eq!(
        sessions.try_append_agent_message(&bob, &session.id, AgentMessageRole::Assistant, "hijack"),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_create_turn(&bob, &session.id, "turn_bob", None),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_finish_turn(&bob, &session.id, "turn_x", &finish),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_append_run_event(&bob, &session.id, "turn_x", "done", "{}"),
        MessageOutcome::NotFound
    );
    assert!(
        store
            .list_turns_for(&alice_scope, &session.id)
            .expect("alice turns")
            .is_empty()
    );
    assert_eq!(
        store
            .list_messages_for(&alice_scope, &session.id)
            .expect("alice messages")
            .len(),
        1
    );

    // Alice 自己可以写入回合、事件与内部角色消息，并回读。
    assert!(matches!(
        sessions.try_create_turn(&alice, &session.id, "turn_alice", Some("mock")),
        MessageOutcome::Ok(())
    ));
    assert!(matches!(
        sessions.try_append_run_event(
            &alice,
            &session.id,
            "turn_alice",
            "done",
            "{\"type\":\"done\"}"
        ),
        MessageOutcome::Ok(())
    ));
    assert!(matches!(
        sessions.try_append_agent_message(
            &alice,
            &session.id,
            AgentMessageRole::Tool,
            "tool output"
        ),
        MessageOutcome::Ok(_)
    ));
    assert!(matches!(
        sessions.try_finish_turn(
            &alice,
            &session.id,
            "turn_alice",
            &TurnFinish {
                status: TurnTerminalStatus::Completed,
                error: None,
                input_tokens: 2,
                output_tokens: 1,
            },
        ),
        MessageOutcome::Ok(())
    ));
    let turns = store
        .list_turns_for(&alice_scope, &session.id)
        .expect("alice turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Completed);
    assert_eq!(turns[0].input_tokens, Some(2));
    let messages = store
        .list_messages_for(&alice_scope, &session.id)
        .expect("alice messages");
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "tool"]
    );
    let events = stored_events(&store, &alice_scope, &session.id);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "done");
}

#[tokio::test]
async fn with_provider_injects_an_agent_on_sqlite_state() {
    let mock = Arc::new(MockProvider::new(vec![text_step("via provider", 1, 1)]));
    let (_dir, _store, state) = sqlite_state(None, Duration::from_secs(5));
    let state = state.with_provider(mock, Some("provider-model".to_owned()));
    assert!(state.has_agent());
    let app = app_for(&state);
    let (token, _owner) = bootstrap_owner(&app).await;
    let session_id = create_session(&app, &token, "with provider").await;
    append_user_message(&app, &token, &session_id, "hi").await;
    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "via provider");
}

#[tokio::test]
async fn session_route_is_a_fixed_protocol_contract() {
    let state = AppState::default();
    let app = app_for(&state);
    let (token, _owner) = bootstrap_owner(&app).await;
    let (status, body) = send(
        &app,
        with_token(
            post_json("/api/chats", &json!({ "title": "custom" })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // 路由路径是固定的协议契约；没有逐路由环境变量/字段可以移动它。
    let (status, body) = send(
        &app,
        with_token(
            post_json("/v1/sessions", &json!({ "title": "fixed" })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

// ---------------------------------------------------------------------------
// 工具注册、交互式审批与运行中取消
// ---------------------------------------------------------------------------

/// 记录调用参数并返回固定文本的测试工具；不访问文件系统或网络。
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

/// 用 `(tool, requires_approval)` 列表构造工具注册表。
fn tool_registry(tools: Vec<(RecordingTool, bool)>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    for (tool, requires_approval) in tools {
        registry
            .register(tool, requires_approval)
            .expect("test tool must register");
    }
    Arc::new(registry)
}

/// 一拍：模型发出一个工具调用后结束本次流。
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

fn recorded_calls(calls: &Arc<Mutex<Vec<Map<String, Value>>>>) -> Vec<Value> {
    calls
        .lock()
        .expect("tool calls mutex")
        .iter()
        .map(|arguments| Value::Object(arguments.clone()))
        .collect()
}

fn event_kinds(events: &[chiron_store::RunEvent]) -> Vec<&str> {
    events.iter().map(|event| event.kind.as_str()).collect()
}

fn event_values(events: &[chiron_store::RunEvent]) -> Vec<Value> {
    events
        .iter()
        .map(|event| serde_json::from_str(&event.payload).expect("event payload json"))
        .collect()
}

fn published_event_kinds(published: &[String]) -> Vec<String> {
    published
        .iter()
        .map(|payload| {
            let value: Value = serde_json::from_str(payload).expect("published payload json");
            value["type"].as_str().expect("event type").to_owned()
        })
        .collect()
}

/// 在后台发起一个回合（与现有实时事件测试相同：HTTP 响应在回合结束后返回）。
fn spawn_turn(
    app: &Router,
    token: &str,
    session_id: &str,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let uri = format!("/v1/sessions/{session_id}/turns");
    let request = with_token(post_json(&uri, &json!({})), token);
    let turn_app = app.clone();
    tokio::spawn(async move {
        let response = turn_app.oneshot(request).await.expect("turn request");
        let status = response.status();
        let body = read_json(response).await;
        (status, body)
    })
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

async fn post_cancel(
    app: &Router,
    token: &str,
    session_id: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let uri = format!("/v1/sessions/{session_id}/cancel");
    let request = match body {
        Some(value) => post_json(&uri, &value),
        None => request("POST", &uri),
    };
    send(app, with_token(request, token)).await
}

/// 已启动并停在 `approval` 事件上的回合；用于从事件总线观察到审批后再走审批/取消路由。
struct ApprovalHarness {
    _dir: tempfile::TempDir,
    store: Arc<SqliteStore>,
    app: Router,
    token: String,
    owner: AuthUser,
    owner_id: String,
    owner_tenant: i64,
    session_id: String,
    mock: Arc<MockProvider>,
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
    subscription: EventSubscription,
    turn_task: tokio::task::JoinHandle<(StatusCode, Value)>,
    published: Vec<String>,
    approval: Value,
}

impl ApprovalHarness {
    fn scope(&self) -> SessionScope {
        SessionScope::new(&self.owner_id, self.owner_tenant)
    }

    fn stored_events(&self) -> Vec<chiron_store::RunEvent> {
        stored_events(&self.store, &self.scope(), &self.session_id)
    }

    fn recorded_calls(&self) -> Vec<Value> {
        recorded_calls(&self.calls)
    }

    /// 等待回合请求返回，并把剩余已发布事件收进 `published`。
    async fn finish(&mut self) -> Value {
        let (status, body) = tokio::time::timeout(Duration::from_secs(5), &mut self.turn_task)
            .await
            .expect("turn must finish after the approval decision or cancellation")
            .expect("turn task must not panic");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["success"], true);
        loop {
            match self.subscription.try_recv() {
                Ok(event) => {
                    assert_eq!(
                        event.scope(),
                        &EventScope::for_session(&self.owner, &self.session_id)
                    );
                    self.published.push(event.payload().to_owned());
                }
                Err(EventTryRecvError::Empty) => break,
                Err(error) => panic!("unexpected subscription state: {error:?}"),
            }
        }
        body["data"].clone()
    }
}

async fn start_approval_turn() -> ApprovalHarness {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = tool_registry(vec![(
        RecordingTool::new("guarded", "guarded result", Arc::clone(&calls)),
        true,
    )]);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_1", "guarded", r#"{"value":"original"}"#),
            3,
            2,
        ),
        text_step("finished after approval", 4, 1),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(mock.clone())
                .with_model("approval-model")
                .with_tools(registry),
        ),
        Duration::from_secs(60),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let session_id = create_session(&app, &token, "approval turn").await;
    append_user_message(&app, &token, &session_id, "use the guarded tool").await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);
    let turn_task = spawn_turn(&app, &token, &session_id);

    let mut published = Vec::new();
    let approval = loop {
        let event = next_published_event(&mut subscription).await;
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        let payload: Value = serde_json::from_str(event.payload()).expect("event json");
        let kind = payload["type"].as_str().unwrap_or_default().to_owned();
        published.push(event.payload().to_owned());
        if kind == "approval" {
            break payload;
        }
        assert!(
            !matches!(kind.as_str(), "done" | "cancelled" | "error"),
            "turn reached terminal event {kind} before asking for approval: {payload}"
        );
    };

    ApprovalHarness {
        _dir,
        store,
        app,
        token,
        owner,
        owner_id,
        owner_tenant,
        session_id,
        mock,
        calls,
        subscription,
        turn_task,
        published,
        approval,
    }
}

/// 启动一个停在 `edit_file` 审批事件上的真实工作区工具回合；批准后会继续调用 `search_files`。
async fn start_workspace_edit_turn(workspace: Arc<Workspace>) -> ApprovalHarness {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = workspace_tool_registry(workspace);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new(
                "call_edit",
                EDIT_FILE_TOOL,
                r#"{"path":"note.txt","old_text":"alpha","new_text":"beta"}"#,
            ),
            3,
            2,
        ),
        tool_call_step(
            ToolCall::new("call_search", SEARCH_FILES_TOOL, r#"{"query":"beta"}"#),
            2,
            1,
        ),
        text_step("workspace tool turn finished", 4, 1),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(mock.clone())
                .with_model("workspace-model")
                .with_tools(registry),
        ),
        Duration::from_secs(60),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let session_id = create_session(&app, &token, "workspace tool turn").await;
    append_user_message(
        &app,
        &token,
        &session_id,
        "update the note and search for the new text",
    )
    .await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);
    let turn_task = spawn_turn(&app, &token, &session_id);

    let mut published = Vec::new();
    let approval = loop {
        let event = next_published_event(&mut subscription).await;
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        let payload: Value = serde_json::from_str(event.payload()).expect("event json");
        let kind = payload["type"].as_str().unwrap_or_default().to_owned();
        published.push(event.payload().to_owned());
        if kind == "approval" {
            break payload;
        }
        assert!(
            !matches!(kind.as_str(), "done" | "cancelled" | "error"),
            "turn reached terminal event {kind} before asking for approval: {payload}"
        );
    };

    ApprovalHarness {
        _dir,
        store,
        app,
        token,
        owner,
        owner_id,
        owner_tenant,
        session_id,
        mock,
        calls,
        subscription,
        turn_task,
        published,
        approval,
    }
}

#[tokio::test]
async fn registered_tool_without_approval_runs_and_persists_the_tool_flow() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = tool_registry(vec![(
        RecordingTool::new("echo", "echo result", Arc::clone(&calls)),
        false,
    )]);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_1", "echo", r#"{"value":"hello"}"#),
            5,
            3,
        ),
        text_step("final answer", 7, 4),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(mock.clone())
                .with_model("tool-model")
                .with_tools(registry),
        ),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let session_id = create_session(&app, &token, "tool run").await;
    append_user_message(&app, &token, &session_id, "run echo").await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], 12);
    assert_eq!(data["output_tokens"], 7);
    assert!(data["error"].is_null());
    let turn_id = data["turn_id"].as_str().expect("turn id").to_owned();
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "");
    assert_eq!(messages[0]["seq"], 2);
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["content"], "echo result");
    assert_eq!(messages[1]["seq"], 3);
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "final answer");
    assert_eq!(messages[2]["seq"], 4);

    // 工具执行一次且收到模型给的参数；结果作为工具消息回灌模型。
    assert_eq!(recorded_calls(&calls), vec![json!({"value": "hello"})]);
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "echo");
    assert_eq!(
        requests[1].messages,
        vec![
            ProviderMessage::User("run echo".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall::new("call_1", "echo", r#"{"value":"hello"}"#)],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_1".to_owned(),
                content: "echo result".to_owned(),
                is_error: false,
            },
        ]
    );

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, turn_id);
    assert_eq!(turns[0].status, StoreTurnStatus::Completed);
    assert_eq!(turns[0].error, None);
    assert_eq!(turns[0].model.as_deref(), Some("tool-model"));
    assert_eq!(turns[0].input_tokens, Some(12));
    assert_eq!(turns[0].output_tokens, Some(7));
    let stored_messages = store
        .list_messages_for(&scope, &session_id)
        .expect("stored messages");
    assert_eq!(
        stored_messages
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("user", "run echo"),
            ("assistant", ""),
            ("tool", "echo result"),
            ("assistant", "final answer"),
        ]
    );

    // 事件按 seq 落库，且发布负载与落库负载逐字节一致。
    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(
        event_kinds(&stored),
        vec!["usage", "tool_call", "tool_result", "text", "usage", "done"]
    );
    let payloads = event_values(&stored);
    for (index, payload) in payloads.iter().enumerate() {
        assert_eq!(payload["seq"], index as u64 + 1);
        assert_eq!(payload["id"], format!("{turn_id}:{}", index + 1));
        assert_eq!(payload["type"], stored[index].kind);
    }
    assert_eq!(payloads[1]["data"]["id"], "call_1");
    assert_eq!(payloads[1]["data"]["name"], "echo");
    assert_eq!(payloads[1]["data"]["arguments"], r#"{"value":"hello"}"#);
    assert_eq!(payloads[2]["data"]["id"], "call_1");
    assert_eq!(payloads[2]["data"]["name"], "echo");
    assert_eq!(payloads[2]["data"]["content"], "echo result");
    assert!(payloads[2]["data"].get("error").is_none());
    assert_eq!(payloads[5]["data"]["input_tokens"], 12);
    assert_eq!(payloads[5]["data"]["output_tokens"], 7);

    let mut published = Vec::new();
    while let Ok(event) = subscription.try_recv() {
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        published.push(event.payload().to_owned());
    }
    assert_eq!(
        published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn public_messages_replay_multiple_tool_calls_from_a_real_turn() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = tool_registry(vec![
        (
            RecordingTool::new("first_tool", "first result", Arc::clone(&calls)),
            false,
        ),
        (
            RecordingTool::new("second_tool", "second result", Arc::clone(&calls)),
            false,
        ),
    ]);
    let first_arguments = r#"{"value":"one","nested":{"count":1}}"#;
    let second_arguments = r#"{"value":"two"}"#;
    let multi_tool_step: MockStep = Ok(vec![
        ProviderEvent::ToolCall(ToolCall::new("call_a", "first_tool", first_arguments)),
        ProviderEvent::ToolCall(ToolCall::new("call_b", "second_tool", second_arguments)),
        ProviderEvent::Finished {
            finish_reason: Some("tool_calls".to_owned()),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 4,
            },
        },
    ]);
    let mock = Arc::new(MockProvider::new(vec![
        multi_tool_step,
        text_step("both tools finished", 6, 3),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(mock.clone())
                .with_model("multi-tool-model")
                .with_tools(registry),
        ),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "multi tool transcript").await;
    append_user_message(&app, &token, &session_id, "run both tools").await;

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    let turn_messages = data["messages"].as_array().expect("turn messages");
    assert_eq!(turn_messages.len(), 4);
    assert_eq!(
        turn_messages
            .iter()
            .map(|message| message["role"].as_str().expect("role"))
            .collect::<Vec<_>>(),
        vec!["assistant", "tool", "tool", "assistant"]
    );
    assert_eq!(
        turn_messages
            .iter()
            .map(|message| message["seq"].as_i64().expect("seq"))
            .collect::<Vec<_>>(),
        vec![2, 3, 4, 5]
    );
    assert_eq!(turn_messages[0]["content"], "");
    assert_eq!(
        turn_messages[0]["tool_calls"],
        json!([
            {
                "id": "call_a",
                "name": "first_tool",
                "arguments": first_arguments,
            },
            {
                "id": "call_b",
                "name": "second_tool",
                "arguments": second_arguments,
            },
        ]),
        "assistant tool calls must preserve order and raw argument strings"
    );
    assert_eq!(turn_messages[1]["content"], "first result");
    assert_eq!(turn_messages[1]["tool_call_id"], "call_a");
    assert_eq!(turn_messages[1]["is_error"], false);
    assert_eq!(turn_messages[2]["content"], "second result");
    assert_eq!(turn_messages[2]["tool_call_id"], "call_b");
    assert_eq!(turn_messages[2]["is_error"], false);
    assert_eq!(turn_messages[3]["content"], "both tools finished");

    for message in turn_messages {
        assert!(
            message.get("metadata").is_none(),
            "raw metadata must never be serialized: {message}"
        );
    }
    assert_eq!(
        sorted_keys(&turn_messages[0]),
        vec![
            "content",
            "created_at",
            "id",
            "role",
            "seq",
            "session_id",
            "tool_calls",
        ]
    );
    for message in &turn_messages[1..=2] {
        assert_eq!(
            sorted_keys(message),
            vec![
                "content",
                "created_at",
                "id",
                "is_error",
                "role",
                "seq",
                "session_id",
                "tool_call_id",
            ]
        );
        assert!(message.get("tool_calls").is_none());
    }
    assert_eq!(
        sorted_keys(&turn_messages[3]),
        vec!["content", "created_at", "id", "role", "seq", "session_id"]
    );

    // GET /messages exposes the same whitelisted projection in conversation order.
    let (status, list) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["content"], "run both tools");
    assert_eq!(
        &items[1..],
        turn_messages,
        "GET /messages must replay exactly the turn's whitelisted message records"
    );
    for item in items {
        assert!(item.get("metadata").is_none(), "{item}");
    }

    // Unauthorized readers keep the existing 404 and see no tool arguments or results.
    let (_bob, bob_token) =
        seed_password_user(&store, "bob-multi@example.com", "bob-pass", "member");
    let (status, body) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &bob_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
    let body = body.to_string();
    for leaked in [
        first_arguments,
        second_arguments,
        "first result",
        "second result",
    ] {
        assert!(
            !body.contains(leaked),
            "scoped error leaked {leaked}: {body}"
        );
    }

    // Internal metadata is still stored verbatim for Agent history replay.
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = store
        .list_messages_for(&scope, &session_id)
        .expect("stored messages");
    assert_eq!(stored.len(), 5);
    assert_eq!(stored[0].metadata, None);
    assert_eq!(
        serde_json::from_str::<Value>(
            stored[1]
                .metadata
                .as_deref()
                .expect("assistant metadata must be stored")
        )
        .expect("assistant metadata json"),
        json!({
            "tool_calls": [
                {"id": "call_a", "name": "first_tool", "arguments": first_arguments},
                {"id": "call_b", "name": "second_tool", "arguments": second_arguments},
            ]
        })
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            stored[2]
                .metadata
                .as_deref()
                .expect("first tool metadata must be stored")
        )
        .expect("first tool metadata json"),
        json!({"tool_call_id": "call_a", "is_error": false})
    );
    assert_eq!(
        serde_json::from_str::<Value>(
            stored[3]
                .metadata
                .as_deref()
                .expect("second tool metadata must be stored")
        )
        .expect("second tool metadata json"),
        json!({"tool_call_id": "call_b", "is_error": false})
    );
    assert_eq!(stored[4].metadata, None);

    // Both tool calls came from one assistant step and their results replayed in order.
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        vec![
            ProviderMessage::User("run both tools".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![
                    ToolCall::new("call_a", "first_tool", first_arguments),
                    ToolCall::new("call_b", "second_tool", second_arguments),
                ],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_a".to_owned(),
                content: "first result".to_owned(),
                is_error: false,
            },
            ProviderMessage::Tool {
                tool_call_id: "call_b".to_owned(),
                content: "second result".to_owned(),
                is_error: false,
            },
        ]
    );
    assert_eq!(
        recorded_calls(&calls),
        vec![
            json!({"value": "one", "nested": {"count": 1}}),
            json!({"value": "two"}),
        ]
    );
}

#[tokio::test]
async fn approval_route_approve_executes_tool_and_persists_events() {
    let mut h = start_approval_turn().await;
    assert_eq!(h.approval["type"], "approval");
    assert_eq!(h.approval["seq"], 3);
    assert_eq!(h.approval["data"]["id"], "call_1");
    assert_eq!(h.approval["data"]["name"], "guarded");
    assert_eq!(h.approval["data"]["arguments"], r#"{"value":"original"}"#);
    assert_eq!(
        published_event_kinds(&h.published),
        vec!["usage", "tool_call", "approval"]
    );
    assert!(h.recorded_calls().is_empty());
    assert!(!h.turn_task.is_finished());

    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "approve", "reason": "looks fine"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));

    let data = h.finish().await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], 7);
    assert_eq!(data["output_tokens"], 3);
    assert!(data["error"].is_null());
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[1]["content"], "guarded result");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "finished after approval");

    let requests = h.mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["guarded"]
    );
    assert_eq!(
        requests[1].messages.last(),
        Some(&ProviderMessage::Tool {
            tool_call_id: "call_1".to_owned(),
            content: "guarded result".to_owned(),
            is_error: false,
        })
    );
    assert_eq!(h.recorded_calls(), vec![json!({"value": "original"})]);

    let stored = h.stored_events();
    assert_eq!(
        event_kinds(&stored),
        vec![
            "usage",
            "tool_call",
            "approval",
            "tool_result",
            "text",
            "usage",
            "done"
        ]
    );
    let payloads = event_values(&stored);
    for (index, payload) in payloads.iter().enumerate() {
        assert_eq!(payload["seq"], index as u64 + 1);
    }
    assert_eq!(payloads[2], h.approval);
    assert_eq!(payloads[3]["type"], "tool_result");
    assert_eq!(payloads[3]["data"]["id"], "call_1");
    assert_eq!(payloads[3]["data"]["name"], "guarded");
    assert_eq!(payloads[3]["data"]["content"], "guarded result");
    assert!(payloads[3]["data"].get("error").is_none());
    assert_eq!(
        h.published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );

    let scope = h.scope();
    let turns = h
        .store
        .list_turns_for(&scope, &h.session_id)
        .expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Completed);
    assert_eq!(turns[0].input_tokens, Some(7));
    assert_eq!(turns[0].output_tokens, Some(3));
    assert!(turns[0].finished_at.is_some());

    // 已消费票据在回合结束后再次提交 -> 404。
    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn approval_route_reject_skips_tool_and_feeds_denial_back() {
    let mut h = start_approval_turn().await;
    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "reject", "reason": "no thanks"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));

    let data = h.finish().await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["input_tokens"], 7);
    assert_eq!(data["output_tokens"], 3);
    assert!(data["error"].is_null());
    assert!(
        h.recorded_calls().is_empty(),
        "a rejected tool must never execute"
    );
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "tool");
    let denial = messages[1]["content"].as_str().expect("tool content");
    let denial_json: Value = serde_json::from_str(denial).expect("tool error json");
    assert_eq!(
        denial_json["error"],
        "Tool 'guarded' denied by user: no thanks"
    );
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "finished after approval");

    let requests = h.mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages.last(),
        Some(&ProviderMessage::Tool {
            tool_call_id: "call_1".to_owned(),
            content: denial.to_owned(),
            is_error: true,
        })
    );

    let stored = h.stored_events();
    assert_eq!(
        event_kinds(&stored),
        vec![
            "usage",
            "tool_call",
            "approval",
            "tool_result",
            "text",
            "usage",
            "done"
        ]
    );
    let payloads = event_values(&stored);
    assert_eq!(payloads[3]["type"], "tool_result");
    assert_eq!(payloads[3]["data"]["error"], true);
    assert_eq!(payloads[3]["data"]["content"], denial);
    assert_eq!(
        h.published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn workspace_tools_run_through_gateway_turn_with_approval_and_result_sizes() {
    let workspace_dir = tempfile::tempdir().expect("workspace tempdir");
    let root = workspace_dir.path().join("workspace");
    std::fs::create_dir_all(&root).expect("create workspace root");
    std::fs::write(root.join("note.txt"), "alpha\n").expect("seed note");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open workspace"));
    let host_root = workspace.root().to_string_lossy().into_owned();
    let mut h = start_workspace_edit_turn(Arc::clone(&workspace)).await;

    let expected_tools = [
        EDIT_FILE_TOOL,
        LIST_FILES_TOOL,
        READ_FILE_TOOL,
        SEARCH_FILES_TOOL,
        WRITE_FILE_TOOL,
    ];
    let requests = h.mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    let names: Vec<&str> = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(names, expected_tools);
    assert_eq!(h.approval["data"]["name"], EDIT_FILE_TOOL);
    assert_eq!(
        std::fs::read_to_string(root.join("note.txt")).expect("note before approval"),
        "alpha\n",
        "edit_file must not execute before approval"
    );

    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_edit",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"accepted": true}}));

    let data = h.finish().await;
    assert_eq!(data["status"], "completed", "{data}");
    assert_eq!(data["input_tokens"], 9);
    assert_eq!(data["output_tokens"], 4);
    assert_eq!(
        std::fs::read_to_string(root.join("note.txt")).expect("note after approval"),
        "beta\n"
    );
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 5, "{data}");
    assert_eq!(messages[1]["role"], "tool");
    let edit_result: Value =
        serde_json::from_str(messages[1]["content"].as_str().expect("edit content"))
            .expect("edit result json");
    assert_eq!(edit_result["path"], "note.txt");
    assert_eq!(edit_result["replacements"], 1);
    assert_eq!(edit_result["bytes"], "beta\n".len() as u64);
    assert_eq!(messages[3]["role"], "tool");
    let search_content = messages[3]["content"].as_str().expect("search content");
    assert!(!search_content.contains(&host_root), "{search_content}");
    let search_result: Value = serde_json::from_str(search_content).expect("search result json");
    assert_eq!(search_result["truncated"], false);
    let matches = search_result["matches"].as_array().expect("search matches");
    assert_eq!(matches.len(), 1, "{search_result}");
    assert_eq!(matches[0]["kind"], "content");
    assert_eq!(matches[0]["path"], "note.txt");
    assert_eq!(matches[0]["line"], 1);
    assert_eq!(matches[0]["text"], "beta");
    assert_eq!(messages[4]["role"], "assistant");
    assert_eq!(messages[4]["content"], "workspace tool turn finished");

    let requests = h.mock.recorded_requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        let names: Vec<&str> = request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(names, expected_tools);
        assert!(
            !request
                .messages
                .iter()
                .any(|message| format!("{message:?}").contains(&host_root)),
            "provider-visible history must not contain the host workspace path"
        );
    }

    let stored = h.stored_events();
    assert_eq!(
        event_kinds(&stored),
        vec![
            "usage",
            "tool_call",
            "approval",
            "tool_result",
            "usage",
            "tool_call",
            "tool_result",
            "text",
            "usage",
            "done"
        ]
    );
    let payloads = event_values(&stored);
    assert_eq!(payloads[3]["data"]["name"], EDIT_FILE_TOOL);
    assert_eq!(
        payloads[3]["data"]["bytes"],
        messages[1]["content"].as_str().unwrap().len() as u64
    );
    assert_eq!(payloads[6]["data"]["name"], SEARCH_FILES_TOOL);
    assert_eq!(payloads[6]["data"]["bytes"], search_content.len() as u64);
    assert!(
        !payloads[6]["data"]["content"]
            .as_str()
            .unwrap()
            .contains(&host_root)
    );
    assert_eq!(
        h.published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn approval_route_edit_executes_with_edited_arguments_from_object_or_string() {
    for (label, arguments) in [
        ("object", json!({"value": "edited"})),
        ("json string", json!(r#"{"value":"edited"}"#)),
    ] {
        let mut h = start_approval_turn().await;
        let (status, body) = submit_approval(
            &h.app,
            &h.token,
            &h.session_id,
            "call_1",
            &json!({"decision": "edit", "arguments": arguments, "reason": "adjusted"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label}: {body}");
        assert_eq!(
            body,
            json!({"success": true, "data": {"accepted": true}}),
            "{label}"
        );

        let data = h.finish().await;
        assert_eq!(data["status"], "completed", "{label}");
        assert_eq!(
            h.recorded_calls(),
            vec![json!({"value": "edited"})],
            "{label}: the tool must receive the edited arguments"
        );
        let messages = data["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3, "{label}");
        assert_eq!(messages[1]["role"], "tool", "{label}");
        assert_eq!(messages[1]["content"], "guarded result", "{label}");
        let requests = h.mock.recorded_requests();
        assert_eq!(requests.len(), 2, "{label}");
        assert_eq!(
            requests[1].messages.last(),
            Some(&ProviderMessage::Tool {
                tool_call_id: "call_1".to_owned(),
                content: "guarded result".to_owned(),
                is_error: false,
            }),
            "{label}"
        );

        let stored = h.stored_events();
        assert_eq!(
            event_kinds(&stored),
            vec![
                "usage",
                "tool_call",
                "approval",
                "tool_result",
                "text",
                "usage",
                "done"
            ],
            "{label}"
        );
        let payloads = event_values(&stored);
        assert_eq!(
            payloads[1]["data"]["arguments"], r#"{"value":"original"}"#,
            "{label}: tool_call keeps the model's original arguments"
        );
        assert_eq!(
            payloads[2]["data"]["arguments"], r#"{"value":"original"}"#,
            "{label}: approval event keeps the original arguments"
        );
        assert_eq!(payloads[3]["data"]["content"], "guarded result", "{label}");
        assert!(payloads[3]["data"].get("error").is_none(), "{label}");
    }
}

#[tokio::test]
async fn approval_route_enforces_scope_auth_and_single_use() {
    let mut h = start_approval_turn().await;
    let (bob, bob_token) =
        seed_password_user(&h.store, "bob-approval@example.com", "bob-pass", "member");
    assert_eq!(bob.tenant_id, h.owner_tenant);
    let (carol, carol_token) = seed_tenant_user(&h.store, "carol-approval@example.com", 2);
    assert_eq!(carol.tenant_id, 2);
    let (_readonly, readonly_token) = seed_password_user(
        &h.store,
        "readonly-approval@example.com",
        "readonly-pass",
        "readonly",
    );

    let uri = format!("/v1/sessions/{}/approvals/call_1", h.session_id);
    let approve = json!({"decision": "approve"});

    // 未认证 / 无效令牌 -> 401；readonly -> 403；都不消费票据。
    let (status, body) = send(&h.app, post_json(&uri, &approve)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = send(
        &h.app,
        with_token(post_json(&uri, &approve), "chiron_not-a-real-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) =
        submit_approval(&h.app, &readonly_token, &h.session_id, "call_1", &approve).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden");

    // 同租户他人、其他租户、错误会话、错误 tool_call_id -> 一致的 404，不泄漏票据。
    for (label, token, session_id, call_id) in [
        (
            "same-tenant other user",
            bob_token.as_str(),
            h.session_id.as_str(),
            "call_1",
        ),
        (
            "other tenant",
            carol_token.as_str(),
            h.session_id.as_str(),
            "call_1",
        ),
        (
            "other session",
            h.token.as_str(),
            "sess_not_this_turn",
            "call_1",
        ),
        (
            "missing ticket",
            h.token.as_str(),
            h.session_id.as_str(),
            "call_missing",
        ),
    ] {
        let (status, body) = submit_approval(&h.app, token, session_id, call_id, &approve).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert_eq!(body["code"], "not_found", "{label}");
    }
    assert!(h.recorded_calls().is_empty());
    assert!(
        !h.turn_task.is_finished(),
        "scope/auth failures must not consume the pending ticket"
    );

    // 当前用户 + 租户 + 会话 + 票据才可决定。
    let (status, body) = submit_approval(&h.app, &h.token, &h.session_id, "call_1", &approve).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 已消费票据即使回合尚未收尾也立即不可再决定。
    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "reject"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");

    let data = h.finish().await;
    assert_eq!(data["status"], "completed");
    assert_eq!(h.recorded_calls(), vec![json!({"value": "original"})]);
    // 回合结束后再次提交 -> 404。
    let (status, body) = submit_approval(&h.app, &h.token, &h.session_id, "call_1", &approve).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn approval_route_rejects_invalid_bodies_without_consuming_the_ticket() {
    let mut h = start_approval_turn().await;
    let invalid_bodies = [
        json!({}),
        json!({"decision": "maybe"}),
        json!({"decision": "APPROVE"}),
        json!({"decision": 1}),
        json!({"decision": null}),
        json!({"decision": "edit"}),
        json!({"decision": "edit", "arguments": null}),
        json!({"decision": "edit", "arguments": "not json"}),
        json!({"decision": "edit", "arguments": "[1,2]"}),
        json!({"decision": "edit", "arguments": "null"}),
        json!({"decision": "edit", "arguments": [1, 2]}),
        json!({"decision": "edit", "arguments": 42}),
        json!({"decision": "approve", "arguments": "[1,2]"}),
        json!({"decision": "approve", "arguments": 42}),
        json!({"decision": "approve", "extra": true}),
        json!({"decision": "approve", "reason": 123}),
        json!([]),
        json!("approve"),
        json!(null),
        json!(42),
    ];
    for body in invalid_bodies {
        let (status, response) =
            submit_approval(&h.app, &h.token, &h.session_id, "call_1", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {body}: {response}");
        assert_eq!(
            response,
            json!({
                "success": false,
                "code": "bad_request",
                "error": "invalid request body",
                "message": "invalid request body",
            }),
            "body {body}"
        );
    }
    let uri = format!("/v1/sessions/{}/approvals/call_1", h.session_id);
    for raw in ["", "{not json", r#"{"decision":"approve"} trailing"#] {
        let (status, response) = send(&h.app, with_token(post_raw_json(&uri, raw), &h.token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "raw {raw:?}: {response}");
        assert_eq!(response["code"], "bad_request", "raw {raw:?}");
    }
    let (status, response) = send(&h.app, with_token(request("POST", &uri), &h.token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");

    // 非法请求都没有消费票据或推进回合；随后合法决定仍能成功。
    assert!(h.recorded_calls().is_empty());
    assert!(!h.turn_task.is_finished());
    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = h.finish().await;
    assert_eq!(data["status"], "completed");
}

/// 进入建流后通知测试，然后永久挂起的 Provider。
struct SignallingPendingProvider {
    started: Arc<Notify>,
}

impl Provider for SignallingPendingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            std::future::pending::<Result<ProviderStream, ProviderError>>().await
        })
    }
}

#[tokio::test]
async fn cancel_route_cancels_a_pending_turn_and_cleans_up_active_state() {
    let started = Arc::new(Notify::new());
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(Arc::new(SignallingPendingProvider {
                started: Arc::clone(&started),
            }))
            .with_model("cancel-model"),
        ),
        // 远大于测试超时：请求必须由 cancel 路由结束，而不是回合超时。
        Duration::from_secs(30),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let (bob, bob_token) =
        seed_password_user(&store, "bob-cancel@example.com", "bob-pass", "member");
    assert_eq!(bob.tenant_id, owner_tenant);
    let (_readonly, readonly_token) = seed_password_user(
        &store,
        "readonly-cancel@example.com",
        "readonly-pass",
        "readonly",
    );
    let session_id = create_session(&app, &token, "cancel pending").await;
    append_user_message(&app, &token, &session_id, "hang").await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let mut turn_task = spawn_turn(&app, &token, &session_id);
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("provider stream must start");

    let cancel_uri = format!("/v1/sessions/{session_id}/cancel");
    // 未认证 / 无效令牌 -> 401；readonly -> 403；同租户他人同 session_id -> 404。
    let (status, body) = send(&app, post_json(&cancel_uri, &json!({}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = send(
        &app,
        with_token(
            post_json(&cancel_uri, &json!({})),
            "chiron_not-a-real-token",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, body) = post_cancel(&app, &readonly_token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = post_cancel(&app, &bob_token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");

    // 请求体只接受 `{}`：带字段对象、数组/标量/null、空体或非法 JSON 都是 400。
    for invalid in [
        json!({"force": true}),
        json!([]),
        json!(null),
        json!("cancel"),
    ] {
        let (status, body) = post_cancel(&app, &token, &session_id, Some(invalid.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {invalid}: {body}");
        assert_eq!(body["code"], "bad_request");
    }
    let (status, body) = post_cancel(&app, &token, &session_id, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = send(
        &app,
        with_token(post_raw_json(&cancel_uri, "{not json"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        !turn_task.is_finished(),
        "rejected cancel requests must not cancel the active turn"
    );

    // 当前用户取消最新 active 回合。
    let (status, body) = post_cancel(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"cancelled": true}}));

    let (status, body) = tokio::time::timeout(Duration::from_secs(3), &mut turn_task)
        .await
        .expect("cancelled turn must return promptly")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = body["data"].clone();
    assert_eq!(data["status"], "cancelled");
    assert!(data["error"].is_null());
    assert_eq!(data["input_tokens"], 0);
    assert_eq!(data["output_tokens"], 0);
    assert!(data["messages"].as_array().expect("messages").is_empty());
    let turn_id = data["turn_id"].as_str().expect("turn id").to_owned();

    // 事件含 cancelled 终态，先落库再发布的负载一致；回合落 cancelled 且不残留消息。
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(event_kinds(&stored), vec!["cancelled"]);
    let payloads = event_values(&stored);
    assert_eq!(payloads[0]["type"], "cancelled");
    assert_eq!(payloads[0]["seq"], 1);
    assert_eq!(payloads[0]["id"], format!("{turn_id}:1"));
    let mut published = Vec::new();
    while let Ok(event) = subscription.try_recv() {
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        published.push(event.payload().to_owned());
    }
    assert_eq!(
        published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );

    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, turn_id);
    assert_eq!(turns[0].status, StoreTurnStatus::Cancelled);
    assert_eq!(turns[0].error, None);
    assert!(turns[0].finished_at.is_some());
    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "user");

    // 回合完成并清理后再次取消 -> 404；其他用户始终 404。
    let (status, body) = post_cancel(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
    let (status, body) = post_cancel(&app, &bob_token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn cancel_route_ends_a_turn_waiting_for_approval_and_invalidates_the_ticket() {
    let mut h = start_approval_turn().await;
    assert_eq!(
        published_event_kinds(&h.published),
        vec!["usage", "tool_call", "approval"]
    );
    assert!(h.recorded_calls().is_empty());

    let (status, body) = post_cancel(&h.app, &h.token, &h.session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"success": true, "data": {"cancelled": true}}));

    let data = h.finish().await;
    assert_eq!(data["status"], "cancelled");
    assert!(data["error"].is_null());
    assert!(
        h.recorded_calls().is_empty(),
        "the guarded tool must not execute after cancellation"
    );
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[1]["role"], "tool");
    let cancelled_tool: Value = serde_json::from_str(
        messages[1]["content"]
            .as_str()
            .expect("cancelled tool content"),
    )
    .expect("cancelled tool error json");
    assert_eq!(cancelled_tool["error"], "tool call cancelled");

    let stored = h.stored_events();
    assert_eq!(
        event_kinds(&stored),
        vec!["usage", "tool_call", "approval", "cancelled"]
    );
    let payloads = event_values(&stored);
    for (index, payload) in payloads.iter().enumerate() {
        assert_eq!(payload["seq"], index as u64 + 1);
    }
    assert_eq!(
        h.published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
    let turns = h
        .store
        .list_turns_for(&h.scope(), &h.session_id)
        .expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Cancelled);
    assert_eq!(turns[0].error, None);
    assert!(turns[0].finished_at.is_some());

    // 取消后票据失效：再提交 approve -> 404；再次取消 -> 404。
    let (status, body) = submit_approval(
        &h.app,
        &h.token,
        &h.session_id,
        "call_1",
        &json!({"decision": "approve"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = post_cancel(&h.app, &h.token, &h.session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "not_found");
}

/// 一进入执行就通知测试并永久挂起的工具。
struct HangingTool {
    started: Arc<Notify>,
}

impl Tool for HangingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "hang".to_owned(),
            description: "never finishes".to_owned(),
            parameters: json!({"type": "object"}),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            std::future::pending::<Result<String, ToolError>>().await
        })
    }
}

#[tokio::test]
async fn cancel_route_stops_a_hanging_tool_and_persists_the_cancelled_tool_call() {
    let started = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry
        .register(
            HangingTool {
                started: Arc::clone(&started),
            },
            false,
        )
        .expect("register hanging tool");
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(ToolCall::new("call_hang", "hang", "{}"), 2, 1),
        text_step("unreachable", 1, 1),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(
            AgentService::new(mock.clone())
                .with_model("hang-model")
                .with_tools(Arc::new(registry)),
        ),
        Duration::from_secs(30),
    );
    let app = app_for(&state);
    let (token, owner_json) = bootstrap_owner(&app).await;
    let owner_id = owner_json["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner_json["tenant_id"].as_i64().expect("owner tenant");
    let owner = owner_user(&store);
    let session_id = create_session(&app, &token, "cancel hanging tool").await;
    append_user_message(&app, &token, &session_id, "hang in the tool").await;
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let mut turn_task = spawn_turn(&app, &token, &session_id);
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("hanging tool must start");
    let (status, body) = post_cancel(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(3), &mut turn_task)
        .await
        .expect("cancelled hanging tool must return promptly")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = body["data"].clone();
    assert_eq!(data["status"], "cancelled");
    assert_eq!(
        mock.recorded_requests().len(),
        1,
        "no second model call after cancellation"
    );
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[1]["role"], "tool");
    let cancelled_tool: Value = serde_json::from_str(
        messages[1]["content"]
            .as_str()
            .expect("cancelled tool content"),
    )
    .expect("cancelled tool error json");
    assert_eq!(cancelled_tool["error"], "tool call cancelled");

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = stored_events(&store, &scope, &session_id);
    assert_eq!(
        event_kinds(&stored),
        vec!["usage", "tool_call", "cancelled"]
    );
    let mut published = Vec::new();
    while let Ok(event) = subscription.try_recv() {
        assert_eq!(event.scope(), &EventScope::for_session(&owner, &session_id));
        published.push(event.payload().to_owned());
    }
    assert_eq!(
        published,
        stored
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    );
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, StoreTurnStatus::Cancelled);
    assert!(turns[0].finished_at.is_some());

    let (status, _) = post_cancel(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// 工具历史回放、同会话回合串行化与启动恢复
// ---------------------------------------------------------------------------

/// 打开指定路径的临时 SQLite，并构造带 Agent 的网关状态与路由（用于重启场景）。
fn sqlite_state_at(
    path: &std::path::Path,
    agent: AgentService,
) -> (Arc<SqliteStore>, AppState, Router) {
    let store = Arc::new(SqliteStore::open(path).expect("open temporary sqlite store"));
    store.migrate().expect("migrate temporary sqlite store");
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(agent);
    let app = app_for(&state);
    (store, state, app)
}

/// 等待当前会话事件流上的 `approval` 事件，期间不允许出现终态事件。
async fn wait_for_approval(subscription: &mut EventSubscription) -> Value {
    loop {
        let event = next_published_event(subscription).await;
        let payload: Value = serde_json::from_str(event.payload()).expect("event json");
        let kind = payload["type"].as_str().unwrap_or_default();
        if kind == "approval" {
            return payload;
        }
        assert!(
            !matches!(kind, "done" | "cancelled" | "error"),
            "turn reached terminal event {kind} before asking for approval: {payload}"
        );
    }
}

/// 回显 `value` 参数并记录调用参数的测试工具（用于断言审批编辑后的参数确实生效）。
struct EchoValueTool {
    name: &'static str,
    calls: Arc<Mutex<Vec<Map<String, Value>>>>,
}

impl Tool for EchoValueTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: "echo the value argument".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": { "value": { "type": "string" } },
                "required": ["value"],
            }),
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
            calls.lock().expect("tool calls mutex").push(arguments);
            Ok::<String, ToolError>(value)
        })
    }
}

/// 总是失败的测试工具：验证 `is_error = true` 的工具结果可回放。
struct FailingTool {
    name: &'static str,
}

impl Tool for FailingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: "always fails".to_owned(),
            parameters: json!({"type": "object"}),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err::<String, ToolError>(ToolError::new("tool exploded")) })
    }
}

/// 第一次调用通知后永久挂起、之后每次返回固定文本的 Provider：验证不同会话可并发。
struct FirstPendingThenTextProvider {
    first_started: Arc<Notify>,
    calls: AtomicUsize,
}

impl FirstPendingThenTextProvider {
    fn new(first_started: Arc<Notify>) -> Self {
        Self {
            first_started,
            calls: AtomicUsize::new(0),
        }
    }
}

impl Provider for FirstPendingThenTextProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let first_started = Arc::clone(&self.first_started);
        Box::pin(async move {
            if index == 0 {
                first_started.notify_one();
                return std::future::pending::<Result<ProviderStream, ProviderError>>().await;
            }
            Ok(Box::pin(futures_util::stream::iter([
                ProviderEvent::TextDelta("parallel ok".to_owned()),
                ProviderEvent::Finished {
                    finish_reason: Some("stop".to_owned()),
                    usage: Usage {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                },
            ])) as ProviderStream)
        })
    }
}

#[tokio::test]
async fn tool_history_replays_assistant_tool_calls_and_tool_results_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("chiron.db");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let registry = tool_registry(vec![(
        RecordingTool::new("guarded", "guarded result", Arc::clone(&calls)),
        true,
    )]);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_1", "guarded", r#"{"value":"original"}"#),
            3,
            2,
        ),
        text_step("finished after approval", 4, 1),
        text_step("second turn reply", 5, 2),
    ]));

    let (owner_id, owner_tenant, session_id, token) = {
        let (store, state, app) = sqlite_state_at(
            &db_path,
            AgentService::new(mock.clone())
                .with_model("history-model")
                .with_tools(Arc::clone(&registry)),
        );
        let (token, owner) = bootstrap_owner(&app).await;
        let owner_id = owner["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
        let session_id = create_session(&app, &token, "history replay").await;
        append_user_message(&app, &token, &session_id, "use the guarded tool").await;
        let owner = owner_user(&store);
        let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);
        let turn_task = spawn_turn(&app, &token, &session_id);

        let approval = wait_for_approval(&mut subscription).await;
        assert_eq!(approval["data"]["id"], "call_1");
        let (status, body) = submit_approval(
            &app,
            &token,
            &session_id,
            "call_1",
            &json!({"decision": "approve"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = tokio::time::timeout(Duration::from_secs(5), turn_task)
            .await
            .expect("turn must finish")
            .expect("turn task must not panic");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "completed");
        assert_eq!(recorded_calls(&calls), vec![json!({"value": "original"})]);

        let scope = SessionScope::new(&owner_id, owner_tenant);
        let stored = store
            .list_messages_for(&scope, &session_id)
            .expect("stored messages");
        assert_eq!(
            stored
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "tool", "assistant"]
        );
        assert_eq!(stored[0].metadata, None);
        assert_eq!(
            serde_json::from_str::<Value>(
                stored[1].metadata.as_deref().expect("assistant metadata")
            )
            .expect("assistant metadata json"),
            json!({
                "tool_calls": [{
                    "id": "call_1",
                    "name": "guarded",
                    "arguments": "{\"value\":\"original\"}",
                }]
            })
        );
        assert_eq!(
            serde_json::from_str::<Value>(stored[2].metadata.as_deref().expect("tool metadata"))
                .expect("tool metadata json"),
            json!({"tool_call_id": "call_1", "is_error": false})
        );
        assert_eq!(
            stored[3].metadata, None,
            "plain assistant message must not write metadata"
        );
        (owner_id, owner_tenant, session_id, token)
    };

    // 重新打开同一数据库（模拟进程重启）并继续新回合。
    let (store, _state, app) = sqlite_state_at(
        &db_path,
        AgentService::new(mock.clone())
            .with_model("history-model")
            .with_tools(registry),
    );
    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored_turns = store
        .list_turns_for(&scope, &session_id)
        .expect("turns after restart");
    assert_eq!(stored_turns.len(), 1);
    assert_eq!(stored_turns[0].status, StoreTurnStatus::Completed);

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "second turn reply");

    // 对外 HTTP 形状只投影白名单工具字段，不泄漏内部 metadata。
    let (status, list) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 5);
    assert_eq!(
        items
            .iter()
            .map(|item| item["role"].as_str().expect("role"))
            .collect::<Vec<_>>(),
        vec!["user", "assistant", "tool", "assistant", "assistant"]
    );
    for item in items {
        assert!(
            item.get("metadata").is_none(),
            "metadata must not leak to clients: {item}"
        );
    }
    assert_eq!(
        items[1]["tool_calls"],
        json!([{
            "id": "call_1",
            "name": "guarded",
            "arguments": "{\"value\":\"original\"}",
        }])
    );
    assert!(items[1].get("tool_call_id").is_none());
    assert!(items[1].get("is_error").is_none());
    assert!(items[2].get("tool_calls").is_none());
    assert_eq!(items[2]["tool_call_id"], "call_1");
    assert_eq!(items[2]["is_error"], false);
    for item in [&items[0], &items[3], &items[4]] {
        assert_eq!(
            sorted_keys(item),
            vec!["content", "created_at", "id", "role", "seq", "session_id"]
        );
    }
    assert_eq!(
        sorted_keys(&items[1]),
        vec![
            "content",
            "created_at",
            "id",
            "role",
            "seq",
            "session_id",
            "tool_calls",
        ]
    );
    assert_eq!(
        sorted_keys(&items[2]),
        vec![
            "content",
            "created_at",
            "id",
            "is_error",
            "role",
            "seq",
            "session_id",
            "tool_call_id",
        ]
    );
    for message in data["messages"].as_array().expect("turn messages") {
        assert!(message.get("metadata").is_none());
        assert_eq!(
            sorted_keys(message),
            vec!["content", "created_at", "id", "role", "seq", "session_id"]
        );
    }

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].messages,
        vec![ProviderMessage::User("use the guarded tool".to_owned())]
    );
    assert_eq!(
        requests[1].messages,
        vec![
            ProviderMessage::User("use the guarded tool".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall::new(
                    "call_1",
                    "guarded",
                    r#"{"value":"original"}"#,
                )],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_1".to_owned(),
                content: "guarded result".to_owned(),
                is_error: false,
            },
        ]
    );
    assert_eq!(
        requests[2].messages,
        vec![
            ProviderMessage::User("use the guarded tool".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall::new(
                    "call_1",
                    "guarded",
                    r#"{"value":"original"}"#,
                )],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_1".to_owned(),
                content: "guarded result".to_owned(),
                is_error: false,
            },
            ProviderMessage::Assistant {
                content: "finished after approval".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn tool_history_replays_rejected_and_failed_tool_results_as_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("chiron.db");
    let guarded_calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            RecordingTool::new("guarded", "guarded result", Arc::clone(&guarded_calls)),
            true,
        )
        .expect("register guarded tool");
    registry
        .register(FailingTool { name: "boom" }, false)
        .expect("register failing tool");
    let registry = Arc::new(registry);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_reject", "guarded", r#"{"value":"original"}"#),
            1,
            1,
        ),
        text_step("handled rejection", 1, 1),
        tool_call_step(ToolCall::new("call_fail", "boom", r#"{"value":"x"}"#), 1, 1),
        text_step("handled failure", 1, 1),
        text_step("final check", 1, 1),
    ]));
    let (store, state, app) = sqlite_state_at(
        &db_path,
        AgentService::new(mock.clone())
            .with_model("history-model")
            .with_tools(registry),
    );
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "rejected tool history").await;
    append_user_message(&app, &token, &session_id, "try tools").await;
    let owner = owner_user(&store);
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let turn_task = spawn_turn(&app, &token, &session_id);
    let approval = wait_for_approval(&mut subscription).await;
    assert_eq!(approval["data"]["id"], "call_reject");
    let (status, body) = submit_approval(
        &app,
        &token,
        &session_id,
        "call_reject",
        &json!({"decision": "reject", "reason": "not allowed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(5), turn_task)
        .await
        .expect("rejected turn must finish")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert!(
        recorded_calls(&guarded_calls).is_empty(),
        "rejected tool must not execute"
    );

    // 第二回合调用会报错的工具；工具错误不使回合失败，但结果以 is_error=true 落库。
    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    let messages = data["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "assistant");
    assert_eq!(messages[0]["content"], "");
    assert_eq!(messages[1]["role"], "tool");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "handled failure");

    // 第三回合只发文本；Provider 必须能看到前两次工具结果及其错误标记。
    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "final check");

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = store
        .list_messages_for(&scope, &session_id)
        .expect("stored messages");
    assert_eq!(
        stored
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        vec![
            "user",
            "assistant",
            "tool",
            "assistant",
            "assistant",
            "tool",
            "assistant",
            "assistant",
        ]
    );
    let rejected = stored
        .iter()
        .find(|message| message.content.contains("denied by user"))
        .expect("rejected tool message");
    assert_eq!(
        serde_json::from_str::<Value>(
            rejected
                .metadata
                .as_deref()
                .expect("rejected tool metadata")
        )
        .expect("rejected tool metadata json"),
        json!({"tool_call_id": "call_reject", "is_error": true})
    );
    let failed = stored
        .iter()
        .find(|message| message.content.contains("tool exploded"))
        .expect("failed tool message");
    assert_eq!(
        serde_json::from_str::<Value>(failed.metadata.as_deref().expect("failed tool metadata"))
            .expect("failed tool metadata json"),
        json!({"tool_call_id": "call_fail", "is_error": true})
    );

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 5);
    let final_history = &requests[4].messages;
    let expected_history = [
        ProviderMessage::User("try tools".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![ToolCall::new(
                "call_reject",
                "guarded",
                r#"{"value":"original"}"#,
            )],
        },
        ProviderMessage::Tool {
            tool_call_id: "call_reject".to_owned(),
            content: r#"{"error":"Tool 'guarded' denied by user: not allowed"}"#.to_owned(),
            is_error: true,
        },
        ProviderMessage::Assistant {
            content: "handled rejection".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![ToolCall::new("call_fail", "boom", r#"{"value":"x"}"#)],
        },
        ProviderMessage::Tool {
            tool_call_id: "call_fail".to_owned(),
            content: r#"{"error":"tool 'boom' failed: tool exploded"}"#.to_owned(),
            is_error: true,
        },
        ProviderMessage::Assistant {
            content: "handled failure".to_owned(),
            tool_calls: Vec::new(),
        },
    ];
    assert_eq!(final_history.as_slice(), expected_history.as_slice());
}

#[tokio::test]
async fn tool_history_replays_edited_tool_execution_results() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("chiron.db");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            EchoValueTool {
                name: "guarded",
                calls: Arc::clone(&calls),
            },
            true,
        )
        .expect("register echo tool");
    let registry = Arc::new(registry);
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(
            ToolCall::new("call_edit", "guarded", r#"{"value":"original"}"#),
            2,
            1,
        ),
        text_step("edited result handled", 3, 1),
        text_step("after edit", 4, 1),
    ]));
    let (store, state, app) = sqlite_state_at(
        &db_path,
        AgentService::new(mock.clone())
            .with_model("history-model")
            .with_tools(registry),
    );
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "edited tool history").await;
    append_user_message(&app, &token, &session_id, "edit the call").await;
    let owner = owner_user(&store);
    let mut subscription = state.event_bus().subscribe_for_session(&owner, &session_id);

    let turn_task = spawn_turn(&app, &token, &session_id);
    let approval = wait_for_approval(&mut subscription).await;
    assert_eq!(approval["data"]["id"], "call_edit");
    assert_eq!(approval["data"]["arguments"], r#"{"value":"original"}"#);
    let (status, body) = submit_approval(
        &app,
        &token,
        &session_id,
        "call_edit",
        &json!({"decision": "edit", "arguments": {"value": "edited"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(5), turn_task)
        .await
        .expect("edited turn must finish")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(recorded_calls(&calls), vec![json!({"value": "edited"})]);

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "after edit");

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let stored = store
        .list_messages_for(&scope, &session_id)
        .expect("stored messages");
    assert_eq!(stored[2].role, "tool");
    assert_eq!(stored[2].content, "edited");
    assert_eq!(
        serde_json::from_str::<Value>(stored[2].metadata.as_deref().expect("edited tool metadata"))
            .expect("edited tool metadata json"),
        json!({"tool_call_id": "call_edit", "is_error": false})
    );

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 3);
    // 审批 edit 后的参数与工具结果一致，后续历史回放使用编辑后的参数。
    assert_eq!(
        requests[2].messages,
        vec![
            ProviderMessage::User("edit the call".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall::new(
                    "call_edit",
                    "guarded",
                    r#"{"value":"edited"}"#,
                )],
            },
            ProviderMessage::Tool {
                tool_call_id: "call_edit".to_owned(),
                content: "edited".to_owned(),
                is_error: false,
            },
            ProviderMessage::Assistant {
                content: "edited result handled".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn legacy_and_invalid_metadata_history_falls_back_without_blocking_text_turns() {
    let mock = Arc::new(MockProvider::new(vec![text_step("plain answer", 2, 1)]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("history-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "legacy history").await;
    let scope = SessionScope::new(&owner_id, owner_tenant);

    // 预置旧消息（无 metadata）与损坏/部分非法的 metadata，模拟历史数据。
    let user = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("user", "legacy question"),
        )
        .expect("seed user");
    let legacy_assistant = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("assistant", "legacy answer"),
        )
        .expect("seed legacy assistant");
    let legacy_tool = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("tool", "legacy tool output"),
        )
        .expect("seed legacy tool");
    let corrupt_assistant = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("assistant", "corrupt metadata answer").with_metadata("not-json"),
        )
        .expect("seed corrupt assistant");
    let bad_tool = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("tool", "bad tool metadata output")
                .with_metadata(r#"{"tool_call_id":7,"is_error":"yes"}"#),
        )
        .expect("seed bad tool");
    let partial_calls = store
        .append_message_for(
            &scope,
            &session_id,
            StoreNewMessage::new("assistant", "partial valid calls").with_metadata(
                r#"{"tool_calls":[{"id":"ok","name":"echo","arguments":"{}"},{"id":"","name":"bad","arguments":"{}"}]}"#,
            ),
        )
        .expect("seed partial calls");

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "plain answer");

    // 旧消息、损坏 metadata 与部分非法 metadata：GET /messages 仍 200，且只安全回退为普通字段。
    let (status, list) = send(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 7);
    assert_eq!(
        items
            .iter()
            .map(|item| item["role"].as_str().expect("role"))
            .collect::<Vec<_>>(),
        vec![
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "assistant",
            "assistant"
        ]
    );
    for item in items {
        assert!(
            item.get("metadata").is_none(),
            "raw metadata must not leak: {item}"
        );
        assert_eq!(
            sorted_keys(item),
            vec!["content", "created_at", "id", "role", "seq", "session_id"],
            "legacy/corrupt metadata must not add or forge tool fields: {item}"
        );
    }
    let serialized = list.to_string();
    assert!(!serialized.contains("not-json"));
    assert!(!serialized.contains("\"tool_calls\""));

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![
            ProviderMessage::User("legacy question".to_owned()),
            ProviderMessage::Assistant {
                content: "legacy answer".to_owned(),
                tool_calls: Vec::new(),
            },
            ProviderMessage::Tool {
                tool_call_id: legacy_tool.id.clone(),
                content: "legacy tool output".to_owned(),
                is_error: false,
            },
            ProviderMessage::Assistant {
                content: "corrupt metadata answer".to_owned(),
                tool_calls: Vec::new(),
            },
            ProviderMessage::Tool {
                tool_call_id: bad_tool.id.clone(),
                content: "bad tool metadata output".to_owned(),
                is_error: false,
            },
            ProviderMessage::Assistant {
                content: "partial valid calls".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
    // 旧消息不写 metadata；损坏记录原样保留，由回放时的安全回退处理。
    assert_eq!(user.metadata, None);
    assert_eq!(legacy_assistant.metadata, None);
    assert_eq!(legacy_tool.metadata, None);
    assert_eq!(corrupt_assistant.metadata.as_deref(), Some("not-json"));
    assert!(partial_calls.metadata.is_some());
}

#[test]
fn sqlite_agent_metadata_roundtrip_is_scoped_and_projects_whitelisted_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    let auth = SqliteAuthStore::new(Arc::clone(&store));
    let alice = auth
        .create_user(NewUser::with_password(
            "alice-meta@example.com",
            "alice-pass",
        ))
        .expect("create alice");
    let bob = auth
        .create_user(NewUser::with_password("bob-meta@example.com", "bob-pass"))
        .expect("create bob");
    let sessions = SqliteSessionStore::new(Arc::clone(&store));
    let session = sessions
        .try_create(
            &alice,
            NewSession {
                title: "metadata".to_owned(),
            },
        )
        .expect("create alice session");
    let assistant_metadata = r#"{"secret":"assistant-secret","tool_calls":[{"id":"call_1","name":"echo","arguments":"{\"value\":\"x\"}","hidden":"argument-secret"}],"unknown":{"nested":true}}"#;
    let tool_metadata =
        r#"{"secret":"tool-secret","tool_call_id":"call_1","is_error":true,"unknown":true}"#;

    // 其他用户写入带 metadata 的 Agent 消息仍按不可见处理，不产生任何行。
    assert_eq!(
        sessions.try_append_agent_message_with_metadata(
            &bob,
            &session.id,
            AgentMessageRole::Assistant,
            "",
            Some(assistant_metadata),
        ),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_list_agent_messages(&bob, &session.id),
        MessageOutcome::NotFound
    );
    let MessageOutcome::Ok(assistant) = sessions.try_append_agent_message_with_metadata(
        &alice,
        &session.id,
        AgentMessageRole::Assistant,
        "",
        Some(assistant_metadata),
    ) else {
        panic!("owner must append assistant message with metadata");
    };
    let MessageOutcome::Ok(tool) = sessions.try_append_agent_message_with_metadata(
        &alice,
        &session.id,
        AgentMessageRole::Tool,
        "tool result",
        Some(tool_metadata),
    ) else {
        panic!("owner must append tool message with metadata");
    };
    let MessageOutcome::Ok(legacy) = sessions.try_append_agent_message(
        &alice,
        &session.id,
        AgentMessageRole::Assistant,
        "legacy answer",
    ) else {
        panic!("owner must append legacy assistant message");
    };

    let agent_messages = match sessions.try_list_agent_messages(&alice, &session.id) {
        MessageOutcome::Ok(messages) => messages,
        other => panic!("unexpected list outcome: {other:?}"),
    };
    assert_eq!(
        agent_messages,
        vec![
            AgentMessageRecord {
                id: assistant.id.clone(),
                seq: 1,
                role: "assistant".to_owned(),
                content: String::new(),
                metadata: Some(assistant_metadata.to_owned()),
            },
            AgentMessageRecord {
                id: tool.id.clone(),
                seq: 2,
                role: "tool".to_owned(),
                content: "tool result".to_owned(),
                metadata: Some(tool_metadata.to_owned()),
            },
            AgentMessageRecord {
                id: legacy.id.clone(),
                seq: 3,
                role: "assistant".to_owned(),
                content: "legacy answer".to_owned(),
                metadata: None,
            },
        ]
    );

    // 对外消息列表只携带白名单工具字段，不包含原始 metadata 或未知键。
    let MessageOutcome::Ok(public) = sessions.try_list_messages(&alice, &session.id) else {
        panic!("owner must list public messages");
    };
    assert_eq!(
        public.items,
        vec![assistant.clone(), tool.clone(), legacy.clone()]
    );
    let encoded = serde_json::to_value(&public.items[0]).expect("serialize message");
    assert!(encoded.get("metadata").is_none());
    assert_eq!(
        encoded,
        json!({
            "id": assistant.id.clone(),
            "session_id": session.id.clone(),
            "seq": 1,
            "role": "assistant",
            "content": "",
            "created_at": assistant.created_at.clone(),
            "tool_calls": [{
                "id": "call_1",
                "name": "echo",
                "arguments": "{\"value\":\"x\"}",
            }],
        })
    );
    let encoded_assistant = encoded.to_string();
    assert!(!encoded_assistant.contains("secret"));
    assert!(!encoded_assistant.contains("hidden"));
    assert!(!encoded_assistant.contains("metadata"));
    let encoded_tool = serde_json::to_value(&public.items[1]).expect("serialize tool message");
    assert_eq!(
        encoded_tool,
        json!({
            "id": tool.id.clone(),
            "session_id": session.id.clone(),
            "seq": 2,
            "role": "tool",
            "content": "tool result",
            "created_at": tool.created_at.clone(),
            "tool_call_id": "call_1",
            "is_error": true,
        })
    );
    let encoded_legacy = serde_json::to_value(&public.items[2]).expect("serialize legacy message");
    assert_eq!(
        encoded_legacy,
        json!({
            "id": legacy.id.clone(),
            "session_id": session.id.clone(),
            "seq": 3,
            "role": "assistant",
            "content": "legacy answer",
            "created_at": legacy.created_at.clone(),
        })
    );

    // 角色隔离：user / assistant / tool 上放错角色的 metadata 不会被投影成工具字段。
    let scope = SessionScope::new(&alice.id, alice.tenant_id);
    let user_metadata = r#"{"tool_calls":[{"id":"forged","name":"forged","arguments":"{}"}],"tool_call_id":"forged","is_error":true,"secret":"user-secret"}"#;
    let assistant_wrong_metadata =
        r#"{"secret":"assistant-wrong-secret","tool_call_id":"forged","is_error":true}"#;
    let tool_wrong_metadata = r#"{"secret":"tool-wrong-secret","tool_calls":[{"id":"forged","name":"forged","arguments":"{}"}]}"#;
    let forged_user = store
        .append_message_for(
            &scope,
            &session.id,
            StoreNewMessage::new("user", "user with tool metadata").with_metadata(user_metadata),
        )
        .expect("seed user with metadata");
    let forged_assistant = store
        .append_message_for(
            &scope,
            &session.id,
            StoreNewMessage::new("assistant", "assistant with tool-result metadata")
                .with_metadata(assistant_wrong_metadata),
        )
        .expect("seed assistant with tool metadata");
    let forged_tool = store
        .append_message_for(
            &scope,
            &session.id,
            StoreNewMessage::new("tool", "tool with assistant metadata")
                .with_metadata(tool_wrong_metadata),
        )
        .expect("seed tool with assistant metadata");
    let MessageOutcome::Ok(public_after_roles) = sessions.try_list_messages(&alice, &session.id)
    else {
        panic!("owner must list public messages after role-mismatch records");
    };
    assert_eq!(public_after_roles.items.len(), 6);
    for (message, secret) in public_after_roles.items[3..].iter().zip([
        "user-secret",
        "assistant-wrong-secret",
        "tool-wrong-secret",
    ]) {
        let encoded = serde_json::to_value(message).expect("serialize role-mismatch message");
        let object = encoded.as_object().expect("message object");
        let mut keys = object.keys().map(String::as_str).collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["content", "created_at", "id", "role", "seq", "session_id"],
            "role-mismatch metadata must not add tool fields: {encoded}"
        );
        assert!(!encoded.to_string().contains(secret), "{encoded}");
    }
    let MessageOutcome::Ok(agent_after_roles) =
        sessions.try_list_agent_messages(&alice, &session.id)
    else {
        panic!("owner must list agent messages after role-mismatch records");
    };
    assert_eq!(agent_after_roles.len(), 6);
    assert_eq!(
        agent_after_roles[3].metadata.as_deref(),
        Some(user_metadata)
    );
    assert_eq!(
        agent_after_roles[4].metadata.as_deref(),
        Some(assistant_wrong_metadata)
    );
    assert_eq!(
        agent_after_roles[5].metadata.as_deref(),
        Some(tool_wrong_metadata)
    );
    for (public, stored) in
        public_after_roles.items[3..]
            .iter()
            .zip([&forged_user, &forged_assistant, &forged_tool])
    {
        assert_eq!(public.id, stored.id);
        assert_eq!(public.session_id, stored.session_id);
        assert_eq!(public.seq, stored.seq);
        assert_eq!(public.role, stored.role);
        assert_eq!(public.content, stored.content);
    }

    // metadata 确实落在 messages.metadata 列，旧接口写入的消息保持 NULL。
    let stored = store
        .list_messages_for(&scope, &session.id)
        .expect("stored messages");
    assert_eq!(stored[0].metadata.as_deref(), Some(assistant_metadata));
    assert_eq!(stored[1].metadata.as_deref(), Some(tool_metadata));
    assert_eq!(stored[2].metadata, None);
    assert_eq!(stored[3].metadata.as_deref(), Some(user_metadata));
    assert_eq!(
        stored[4].metadata.as_deref(),
        Some(assistant_wrong_metadata)
    );
    assert_eq!(stored[5].metadata.as_deref(), Some(tool_wrong_metadata));
    assert_eq!(
        sessions.try_list_agent_messages(&bob, &session.id),
        MessageOutcome::NotFound
    );
}

#[tokio::test]
async fn same_session_second_turn_is_409_without_side_effects_and_other_sessions_run() {
    let started = Arc::new(Notify::new());
    let provider = Arc::new(FirstPendingThenTextProvider::new(Arc::clone(&started)));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(provider.clone()).with_model("serial-model")),
        // 远大于测试超时：阻塞必须由取消路由解除。
        Duration::from_secs(30),
    );
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_a = create_session(&app, &token, "serial a").await;
    let session_b = create_session(&app, &token, "serial b").await;
    append_user_message(&app, &token, &session_a, "first turn").await;
    append_user_message(&app, &token, &session_b, "other session").await;
    let scope = SessionScope::new(&owner_id, owner_tenant);

    let mut first_task = spawn_turn(&app, &token, &session_a);
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first provider call must start");

    // 同会话第二个回合 -> 409，统一错误形状且不泄漏任何内部状态。
    let (status, body) = run_turn(&app, &token, &session_a, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        json!({
            "success": false,
            "code": ERROR_CODE_TURN_CONFLICT,
            "error": ERROR_MESSAGE_TURN_CONFLICT,
            "message": ERROR_MESSAGE_TURN_CONFLICT,
        })
    );
    // 不创建回合、不写消息/事件、不调用 Provider。
    assert_eq!(
        store
            .list_turns_for(&scope, &session_a)
            .expect("turns for session a")
            .len(),
        1
    );
    assert_eq!(
        store
            .list_messages_for(&scope, &session_a)
            .expect("messages for session a")
            .len(),
        1
    );
    assert!(stored_events(&store, &scope, &session_a).is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(!first_task.is_finished());

    // 同一用户的其他会话不被阻塞。
    let data = turns_ok(&app, &token, &session_b).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "parallel ok");

    // 取消第一个回合后占用释放，同会话可再次发起新回合。
    let (status, body) = post_cancel(&app, &token, &session_a, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = tokio::time::timeout(Duration::from_secs(3), &mut first_task)
        .await
        .expect("cancelled turn must return promptly")
        .expect("turn task must not panic");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "cancelled");

    let data = turns_ok(&app, &token, &session_a).await;
    assert_eq!(data["status"], "completed");
    let turns = store
        .list_turns_for(&scope, &session_a)
        .expect("turns after cancel");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status, StoreTurnStatus::Cancelled);
    assert_eq!(turns[1].status, StoreTurnStatus::Completed);
}

#[tokio::test]
async fn completed_and_failed_turns_release_the_session_for_the_next_turn() {
    let mock = Arc::new(MockProvider::new(vec![
        text_step("first done", 1, 1),
        Err(ProviderError::new("provider boom")),
        text_step("recovered after failure", 1, 1),
    ]));
    let (_dir, store, state) = sqlite_state(
        Some(AgentService::new(mock.clone()).with_model("serial-model")),
        Duration::from_secs(5),
    );
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "serial release").await;
    append_user_message(&app, &token, &session_id, "run three turns").await;
    let scope = SessionScope::new(&owner_id, owner_tenant);

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "first done");

    // Provider 失败是 200 + failed 回合，但占用同样释放。
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "failed");

    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "recovered after failure");
    assert_eq!(mock.recorded_requests().len(), 3);
    let turns = store
        .list_turns_for(&scope, &session_id)
        .expect("turns after releases");
    assert_eq!(
        turns.iter().map(|turn| turn.status).collect::<Vec<_>>(),
        vec![
            StoreTurnStatus::Completed,
            StoreTurnStatus::Failed,
            StoreTurnStatus::Completed,
        ]
    );
}

#[tokio::test]
async fn storage_failure_releases_the_session_for_the_next_turn() {
    let mock = Arc::new(MockProvider::new(vec![
        text_step("would-be reply", 1, 1),
        text_step("after storage failure", 1, 1),
    ]));
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_session_store(Arc::new(FailingEventStore {
        inner: SqliteSessionStore::new(Arc::clone(&store)),
        fail_on_append: 1,
        appends: AtomicUsize::new(0),
    }))
    .with_agent(AgentService::new(mock.clone()).with_model("serial-model"));
    let app = app_for(&state);
    let (token, owner) = bootstrap_owner(&app).await;
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();
    let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
    let session_id = create_session(&app, &token, "serial storage failure").await;
    append_user_message(&app, &token, &session_id, "persist please").await;
    let scope = SessionScope::new(&owner_id, owner_tenant);

    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "internal_error");

    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(
        body["data"]["messages"][0]["content"],
        "after storage failure"
    );
    assert_eq!(mock.recorded_requests().len(), 2);
    let turns = store
        .list_turns_for(&scope, &session_id)
        .expect("turns after storage failure");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status, StoreTurnStatus::Failed);
    assert_eq!(turns[1].status, StoreTurnStatus::Completed);
}

#[tokio::test]
async fn startup_recovers_stale_running_turns_and_allows_new_turns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("chiron.db");
    let mock = Arc::new(MockProvider::new(vec![text_step(
        "after restart recovery",
        3,
        1,
    )]));
    let (owner_id, owner_tenant, session_id, token) = {
        let store = Arc::new(SqliteStore::open(&db_path).expect("open store"));
        store.migrate().expect("migrate");
        let state = AppState::with_sqlite_store(
            Config {
                turn_timeout: Duration::from_secs(5),
                ..Config::default()
            },
            Arc::clone(&store),
        );
        let app = app_for(&state);
        let (token, owner) = bootstrap_owner(&app).await;
        let owner_id = owner["id"].as_str().expect("owner id").to_owned();
        let owner_tenant = owner["tenant_id"].as_i64().expect("owner tenant");
        let session_id = create_session(&app, &token, "recover stale").await;
        append_user_message(&app, &token, &session_id, "continue after crash").await;
        let scope = SessionScope::new(&owner_id, owner_tenant);

        // 预置一行遗留 running 回合，以及不应被恢复改动的 completed / cancelled 行。
        let stale = store
            .create_turn_for(
                &scope,
                &session_id,
                StoreNewTurn::new()
                    .with_id("turn_stale")
                    .with_model("stale-model"),
            )
            .expect("seed running turn");
        assert_eq!(stale.status, StoreTurnStatus::Running);
        let completed = store
            .create_turn_for(
                &scope,
                &session_id,
                StoreNewTurn::new().with_id("turn_completed"),
            )
            .expect("seed completed turn");
        store
            .finish_turn_for(
                &scope,
                &session_id,
                &completed.id,
                StoreTurnOutcome::completed().with_tokens(8, 5),
            )
            .expect("finish completed turn");
        let cancelled = store
            .create_turn_for(
                &scope,
                &session_id,
                StoreNewTurn::new().with_id("turn_cancelled"),
            )
            .expect("seed cancelled turn");
        store
            .finish_turn_for(
                &scope,
                &session_id,
                &cancelled.id,
                StoreTurnOutcome::cancelled(),
            )
            .expect("finish cancelled turn");
        (owner_id, owner_tenant, session_id, token)
    };
    let scope = SessionScope::new(&owner_id, owner_tenant);

    // 重新打开数据库；构造 AppState 之前遗留行仍是 running（open/migrate 不自动恢复）。
    let store = Arc::new(SqliteStore::open(&db_path).expect("reopen store"));
    store.migrate().expect("migrate reopened store");
    assert_eq!(
        store
            .get_turn_for(&scope, &session_id, "turn_stale")
            .expect("stale turn before recovery")
            .status,
        StoreTurnStatus::Running
    );
    let before = store
        .list_turns_for(&scope, &session_id)
        .expect("turns before recovery");
    let completed_before = before
        .iter()
        .find(|turn| turn.id == "turn_completed")
        .expect("completed turn")
        .clone();
    let cancelled_before = before
        .iter()
        .find(|turn| turn.id == "turn_cancelled")
        .expect("cancelled turn")
        .clone();

    // 进入真实网关构造入口：启动恢复把遗留 running 回合标为 failed。
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(AgentService::new(mock.clone()).with_model("recovered-model"));
    let app = app_for(&state);

    let turns = store
        .list_turns_for(&scope, &session_id)
        .expect("turns after recovery");
    assert_eq!(turns.len(), 3);
    let stale = turns
        .iter()
        .find(|turn| turn.id == "turn_stale")
        .expect("recovered stale turn");
    assert_eq!(stale.status, StoreTurnStatus::Failed);
    assert!(stale.finished_at.is_some());
    assert_eq!(stale.error.as_deref(), Some(TURN_RECOVERY_REASON));
    assert_eq!(stale.session_id, session_id);
    assert_eq!(stale.model.as_deref(), Some("stale-model"));
    assert_eq!(
        turns
            .iter()
            .find(|turn| turn.id == "turn_completed")
            .expect("completed turn after recovery"),
        &completed_before
    );
    assert_eq!(
        turns
            .iter()
            .find(|turn| turn.id == "turn_cancelled")
            .expect("cancelled turn after recovery"),
        &cancelled_before
    );

    // 重复构造幂等：已恢复行不被再次改写；普通作用域查询仍隔离。
    let stale_snapshot = stale.clone();
    let _replayed = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    assert_eq!(
        store
            .get_turn_for(&scope, &session_id, "turn_stale")
            .expect("stale turn after replayed startup"),
        stale_snapshot
    );
    let other_scope = SessionScope::new("someone-else", owner_tenant);
    assert!(
        store
            .get_session_scoped(&other_scope, &session_id)
            .expect("get session in other scope")
            .is_none()
    );
    assert!(matches!(
        store.list_turns_for(&other_scope, &session_id),
        Err(chiron_store::StoreError::NotFound { .. })
    ));

    // 重启后的 AgentService 可以在同一会话继续新回合。
    let data = turns_ok(&app, &token, &session_id).await;
    assert_eq!(data["status"], "completed");
    assert_eq!(data["messages"][0]["content"], "after restart recovery");
    let turns = store
        .list_turns_for(&scope, &session_id)
        .expect("turns after new turn");
    assert_eq!(turns.len(), 4);
    assert_eq!(
        turns
            .iter()
            .find(|turn| turn.id == "turn_stale")
            .expect("recovered turn")
            .status,
        StoreTurnStatus::Failed
    );
    assert_eq!(
        turns.last().expect("new turn").status,
        StoreTurnStatus::Completed
    );
}
