//! 会话重命名路由集成测试：PATCH /v1/sessions/{id} 的鉴权、标题校验、作用域隔离与持久化。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::{InMemoryAuthStore, NewUser};
use chiron_gateway::config::{
    Config, DEFAULT_SESSION_TITLE, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN,
    ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED, SESSION_TITLE_MAX_CHARS,
};
use chiron_gateway::router::router;
use chiron_store::{SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const MEMBER_PASSWORD: &str = "rename-test-password";

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    raw_request(
        method,
        uri,
        serde_json::to_vec(body).expect("body must serialize"),
    )
}

fn raw_request(method: &str, uri: &str, body: Vec<u8>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request must build")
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

async fn bootstrap_owner_token(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    read_json(response).await["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn login_token(app: &Router, email: &str, password: &str) -> String {
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": password }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    read_json(response).await["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": title })),
            token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    read_json(response).await["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned()
}

async fn get_session(app: &Router, token: &str, id: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            request("GET", &format!("/v1/sessions/{id}")),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn patch_session(app: &Router, token: &str, id: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("PATCH", &format!("/v1/sessions/{id}"), body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

fn member(email: &str) -> NewUser {
    NewUser::with_password(email, MEMBER_PASSWORD)
}

#[tokio::test]
async fn rename_session_requires_bearer_and_chat_write() {
    let auth = InMemoryAuthStore::new().with_user(NewUser {
        email: "reader@example.com".to_owned(),
        username: String::new(),
        name: "Reader".to_owned(),
        role: "readonly".to_owned(),
        password: Some(MEMBER_PASSWORD.to_owned()),
    });
    let app = app_from(
        AppState::default().with_auth_store(Arc::new(auth)),
        LOOPBACK_PEER,
    );
    let owner_token = bootstrap_owner_token(&app).await;
    let reader_token = login_token(&app, "reader@example.com", MEMBER_PASSWORD).await;
    let session_id = create_session(&app, &owner_token, "original").await;

    // 未认证 / 无效令牌：先鉴权，再谈请求体。
    for token in [None, Some("chiron_not_a_real_token")] {
        let mut request = json_request(
            "PATCH",
            &format!("/v1/sessions/{session_id}"),
            &json!({ "title": "hijacked" }),
        );
        if let Some(token) = token {
            request = with_token(request, token);
        }
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request must not fail");
        let (status, body) = status_json(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    }

    // 只读角色缺少 chat:write：403，且标题不变。
    let (status, body) = patch_session(
        &app,
        &reader_token,
        &session_id,
        &json!({ "title": "hijacked" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
    let (status, body) = get_session(&app, &owner_token, &session_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], "original");
}

#[tokio::test]
async fn rename_session_validates_title_and_updates_detail_and_list() {
    let app = app_from(AppState::default(), LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    let session_id = create_session(&app, &token, "original").await;

    let (status, created_before) = get_session(&app, &token, &session_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created_before["data"]["title"], "original");
    let created_at = created_before["data"]["created_at"].clone();

    let (status, body) = patch_session(
        &app,
        &token,
        &session_id,
        &json!({ "title": "  renamed title  " }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["id"], session_id.as_str());
    assert_eq!(body["data"]["title"], "renamed title");
    assert_eq!(
        body["data"]["created_at"], created_at,
        "rename must not change created_at"
    );

    let (status, body) = get_session(&app, &token, &session_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], "renamed title");

    let response = app
        .clone()
        .oneshot(with_token(request("GET", "/v1/sessions"), &token))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], session_id.as_str());
    assert_eq!(body["data"]["items"][0]["title"], "renamed title");

    // 200 字符（上限）可接受；201 字符 400。
    let max_title = "t".repeat(SESSION_TITLE_MAX_CHARS);
    let (status, body) =
        patch_session(&app, &token, &session_id, &json!({ "title": max_title })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], max_title);

    for (label, body_value) in [
        ("missing title", json!({})),
        ("null title", json!({ "title": null })),
        ("empty title", json!({ "title": "" })),
        ("whitespace title", json!({ "title": "   " })),
        (
            "overlong title",
            json!({ "title": "t".repeat(SESSION_TITLE_MAX_CHARS + 1) }),
        ),
        ("non-string title", json!({ "title": 5 })),
        (
            "unknown field",
            json!({ "title": "valid", "model": "some-model" }),
        ),
        ("array body", json!([])),
        ("string body", json!("title")),
    ] {
        let (status, body) = patch_session(&app, &token, &session_id, &body_value).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{label}");
    }

    for (label, raw) in [
        ("invalid json", b"{".to_vec()),
        ("empty body", Vec::new()),
        ("null body", b"null".to_vec()),
    ] {
        let response = app
            .clone()
            .oneshot(with_token(
                raw_request("PATCH", &format!("/v1/sessions/{session_id}"), raw),
                &token,
            ))
            .await
            .expect("request must not fail");
        let (status, body) = status_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{label}");
    }

    // 所有失败请求之后，标题仍是上一次成功写入的值。
    let (status, body) = get_session(&app, &token, &session_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], max_title);

    // 未知会话 404，且不泄漏是否存在。
    for missing in ["sess_missing", "sess-unknown"] {
        let (status, body) = patch_session(&app, &token, missing, &json!({ "title": "x" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    }

    // 显式重命名为默认标题文本是合法标题（不是空白，不回落）。
    let (status, body) = patch_session(
        &app,
        &token,
        &session_id,
        &json!({ "title": DEFAULT_SESSION_TITLE }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], DEFAULT_SESSION_TITLE);
}

#[tokio::test]
async fn rename_session_is_scoped_by_user_and_tenant_and_persists_across_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");

    let (alice_token, session_id) = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        state
            .auth_store()
            .create_user(member("alice@example.com"))
            .expect("create alice");
        state
            .auth_store()
            .create_user(member("bob@example.com"))
            .expect("create bob");
        let carol = state
            .auth_store()
            .create_user(member("carol@example.com"))
            .expect("create carol");
        store
            .update_user(&carol.id, UserUpdate::new().with_tenant_id(2))
            .expect("move carol to tenant 2");
        let app = app_from(state, LOOPBACK_PEER);
        let alice_token = login_token(&app, "alice@example.com", MEMBER_PASSWORD).await;
        let bob_token = login_token(&app, "bob@example.com", MEMBER_PASSWORD).await;
        let carol_token = login_token(&app, "carol@example.com", MEMBER_PASSWORD).await;
        let session_id = create_session(&app, &alice_token, "alice original").await;

        // 同租户的其他用户、另一个租户的同名操作都必须 404，且不修改标题。
        for (label, token) in [
            ("bob in the same tenant", &bob_token),
            ("carol in tenant 2", &carol_token),
        ] {
            let (status, body) =
                patch_session(&app, token, &session_id, &json!({ "title": "hijacked" })).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
            assert_eq!(body["code"], ERROR_CODE_NOT_FOUND, "{label}");
        }
        let (status, body) =
            patch_session(&app, &alice_token, "sess_missing", &json!({ "title": "x" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);

        let (_, body) = get_session(&app, &alice_token, &session_id).await;
        assert_eq!(body["data"]["title"], "alice original");

        let (status, body) = patch_session(
            &app,
            &alice_token,
            &session_id,
            &json!({ "title": "  alice renamed  " }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["title"], "alice renamed");
        let (_, body) = get_session(&app, &alice_token, &session_id).await;
        assert_eq!(body["data"]["title"], "alice renamed");

        // 当前列表（分页按创建时间倒序）也立即反映新标题。
        let response = app
            .clone()
            .oneshot(with_token(request("GET", "/v1/sessions"), &alice_token))
            .await
            .expect("request must not fail");
        let body = read_json(response).await;
        assert_eq!(body["data"]["items"][0]["title"], "alice renamed");
        (alice_token, session_id)
    };

    // 重新打开数据库与网关状态：旧令牌仍有效，详情与列表都保留新标题。
    let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);
    let (status, body) = get_session(&app, &alice_token, &session_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["title"], "alice renamed");

    let response = app
        .clone()
        .oneshot(with_token(request("GET", "/v1/sessions"), &alice_token))
        .await
        .expect("request must not fail");
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], session_id.as_str());
    assert_eq!(body["data"]["items"][0]["title"], "alice renamed");
}

#[tokio::test]
async fn rename_session_reports_storage_failure_as_500() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(member("alice@example.com"))
        .expect("create alice");
    let app = app_from(state, LOOPBACK_PEER);
    let token = login_token(&app, "alice@example.com", MEMBER_PASSWORD).await;
    let session_id = create_session(&app, &token, "original").await;

    let (status, _) = patch_session(
        &app,
        &token,
        &session_id,
        &json!({ "title": "before failure" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // 模拟存储故障：会话表不可用后，重命名必须 500，而不是伪装成 404。
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    raw.execute_batch("DROP TABLE sessions;")
        .expect("drop sessions table");
    drop(raw);

    let (status, body) = patch_session(
        &app,
        &token,
        &session_id,
        &json!({ "title": "after failure" }),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);
}
