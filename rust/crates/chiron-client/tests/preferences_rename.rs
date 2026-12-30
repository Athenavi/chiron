//! Preferences and session-rename client coverage: wire requests, error mapping, and a real
//! gateway round trip.

#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, ChironClient, ClientConfig, ClientError,
    CreateSessionRequest, DEFAULT_LANGUAGE, DEFAULT_THEME, HttpChironClient, UserPreferences,
};
use chiron_gateway::auth::NewUser;
use chiron_gateway::{AppState, router};
use chiron_store::SqliteStore;
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_prefs_token_0123456789abcdef";
const OWNER_EMAIL: &str = "owner@local";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json(email: &str, role: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Owner",
        "role": role,
        "tenant_id": 1,
        "password_set": false,
        "must_change_password": false
    })
}

fn auth_envelope(token: &str, email: &str, role: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(email, role) }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-prefs-{label}-{}-{nanos}",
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
fn client_constants_match_gateway_and_store_contracts() {
    assert_eq!(AVAILABLE_THEMES, chiron_gateway::AVAILABLE_THEMES);
    assert_eq!(AVAILABLE_THEMES, chiron_store::AVAILABLE_THEMES);
    assert_eq!(AVAILABLE_LANGUAGES, chiron_gateway::AVAILABLE_LANGUAGES);
    assert_eq!(AVAILABLE_LANGUAGES, chiron_store::AVAILABLE_LANGUAGES);
    assert_eq!(DEFAULT_THEME, chiron_gateway::DEFAULT_THEME);
    assert_eq!(DEFAULT_THEME, chiron_store::DEFAULT_THEME);
    assert_eq!(DEFAULT_LANGUAGE, chiron_gateway::DEFAULT_LANGUAGE);
    assert_eq!(DEFAULT_LANGUAGE, chiron_store::DEFAULT_LANGUAGE);

    let defaults = UserPreferences::default();
    assert_eq!(
        defaults,
        UserPreferences::new(DEFAULT_THEME, DEFAULT_LANGUAGE)
    );
    assert!(defaults.is_valid());
    assert_eq!(
        serde_json::to_value(&defaults).expect("serialize defaults"),
        json!({ "theme": "chiron-dark", "language": "zh-CN" })
    );
    assert!(!UserPreferences::new("ChironDark", "zh-CN").is_valid());
    assert!(!UserPreferences::new("chiron-dark", "fr").is_valid());
}

#[tokio::test]
async fn preferences_methods_send_documented_requests_and_parse_safe_fallbacks() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(
            200,
            envelope(json!({ "theme": "chiron-light", "language": "ar" })),
        ),
        StubResponse::json(
            200,
            envelope(json!({ "theme": "chiron-light", "language": "ar" })),
        ),
        StubResponse::json(200, envelope(json!({ "theme": "neon", "language": "fr" }))),
        StubResponse::json(200, envelope(json!({}))),
        StubResponse::json(
            200,
            envelope(json!({ "theme": "chiron-dark", "language": "ar", "future": true })),
        ),
        StubResponse::json(400, error_body("bad_request", "preferences are invalid")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let read = client.get_preferences().await.expect("read preferences");
    assert_eq!(read, UserPreferences::new("chiron-light", "ar"));

    let wanted = UserPreferences::new("chiron-light", "ar");
    let saved = client
        .save_preferences(&wanted)
        .await
        .expect("save preferences");
    assert_eq!(saved, wanted);

    assert_eq!(
        client.get_preferences().await.expect("unknown fallback"),
        UserPreferences::default(),
        "unknown theme/language values must fall back to safe defaults"
    );
    assert_eq!(
        client.get_preferences().await.expect("missing fallback"),
        UserPreferences::default(),
        "missing fields must fall back to safe defaults"
    );
    assert_eq!(
        client.get_preferences().await.expect("forward compatible"),
        UserPreferences::new("chiron-dark", "ar"),
        "extra response fields must be ignored"
    );

    let rejected = client
        .save_preferences(&UserPreferences::new("neon", "ar"))
        .await
        .expect_err("gateway must reject unknown theme");
    assert_eq!(
        rejected,
        ClientError::HttpStatus {
            status: 400,
            code: Some("bad_request".to_owned()),
            message: Some("preferences are invalid".to_owned()),
        }
    );
    assert!(
        client.is_authenticated(),
        "a 400 from preferences must keep the token"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 7);
    let bearer = format!("Bearer {TOKEN_ONE}");

    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/preferences");
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert!(requests[1].body.is_empty());

    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[2].target, "/v1/preferences");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[2].header("content-type"), Some("application/json"));
    assert_eq!(
        requests[2].body_json(),
        json!({ "theme": "chiron-light", "language": "ar" }),
        "the save body carries exactly theme and language"
    );

    // The client forwards values verbatim; it does not silently rewrite an unsupported theme.
    assert_eq!(requests[6].method, "PUT");
    assert_eq!(
        requests[6].body_json(),
        json!({ "theme": "neon", "language": "ar" })
    );
    for request in &requests {
        assert!(!request.target.contains(TOKEN_ONE));
        assert!(!request.body_text().contains(TOKEN_ONE));
    }
}

#[tokio::test]
async fn preferences_401_clears_the_token_and_other_errors_keep_it() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let unauthorized = client.get_preferences().await.expect_err("401");
    assert_eq!(
        unauthorized,
        ClientError::Unauthenticated("authentication required".to_owned())
    );
    assert!(!client.is_authenticated());
    let requests_before = server.request_count();
    let local = client
        .get_preferences()
        .await
        .expect_err("no token after 401");
    assert!(matches!(local, ClientError::Unauthenticated(_)), "{local}");
    assert_eq!(
        server.request_count(),
        requests_before,
        "a signed-out client must not contact the gateway"
    );

    // Sign in again: a 403 keeps the new token.
    let server2 = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
    ])
    .await;
    let client = client_for(&server2);
    client.bootstrap_local().await.expect("bootstrap again");
    let forbidden = client
        .save_preferences(&UserPreferences::default())
        .await
        .expect_err("403");
    assert!(
        matches!(forbidden, ClientError::HttpStatus { status: 403, .. }),
        "{forbidden}"
    );
    assert!(client.is_authenticated(), "a 403 must keep the token");
    assert_eq!(
        server.request_count(),
        2,
        "the first client stops after 401"
    );
}

#[tokio::test]
async fn rename_session_uses_patch_encodes_the_id_and_maps_errors() {
    let session_envelope = envelope(json!({
        "id": "sess/a b?c#d",
        "title": "Renamed",
        "created_at": "2026-01-02T03:04:05Z",
        "updated_at": "2026-01-02T03:04:06Z"
    }));
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(200, session_envelope),
        StubResponse::json(400, error_body("bad_request", "title is invalid")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let id = "sess/a b?c#d";
    let renamed = client
        .rename_session(id, "  Renamed  ")
        .await
        .expect("rename");
    assert_eq!(renamed.id, id);
    assert_eq!(renamed.title, "Renamed");
    assert!(renamed.created_at > 0);
    assert!(renamed.updated_at > renamed.created_at);
    assert!(client.is_authenticated());

    let empty = client
        .rename_session(id, "")
        .await
        .expect_err("blank title");
    assert_eq!(
        empty,
        ClientError::HttpStatus {
            status: 400,
            code: Some("bad_request".to_owned()),
            message: Some("title is invalid".to_owned()),
        }
    );
    assert!(client.is_authenticated(), "a 400 must keep the token");

    let missing = client
        .rename_session("sess_missing", "x")
        .await
        .expect_err("missing session");
    assert!(
        matches!(missing, ClientError::HttpStatus { status: 404, .. }),
        "{missing}"
    );
    assert!(client.is_authenticated());

    let forbidden = client.rename_session(id, "x").await.expect_err("forbidden");
    assert!(
        matches!(forbidden, ClientError::HttpStatus { status: 403, .. }),
        "{forbidden}"
    );
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(requests[1].method, "PATCH");
    assert_eq!(
        requests[1].target, "/v1/sessions/sess%2Fa%20b%3Fc%23d",
        "the session id must be one encoded path segment"
    );
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[1].header("content-type"), Some("application/json"));
    assert_eq!(
        requests[1].body_json(),
        json!({ "title": "  Renamed  " }),
        "the client sends the title verbatim; the gateway trims and validates it"
    );
    assert_eq!(requests[2].body_json(), json!({ "title": "" }));
    for request in &requests[1..] {
        assert_eq!(request.method, "PATCH");
        assert_eq!(
            request
                .body_json()
                .as_object()
                .expect("object")
                .keys()
                .collect::<Vec<_>>(),
            vec!["title"],
            "rename must never send fields other than title"
        );
    }
}

#[tokio::test]
async fn client_preferences_round_trip_real_gateway_and_persist_across_restart() {
    let dir = temp_dir("reopen");
    let path = dir.join("chiron.db");
    let alice_prefs = UserPreferences::new("chiron-light", "ar");
    let bob_prefs = UserPreferences::new("chiron-dark", "en-US");

    {
        let store = Arc::new(SqliteStore::open(&path).expect("open store"));
        let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
        state
            .auth_store()
            .create_user(NewUser::with_password(
                "alice@example.com",
                "alice-password",
            ))
            .expect("create alice");
        state
            .auth_store()
            .create_user(NewUser::with_password("bob@example.com", "bob-password"))
            .expect("create bob");
        let (base, shutdown_tx, server) = start_gateway(state).await;

        let alice = client_for_base(&base);
        alice
            .login("alice@example.com", "alice-password")
            .await
            .expect("alice login");
        assert_eq!(
            alice.get_preferences().await.expect("alice defaults"),
            UserPreferences::default(),
            "a user with no saved preferences reads the client defaults"
        );
        assert_eq!(
            alice
                .save_preferences(&alice_prefs)
                .await
                .expect("alice save"),
            alice_prefs
        );
        assert_eq!(
            alice.get_preferences().await.expect("alice read"),
            alice_prefs
        );
        assert!(alice.is_authenticated());

        let bob = client_for_base(&base);
        bob.login("bob@example.com", "bob-password")
            .await
            .expect("bob login");
        assert_eq!(
            bob.get_preferences().await.expect("bob defaults"),
            UserPreferences::default(),
            "alice's preferences must not leak to bob"
        );
        assert_eq!(
            bob.save_preferences(&bob_prefs).await.expect("bob save"),
            bob_prefs
        );
        assert_eq!(
            alice
                .get_preferences()
                .await
                .expect("alice still own prefs"),
            alice_prefs
        );

        let invalid = alice
            .save_preferences(&UserPreferences::new("neon", "ar"))
            .await
            .expect_err("invalid theme");
        assert!(
            matches!(invalid, ClientError::HttpStatus { status: 400, .. }),
            "{invalid}"
        );
        assert!(alice.is_authenticated());
        assert_eq!(
            alice
                .get_preferences()
                .await
                .expect("failed save keeps old"),
            alice_prefs
        );

        stop_gateway(shutdown_tx, server).await;
    }

    {
        let store = Arc::new(SqliteStore::open(&path).expect("reopen store"));
        let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
        let (base, shutdown_tx, server) = start_gateway(state).await;

        let alice = client_for_base(&base);
        alice
            .login("alice@example.com", "alice-password")
            .await
            .expect("alice login after restart");
        assert_eq!(
            alice.get_preferences().await.expect("alice after restart"),
            alice_prefs,
            "saved preferences must survive a gateway/database restart"
        );

        let bob = client_for_base(&base);
        bob.login("bob@example.com", "bob-password")
            .await
            .expect("bob login after restart");
        assert_eq!(
            bob.get_preferences().await.expect("bob after restart"),
            bob_prefs
        );
        stop_gateway(shutdown_tx, server).await;
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn client_rename_session_round_trip_real_gateway_errors_and_isolation() {
    let state = AppState::default();
    state
        .auth_store()
        .create_user(NewUser::with_password(
            "alice@example.com",
            "alice-password",
        ))
        .expect("create alice");
    let (base, shutdown_tx, server) = start_gateway(state).await;

    let owner = client_for_base(&base);
    owner.bootstrap_local().await.expect("owner bootstrap");
    let created = owner
        .create_session(&CreateSessionRequest::new("original"))
        .await
        .expect("create session");

    let alice = client_for_base(&base);
    alice
        .login("alice@example.com", "alice-password")
        .await
        .expect("alice login");

    // Another user sees the session as nonexistent and cannot change its title.
    let hijack = alice
        .rename_session(&created.id, "hijacked")
        .await
        .expect_err("alice does not own the session");
    assert!(
        matches!(hijack, ClientError::HttpStatus { status: 404, .. }),
        "{hijack}"
    );
    assert!(alice.is_authenticated());
    assert_eq!(
        owner.get_session(&created.id).await.expect("read").title,
        "original"
    );

    let renamed = owner
        .rename_session(&created.id, "  renamed title  ")
        .await
        .expect("rename through client");
    assert_eq!(renamed.id, created.id);
    assert_eq!(renamed.title, "renamed title");
    assert_eq!(
        owner.get_session(&created.id).await.expect("detail").title,
        "renamed title",
        "session detail must reflect the new title"
    );
    let page = owner.list_sessions(20, 0).await.expect("list");
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].title, "renamed title");

    let max_title = "t".repeat(200);
    let max_renamed = owner
        .rename_session(&created.id, &max_title)
        .await
        .expect("max-length title");
    assert_eq!(max_renamed.title, max_title);

    for (label, title) in [
        ("empty title", String::new()),
        ("whitespace title", "   ".to_owned()),
        ("overlong title", "t".repeat(201)),
    ] {
        let error = owner
            .rename_session(&created.id, &title)
            .await
            .expect_err(label);
        assert!(
            matches!(error, ClientError::HttpStatus { status: 400, .. }),
            "{label}: {error}"
        );
        assert!(
            owner.is_authenticated(),
            "{label}: a 400 must not sign the user out"
        );
    }
    assert_eq!(
        owner.get_session(&created.id).await.expect("read").title,
        max_title,
        "failed renames must not change the title"
    );

    let missing = owner
        .rename_session("sess_missing", "x")
        .await
        .expect_err("missing session");
    assert!(
        matches!(missing, ClientError::HttpStatus { status: 404, .. }),
        "{missing}"
    );

    owner.logout().await.expect("logout");
    assert!(!owner.is_authenticated());
    let signed_out = owner
        .rename_session(&created.id, "after logout")
        .await
        .expect_err("signed out");
    assert!(
        matches!(signed_out, ClientError::Unauthenticated(_)),
        "{signed_out}"
    );

    stop_gateway(shutdown_tx, server).await;
}
