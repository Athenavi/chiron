//! Two-factor authentication (TOTP) HTTP end-to-end tests over the real router + SQLite store.
//!
//! Covers: RFC 6238 vectors, setup -> enable -> login (missing/wrong/expired/replayed code)
//! -> one-time recovery code -> regenerate -> disable, anti-replay (including concurrent
//! logins), login rate limiting, session-only management endpoints, API key rejection,
//! cross-user/tenant isolation, roles, DB/audit contain no plaintext secret or recovery code,
//! fail-closed missing encryption key (with disable/recovery still usable), local-owner
//! passwordless bootstrap bypass closure, and legacy password-only login regression.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_TOO_MANY_REQUESTS,
    ERROR_CODE_UNAUTHORIZED, LOCAL_OWNER_EMAIL,
};
use chiron_gateway::router::router;
use chiron_gateway::two_factor::{
    AUTH_LOGIN_ALIAS_PATH, ERROR_CODE_TWO_FACTOR_ALREADY_ENABLED, ERROR_CODE_TWO_FACTOR_INVALID,
    ERROR_CODE_TWO_FACTOR_KEY_UNAVAILABLE, ERROR_CODE_TWO_FACTOR_LOCAL_BOOTSTRAP,
    ERROR_CODE_TWO_FACTOR_REPLAYED, ERROR_CODE_TWO_FACTOR_REQUIRED,
    ERROR_CODE_TWO_FACTOR_SETUP_REQUIRED, ERROR_CODE_TWO_FACTOR_UNAVAILABLE, TOTP_STEP_SECONDS,
    TWO_FACTOR_DISABLE_PATH, TWO_FACTOR_ENABLE_PATH, TWO_FACTOR_KEY_ENV, TWO_FACTOR_PATH,
    TWO_FACTOR_RECOVERY_CODES_PATH, TWO_FACTOR_SETUP_PATH, totp_code, verify_totp,
};
use chiron_store::{SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50100";
const PASSWORD: &str = "Two-Factor-E2E-Pass1!";
const KEY: [u8; 32] = [0x5a; 32];
const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@example.com";
const CAROL: &str = "carol@example.com";
const OWNER: &str = "owner@example.com";
const READER: &str = "reader@example.com";

struct TestEnv {
    state: AppState,
    app: Router,
    store: Arc<SqliteStore>,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

fn seed_with(users: &[(&str, &str, i64)], config: Config) -> TestEnv {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("gateway.sqlite3");
    let store = Arc::new(SqliteStore::open(&path).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(config, Arc::clone(&store)).with_two_factor_key(KEY);
    for (email, role, tenant) in users {
        let created = state
            .auth_store()
            .create_user(NewUser {
                email: (*email).to_owned(),
                username: String::new(),
                name: String::new(),
                role: (*role).to_owned(),
                password: Some(PASSWORD.to_owned()),
            })
            .expect("create gateway user");
        if *tenant != 1 {
            store
                .update_user(&created.id, UserUpdate::new().with_tenant_id(*tenant))
                .expect("move user into another tenant");
        }
    }
    let app = app_from(state.clone());
    TestEnv {
        state,
        app,
        store,
        path,
        _dir: dir,
    }
}

fn seed(users: &[(&str, &str, i64)]) -> TestEnv {
    seed_with(users, Config::default())
}

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER
        .parse()
        .expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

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

async fn call_full(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response: Response<Body> = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("body must be valid json")
    };
    (status, headers, body)
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let (status, _, body) = call_full(app, request).await;
    (status, body)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
}

/// 生成相对当前时间步 `offset` 的 TOTP（用于“当前/上一/已过期”验证码）。
fn code_at_offset(secret: &str, offset: i64) -> String {
    let step = (now_secs() / TOTP_STEP_SECONDS) as i64;
    let target = i64::try_from(step + offset).expect("step fits");
    totp_code(secret, (target.max(0) as u64) * TOTP_STEP_SECONDS).expect("valid secret")
}

async fn login_password(
    app: &Router,
    path: &str,
    email: &str,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({ "email": email, "password": PASSWORD });
    if let (Some(target), Some(source)) = (body.as_object_mut(), extra.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    call(app, json_request("POST", path, &body)).await
}

async fn login_ok(app: &Router, email: &str) -> String {
    let (status, body) = login_password(app, "/v1/auth/session", email, json!({})).await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn login_ok_with_code(
    app: &Router,
    path: &str,
    email: &str,
    code: &str,
) -> (StatusCode, Value) {
    login_password(app, path, email, json!({ "code": code })).await
}

fn token_of(body: &Value) -> Option<String> {
    body["data"]["token"].as_str().map(ToOwned::to_owned)
}

async fn status_of(app: &Router, token: &str) -> Value {
    let (status, body) = call(app, with_token(request("GET", TWO_FACTOR_PATH), token)).await;
    assert_eq!(status, StatusCode::OK, "status: {body}");
    body["data"].clone()
}

async fn setup(app: &Router, token: &str) -> (String, String) {
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", TWO_FACTOR_SETUP_PATH, &json!({})),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "setup: {body}");
    let secret = body["data"]["secret"]
        .as_str()
        .expect("setup must return a secret")
        .to_owned();
    let uri = body["data"]["otpauthUri"]
        .as_str()
        .expect("setup must return an otpauth uri")
        .to_owned();
    assert!(uri.starts_with("otpauth://totp/Chiron%3A"), "{uri}");
    assert!(uri.contains(&format!("secret={secret}")));
    assert!(body["data"]["otpauthUri"].as_str().is_some());
    let status_view = status_of(app, token).await;
    assert_eq!(status_view["pending"], true);
    assert_eq!(status_view["enabled"], false);
    (secret, uri)
}

/// setup 后用“上一个时间步”的验证码启用，使激活消耗的时间步早于当前时间步，
/// 这样随后用当前验证码登录不会因“启用即消耗”而重放。
async fn setup_and_enable(app: &Router, token: &str) -> (String, Vec<String>) {
    let (secret, _) = setup(app, token).await;
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_ENABLE_PATH,
                &json!({ "code": code_at_offset(&secret, -1) }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "enable: {body}");
    assert_eq!(body["data"]["enabled"], true);
    let codes: Vec<String> = body["data"]["recoveryCodes"]
        .as_array()
        .expect("recovery codes array")
        .iter()
        .map(|code| code.as_str().expect("code string").to_owned())
        .collect();
    assert_eq!(codes.len(), 10);
    assert_eq!(body["data"]["recoveryCodesLeft"], 10);
    let status_view = status_of(app, token).await;
    assert_eq!(status_view["enabled"], true);
    assert_eq!(status_view["pending"], false);
    assert_eq!(status_view["recoveryCodesLeft"], 10);
    (secret, codes)
}

async fn login_code(app: &Router, email: &str, code: &str) -> (StatusCode, Value) {
    login_password(app, "/v1/auth/session", email, json!({ "code": code })).await
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(
        body.get("data").is_none(),
        "error must not carry data: {body}"
    );
    assert!(
        body.get("token").is_none(),
        "error must not carry a token: {body}"
    );
}

fn normalized_recovery(code: &str) -> String {
    code.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn assert_database_has_no_plaintext(path: &PathBuf, secret: &str, codes: &[String]) {
    {
        let conn = Connection::open(path).expect("open sqlite for inspection");
        // 2FA 状态只保存密文 BLOB；提取出的字节中不得出现 base32 密钥明文。
        let mut stmt = conn
            .prepare("SELECT secret_enc, pending_secret_enc FROM user_two_factor")
            .expect("prepare 2fa select");
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, Option<Vec<u8>>>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                ))
            })
            .expect("query 2fa rows");
        let mut blob_count = 0usize;
        for row in rows {
            let (secret_enc, pending_enc) = row.expect("2fa row");
            for blob in [secret_enc, pending_enc].into_iter().flatten() {
                blob_count += 1;
                assert!(
                    !blob
                        .windows(secret.len())
                        .any(|window| window == secret.as_bytes()),
                    "plaintext TOTP secret found in stored ciphertext bytes"
                );
                assert!(
                    !blob
                        .windows(codes[0].len())
                        .any(|window| window == codes[0].as_bytes())
                );
            }
        }
        assert!(blob_count >= 1, "expected at least one ciphertext blob");
        // 恢复码只保存加盐哈希：与明文不同且不含明文；已用/新码都在同一节奏下检查。
        let mut stmt = conn
            .prepare("SELECT code_hash FROM user_two_factor_recovery_codes")
            .expect("prepare recovery select");
        let hashes = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query recovery hashes")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect hashes");
        assert!(!hashes.is_empty(), "expected recovery hashes in DB");
        for hash in &hashes {
            assert!(hash.starts_with("sha256$"), "{hash}");
            assert!(hash.len() >= 64);
            for code in codes {
                assert_ne!(hash, code);
                assert!(!hash.contains(&normalized_recovery(code)));
            }
        }
        // 审计只含动作/user id，不含任何密钥/恢复码/密文。
        let mut stmt = conn
            .prepare(
                "SELECT actor_user_id, action, target_type, target_id, details FROM audit_events",
            )
            .expect("prepare audit select");
        let events = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .expect("query audit")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect audit");
        assert!(events.len() >= 3, "expected audit events");
        for (actor, action, target_type, target_id, details) in &events {
            assert!(!actor.is_empty());
            assert!(action.starts_with("user.two_factor."), "{action}");
            assert_eq!(target_type, "user");
            assert_eq!(target_id, actor);
            assert_eq!(details, "{}");
            assert!(!details.contains(secret));
            for code in codes {
                assert!(!details.contains(code));
            }
        }
        // 表结构里没有明文 secret/code 列。
        let columns = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(user_two_factor)")
                .expect("prepare table info");
            stmt.query_map([], |row| row.get::<_, String>(1))
                .expect("columns")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("collect columns")
        };
        for forbidden in ["secret", "secret_plain", "totp_secret", "pending_secret"] {
            assert!(!columns.iter().any(|name| name == forbidden), "{columns:?}");
        }
        for expected in ["secret_enc", "pending_secret_enc"] {
            assert!(columns.iter().any(|name| name == expected), "{columns:?}");
        }
        // 数据库文件本身（WAL checkpoint 后）也不含这些明文串。
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    let bytes = fs::read(path).expect("read database file");
    assert!(
        !bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes()),
        "plaintext TOTP secret found in database file"
    );
    for code in codes {
        assert!(
            !bytes
                .windows(code.len())
                .any(|window| window == code.as_bytes()),
            "plaintext recovery code found in database file"
        );
    }
}

#[test]
fn rfc_6238_sha1_vectors_are_enforced_by_the_shipped_totp_implementation() {
    // RFC 6238 App. B 的 SHA-1 测试密钥（ASCII "12345678901234567890" 的 base32）。
    let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    let vectors = [
        (59_u64, "287082"),
        (1_111_111_109, "081804"),
        (1_111_111_111, "050471"),
        (1_234_567_890, "005924"),
        (2_000_000_000, "279037"),
        (20_000_000_000, "353130"),
    ];
    for (seconds, expected) in vectors {
        assert_eq!(totp_code(secret, seconds).as_deref(), Some(expected));
        assert_eq!(
            verify_totp(secret, expected, seconds),
            Some((seconds / TOTP_STEP_SECONDS) as i64)
        );
    }
}

#[tokio::test]
async fn totp_lifecycle_setup_enable_login_replay_recovery_regenerate_disable() {
    let env = seed(&[(ALICE, "member", 1), (BOB, "member", 1)]);
    let app = &env.app;

    // 未启用 2FA 的用户保持原口令登录行为；额外字段被忽略（向后兼容），该用户也不会被要求验证码。
    let (status, body) =
        login_password(app, AUTH_LOGIN_ALIAS_PATH, ALICE, json!({"code": "000000"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let alice_session = token_of(&body).expect("token");
    let (status, body) = login_password(app, "/v1/auth/session", ALICE, json!({})).await;
    assert_eq!(status, StatusCode::OK, "legacy login regression: {body}");
    let alice_session_2 = token_of(&body).expect("token");
    assert_ne!(alice_session, alice_session_2);
    let (status, body) = login_password(
        app,
        "/v1/auth/session",
        ALICE,
        json!({"password": "wrong-password"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, "unauthorized");
    assert_eq!(
        call(
            app,
            with_token(request("GET", TWO_FACTOR_PATH), &alice_session)
        )
        .await
        .1["data"]["enabled"],
        false
    );

    // setup：pending 密钥 + otpauth URI；此时尚未启用、没有恢复码。
    let (secret, _uri) = setup(app, &alice_session).await;
    let pending = status_of(app, &alice_session).await;
    assert_eq!(pending["pending"], true);
    assert_eq!(pending["enabled"], false);
    assert_eq!(pending["recoveryCodesLeft"], 0);
    assert_eq!(pending["keyAvailable"], true);

    // enable 必须验证当前 TOTP：过期（-2 步）验证码被拒绝，状态仍是 pending。
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_ENABLE_PATH,
                &json!({ "code": code_at_offset(&secret, -2) }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "expired enable code: {body}"
    );
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", TWO_FACTOR_ENABLE_PATH, &json!({})),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    let still_pending = status_of(app, &alice_session).await;
    assert_eq!(still_pending["enabled"], false);
    assert_eq!(still_pending["pending"], true);

    // 正确验证码（上一时间步，±1 漂移内）启用成功，返回恰好 10 个一次性恢复码明文。
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_ENABLE_PATH,
                &json!({ "code": code_at_offset(&secret, -1) }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "enable: {body}");
    assert_eq!(body["data"]["enabled"], true);
    let original_codes: Vec<String> = body["data"]["recoveryCodes"]
        .as_array()
        .expect("codes")
        .iter()
        .map(|code| code.as_str().expect("code string").to_owned())
        .collect();
    assert_eq!(original_codes.len(), 10);
    assert_eq!(body["data"]["recoveryCodesLeft"], 10);
    // 响应不回显 TOTP 密钥或哈希。
    assert!(!body.to_string().contains(&secret));
    assert!(!body.to_string().contains("sha256$"));
    // 已启用后再次 setup/enable 均明确拒绝，不覆盖密钥。
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", TWO_FACTOR_SETUP_PATH, &json!({})),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_ALREADY_ENABLED);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_ENABLE_PATH,
                &json!({ "code": code_at_offset(&secret, 0) }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_ALREADY_ENABLED);

    // 登录必须验证第二因素；缺少/错误/过期都返回稳定错误码且绝不签发 token。
    let (status, body) = login_prefix(app, ALICE).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_REQUIRED);
    let (status, body) = login_code(app, ALICE, &code_at_offset(&secret, -2)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    let (status, body) = login_code(app, ALICE, "abcdef").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    // legacy /v1/auth/login alias is password-only: it must never fall back to local bootstrap.
    let (status, body) = call(app, json_request("POST", AUTH_LOGIN_ALIAS_PATH, &json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    assert!(token_of(&body).is_none());
    // 未通过第二因素的口令登录不会清除/改变 2FA 状态。
    assert_eq!(status_of(app, &alice_session).await["enabled"], true);

    // 当前 TOTP 登录成功；同一时间步再次使用返回 replayed，而不是再发一个 token。
    let current = code_at_offset(&secret, 0);
    let (token, body) = login_ok_with_code(app, "/v1/auth/session", ALICE, &current).await;
    assert_eq!(token, StatusCode::OK, "totp login: {body}");
    assert!(token_of(&body).is_some());
    let (status, body) = login_code(app, ALICE, &current).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "replay: {body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_REPLAYED);

    // 恢复码登录成功并立即消耗；再次使用同一个恢复码失败。
    let (status, body) = login_code(app, ALICE, &original_codes[0]).await;
    assert_eq!(status, StatusCode::OK, "recovery login: {body}");
    let recovered_token = token_of(&body).expect("recovery token");
    let (status, body) = login_code(app, ALICE, &original_codes[0]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "recovery reuse: {body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    let after_recovery = status_of(app, &recovered_token).await;
    assert_eq!(after_recovery["recoveryCodesLeft"], 9);
    // 恢复码可带空格/小写输入。
    let loose = original_codes[1].to_ascii_lowercase().replace('-', " ");
    let (status, body) = login_code(app, ALICE, &loose).await;
    assert_eq!(status, StatusCode::OK, "loose recovery input: {body}");
    assert_eq!(status_of(app, &alice_session).await["recoveryCodesLeft"], 8);

    // 重新生成恢复码需要当前口令；旧码（包括未使用的）立即失效；新码可用。
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_RECOVERY_CODES_PATH,
                &json!({ "password": "wrong-password" }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, "invalid_current_password");
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_RECOVERY_CODES_PATH,
                &json!({ "password": PASSWORD }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "regenerate: {body}");
    let new_codes: Vec<String> = body["data"]["recoveryCodes"]
        .as_array()
        .expect("new codes")
        .iter()
        .map(|code| code.as_str().expect("code string").to_owned())
        .collect();
    assert_eq!(new_codes.len(), 10);
    assert_eq!(body["data"]["recoveryCodesLeft"], 10);
    assert!(new_codes.iter().all(|code| !original_codes.contains(code)));
    let (status, body) = login_code(app, ALICE, &original_codes[2]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "old unused code: {body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    let (status, body) = login_code(app, ALICE, &new_codes[0]).await;
    assert_eq!(status, StatusCode::OK, "new recovery code: {body}");
    assert_eq!(status_of(app, &alice_session).await["recoveryCodesLeft"], 9);

    // 在启用状态下检查真实 SQLite 文件：无明文密钥/恢复码，恢复码只存加盐哈希，审计无秘密。
    assert_database_has_no_plaintext(
        &env.path,
        &secret,
        &original_codes
            .iter()
            .chain(new_codes.iter())
            .cloned()
            .collect::<Vec<_>>(),
    );

    // 停用需要当前口令；成功后回到仅口令登录，旧恢复码不再有意义。
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_DISABLE_PATH,
                &json!({ "password": "wrong-password" }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, "invalid_current_password");
    assert_eq!(status_of(app, &alice_session).await["enabled"], true);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_DISABLE_PATH,
                &json!({ "password": PASSWORD }),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "disable: {body}");
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(body["data"]["pending"], false);
    assert_eq!(body["data"]["recoveryCodesLeft"], 0);
    let (status, body) = login_password(app, "/v1/auth/session", ALICE, json!({})).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "password-only login after disable: {body}"
    );
    assert!(token_of(&body).is_some());
    // Bob 从未启用 2FA，状态与登录完全不受影响。
    let bob_session = login_ok(app, BOB).await;
    assert_eq!(status_of(app, &bob_session).await["enabled"], false);
    // 停用后重新 setup 可再次进入启用流程（不会锁死账号）。
    let _ = setup(app, &alice_session).await;
}

async fn login_prefix(app: &Router, email: &str) -> (StatusCode, Value) {
    login_password(app, "/v1/auth/session", email, json!({})).await
}

#[tokio::test]
async fn totp_and_recovery_code_attempts_share_the_login_rate_limiter() {
    let config = Config {
        login_rate_limit_max_attempts: 3,
        ..Config::default()
    };
    let env = seed_with(&[(ALICE, "member", 1), (BOB, "member", 1)], config);
    let app = &env.app;
    let alice_session = login_ok(app, ALICE).await;
    let (secret, codes) = setup_and_enable(app, &alice_session).await;
    assert_eq!(codes.len(), 10);

    let wrong = code_at_offset(&secret, -2);
    for attempt in 0..3 {
        let (status, body) = login_code(app, ALICE, &wrong).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}: {body}"
        );
        assert_error(&body, ERROR_CODE_TWO_FACTOR_INVALID);
    }
    // 第 4 次即使提交正确的当前验证码也被限流（不校验验证码、不签发 token）。
    let current = code_at_offset(&secret, 0);
    let (status, headers, body) = call_full(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": ALICE, "password": PASSWORD, "code": current }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_error(&body, ERROR_CODE_TOO_MANY_REQUESTS);
    assert!(token_of(&body).is_none());
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .expect("Retry-After seconds");
    assert!(retry_after >= 1);
    // 2FA 限流键按用户隔离：Bob 不受 Alice 被限流的影响。
    let bob_session = login_ok(app, BOB).await;
    assert_eq!(status_of(app, &bob_session).await["enabled"], false);

    // 被限流的尝试不会通过“再提交一个正确码”绕过；限流窗口/恢复语义由
    // login_rate_limit 单元测试与上面的 429 断言覆盖。
    let (status, body) = login_code(app, ALICE, &current).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(token_of(&body).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_logins_with_the_same_totp_accept_exactly_one_session() {
    let env = seed(&[(ALICE, "member", 1)]);
    let app = env.app.clone();
    let alice_session = login_ok(&app, ALICE).await;
    let (secret, _) = setup_and_enable(&app, &alice_session).await;
    let code = code_at_offset(&secret, 0);

    let mut handles = Vec::new();
    for _ in 0..4 {
        let app = app.clone();
        let code = code.clone();
        handles.push(tokio::spawn(async move {
            login_password(&app, "/v1/auth/session", ALICE, json!({ "code": code })).await
        }));
    }
    let mut accepted = 0;
    let mut replayed = 0;
    let mut tokens = 0;
    for handle in handles {
        let (status, body) = handle.await.expect("join login task");
        if status == StatusCode::OK {
            accepted += 1;
            assert!(
                token_of(&body).is_some(),
                "success must carry a token: {body}"
            );
            tokens += 1;
        } else {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_error(&body, ERROR_CODE_TWO_FACTOR_REPLAYED);
            replayed += 1;
        }
    }
    assert_eq!(accepted, 1, "exactly one concurrent TOTP login may succeed");
    assert_eq!(tokens, 1);
    assert_eq!(replayed, 3);
}

#[tokio::test]
async fn management_requires_session_rejects_api_keys_and_isolates_users_tenants_and_roles() {
    let env = seed(&[
        (ALICE, "member", 1),
        (BOB, "member", 1),
        (CAROL, "member", 2),
        (OWNER, "owner", 1),
        (READER, "readonly", 1),
    ]);
    let app = &env.app;

    // 未认证：全部 2FA 管理端点 401。
    let no_auth: [(&str, &str, Option<Value>); 5] = [
        ("GET", TWO_FACTOR_PATH, None),
        ("POST", TWO_FACTOR_SETUP_PATH, None),
        (
            "POST",
            TWO_FACTOR_ENABLE_PATH,
            Some(json!({"code": "123456"})),
        ),
        (
            "POST",
            TWO_FACTOR_DISABLE_PATH,
            Some(json!({"password": PASSWORD})),
        ),
        (
            "POST",
            TWO_FACTOR_RECOVERY_CODES_PATH,
            Some(json!({"password": PASSWORD})),
        ),
    ];
    for (method, path, body) in &no_auth {
        let req = match body {
            Some(body) => json_request(method, path, body),
            None => request(method, path),
        };
        let (status, response) = call(app, req).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {response}"
        );
        assert_error(&response, ERROR_CODE_UNAUTHORIZED);
    }

    // Alice 通过交互式会话创建 API Key；该 Key 访问所有 2FA 管理端点都必须 403。
    let alice_session = login_ok(app, ALICE).await;
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                "/v1/api-keys",
                &json!({"name": "laptop", "scopes": ["chat:read"]}),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create api key: {body}");
    let api_key = body["data"]["key"].as_str().expect("api key").to_owned();
    for (method, path, body) in &no_auth {
        let req = match body {
            Some(body) => json_request(method, path, body),
            None => request(method, path),
        };
        let (status, response) = call(app, with_token(req, &api_key)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "API key must not access {method} {path}: {response}"
        );
        assert_error(&response, ERROR_CODE_FORBIDDEN);
    }
    // 有效的 API Key 仍然不能登录接口替代口令/第二因素，也不能通过 API key 管理接口拿到 token。
    assert!(api_key.starts_with("chiron_ak_"));
    let (status, body) = call(
        app,
        json_request(
            "POST",
            TWO_FACTOR_ENABLE_PATH,
            &json!({"code": "123456", "user_id": "someone-else"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(token_of(&body).is_none());
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_ENABLE_PATH,
                &json!({"code": "123456", "user_id": "someone-else"}),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "target user_id must be rejected: {body}"
    );
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_DISABLE_PATH,
                &json!({"password": PASSWORD, "user_id": "someone-else"}),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);

    // Alice 启用 2FA；Bob 与 Carol 的状态互不可见，且各自流程不受 Alice 影响。
    let alice_secret_and_codes = setup_and_enable(app, &alice_session).await;
    assert!(alice_secret_and_codes.1.len() == 10);
    let bob_session = login_ok(app, BOB).await;
    let carol_session = login_ok(app, CAROL).await;
    for (label, session) in [("bob", &bob_session), ("carol", &carol_session)] {
        let status = status_of(app, session).await;
        assert_eq!(status["enabled"], false, "{label} must not see alice's 2FA");
        assert_eq!(status["pending"], false);
        assert_eq!(status["recoveryCodesLeft"], 0);
    }
    // Bob 的 enable 没有自己的 pending：拒绝，不会借用 Alice 的 pending。
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", TWO_FACTOR_ENABLE_PATH, &json!({"code": "123456"})),
            &bob_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_SETUP_REQUIRED);
    // Bob 停用只影响自己，不能关掉 Alice 的 2FA。
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_DISABLE_PATH,
                &json!({"password": PASSWORD}),
            ),
            &bob_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(status_of(app, &alice_session).await["enabled"], true);
    let (status, body) = login_prefix(app, ALICE).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_REQUIRED);

    // Carol 属于租户 2：她自己的 setup/enable 正常，登录同样受第二因素保护；
    // 跨租户的 Alice 状态不受影响。
    let carol_secret_codes = setup_and_enable(app, &carol_session).await;
    assert_eq!(carol_secret_codes.1.len(), 10);
    let (status, body) = login_prefix(app, CAROL).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_REQUIRED);
    let (status, body) = login_code(app, CAROL, &code_at_offset(&carol_secret_codes.0, 0)).await;
    assert_eq!(status, StatusCode::OK, "carol totp login: {body}");
    assert_eq!(status_of(app, &alice_session).await["enabled"], true);

    // 角色：owner 与 readonly 都可以为“自己”启用 2FA；启用后同样必须过第二因素。
    // readonly 通过 2FA 登录后仍然不能执行 chat:write 操作（RBAC 未被绕过）。
    for (email, role) in [(OWNER, "owner"), (READER, "readonly")] {
        let session = login_ok(app, email).await;
        let (secret, _) = setup_and_enable(app, &session).await;
        let (status, body) = login_prefix(app, email).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{role}: {body}");
        assert_error(&body, ERROR_CODE_TWO_FACTOR_REQUIRED);
        let (status, body) = login_code(app, email, &code_at_offset(&secret, 0)).await;
        assert_eq!(status, StatusCode::OK, "{role} totp login: {body}");
        let token = token_of(&body).expect("role token");
        if role == "readonly" {
            let (status, body) = call(
                app,
                with_token(
                    json_request("POST", "/v1/sessions", &json!({"title": "nope"})),
                    &token,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "readonly after 2FA: {body}");
            assert_error(&body, ERROR_CODE_FORBIDDEN);
        }
    }

    // 已启用后状态端点仍只作用于当前用户自己。
    assert_eq!(status_of(app, &alice_session).await["enabled"], true);
}

#[tokio::test]
async fn missing_encryption_key_fails_closed_but_disable_and_recovery_stay_usable() {
    let env = seed(&[(ALICE, "member", 1), (BOB, "member", 1)]);
    let alice_session = login_ok(&env.app, ALICE).await;
    let (secret, codes) = setup_and_enable(&env.app, &alice_session).await;

    // 同一 SQLite 数据库，重建一个“没有加密密钥”的 AppState（显式空密钥环，避免测试环境变量干扰）。
    let keyless_state = AppState::with_sqlite_store(Config::default(), Arc::clone(&env.store))
        .with_two_factor_keys(Vec::new());
    let keyless = app_from(keyless_state);
    // 旧会话令牌仍在 SQLite 中有效；状态可读但标明不可用密钥。
    let status = status_of(&keyless, &alice_session).await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["keyAvailable"], false);

    // 没有密钥时 setup 明确 fail-closed（503 + 明确错误码），不会生成/保存明文密钥。
    let bob_session = login_ok(&keyless, BOB).await;
    let (status, body) = call(
        &keyless,
        with_token(
            json_request("POST", TWO_FACTOR_SETUP_PATH, &json!({})),
            &bob_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_KEY_UNAVAILABLE);
    assert_eq!(status_of(&keyless, &bob_session).await["pending"], false);
    let bob_id = env
        .state
        .auth_store()
        .find_by_identifier(BOB)
        .expect("bob")
        .id;
    let no_rows_bob = env
        .store
        .get_two_factor(1, &bob_id)
        .expect("bob 2fa")
        .is_none();
    assert!(no_rows_bob);

    // 已启用账号的 TOTP 登录无法解密 → 503，不签发 token；缺少验证码仍先返回 required。
    let (status, body) = login_code(&keyless, ALICE, &code_at_offset(&secret, 0)).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "no key totp: {body}"
    );
    assert_error(&body, ERROR_CODE_TWO_FACTOR_KEY_UNAVAILABLE);
    assert!(token_of(&body).is_none());
    let (status, body) = login_prefix(&keyless, ALICE).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_REQUIRED);

    // 恢复码路径不解密 TOTP 密钥：没有密钥时仍可登录（账号不被锁死）。
    let (status, body) = login_code(&keyless, ALICE, &codes[0]).await;
    assert_eq!(status, StatusCode::OK, "recovery without key: {body}");
    let recovery_token = token_of(&body).expect("token");
    assert_eq!(status_of(&keyless, &recovery_token).await["enabled"], true);
    // 没有密钥时重新生成恢复码也不需要解密（只是替换哈希），仍可恢复。
    let (status, body) = call(
        &keyless,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_RECOVERY_CODES_PATH,
                &json!({"password": PASSWORD}),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "regenerate without key: {body}");
    // 停用不依赖密钥：清空损坏/不可解密的密文，账号回到可用口令登录。
    let (status, body) = call(
        &keyless,
        with_token(
            json_request(
                "POST",
                TWO_FACTOR_DISABLE_PATH,
                &json!({"password": PASSWORD}),
            ),
            &alice_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "disable without key: {body}");
    assert_eq!(body["data"]["enabled"], false);
    let (status, body) = login_password(&keyless, "/v1/auth/session", ALICE, json!({})).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "password-only after keyless disable: {body}"
    );
    assert!(token_of(&body).is_some());
}

#[tokio::test]
async fn local_owner_bootstrap_cannot_bypass_or_enable_two_factor() {
    // 第一道不变量：生效的 local bootstrap 开启时，本地 owner 不能 setup/enable 2FA。
    let env = seed(&[]);
    let (status, body) = call(
        &env.app,
        json_request("POST", "/v1/auth/session", &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "loopback local bootstrap: {body}");
    let owner_session = token_of(&body).expect("owner token");
    let owner = env
        .state
        .auth_store()
        .find_by_identifier(LOCAL_OWNER_EMAIL)
        .expect("owner exists");
    assert!(owner.email.eq_ignore_ascii_case(LOCAL_OWNER_EMAIL));
    let (status, body) = call(
        &env.app,
        with_token(
            json_request("POST", TWO_FACTOR_SETUP_PATH, &json!({})),
            &owner_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_LOCAL_BOOTSTRAP);
    assert_eq!(status_of(&env.app, &owner_session).await["pending"], false);

    // 第二道不变量：local bootstrap 关闭时为 owner 设置口令并启用 2FA；之后重新打开开关也不能免密登录。
    let env2 = seed_with(
        &[],
        Config {
            local_bootstrap: false,
            ..Config::default()
        },
    );
    let owner = env2
        .state
        .auth_store()
        .try_ensure_local_owner()
        .expect("ensure owner");
    // 关闭免密开关后无凭据不能拿到会话。
    let (status, body) = call(
        &env2.app,
        json_request("POST", "/v1/auth/session", &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    // 测试工具直接签发一个 owner 会话（等价于管理员已完成引导），用它设置口令并启用 2FA。
    let owner_token = env2
        .state
        .auth_store()
        .try_issue_token(&owner)
        .expect("issue owner session");
    let (status, body) = call(
        &env2.app,
        with_token(
            json_request(
                "POST",
                "/v1/auth/password",
                &json!({"new_password": PASSWORD}),
            ),
            &owner_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner sets password: {body}");
    let (secret, _codes) = setup_and_enable(&env2.app, &owner_token).await;
    let name = env2
        .state
        .auth_store()
        .find_by_id(&owner.id)
        .expect("owner view");
    assert!(name.password_set && name.email == LOCAL_OWNER_EMAIL);

    // 重新构造一个 local_bootstrap=true 的状态（模拟管理员热更新或配置漂移）指向同一个库。
    let reopened_state = AppState::with_sqlite_store(
        Config {
            local_bootstrap: true,
            ..Config::default()
        },
        Arc::clone(&env2.store),
    )
    .with_two_factor_key(KEY);
    let reopened_app = app_from(reopened_state);
    // 已启用 2FA 的 owner 不能再通过免密引导拿到会话；错误码稳定且不含 token。
    let (status, body) = call(
        &reopened_app,
        json_request("POST", "/v1/auth/session", &json!({})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "bootstrap bypass must be closed: {body}"
    );
    assert_error(&body, ERROR_CODE_TWO_FACTOR_LOCAL_BOOTSTRAP);
    assert!(body.get("token").is_none());
    // 但“口令 + 当前 TOTP”仍能登录，说明没有把 owner 永久锁死。
    let (status, body) = login_code(
        &reopened_app,
        LOCAL_OWNER_EMAIL,
        &code_at_offset(&secret, 0),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner password+totp login: {body}");
    assert!(token_of(&body).is_some());
    // 关闭开关前的 owner 会话仍可用（不会被无关地吊销）。
    assert_eq!(
        status_of(&reopened_app, &owner_token).await["enabled"],
        true
    );

    // 环境变量名保持公开且可用于部署接线（实际解析在单元测试中覆盖）；测试进程不依赖它。
    assert_eq!(TWO_FACTOR_KEY_ENV, "CHIRON_GATEWAY_TWO_FACTOR_KEY");
    let _ = ERROR_CODE_TWO_FACTOR_UNAVAILABLE;
}

#[tokio::test]
async fn memory_backend_two_factor_endpoints_are_explicitly_unavailable() {
    // 默认内存状态没有 2FA 存储：管理端点 503 two_factor_unavailable（fail-closed），
    // 而不是假装启用/停用成功。未启用 2FA 的登录路径保持原行为。
    let state = AppState::new(Config::default());
    state
        .auth_store()
        .create_user(NewUser {
            email: "mem@example.com".to_owned(),
            username: String::new(),
            name: String::new(),
            role: "member".to_owned(),
            password: Some(PASSWORD.to_owned()),
        })
        .expect("create memory user");
    let app = app_from(state);
    let (status, body) =
        login_password(&app, "/v1/auth/session", "mem@example.com", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = token_of(&body).expect("token");
    let (status, body) = call(&app, with_token(request("GET", TWO_FACTOR_PATH), &token)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_TWO_FACTOR_UNAVAILABLE);
    let (status, body) = call(
        &app,
        with_token(
            json_request("POST", TWO_FACTOR_SETUP_PATH, &json!({})),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error(&body, ERROR_CODE_TWO_FACTOR_UNAVAILABLE);
}
