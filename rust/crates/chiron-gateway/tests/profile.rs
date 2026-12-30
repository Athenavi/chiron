//! Profile and password routes against a real SQLite-backed gateway.
//!
//! These tests exercise the real [`SqliteAuthStore`] and the new transaction that changes a
//! password hash and revokes other tokens. No schema migration is added: the database version
//! is asserted to stay equal to the store's declared schema before and after every flow.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::{AuthUser, NewUser};
use chiron_gateway::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_CURRENT_PASSWORD, ERROR_CODE_INVALID_PASSWORD,
    ERROR_CODE_INVALID_PROFILE, ERROR_CODE_PASSWORD_UNCHANGED, ERROR_CODE_UNAUTHORIZED,
    ERROR_MESSAGE_CURRENT_PASSWORD_INCORRECT, ERROR_MESSAGE_CURRENT_PASSWORD_REQUIRED,
    LOCAL_OWNER_EMAIL,
};
use chiron_gateway::router::router;
use chiron_store::{SCHEMA_VERSION, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const ALICE_OLD: &str = "Alice-Old-Pass1!";
const ALICE_NEW: &str = "Alice-New-Pass2@";
const ALICE_NEWER: &str = "Alice-Newer-Pass3#";
const BOB_OLD: &str = "Bob-Old-Pass1!";
const OWNER_NEW: &str = "Local-Owner-Pass1!";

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

fn sqlite_state() -> (Arc<SqliteStore>, AppState) {
    let store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory sqlite"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    (store, state)
}

fn schema_version(store: &SqliteStore) -> u32 {
    let version = store.schema_version().expect("read schema version");
    assert_eq!(
        version, SCHEMA_VERSION,
        "the profile/password work must not add or remove schema versions"
    );
    version
}

fn member(state: &AppState, email: &str, password: &str) -> AuthUser {
    state
        .auth_store()
        .create_user(NewUser::with_password(email, password))
        .expect("member must be created")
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

async fn login_status(app: &Router, identifier: &str, password: &str) -> StatusCode {
    app.clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": identifier, "password": password }),
        ))
        .await
        .expect("request must not fail")
        .status()
}

async fn login_token(app: &Router, identifier: &str, password: &str) -> String {
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": identifier, "password": password }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    read_json(response).await["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn get_session(app: &Router, token: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(request("GET", "/v1/auth/session"), token))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn patch_profile(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("PATCH", "/v1/auth/profile", body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn change_password(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", "/v1/auth/password", body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

fn password_body(old: &str, new: &str) -> Value {
    json!({ "old_password": old, "new_password": new })
}

fn assert_no_secret_material(body: &Value, secrets: &[&str]) {
    let rendered = serde_json::to_string(body).expect("body must serialize");
    assert!(!rendered.contains("password_hash"), "hash field leaked");
    assert!(!rendered.contains("$argon2"), "Argon2 hash leaked");
    assert!(!rendered.contains("$2a$"), "bcrypt hash leaked");
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        assert!(
            !rendered.contains(secret),
            "password value leaked in response: {rendered}"
        );
    }
}

#[tokio::test]
async fn profile_update_is_authenticated_self_only_and_keeps_tokens_and_schema() {
    let (store, state) = sqlite_state();
    let before = schema_version(&store);
    let alice = member(&state, "alice@example.com", "alice-initial-pass");
    let bob = member(&state, "bob@example.com", "bob-initial-pass");
    let app = app_from(state, LOOPBACK_PEER);

    // Authentication wins over body parsing, and every missing/invalid token is a 401.
    let response = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            "/v1/auth/profile",
            &json!({ "name": "No Token" }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    let (status, body) = patch_profile(&app, "chiron_not_a_real_token", &json!({"name":"X"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    let alice_token = login_token(&app, "alice@example.com", "alice-initial-pass").await;
    let alice_second_token = login_token(&app, "alice@example.com", "alice-initial-pass").await;
    let bob_token = login_token(&app, "bob@example.com", "bob-initial-pass").await;

    // Display names are trimmed and mirrored into both `name` and the legacy `nickname`.
    let (status, body) =
        patch_profile(&app, &alice_token, &json!({ "name": "  Alice Prime  " })).await;
    assert_eq!(status, StatusCode::OK);
    let updated = &body["data"]["user"];
    assert_eq!(updated["id"], alice.id);
    assert_eq!(updated["name"], "Alice Prime");
    assert_eq!(updated["nickname"], "Alice Prime");
    assert_eq!(updated["email"], "alice@example.com");
    assert_no_secret_material(&body, &[ALICE_OLD, "alice-initial-pass"]);

    // The session immediately reflects the updated user; profile updates rotate no tokens.
    for token in [&alice_token, &alice_second_token] {
        let (status, session) = get_session(&app, token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(session["data"]["user"]["id"], alice.id);
        assert_eq!(session["data"]["user"]["name"], "Alice Prime");
        assert_eq!(session["data"]["user"]["nickname"], "Alice Prime");
    }

    // Bob is untouched and cannot be addressed by an id in Alice's request.
    let (status, body) = patch_profile(
        &app,
        &alice_token,
        &json!({ "name": "Hijacked", "id": bob.id }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
    let (status, bob_session) = get_session(&app, &bob_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bob_session["data"]["user"]["name"], "bob@example.com");
    let (status, bob_again) = get_session(&app, &bob_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bob_again["data"]["user"]["name"], "bob@example.com");

    // Invalid names and invalid request shapes are rejected without changing the user.
    for body in [
        json!({}),
        json!({ "name": null }),
        json!({ "name": "" }),
        json!({ "name": "   " }),
        json!({ "name": "x".repeat(129) }),
    ] {
        let (status, body) = patch_profile(&app, &alice_token, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_INVALID_PROFILE);
    }
    for bad_body in [
        json!({ "name": 123 }),
        json!({ "name": "Nope", "unknown": true }),
    ] {
        let response = app
            .clone()
            .oneshot(with_token(
                json_request("PATCH", "/v1/auth/profile", &bad_body),
                &alice_token,
            ))
            .await
            .expect("request must not fail");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let boundary = "n".repeat(128);
    let (status, body) = patch_profile(&app, &alice_token, &json!({ "name": boundary })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["user"]["name"], boundary);
    assert_eq!(body["data"]["user"]["nickname"], boundary);
    assert_eq!(
        store
            .get_user(&alice.id)
            .expect("read user")
            .expect("alice exists")
            .name,
        boundary
    );
    assert_eq!(schema_version(&store), before);
}

#[tokio::test]
async fn password_change_authenticates_and_rejects_wrong_weak_or_duplicate_input() {
    let (store, state) = sqlite_state();
    let before = schema_version(&store);
    let alice = member(&state, "alice@example.com", ALICE_OLD);
    let app = app_from(state, LOOPBACK_PEER);
    let token = login_token(&app, "alice@example.com", ALICE_OLD).await;

    // No token: authentication is checked before the body.
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/password",
            &password_body(ALICE_OLD, ALICE_NEW),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    // Wrong current password is a 400, not a 401: the current session stays signed in.
    let (status, body) =
        change_password(&app, &token, &password_body("Wrong-Old-Pass9!", ALICE_NEW)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_CURRENT_PASSWORD);
    assert_eq!(body["message"], ERROR_MESSAGE_CURRENT_PASSWORD_INCORRECT);
    assert_no_secret_material(&body, &["Wrong-Old-Pass9!", ALICE_NEW]);
    let (status, session) = get_session(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["id"], alice.id);
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_OLD).await,
        StatusCode::OK
    );
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_NEW).await,
        StatusCode::UNAUTHORIZED
    );

    // Existing-password accounts must supply the current password.
    let (status, body) = change_password(&app, &token, &json!({ "new_password": ALICE_NEW })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_CURRENT_PASSWORD);
    assert_eq!(body["message"], ERROR_MESSAGE_CURRENT_PASSWORD_REQUIRED);

    // Every weak new password is rejected before hashing or revoking anything.
    let too_long = format!("Aa1!{}", "a".repeat(125));
    for weak in [
        "Aa1!".to_owned(),
        "abcdefg1!".to_owned(),
        "ABCDEFG1!".to_owned(),
        "Abcdefg1".to_owned(),
        too_long,
        String::new(),
    ] {
        let (status, body) = change_password(&app, &token, &password_body(ALICE_OLD, &weak)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "weak password was accepted"
        );
        assert_eq!(body["code"], ERROR_CODE_INVALID_PASSWORD);
        assert_no_secret_material(&body, &[weak.as_str()]);
    }
    // The original password and current token still work after all rejected attempts.
    assert_eq!(get_session(&app, &token).await.0, StatusCode::OK);
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_OLD).await,
        StatusCode::OK
    );
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_NEW).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(schema_version(&store), before);

    // A valid change succeeds; replaying the same submission with the old password fails.
    let (status, body) = change_password(&app, &token, &password_body(ALICE_OLD, ALICE_NEW)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["user"]["password_set"], true);
    assert_eq!(body["data"]["user"]["must_change_password"], false);
    assert_no_secret_material(&body, &[ALICE_OLD, ALICE_NEW]);
    let (status, body) = change_password(&app, &token, &password_body(ALICE_OLD, ALICE_NEW)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_CURRENT_PASSWORD);

    // New password equal to the current one is rejected explicitly.
    let (status, body) = change_password(&app, &token, &password_body(ALICE_NEW, ALICE_NEW)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_PASSWORD_UNCHANGED);

    // The current token survived the successful change and can continue issuing requests.
    let (status, session) = get_session(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["id"], alice.id);
    assert_eq!(schema_version(&store), before);
}

#[tokio::test]
async fn password_change_keeps_current_token_and_revokes_only_the_users_other_tokens() {
    let (store, state) = sqlite_state();
    let before = schema_version(&store);
    let alice = member(&state, "alice@example.com", ALICE_OLD);
    let bob = member(&state, "bob@example.com", BOB_OLD);
    let app = app_from(state, LOOPBACK_PEER);

    let alice_current = login_token(&app, "alice@example.com", ALICE_OLD).await;
    let alice_other = login_token(&app, "alice@example.com", ALICE_OLD).await;
    let bob_token = login_token(&app, "bob@example.com", BOB_OLD).await;

    let (status, body) =
        change_password(&app, &alice_current, &password_body(ALICE_OLD, ALICE_NEW)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["user"]["id"], alice.id);
    assert_eq!(body["data"]["user"]["password_set"], true);
    assert_eq!(body["data"]["user"]["must_change_password"], false);
    // The current-session semantics deliberately return no new token.
    assert!(body["data"].get("token").is_none());
    assert_no_secret_material(&body, &[ALICE_OLD, ALICE_NEW]);

    // The caller's token keeps working; the user's other token is revoked.
    let (status, session) = get_session(&app, &alice_current).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["id"], alice.id);
    let (status, body) = get_session(&app, &alice_other).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    // The revoked token cannot update the profile either.
    let (status, _) = patch_profile(&app, &alice_other, &json!({"name":"No"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Bob's token and password are in a different user scope and must remain valid.
    let (status, session) = get_session(&app, &bob_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["id"], bob.id);
    assert_eq!(
        login_status(&app, "bob@example.com", BOB_OLD).await,
        StatusCode::OK
    );

    // Old Alice credentials stop working; the new password works.
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_OLD).await,
        StatusCode::UNAUTHORIZED
    );
    let new_token = login_token(&app, "alice@example.com", ALICE_NEW).await;
    assert_eq!(get_session(&app, &new_token).await.0, StatusCode::OK);
    assert_eq!(schema_version(&store), before);
}

#[tokio::test]
async fn password_first_set_requires_no_old_password_only_for_a_passwordless_account() {
    let (store, state) = sqlite_state();
    let before = schema_version(&store);
    let app = app_from(state, LOOPBACK_PEER);

    // Local owner bootstrap issues a real loopback-authenticated session.
    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let owner_token = body["data"]["token"]
        .as_str()
        .expect("owner token must be present")
        .to_owned();
    let owner = &body["data"]["user"];
    assert_eq!(owner["email"], LOCAL_OWNER_EMAIL);
    assert_eq!(owner["password_set"], false);
    let owner_id = owner["id"].as_str().expect("owner id").to_owned();

    // A passwordless account cannot be given a password without an authenticated session.
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/password",
            &json!({ "new_password": OWNER_NEW }),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let (status, session) = get_session(&app, &owner_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["password_set"], false);

    // Without an old password, the authenticated first-set succeeds.
    let (status, body) =
        change_password(&app, &owner_token, &json!({ "new_password": OWNER_NEW })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["user"]["id"], owner_id);
    assert_eq!(body["data"]["user"]["password_set"], true);
    assert_eq!(body["data"]["user"]["must_change_password"], false);
    assert_no_secret_material(&body, &[OWNER_NEW]);

    // Current session stays valid and password login now works for the owner.
    let (status, session) = get_session(&app, &owner_token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["password_set"], true);
    let password_token = login_token(&app, LOCAL_OWNER_EMAIL, OWNER_NEW).await;
    assert_eq!(get_session(&app, &password_token).await.0, StatusCode::OK);

    // Once a usable password exists, omitting the old password must fail.
    let (status, body) = change_password(
        &app,
        &owner_token,
        &json!({ "new_password": "Another-Owner-Pass2@" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_CURRENT_PASSWORD);
    let (status, body) = change_password(
        &app,
        &owner_token,
        &password_body(OWNER_NEW, "Another-Owner-Pass2@"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_no_secret_material(&body, &[OWNER_NEW, "Another-Owner-Pass2@"]);
    assert_eq!(schema_version(&store), before);
}

#[tokio::test]
async fn concurrent_password_changes_serialize_and_leave_one_current_session() {
    let (store, state) = sqlite_state();
    let before = schema_version(&store);
    let alice = member(&state, "alice@example.com", ALICE_OLD);
    let app = app_from(state, LOOPBACK_PEER);
    let current = login_token(&app, "alice@example.com", ALICE_OLD).await;
    let other = login_token(&app, "alice@example.com", ALICE_OLD).await;

    let first = with_token(
        json_request(
            "POST",
            "/v1/auth/password",
            &password_body(ALICE_OLD, ALICE_NEW),
        ),
        &current,
    );
    let second = with_token(
        json_request(
            "POST",
            "/v1/auth/password",
            &password_body(ALICE_OLD, ALICE_NEWER),
        ),
        &current,
    );
    let (first_response, second_response) =
        tokio::join!(app.clone().oneshot(first), app.clone().oneshot(second));
    let statuses = [
        first_response.expect("request must not fail").status(),
        second_response.expect("request must not fail").status(),
    ];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1,
        "exactly one concurrent password change must win: {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::BAD_REQUEST)
            .count(),
        1,
        "the losing concurrent request must be a 400, not a 500: {statuses:?}"
    );

    // Exactly one new password became valid; the old one and the loser both fail.
    let new_ok = login_status(&app, "alice@example.com", ALICE_NEW).await == StatusCode::OK;
    let newer_ok = login_status(&app, "alice@example.com", ALICE_NEWER).await == StatusCode::OK;
    assert!(
        new_ok ^ newer_ok,
        "exactly one new password must authenticate: {new_ok} vs {newer_ok}"
    );
    assert_eq!(
        login_status(&app, "alice@example.com", ALICE_OLD).await,
        StatusCode::UNAUTHORIZED
    );

    // The winning transaction kept the caller's token and revoked the other Alice token.
    let (status, session) = get_session(&app, &current).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(session["data"]["user"]["id"], alice.id);
    let (status, _) = get_session(&app, &other).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(schema_version(&store), before);
}
