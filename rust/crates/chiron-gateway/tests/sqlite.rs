//! SQLite 持久化集成测试：`SqliteStore` + `AppState::with_sqlite_store` 的跨重启闭环、
//! 口令哈希、令牌摘要 / TTL、并发 owner 引导与存储错误的 fail-closed 行为。

use std::net::SocketAddr;
use std::sync::{Arc, Barrier};
use std::thread;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::auth::{AuthStore, NewUser};
use chiron_gateway::config::{
    AUTH_TOKEN_TTL, Config, DEFAULT_SESSION_TITLE, LOCAL_OWNER_EMAIL, ROLE_MEMBER, ROLE_OWNER,
    SESSION_TITLE_MAX_CHARS, USER_ID_PREFIX,
};
use chiron_gateway::router::router;
use chiron_gateway::session::{NewSession, SessionStore};
use chiron_gateway::{AppState, SqliteAuthStore, SqliteSessionStore};
use chiron_store::{NewUser as StoreNewUser, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// 本机回环来源地址，用于触发本地 owner 免口令引导。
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

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn with_bearer(method: &str, uri: &str, token: &str) -> Request<Body> {
    with_token(request(method, uri), token)
}

fn app_from(state: AppState, peer: &str) -> Router {
    let addr: SocketAddr = peer.parse().expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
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

async fn create_session_via_http(app: &Router, token: &str, title: &str) -> String {
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": title })),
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

/// 与网关相同的 SHA-256 十六进制摘要，仅用于核对落库内容。
fn token_digest(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[tokio::test]
async fn sqlite_state_persists_owner_token_sessions_and_password_login_across_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");

    let (owner_id, owner_token, session_id) = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        let created = state
            .auth_store()
            .create_user(NewUser::with_password("alice@example.com", "s3cret"))
            .expect("create password user");
        assert_eq!(created.role, ROLE_MEMBER);
        assert!(created.password_set);

        let app = app_from(state, LOOPBACK_PEER);
        let response = app
            .clone()
            .oneshot(request("POST", "/v1/auth/session"))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        let owner_id = body["data"]["user"]["id"]
            .as_str()
            .expect("owner id must be a string")
            .to_owned();
        let owner_token = body["data"]["token"]
            .as_str()
            .expect("token must be a string")
            .to_owned();
        assert_eq!(body["data"]["user"]["email"], LOCAL_OWNER_EMAIL);
        assert_eq!(body["data"]["user"]["role"], ROLE_OWNER);
        assert_eq!(body["data"]["user"]["password_set"], false);

        let response = app
            .clone()
            .oneshot(with_token(
                post_json("/v1/sessions", &json!({ "title": "persisted" })),
                &owner_token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = read_json(response).await;
        assert_eq!(body["data"]["title"], "persisted");
        let session_id = body["data"]["id"]
            .as_str()
            .expect("session id must be a string")
            .to_owned();
        (owner_id, owner_token, session_id)
    };

    // 关闭后直接从库里核对：口令仅以 Argon2id PHC 串落库，owner 只有一行。
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let (password_hash, owner_rows): (String, i64) = raw
        .query_row(
            "SELECT
                 (SELECT password_hash FROM users WHERE email = 'alice@example.com'),
                 (SELECT COUNT(*) FROM users WHERE email = ?1)",
            [LOCAL_OWNER_EMAIL],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("inspect stored credentials");
    assert!(
        password_hash.starts_with("$argon2id$v=19$"),
        "{password_hash}"
    );
    assert!(!password_hash.contains("s3cret"));
    assert_eq!(owner_rows, 1);
    drop(raw);

    // 重新打开数据库和 AppState：旧令牌、旧会话、owner 与口令账号都必须仍然可用。
    let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    assert_eq!(
        store.schema_version().expect("schema version"),
        chiron_store::SCHEMA_VERSION
    );
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);

    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &owner_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["user"]["id"], owner_id.as_str());

    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{session_id}"),
            &owner_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["data"]["title"], "persisted");

    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/sessions", &owner_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], session_id.as_str());

    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(
        body["data"]["user"]["id"],
        owner_id.as_str(),
        "restart must reuse the existing owner"
    );
    let users = store.list_users(-1, 0).expect("list users");
    assert_eq!(
        users
            .iter()
            .filter(|user| user.email == LOCAL_OWNER_EMAIL)
            .count(),
        1
    );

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
    assert_eq!(body["data"]["user"]["email"], "alice@example.com");
    assert_eq!(body["data"]["user"]["password_set"], true);
    assert_eq!(body["data"]["user"]["role"], ROLE_MEMBER);

    let response = app
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com", "password": "wrong" }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn sqlite_tokens_store_only_digests_with_ttl_and_expired_tokens_are_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let user = state
        .auth_store()
        .create_user(NewUser::with_password("ttl@example.com", "pw123456"))
        .expect("create user");

    let before = chiron_store::now_ms();
    let token = state.auth_store().issue_token(&user);
    let after = chiron_store::now_ms();
    assert!(token.starts_with("chiron_"));

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let (stored_hash, created_at, expires_at): (String, i64, i64) = raw
        .query_row(
            "SELECT token_hash, created_at, expires_at FROM auth_tokens WHERE user_id = ?1",
            [&user.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("token row must exist");
    assert_eq!(stored_hash, token_digest(&token));
    assert_ne!(
        stored_hash, token,
        "plaintext token must never be persisted"
    );
    assert_eq!(stored_hash.len(), 64);
    assert!(
        stored_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
    assert!(created_at >= before && created_at <= after);
    let ttl_ms = i64::try_from(AUTH_TOKEN_TTL.as_millis()).expect("token ttl must fit into i64");
    assert!(
        (expires_at - created_at - ttl_ms).abs() <= 50,
        "token must expire after the configured ttl: created={created_at}, expires={expires_at}, ttl={ttl_ms}"
    );
    raw.execute(
        "UPDATE auth_tokens SET expires_at = 0 WHERE user_id = ?1",
        [&user.id],
    )
    .expect("expire token");
    drop(raw);

    let app = app_from(state, LOOPBACK_PEER);
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = app
        .oneshot(with_bearer("GET", "/v1/sessions", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn sqlite_ensure_local_owner_is_safe_under_concurrent_bootstrap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    // 用户名碰瓷 owner 邮箱的账号不能被误当作 owner。
    store
        .create_user(StoreNewUser::new("", LOCAL_OWNER_EMAIL))
        .expect("create username impostor");
    let auth = Arc::new(SqliteAuthStore::new(Arc::clone(&store)));
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let auth = Arc::clone(&auth);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                auth.ensure_local_owner()
            })
        })
        .collect();
    let owners: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("bootstrap thread must not panic"))
        .collect();

    let first = &owners[0];
    assert!(first.id.starts_with(USER_ID_PREFIX));
    assert_eq!(first.email, LOCAL_OWNER_EMAIL);
    assert_eq!(first.name, "Local");
    assert_eq!(first.role, ROLE_OWNER);
    assert!(!first.password_set);
    for owner in &owners[1..] {
        assert_eq!(owner, first);
    }
    assert_eq!(auth.ensure_local_owner(), *first);

    let users = store.list_users(-1, 0).expect("list users");
    let owner_rows: Vec<_> = users
        .iter()
        .filter(|user| user.email == LOCAL_OWNER_EMAIL)
        .collect();
    assert_eq!(
        owner_rows.len(),
        1,
        "concurrent bootstrap must create one owner"
    );
    assert_eq!(owner_rows[0].id, first.id);
    assert_eq!(owner_rows[0].role, ROLE_OWNER);
    assert_eq!(users.len(), 2, "impostor row plus exactly one owner row");
}

#[test]
fn sqlite_adapters_roundtrip_and_reject_invalid_inputs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let auth = SqliteAuthStore::new(Arc::clone(&store));
    let sessions = SqliteSessionStore::new(Arc::clone(&store));

    // 损坏的口令哈希只导致口令登录失败，不会 panic 或绕过校验。
    store
        .create_user(StoreNewUser::new("broken@example.com", "").with_password_hash("not-a-phc"))
        .expect("create broken-hash user");
    assert!(
        auth.verify_password("broken@example.com", "anything")
            .is_none()
    );
    assert!(
        auth.verify_password("missing@example.com", "anything")
            .is_none()
    );

    let created = auth
        .create_user(NewUser {
            email: String::new(),
            username: "Bob".to_owned(),
            name: String::new(),
            role: String::new(),
            password: Some("hunter2".to_owned()),
        })
        .expect("username-only user must be accepted");
    assert_eq!(created.username, "bob");
    assert_eq!(created.email, "");
    assert_eq!(created.name, "bob");
    assert_eq!(created.nickname, "bob");
    assert_eq!(created.role, ROLE_MEMBER);
    assert_eq!(created.tenant_id, 1);
    assert!(created.password_set);
    assert_eq!(
        auth.verify_password("BOB", "hunter2"),
        Some(created.clone())
    );
    assert!(auth.verify_password("bob", "wrong").is_none());
    assert!(
        auth.create_user(NewUser::with_password("bobby@example.com", "x"))
            .is_some()
    );
    assert!(
        auth.create_user(NewUser {
            email: String::new(),
            username: String::new(),
            name: String::new(),
            role: String::new(),
            password: None,
        })
        .is_none()
    );
    assert!(
        auth.create_user(NewUser::with_password("bobby@example.com", "other"))
            .is_none()
    );
    let stored = store
        .find_user_by_identifier("bobby@example.com")
        .expect("find user")
        .expect("user exists");
    assert!(
        stored
            .password_hash
            .as_deref()
            .is_some_and(|hash| hash.starts_with("$argon2id$v=19$"))
    );

    let token = auth.issue_token(&created);
    assert!(token.starts_with("chiron_"));
    assert_eq!(auth.resolve_token(&token), Some(created.clone()));
    assert!(auth.revoke_token(&token));
    assert!(!auth.revoke_token(&token));
    assert!(auth.resolve_token(&token).is_none());
    assert!(auth.find_by_id(&created.id).is_some());
    assert!(auth.find_by_id("usr_missing").is_none());

    let other = auth
        .create_user(NewUser::with_password("other@example.com", "other-pass"))
        .expect("create other user");

    let first = sessions.create(
        &created,
        NewSession {
            title: "  first  ".to_owned(),
        },
    );
    assert_eq!(first.title, "first");
    assert!(first.id.starts_with("sess_"));
    assert!(first.created_at.ends_with('Z'));
    assert_eq!(sessions.get(&created, &first.id), Some(first.clone()));
    assert_eq!(sessions.get(&created, "sess_missing"), None);
    assert_eq!(sessions.get(&other, &first.id), None);
    assert_eq!(sessions.list(&other, 10, 0).total, 0);
    assert!(sessions.rename(&other, &first.id, "hijacked").is_none());
    assert_eq!(
        sessions.get(&created, &first.id).expect("owner get").title,
        "first"
    );
    assert_eq!(
        sessions
            .rename(&created, &first.id, "renamed")
            .expect("owner rename")
            .title,
        "renamed"
    );

    let defaulted = sessions.create(
        &created,
        NewSession {
            title: "   ".to_owned(),
        },
    );
    assert_eq!(defaulted.title, DEFAULT_SESSION_TITLE);
    let oversized = sessions.create(
        &created,
        NewSession {
            title: "x".repeat(SESSION_TITLE_MAX_CHARS + 10),
        },
    );
    assert_eq!(oversized.title.chars().count(), SESSION_TITLE_MAX_CHARS);

    let page = sessions.list(&created, 2, 0);
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].id, oversized.id);
    let beyond = sessions.list(&created, 2, 2);
    assert_eq!(beyond.total, 3);
    assert_eq!(beyond.items.len(), 1);
    assert_eq!(beyond.items[0].id, first.id);

    assert!(!sessions.delete(&other, &first.id));
    assert!(sessions.delete(&created, &first.id));
    assert!(!sessions.delete(&created, &first.id));
    assert!(sessions.get(&created, &first.id).is_none());
    assert_eq!(sessions.list(&created, 10, 0).total, 2);
}

#[tokio::test]
async fn sqlite_sessions_are_isolated_by_account_and_tenant_across_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");

    let (alice_token, bob_token, carol_token) = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let auth = SqliteAuthStore::new(Arc::clone(&store));
        let alice = auth
            .create_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .expect("create alice");
        let bob = auth
            .create_user(NewUser::with_password("bob@example.com", "bob-pass"))
            .expect("create bob");
        let carol_record = store
            .create_user(
                StoreNewUser::new("carol@example.com", "")
                    .with_name("Carol")
                    .with_tenant_id(7),
            )
            .expect("create carol");
        assert_eq!(carol_record.tenant_id, 7);
        let carol = auth
            .find_by_identifier("carol@example.com")
            .expect("find carol");
        assert_eq!(carol.tenant_id, 7);
        (
            auth.try_issue_token(&alice).expect("alice token"),
            auth.try_issue_token(&bob).expect("bob token"),
            auth.try_issue_token(&carol).expect("carol token"),
        )
    };

    let (alice_id, bob_id, carol_id) = {
        let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        let app = app_from(state, LOOPBACK_PEER);

        let alice_id = create_session_via_http(&app, &alice_token, "alice only").await;
        let bob_id = create_session_via_http(&app, &bob_token, "bob only").await;
        let carol_id = create_session_via_http(&app, &carol_token, "carol only").await;

        for (token, expected_id) in [
            (&alice_token, &alice_id),
            (&bob_token, &bob_id),
            (&carol_token, &carol_id),
        ] {
            let response = app
                .clone()
                .oneshot(with_bearer("GET", "/v1/sessions", token))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::OK);
            let body = read_json(response).await;
            assert_eq!(body["data"]["total"], 1);
            assert_eq!(body["data"]["items"][0]["id"], expected_id.as_str());
        }

        // Same-tenant and cross-tenant accounts cannot read or delete each other's sessions.
        for (token, foreign_id) in [
            (&bob_token, &alice_id),
            (&carol_token, &alice_id),
            (&alice_token, &bob_id),
            (&carol_token, &bob_id),
            (&alice_token, &carol_id),
            (&bob_token, &carol_id),
        ] {
            let response = app
                .clone()
                .oneshot(with_bearer(
                    "GET",
                    &format!("/v1/sessions/{foreign_id}"),
                    token,
                ))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let response = app
                .clone()
                .oneshot(with_bearer(
                    "DELETE",
                    &format!("/v1/sessions/{foreign_id}"),
                    token,
                ))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        drop(app);
        drop(store);
        (alice_id, bob_id, carol_id)
    };

    // "Restart": reopen the same file with fresh AppState and the persisted tokens.
    let store = Arc::new(SqliteStore::open(&path).expect("restart reopen"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);
    for (token, expected_id, expected_title) in [
        (&alice_token, &alice_id, "alice only"),
        (&bob_token, &bob_id, "bob only"),
        (&carol_token, &carol_id, "carol only"),
    ] {
        let response = app
            .clone()
            .oneshot(with_bearer(
                "GET",
                &format!("/v1/sessions/{expected_id}"),
                token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(read_json(response).await["data"]["title"], expected_title);

        let response = app
            .clone()
            .oneshot(with_bearer("GET", "/v1/sessions", token))
            .await
            .expect("request must not fail");
        let body = read_json(response).await;
        assert_eq!(body["data"]["total"], 1);
        assert_eq!(body["data"]["items"][0]["id"], expected_id.as_str());
    }

    // Ownership survived the restart: cross-user/cross-tenant access is still denied.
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
    let foreign_tenant = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{alice_id}"),
            &carol_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(foreign_tenant.status(), StatusCode::NOT_FOUND);
    let owner_get = app
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{alice_id}"),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(owner_get.status(), StatusCode::OK);
}

#[tokio::test]
async fn sqlite_storage_errors_fail_closed_without_leaking_details() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);
    let token = bootstrap_owner_token(&app).await;
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "before failure" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    raw.execute_batch("DROP TABLE sessions;")
        .expect("drop sessions table");
    drop(raw);

    for request in [
        with_bearer("GET", "/v1/sessions", &token),
        with_token(
            post_json("/v1/sessions", &json!({ "title": "must fail" })),
            &token,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = read_json(response).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "internal_error");
        assert_eq!(body["message"], "internal server error");
        let raw_body = body.to_string().to_lowercase();
        for needle in ["sqlite", "no such table", "sessions", "rusqlite"] {
            assert!(!raw_body.contains(needle), "leaked {needle:?}: {raw_body}");
        }
    }

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    raw.execute_batch("DROP TABLE users;")
        .expect("drop users table");
    drop(raw);

    // 口令查询失败不能区分“用户不存在/口令错误”和内部错误，统一 401。
    let response = app
        .clone()
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com", "password": "x" }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = read_json(response).await;
    assert_eq!(body["code"], "unauthorized");
    assert!(!body.to_string().to_lowercase().contains("users"));

    // 本地 owner 引导失败时返回统一 500，不泄漏 SQLite 错误。
    let response = app
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = read_json(response).await;
    assert_eq!(body["code"], "internal_error");
    assert_eq!(body["message"], "internal server error");
}
