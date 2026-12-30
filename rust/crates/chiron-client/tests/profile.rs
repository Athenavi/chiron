//! Client coverage for the profile and password operations: request shape, redaction, error
//! mapping, and a full round trip against a real SQLite-backed gateway.

#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChangePasswordRequest, ChironClient, ClientConfig, ClientError, HttpChironClient,
    UpdateProfileRequest,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_store::{SCHEMA_VERSION, SqliteStore};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_profile_token_0123456789abcdef";
const ALICE_EMAIL: &str = "alice@example.com";
const ALICE_OLD: &str = "Alice-Old-Pass1!";
const ALICE_NEW: &str = "Alice-New-Pass2@";
const ALICE_NEWER: &str = "Alice-Newer-Pass3#";
const BOB_OLD: &str = "Bob-Old-Pass1!";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json(name: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": "alice@example.com",
        "name": name,
        "nickname": name,
        "role": "member",
        "tenant_id": 1,
        "password_set": true,
        "must_change_password": false
    })
}

fn auth_envelope(token: &str, name: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(name) }
    })
    .to_string()
}

fn profile_envelope(name: &str) -> String {
    json!({
        "success": true,
        "data": { "user": user_json(name) }
    })
    .to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-profile-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn start_gateway(state: AppState) -> (String, oneshot::Sender<()>, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("serve test gateway");
    });
    (format!("http://{addr}"), shutdown_tx, server)
}

async fn stop_gateway(shutdown_tx: oneshot::Sender<()>, server: JoinHandle<()>) {
    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

#[test]
fn password_request_debug_output_never_contains_passwords() {
    let request = ChangePasswordRequest::new(ALICE_OLD, ALICE_NEW);
    let rendered = format!("{request:?}");
    assert!(!rendered.contains(ALICE_OLD));
    assert!(!rendered.contains(ALICE_NEW));
    assert!(rendered.contains("<redacted>"));
    let serialized = serde_json::to_value(&request).expect("serialize request");
    assert_eq!(
        serialized,
        json!({ "old_password": ALICE_OLD, "new_password": ALICE_NEW })
    );
}

#[tokio::test]
async fn invalid_profile_names_fail_locally_without_any_request() {
    let server = StubServer::start(vec![]).await;
    let client = client_for(&server);

    for request in [
        UpdateProfileRequest::new(""),
        UpdateProfileRequest::new("   "),
        UpdateProfileRequest::new("n".repeat(129)),
    ] {
        let error = client
            .update_profile(&request)
            .await
            .expect_err("invalid name must fail locally");
        assert!(
            matches!(error, ClientError::Config(_)),
            "unexpected error: {error}"
        );
    }
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn profile_and_password_requests_use_documented_shape_and_redact_secrets() {
    let secret_echo = format!("rejected old {ALICE_OLD} and new {ALICE_NEW} without storing them");
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com")),
        StubResponse::json(200, profile_envelope("Alice New")),
        StubResponse::json(400, error_body("invalid_current_password", &secret_echo)),
        StubResponse::json(200, profile_envelope("Alice New")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);

    client
        .login(ALICE_EMAIL, "initial-login-pass")
        .await
        .expect("login succeeds");

    let updated = client
        .update_profile(&UpdateProfileRequest::new("  Alice New  "))
        .await
        .expect("profile update succeeds");
    assert_eq!(updated.name, "Alice New");
    assert_eq!(updated.nickname.as_deref(), Some("Alice New"));
    assert!(client.is_authenticated());

    let password_error = client
        .change_password(&ChangePasswordRequest::new(ALICE_OLD, ALICE_NEW))
        .await
        .expect_err("wrong password is rejected");
    match &password_error {
        ClientError::HttpStatus {
            status,
            code,
            message,
        } => {
            assert_eq!(*status, 400);
            assert_eq!(code.as_deref(), Some("invalid_current_password"));
            let message = message.as_deref().unwrap_or_default();
            assert!(
                !message.contains(ALICE_OLD),
                "old password leaked: {message}"
            );
            assert!(
                !message.contains(ALICE_NEW),
                "new password leaked: {message}"
            );
            assert!(
                message.contains("REDACTED"),
                "benign text should remain: {message}"
            );
        }
        other => panic!("unexpected password error: {other:?}"),
    }
    let rendered_error = format!("{password_error:?} {password_error}");
    assert!(!rendered_error.contains(ALICE_OLD));
    assert!(!rendered_error.contains(ALICE_NEW));
    // A 400 does not sign the client out; the next valid password request can reuse the token.
    assert!(client.is_authenticated());

    let changed = client
        .change_password(&ChangePasswordRequest::new(ALICE_OLD, ALICE_NEW))
        .await
        .expect("password change succeeds");
    assert_eq!(changed.name, "Alice New");
    assert_eq!(changed.password_set, Some(true));
    assert!(client.is_authenticated());

    let unauthorized = client
        .update_profile(&UpdateProfileRequest::new("Alice Again"))
        .await
        .expect_err("401 must be surfaced");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    assert!(
        !client.is_authenticated(),
        "401 must clear the stored token"
    );
    let local = client
        .current_session()
        .await
        .expect_err("no token remains");
    assert!(matches!(local, ClientError::Unauthenticated(_)));

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(requests[0].target, "/v1/auth/session");

    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(requests[1].target, "/v1/auth/profile");
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(
        requests[1].body_json(),
        json!({ "name": "Alice New" }),
        "only the trimmed display name is sent"
    );

    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/auth/password");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
    assert_eq!(
        requests[2].body_json(),
        json!({ "old_password": ALICE_OLD, "new_password": ALICE_NEW })
    );
    // The failed attempt kept the token: the next request still carries TOKEN_ONE.
    assert_eq!(requests[3].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[3].body_json(), requests[2].body_json());
    assert_eq!(requests[4].header("authorization"), Some(bearer.as_str()));
}

#[tokio::test]
async fn profile_and_password_round_trip_real_gateway_and_revocation() {
    let dir = temp_dir("roundtrip");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(NewUser::with_password(ALICE_EMAIL, ALICE_OLD))
        .expect("create alice");
    state
        .auth_store()
        .create_user(NewUser::with_password("bob@example.com", BOB_OLD))
        .expect("create bob");
    let schema_before = store.schema_version().expect("schema version");
    assert_eq!(schema_before, SCHEMA_VERSION);

    let (base, shutdown_tx, server) = start_gateway(state).await;
    let alice = client_for_base(&base);
    let alice_other = client_for_base(&base);
    let bob = client_for_base(&base);

    alice
        .login(ALICE_EMAIL, ALICE_OLD)
        .await
        .expect("alice login");
    alice_other
        .login(ALICE_EMAIL, ALICE_OLD)
        .await
        .expect("alice second session login");
    bob.login("bob@example.com", BOB_OLD)
        .await
        .expect("bob login");

    // Real display-name update, visible immediately through current_session.
    let updated = alice
        .update_profile(&UpdateProfileRequest::new("  Alice Client Name  "))
        .await
        .expect("update profile");
    assert_eq!(updated.name, "Alice Client Name");
    assert_eq!(updated.nickname.as_deref(), Some("Alice Client Name"));
    assert!(updated.id.starts_with("usr_"));
    let session = alice.current_session().await.expect("alice session");
    assert_eq!(session.name, "Alice Client Name");
    assert_eq!(session.nickname.as_deref(), Some("Alice Client Name"));
    assert!(alice.is_authenticated());

    // Wrong current password is a 400 and leaves the session and credentials intact.
    let wrong = alice
        .change_password(&ChangePasswordRequest::new("Wrong-Old-Pass9!", ALICE_NEW))
        .await
        .expect_err("wrong current password must fail");
    match wrong {
        ClientError::HttpStatus {
            status,
            code,
            message,
        } => {
            assert_eq!(status, 400);
            assert_eq!(code.as_deref(), Some("invalid_current_password"));
            let rendered = format!("{message:?}");
            assert!(!rendered.contains("Wrong-Old-Pass9!"));
            assert!(!rendered.contains(ALICE_NEW));
            assert!(!rendered.contains("$argon2"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(alice.is_authenticated());
    assert_eq!(
        alice
            .current_session()
            .await
            .expect("alice still signed in")
            .id,
        updated.id
    );
    assert!(
        alice_other
            .current_session()
            .await
            .expect("alice other token still valid")
            .id
            == updated.id
    );

    // Successful change keeps this client's token, revokes the other Alice token, and
    // leaves Bob untouched.
    let changed = alice
        .change_password(&ChangePasswordRequest::new(ALICE_OLD, ALICE_NEW))
        .await
        .expect("password change");
    assert_eq!(changed.id, updated.id);
    assert_eq!(changed.password_set, Some(true));
    assert_eq!(changed.must_change_password, Some(false));
    let same_session = alice
        .current_session()
        .await
        .expect("current token survives password change");
    assert_eq!(same_session.id, updated.id);
    assert!(alice.is_authenticated());

    let revoked = alice_other
        .current_session()
        .await
        .expect_err("other token must be revoked");
    assert!(matches!(revoked, ClientError::Unauthenticated(_)));
    assert!(!alice_other.is_authenticated());
    let local = alice_other
        .current_session()
        .await
        .expect_err("revoked client has no token");
    assert!(matches!(local, ClientError::Unauthenticated(_)));

    assert_eq!(
        bob.current_session()
            .await
            .expect("bob is unaffected by alice's password change")
            .email,
        "bob@example.com"
    );
    let bob_again = client_for_base(&base);
    bob_again
        .login("bob@example.com", BOB_OLD)
        .await
        .expect("bob's password still works");

    // Old Alice password stops working; the new one works.
    let old_login = client_for_base(&base);
    let old_error = old_login
        .login(ALICE_EMAIL, ALICE_OLD)
        .await
        .expect_err("old password must fail");
    assert!(matches!(old_error, ClientError::Unauthenticated(_)));
    let new_login = client_for_base(&base);
    new_login
        .login(ALICE_EMAIL, ALICE_NEW)
        .await
        .expect("new password works");
    assert_eq!(
        new_login
            .current_session()
            .await
            .expect("new login session")
            .id,
        updated.id
    );

    // Replaying the old password on the still-valid original token is rejected as a 400.
    let replay = alice
        .change_password(&ChangePasswordRequest::new(ALICE_OLD, ALICE_NEWER))
        .await
        .expect_err("old password replay must fail");
    assert!(
        matches!(
            replay,
            ClientError::HttpStatus { status: 400, code: Some(ref code), .. }
                if code == "invalid_current_password"
        ),
        "unexpected replay error: {replay:?}"
    );
    assert!(alice.is_authenticated());

    assert_eq!(
        store.schema_version().expect("schema version"),
        schema_before,
        "the profile/password flow must not change the SQLite schema version"
    );
    stop_gateway(shutdown_tx, server).await;
    let _ = std::fs::remove_dir_all(&dir);
}
