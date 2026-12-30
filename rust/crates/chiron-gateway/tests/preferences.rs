//! 偏好路由集成测试：Bearer 鉴权、严格字段校验、用户/租户隔离、默认值、持久化与 fail-closed。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::{InMemoryAuthStore, NewUser};
use chiron_gateway::config::{
    Config, DEFAULT_PREFERENCES_PATH, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN,
    ERROR_CODE_INTERNAL, ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::preferences::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, DEFAULT_LANGUAGE, DEFAULT_THEME, UserPreferences,
};
use chiron_gateway::router::router;
use chiron_store::{SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const MEMBER_PASSWORD: &str = "prefs-test-password";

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

async fn get_preferences(app: &Router, token: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(request("GET", DEFAULT_PREFERENCES_PATH), token))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn put_preferences(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("PUT", DEFAULT_PREFERENCES_PATH, body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

fn default_preferences_json() -> Value {
    json!({ "theme": DEFAULT_THEME, "language": DEFAULT_LANGUAGE })
}

fn member(email: &str) -> NewUser {
    NewUser::with_password(email, MEMBER_PASSWORD)
}

#[tokio::test]
async fn preferences_require_bearer_before_parsing_and_return_defaults() {
    // 认证先于请求体校验；本地引导开关不影响未授权请求的 401。
    for local_bootstrap in [true, false] {
        let config = Config {
            local_bootstrap,
            ..Config::default()
        };
        let app = app_from(AppState::new(config), LOOPBACK_PEER);

        let (status, body) = get_preferences(&app, "no-token").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(json_request(
                "PUT",
                DEFAULT_PREFERENCES_PATH,
                &json!({ "theme": "not-a-theme" }),
            ))
            .await
            .expect("request must not fail");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "missing bearer must win over body validation"
        );

        let response = app
            .clone()
            .oneshot(with_token(
                json_request("PUT", DEFAULT_PREFERENCES_PATH, &json!("not-json-object")),
                "chiron_not_a_real_token",
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    let app = app_from(AppState::default(), LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;

    let (status, body) = get_preferences(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["data"], default_preferences_json());

    let saved = json!({ "theme": "chiron-light", "language": "ar" });
    let (status, body) = put_preferences(&app, &token, &saved).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], saved);
    let (status, body) = get_preferences(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], saved);
}

#[tokio::test]
async fn preferences_reject_invalid_bodies_and_oversized_payloads_without_writing() {
    let app = app_from(AppState::default(), LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    let baseline = json!({ "theme": "chiron-light", "language": "en-US" });
    let (status, _) = put_preferences(&app, &token, &baseline).await;
    assert_eq!(status, StatusCode::OK);

    for (label, body) in [
        ("empty object", json!({})),
        ("missing language", json!({ "theme": "chiron-dark" })),
        ("missing theme", json!({ "language": "zh-CN" })),
        (
            "pascal-case theme alias",
            json!({ "theme": "ChironDark", "language": "zh-CN" }),
        ),
        (
            "unknown language",
            json!({ "theme": "chiron-dark", "language": "fr" }),
        ),
        (
            "lower-case language",
            json!({ "theme": "chiron-dark", "language": "zh-cn" }),
        ),
        (
            "unknown field",
            json!({ "theme": "chiron-dark", "language": "zh-CN", "fontSize": 18 }),
        ),
        (
            "non-string theme",
            json!({ "theme": 1, "language": "zh-CN" }),
        ),
        (
            "huge theme value",
            json!({ "theme": "x".repeat(10_000), "language": "zh-CN" }),
        ),
        ("array body", json!([])),
        ("string body", json!("chiron-dark")),
    ] {
        let (status, response) = put_preferences(&app, &token, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {response}");
        assert_eq!(response["code"], ERROR_CODE_BAD_REQUEST, "{label}");
    }

    for (label, raw) in [
        ("invalid json", b"{".to_vec()),
        ("empty body", Vec::new()),
        ("null body", b"null".to_vec()),
    ] {
        let response = app
            .clone()
            .oneshot(with_token(
                raw_request("PUT", DEFAULT_PREFERENCES_PATH, raw),
                &token,
            ))
            .await
            .expect("request must not fail");
        let (status, body) = status_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{label}");
    }

    // 所有失败请求都不得修改已保存的偏好。
    let (status, body) = get_preferences(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], baseline);

    // 通用请求体上限仍然生效并返回 413（这里不先按字面解析 JSON）。
    let config = Config {
        max_body_bytes: 128,
        ..Config::default()
    };
    let limited = app_from(AppState::new(config), LOOPBACK_PEER);
    let limited_token = bootstrap_owner_token(&limited).await;
    let response = limited
        .clone()
        .oneshot(with_token(
            raw_request("PUT", DEFAULT_PREFERENCES_PATH, vec![b' '; 300]),
            &limited_token,
        ))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["code"], ERROR_CODE_PAYLOAD_TOO_LARGE);
    let (status, body) = get_preferences(&limited, &limited_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], default_preferences_json());
}

#[tokio::test]
async fn preferences_isolate_users_and_tenants_in_sqlite() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let alice = state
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
    // 把 carol 放到另一个租户，模拟团队 / 多租户部署。
    store
        .update_user(&carol.id, UserUpdate::new().with_tenant_id(2))
        .expect("move carol to tenant 2");
    let app = app_from(state, LOOPBACK_PEER);
    let alice_token = login_token(&app, "alice@example.com", MEMBER_PASSWORD).await;
    let bob_token = login_token(&app, "bob@example.com", MEMBER_PASSWORD).await;
    let carol_token = login_token(&app, "carol@example.com", MEMBER_PASSWORD).await;

    let alice_prefs = json!({ "theme": "chiron-light", "language": "ar" });
    let (status, _) = put_preferences(&app, &alice_token, &alice_prefs).await;
    assert_eq!(status, StatusCode::OK);

    for (label, token) in [("bob", &bob_token), ("carol in tenant 2", &carol_token)] {
        let (status, body) = get_preferences(&app, token).await;
        assert_eq!(status, StatusCode::OK, "{label}");
        assert_eq!(
            body["data"],
            default_preferences_json(),
            "{label} must not see alice's preferences"
        );
    }

    let bob_prefs = json!({ "theme": "chiron-dark", "language": "en-US" });
    let (status, _) = put_preferences(&app, &bob_token, &bob_prefs).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get_preferences(&app, &alice_token).await;
    assert_eq!(body["data"], alice_prefs, "bob must not overwrite alice");

    let carol_prefs = json!({ "theme": "chiron-light", "language": "zh-CN" });
    let (status, _) = put_preferences(&app, &carol_token, &carol_prefs).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get_preferences(&app, &carol_token).await;
    assert_eq!(body["data"], carol_prefs);
    let (_, body) = get_preferences(&app, &alice_token).await;
    assert_eq!(
        body["data"], alice_prefs,
        "same-tenant users stay isolated from tenant 2"
    );

    // 同一个用户 id 换到另一个租户后，看不到原租户的偏好；切回后原偏好仍在。
    store
        .update_user(&alice.id, UserUpdate::new().with_tenant_id(2))
        .expect("move alice to tenant 2");
    let (status, body) = get_preferences(&app, &alice_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        default_preferences_json(),
        "the same user id in tenant 2 must not inherit tenant 1 preferences"
    );
    let (_, body) = get_preferences(&app, &carol_token).await;
    assert_eq!(
        body["data"], carol_prefs,
        "alice moving tenants must not change carol's preferences"
    );
    store
        .update_user(&alice.id, UserUpdate::new().with_tenant_id(1))
        .expect("move alice back to tenant 1");
    let (_, body) = get_preferences(&app, &alice_token).await;
    assert_eq!(body["data"], alice_prefs);
}

#[tokio::test]
async fn preferences_storage_failure_is_fail_closed_and_settings_stay_separate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");

    let token = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        let user = state
            .auth_store()
            .create_user(member("alice@example.com"))
            .expect("create alice");
        store
            .set_setting("theme", json!("global-theme"))
            .expect("set global setting");
        assert_ne!(user.id, "");
        let app = app_from(state, LOOPBACK_PEER);
        let token = login_token(&app, "alice@example.com", MEMBER_PASSWORD).await;
        let saved = json!({ "theme": "chiron-light", "language": "ar" });
        let (status, _) = put_preferences(&app, &token, &saved).await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = get_preferences(&app, &token).await;
        assert_eq!(body["data"], saved);
        token
    };

    // 重新打开数据库：旧令牌与偏好都还在，且只落在 user_preferences，不污染 settings。
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let counts: (i64, i64) = raw
        .query_row(
            "SELECT
                 (SELECT COUNT(*) FROM user_preferences),
                 (SELECT COUNT(*) FROM settings WHERE \"key\" = 'theme')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count rows");
    assert_eq!(counts, (1, 1));
    drop(raw);

    let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);
    let (status, body) = get_preferences(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        json!({ "theme": "chiron-light", "language": "ar" }),
        "preferences must survive a database reopen"
    );

    // 模拟持久化故障：偏好表不可用后，读取与保存都必须 500，不能回退默认值或报成功。
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    raw.execute_batch("DROP TABLE user_preferences;")
        .expect("drop preferences table");
    drop(raw);

    let (status, body) = get_preferences(&app, &token).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);
    let replacement = json!({ "theme": "chiron-dark", "language": "zh-CN" });
    let (status, body) = put_preferences(&app, &token, &replacement).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);

    assert_eq!(
        store
            .get_setting("theme")
            .expect("read global setting")
            .map(|setting| setting.value),
        Some(json!("global-theme")),
        "preference failures must not disturb global settings"
    );
}

#[tokio::test]
async fn readonly_can_read_but_cannot_save_preferences() {
    let auth = InMemoryAuthStore::new()
        .with_user(NewUser {
            email: "reader@example.com".to_owned(),
            username: String::new(),
            name: "Reader".to_owned(),
            role: "readonly".to_owned(),
            password: Some(MEMBER_PASSWORD.to_owned()),
        })
        .with_user(member("writer@example.com"));
    let app = app_from(
        AppState::default().with_auth_store(Arc::new(auth)),
        LOOPBACK_PEER,
    );
    let reader_token = login_token(&app, "reader@example.com", MEMBER_PASSWORD).await;
    let writer_token = login_token(&app, "writer@example.com", MEMBER_PASSWORD).await;

    let (status, body) = get_preferences(&app, &reader_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], default_preferences_json());

    let wanted = json!({ "theme": "chiron-light", "language": "en-US" });
    let (status, body) = put_preferences(&app, &reader_token, &wanted).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
    let (_, body) = get_preferences(&app, &reader_token).await;
    assert_eq!(body["data"], default_preferences_json());

    // 写入者保存自己的偏好，不影响只读用户（同时证明不存在的偏好只在当前作用域生效）。
    let (status, _) = put_preferences(&app, &writer_token, &wanted).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = get_preferences(&app, &reader_token).await;
    assert_eq!(body["data"], default_preferences_json());
}

#[tokio::test]
async fn in_memory_and_sqlite_preferences_have_the_same_semantics() {
    async fn drive(app: &Router, token: &str) -> Vec<(StatusCode, Value)> {
        let mut results = Vec::new();
        results.push(get_preferences(app, token).await);
        results.push(
            put_preferences(
                app,
                token,
                &json!({ "theme": "chiron-light", "language": "ar" }),
            )
            .await,
        );
        results.push(get_preferences(app, token).await);
        results.push(
            put_preferences(
                app,
                token,
                &json!({ "theme": "chiron-dark", "language": "en-US" }),
            )
            .await,
        );
        results.push(get_preferences(app, token).await);
        results.push(
            put_preferences(
                app,
                token,
                &json!({ "theme": "ChironDark", "language": "en-US" }),
            )
            .await,
        );
        results.push(get_preferences(app, token).await);
        results
    }

    let memory_store = InMemoryAuthStore::new().with_user(member("alice@example.com"));
    let memory_state = AppState::default().with_auth_store(Arc::new(memory_store));
    let memory_app = app_from(memory_state, LOOPBACK_PEER);
    let memory_token = login_token(&memory_app, "alice@example.com", MEMBER_PASSWORD).await;

    let sqlite_store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory sqlite"));
    let sqlite_state = AppState::with_sqlite_store(Config::default(), Arc::clone(&sqlite_store));
    sqlite_state
        .auth_store()
        .create_user(member("alice@example.com"))
        .expect("create sqlite alice");
    let sqlite_app = app_from(sqlite_state, LOOPBACK_PEER);
    let sqlite_token = login_token(&sqlite_app, "alice@example.com", MEMBER_PASSWORD).await;

    let memory_results = drive(&memory_app, &memory_token).await;
    let sqlite_results = drive(&sqlite_app, &sqlite_token).await;
    assert_eq!(memory_results, sqlite_results);
    assert_eq!(memory_results[0].1["data"], default_preferences_json());
    assert_eq!(memory_results[2].1["data"]["theme"], "chiron-light");
    assert_eq!(memory_results[2].1["data"]["language"], "ar");
    assert_eq!(memory_results[4].1["data"]["theme"], "chiron-dark");
    assert_eq!(memory_results[4].1["data"]["language"], "en-US");
    assert_eq!(memory_results[5].0, StatusCode::BAD_REQUEST);
    assert_eq!(memory_results[6].1["data"]["theme"], "chiron-dark");
    assert_eq!(memory_results[6].1["data"]["language"], "en-US");
}

#[test]
fn preference_constants_match_the_ui_wire_values() {
    assert_eq!(AVAILABLE_THEMES, ["chiron-light", "chiron-dark"]);
    assert_eq!(DEFAULT_THEME, "chiron-dark");
    assert_eq!(AVAILABLE_LANGUAGES, ["zh-CN", "en-US", "ar"]);
    assert_eq!(DEFAULT_LANGUAGE, "zh-CN");

    // 默认值就是 DTO 的默认值，也是空存储读取到的值。
    let preferences = UserPreferences::default();
    assert!(preferences.is_valid());
    assert_eq!(preferences.theme, DEFAULT_THEME);
    assert_eq!(preferences.language, DEFAULT_LANGUAGE);
    assert!(!UserPreferences::new("ChironDark", "zh-CN").is_valid());
    assert!(!UserPreferences::new("chiron-dark", "fr").is_valid());
}
