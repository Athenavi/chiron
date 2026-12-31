//! SQLite 持久化集成测试：`SqliteStore` + `AppState::with_sqlite_store` 的跨重启闭环、
//! 口令哈希、令牌摘要 / TTL、并发 owner 引导与存储错误的 fail-closed 行为。

use std::net::SocketAddr;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use argon2::Params;
use argon2::password_hash::PasswordHash;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::auth::{AuthStore, NewUser};
use chiron_gateway::config::{
    ARGON2_ITERATIONS, ARGON2_MEMORY_KIB, ARGON2_OUTPUT_LEN, ARGON2_PARALLELISM, AUTH_TOKEN_TTL,
    Config, DEFAULT_SESSION_TITLE, ERROR_CODE_TOO_MANY_REQUESTS, ERROR_CODE_UNAUTHORIZED,
    ERROR_MESSAGE_INVALID_CREDENTIALS, LOCAL_OWNER_EMAIL, MESSAGE_ID_PREFIX, MESSAGE_ROLE_USER,
    ROLE_MEMBER, ROLE_OWNER, SESSION_TITLE_MAX_CHARS, USER_ID_PREFIX,
};
use chiron_gateway::router::router;
use chiron_gateway::session::{MessageList, MessageOutcome, NewSession, SessionStore};
use chiron_gateway::{AppState, SqliteAuthStore, SqliteSessionStore};
use chiron_store::{NewUser as StoreNewUser, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// 本机回环来源地址，用于触发本地 owner 免口令引导。
const LOOPBACK_PEER: &str = "127.0.0.1:50000";
/// 非本机来源地址，用于口令登录与限流测试。
const REMOTE_PEER: &str = "203.0.113.7:41000";
/// 旧 bcrypt 兼容测试统一使用的口令。
const LEGACY_PASSWORD: &str = "legacy-bcrypt-pass";
/// Go 1.26 `bcrypt.GenerateFromPassword([]byte("legacy-bcrypt-pass"), 4)` 的输出。
///
/// 旧 Go 网关默认成本 12 生成的也是 `$2a$` 前缀；测试用成本 4 避免未优化构建中
/// Blowfish 计算过慢。
const GO_BCRYPT_2A_COST_4_HASH: &str =
    "$2a$04$DFFg92B.As/usiIxMrN9.evLhrJdsU9q2JuNLmjBVn/gZ/wI.KYiS";
/// 同一口令的 `$2b$` cost 4 摘要。
const BCRYPT_2B_COST_4_HASH: &str = "$2b$04$d/sC8FmmEb4LOet8UaR0sOgcrfUz3UEJoL9kuENRYmviDKo2Ms4AS";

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

/// 发起一次口令登录，返回状态码与 JSON 响应体。
async fn password_login(app: &Router, identifier: &str, password: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": identifier, "password": password }),
        ))
        .await
        .expect("request must not fail");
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
async fn sqlite_unknown_passwordless_and_wrong_passwords_share_the_same_401() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(NewUser::with_password("alice@example.com", "s3cret"))
        .expect("create password user");
    let owner = state.auth_store().ensure_local_owner();
    let app = app_from(state, LOOPBACK_PEER);

    let mut bodies = Vec::new();
    for (identifier, password) in [
        ("alice@example.com", "wrong"),
        ("missing@example.com", "wrong"),
        (owner.email.as_str(), "anything"),
    ] {
        let response = app
            .clone()
            .oneshot(post_json(
                "/v1/auth/session",
                &json!({ "email": identifier, "password": password }),
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = read_json(response).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "unauthorized");
        assert_eq!(body["message"], "invalid email or password");
        assert_eq!(body["error"], "invalid email or password");
        assert!(body.get("data").is_none());
        bodies.push(body);
    }
    assert!(
        bodies.windows(2).all(|pair| pair[0] == pair[1]),
        "SQLite-backed login failures must be indistinguishable: {bodies:?}"
    );
    let raw = serde_json::to_string(&bodies[0]).expect("body must serialize");
    assert!(!raw.contains("$argon2id$"));
    assert!(!raw.contains("argon2"));

    let response = app
        .oneshot(post_json(
            "/v1/auth/session",
            &json!({ "email": "alice@example.com", "password": "s3cret" }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["user"]["email"], "alice@example.com");
    assert!(
        body["data"]["token"]
            .as_str()
            .is_some_and(|token| token.starts_with("chiron_"))
    );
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
    let carol_record = store
        .create_user(
            StoreNewUser::new("carol@example.com", "")
                .with_name("Carol")
                .with_tenant_id(7),
        )
        .expect("create tenant-7 user");
    assert_eq!(carol_record.tenant_id, 7);
    let carol = auth
        .find_by_identifier("carol@example.com")
        .expect("find tenant-7 user");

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

    // 消息：追加、顺序 / seq / 时间戳 / 内容回读与作用域隔离。
    let MessageOutcome::Ok(first_message) =
        sessions.try_append_user_message(&created, &first.id, "  first <b>message</b>  ")
    else {
        panic!("owner must be able to append a message");
    };
    assert!(first_message.id.starts_with(MESSAGE_ID_PREFIX));
    assert_eq!(first_message.session_id, first.id);
    assert_eq!(first_message.seq, 1);
    assert_eq!(first_message.role, MESSAGE_ROLE_USER);
    assert_eq!(first_message.content, "  first <b>message</b>  ");
    assert!(first_message.created_at.ends_with('Z'));
    assert_eq!(first_message.created_at.len(), 20);

    let MessageOutcome::Ok(second_message) =
        sessions.try_append_user_message(&created, &first.id, "第二条 🙂")
    else {
        panic!("owner must be able to append a second message");
    };
    assert_eq!(second_message.seq, 2);
    assert_eq!(second_message.role, MESSAGE_ROLE_USER);
    assert_eq!(second_message.session_id, first.id);
    assert_eq!(second_message.content, "第二条 🙂");
    assert_ne!(second_message.id, first_message.id);

    let listed = sessions.try_list_messages(&created, &first.id);
    assert_eq!(
        listed,
        MessageOutcome::Ok(MessageList {
            items: vec![first_message.clone(), second_message.clone()],
            total: 2,
        })
    );
    // 追加消息刷新会话 updated_at。
    assert_eq!(
        sessions
            .get(&created, &first.id)
            .expect("owner get")
            .updated_at,
        second_message.created_at
    );

    // 同租户其他账号与跨租户账号既不能读也不能写。
    for intruder in [&other, &carol] {
        assert_eq!(
            sessions.try_list_messages(intruder, &first.id),
            MessageOutcome::NotFound
        );
        assert_eq!(
            sessions.try_append_user_message(intruder, &first.id, "hijack"),
            MessageOutcome::NotFound
        );
    }
    // 未知会话与无效归属同样不可见，且不改变属主消息。
    assert_eq!(
        sessions.try_list_messages(&created, "sess_missing"),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_append_user_message(&created, "sess_missing", "x"),
        MessageOutcome::NotFound
    );
    let mut invalid = created.clone();
    invalid.id = "   ".to_owned();
    assert_eq!(
        sessions.try_list_messages(&invalid, &first.id),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_append_user_message(&invalid, &first.id, "hijack"),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_list_messages(&created, &first.id),
        MessageOutcome::Ok(MessageList {
            items: vec![first_message, second_message],
            total: 2,
        })
    );

    assert!(!sessions.delete(&other, &first.id));
    assert!(sessions.delete(&created, &first.id));
    assert!(!sessions.delete(&created, &first.id));
    assert!(sessions.get(&created, &first.id).is_none());
    assert_eq!(sessions.list(&created, 10, 0).total, 2);

    // 删除会话级联删除其消息：接口按不存在处理，原始表里也不留行。
    assert_eq!(
        sessions.try_list_messages(&created, &first.id),
        MessageOutcome::NotFound
    );
    assert_eq!(
        sessions.try_append_user_message(&created, &first.id, "after delete"),
        MessageOutcome::NotFound
    );
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let remaining: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [first.id.as_str()],
            |row| row.get(0),
        )
        .expect("count messages");
    assert_eq!(remaining, 0);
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
async fn sqlite_messages_persist_and_stay_isolated_across_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");

    let (alice_token, bob_token, carol_token, alice_id, bob_id, first_content, second_content) = {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let auth = SqliteAuthStore::new(Arc::clone(&store));
        let alice = auth
            .create_user(NewUser::with_password("alice@example.com", "alice-pass"))
            .expect("create alice");
        let bob = auth
            .create_user(NewUser::with_password("bob@example.com", "bob-pass"))
            .expect("create bob");
        let carol = store
            .create_user(
                StoreNewUser::new("carol@example.com", "")
                    .with_name("Carol")
                    .with_tenant_id(7),
            )
            .expect("create carol");
        assert_eq!(carol.tenant_id, 7);
        let carol = auth
            .find_by_identifier("carol@example.com")
            .expect("find carol");
        assert_ne!(alice.tenant_id, carol.tenant_id);
        let alice_token = auth.try_issue_token(&alice).expect("alice token");
        let bob_token = auth.try_issue_token(&bob).expect("bob token");
        let carol_token = auth.try_issue_token(&carol).expect("carol token");

        let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        let app = app_from(state, LOOPBACK_PEER);
        let alice_id = create_session_via_http(&app, &alice_token, "alice transcript").await;
        let bob_id = create_session_via_http(&app, &bob_token, "bob transcript").await;

        let first_content = "hello from alice <b>1</b>";
        let second_content = "second message 你好";
        for (expected_seq, content) in [(1, first_content), (2, second_content)] {
            let response = app
                .clone()
                .oneshot(with_token(
                    post_json(
                        &format!("/v1/sessions/{alice_id}/messages"),
                        &json!({ "content": content }),
                    ),
                    &alice_token,
                ))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::CREATED);
            let body = read_json(response).await;
            assert_eq!(body["success"], true);
            assert_eq!(body["data"]["seq"], expected_seq);
            assert_eq!(body["data"]["role"], MESSAGE_ROLE_USER);
            assert_eq!(body["data"]["session_id"], alice_id.as_str());
            assert_eq!(body["data"]["content"], content);
            assert!(
                body["data"]["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(MESSAGE_ID_PREFIX)),
                "unexpected message id: {body}"
            );
            assert!(
                body["data"]["created_at"]
                    .as_str()
                    .is_some_and(|timestamp| timestamp.ends_with('Z')),
                "created_at must be RFC 3339 UTC: {body}"
            );
        }

        // bob 自己的消息必须在 alice 的写入与重启之后仍属于 bob。
        let response = app
            .clone()
            .oneshot(with_token(
                post_json(
                    &format!("/v1/sessions/{bob_id}/messages"),
                    &json!({ "content": "bob private" }),
                ),
                &bob_token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::CREATED);

        // 越权读取 / 写入与“会话不存在”不可区分，且不会写入 alice 的会话。
        for foreign_token in [&bob_token, &carol_token] {
            let response = app
                .clone()
                .oneshot(with_bearer(
                    "GET",
                    &format!("/v1/sessions/{alice_id}/messages"),
                    foreign_token,
                ))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(read_json(response).await["code"], "not_found");

            let response = app
                .clone()
                .oneshot(with_token(
                    post_json(
                        &format!("/v1/sessions/{alice_id}/messages"),
                        &json!({ "content": "hijack" }),
                    ),
                    foreign_token,
                ))
                .await
                .expect("request must not fail");
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_eq!(read_json(response).await["code"], "not_found");
        }

        let response = app
            .clone()
            .oneshot(with_bearer(
                "GET",
                &format!("/v1/sessions/{alice_id}/messages"),
                &alice_token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        assert_eq!(body["data"]["total"], 2);
        assert_eq!(body["data"]["items"][0]["seq"], 1);
        assert_eq!(body["data"]["items"][0]["content"], first_content);
        assert_eq!(body["data"]["items"][1]["seq"], 2);
        assert_eq!(body["data"]["items"][1]["content"], second_content);

        (
            alice_token,
            bob_token,
            carol_token,
            alice_id,
            bob_id,
            first_content.to_owned(),
            second_content.to_owned(),
        )
    };

    // “重启”：用全新的连接与 AppState 打开同一个数据库文件。
    let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, LOOPBACK_PEER);
    let alice_messages = format!("/v1/sessions/{alice_id}/messages");

    let response = app
        .clone()
        .oneshot(with_bearer("GET", &alice_messages, &alice_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 2);
    let items = body["data"]["items"].as_array().expect("items");
    assert_eq!(items[0]["seq"], 1);
    assert_eq!(items[0]["content"], first_content);
    assert_eq!(items[1]["seq"], 2);
    assert_eq!(items[1]["content"], second_content);

    for foreign_token in [&bob_token, &carol_token] {
        let response = app
            .clone()
            .oneshot(with_bearer("GET", &alice_messages, foreign_token))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = app
            .clone()
            .oneshot(with_token(
                post_json(
                    &alice_messages,
                    &json!({ "content": "hijack after restart" }),
                ),
                foreign_token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    // bob 的消息未受 alice 重启与越权尝试影响。
    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{bob_id}/messages"),
            &bob_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["content"], "bob private");

    // 重启后追加：seq 在原有基础上继续递增。
    let response = app
        .clone()
        .oneshot(with_token(
            post_json(&alice_messages, &json!({ "content": "after restart" })),
            &alice_token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = read_json(response).await;
    assert_eq!(body["data"]["seq"], 3);
    assert_eq!(body["data"]["content"], "after restart");

    // 删除会话：SQLite 外键级联删除消息，其他会话的消息保留。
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
        .oneshot(with_bearer("GET", &alice_messages, &alice_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    let alice_rows: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [alice_id.as_str()],
            |row| row.get(0),
        )
        .expect("count alice messages");
    assert_eq!(
        alice_rows, 0,
        "deleting a session must cascade its messages"
    );
    let bob_rows: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
            [bob_id.as_str()],
            |row| row.get(0),
        )
        .expect("count bob messages");
    assert_eq!(bob_rows, 1);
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
    let session_id = read_json(response).await["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned();
    let messages_uri = format!("/v1/sessions/{session_id}/messages");
    let response = app
        .clone()
        .oneshot(with_token(
            post_json(&messages_uri, &json!({ "content": "before failure" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{session_id}"),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let session_before = read_json(response).await["data"].clone();

    // 消息表故障：消息路由统一 500 且不泄漏细节；会话仍可读取，失败的追加不改变 updated_at。
    // v18 的 attachments 同时外键引用 sessions / messages，故障注入前先移除附件表，才能继续
    // 模拟“消息表被删、会话表仍在”的状态。
    let raw = rusqlite::Connection::open(&path).expect("open raw connection");
    raw.execute_batch("DROP TABLE IF EXISTS attachments; DROP TABLE messages;")
        .expect("drop messages table");
    drop(raw);

    for request in [
        with_bearer("GET", &messages_uri, &token),
        with_token(
            post_json(&messages_uri, &json!({ "content": "must fail" })),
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
        for needle in ["sqlite", "no such table", "messages", "rusqlite"] {
            assert!(!raw_body.contains(needle), "leaked {needle:?}: {raw_body}");
        }
    }
    let response = app
        .clone()
        .oneshot(with_bearer(
            "GET",
            &format!("/v1/sessions/{session_id}"),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        read_json(response).await["data"]["updated_at"],
        session_before["updated_at"]
    );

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
        with_bearer("GET", &messages_uri, &token),
        with_token(
            post_json(&messages_uri, &json!({ "content": "must fail" })),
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
        for needle in [
            "sqlite",
            "no such table",
            "sessions",
            "messages",
            "rusqlite",
        ] {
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

#[tokio::test]
async fn sqlite_legacy_bcrypt_login_upgrades_to_argon2id_and_issues_tokens() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let legacy = store
        .create_user(
            StoreNewUser::new("legacy@example.com", "")
                .with_name("Legacy User")
                .with_password_hash(GO_BCRYPT_2A_COST_4_HASH),
        )
        .expect("create legacy user");
    let untouched = store
        .create_user(
            StoreNewUser::new("untouched@example.com", "")
                .with_password_hash(BCRYPT_2B_COST_4_HASH),
        )
        .expect("create second legacy user");
    let untouched_hash = untouched.password_hash.clone().expect("untouched hash");
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, REMOTE_PEER);

    // 错误口令失败且不升级摘要。
    let (status, body) = password_login(&app, "legacy@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    assert_eq!(body["error"], ERROR_MESSAGE_INVALID_CREDENTIALS);
    assert_eq!(body["message"], ERROR_MESSAGE_INVALID_CREDENTIALS);
    assert!(body.get("data").is_none());
    assert_eq!(
        store
            .get_user(&legacy.id)
            .expect("get legacy user")
            .expect("legacy user exists")
            .password_hash
            .as_deref(),
        Some(GO_BCRYPT_2A_COST_4_HASH)
    );

    // 正确口令：登录成功并签发正常会话令牌，同时只把该用户的摘要升级为配置参数的 Argon2id。
    let (status, body) = password_login(&app, "legacy@example.com", LEGACY_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let token = body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned();
    assert!(token.starts_with("chiron_"));
    assert_eq!(body["data"]["user"]["id"], legacy.id.as_str());
    assert_eq!(body["data"]["user"]["email"], "legacy@example.com");
    assert_eq!(body["data"]["user"]["password_set"], true);

    let upgraded_user = store
        .get_user(&legacy.id)
        .expect("get upgraded user")
        .expect("upgraded user exists");
    let upgraded_hash = upgraded_user
        .password_hash
        .clone()
        .expect("upgraded hash must exist");
    assert_ne!(upgraded_hash, GO_BCRYPT_2A_COST_4_HASH);
    assert!(
        upgraded_hash.starts_with("$argon2id$v=19$"),
        "{upgraded_hash}"
    );
    assert!(!upgraded_hash.contains(LEGACY_PASSWORD));
    let parsed = PasswordHash::new(&upgraded_hash).expect("upgraded hash must be valid PHC");
    assert_eq!(parsed.algorithm.as_str(), "argon2id");
    assert_eq!(
        parsed.version.map(|version| version.to_string()),
        Some("19".to_owned())
    );
    let params = Params::try_from(&parsed).expect("upgraded params must parse");
    assert_eq!(params.m_cost(), ARGON2_MEMORY_KIB);
    assert_eq!(params.t_cost(), ARGON2_ITERATIONS);
    assert_eq!(params.p_cost(), ARGON2_PARALLELISM);
    assert_eq!(
        parsed.hash.as_ref().map(|hash| hash.len()),
        Some(ARGON2_OUTPUT_LEN)
    );
    assert_eq!(
        store
            .get_user(&untouched.id)
            .expect("get untouched user")
            .expect("untouched user exists")
            .password_hash
            .as_deref(),
        Some(untouched_hash.as_str()),
        "upgrade must only update the logging-in user's id"
    );

    // 旧 bcrypt 登录成功签发的令牌是普通会话令牌，可直接读取会话与创建会话。
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let session = read_json(response).await;
    assert_eq!(session["data"]["user"]["id"], legacy.id.as_str());
    let response = app
        .clone()
        .oneshot(with_token(
            post_json("/v1/sessions", &json!({ "title": "after bcrypt upgrade" })),
            &token,
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::CREATED);
    let _ = read_json(response).await;

    // 关闭并重开数据库：升级后的摘要已落盘，第二次登录使用 Argon2id 摘要且不再改写它。
    drop(app);
    drop(store);
    let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    assert_eq!(
        store
            .get_user(&legacy.id)
            .expect("get reopened user")
            .expect("reopened user exists")
            .password_hash
            .as_deref(),
        Some(upgraded_hash.as_str())
    );
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, REMOTE_PEER);

    let (status, _) = password_login(&app, "legacy@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = password_login(&app, "legacy@example.com", LEGACY_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let second_token = body["data"]["token"]
        .as_str()
        .expect("second token must be a string")
        .to_owned();
    assert!(second_token.starts_with("chiron_"));
    assert_eq!(
        store
            .get_user(&legacy.id)
            .expect("get user after second login")
            .expect("user exists after second login")
            .password_hash
            .as_deref(),
        Some(upgraded_hash.as_str()),
        "second login must reuse the upgraded Argon2id hash"
    );
    let response = app
        .clone()
        .oneshot(with_bearer("GET", "/v1/auth/session", &second_token))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let _ = read_json(response).await;
}

#[tokio::test]
async fn sqlite_legacy_bcrypt_failures_are_rate_limited_and_success_clears_the_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let limited = store
        .create_user(
            StoreNewUser::new("limited@example.com", "").with_password_hash(BCRYPT_2B_COST_4_HASH),
        )
        .expect("create limited user");
    let clearing = store
        .create_user(
            StoreNewUser::new("clearing@example.com", "").with_password_hash(BCRYPT_2B_COST_4_HASH),
        )
        .expect("create clearing user");
    let config = Config {
        login_rate_limit_max_attempts: 2,
        login_rate_limit_window: Duration::from_secs(60),
        ..Config::default()
    };
    let state = AppState::with_sqlite_store(config, Arc::clone(&store));
    let app = app_from(state, REMOTE_PEER);

    // 两次 bcrypt 失败各占用一个名额；第三次直接 429，不再校验或升级摘要。
    let (status, _) = password_login(&app, "limited@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = password_login(&app, "limited@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = password_login(&app, "limited@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["code"], ERROR_CODE_TOO_MANY_REQUESTS);
    assert_eq!(
        store
            .get_user(&limited.id)
            .expect("get limited user")
            .expect("limited user exists")
            .password_hash
            .as_deref(),
        Some(BCRYPT_2B_COST_4_HASH)
    );
    let (status, _) = password_login(&app, "limited@example.com", LEGACY_PASSWORD).await;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "even the correct password must be rejected before verification while limited"
    );
    assert_eq!(
        store
            .get_user(&limited.id)
            .expect("get limited user")
            .expect("limited user exists")
            .password_hash
            .as_deref(),
        Some(BCRYPT_2B_COST_4_HASH),
        "a rate-limited attempt must not upgrade the hash"
    );

    // 另一个键：bcrypt 失败占一个名额后，正确口令仍可校验；成功会清除限流并完成升级。
    let (status, _) = password_login(&app, "clearing@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = password_login(&app, "clearing@example.com", LEGACY_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["data"]["token"]
            .as_str()
            .is_some_and(|token| token.starts_with("chiron_"))
    );
    let upgraded = store
        .get_user(&clearing.id)
        .expect("get clearing user")
        .expect("clearing user exists")
        .password_hash
        .expect("upgraded hash");
    assert!(upgraded.starts_with("$argon2id$v=19$"), "{upgraded}");

    // 成功已清除计数：之后两次错误口令各占一个名额（401），第三次才 429。
    let (status, _) = password_login(&app, "clearing@example.com", "wrong-password").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a successful bcrypt login must clear the failure budget"
    );
    let (status, _) = password_login(&app, "clearing@example.com", "wrong-password").await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the failure budget must start over after a successful login"
    );
    let (status, _) = password_login(&app, "clearing@example.com", "wrong-password").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        store
            .get_user(&clearing.id)
            .expect("get clearing user")
            .expect("clearing user exists")
            .password_hash
            .as_deref(),
        Some(upgraded.as_str()),
        "failed Argon2id logins must not rewrite the upgraded hash"
    );
}

#[tokio::test]
async fn sqlite_corrupt_bcrypt_hashes_get_the_same_401_as_unknown_and_passwordless_accounts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let corrupt_hash = format!("$2a$12${}", "!".repeat(53));
    assert_eq!(corrupt_hash.len(), 60);
    let corrupt = store
        .create_user(
            StoreNewUser::new("corrupt@example.com", "").with_password_hash(corrupt_hash.clone()),
        )
        .expect("create corrupt-hash user");
    store
        .create_user(StoreNewUser::new("passwordless@example.com", ""))
        .expect("create passwordless user");
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state, REMOTE_PEER);

    let mut bodies = Vec::new();
    for (identifier, password) in [
        ("corrupt@example.com", "anything"),
        ("passwordless@example.com", "anything"),
        ("missing@example.com", "anything"),
    ] {
        let (status, body) = password_login(&app, identifier, password).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{identifier}");
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
        assert_eq!(body["error"], ERROR_MESSAGE_INVALID_CREDENTIALS);
        assert_eq!(body["message"], ERROR_MESSAGE_INVALID_CREDENTIALS);
        assert!(body.get("data").is_none());
        bodies.push(body);
    }
    assert!(
        bodies.windows(2).all(|pair| pair[0] == pair[1]),
        "corrupt bcrypt, passwordless and unknown accounts must share one response body: {bodies:?}"
    );
    let raw = serde_json::to_string(&bodies).expect("bodies must serialize");
    assert!(!raw.contains("argon2"));
    assert!(!raw.contains("bcrypt"));
    assert!(!raw.contains(&corrupt_hash));
    assert_eq!(
        store
            .get_user(&corrupt.id)
            .expect("get corrupt-hash user")
            .expect("corrupt-hash user exists")
            .password_hash
            .as_deref(),
        Some(corrupt_hash.as_str()),
        "a failed corrupt bcrypt verification must not rewrite the stored hash"
    );
}

#[test]
fn sqlite_concurrent_bcrypt_logins_all_succeed_and_converge_to_argon2id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let legacy = store
        .create_user(
            StoreNewUser::new("race@example.com", "").with_password_hash(BCRYPT_2B_COST_4_HASH),
        )
        .expect("create legacy user");
    let auth = Arc::new(SqliteAuthStore::new(Arc::clone(&store)));
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let auth = Arc::clone(&auth);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                auth.verify_password("race@example.com", LEGACY_PASSWORD)
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("login thread must not panic"))
        .collect();
    for result in &results {
        let user = result
            .as_ref()
            .expect("every concurrent legacy login must succeed");
        assert_eq!(user.id, legacy.id);
        assert!(user.password_set);
    }

    let final_hash = store
        .get_user(&legacy.id)
        .expect("get final user")
        .expect("final user exists")
        .password_hash
        .expect("final hash");
    assert!(final_hash.starts_with("$argon2id$v=19$"), "{final_hash}");
    assert!(
        auth.verify_password("race@example.com", LEGACY_PASSWORD)
            .is_some(),
        "the upgraded hash must still verify the original password"
    );
    assert!(auth.verify_password("race@example.com", "wrong").is_none());
}
