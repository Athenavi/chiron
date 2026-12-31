//! API Key scope enforcement on the tool-executing routes:
//! `POST /v1/sessions/{id}/turns`, `POST /v1/sessions/{id}/approvals/{tool_call_id}` and
//! `POST /v1/agents/{id}/run`.
//!
//! Login-session Bearer tokens only need `chat:write` (unchanged). API Keys must additionally
//! carry `tools:execute`: a key with only `chat:read` + `chat:write` gets 403 on all three
//! routes (and must not reach the provider); a key that also has `tools:execute` is allowed.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, Usage};
use chiron_gateway::api_keys::API_KEYS_PATH;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_NOT_FOUND};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50102";
const EMAIL: &str = "alice-tools-scope@example.test";
const PASSWORD: &str = "tools-scope-password";
const TOOL_CALL_ID: &str = "call_scope_probe";

fn user(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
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
    let value = HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_for(state: &AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("loopback peer");
    router(state.clone()).layer(MockConnectInfo(addr))
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "body must be valid json ({error}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, value)
}

async fn login(app: &Router, email: &str) -> String {
    let (status, body) = call(
        app,
        post_json(
            "/v1/auth/session",
            &json!({"email": email, "password": PASSWORD}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("login token")
        .to_owned()
}

async fn create_key(app: &Router, session: &str, name: &str, scopes: &[&str]) -> String {
    let (status, body) = call(
        app,
        with_token(
            post_json(API_KEYS_PATH, &json!({"name": name, "scopes": scopes})),
            session,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["key"]
        .as_str()
        .expect("plaintext key returned once")
        .to_owned()
}

fn text_step(text: &str) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
            },
        },
    ])
}

#[tokio::test]
async fn api_keys_need_tools_execute_for_turns_approvals_and_agent_runs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open temporary store"));
    let mock = Arc::new(MockProvider::new(vec![
        text_step("session token turn"),
        text_step("session token agent run"),
        text_step("tools key turn"),
        text_step("tools key agent run"),
    ]));
    let state = AppState::with_sqlite_store(
        Config {
            turn_timeout: Duration::from_secs(10),
            ..Config::default()
        },
        Arc::clone(&store),
    )
    .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
    state
        .auth_store()
        .create_user(user(EMAIL, "member"))
        .expect("create user");
    let app = app_for(&state);
    let session_token = login(&app, EMAIL).await;

    // A real session + user message + agent profile owned by the session user.
    let (status, body) = call(
        &app,
        with_token(
            post_json("/v1/sessions", &json!({"title": "tools scope"})),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
    let (status, body) = call(
        &app,
        with_token(
            post_json(
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({"content": "hello"}),
            ),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(
        &app,
        with_token(
            post_json(
                "/v1/agents",
                &json!({"name": "scope agent", "instructions": "be brief"}),
            ),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent_id = body["data"]["id"].as_str().expect("agent id").to_owned();

    let turn_uri = format!("/v1/sessions/{session_id}/turns");
    let approval_uri = format!("/v1/sessions/{session_id}/approvals/{TOOL_CALL_ID}");
    let run_uri = format!("/v1/agents/{agent_id}/run");

    // ---- Login-session token: chat:write is sufficient (existing behavior unchanged) ----
    let (status, body) = call(
        &app,
        with_token(post_json(&turn_uri, &json!({})), &session_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    // No pending approval ticket: the session token passes auth and gets 404, not 403.
    let (status, body) = call(
        &app,
        with_token(
            post_json(&approval_uri, &json!({"decision": "approve"})),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    let (status, body) = call(
        &app,
        with_token(
            post_json(&run_uri, &json!({"message": "hello"})),
            &session_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed");
    assert_eq!(mock.recorded_requests().len(), 2);

    // ---- Key with only chat:read + chat:write ----
    let read_write_key = create_key(
        &app,
        &session_token,
        "read-write only",
        &["chat:read", "chat:write"],
    )
    .await;
    for (request, label) in [
        (post_json(&turn_uri, &json!({})), "turn"),
        (
            post_json(&approval_uri, &json!({"decision": "approve"})),
            "approval",
        ),
        (
            post_json(&run_uri, &json!({"message": "hello"})),
            "run_agent",
        ),
    ] {
        let (status, body) = call(&app, with_token(request, &read_write_key)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_FORBIDDEN, "{label}");
        assert_eq!(body["success"], false, "{label}: {body}");
    }
    assert_eq!(
        mock.recorded_requests().len(),
        2,
        "forbidden turn/run_agent calls must not reach the provider"
    );
    // The key itself is valid and can still write messages: the denial is specific to tool
    // execution routes, not a broken/revoked key.
    let (status, body) = call(
        &app,
        with_token(
            post_json(
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({"content": "written by the chat:write key"}),
            ),
            &read_write_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // ---- Key with chat:read + chat:write + tools:execute ----
    let tools_key = create_key(
        &app,
        &session_token,
        "with tools",
        &["chat:read", "chat:write", "tools:execute"],
    )
    .await;
    let (status, body) = call(
        &app,
        with_token(post_json(&turn_uri, &json!({})), &tools_key),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed");
    // Approval: auth gate passed (404 for no pending ticket, not 403).
    let (status, body) = call(
        &app,
        with_token(
            post_json(&approval_uri, &json!({"decision": "approve"})),
            &tools_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    let (status, body) = call(
        &app,
        with_token(
            post_json(&run_uri, &json!({"message": "hello"})),
            &tools_key,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed");
    assert_eq!(
        mock.recorded_requests().len(),
        4,
        "tools:execute key turns and run_agent calls reach the provider"
    );

    // A tools key from another user still cannot touch this user's session (scope isolation).
    let other = {
        state
            .auth_store()
            .create_user(user("bob-tools-scope@example.test", "member"))
            .expect("create second user");
        login(&app, "bob-tools-scope@example.test").await
    };
    let bob_key = create_key(
        &app,
        &other,
        "bob tools",
        &["chat:read", "chat:write", "tools:execute"],
    )
    .await;
    let (status, _) = call(&app, with_token(post_json(&turn_uri, &json!({})), &bob_key)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "foreign turn must not leak existence"
    );
    let (status, _) = call(
        &app,
        with_token(post_json(&run_uri, &json!({"message": "hello"})), &bob_key),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "foreign agent run must not leak existence"
    );
    assert_eq!(mock.recorded_requests().len(), 4);
}
