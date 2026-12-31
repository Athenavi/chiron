//! Runtime-settings admin API: RBAC, validation, CAS, audit, hot vs restart semantics.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::admin::{ADMIN_SETTING_ITEM_PATH, ADMIN_SETTINGS_PATH};
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, DEFAULT_LOCAL_BOOTSTRAP, ERROR_CODE_INVALID_SETTING_VALUE, ERROR_CODE_SETTING_CONFLICT,
    ERROR_CODE_UNAUTHORIZED, ERROR_CODE_UNKNOWN_SETTING,
};
use chiron_gateway::router::router;
use chiron_store::{AUDIT_ACTION_SETTING_UPDATED, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50003";
const OWNER: &str = "settings-owner@example.com";
const ADMIN: &str = "settings-admin@example.com";
const MEMBER: &str = "settings-member@example.com";
const READER: &str = "settings-reader@example.com";
const PASSWORD: &str = "settings-test-password-14";

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    let body = serde_json::to_string(body).expect("body must serialize");
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request must build")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    );
    request
}

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("peer");
    router(state).layer(MockConnectInfo(addr))
}

async fn read_json(response: Response<Body>) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json")
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.expect("request");
    let status = response.status();
    (status, read_json(response).await)
}

async fn bootstrap_owner(app: &Router) -> String {
    let (status, body) = call(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "bootstrap: {body}");
    body["data"]["token"].as_str().expect("token").to_owned()
}

async fn login(app: &Router, email: &str, password: &str) -> (StatusCode, Value) {
    call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({"email": email, "password": password}),
        ),
    )
    .await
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

fn seed() -> (Router, Arc<SqliteStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteStore::open(dir.path().join("settings.db")).expect("store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for (email, role) in [
        (OWNER, "owner"),
        (ADMIN, "admin"),
        (MEMBER, "member"),
        (READER, "readonly"),
    ] {
        state
            .auth_store()
            .create_user(user(email, role))
            .expect("create user");
    }
    (app_from(state), store, dir)
}

async fn get_settings(app: &Router, token: &str) -> (StatusCode, Value) {
    call(app, with_token(request("GET", ADMIN_SETTINGS_PATH), token)).await
}

async fn put_setting(
    app: &Router,
    token: &str,
    key: &str,
    value: Value,
    expected_revision: u64,
) -> (StatusCode, Value) {
    let uri = ADMIN_SETTING_ITEM_PATH.replace("{key}", key);
    call(
        app,
        with_token(
            json_request(
                "PUT",
                &uri,
                &json!({"value": value, "expectedRevision": expected_revision}),
            ),
            token,
        ),
    )
    .await
}

fn setting<'a>(view: &'a Value, key: &str) -> &'a Value {
    view["data"]["settings"]
        .as_array()
        .expect("settings array")
        .iter()
        .find(|item| item["key"] == key)
        .unwrap_or_else(|| panic!("missing setting {key}"))
}

#[tokio::test]
async fn settings_rbac_validation_and_metadata() {
    let (app, _store, _dir) = seed();
    let (status, body) = get_settings(&app, "not-a-token").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    let owner = bootstrap_owner(&app).await;
    let (status, body) = get_settings(&app, &owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["schemaVersion"], 1);
    let local = setting(&body, "local_bootstrap");
    assert_eq!(local["effective"], json!(DEFAULT_LOCAL_BOOTSTRAP));
    assert_eq!(local["default"], json!(DEFAULT_LOCAL_BOOTSTRAP));
    assert_eq!(local["source"], "default");
    assert_eq!(local["requiresRestart"], false);
    assert_eq!(local["restartPending"], false);
    assert_eq!(local["revision"], 0);
    let timeout = setting(&body, "request_timeout_secs");
    assert_eq!(timeout["requiresRestart"], true);
    assert!(timeout["updatedAt"].is_null());

    let (status, body) = login(&app, ADMIN, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let admin = body["data"]["token"].as_str().expect("token").to_owned();
    let (status, body) = login(&app, MEMBER, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let member = body["data"]["token"].as_str().expect("token").to_owned();
    let (status, body) = login(&app, READER, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reader = body["data"]["token"].as_str().expect("token").to_owned();

    let (status, _) = get_settings(&app, &admin).await;
    assert_eq!(status, StatusCode::OK);
    for token in [&member, &reader] {
        let (status, _) = get_settings(&app, token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    // Auth is checked before key/value validation.
    let (status, _) = put_setting(&app, &member, "not_a_real_key", json!(true), 0).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = put_setting(&app, &owner, "not_a_real_key", json!(true), 0).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_UNKNOWN_SETTING);
    let (status, body) = put_setting(&app, &owner, "local_bootstrap", json!("false"), 0).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_INVALID_SETTING_VALUE);
    let (status, body) = put_setting(&app, &owner, "max_body_bytes", json!(0), 0).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_INVALID_SETTING_VALUE);
    let (status, body) =
        put_setting(&app, &owner, "cors_origins", json!(["https://ok.test/"]), 0).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_INVALID_SETTING_VALUE);
}

#[tokio::test]
async fn hot_settings_apply_immediately_and_audit_with_cas() {
    let (app, _store, _dir) = seed();
    let owner = bootstrap_owner(&app).await;

    let (status, body) = put_setting(&app, &owner, "local_bootstrap", json!(false), 0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = &body["data"];
    assert_eq!(view["effective"], false);
    assert_eq!(view["stored"], false);
    assert_eq!(view["source"], "database");
    assert_eq!(view["revision"], 1);
    assert_eq!(view["requiresRestart"], false);
    assert!(!view["updatedAt"].is_null());

    // Effective at the next request: passwordless bootstrap is now refused.
    let (status, body) = call(&app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Stale revision conflicts and does not change the value or revision.
    let (status, body) = put_setting(&app, &owner, "local_bootstrap", json!(true), 0).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], ERROR_CODE_SETTING_CONFLICT);
    let (status, body) = put_setting(&app, &owner, "local_bootstrap", json!(true), 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["revision"], 2);

    // Login throttling is hot too: after lowering the threshold to 1, the first wrong
    // attempt fails with 401 and the second is rejected with 429 without password work.
    let (status, body) = login(&app, ADMIN, PASSWORD).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) =
        put_setting(&app, &owner, "login_rate_limit_max_attempts", json!(1), 0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = login(&app, ADMIN, "wrong-password").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = login(&app, ADMIN, "wrong-password").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    // Turn timeout and SSE heartbeat are reported as effective immediately.
    let (status, _) = put_setting(&app, &owner, "turn_timeout_secs", json!(7), 0).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = put_setting(&app, &owner, "sse_heartbeat_secs", json!(3), 0).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = get_settings(&app, &owner).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(setting(&body, "turn_timeout_secs")["effective"], 7);
    assert_eq!(setting(&body, "sse_heartbeat_secs")["effective"], 3);

    // Every successful update wrote exactly one audit event; the conflict wrote none.
    let (status, body) = call(&app, with_token(request("GET", "/v1/admin/audit"), &owner)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"]["items"].as_array().expect("audit items");
    let setting_events: Vec<&Value> = items
        .iter()
        .filter(|item| item["action"] == AUDIT_ACTION_SETTING_UPDATED)
        .collect();
    assert_eq!(setting_events.len(), 5, "{body}");
    assert!(setting_events.iter().all(|item| {
        item["targetType"] == "setting"
            && item["details"]["key"].is_string()
            && item["details"].get("value").is_some()
    }));
}

#[tokio::test]
async fn restart_required_settings_apply_on_next_start_and_report_pending() {
    let (app, store, _dir) = seed();
    let owner = bootstrap_owner(&app).await;
    let (status, body) = put_setting(&app, &owner, "max_body_bytes", json!(131072), 0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = &body["data"];
    assert_eq!(view["effective"], 65536);
    assert_eq!(view["stored"], 131072);
    assert_eq!(view["requiresRestart"], true);
    assert_eq!(view["restartPending"], true);
    assert_eq!(view["revision"], 1);

    // A fresh state constructed from the same store picks up the stored value for the
    // tower layer (no second migration, no silent default).
    let restarted = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let settings = restarted
        .runtime_settings()
        .read()
        .expect("runtime settings");
    assert_eq!(settings.max_body_bytes(), 131072);
    assert_eq!(settings.max_body_bytes(), restarted.config().max_body_bytes);
    let view = settings
        .view_all()
        .settings
        .into_iter()
        .find(|item| item.key == "max_body_bytes")
        .expect("body view");
    assert_eq!(view.effective, json!(131072));
    assert_eq!(view.stored, json!(131072));
    assert!(!view.restart_pending);
    assert_eq!(view.revision, 1);
}

#[tokio::test]
async fn context_policy_setting_is_validated_hot_and_survives_restart() {
    let (app, store, _dir) = seed();
    let owner = bootstrap_owner(&app).await;

    // Default view: unlimited policy, editable JSON object, no restart required.
    let (status, body) = get_settings(&app, &owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = setting(&body, "context_policy");
    assert_eq!(view["effective"]["max_total_bytes"], Value::Null);
    assert_eq!(view["effective"]["max_estimated_tokens"], Value::Null);
    assert_eq!(view["effective"]["max_tool_result_bytes"], Value::Null);
    assert_eq!(view["effective"]["keep_recent_turns"], Value::Null);
    assert_eq!(view["effective"]["summary_placeholder"], true);
    assert_eq!(view["effective"]["overflow_behavior"], "fail");
    assert_eq!(view["source"], "default");
    assert_eq!(view["requiresRestart"], false);

    // Invalid shapes / types / ranges are rejected with the existing error code and no write.
    for bad in [
        json!("unlimited"),
        json!({"max_total_bytes": 0}),
        json!({"keep_recent_turns": 0}),
        json!({"max_total_bytes": "4096"}),
        json!({"overflow_behavior": "drop"}),
        json!({"unknown_field": 1}),
    ] {
        let (status, body) = put_setting(&app, &owner, "context_policy", bad.clone(), 0).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_eq!(body["code"], ERROR_CODE_INVALID_SETTING_VALUE);
    }
    let (status, body) = get_settings(&app, &owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(setting(&body, "context_policy")["revision"], 0);

    // Valid update: hot-effective immediately, stored with revision 1.
    let value = json!({
        "max_total_bytes": 4096,
        "max_tool_result_bytes": 512,
        "keep_recent_turns": 1,
        "overflow_behavior": "send"
    });
    let (status, body) = put_setting(&app, &owner, "context_policy", value.clone(), 0).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = &body["data"];
    assert_eq!(view["effective"]["max_total_bytes"], 4096);
    assert_eq!(view["effective"]["max_tool_result_bytes"], 512);
    assert_eq!(view["effective"]["keep_recent_turns"], 1);
    assert_eq!(view["effective"]["overflow_behavior"], "send");
    assert_eq!(view["effective"]["summary_placeholder"], true);
    assert_eq!(view["source"], "database");
    assert_eq!(view["revision"], 1);
    assert_eq!(view["requiresRestart"], false);
    assert_eq!(view["restartPending"], false);

    // A fresh state on the same store loads the persisted policy into both the runtime setting
    // and the effective gateway Config.
    let restarted = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let settings = restarted
        .runtime_settings()
        .read()
        .expect("runtime settings");
    let policy = settings.context_policy();
    assert_eq!(policy.max_total_bytes, Some(4096));
    assert_eq!(policy.max_tool_result_bytes, Some(512));
    assert_eq!(policy.keep_recent_turns, Some(1));
    assert_eq!(
        policy.overflow_behavior,
        chiron_engine::ContextOverflowBehavior::Send
    );
    assert_eq!(restarted.config().context_policy, *policy);
}
