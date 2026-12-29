//! 集成测试：用 `tower::ServiceExt::oneshot` 直接驱动路由，无需监听真实端口。
//!
//! `serve` 会通过 `into_make_service_with_connect_info` 注入 `ConnectInfo<SocketAddr>`；
//! 这里用 `MockConnectInfo` 复现同样效果，从而覆盖“来源是否本机”的分支。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::auth::{AuthStore, AuthUser, InMemoryAuthStore, NewUser};
use chiron_gateway::config::{
    Config, DEFAULT_MAX_BODY_BYTES, DEFAULT_SESSION_TITLE, LOCAL_OWNER_EMAIL, ROLE_MEMBER,
    ROLE_OWNER, ROLE_READONLY, SESSION_ID_PREFIX,
};
use chiron_gateway::router::router;
use chiron_gateway::session::{InMemorySessionStore, SessionStore};
use chiron_gateway::{AppState, EventBus, EventScope};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// 本机回环来源地址，用于触发本地 owner 免口令引导。
const LOOPBACK_PEER: &str = "127.0.0.1:50000";
/// 非本机来源地址。
const REMOTE_PEER: &str = "203.0.113.7:41000";

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

/// 构造带 JSON 请求体的 POST。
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

/// 构造带 `Authorization: Bearer <token>` 的请求。
fn with_bearer(method: &str, uri: &str, token: &str) -> Request<Body> {
    with_token(request(method, uri), token)
}

/// 给任意请求加上 `Authorization: Bearer <token>`。
fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

/// 用本机免口令引导签发 owner 令牌。
async fn bootstrap_owner_token(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

/// 用口令登录并返回令牌。
async fn login_token(app: &Router, email: &str, password: &str) -> String {
    let response = app
        .clone()
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": email, "password": password }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

/// 装配路由并注入连接来源地址：`MockConnectInfo` 与 `serve` 安装的 `ConnectInfo` 等价，
/// 供本地免口令引导判定“来源是否本机”。
fn app_from(state: AppState, peer: &str) -> Router {
    let addr: SocketAddr = peer.parse().expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

/// 装配路由，来源视为本机。
fn loopback_app() -> Router {
    app_from(AppState::default(), LOOPBACK_PEER)
}

fn content_type(response: &Response<Body>) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn read_body(response: Response<Body>) -> Bytes {
    response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes()
}

async fn read_json(response: Response<Body>) -> Value {
    let bytes = read_body(response).await;
    serde_json::from_slice(&bytes).expect("body must be valid json")
}

async fn next_frame(body: &mut Body) -> String {
    let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("sse frame timed out")
        .expect("sse stream ended early")
        .expect("sse frame must not fail");
    let data = frame.into_data().expect("sse frame must carry data");
    String::from_utf8(data.to_vec()).expect("sse payload must be utf-8")
}

#[tokio::test]
async fn healthz_returns_ok_json() {
    let app = router(AppState::default());

    let response = app
        .oneshot(request("GET", "/healthz"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn unknown_route_returns_json_not_found() {
    let app = router(AppState::default());

    let response = app
        .oneshot(request("GET", "/definitely/missing"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["code"], "not_found");
    assert_eq!(body["success"], false);
    assert!(
        body["message"].as_str().is_some_and(|m| !m.is_empty()),
        "404 must carry a message: {body}"
    );
}

#[tokio::test]
async fn events_returns_sse_with_ready_and_heartbeat() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_millis(20),
        ..Config::default()
    };
    let state = AppState::new(config).with_auth_store(auth_store_with(
        "sse@example.com",
        ROLE_MEMBER,
        "sse-pass",
    ));
    let app = router(state);
    let token = login_token(&app, "sse@example.com", "sse-pass").await;

    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &token))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::OK);
    let content_type = content_type(&response);
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );

    let mut body = response.into_body();

    let ready = next_frame(&mut body).await;
    assert!(ready.contains("event: ready"), "first frame was: {ready}");
    assert!(ready.contains("data:"), "first frame was: {ready}");

    let heartbeat = next_frame(&mut body).await;
    assert!(
        heartbeat.contains("event: heartbeat"),
        "second frame was: {heartbeat}"
    );
}

#[tokio::test]
async fn events_are_relayed_from_the_injected_bus() {
    // 心跳放到 30s，避免心跳帧抢在业务事件之前。
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let state = AppState::new(config).with_auth_store(auth_store_with(
        "sse@example.com",
        ROLE_MEMBER,
        "sse-pass",
    ));
    let auth = state.auth_store().clone();
    let bus = state.event_bus().clone();
    let app = router(state);
    let token = login_token(&app, "sse@example.com", "sse-pass").await;
    let user = auth.resolve_token(&token).expect("token must resolve");

    let response = app
        .clone()
        .oneshot(request("GET", "/v1/events"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &token))
        .await
        .expect("request must not fail");
    let mut body = response.into_body();

    let ready = next_frame(&mut body).await;
    assert!(ready.contains("event: ready"), "first frame was: {ready}");

    // 在路由之外持有总线并显式向该用户发布事件，SSE 订阅者必须收到。
    assert_eq!(bus.publish_for_user(&user, "turn-completed"), 1);
    let message = next_frame(&mut body).await;
    assert!(
        message.contains("event: message"),
        "unexpected frame: {message}"
    );
    assert!(
        message.contains("turn-completed"),
        "unexpected frame: {message}"
    );
}

#[tokio::test]
async fn every_sse_subscriber_receives_published_events() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let state = AppState::new(config).with_auth_store(auth_store_with(
        "sse@example.com",
        ROLE_MEMBER,
        "sse-pass",
    ));
    let auth = state.auth_store().clone();
    let bus = state.event_bus().clone();
    let app = router(state);
    let token = login_token(&app, "sse@example.com", "sse-pass").await;
    let user = auth.resolve_token(&token).expect("token must resolve");

    let first = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &token))
        .await
        .expect("request must not fail");
    let second = app
        .oneshot(with_bearer("GET", "/v1/events", &token))
        .await
        .expect("request must not fail");
    let mut first_body = first.into_body();
    let mut second_body = second.into_body();

    assert!(next_frame(&mut first_body).await.contains("event: ready"));
    assert!(next_frame(&mut second_body).await.contains("event: ready"));

    assert_eq!(bus.subscriber_count(), 2);
    assert_eq!(bus.publish_for_user(&user, "session-updated"), 2);

    for mut body in [first_body, second_body] {
        let frame = next_frame(&mut body).await;
        assert!(
            frame.contains("session-updated"),
            "every subscriber must receive the event, got: {frame}"
        );
    }
}

#[tokio::test]
async fn sse_streams_isolate_same_tenant_users_by_owner() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let store = Arc::new(
        InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .with_user(NewUser::with_password("bob@example.com", "bob-pass")),
    );
    let state = AppState::new(config).with_auth_store(store.clone());
    let bus = state.event_bus().clone();
    let app = app_from(state, REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let bob_token = login_token(&app, "bob@example.com", "bob-pass").await;
    let alice = store.resolve_token(&alice_token).expect("alice token");
    let bob = store.resolve_token(&bob_token).expect("bob token");

    let alice_response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &alice_token))
        .await
        .expect("request must not fail");
    let bob_response = app
        .oneshot(with_bearer("GET", "/v1/events", &bob_token))
        .await
        .expect("request must not fail");
    assert_eq!(alice_response.status(), StatusCode::OK);
    assert_eq!(bob_response.status(), StatusCode::OK);
    let mut alice_body = alice_response.into_body();
    let mut bob_body = bob_response.into_body();
    assert!(next_frame(&mut alice_body).await.contains("event: ready"));
    assert!(next_frame(&mut bob_body).await.contains("event: ready"));

    // 同时给 Alice、Bob 与租户发布；每个流只应看到属于自己的帧与租户帧。
    assert_eq!(bus.publish_for_user(&alice, "alice-only"), 2);
    assert_eq!(bus.publish_for_user(&bob, "bob-only"), 2);
    assert_eq!(
        bus.publish(EventScope::tenant(alice.tenant_id), "tenant-fence"),
        2
    );

    let alice_first = next_frame(&mut alice_body).await;
    assert!(
        alice_first.contains("data: alice-only\n"),
        "unexpected alice frame: {alice_first}"
    );
    let alice_second = next_frame(&mut alice_body).await;
    assert!(
        alice_second.contains("data: tenant-fence\n"),
        "alice must not see bob's event: {alice_second}"
    );

    let bob_first = next_frame(&mut bob_body).await;
    assert!(
        bob_first.contains("data: bob-only\n"),
        "unexpected bob frame: {bob_first}"
    );
    let bob_second = next_frame(&mut bob_body).await;
    assert!(
        bob_second.contains("data: tenant-fence\n"),
        "bob must not see alice's event: {bob_second}"
    );
}

#[tokio::test]
async fn sse_streams_isolate_different_tenants() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let store = Arc::new(MultiTenantAuthStore::new());
    let state = AppState::new(config).with_auth_store(store.clone());
    let bus = state.event_bus().clone();
    let app = app_from(state, REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let carol_token = login_token(&app, "carol@example.com", "carol-pass").await;
    let alice = store.resolve_token(&alice_token).expect("alice token");
    let carol = store.resolve_token(&carol_token).expect("carol token");
    assert_eq!(alice.tenant_id, 1);
    assert_eq!(carol.tenant_id, 2);

    let alice_response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &alice_token))
        .await
        .expect("request must not fail");
    let carol_response = app
        .oneshot(with_bearer("GET", "/v1/events", &carol_token))
        .await
        .expect("request must not fail");
    assert_eq!(alice_response.status(), StatusCode::OK);
    assert_eq!(carol_response.status(), StatusCode::OK);
    let mut alice_body = alice_response.into_body();
    let mut carol_body = carol_response.into_body();
    assert!(next_frame(&mut alice_body).await.contains("event: ready"));
    assert!(next_frame(&mut carol_body).await.contains("event: ready"));

    assert_eq!(
        bus.publish(EventScope::tenant(alice.tenant_id), "tenant-1-event"),
        2
    );
    assert_eq!(
        bus.publish(EventScope::tenant(carol.tenant_id), "tenant-2-event"),
        2
    );
    assert_eq!(bus.publish_for_user(&alice, "alice-only"), 2);
    assert_eq!(
        bus.publish(EventScope::tenant(alice.tenant_id), "tenant-1-fence"),
        2
    );

    let alice_first = next_frame(&mut alice_body).await;
    assert!(
        alice_first.contains("data: tenant-1-event\n"),
        "unexpected alice frame: {alice_first}"
    );
    let alice_second = next_frame(&mut alice_body).await;
    assert!(
        alice_second.contains("data: alice-only\n"),
        "unexpected alice frame: {alice_second}"
    );
    let alice_third = next_frame(&mut alice_body).await;
    assert!(
        alice_third.contains("data: tenant-1-fence\n"),
        "alice saw another tenant's event: {alice_third}"
    );

    let carol_first = next_frame(&mut carol_body).await;
    assert!(
        carol_first.contains("data: tenant-2-event\n"),
        "carol saw another tenant's event: {carol_first}"
    );
    assert_eq!(
        bus.publish(EventScope::tenant(carol.tenant_id), "tenant-2-fence"),
        2
    );
    let carol_second = next_frame(&mut carol_body).await;
    assert!(
        carol_second.contains("data: tenant-2-fence\n"),
        "carol saw another tenant's or user's event: {carol_second}"
    );
}

#[tokio::test]
async fn sse_session_filter_narrows_only_within_the_authenticated_owner() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let store = Arc::new(
        InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .with_user(NewUser::with_password("bob@example.com", "bob-pass")),
    );
    let state = AppState::new(config).with_auth_store(store.clone());
    let bus = state.event_bus().clone();
    let app = app_from(state, REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let bob_token = login_token(&app, "bob@example.com", "bob-pass").await;
    let alice = store.resolve_token(&alice_token).expect("alice token");
    let bob = store.resolve_token(&bob_token).expect("bob token");

    let alice_user_response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", &alice_token))
        .await
        .expect("request must not fail");
    let alice_s1_response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            "/v1/events?session_id=sess_s1",
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    let bob_s1_response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            "/v1/events?session_id=sess_s1",
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(alice_user_response.status(), StatusCode::OK);
    assert_eq!(alice_s1_response.status(), StatusCode::OK);
    assert_eq!(bob_s1_response.status(), StatusCode::OK);
    let mut alice_user = alice_user_response.into_body();
    let mut alice_s1 = alice_s1_response.into_body();
    let mut bob_s1 = bob_s1_response.into_body();
    assert!(next_frame(&mut alice_user).await.contains("event: ready"));
    assert!(next_frame(&mut alice_s1).await.contains("event: ready"));
    assert!(next_frame(&mut bob_s1).await.contains("event: ready"));

    assert_eq!(bus.publish_for_session(&alice, "sess_s1", "alice-s1"), 3);
    assert_eq!(bus.publish_for_session(&alice, "sess_s2", "alice-s2"), 3);
    assert_eq!(
        bus.publish_for_session(&bob, "sess_s1", "bob-s1-same-session-id"),
        3
    );
    assert_eq!(
        bus.publish(EventScope::tenant(alice.tenant_id), "tenant-fence"),
        3
    );

    // Alice 的会话视图：只看到 sess_s1 的自己的事件，再看到租户帧；同用户 sess_s2 与其他
    // 用户的同名会话事件都不可见。
    let frame = next_frame(&mut alice_s1).await;
    assert!(
        frame.contains("data: alice-s1\n"),
        "unexpected alice session frame: {frame}"
    );
    let frame = next_frame(&mut alice_s1).await;
    assert!(
        frame.contains("data: tenant-fence\n"),
        "alice session view leaked another event: {frame}"
    );

    // Alice 的用户视图（未带 session 过滤）：看到自己的两条会话事件，但看不到 Bob 的。
    let frame = next_frame(&mut alice_user).await;
    assert!(
        frame.contains("data: alice-s1\n"),
        "unexpected alice user frame: {frame}"
    );
    let frame = next_frame(&mut alice_user).await;
    assert!(
        frame.contains("data: alice-s2\n"),
        "alice user view lost her own session event: {frame}"
    );
    let frame = next_frame(&mut alice_user).await;
    assert!(
        frame.contains("data: tenant-fence\n"),
        "alice user view leaked bob's event: {frame}"
    );

    // Bob 用自己的身份请求同一个 session_id：只能看到自己的事件与租户帧。
    let frame = next_frame(&mut bob_s1).await;
    assert!(
        frame.contains("data: bob-s1-same-session-id\n"),
        "unexpected bob session frame: {frame}"
    );
    let frame = next_frame(&mut bob_s1).await;
    assert!(
        frame.contains("data: tenant-fence\n"),
        "bob session view leaked alice's event: {frame}"
    );
}

#[tokio::test]
async fn sse_blank_session_filter_is_treated_as_unspecified() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let store = Arc::new(
        InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "alice-pass")),
    );
    let state = AppState::new(config).with_auth_store(store.clone());
    let bus = state.event_bus().clone();
    let app = app_from(state, REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let alice = store.resolve_token(&alice_token).expect("alice token");

    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            "/v1/events?session_id=%20",
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert!(next_frame(&mut body).await.contains("event: ready"));

    // 空白 session_id 视为未指定，因此仍使用用户视图并收到自己的会话级事件。
    assert_eq!(bus.publish_for_session(&alice, "sess_s1", "alice-s1"), 1);
    let frame = next_frame(&mut body).await;
    assert!(
        frame.contains("data: alice-s1\n"),
        "a blank session_id must fall back to the user view, got: {frame}"
    );
}

#[tokio::test]
async fn sse_stream_after_lag_never_leaks_another_users_event() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_secs(30),
        ..Config::default()
    };
    let auth = Arc::new(
        InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .with_user(NewUser::with_password("bob@example.com", "bob-pass")),
    );
    let state = AppState::with_services(
        config,
        EventBus::new(2),
        auth.clone(),
        Arc::new(InMemorySessionStore::new()),
    );
    let bus = state.event_bus().clone();
    let app = app_from(state, REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let bob_token = login_token(&app, "bob@example.com", "bob-pass").await;
    let alice = auth.resolve_token(&alice_token).expect("alice token");
    let bob = auth.resolve_token(&bob_token).expect("bob token");

    let response = app
        .oneshot(with_bearer("GET", "/v1/events", &alice_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    assert!(next_frame(&mut body).await.contains("event: ready"));

    // 容量只有 2：先塞入多条 Bob 的事件让 Alice 的接收者落后，再发 Alice 自己的事件。
    for index in 0..4 {
        assert_eq!(bus.publish_for_user(&bob, format!("bob-secret-{index}")), 1);
    }
    assert_eq!(bus.publish_for_user(&alice, "alice-fresh"), 1);

    let frame = next_frame(&mut body).await;
    assert!(
        frame.contains("data: alice-fresh\n"),
        "lag must skip to alice's own fresh event, got: {frame}"
    );
    assert!(
        !frame.contains("bob-secret"),
        "lag leaked another user's event: {frame}"
    );
}

#[tokio::test]
async fn events_require_valid_bearer_and_chat_read_permission() {
    let app = router(AppState::default().with_auth_store(auth_store_with(
        "reader@example.com",
        ROLE_MEMBER,
        "reader-pass",
    )));

    // 缺失、无效、已吊销的令牌都返回同一种 401 形状。
    let missing = app
        .clone()
        .oneshot(request("GET", "/v1/events"))
        .await
        .expect("request must not fail");
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let missing_body = read_json(missing).await;
    assert_eq!(missing_body["success"], false);
    assert_eq!(missing_body["code"], "unauthorized");
    assert_eq!(missing_body["error"], missing_body["message"]);

    let invalid = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/events", "chiron_not-a-real-token"))
        .await
        .expect("request must not fail");
    assert_eq!(invalid.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(read_json(invalid).await, missing_body);

    let token = login_token(&app, "reader@example.com", "reader-pass").await;
    let revoke = app
        .clone()
        .oneshot(with_bearer("DELETE", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(revoke.status(), StatusCode::NO_CONTENT);
    let revoked = app
        .oneshot(with_bearer("GET", "/v1/events", &token))
        .await
        .expect("request must not fail");
    assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(read_json(revoked).await, missing_body);

    // 令牌有效但角色没有 chat:read：403，且不透露权限点细节。
    let forbidden_app = app_from(
        AppState::default().with_auth_store(auth_store_with(
            "guest@example.com",
            "intruder",
            "guest-pass",
        )),
        REMOTE_PEER,
    );
    let forbidden_token = login_token(&forbidden_app, "guest@example.com", "guest-pass").await;
    let forbidden = forbidden_app
        .oneshot(with_bearer("GET", "/v1/events", &forbidden_token))
        .await
        .expect("request must not fail");
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    let body = read_json(forbidden).await;
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], "forbidden");
    assert!(!body.to_string().contains("chat:read"));
}

#[tokio::test]
async fn oversized_request_body_is_rejected() {
    let config = Config::default();
    let payload = vec![b'x'; DEFAULT_MAX_BODY_BYTES + 1];
    let declared = HeaderValue::from_str(&payload.len().to_string()).expect("header value");

    let app = router(AppState::new(config));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/session")
                .header(header::CONTENT_LENGTH, declared)
                .body(Body::from(Bytes::from(payload)))
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let body = read_json(response).await;
    assert_eq!(body["code"], "payload_too_large");
}

#[tokio::test]
async fn request_body_within_limit_reaches_handler() {
    let config = Config::default();
    let payload = vec![b'x'; 16];

    let app = router(AppState::new(config));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/session")
                .body(Body::from(Bytes::from(payload)))
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    // 16 字节没超限，所以请求进了处理器；内容不是合法 JSON，因此是 400 而不是 413。
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = read_json(response).await;
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn cors_headers_are_absent_by_default() {
    let app = router(AppState::default());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "cors must stay off unless explicitly configured"
    );
}

#[tokio::test]
async fn cors_headers_are_present_when_configured() {
    let config = Config {
        cors_origins: vec!["https://app.example".to_owned()],
        ..Config::default()
    };
    let app = router(AppState::new(config));

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    let allowed = response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    assert_eq!(allowed.as_deref(), Some("https://app.example"));
}

#[tokio::test]
async fn paths_come_from_config() {
    let config = Config {
        health_path: "custom/health".to_owned(),
        ..Config::default()
    };

    let app = router(AppState::new(config.clone()));
    let response = app
        .oneshot(request("GET", "/custom/health"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);

    let app = router(AppState::new(config));
    let response = app
        .oneshot(request("GET", "/healthz"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// /v1/auth/session
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_session_bootstraps_local_owner_from_loopback() {
    let app = loopback_app();

    let response = app
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["success"], true);
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string");
    assert!(token.starts_with("chiron_"), "unexpected token: {token}");
    assert_eq!(body["data"]["user"]["email"], LOCAL_OWNER_EMAIL);
    assert_eq!(body["data"]["user"]["name"], "Local");
    assert_eq!(body["data"]["user"]["role"], ROLE_OWNER);
    assert_eq!(body["data"]["user"]["password_set"], false);
    assert_eq!(body["data"]["user"]["tenant_id"], 1);
}

#[tokio::test]
async fn auth_session_local_bootstrap_requires_a_loopback_peer() {
    let app = app_from(AppState::default(), REMOTE_PEER);

    let response = app
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let body = read_json(response).await;
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], "forbidden");
    assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()));
}

#[tokio::test]
async fn auth_session_local_bootstrap_can_be_disabled() {
    let config = Config {
        local_bootstrap: false,
        ..Config::default()
    };
    let app = app_from(AppState::new(config), LOOPBACK_PEER);

    let response = app
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = read_json(response).await;
    assert_eq!(body["code"], "unauthorized");
}

#[tokio::test]
async fn auth_session_signs_in_with_password_and_reads_the_session() {
    let store = Arc::new(
        InMemoryAuthStore::new().with_user(NewUser::with_password("alice@example.com", "s3cret")),
    );
    let app = app_from(AppState::default().with_auth_store(store), REMOTE_PEER);

    // 口令登录不要求来源是本机。
    let response = app
        .clone()
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com", "password": "s3cret" }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);

    let body = read_json(response).await;
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["user"]["email"], "alice@example.com");
    assert_eq!(body["data"]["user"]["role"], ROLE_MEMBER);
    assert_eq!(body["data"]["user"]["password_set"], true);
    let raw = serde_json::to_string(&body).expect("body must serialize");
    assert!(!raw.contains("argon2"), "hash material leaked: {raw}");
    assert!(
        !raw.contains("password_hash"),
        "hash material leaked: {raw}"
    );
    assert!(!raw.contains("s3cret"), "plaintext password leaked: {raw}");
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned();

    // 拿着令牌读会话。
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);

    let body = read_json(response).await;
    assert_eq!(body["data"]["token"], token);
    assert_eq!(body["data"]["user"]["email"], "alice@example.com");

    // member 拥有 chat:write：可以创建会话。
    let response = app
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "member session" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn auth_session_rejects_wrong_credentials() {
    let store = Arc::new(
        InMemoryAuthStore::new().with_user(NewUser::with_password("alice@example.com", "s3cret")),
    );
    let app = app_from(AppState::default().with_auth_store(store), LOOPBACK_PEER);

    let response = app
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com", "password": "wrong" }),
        ))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let body = read_json(response).await;
    assert_eq!(body["code"], "unauthorized");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("invalid")),
        "unexpected message: {body}"
    );
}

#[tokio::test]
async fn auth_session_rejects_incomplete_credentials() {
    let app = loopback_app();

    // 只给标识不给口令：不回退到本地引导。
    let response = app
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com" }),
        ))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = read_json(response).await;
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn auth_session_rejects_invalid_json() {
    let app = loopback_app();

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{not-json"))
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = read_json(response).await;
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn auth_session_get_requires_a_valid_bearer_token() {
    let app = loopback_app();

    let response = app
        .clone()
        .oneshot(request("GET", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = read_json(response).await;
    assert_eq!(body["code"], "unauthorized");

    let response = app
        .oneshot(with_bearer("GET", "/v1/auth/session", "chiron_unknown"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_session_logout_revokes_the_token_and_is_idempotent() {
    let app = loopback_app();

    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned();

    // 登出：204 且无响应体。
    let response = app
        .clone()
        .oneshot(with_bearer("DELETE", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(read_body(response).await.is_empty());

    // 令牌已吊销。
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // 重复登出（以及无令牌登出）依然 204。
    for request in [
        with_bearer("DELETE", "/v1/auth/session", &token),
        request("DELETE", "/v1/auth/session"),
    ] {
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
}

// ---------------------------------------------------------------------------
// /v1/sessions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sessions_create_read_and_delete() {
    let app = loopback_app();
    let token = bootstrap_owner_token(&app).await;

    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "Release notes" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);

    let body = read_json(response).await;
    assert_eq!(body["success"], true);
    let id = body["data"]["id"]
        .as_str()
        .expect("id must be a string")
        .to_owned();
    assert!(id.starts_with(SESSION_ID_PREFIX), "unexpected id: {id}");
    assert_eq!(body["data"]["title"], "Release notes");
    assert!(
        body["data"]["created_at"]
            .as_str()
            .is_some_and(|value| value.ends_with('Z')),
        "created_at must be an RFC 3339 UTC timestamp: {body}"
    );

    let response = app
        .clone()
        .oneshot(with_bearer("GET", &format!("/v1/sessions/{id}"), &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["id"], id.as_str());
    assert_eq!(body["data"]["title"], "Release notes");

    let response = app
        .clone()
        .oneshot(with_bearer("DELETE", &format!("/v1/sessions/{id}"), &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(read_body(response).await.is_empty());

    let response = app
        .clone()
        .oneshot(with_bearer("GET", &format!("/v1/sessions/{id}"), &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = read_json(response).await;
    assert_eq!(body["code"], "not_found");

    let response = app
        .oneshot(with_bearer("DELETE", &format!("/v1/sessions/{id}"), &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sessions_list_paginates_and_reports_the_total() {
    let app = loopback_app();
    let token = bootstrap_owner_token(&app).await;

    for title in ["one", "two", "three"] {
        let response = app
            .clone()
            .oneshot(with_token(
                post_json("/v1/sessions", &json!({ "title": title })),
                &token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions?limit=2&offset=0", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 3);
    assert_eq!(body["data"]["limit"], 2);
    assert_eq!(body["data"]["offset"], 0);
    let items = body["data"]["items"]
        .as_array()
        .expect("items must be an array");
    assert_eq!(items.len(), 2);
    // 最新创建的排在最前。
    assert_eq!(items[0]["title"], "three");
    assert_eq!(items[1]["title"], "two");

    let response = app
        .oneshot(with_bearer("GET", "/v1/sessions?limit=2&offset=2", &token))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    let items = body["data"]["items"]
        .as_array()
        .expect("items must be an array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["title"], "one");
}

#[tokio::test]
async fn sessions_default_the_title_and_validate_it() {
    let app = loopback_app();
    let token = bootstrap_owner_token(&app).await;

    // 空请求体 → 默认标题。
    let response = app
        .clone()
        .oneshot(with_bearer("POST", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = read_json(response).await;
    assert_eq!(body["data"]["title"], DEFAULT_SESSION_TITLE);

    // 标题不是字符串 → 400。
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": 42 })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // 标题超长 → 400。
    let response = app
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "y".repeat(201) })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = read_json(response).await;
    assert_eq!(body["code"], "bad_request");
}

#[tokio::test]
async fn sessions_reject_invalid_pagination() {
    let app = loopback_app();
    let token = bootstrap_owner_token(&app).await;

    for uri in [
        "/v1/sessions?limit=0",
        "/v1/sessions?limit=abc",
        "/v1/sessions?limit=1000",
        "/v1/sessions?offset=-1",
    ] {
        let response = app
            .clone()
            .oneshot(with_bearer("GET", uri, &token))
            .await
            .expect("request must not fail");
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {uri}"
        );
        let body = read_json(response).await;
        assert_eq!(body["code"], "bad_request", "unexpected body for {uri}");
    }
}

#[tokio::test]
async fn session_store_is_injectable() {
    // 注入自定义实现：路由必须读写注入的那份存储。
    let store = Arc::new(InMemorySessionStore::new());
    let state = AppState::default().with_session_store(store.clone());
    let auth = state.auth_store().clone();
    let app = app_from(state, LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;

    let response = app
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "injected" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = read_json(response).await;

    let user = auth.resolve_token(&token).expect("owner token resolves");
    let page = store.list(&user, 10, 0);
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].title, "injected");
    assert_eq!(body["data"]["id"], page.items[0].id.as_str());
}

#[tokio::test]
async fn sessions_are_isolated_between_authenticated_accounts() {
    let auth = Arc::new(
        InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .with_user(NewUser::with_password("bob@example.com", "bob-pass")),
    );
    let app = app_from(AppState::default().with_auth_store(auth), REMOTE_PEER);
    let alice_token = login_token(&app, "alice@example.com", "alice-pass").await;
    let bob_token = login_token(&app, "bob@example.com", "bob-pass").await;

    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "alice only" })),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let alice_id = read_json(response).await["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();

    // Bob's list excludes Alice's session.
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions", &bob_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 0);
    assert!(body["data"]["items"].as_array().is_some_and(Vec::is_empty));

    // Reading another user's session is indistinguishable from a missing id.
    let foreign_get = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{alice_id}"),
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(foreign_get.status(), StatusCode::NOT_FOUND);
    let foreign_body = read_json(foreign_get).await;
    assert_eq!(foreign_body["code"], "not_found");
    let missing_get = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions/sess_missing", &bob_token))
        .await
        .expect("request must not fail");
    assert_eq!(missing_get.status(), StatusCode::NOT_FOUND);
    assert_eq!(read_json(missing_get).await, foreign_body);

    // Bob cannot delete Alice's session; Alice still sees it afterwards.
    let foreign_delete = app
        .clone()
        .oneshot(with_bearer(
            "DELETE",
            &format!("/v1/sessions/{alice_id}"),
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(foreign_delete.status(), StatusCode::NOT_FOUND);
    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{alice_id}"),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["data"]["title"], "alice only");

    // Bob's own session stays invisible to Alice, and both lists report one own record.
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "bob only" })),
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let bob_id = read_json(response).await["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions", &alice_token))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], alice_id.as_str());
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions", &bob_token))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], bob_id.as_str());
    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{bob_id}"),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // The owner of a session can delete it; the other account's record is untouched.
    let response = app
        .clone()
        .oneshot(with_bearer(
            "DELETE",
            &format!("/v1/sessions/{alice_id}"),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = app
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{bob_id}"),
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// 会话资源的认证与 RBAC
// ---------------------------------------------------------------------------

/// 构造带指定角色与口令的认证存储。
fn auth_store_with(email: &str, role: &str, password: &str) -> Arc<InMemoryAuthStore> {
    Arc::new(InMemoryAuthStore::new().with_user(NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: "Test User".to_owned(),
        role: role.to_owned(),
        password: Some(password.to_owned()),
    }))
}

/// 测试用认证存储：把内存用户表返回的用户标记为指定租户。
struct TenantScopedAuthStore {
    inner: InMemoryAuthStore,
    tenant_id: i64,
}

impl TenantScopedAuthStore {
    fn new(tenant_id: i64, users: &[(&str, &str)]) -> Self {
        let inner = InMemoryAuthStore::new();
        for (email, password) in users {
            let _ = inner.create_user(NewUser::with_password(email, password));
        }
        Self { inner, tenant_id }
    }

    fn rewrite(&self, user: AuthUser) -> AuthUser {
        AuthUser {
            tenant_id: self.tenant_id,
            ..user
        }
    }
}

impl AuthStore for TenantScopedAuthStore {
    fn ensure_local_owner(&self) -> AuthUser {
        self.rewrite(self.inner.ensure_local_owner())
    }

    fn find_by_id(&self, id: &str) -> Option<AuthUser> {
        self.inner.find_by_id(id).map(|user| self.rewrite(user))
    }

    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser> {
        self.inner
            .find_by_identifier(identifier)
            .map(|user| self.rewrite(user))
    }

    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser> {
        self.inner
            .verify_password(identifier, password)
            .map(|user| self.rewrite(user))
    }

    fn create_user(&self, user: NewUser) -> Option<AuthUser> {
        self.inner.create_user(user).map(|user| self.rewrite(user))
    }

    fn issue_token(&self, user: &AuthUser) -> String {
        self.inner.issue_token(user)
    }

    fn resolve_token(&self, token: &str) -> Option<AuthUser> {
        self.inner
            .resolve_token(token)
            .map(|user| self.rewrite(user))
    }

    fn revoke_token(&self, token: &str) -> bool {
        self.inner.revoke_token(token)
    }
}

/// 测试用认证存储：为两个租户各持有一份用户表，令牌解析时返回签发租户的用户。
struct MultiTenantAuthStore {
    tenants: Vec<TenantScopedAuthStore>,
}

impl MultiTenantAuthStore {
    fn new() -> Self {
        Self {
            tenants: vec![
                TenantScopedAuthStore::new(1, &[("alice@example.com", "alice-pass")]),
                TenantScopedAuthStore::new(2, &[("carol@example.com", "carol-pass")]),
            ],
        }
    }
}

impl AuthStore for MultiTenantAuthStore {
    fn ensure_local_owner(&self) -> AuthUser {
        self.tenants[0].ensure_local_owner()
    }

    fn find_by_id(&self, id: &str) -> Option<AuthUser> {
        self.tenants.iter().find_map(|tenant| tenant.find_by_id(id))
    }

    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser> {
        self.tenants
            .iter()
            .find_map(|tenant| tenant.find_by_identifier(identifier))
    }

    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser> {
        self.tenants
            .iter()
            .find_map(|tenant| tenant.verify_password(identifier, password))
    }

    fn create_user(&self, user: NewUser) -> Option<AuthUser> {
        self.tenants[0].create_user(user)
    }

    fn issue_token(&self, user: &AuthUser) -> String {
        self.tenants
            .iter()
            .find(|tenant| tenant.tenant_id == user.tenant_id)
            .unwrap_or(&self.tenants[0])
            .issue_token(user)
    }

    fn resolve_token(&self, token: &str) -> Option<AuthUser> {
        self.tenants
            .iter()
            .find_map(|tenant| tenant.resolve_token(token))
    }

    fn revoke_token(&self, token: &str) -> bool {
        self.tenants.iter().any(|tenant| tenant.revoke_token(token))
    }
}

#[tokio::test]
async fn sessions_require_a_valid_bearer_token() {
    let app = loopback_app();

    // 未认证请求一律 401，且不透露内部细节。
    for request in [
        request("GET", "/v1/sessions"),
        post_json("/v1/sessions", &json!({ "title": "unauthorized" })),
        request("GET", "/v1/sessions/sess_missing"),
        request("DELETE", "/v1/sessions/sess_missing"),
        with_bearer("GET", "/v1/sessions", "chiron_not-a-real-token"),
    ] {
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = read_json(response).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "unauthorized");
        let raw = serde_json::to_string(&body).expect("body must serialize");
        assert!(!raw.contains("argon2"));
        assert!(!raw.contains("chiron_"));
        assert!(!raw.contains("password"));
    }

    // 上面的未认证请求没有产生任何写入。
    let token = bootstrap_owner_token(&app).await;
    let response = app
        .oneshot(with_bearer("GET", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 0);
}

#[tokio::test]
async fn readonly_role_can_read_but_cannot_modify_sessions() {
    let app = app_from(
        AppState::default().with_auth_store(auth_store_with(
            "viewer@example.com",
            ROLE_READONLY,
            "viewer-pass",
        )),
        REMOTE_PEER,
    );
    let token = login_token(&app, "viewer@example.com", "viewer-pass").await;

    // readonly 拥有 chat:read。
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 0);

    // 没有 chat:write：创建与删除都 403。
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "should not exist" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = read_json(response).await;
    assert_eq!(body["success"], false);
    assert_eq!(body["code"], "forbidden");
    assert!(!serde_json::to_string(&body).unwrap().contains("chat:write"));

    let response = app
        .clone()
        .oneshot(with_bearer("DELETE", "/v1/sessions/sess_missing", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // 被拒绝的创建没有落库。
    let response = app
        .oneshot(with_bearer("GET", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 0);
}

#[tokio::test]
async fn unknown_roles_are_forbidden_from_session_routes() {
    let app = app_from(
        AppState::default().with_auth_store(auth_store_with(
            "guest@example.com",
            "intruder",
            "guest-pass",
        )),
        REMOTE_PEER,
    );
    let token = login_token(&app, "guest@example.com", "guest-pass").await;

    // 令牌本身有效、可以读取自己的会话。
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);

    // 但未知角色没有任何权限（fail-closed）。
    for request in [
        with_bearer("GET", "/v1/sessions", &token),
        with_token(
            post_json("/v1/sessions", &json!({ "title": "nope" })),
            &token,
        ),
        with_bearer("DELETE", "/v1/sessions/sess_missing", &token),
    ] {
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = read_json(response).await;
        assert_eq!(body["code"], "forbidden");
    }
}

#[tokio::test]
async fn revoked_tokens_cannot_access_sessions() {
    let app = loopback_app();
    let token = bootstrap_owner_token(&app).await;

    let response = app
        .clone()
        .oneshot(with_bearer("DELETE", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let response = app
        .oneshot(with_bearer("GET", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
