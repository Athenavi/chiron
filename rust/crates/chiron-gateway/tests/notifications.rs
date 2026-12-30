//! 系统通知路由集成测试：真实 producer（live Provider 失败 + 启动恢复）、鉴权/RBAC、隔离、
//! 参数校验、分页/未读/已读、fail-closed 与错误体语义。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_engine::{MockProvider, ProviderError};
use chiron_gateway::AgentService;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, DEFAULT_NOTIFICATIONS_PATH, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN,
    ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED, TURN_RECOVERY_REASON,
};
use chiron_gateway::notifications::NotificationStore;
use chiron_gateway::router::router;
use chiron_gateway::{AppState, NotificationMarkOutcome, SqliteNotificationStore};
use chiron_store::{
    NewSession, NewTurn, NotificationScope, SessionScope, SqliteStore, TurnOutcome,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const PASSWORD: &str = "notifications-test-password";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-notifications-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn raw_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    raw_request(
        method,
        uri,
        &serde_json::to_string(body).expect("body must serialize"),
    )
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_from(state: AppState, peer: &str) -> Router {
    let addr: SocketAddr = peer.parse().expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

async fn read_json(response: Response<Body>) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body must be valid json")
}

async fn status_json(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    (status, read_json(response).await)
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn bootstrap_owner_token(app: &Router) -> String {
    let (status, body) = call(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn login_token(app: &Router, email: &str) -> String {
    let (status, body) = call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

fn member(email: &str) -> NewUser {
    NewUser::with_password(email, PASSWORD)
}

fn member_with_role(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

async fn list_notifications(app: &Router, token: &str, query: &str) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            request("GET", &format!("{DEFAULT_NOTIFICATIONS_PATH}{query}")),
            token,
        ),
    )
    .await
}

async fn mark_read(app: &Router, token: &str, id: &str) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{DEFAULT_NOTIFICATIONS_PATH}/{id}/read"),
                &json!({}),
            ),
            token,
        ),
    )
    .await
}

async fn mark_all_read(app: &Router, token: &str) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{DEFAULT_NOTIFICATIONS_PATH}/read-all"),
                &json!({}),
            ),
            token,
        ),
    )
    .await
}

#[tokio::test]
async fn live_failed_turn_notifies_owner_and_mark_read_flow_works_over_http() {
    let dir = temp_dir("live-failure");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let agent = AgentService::new(Arc::new(MockProvider::new(vec![Err(ProviderError::new(
        "provider exploded during turn",
    ))])))
    .with_model("mock-model");
    let state =
        AppState::with_sqlite_store(Config::default(), Arc::clone(&store)).with_agent(agent);
    let owner = state
        .auth_store()
        .try_ensure_local_owner()
        .expect("local owner");
    let app = app_from(state, LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;

    // 通过 HTTP 走真实回合链路：建会话 → 追加 user 消息 → 触发失败回合。
    let (status, body) = call(
        &app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "live failure" })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": "please fail this turn" }),
            ),
            &token,
        ),
    )
    .await;
    assert!(status.is_success(), "{body}");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "failed", "{body}");
    let turn_id = body["data"]["turn_id"]
        .as_str()
        .expect("turn id")
        .to_owned();
    assert!(
        body["data"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("provider exploded")),
        "{body}"
    );

    // 失败回合在同一次终态写入中给会话属主产生一条通知。
    let (status, body) = list_notifications(&app, &token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    let data = &body["data"];
    assert_eq!(data["total"], 1, "{body}");
    assert_eq!(data["unread"], 1, "{body}");
    assert_eq!(data["limit"], 20, "{body}");
    assert_eq!(data["offset"], 0, "{body}");
    let items = data["items"].as_array().expect("items array");
    assert_eq!(items.len(), 1, "{body}");
    let notice = &items[0];
    let notice_id = notice["id"].as_str().expect("notification id").to_owned();
    assert_eq!(notice["kind"], "turn_failed");
    assert_eq!(notice["sessionId"], session_id.as_str());
    assert_eq!(notice["turnId"], turn_id.as_str());
    assert!(notice["readAt"].is_null());
    assert!(notice["createdAt"].as_i64().expect("createdAt") > 0);
    assert!(
        notice["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("provider exploded")),
        "the sanitized failure detail is preserved: {notice}"
    );

    // 单条已读：首次写入 readAt 并返回真实未读数；重复调用幂等保留原 readAt。
    let (status, body) = mark_read(&app, &token, &notice_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let read_at = body["data"]["notification"]["readAt"]
        .as_i64()
        .expect("readAt is written");
    assert!(read_at > 0);
    assert_eq!(body["data"]["unread"], 0, "{body}");
    assert_eq!(body["data"]["notification"]["id"], notice_id.as_str());
    let (status, body) = mark_read(&app, &token, &notice_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["notification"]["readAt"], read_at);
    assert_eq!(body["data"]["unread"], 0);

    // 未读过滤：全部已读后为空，但 unread 仍是真实值 0。
    let (status, body) = list_notifications(&app, &token, "?unread=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 0);
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(body["data"]["unread"], 0);
    let (status, body) = list_notifications(&app, &token, "?unread=false").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["readAt"], read_at);

    // 第二次真实失败回合产生第二条未读通知；read-all 只新标记这一条。
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "failed");
    let (_, body) = list_notifications(&app, &token, "?limit=1&offset=0").await;
    assert_eq!(body["data"]["total"], 2);
    assert_eq!(body["data"]["unread"], 1);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    let (_, body) = list_notifications(&app, &token, "?limit=1&offset=1").await;
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    let (status, body) = mark_all_read(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 1, "{body}");
    assert_eq!(body["data"]["unread"], 0, "{body}");
    let first_read_at = body["data"]["readAt"].as_i64().expect("readAt");
    assert!(first_read_at > 0);
    let (status, body) = mark_all_read(&app, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["updated"], 0);
    assert_eq!(body["data"]["unread"], 0);
    assert!(body["data"]["readAt"].as_i64().expect("readAt") >= first_read_at);

    // 持久化：重新打开数据库后通知与已读状态仍在。
    drop(app);
    drop(store);
    let reopened = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&reopened));
    let app = app_from(state, LOOPBACK_PEER);
    let (status, body) = list_notifications(&app, &token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");
    assert_eq!(body["data"]["unread"], 0, "{body}");
    assert!(
        body["data"]["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["readAt"].is_number()),
        "both notifications stay read after reopen"
    );
    assert!(!owner.id.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn startup_recovery_produces_interrupted_notification_visible_over_http() {
    let dir = temp_dir("recovery");
    let path = dir.join("chiron.db");
    let (owner_id, owner_tenant, session_id, turn_id) = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        let owner = state
            .auth_store()
            .try_ensure_local_owner()
            .expect("local owner");
        let scope = SessionScope::new(&owner.id, owner.tenant_id);
        let session = store
            .create_session(NewSession::new(scope.clone(), "interrupted"))
            .expect("create session");
        let turn = store
            .create_turn_for(&scope, &session.id, NewTurn::new())
            .expect("create running turn");
        (owner.id, owner.tenant_id, session.id, turn.id)
    };

    // 重新构造网关状态等价于进程重启：running 回合被恢复为 failed 并产生通知。
    let reopened = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&reopened));
    let app = app_from(state, LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = list_notifications(&app, &token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["unread"], 1, "{body}");
    let notice = &body["data"]["items"][0];
    assert_eq!(notice["kind"], "turn_interrupted");
    assert_eq!(notice["sessionId"], session_id.as_str());
    assert_eq!(notice["turnId"], turn_id.as_str());
    assert_eq!(notice["detail"], TURN_RECOVERY_REASON);
    assert!(notice["readAt"].is_null());

    // 再重启一次（此时已无 running 回合）不产生第二条通知。
    drop(app);
    let reopened_again = Arc::new(SqliteStore::open(&path).expect("reopen store again"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&reopened_again));
    let app = app_from(state, LOOPBACK_PEER);
    let (status, body) = list_notifications(&app, &token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 1,
        "recovery notifications are idempotent across restarts"
    );
    assert_eq!(body["data"]["items"][0]["id"], notice["id"]);

    let scope = SessionScope::new(&owner_id, owner_tenant);
    let turn = reopened_again
        .get_turn_for(&scope, &session_id, &turn_id)
        .expect("read recovered turn");
    assert_eq!(turn.status, chiron_store::TurnStatus::Failed);
    assert_eq!(turn.error.as_deref(), Some(TURN_RECOVERY_REASON));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 建一个 SQLite 状态，owner 由本地引导产生，并直接落一条失败回合通知。
fn seed_owner_notification(state: &AppState, store: &SqliteStore) -> String {
    let owner = state
        .auth_store()
        .try_ensure_local_owner()
        .expect("local owner");
    let scope = SessionScope::new(&owner.id, owner.tenant_id);
    let session = store
        .create_session(NewSession::new(scope.clone(), "owner session"))
        .expect("create session");
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &turn.id,
            TurnOutcome::failed("seeded failure for gateway test"),
        )
        .expect("finish failed turn");
    store
        .list_notifications(
            &NotificationScope::new(&owner.id, owner.tenant_id),
            20,
            0,
            false,
        )
        .expect("list store notifications")
        .items[0]
        .id
        .clone()
}

#[tokio::test]
async fn notification_routes_enforce_auth_rbac_scope_and_body_validation() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for user in [
        member("alice@example.com"),
        member_with_role("reader@example.com", "readonly"),
        member_with_role("guest@example.com", "guest"),
        member("carol@example.com"),
    ] {
        state.auth_store().create_user(user).expect("create user");
    }
    let owner = state
        .auth_store()
        .try_ensure_local_owner()
        .expect("local owner");
    let scope = SessionScope::new(&owner.id, owner.tenant_id);
    let session = store
        .create_session(NewSession::new(scope.clone(), "owner session"))
        .expect("create session");
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &turn.id,
            TurnOutcome::failed("alice failure"),
        )
        .expect("finish failed turn");
    let owner_notice_id = store
        .list_notifications(
            &NotificationScope::new(&owner.id, owner.tenant_id),
            20,
            0,
            false,
        )
        .expect("list owner notifications")
        .items[0]
        .id
        .clone();
    let app = app_from(state, LOOPBACK_PEER);

    // 401：未认证请求在解析查询参数与请求体之前就被拒绝（即使参数/请求体非法）。
    for request in [
        request("GET", "/v1/notifications?limit=not-a-number&unread=maybe"),
        json_request("POST", "/v1/notifications/read-all", &json!({})),
        json_request(
            "POST",
            "/v1/notifications/read-all",
            &json!({ "unexpected": 1 }),
        ),
        raw_request("POST", "/v1/notifications/read-all", "not-json"),
        json_request("POST", "/v1/notifications/any/read", &json!({})),
        raw_request("POST", "/v1/notifications/any/read", "not-json"),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
        assert_eq!(body["error"], body["message"]);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", "/v1/notifications"), "not-a-real-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    // 403：guest 没有任何权限；readonly 可以读但两个写接口都被拒绝。
    let guest_token = login_token(&app, "guest@example.com").await;
    for request in [
        with_token(request("GET", "/v1/notifications"), &guest_token),
        with_token(
            json_request("POST", "/v1/notifications/read-all", &json!({})),
            &guest_token,
        ),
        with_token(
            json_request("POST", "/v1/notifications/any/read", &json!({})),
            &guest_token,
        ),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
    }
    let reader_token = login_token(&app, "reader@example.com").await;
    let (status, body) = list_notifications(&app, &reader_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "readonly user must not see the owner's notifications"
    );
    let (status, body) = mark_read(&app, &reader_token, &owner_notice_id).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
    let (status, body) = mark_all_read(&app, &reader_token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);

    // owner：真实通知可见；alice 看不到，也不能标记 owner 的通知（404，且不影响 owner 未读）。
    let owner_token = bootstrap_owner_token(&app).await;
    let (status, body) = list_notifications(&app, &owner_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["unread"], 1);
    let alice_token = login_token(&app, "alice@example.com").await;
    let (status, body) = list_notifications(&app, &alice_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 0);
    let (status, body) = mark_read(&app, &alice_token, &owner_notice_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    let (status, body) = mark_read(&app, &alice_token, "missing-notification").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    let (status, body) = list_notifications(&app, &owner_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["unread"], 1,
        "alice's attempts must not read owner notices"
    );

    // 400：分页/过滤参数非法；不改变数据。
    for query in [
        "?limit=0",
        "?limit=101",
        "?limit=abc",
        "?limit=-1",
        "?offset=-1",
        "?offset=abc",
        "?offset=99999999999999999999",
        "?unread=maybe",
        "?unread=yes",
    ] {
        let (status, body) = list_notifications(&app, &owner_token, query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
    }
    // 合法边界：limit=1、unread=true/1/false/0。
    let (status, body) =
        list_notifications(&app, &owner_token, "?limit=1&offset=0&unread=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    let (status, body) = list_notifications(&app, &owner_token, "?limit=100&unread=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    let (status, body) = list_notifications(&app, &owner_token, "?unread=0").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);

    // 400：写接口只接受空 JSON 对象 `{}`；失败请求不能让通知变为已读。
    for body in ["", "null", "[]", r#"{"read":true}"#, "not-json"] {
        let (status, error) = call(
            &app,
            with_token(
                raw_request(
                    "POST",
                    &format!("/v1/notifications/{owner_notice_id}/read"),
                    body,
                ),
                &owner_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}: {error}");
        assert_eq!(error["code"], ERROR_CODE_BAD_REQUEST);
        let (status, error) = call(
            &app,
            with_token(
                raw_request("POST", "/v1/notifications/read-all", body),
                &owner_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}: {error}");
        assert_eq!(error["code"], ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = list_notifications(&app, &owner_token, "?unread=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 1,
        "invalid bodies must not mark read"
    );

    // 跨租户：同一 user id 换租户后看不到原租户通知，也不能标记；切回后仍在。
    store
        .update_user(&owner.id, chiron_store::UserUpdate::new().with_tenant_id(2))
        .expect("move owner to tenant 2");
    let (status, body) = list_notifications(&app, &owner_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");
    let (status, body) = mark_read(&app, &owner_token, &owner_notice_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    store
        .update_user(&owner.id, chiron_store::UserUpdate::new().with_tenant_id(1))
        .expect("move owner back to tenant 1");
    let (status, body) = list_notifications(&app, &owner_token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["unread"], 1);
}

#[tokio::test]
async fn notifications_without_store_or_with_storage_fault_return_500_fail_closed() {
    // 默认内存状态没有通知存储：所有通知接口返回 500，不伪造空列表或已读成功。
    let app = app_from(AppState::default(), LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    for request in [
        with_token(request("GET", "/v1/notifications"), &token),
        with_token(
            json_request("POST", "/v1/notifications/anything/read", &json!({})),
            &token,
        ),
        with_token(
            json_request("POST", "/v1/notifications/read-all", &json!({})),
            &token,
        ),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], ERROR_CODE_INTERNAL);
        assert_eq!(body["error"], "internal server error");
        assert_eq!(body["message"], "internal server error");
    }

    // SQLite 状态下的存储故障（通知表被删除）：读取与写入都 500，不能假装成功。
    let dir = temp_dir("storage-fault");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let notice_id = seed_owner_notification(&state, &store);
    let app = app_from(state, LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = list_notifications(&app, &token, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);

    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch("DROP TABLE notifications;")
            .expect("drop notifications table");
    }
    for request in [
        with_token(request("GET", "/v1/notifications"), &token),
        with_token(
            json_request(
                "POST",
                &format!("/v1/notifications/{notice_id}/read"),
                &json!({}),
            ),
            &token,
        ),
        with_token(
            json_request("POST", "/v1/notifications/read-all", &json!({})),
            &token,
        ),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body["code"], ERROR_CODE_INTERNAL);
        assert_eq!(body["error"], "internal server error");
        assert_eq!(body["message"], "internal server error");
        assert!(
            !body.to_string().contains("notifications"),
            "error responses must not leak storage details: {body}"
        );
    }

    drop(app);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sqlite_notification_store_trait_matches_direct_store_access() {
    // 适配器只做 (user.id, user.tenant_id) 作用域映射与错误→None 的 fail-closed 映射。
    let store = Arc::new(SqliteStore::open_in_memory().expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let owner = state
        .auth_store()
        .try_ensure_local_owner()
        .expect("local owner");
    let scope = SessionScope::new(&owner.id, owner.tenant_id);
    let session = store
        .create_session(NewSession::new(scope.clone(), "adapter"))
        .expect("create session");
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &turn.id,
            TurnOutcome::failed("adapter failure"),
        )
        .expect("finish failed turn");

    let adapter = SqliteNotificationStore::new(Arc::clone(&store));
    let page = adapter
        .try_list(&owner, 20, 0, false)
        .expect("adapter must expose the notification page");
    assert_eq!(page.total, 1);
    assert_eq!(page.unread, 1);
    let notice_id = page.items[0].id.clone();

    // 另一个 AuthUser 即使 id 相同，租户不同也看不到 / 标记不了。
    let mut outsider = owner.clone();
    outsider.tenant_id = 2;
    let empty = adapter
        .try_list(&outsider, 20, 0, false)
        .expect("adapter must answer for another scope");
    assert_eq!(empty.total, 0);
    assert_eq!(
        adapter.try_mark_read(&outsider, &notice_id),
        NotificationMarkOutcome::NotFound
    );
    let outcome = adapter.try_mark_read(&owner, &notice_id);
    match outcome {
        NotificationMarkOutcome::Found {
            notification,
            unread,
        } => {
            assert_eq!(notification.id, notice_id);
            assert!(notification.read_at.is_some());
            assert_eq!(unread, 0);
        }
        other => panic!("unexpected mark outcome: {other:?}"),
    }
    let summary = adapter
        .try_mark_all_read(&owner)
        .expect("mark all read through adapter");
    assert_eq!(summary.updated, 0);
    assert_eq!(summary.unread, 0);

    // with_sqlite_store 同样注入通知存储（与 usage / preferences 等同一份 SQLite）。
    assert!(state.notifications_store().is_some());
    assert!(state.usage_store().is_some());
}
