//! `GET /v1/usage` 路由集成测试：鉴权顺序、真实聚合、用户/租户隔离、范围校验与 fail-closed。

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_INVALID_USAGE_RANGE, ROLE_MEMBER,
};
use chiron_gateway::router::router;
use chiron_store::{NewSession, NewTurn, SessionScope, SqliteStore, TurnOutcome, UserUpdate};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const PASSWORD: &str = "usage-test-password";

const JAN_1: i64 = 1_767_225_600_000;
const JAN_2: i64 = 1_767_312_000_000;
const JAN_3_NOON: i64 = 1_767_441_600_000;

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

async fn get_usage(app: &Router, token: &str, query: Option<&str>) -> (StatusCode, Value) {
    let uri = match query {
        Some(query) => format!("/v1/usage?{query}"),
        None => "/v1/usage".to_owned(),
    };
    let response = app
        .clone()
        .oneshot(with_token(request("GET", &uri), token))
        .await
        .expect("request must not fail");
    status_json(response).await
}

fn add_turn(
    store: &SqliteStore,
    path: &Path,
    scope: &SessionScope,
    session_id: &str,
    model: Option<&str>,
    started_at: i64,
    outcome: Option<TurnOutcome>,
) {
    let request = match model {
        Some(model) => NewTurn::new().with_model(model),
        None => NewTurn::new(),
    };
    let turn = store
        .create_turn_for(scope, session_id, request)
        .expect("create turn");
    if let Some(outcome) = outcome {
        store
            .finish_turn_for(scope, session_id, &turn.id, outcome)
            .expect("finish turn");
    }
    let raw = Connection::open(path).expect("open raw connection");
    raw.execute(
        "UPDATE turns SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![started_at, turn.id],
    )
    .expect("set started_at");
}

struct SeededUsage {
    _dir: tempfile::TempDir,
    path: PathBuf,
    app: Router,
    token: String,
}

async fn seeded_usage() -> SeededUsage {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("usage.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));

    let alice = state
        .auth_store()
        .create_user(NewUser::with_password("alice@example.com", PASSWORD))
        .expect("create alice");
    let alice_scope = SessionScope::new(&alice.id, alice.tenant_id);
    let main = store
        .create_session(NewSession::new(alice_scope.clone(), "alice main"))
        .expect("create alice main session");
    add_turn(
        &store,
        &path,
        &alice_scope,
        &main.id,
        Some("model-a"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(100, 50)),
    );
    let mut partial = TurnOutcome::failed("upstream failed");
    partial.input_tokens = Some(7);
    add_turn(
        &store,
        &path,
        &alice_scope,
        &main.id,
        Some("model-b"),
        JAN_2,
        Some(partial),
    );
    add_turn(
        &store,
        &path,
        &alice_scope,
        &main.id,
        None,
        JAN_3_NOON,
        None,
    );
    let archived = store
        .create_session(NewSession::new(alice_scope.clone(), "alice archived"))
        .expect("create archived session");
    add_turn(
        &store,
        &path,
        &alice_scope,
        &archived.id,
        Some("model-a"),
        JAN_1 + 1,
        Some(TurnOutcome::completed().with_tokens(1, 1)),
    );
    store
        .archive_session_scoped(&alice_scope, &archived.id, true)
        .expect("archive session");

    let bob = state
        .auth_store()
        .create_user(NewUser::with_password("bob@example.com", PASSWORD))
        .expect("create bob");
    let bob_scope = SessionScope::new(&bob.id, bob.tenant_id);
    let bob_session = store
        .create_session(NewSession::new(bob_scope.clone(), "bob main"))
        .expect("create bob session");
    add_turn(
        &store,
        &path,
        &bob_scope,
        &bob_session.id,
        Some("model-a"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(500, 400)),
    );

    let carol = state
        .auth_store()
        .create_user(NewUser::with_password("carol@example.com", PASSWORD))
        .expect("create carol");
    // 同一用户 id 概念外，另一租户的数据也必须隔离。
    store
        .update_user(&carol.id, UserUpdate::new().with_tenant_id(2))
        .expect("move carol to tenant 2");
    let carol_scope = SessionScope::new(&carol.id, 2);
    let carol_session = store
        .create_session(NewSession::new(carol_scope.clone(), "carol main"))
        .expect("create carol session");
    add_turn(
        &store,
        &path,
        &carol_scope,
        &carol_session.id,
        Some("model-z"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(1000, 1000)),
    );

    let app = app_from(state, LOOPBACK_PEER);
    let token = login_token(&app, "alice@example.com", PASSWORD).await;
    SeededUsage {
        _dir: dir,
        path,
        app,
        token,
    }
}

fn alice_full_usage() -> Value {
    json!({
        "from": null,
        "to": null,
        "total": {
            "turns": 4,
            "inputTokens": 108,
            "outputTokens": 51,
            "turnsMissingTokens": 2
        },
        "days": [
            {
                "date": "2026-01-01",
                "turns": 2,
                "inputTokens": 101,
                "outputTokens": 51,
                "turnsMissingTokens": 0
            },
            {
                "date": "2026-01-02",
                "turns": 1,
                "inputTokens": 7,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            },
            {
                "date": "2026-01-03",
                "turns": 1,
                "inputTokens": 0,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            }
        ],
        "byStatus": [
            {
                "status": "completed",
                "turns": 2,
                "inputTokens": 101,
                "outputTokens": 51,
                "turnsMissingTokens": 0
            },
            {
                "status": "failed",
                "turns": 1,
                "inputTokens": 7,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            },
            {
                "status": "running",
                "turns": 1,
                "inputTokens": 0,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            }
        ],
        "byModel": [
            {
                "model": "model-a",
                "turns": 2,
                "inputTokens": 101,
                "outputTokens": 51,
                "turnsMissingTokens": 0
            },
            {
                "model": "model-b",
                "turns": 1,
                "inputTokens": 7,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            },
            {
                "model": null,
                "turns": 1,
                "inputTokens": 0,
                "outputTokens": 0,
                "turnsMissingTokens": 1
            }
        ]
    })
}

fn user_with_role(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

#[tokio::test]
async fn usage_requires_bearer_then_chat_read_permission() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("usage.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(NewUser::with_password("member@example.com", PASSWORD))
        .expect("create member");
    state
        .auth_store()
        .create_user(user_with_role("guest@example.com", "guest"))
        .expect("create guest");
    state
        .auth_store()
        .create_user(user_with_role("reader@example.com", "readonly"))
        .expect("create readonly");
    let app = app_from(state, LOOPBACK_PEER);

    // 未认证先于查询参数校验：非法查询仍然 401。
    let response = app
        .clone()
        .oneshot(request("GET", "/v1/usage?from=not-a-number"))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    let (status, body) = get_usage(&app, "chiron_not_a_real_token", Some("from=nope")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    // 无 chat:read 的角色先被 403 拒绝，即使查询参数非法也不泄漏校验细节。
    let guest = login_token(&app, "guest@example.com", PASSWORD).await;
    let (status, body) = get_usage(&app, &guest, Some("from=nope")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);

    let member = login_token(&app, "member@example.com", PASSWORD).await;
    let (status, body) = get_usage(&app, &member, Some("from=nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
    assert_eq!(body["message"], ERROR_MESSAGE_INVALID_USAGE_RANGE);

    // member 与 readonly 都有 chat:read，可以在没有数据时读取真实的 0。
    for (email, expected_role) in [
        ("member@example.com", ROLE_MEMBER),
        ("reader@example.com", "readonly"),
    ] {
        let token = login_token(&app, email, PASSWORD).await;
        assert!(!token.is_empty());
        let (status, body) = get_usage(&app, &token, None).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{email} ({expected_role}) should read usage"
        );
        assert_eq!(
            body["data"],
            json!({
                "from": null,
                "to": null,
                "total": {
                    "turns": 0,
                    "inputTokens": 0,
                    "outputTokens": 0,
                    "turnsMissingTokens": 0
                },
                "days": [],
                "byStatus": [],
                "byModel": []
            })
        );
    }
}

#[tokio::test]
async fn usage_fails_closed_without_a_store_or_when_storage_breaks() {
    // 默认内存状态没有 SQLite 用量数据：必须 500，不能伪装成 0。
    let memory_app = app_from(AppState::default(), LOOPBACK_PEER);
    let owner = bootstrap_owner_token(&memory_app).await;
    let (status, body) = get_usage(&memory_app, &owner, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);
    assert_eq!(body["success"], false);

    // 真实 SQLite 存储故障（turns 表不可用）：500，不返回空摘要。
    let seeded = seeded_usage().await;
    let raw = Connection::open(&seeded.path).expect("open raw connection");
    raw.execute_batch("ALTER TABLE turns RENAME TO turns_gone;")
        .expect("break turns table");
    let (status, body) = get_usage(&seeded.app, &seeded.token, Some("from=0")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);
}

#[tokio::test]
async fn usage_returns_real_scoped_aggregates_for_the_authenticated_user_and_tenant() {
    let seeded = seeded_usage().await;

    let (status, body) = get_usage(&seeded.app, &seeded.token, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(body["data"], alice_full_usage());

    // 同租户的 bob 只看到自己的回合（500/400），看不到 alice 的数据。
    let bob = login_token(&seeded.app, "bob@example.com", PASSWORD).await;
    let (status, body) = get_usage(&seeded.app, &bob, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["total"],
        json!({
            "turns": 1,
            "inputTokens": 500,
            "outputTokens": 400,
            "turnsMissingTokens": 0
        })
    );
    assert_eq!(body["data"]["byModel"][0]["model"], "model-a");

    // carol 在租户 2：只看到自己的 1000/1000，看不到租户 1 的回合。
    let carol = login_token(&seeded.app, "carol@example.com", PASSWORD).await;
    let (status, body) = get_usage(&seeded.app, &carol, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"]["total"],
        json!({
            "turns": 1,
            "inputTokens": 1000,
            "outputTokens": 1000,
            "turnsMissingTokens": 0
        })
    );
    assert_eq!(body["data"]["byModel"][0]["model"], "model-z");
}

#[tokio::test]
async fn usage_applies_a_half_open_range_and_rejects_invalid_bounds() {
    let seeded = seeded_usage().await;

    let (status, body) =
        get_usage(&seeded.app, &seeded.token, Some(&format!("from={JAN_2}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["from"], json!(JAN_2));
    assert_eq!(body["data"]["to"], Value::Null);
    assert_eq!(
        body["data"]["total"],
        json!({
            "turns": 2,
            "inputTokens": 7,
            "outputTokens": 0,
            "turnsMissingTokens": 2
        })
    );
    assert_eq!(
        body["data"]["days"]
            .as_array()
            .expect("days array")
            .iter()
            .map(|day| day["date"].as_str().expect("date string"))
            .collect::<Vec<_>>(),
        vec!["2026-01-02", "2026-01-03"]
    );

    // to 开：恰好等于 JAN_2 的回合被排除，JAN_1 的两个回合保留。
    let (status, body) =
        get_usage(&seeded.app, &seeded.token, Some("from=0&to=1767312000000")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["from"], json!(0));
    assert_eq!(body["data"]["to"], json!(1767312000000_i64));
    assert_eq!(
        body["data"]["total"],
        json!({
            "turns": 2,
            "inputTokens": 101,
            "outputTokens": 51,
            "turnsMissingTokens": 0
        })
    );

    // from == to 是合法空区间；无匹配数据返回真实 0 与空数组。
    let (status, body) = get_usage(
        &seeded.app,
        &seeded.token,
        Some(&format!("from={JAN_2}&to={JAN_2}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["from"], json!(JAN_2));
    assert_eq!(body["data"]["to"], json!(JAN_2));
    assert_eq!(
        body["data"]["total"],
        json!({
            "turns": 0,
            "inputTokens": 0,
            "outputTokens": 0,
            "turnsMissingTokens": 0
        })
    );
    assert_eq!(body["data"]["days"], json!([]));
    assert_eq!(body["data"]["byStatus"], json!([]));
    assert_eq!(body["data"]["byModel"], json!([]));

    let reversed = format!("from={JAN_2}&to={}", JAN_2 - 1);
    for query in [
        "from=abc",
        "to=abc",
        "from=-1",
        "to=-1",
        "from=10&to=5",
        "from=",
        "to=",
        "from=9223372036854775808",
        reversed.as_str(),
    ] {
        let (status, body) = get_usage(&seeded.app, &seeded.token, Some(query)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "query {query:?} must be rejected"
        );
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        assert_eq!(body["message"], ERROR_MESSAGE_INVALID_USAGE_RANGE);
    }
}

#[tokio::test]
async fn usage_fails_closed_on_corrupt_turn_values() {
    let seeded = seeded_usage().await;
    let raw = Connection::open(&seeded.path).expect("open raw connection");
    raw.execute_batch("UPDATE turns SET input_tokens = -5;")
        .expect("inject corrupt token count");

    let (status, body) = get_usage(&seeded.app, &seeded.token, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], ERROR_CODE_INTERNAL);
    assert_eq!(body["success"], false);
}
