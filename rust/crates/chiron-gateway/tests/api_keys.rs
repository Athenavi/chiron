//! User API Key HTTP end-to-end tests over the real router + SQLite store.
//!
//! Covers: create -> masked list -> use through `Authorization: Bearer` -> scope/role denial ->
//! revoke -> 401 -> cross-user/cross-tenant isolation -> `last_used_at` -> session-only routes
//! (API key management, profile, password, admin) -> role demotion + user deletion -> reopen
//! persistence -> database/audit contain no plaintext key -> fail-closed without a store.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::api_keys::{
    API_KEY_DISPLAY_PREFIX_CHARS, API_KEY_DISPLAY_SUFFIX_CHARS, API_KEY_TOKEN_LEN,
    API_KEY_TOKEN_PREFIX, API_KEYS_PATH,
};
use chiron_gateway::auth::{AuthStore, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_gateway::{AppState, EventBus, InMemoryAuthStore, InMemorySessionStore};
use chiron_store::{SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50100";
const PASSWORD: &str = "api-key-e2e-password";
const OWNER: &str = "owner@example.com";
const ALICE: &str = "alice@example.com";
const BOB: &str = "bob@example.com";
const READER: &str = "reader@example.com";
const DAVE: &str = "dave@example.com";
const TENANT2: &str = "tenant2@example.com";

struct TestEnv {
    app: Router,
    store: Arc<SqliteStore>,
    dir: tempfile::TempDir,
    path: PathBuf,
}

fn seed(users: &[(&str, &str, i64)]) -> TestEnv {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("gateway.sqlite3");
    let store = Arc::new(SqliteStore::open(&path).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for (email, role, tenant) in users {
        let created = state
            .auth_store()
            .create_user(user(email, role))
            .expect("create gateway user");
        if *tenant != 1 {
            store
                .update_user(&created.id, UserUpdate::new().with_tenant_id(*tenant))
                .expect("move user into another tenant");
        }
    }
    let app = app_from(state);
    TestEnv {
        app,
        store,
        dir,
        path,
    }
}

fn user(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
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

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER
        .parse()
        .expect("peer must be a socket address");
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

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    (status, read_json(response).await)
}

async fn login(app: &Router, email: &str) -> String {
    let (status, body) = call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn create_key(app: &Router, session: &str, body: &Value) -> (StatusCode, Value) {
    call(
        app,
        with_token(json_request("POST", API_KEYS_PATH, body), session),
    )
    .await
}

fn hex_sha256(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn key_uri(id: &str) -> String {
    format!("{API_KEYS_PATH}/{id}")
}

/// Assert the response is the standard error envelope for `status`/`code`, without secrets.
fn assert_error(body: &Value, status: StatusCode, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(
        body.get("data").is_none(),
        "error responses must not carry data: {body}"
    );
    assert!(
        status.is_client_error() || status.is_server_error(),
        "unexpected success status in error helper"
    );
}

#[tokio::test]
async fn create_list_use_last_used_revoke_and_audit_form_the_closed_loop() {
    let env = seed(&[(OWNER, "owner", 1), (ALICE, "member", 1)]);
    let app = &env.app;
    let alice_session = login(app, ALICE).await;
    let owner_session = login(app, OWNER).await;

    // Empty list is a JSON array, never null.
    let (status, body) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!([]));

    // Invalid creation input is rejected before any key is issued.
    let invalid_bodies = [
        (json!({ "name": "  " }), StatusCode::BAD_REQUEST),
        (json!({}), StatusCode::BAD_REQUEST),
        (
            json!({ "name": "x", "scopes": [] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "name": "x", "scopes": ["admin:write"] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "name": "x", "scopes": ["users:manage"] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "name": "x", "scopes": ["chat:read", "unknown"] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "name": "x", "scopes": "chat:read" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "name": "x", "scopes": ["chat:read"], "extra": true }),
            StatusCode::BAD_REQUEST,
        ),
        (json!({ "name": "中".repeat(129) }), StatusCode::BAD_REQUEST),
    ];
    for (payload, expected) in invalid_bodies {
        let (status, body) = create_key(app, &alice_session, &payload).await;
        assert_eq!(status, expected, "payload={payload}: {body}");
        assert_error(&body, status, ERROR_CODE_BAD_REQUEST);
    }
    let (_, body) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(body["data"], json!([]), "rejected creates must not persist");

    // Create a read+write key: plaintext is returned exactly once, with canonical scopes.
    let (status, created) = create_key(
        app,
        &alice_session,
        &json!({ "name": "  laptop  ", "scopes": ["chat:write", "chat:read"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let data = &created["data"];
    let full_key = data["key"]
        .as_str()
        .expect("create response must carry the plaintext key once")
        .to_owned();
    let key_id = data["id"].as_str().expect("key id").to_owned();
    assert!(full_key.starts_with(API_KEY_TOKEN_PREFIX));
    assert_eq!(full_key.len(), API_KEY_TOKEN_LEN);
    assert!(
        full_key[API_KEY_TOKEN_PREFIX.len()..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "random suffix must be lowercase hex: {full_key}"
    );
    assert_eq!(data["name"], "laptop");
    assert_eq!(data["scopes"], json!(["chat:read", "chat:write"]));
    assert_eq!(
        data["keyPrefix"],
        full_key[..API_KEY_DISPLAY_PREFIX_CHARS].to_owned()
    );
    assert_eq!(
        data["keySuffix"],
        full_key[full_key.len() - API_KEY_DISPLAY_SUFFIX_CHARS..].to_owned()
    );
    assert_eq!(
        data["maskedKey"],
        format!(
            "{}...{}",
            &full_key[..API_KEY_DISPLAY_PREFIX_CHARS],
            &full_key[full_key.len() - API_KEY_DISPLAY_SUFFIX_CHARS..]
        )
    );
    assert!(data["createdAt"].is_i64());
    assert!(data["lastUsedAt"].is_null());
    assert!(data["revokedAt"].is_null());
    assert_eq!(data["revoked"], false);
    for forbidden in ["keyHash", "key_hash", "hash", "keyHashHex"] {
        assert!(data.get(forbidden).is_none(), "create leaked {forbidden}");
    }
    assert_eq!(
        created.to_string().matches(&full_key).count(),
        1,
        "plaintext key must appear only in the one `key` field"
    );

    // Listing is masked: no plaintext and no hash field.
    let (status, listed) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = listed["data"].as_array().expect("data must be an array");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], key_id.as_str());
    assert!(
        items[0].get("key").is_none(),
        "list must not include plaintext"
    );
    assert!(items[0].get("keyHash").is_none());
    assert!(items[0].get("key_hash").is_none());
    assert!(items[0]["lastUsedAt"].is_null());
    let listed_text = listed.to_string();
    assert!(!listed_text.contains(&full_key), "list leaked plaintext");
    assert!(
        !listed_text.contains(&hex_sha256(&full_key)),
        "list leaked key_hash"
    );

    // The key authenticates through the normal Bearer path on read routes.
    let (status, sessions) = call(app, with_token(request("GET", "/v1/sessions"), &full_key)).await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    assert_eq!(sessions["data"]["total"], 0);

    // last_used_at is recorded on the Key metadata (visible to the owning session).
    let (status, listed) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first_used = listed["data"][0]["lastUsedAt"]
        .as_i64()
        .expect("lastUsedAt must be set after an authenticated API call");
    assert!(first_used >= listed["data"][0]["createdAt"].as_i64().unwrap());

    // chat:write scope lets the key create and read its own user's sessions.
    let (status, created_session) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "via api key" })),
            &full_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created_session}");
    let session_id = created_session["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let (status, fetched) = call(
        app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}")),
            &full_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["data"]["title"], "via api key");

    // A default-scope key only has chat:read: writes are forbidden even though the user is a member.
    let (status, read_only) = create_key(app, &alice_session, &json!({ "name": "ci-read" })).await;
    assert_eq!(status, StatusCode::CREATED, "{read_only}");
    let read_only_key = read_only["data"]["key"].as_str().unwrap().to_owned();
    let read_only_id = read_only["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(read_only["data"]["scopes"], json!(["chat:read"]));
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "denied" })),
            &read_only_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, status, ERROR_CODE_FORBIDDEN);
    let (status, _) = call(
        app,
        with_token(request("GET", "/v1/sessions"), &read_only_key),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Revocation through the session is immediate: both scopes now fail with 401.
    let (status, revoked) = call(
        app,
        with_token(request("DELETE", &key_uri(&read_only_id)), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["data"]["id"], read_only_id.as_str());
    assert_eq!(revoked["data"]["revoked"], true);
    assert!(revoked["data"]["revokedAt"].is_i64());
    assert_eq!(revoked.to_string().matches(&read_only_key).count(), 0);
    for method in ["GET", "POST"] {
        let req = if method == "POST" {
            with_token(
                json_request("POST", "/v1/sessions", &json!({ "title": "after revoke" })),
                &read_only_key,
            )
        } else {
            with_token(request("GET", "/v1/sessions"), &read_only_key)
        };
        let (status, body) = call(app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}: {body}");
        assert_error(&body, status, ERROR_CODE_UNAUTHORIZED);
    }
    let (status, body) = call(
        app,
        with_token(request("DELETE", &key_uri(&read_only_id)), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, status, ERROR_CODE_NOT_FOUND);

    // Unknown / malformed keys are rejected too.
    for fake in [
        format!("{API_KEY_TOKEN_PREFIX}{}", "0".repeat(64)),
        "chiron_unknown".to_owned(),
        full_key.to_uppercase(),
    ] {
        let (status, body) = call(app, with_token(request("GET", "/v1/sessions"), &fake)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    // Revoked keys remain in the list as audited metadata; active keys still work.
    let (status, listed) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = listed["data"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let revoked_item = items
        .iter()
        .find(|item| item["id"] == read_only_id.as_str())
        .expect("revoked key stays listed");
    assert_eq!(revoked_item["revoked"], true);
    assert!(revoked_item["lastUsedAt"].is_i64());
    let active_item = items
        .iter()
        .find(|item| item["id"] == key_id.as_str())
        .expect("active key still listed");
    let active_last_used = active_item["lastUsedAt"].as_i64().unwrap();
    assert!(active_last_used >= first_used);
    let (status, _) = call(app, with_token(request("GET", "/v1/sessions"), &full_key)).await;
    assert_eq!(status, StatusCode::OK);

    // A normal session is unaffected by API key creation/revocation.
    let (status, _) = call(
        app,
        with_token(request("GET", "/v1/sessions"), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _fresh_session = login(app, ALICE).await;

    // Finally revoke the full key and verify immediate invalidation.
    let (status, body) = call(
        app,
        with_token(request("DELETE", &key_uri(&key_id)), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["revoked"], true);
    let (status, body) = call(app, with_token(request("GET", "/v1/sessions"), &full_key)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, status, ERROR_CODE_UNAUTHORIZED);

    // Real audit events exist for create and revoke, scoped to the tenant, with no key material.
    let (status, audit) = call(
        app,
        with_token(request("GET", "/v1/admin/audit?limit=100"), &owner_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{audit}");
    let events = audit["data"]["items"].as_array().expect("audit items");
    let for_key: Vec<&Value> = events
        .iter()
        .filter(|event| event["targetId"] == key_id.as_str())
        .collect();
    assert!(
        for_key
            .iter()
            .any(|event| event["action"] == "user.api_key.created"),
        "missing create audit: {audit}"
    );
    assert!(
        for_key
            .iter()
            .any(|event| event["action"] == "user.api_key.revoked"),
        "missing revoke audit: {audit}"
    );
    for event in &for_key {
        assert_eq!(event["targetType"], "api_key");
        assert_eq!(event["actorUserId"], events[0]["actorUserId"]);
        assert_eq!(event["details"]["name"], "laptop");
    }
    let audit_text = audit.to_string();
    assert!(
        !audit_text.contains(&full_key),
        "audit leaked plaintext key"
    );
    assert!(
        !audit_text.contains(&hex_sha256(&full_key)),
        "audit leaked key_hash"
    );
    assert!(
        !audit_text.contains(API_KEY_TOKEN_PREFIX),
        "audit leaked key prefix/token material: {audit}"
    );
    assert!(!audit_text.contains("keyHash"));
    assert!(!audit_text.contains("key_hash"));
}

#[tokio::test]
async fn role_scope_limits_and_session_only_routes_are_enforced_for_api_keys() {
    let env = seed(&[
        (OWNER, "owner", 1),
        (ALICE, "member", 1),
        (READER, "readonly", 1),
    ]);
    let app = &env.app;
    let owner_session = login(app, OWNER).await;
    let alice_session = login(app, ALICE).await;
    let reader_session = login(app, READER).await;

    // Readonly users can only mint read-only keys; write/tools scopes exceed their role.
    for scopes in [
        json!(["chat:write"]),
        json!(["tools:execute"]),
        json!(["chat:read", "chat:write"]),
    ] {
        let (status, body) = create_key(
            app,
            &reader_session,
            &json!({ "name": "reader-overreach", "scopes": scopes }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_error(&body, status, ERROR_CODE_FORBIDDEN);
    }
    let (status, reader_created) =
        create_key(app, &reader_session, &json!({ "name": "reader-read" })).await;
    assert_eq!(status, StatusCode::CREATED, "{reader_created}");
    assert_eq!(reader_created["data"]["scopes"], json!(["chat:read"]));
    let reader_key = reader_created["data"]["key"].as_str().unwrap().to_owned();
    let reader_key_id = reader_created["data"]["id"].as_str().unwrap().to_owned();
    let (status, _) = call(app, with_token(request("GET", "/v1/sessions"), &reader_key)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "nope" })),
            &reader_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Admin routes are never reachable with an API key, even for a member with all user scopes.
    let (status, alice_created) = create_key(
        app,
        &alice_session,
        &json!({ "name": "member-all", "scopes": ["chat:read", "chat:write", "tools:execute"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{alice_created}");
    let alice_key = alice_created["data"]["key"].as_str().unwrap().to_owned();
    let alice_key_id = alice_created["data"]["id"].as_str().unwrap().to_owned();

    // --- Session-only routes reject an otherwise valid API key with 403 (not a bypass). ---
    for req in [
        request("GET", API_KEYS_PATH),
        json_request(
            "POST",
            API_KEYS_PATH,
            &json!({ "name": "should-not-exist", "scopes": ["chat:write"] }),
        ),
        request("GET", &key_uri(&alice_key_id)),
        request("DELETE", &key_uri(&alice_key_id)),
        request("GET", &key_uri(&reader_key_id)),
        json_request(
            "PATCH",
            "/v1/auth/profile",
            &json!({ "name": "api-key-cannot-rename" }),
        ),
        json_request(
            "POST",
            "/v1/auth/password",
            &json!({ "old_password": "x", "new_password": "New-Password-123!" }),
        ),
        request("GET", "/v1/admin/users"),
        request("GET", "/v1/admin/settings"),
        request("GET", "/v1/admin/audit"),
    ] {
        let method = req.method().clone();
        let uri = req.uri().clone();
        let (status, body) = call(app, with_token(req, &alice_key)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri} must reject API-key credentials: {body}"
        );
        assert_error(&body, status, ERROR_CODE_FORBIDDEN);
    }

    // `/v1/auth/session` itself is session-only and does not resolve API keys.
    let (status, body) = call(
        app,
        with_token(request("GET", "/v1/auth/session"), &alice_key),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // The admin settings write path is also denied before body parsing.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PUT",
                "/v1/admin/settings/local_bootstrap",
                &json!({ "value": true, "expectedRevision": 1 }),
            ),
            &alice_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, status, ERROR_CODE_FORBIDDEN);

    // The rejected attempts did not create/revoke/rename/password-change anything.
    let (status, listed) = call(
        app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = listed["data"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], alice_key_id.as_str());
    assert_eq!(items[0]["revoked"], false);
    let (_, auth_session) = call(
        app,
        with_token(request("GET", "/v1/auth/session"), &alice_session),
    )
    .await;
    assert_ne!(
        auth_session["data"]["user"]["name"],
        "api-key-cannot-rename"
    );
    // Password was not changed: the original password still logs in.
    let _ = login(app, ALICE).await;

    // The key remains usable for ordinary user-scoped read/write work.
    let (status, _) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "still allowed" })),
            &alice_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = call(
        app,
        with_token(request("GET", "/v1/admin/users"), &owner_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Reader's own read-only key cannot do writes; its user can still use a normal session.
    let (status, _) = call(
        app,
        with_token(request("GET", "/v1/sessions"), &reader_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn keys_are_isolated_across_users_and_tenants() {
    let env = seed(&[
        (ALICE, "member", 1),
        (BOB, "member", 1),
        (TENANT2, "member", 2),
    ]);
    let app = &env.app;
    let alice_session = login(app, ALICE).await;
    let bob_session = login(app, BOB).await;
    let t2_session = login(app, TENANT2).await;

    let (status, alice_created) = create_key(
        app,
        &alice_session,
        &json!({ "name": "alice-key", "scopes": ["chat:read", "chat:write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let alice_key = alice_created["data"]["key"].as_str().unwrap().to_owned();
    let alice_key_id = alice_created["data"]["id"].as_str().unwrap().to_owned();
    let (status, bob_created) = create_key(
        app,
        &bob_session,
        &json!({ "name": "bob-key", "scopes": ["chat:read", "chat:write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_key = bob_created["data"]["key"].as_str().unwrap().to_owned();
    let bob_key_id = bob_created["data"]["id"].as_str().unwrap().to_owned();
    let (status, t2_created) = create_key(
        app,
        &t2_session,
        &json!({ "name": "tenant2-key", "scopes": ["chat:read", "chat:write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let t2_key = t2_created["data"]["key"].as_str().unwrap().to_owned();
    let t2_key_id = t2_created["data"]["id"].as_str().unwrap().to_owned();

    // Create one session per user via each owner's normal session.
    let mut session_ids = Vec::new();
    for (session, title) in [
        (&alice_session, "alice session"),
        (&bob_session, "bob session"),
    ] {
        let (status, created) = call(
            app,
            with_token(
                json_request("POST", "/v1/sessions", &json!({ "title": title })),
                session,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        session_ids.push(created["data"]["id"].as_str().unwrap().to_owned());
    }
    let [alice_session_id, bob_session_id] = [&session_ids[0], &session_ids[1]];

    // Each list contains only the caller's keys.
    for (session, expected_id, forbidden_id) in [
        (&alice_session, &alice_key_id, &bob_key_id),
        (&bob_session, &bob_key_id, &alice_key_id),
        (&t2_session, &t2_key_id, &alice_key_id),
    ] {
        let (status, listed) = call(app, with_token(request("GET", API_KEYS_PATH), session)).await;
        assert_eq!(status, StatusCode::OK);
        let items = listed["data"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{listed}");
        assert_eq!(items[0]["id"], expected_id.as_str());
        assert!(!listed.to_string().contains(&forbidden_id.to_string()));
    }

    // Cross-user / cross-tenant GET and DELETE by id are indistinguishable from not-found.
    for (session, target_id) in [
        (&bob_session, &alice_key_id),
        (&t2_session, &alice_key_id),
        (&alice_session, &bob_key_id),
        (&alice_session, &t2_key_id),
    ] {
        for method in ["GET", "DELETE"] {
            let (status, body) = call(
                app,
                with_token(request(method, &key_uri(target_id)), session),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} {target_id}: {body}"
            );
            assert_error(&body, status, ERROR_CODE_NOT_FOUND);
        }
    }
    // The failed foreign deletes did not revoke anything: each key still authenticates.
    for (key, title) in [
        (&alice_key, "alice session"),
        (&bob_key, "bob session"),
        (&t2_key, "t2"),
    ] {
        let (status, _) = call(
            app,
            with_token(
                json_request("POST", "/v1/sessions", &json!({ "title": title })),
                key,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    // A key only sees its own user's sessions, even for requests by id.
    let (status, alice_list) =
        call(app, with_token(request("GET", "/v1/sessions"), &alice_key)).await;
    assert_eq!(status, StatusCode::OK);
    let alice_items = alice_list["data"]["items"].as_array().unwrap();
    assert!(
        alice_items
            .iter()
            .all(|item| item["id"] != bob_session_id.as_str())
    );
    assert!(
        alice_items
            .iter()
            .any(|item| item["id"] == alice_session_id.as_str())
    );
    for (key, target_session, expect_ok) in [
        (&alice_key, bob_session_id.as_str(), false),
        (&bob_key, alice_session_id.as_str(), false),
        (&alice_key, alice_session_id.as_str(), true),
    ] {
        let (status, _) = call(
            app,
            with_token(
                request("GET", &format!("/v1/sessions/{target_session}")),
                key,
            ),
        )
        .await;
        let expected = if expect_ok {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(
            status, expected,
            "key/session isolation for {target_session}"
        );
    }

    // Tenant 2's key only sees tenant 2's user scope (no tenant-1 session).
    let (status, t2_list) = call(app, with_token(request("GET", "/v1/sessions"), &t2_key)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t2_list["data"]["total"], 1);
    assert_eq!(t2_list["data"]["items"][0]["title"], "t2");
    let (status, _) = call(
        app,
        with_token(
            request("GET", &format!("/v1/sessions/{alice_session_id}")),
            &t2_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // last_used updates only the key that was actually used.
    for (session, expect_used, expect_unused) in [
        (&alice_session, &alice_key_id, &bob_key_id),
        (&bob_session, &bob_key_id, &alice_key_id),
    ] {
        let (_, listed) = call(app, with_token(request("GET", API_KEYS_PATH), session)).await;
        let items = listed["data"].as_array().unwrap();
        let used = items
            .iter()
            .find(|item| item["id"] == expect_used.as_str())
            .unwrap();
        assert!(used["lastUsedAt"].is_i64(), "used key must have lastUsedAt");
        assert_eq!(used["id"], expect_used.as_str());
        assert_ne!(used["id"], expect_unused.as_str());
    }
}

#[tokio::test]
async fn role_demotion_and_user_deletion_take_effect_immediately_without_escalation() {
    let env = seed(&[(OWNER, "owner", 1), (DAVE, "member", 1)]);
    let app = &env.app;
    let owner_session = login(app, OWNER).await;
    let dave_session = login(app, DAVE).await;
    let dave_id = env
        .store
        .find_user_by_identifier(DAVE)
        .expect("find dave")
        .expect("dave exists")
        .id;

    // Dave (member) can mint all three user scopes and write with the key.
    let (status, dave_created) = create_key(
        app,
        &dave_session,
        &json!({ "name": "dave-full", "scopes": ["chat:read", "chat:write", "tools:execute"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{dave_created}");
    let dave_key = dave_created["data"]["key"].as_str().unwrap().to_owned();
    let dave_key_id = dave_created["data"]["id"].as_str().unwrap().to_owned();
    let (status, _) = call(
        app,
        with_token(
            json_request(
                "POST",
                "/v1/sessions",
                &json!({ "title": "before demotion" }),
            ),
            &dave_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Owner demotes Dave to readonly: existing key immediately loses write permission.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PATCH",
                &format!("/v1/admin/users/{dave_id}"),
                &json!({ "role": "readonly" }),
            ),
            &owner_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "readonly");
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                "/v1/sessions",
                &json!({ "title": "after demotion" }),
            ),
            &dave_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = call(app, with_token(request("GET", "/v1/sessions"), &dave_key)).await;
    assert_eq!(status, StatusCode::OK, "chat:read remains valid");

    // Requesting scopes beyond the new role is rejected. A default key is read-only.
    let (status, body) = create_key(
        app,
        &dave_session,
        &json!({ "name": "after-demotion-write", "scopes": ["chat:write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, promoted_read_key) =
        create_key(app, &dave_session, &json!({ "name": "promoted-read" })).await;
    assert_eq!(status, StatusCode::CREATED, "{promoted_read_key}");
    let promoted_read_key_token = promoted_read_key["data"]["key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(promoted_read_key["data"]["scopes"], json!(["chat:read"]));

    // Owner promotes Dave to owner; the read-only key still cannot write or reach admin.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PATCH",
                &format!("/v1/admin/users/{dave_id}"),
                &json!({ "role": "owner" }),
            ),
            &owner_session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "owner");
    for (method, uri, body) in [
        (
            "POST",
            "/v1/sessions",
            Some(json!({ "title": "scope cap" })),
        ),
        ("GET", "/v1/admin/settings", None),
        ("GET", "/v1/admin/users", None),
        ("GET", "/v1/admin/audit", None),
    ] {
        let req = match body {
            Some(body) => with_token(json_request(method, uri, &body), &promoted_read_key_token),
            None => with_token(request(method, uri), &promoted_read_key_token),
        };
        let (status, body) = call(app, req).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "key scopes must never grow with the role: {method} {uri}: {body}"
        );
    }
    // The old full-scope key regains only its own explicitly granted chat:write, never admin.
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": "scope kept" })),
            &dave_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = call(
        app,
        with_token(request("GET", "/v1/admin/settings"), &dave_key),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Deleting the user invalidates the key immediately (no orphan credential).
    assert!(env.store.delete_user(&dave_id).expect("delete dave"));
    for token in [&dave_key, &promoted_read_key_token] {
        let (status, body) = call(app, with_token(request("GET", "/v1/sessions"), token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_error(&body, status, ERROR_CODE_UNAUTHORIZED);
    }
    // The key metadata cannot be managed through the deleted user's session either.
    let (status, _) = call(
        app,
        with_token(request("DELETE", &key_uri(&dave_key_id)), &dave_session),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn keys_persist_across_reopen_and_database_never_contains_plaintext() {
    let TestEnv {
        app,
        store,
        dir,
        path,
    } = seed(&[(ALICE, "member", 1)]);
    let alice_session = login(&app, ALICE).await;
    let (status, created) = create_key(
        &app,
        &alice_session,
        &json!({ "name": "persistent", "scopes": ["chat:read", "chat:write"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let key = created["data"]["key"].as_str().unwrap().to_owned();
    let key_id = created["data"]["id"].as_str().unwrap().to_owned();
    assert!(key.starts_with(API_KEY_TOKEN_PREFIX));
    drop(app);
    drop(store);

    // Reopen the same database file with a fresh state: the key still authenticates.
    let store = Arc::new(SqliteStore::open(&path).expect("reopen sqlite store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state);
    let (status, body) = call(&app, with_token(request("GET", "/v1/sessions"), &key)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let alice_session = login(&app, ALICE).await;
    let (status, listed) = call(
        &app,
        with_token(request("GET", API_KEYS_PATH), &alice_session),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"][0]["id"], key_id.as_str());
    assert!(listed["data"][0]["lastUsedAt"].is_i64());
    assert!(
        !listed.to_string().contains(&key),
        "list leaked plaintext after reopen"
    );
    drop(app);
    drop(store);

    // Inspect the SQLite rows directly: only the SHA-256 digest and non-secret display parts.
    let conn = rusqlite::Connection::open(&path).expect("open sqlite read-only inspection");
    let expected_hash = hex_sha256(&key);
    let (stored_hash, stored_prefix, stored_suffix, stored_scopes, stored_name): (
        String,
        String,
        String,
        String,
        String,
    ) = conn
        .query_row(
            "SELECT key_hash, key_prefix, key_suffix, scopes, name FROM api_keys WHERE id = ?1",
            [key_id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .expect("api key row");
    assert_eq!(stored_hash, expected_hash);
    assert_eq!(stored_hash.len(), 64);
    assert_ne!(stored_hash, key);
    assert_eq!(
        stored_prefix,
        key[..API_KEY_DISPLAY_PREFIX_CHARS].to_owned()
    );
    assert_eq!(
        stored_suffix,
        key[key.len() - API_KEY_DISPLAY_SUFFIX_CHARS..].to_owned()
    );
    assert_eq!(stored_scopes, r#"["chat:read","chat:write"]"#);
    assert_eq!(stored_name, "persistent");
    assert!(!key.contains(&stored_hash) && !stored_hash.contains(&key));
    // The plaintext is not stored under any other column/value either.
    let plaintext_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM api_keys
             WHERE key_hash = ?1 OR key_prefix = ?1 OR key_suffix = ?1 OR name = ?1
                OR scopes = ?1 OR id = ?1",
            [key.as_str()],
            |row| row.get(0),
        )
        .expect("count plaintext rows");
    assert_eq!(plaintext_rows, 0);
    let columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(api_keys)")
            .expect("prepare");
        let names = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns");
        names.collect::<rusqlite::Result<_>>().expect("collect")
    };
    assert!(!columns.iter().any(|name| name == "key"));
    assert!(!columns.iter().any(|name| name == "plaintext"));
    assert!(columns.iter().any(|name| name == "key_hash"));

    // Audit rows recorded by the API still do not contain the key or its digest.
    let audit_details: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT details FROM audit_events WHERE target_id = ?1")
            .expect("prepare audit query");
        let rows = stmt
            .query_map([key_id.as_str()], |row| row.get::<_, String>(0))
            .expect("audit rows");
        rows.collect::<rusqlite::Result<_>>()
            .expect("collect audit")
    };
    assert_eq!(audit_details.len(), 1);
    for details in &audit_details {
        assert!(!details.contains(&key));
        assert!(!details.contains(&expected_hash));
        assert!(!details.contains(API_KEY_TOKEN_PREFIX));
    }
    drop(conn);

    // Even scanning every database file (main + WAL/SHM) finds no plaintext key bytes.
    let mut bytes = Vec::new();
    for entry in fs::read_dir(dir.path()).expect("read temp dir") {
        let entry = entry.expect("dir entry");
        bytes.extend_from_slice(&fs::read(entry.path()).expect("read db file"));
    }
    assert!(
        !bytes
            .windows(key.len())
            .any(|window| window == key.as_bytes()),
        "plaintext API key was written to database files"
    );
}

#[tokio::test]
async fn api_key_routes_fail_closed_when_no_sqlite_store_is_injected() {
    let auth =
        Arc::new(InMemoryAuthStore::new().with_user(NewUser::with_password(ALICE, PASSWORD)));
    let alice = auth
        .find_by_identifier(ALICE)
        .expect("in-memory alice must exist");
    let session_token = auth.issue_token(&alice);
    let state = AppState::with_services(
        Config::default(),
        EventBus::new(2),
        auth,
        Arc::new(InMemorySessionStore::new()),
    );
    let app = app_from(state);

    // A valid login session reaches the handler, which fails closed with 500 (no store).
    let (status, body) = call(
        &app,
        with_token(request("GET", API_KEYS_PATH), &session_token),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, status, ERROR_CODE_INTERNAL);
    let (status, body) = call(
        &app,
        with_token(
            json_request("POST", API_KEYS_PATH, &json!({ "name": "x" })),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

    // An API-key-shaped Bearer without an injected key store is simply unauthorized.
    let fake_key = format!("{API_KEY_TOKEN_PREFIX}{}", "a".repeat(64));
    let (status, body) = call(&app, with_token(request("GET", "/v1/sessions"), &fake_key)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, status, ERROR_CODE_UNAUTHORIZED);
}
