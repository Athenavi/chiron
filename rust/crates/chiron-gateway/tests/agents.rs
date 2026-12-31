//! Agents HTTP integration tests over the real router + SQLite store + real turn pipeline.
//!
//! Covers bearer auth, `chat:read` / `chat:write` RBAC, validation, per-user isolation
//! (404 without existence leaks), duplicate-name conflicts, pagination / keyword search,
//! fail-closed behavior without a store or provider, and the real one-shot run path: a real
//! session + user message + turn are persisted, the profile's `instructions` reach the
//! provider as a temporary system message, other users / disabled profiles cannot run, and
//! the temporary system message is not persisted into the message history.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, ProviderMessage, Usage};
use chiron_gateway::agents::{
    AGENT_VISIBILITY_PRIVATE, AGENTS_PATH, AgentOutcome, AgentStore, ERROR_CODE_AGENT_CONFLICT,
};
use chiron_gateway::auth::{AuthUser, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_PROVIDER_UNAVAILABLE, ERROR_CODE_TURN_CONFLICT,
    ERROR_CODE_UNAUTHORIZED, MESSAGE_CONTENT_MAX_BYTES,
};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::{
    AgentOwner, AgentPage, AgentProfile, AgentQuery, AgentUpdate, NewAgent, SqliteStore,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50001";
const PASSWORD: &str = "agents-gateway-password";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-agents-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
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
            serde_json::to_string(body).expect("body must serialize"),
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

async fn call_empty(app: &Router, request: Request<Body>) -> StatusCode {
    app.clone()
        .oneshot(request)
        .await
        .expect("request must not fail")
        .status()
}

async fn login_token(app: &Router, email: &str) -> (String, String) {
    let (status, body) = call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (
        body["data"]["token"]
            .as_str()
            .expect("token must be a string")
            .to_owned(),
        body["data"]["user"]["id"]
            .as_str()
            .expect("user id must be a string")
            .to_owned(),
    )
}

async fn bootstrap_owner_token(app: &Router) -> String {
    let (status, body) = call(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

fn member(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["message"].is_string(), "{body}");
}

fn agent_body(name: &str) -> Value {
    json!({
        "name": name,
        "description": "PR review",
        "instructions": "Focus on error paths",
        "model": "gpt-test",
        "tools": ["read_file"]
    })
}

async fn create_agent(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(
        app,
        with_token(json_request("POST", AGENTS_PATH, body), token),
    )
    .await
}

fn live_app_with_users(label: &str) -> (Router, Arc<SqliteStore>, PathBuf) {
    let dir = temp_dir(label);
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    for (email, role) in [
        ("alice@example.com", "member"),
        ("bob@example.com", "member"),
        ("reader@example.com", "readonly"),
    ] {
        state
            .auth_store()
            .create_user(member(email, role))
            .expect("create user");
    }
    (app_from(state), store, dir)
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
async fn agents_api_requires_auth_enforces_rbac_and_isolates_users() {
    let (app, _store, dir) = live_app_with_users("auth");

    // 401 before any storage access.
    for request in [
        request("GET", AGENTS_PATH),
        request("POST", AGENTS_PATH),
        request("GET", &format!("{AGENTS_PATH}/agent_x")),
        request("PATCH", &format!("{AGENTS_PATH}/agent_x")),
        request("DELETE", &format!("{AGENTS_PATH}/agent_x")),
        request("POST", &format!("{AGENTS_PATH}/agent_x/run")),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }

    let (alice_token, alice_id) = login_token(&app, "alice@example.com").await;
    let (bob_token, _) = login_token(&app, "bob@example.com").await;
    let (reader_token, _) = login_token(&app, "reader@example.com").await;

    // readonly may read but never write.
    let (status, body) = call(&app, with_token(request("GET", AGENTS_PATH), &reader_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for request in [
        with_token(
            json_request("POST", AGENTS_PATH, &agent_body("Nope")),
            &reader_token,
        ),
        with_token(
            json_request(
                "PATCH",
                &format!("{AGENTS_PATH}/agent_x"),
                &json!({"name":"Nope"}),
            ),
            &reader_token,
        ),
        with_token(
            request("DELETE", &format!("{AGENTS_PATH}/agent_x")),
            &reader_token,
        ),
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/agent_x/run"),
                &json!({"message":"hi"}),
            ),
            &reader_token,
        ),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_error(&body, ERROR_CODE_FORBIDDEN);
    }

    // Create trims fields and applies defaults.
    let (status, body) = create_agent(
        &app,
        &alice_token,
        &json!({
            "name": "  Code Reviewer  ",
            "description": "  review PRs  ",
            "instructions": "  be thorough  ",
            "model": " gpt-test ",
            "tools": [" read_file ", "", "read_file"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent_id = body["data"]["id"].as_str().expect("agent id").to_owned();
    assert!(agent_id.starts_with("agent_"));
    assert_eq!(body["data"]["name"], "Code Reviewer");
    assert_eq!(body["data"]["description"], "review PRs");
    assert_eq!(body["data"]["instructions"], "  be thorough  ");
    assert_eq!(body["data"]["model"], "gpt-test");
    assert_eq!(body["data"]["tools"], json!(["read_file"]));
    assert_eq!(body["data"]["visibility"], AGENT_VISIBILITY_PRIVATE);
    assert_eq!(body["data"]["enabled"], true);

    // Duplicate name in one scope → 409; same name in another user allowed.
    let (status, body) = create_agent(&app, &alice_token, &agent_body("code reviewer")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_AGENT_CONFLICT);
    let (status, body) = create_agent(&app, &bob_token, &agent_body("Code Reviewer")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_agent_id = body["data"]["id"]
        .as_str()
        .expect("bob agent id")
        .to_owned();

    // Shared name across users: unique constraint is (tenant, user, name_key), not global.
    assert_ne!(agent_id, bob_agent_id);
    let (status, body) = create_agent(&app, &alice_token, &agent_body("Alice")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_second = body["data"]["id"].as_str().expect("second id").to_owned();

    // Validation: bad bodies / values → 400 and no row is created.
    for bad in [
        json!({"name": "", "instructions": "x"}),
        json!({"name": "x", "instructions": "   "}),
        json!({"name": "x", "instructions": "x", "visibility": "public"}),
        json!({"name": "x", "instructions": "x", "unknown": true}),
        json!({"instructions": "x"}),
        json!({"name": "x", "instructions": 42}),
    ] {
        let (status, body) = create_agent(&app, &alice_token, &bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let too_many_tools: Vec<String> = (0..33).map(|i| format!("t{i}")).collect();
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                AGENTS_PATH,
                &json!({"name":"x","instructions":"y","tools": too_many_tools}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // List/search/pagination, scoped to the current user.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}?q=reviewer&limit=1&offset=0")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"][0]["name"], "Code Reviewer");
    assert!(body["data"]["total"].as_u64().expect("total") >= 1);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}?enabled=maybe")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    for query in ["limit=0", "limit=101", "offset=-1", "limit=x"] {
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{AGENTS_PATH}?{query}")),
                &alice_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    // Bob's list never includes alice's agents.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}?limit=100")),
            &bob_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bob_items = body["data"]["items"].as_array().expect("items");
    assert!(bob_items.iter().all(|item| item["name"] != "Alice"));
    assert_eq!(bob_items.len(), 1);

    // Read / partial update / disable.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}/{agent_id}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], agent_id);

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{AGENTS_PATH}/{agent_id}"),
                &json!({"description":"", "model": null, "enabled": false, "tools": ["grep"]}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["description"], "");
    assert!(body["data"]["model"].is_null());
    assert_eq!(body["data"]["enabled"], false);
    assert_eq!(body["data"]["tools"], json!(["grep"]));
    assert_eq!(body["data"]["name"], "Code Reviewer");

    // Empty / invalid updates → 400.
    for bad in [
        json!({}),
        json!({"unknown": true}),
        json!({"name": "   "}),
        json!({"visibility": "public"}),
        json!({"visibility": "team"}),
        json!({"enabled": "yes"}),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("PATCH", &format!("{AGENTS_PATH}/{agent_id}"), &bad),
                &alice_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
    }

    // Cross-user access: unknown vs foreign ids both 404 (no existence leak).
    let foreign = "agent_does_not_exist";
    for target in [&agent_id, foreign] {
        for request in [
            with_token(
                request("GET", &format!("{AGENTS_PATH}/{target}")),
                &bob_token,
            ),
            with_token(
                json_request(
                    "PATCH",
                    &format!("{AGENTS_PATH}/{target}"),
                    &json!({"name":"Stolen"}),
                ),
                &bob_token,
            ),
            with_token(
                request("DELETE", &format!("{AGENTS_PATH}/{target}")),
                &bob_token,
            ),
            with_token(
                json_request(
                    "POST",
                    &format!("{AGENTS_PATH}/{target}/run"),
                    &json!({"message":"hi"}),
                ),
                &bob_token,
            ),
        ] {
            let (status, body) = call(&app, request).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_error(&body, ERROR_CODE_NOT_FOUND);
        }
    }
    // Alice's row is unchanged by bob's attempts.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}/{agent_id}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Code Reviewer");

    // Delete own agent → 204, repeated → 404.
    let status = call_empty(
        &app,
        with_token(
            request("DELETE", &format!("{AGENTS_PATH}/{alice_second}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{AGENTS_PATH}/{alice_second}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Persistence: a fresh state on the same SQLite file still sees the row scoped to alice.
    let reopened = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("reopen"));
    let owner = AgentOwner::new(alice_id, 1);
    assert!(
        reopened
            .get_agent(&owner, &agent_id)
            .expect("get reopened")
            .is_some()
    );
    assert!(
        reopened
            .get_agent(&AgentOwner::new("bob", 1), &agent_id)
            .expect("foreign get")
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn routes_fail_closed_without_an_agent_store() {
    // Default AppState has an in-memory auth store but no agent store: after authenticating,
    // every agents route must return 500 instead of an empty page or a fabricated success.
    let app = app_from(AppState::default());
    let token = bootstrap_owner_token(&app).await;

    for (method, uri, body) in [
        ("GET", AGENTS_PATH.to_owned(), None),
        (
            "POST",
            AGENTS_PATH.to_owned(),
            Some(json!({"name":"x","instructions":"y"})),
        ),
        ("GET", format!("{AGENTS_PATH}/agent_x"), None),
        (
            "PATCH",
            format!("{AGENTS_PATH}/agent_x"),
            Some(json!({"name":"y"})),
        ),
        ("DELETE", format!("{AGENTS_PATH}/agent_x"), None),
        (
            "POST",
            format!("{AGENTS_PATH}/agent_x/run"),
            Some(json!({"message":"hi"})),
        ),
    ] {
        let request = match body {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, response) = call(&app, with_token(request, &token)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
        assert_error(&response, ERROR_CODE_INTERNAL);
    }
}

struct FailingAgentStore;

impl AgentStore for FailingAgentStore {
    fn try_list_agents(&self, _user: &AuthUser, _query: &AgentQuery) -> AgentOutcome<AgentPage> {
        AgentOutcome::Unavailable
    }
    fn try_create_agent(&self, _user: &AuthUser, _new: NewAgent) -> AgentOutcome<AgentProfile> {
        AgentOutcome::Unavailable
    }
    fn try_get_agent(&self, _user: &AuthUser, _id: &str) -> AgentOutcome<AgentProfile> {
        AgentOutcome::Unavailable
    }
    fn try_update_agent(
        &self,
        _user: &AuthUser,
        _id: &str,
        _update: AgentUpdate,
    ) -> AgentOutcome<AgentProfile> {
        AgentOutcome::Unavailable
    }
    fn try_delete_agent(&self, _user: &AuthUser, _id: &str) -> AgentOutcome<()> {
        AgentOutcome::Unavailable
    }
}

#[tokio::test]
async fn unavailable_agent_store_returns_500_not_an_empty_page() {
    let dir = temp_dir("store-failure");
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let state = AppState::with_sqlite_store(Default::default(), store)
        .with_agents_store(Arc::new(FailingAgentStore));
    state
        .auth_store()
        .create_user(member("alice@example.com", "member"))
        .expect("create user");
    let app = app_from(state);
    let (token, _) = login_token(&app, "alice@example.com").await;

    let (status, body) = call(&app, with_token(request("GET", AGENTS_PATH), &token)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);

    // Run must fail closed before creating a session or calling a provider.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/agent_x/run"),
                &json!({"message":"hi"}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn profile_run_is_real_scoped_one_shot_and_respects_enabled() {
    let dir = temp_dir("run");
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let mock = Arc::new(MockProvider::new(vec![
        text_step("first profile reply"),
        text_step("plain chat reply"),
        text_step("bob must not consume this"),
    ]));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store))
        .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
    for (email, role) in [
        ("alice@example.com", "member"),
        ("bob@example.com", "member"),
    ] {
        state
            .auth_store()
            .create_user(member(email, role))
            .expect("create user");
    }
    let app = app_from(state);
    let (alice_token, _alice_id) = login_token(&app, "alice@example.com").await;
    let (bob_token, _) = login_token(&app, "bob@example.com").await;

    // Alice creates a real profile whose model matches the injected fallback provider.
    let instructions = "PROFILE-INSTRUCTIONS-9f3a: answer in one short sentence.";
    let (status, body) = create_agent(
        &app,
        &alice_token,
        &json!({
            "name": "Short Answerer",
            "description": "terse",
            "instructions": instructions,
            "model": "mock-model",
            "tools": ["read_file", "grep"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent_id = body["data"]["id"].as_str().expect("id").to_owned();

    // Run: needs chat:write; readonly is rejected.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message":"hello profile"}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["agentId"], agent_id);
    assert_eq!(body["data"]["agentName"], "Short Answerer");
    let session_id = body["data"]["sessionId"]
        .as_str()
        .expect("session id")
        .to_owned();
    assert!(session_id.starts_with("sess_"));
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    assert_eq!(
        body["data"]["turn"]["messages"][0]["content"],
        "first profile reply"
    );

    // The provider really received the profile instructions first, then the user message.
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1, "exactly one provider call for the run");
    let first = &requests[0].messages;
    assert!(
        matches!(&first[0], ProviderMessage::System(text) if text == instructions),
        "profile instructions must be the first system message: {first:?}"
    );
    assert!(
        first.iter().any(
            |message| matches!(message, ProviderMessage::User(text) if text == "hello profile")
        ),
        "run user message must reach the provider: {first:?}"
    );
    // Saved tools name tools that are not registered in this app: the whitelist exposes none.
    assert!(
        requests[0].tools.is_empty(),
        "an unregistered profile tool whitelist must expose no tools: {:?}",
        requests[0].tools
    );

    // Session and messages are real and persisted for the owner: user + assistant, no system.
    let (status, messages) = call(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{session_id}/messages")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{messages}");
    let items = messages["data"]["items"].as_array().expect("messages");
    assert_eq!(items.len(), 2, "{messages}");
    assert_eq!(items[0]["role"], "user");
    assert_eq!(items[0]["content"], "hello profile");
    assert_eq!(items[1]["role"], "assistant");
    assert_eq!(items[1]["content"], "first profile reply");
    assert!(
        items.iter().all(|item| item["role"] != "system"),
        "profile instructions must never be persisted as a message"
    );
    // The session is listed for alice and titled after the profile.
    let (status, sessions) = call(
        &app,
        with_token(
            request("GET", "/v1/sessions?limit=100&offset=0"),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    assert!(
        sessions["data"]["items"]
            .as_array()
            .expect("sessions")
            .iter()
            .any(|session| session["id"] == session_id && session["title"] == "Short Answerer"),
        "{sessions}"
    );

    // The profile binding is one-shot: a plain Chat turn on that session has no profile system
    // message (only the persisted user + assistant history).
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    assert!(
        second
            .iter()
            .all(|message| !matches!(message, ProviderMessage::System(_))),
        "plain Chat turns must not receive profile instructions: {second:?}"
    );

    // Bob cannot run alice's profile: 404 and no provider call.
    let calls_before = mock.recorded_requests().len();
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message":"steal"}),
            ),
            &bob_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    assert_eq!(mock.recorded_requests().len(), calls_before);

    // Disabled profile (own): 409 agent_disabled and no provider call / no new session.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{AGENTS_PATH}/{agent_id}"),
                &json!({"enabled": false}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false);
    let (status, sessions_before) = call(
        &app,
        with_token(
            request("GET", "/v1/sessions?limit=100&offset=0"),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions_before}");
    let sessions_before = sessions_before["data"]["total"].as_u64().expect("total");

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message":"should not run"}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, chiron_gateway::agents::ERROR_CODE_AGENT_DISABLED);
    assert_eq!(mock.recorded_requests().len(), calls_before);
    let (status, sessions_after) = call(
        &app,
        with_token(
            request("GET", "/v1/sessions?limit=100&offset=0"),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions_after}");
    assert_eq!(
        sessions_after["data"]["total"].as_u64().expect("total"),
        sessions_before,
        "a disabled profile run must not create a session"
    );

    // Invalid run requests are rejected before any provider call.
    for bad in [
        json!({}),
        json!({"message": ""}),
        json!({"message": "   "}),
        json!({"message": "hi", "extra": true}),
        json!({"message": "x".repeat(MESSAGE_CONTENT_MAX_BYTES + 1)}),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("POST", &format!("{AGENTS_PATH}/{agent_id}/run"), &bad),
                &alice_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} → {body}");
    }
    assert_eq!(mock.recorded_requests().len(), calls_before);

    // Unknown profile → 404 without provider call.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/agent_missing/run"),
                &json!({"message":"hi"}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    assert_eq!(mock.recorded_requests().len(), calls_before);

    // Turn conflict surface: we cannot easily force one on a freshly created session here,
    // but the constant used for that branch must be the existing turn_conflict code.
    assert_eq!(ERROR_CODE_TURN_CONFLICT, "turn_conflict");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn run_without_a_provider_returns_503_and_creates_no_session() {
    let (app, _store, dir) = live_app_with_users("no-provider");
    let (alice_token, _) = login_token(&app, "alice@example.com").await;

    let (status, body) = create_agent(&app, &alice_token, &agent_body("No Provider")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent_id = body["data"]["id"].as_str().expect("id").to_owned();

    let (status, sessions) = call(
        &app,
        with_token(
            request("GET", "/v1/sessions?limit=100&offset=0"),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    let before = sessions["data"]["total"].as_u64().expect("total");

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message":"hello"}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_PROVIDER_UNAVAILABLE);

    let (status, sessions) = call(
        &app,
        with_token(
            request("GET", "/v1/sessions?limit=100&offset=0"),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    assert_eq!(
        sessions["data"]["total"].as_u64().expect("total"),
        before,
        "503 must not create an orphan session"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn profile_run_with_an_unmatched_model_fails_without_a_session_or_provider_call() {
    let dir = temp_dir("model-missing");
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let mock = Arc::new(MockProvider::new(vec![text_step(
        "model matched after patch",
    )]));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store))
        .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
    state
        .auth_store()
        .create_user(member("alice@example.com", "member"))
        .expect("create user");
    let app = app_from(state);
    let (token, _) = login_token(&app, "alice@example.com").await;

    let (status, body) = create_agent(
        &app,
        &token,
        &json!({
            "name": "Missing Model",
            "instructions": "be brief",
            "model": "missing-model",
            "tools": ["read_file"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let agent_id = body["data"]["id"].as_str().expect("agent id").to_owned();

    let sessions_before = {
        let (status, body) = call(
            &app,
            with_token(request("GET", "/v1/sessions?limit=100&offset=0"), &token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"]["total"].as_u64().expect("total")
    };

    // A model with no matching provider must fail before a session or provider call exists.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message": "hello"}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_PROVIDER_UNAVAILABLE);
    assert!(mock.recorded_requests().is_empty());
    let (status, sessions) = call(
        &app,
        with_token(request("GET", "/v1/sessions?limit=100&offset=0"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sessions}");
    assert_eq!(
        sessions["data"]["total"].as_u64().expect("total"),
        sessions_before,
        "an unmatched model must not create an orphan session"
    );

    // Pointing the same profile at the provider's configured model makes the run succeed.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{AGENTS_PATH}/{agent_id}"),
                &json!({"model": "mock-model"}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["model"], "mock-model");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{AGENTS_PATH}/{agent_id}/run"),
                &json!({"message": "hello"}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["turn"]["status"], "completed", "{body}");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::User(text) if text == "hello"))
    );

    let _ = std::fs::remove_dir_all(&dir);
}
