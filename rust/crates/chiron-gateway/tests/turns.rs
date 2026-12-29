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
use chiron_engine::{
    MockProvider, MockStep, Provider, ProviderError, ProviderEvent, ProviderFuture,
    ProviderMessage, ProviderRequest, ProviderStream, Usage,
};
use chiron_gateway::auth::{AuthStore, AuthUser, NewUser};
use chiron_gateway::config::{Config, LOCAL_OWNER_EMAIL, SSE_READY_DATA};
use chiron_gateway::events::{EventScope, EventSubscription, EventTryRecvError, ScopedEvent};
use chiron_gateway::router::router;
use chiron_gateway::session::{
    AgentMessageRole, MessageList, MessageOutcome, MessageRecord, NewSession, SessionPage,
    SessionRecord, SessionStore, TurnFinish, TurnTerminalStatus,
};
use chiron_gateway::{AgentService, AppState, SqliteAuthStore, SqliteSessionStore};
use chiron_store::{
    NewMessage as StoreNewMessage, NewUser as StoreNewUser, SessionScope, SqliteStore,
    TurnStatus as StoreTurnStatus,
};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::oneshot;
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
async fn turn_route_follows_the_configured_sessions_path() {
    let mock = Arc::new(MockProvider::new(vec![text_step("custom path", 1, 1)]));
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
    store.migrate().expect("migrate");
    let state = AppState::with_sqlite_store(
        Config {
            sessions_path: "api/chats".to_owned(),
            turn_timeout: Duration::from_secs(5),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(AgentService::new(mock).with_model("mock-model"));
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
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let (status, body) = send(
        &app,
        with_token(
            post_json(
                &format!("/api/chats/{session_id}/messages"),
                &json!({ "content": "hi" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // 默认路径在自定义 sessions_path 下没有注册。
    let (status, body) = run_turn(&app, &token, &session_id, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // 配置的路径生效。
    let (status, body) = send(
        &app,
        with_token(
            post_json(&format!("/api/chats/{session_id}/turns"), &json!({})),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(body["data"]["messages"][0]["content"], "custom path");
}
