//! Skills HTTP integration tests over the real router + SQLite store.
//!
//! Covers bearer authentication, `chat:read` / `chat:write` RBAC, request validation, per-user
//! isolation (404 without existence leaks), duplicate names / enabled limit conflicts (409),
//! pagination, keyword search, error semantics, persistence, and fail-closed behavior when no
//! skill store is injected. No external network or real user data is touched; every database
//! lives in a temporary directory.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, ProviderMessage, Usage};
use chiron_gateway::AgentService;
use chiron_gateway::AppState;
use chiron_gateway::auth::{AuthUser, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_gateway::skills::{
    ERROR_CODE_SKILL_CONFLICT, SKILL_INSTRUCTIONS_MAX_BYTES, SKILL_MAX_ENABLED, SKILLS_PATH,
    SkillOutcome, SkillStore,
};
use chiron_store::{
    NewSkill, SKILL_NAME_MAX_CHARS, SessionScope, Skill as StoreSkill, SkillOwner, SkillPage,
    SkillQuery, SkillUpdate, SqliteStore,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50001";
const PASSWORD: &str = "skills-gateway-password";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-skills-{label}-{}-{nanos}",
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

fn skill_body(name: &str) -> Value {
    json!({
        "name": name,
        "description": "PR review",
        "instructions": "Focus on error paths",
        "tags": ["rust"]
    })
}

async fn create(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(
        app,
        with_token(json_request("POST", SKILLS_PATH, body), token),
    )
    .await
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

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": title })),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) {
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": content }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn run_turn_ok(app: &Router, token: &str, session_id: &str) -> Value {
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true, "{body}");
    body["data"].clone()
}

fn live_app() -> (Router, Arc<SqliteStore>, PathBuf) {
    let dir = temp_dir("live");
    let path = dir.join("store.sqlite3");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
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

#[tokio::test]
async fn skills_api_requires_auth_enforces_rbac_and_isolates_users() {
    let (app, store, dir) = live_app();

    // No token / malformed token are rejected before any storage access.
    for unauthorized in [
        request("GET", SKILLS_PATH),
        request("POST", SKILLS_PATH),
        request("GET", &format!("{SKILLS_PATH}/skill_x")),
    ] {
        let (status, body) = call(&app, unauthorized).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", SKILLS_PATH), "not-a-valid-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, ERROR_CODE_UNAUTHORIZED);

    let (alice_token, alice_id) = login_token(&app, "alice@example.com").await;
    let (bob_token, _) = login_token(&app, "bob@example.com").await;
    let (reader_token, _) = login_token(&app, "reader@example.com").await;

    // Create: starts disabled, records the real manual source, and returns the stored record.
    let (status, body) = create(&app, &alice_token, &skill_body("Review")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created = &body["data"];
    let id = created["id"].as_str().expect("id").to_owned();
    assert!(id.starts_with("skill_"), "{body}");
    assert_eq!(created["name"], "Review");
    assert_eq!(created["description"], "PR review");
    assert_eq!(created["instructions"], "Focus on error paths");
    assert_eq!(created["tags"], json!(["rust"]));
    assert_eq!(created["source"], "manual");
    assert_eq!(created["enabled"], false);
    assert_eq!(created["createdAt"], created["updatedAt"]);

    // Unknown / client-controlled fields (enabled, source, id) are rejected by the body schema.
    for extra in [
        json!({"name":"X","instructions":"y","enabled":true}),
        json!({"name":"X","instructions":"y","source":"market"}),
        json!({"name":"X","instructions":"y","id":"skill_custom"}),
        json!({"name":"X","instructions":"y","tags":"not-an-array"}),
    ] {
        let (status, body) = create(&app, &alice_token, &extra).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    assert_eq!(
        store
            .list_skills(
                &SkillOwner::new(alice_id.clone(), 1),
                &chiron_store::SkillQuery::new()
            )
            .expect("list store")
            .total,
        1,
        "rejected creates must not write rows"
    );

    // Duplicate names (case-insensitive, same user + tenant) are a real 409 and do not overwrite.
    let (status, body) = create(&app, &alice_token, &skill_body("review")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_SKILL_CONFLICT);
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}/{id}")), &alice_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["instructions"], "Focus on error paths");
    let (status, body) = call(&app, with_token(request("GET", SKILLS_PATH), &alice_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);

    // Input limits are enforced before writing.
    let long_name = "n".repeat(SKILL_NAME_MAX_CHARS + 1);
    let long_instructions = "i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES + 1);
    for (name, instructions) in [
        ("   ".to_owned(), "y".to_owned()),
        (long_name, "y".to_owned()),
        ("Valid".to_owned(), long_instructions),
        ("Valid".to_owned(), "a\0b".to_owned()),
    ] {
        let (status, body) = create(
            &app,
            &alice_token,
            &json!({"name": name, "instructions": instructions}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    assert_eq!(
        store
            .list_skills(
                &SkillOwner::new(alice_id.clone(), 1),
                &chiron_store::SkillQuery::new()
            )
            .expect("list store")
            .total,
        1
    );

    // Query validation is real: pagination bounds, enabled values and query length.
    for query in [
        "limit=0",
        "limit=101",
        "offset=-1",
        "enabled=maybe",
        "enabled=",
    ] {
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{SKILLS_PATH}?{query}")),
                &alice_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let long_query = "q".repeat(201);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?q={long_query}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);

    // Search and enabled-state filters are real.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?q=error+paths")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], id);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?q=no-such-term")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?enabled=true")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);

    // PATCH: content update, then enable-only update. Mixed or empty PATCH bodies are rejected.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{id}"),
                &json!({"name":"Code Review","description":"","tags":[]}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Code Review");
    assert_eq!(body["data"]["description"], "");
    assert_eq!(body["data"]["tags"], json!([]));
    assert_eq!(
        body["data"]["enabled"], false,
        "content update keeps enabled state"
    );

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{id}"),
                &json!({"enabled": true}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], true);

    for invalid in [
        json!({}),
        json!({"enabled": true, "name": "Mixed"}),
        json!({"enabled": true, "description": "Mixed"}),
        json!({"name": ""}),
        json!({"unknown": 1}),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("PATCH", &format!("{SKILLS_PATH}/{id}"), &invalid),
                &alice_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}/{id}")), &alice_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Code Review");
    assert_eq!(
        body["data"]["enabled"], true,
        "failed patches must not change state"
    );

    // Persistence: the same enabled row is visible through the underlying store (real SQLite).
    let persisted = store
        .get_skill(&SkillOwner::new(alice_id.clone(), 1), &id)
        .expect("store get")
        .expect("skill exists");
    assert_eq!(persisted.name, "Code Review");
    assert!(persisted.enabled);
    assert_eq!(persisted.source, "manual");

    // Another user cannot see, read, update, toggle or delete Alice's skill.
    for (method, uri, body) in [
        ("GET", format!("{SKILLS_PATH}/{id}"), None),
        (
            "PATCH",
            format!("{SKILLS_PATH}/{id}"),
            Some(json!({"name":"Stolen"})),
        ),
        (
            "PATCH",
            format!("{SKILLS_PATH}/{id}"),
            Some(json!({"enabled": false})),
        ),
        ("DELETE", format!("{SKILLS_PATH}/{id}"), None),
    ] {
        let request = match body {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, response) = call(&app, with_token(request, &bob_token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {response}");
        assert_error(&response, ERROR_CODE_NOT_FOUND);
    }
    let (status, body) = call(&app, with_token(request("GET", SKILLS_PATH), &bob_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "cross-user list must not leak Alice's skill"
    );
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}?q=Code")), &bob_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "cross-user search must not leak Alice's skill"
    );
    // Alice's row is untouched by the 404 attempts.
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}/{id}")), &alice_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Code Review");
    assert_eq!(body["data"]["enabled"], true);

    // Readonly may list but cannot write. Unknown ids are 404 (not 403).
    let (status, body) = call(&app, with_token(request("GET", SKILLS_PATH), &reader_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let reader_forbidden = [
        (
            "POST",
            SKILLS_PATH.to_owned(),
            Some(skill_body("Readonly wrote this")),
        ),
        (
            "PATCH",
            format!("{SKILLS_PATH}/{id}"),
            Some(json!({"name":"Readonly"})),
        ),
        (
            "PATCH",
            format!("{SKILLS_PATH}/{id}"),
            Some(json!({"enabled": false})),
        ),
        ("DELETE", format!("{SKILLS_PATH}/{id}"), None),
    ];
    for (method, uri, body) in reader_forbidden {
        let request = match body {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, response) = call(&app, with_token(request, &reader_token)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {response}");
        assert_error(&response, ERROR_CODE_FORBIDDEN);
    }

    // Unknown ids on valid writes are 404, not 400 or 500.
    for (method, uri, body) in [
        (
            "PATCH",
            format!("{SKILLS_PATH}/skill_missing"),
            Some(json!({"name":"Nope"})),
        ),
        (
            "PATCH",
            format!("{SKILLS_PATH}/skill_missing"),
            Some(json!({"enabled": true})),
        ),
        ("DELETE", format!("{SKILLS_PATH}/skill_missing"), None),
    ] {
        let request = match body {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, response) = call(&app, with_token(request, &alice_token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {response}");
        assert_error(&response, ERROR_CODE_NOT_FOUND);
    }

    // Delete is real: 204, then 404, and the row is gone from SQLite.
    let status = call_empty(
        &app,
        with_token(
            request("DELETE", &format!("{SKILLS_PATH}/{id}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}/{id}")), &alice_token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    let status = call_empty(
        &app,
        with_token(
            request("DELETE", &format!("{SKILLS_PATH}/{id}")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        store
            .get_skill(&SkillOwner::new(alice_id, 1), &id)
            .expect("store get")
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn enabling_more_than_the_limit_is_a_conflict_and_keeps_state() {
    let (app, _store, dir) = live_app();
    let (token, _) = login_token(&app, "alice@example.com").await;

    let mut ids = Vec::new();
    for index in 0..SKILL_MAX_ENABLED {
        let (status, body) = create(
            &app,
            &token,
            &json!({"name": format!("Skill {index}"), "instructions": "instructions"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["data"]["id"].as_str().expect("id").to_owned();
        let (status, body) = call(
            &app,
            with_token(
                json_request(
                    "PATCH",
                    &format!("{SKILLS_PATH}/{id}"),
                    &json!({"enabled": true}),
                ),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["enabled"], true);
        ids.push(id);
    }

    let (status, body) = create(
        &app,
        &token,
        &json!({"name": "One too many", "instructions": "instructions"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let extra_id = body["data"]["id"].as_str().expect("id").to_owned();

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{extra_id}"),
                &json!({"enabled": true}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_SKILL_CONFLICT);
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{SKILLS_PATH}/{extra_id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["enabled"], false,
        "a 409 must leave the skill disabled"
    );

    // Freeing a slot allows enabling the pending skill; repeated enable is idempotent.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{}", ids[0]),
                &json!({"enabled": false}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false);
    for _ in 0..2 {
        let (status, body) = call(
            &app,
            with_token(
                json_request(
                    "PATCH",
                    &format!("{SKILLS_PATH}/{extra_id}"),
                    &json!({"enabled": true}),
                ),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["enabled"], true);
    }
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?enabled=true")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], SKILL_MAX_ENABLED);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn routes_fail_closed_without_a_skill_store() {
    // Default AppState has an in-memory auth store but no skill store: after authenticating,
    // every skills route must return 500 instead of an empty page or a fabricated success.
    let app = app_from(AppState::default());
    let token = bootstrap_owner_token(&app).await;

    for (method, uri, body) in [
        ("GET", SKILLS_PATH.to_owned(), None),
        (
            "POST",
            SKILLS_PATH.to_owned(),
            Some(json!({"name":"x","instructions":"y"})),
        ),
        ("GET", format!("{SKILLS_PATH}/skill_x"), None),
        (
            "PATCH",
            format!("{SKILLS_PATH}/skill_x"),
            Some(json!({"name":"y"})),
        ),
        (
            "PATCH",
            format!("{SKILLS_PATH}/skill_x"),
            Some(json!({"enabled": true})),
        ),
        ("DELETE", format!("{SKILLS_PATH}/skill_x"), None),
    ] {
        let request = match body {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, response) = call(&app, with_token(request, &token)).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {uri}: {response}"
        );
        assert_error(&response, ERROR_CODE_INTERNAL);
    }
}

// ---------------------------------------------------------------------------------------------
// Real engine turn integration: enabled skills enter the provider context, disabled skills do
// not, and one user's skills never reach another user's turn. No network; only MockProvider.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn enabled_skills_enter_next_turn_context_only_for_their_owner() {
    let dir = temp_dir("turn-context");
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let mock = Arc::new(MockProvider::new(vec![
        text_step("alice reply 1"),
        text_step("alice reply 2"),
        text_step("bob reply"),
        text_step("alice reply 3"),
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
    let (alice_token, alice_id) = login_token(&app, "alice@example.com").await;
    let (bob_token, _) = login_token(&app, "bob@example.com").await;

    // Both users create a real skill through the HTTP API. They start disabled.
    let (status, body) = create(
        &app,
        &alice_token,
        &json!({
            "name": "Alice skill",
            "description": "Only Alice",
            "instructions": "ALICE-ONLY-SKILL: always answer in haiku."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_skill_id = body["data"]["id"].as_str().expect("id").to_owned();
    let (status, body) = create(
        &app,
        &bob_token,
        &json!({
            "name": "Bob skill",
            "instructions": "BOB-ONLY-SKILL: always answer in French."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_skill_id = body["data"]["id"].as_str().expect("id").to_owned();

    // Only Bob's skill is enabled at first.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{bob_skill_id}"),
                &json!({"enabled": true}),
            ),
            &bob_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], true);

    let alice_session = create_session(&app, &alice_token, "alice session").await;
    let bob_session = create_session(&app, &bob_token, "bob session").await;

    // Turn 1 (Alice, her skill disabled): no System message is injected.
    append_user_message(&app, &alice_token, &alice_session, "alice question one").await;
    let first = run_turn_ok(&app, &alice_token, &alice_session).await;
    assert_eq!(first["status"], "completed");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![ProviderMessage::User("alice question one".to_owned())],
        "a disabled skill must not enter the provider request"
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .all(|message| !matches!(message, ProviderMessage::System(_)))
    );

    // Turn 2 (Alice, skill enabled): a single transient System context is prepended.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{alice_skill_id}"),
                &json!({"enabled": true}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    append_user_message(&app, &alice_token, &alice_session, "alice question two").await;
    let second = run_turn_ok(&app, &alice_token, &alice_session).await;
    assert_eq!(second["status"], "completed");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 2);
    let context = match requests[1].messages.first() {
        Some(ProviderMessage::System(context)) => context.clone(),
        other => panic!("expected a leading System context, got {other:?}"),
    };
    assert!(context.contains("Alice skill"), "{context}");
    assert!(context.contains("ALICE-ONLY-SKILL"), "{context}");
    assert_eq!(context.matches("ALICE-ONLY-SKILL").count(), 1, "{context}");
    assert!(!context.contains("BOB-ONLY-SKILL"), "{context}");
    assert_eq!(
        requests[1].messages[1..].to_vec(),
        vec![
            ProviderMessage::User("alice question one".to_owned()),
            ProviderMessage::Assistant {
                content: "alice reply 1".to_owned(),
                tool_calls: Vec::new(),
            },
            ProviderMessage::User("alice question two".to_owned()),
        ],
        "only the transient System context is added; persisted history is unchanged"
    );

    // The context is not returned as a new message and is not persisted in message history.
    let returned = second["messages"].as_array().expect("messages");
    assert_eq!(returned.len(), 1, "{second}");
    assert_eq!(returned[0]["role"], "assistant");
    assert_eq!(returned[0]["content"], "alice reply 2");
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("/v1/sessions/{alice_session}/messages")),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 4, "{body}");
    assert!(
        items.iter().all(|message| message["role"] != "system"),
        "the injected skill context must never be stored as a system message: {body}"
    );
    assert!(
        items.iter().all(|message| {
            !message["content"]
                .as_str()
                .unwrap_or("")
                .contains("ALICE-ONLY-SKILL")
        }),
        "skill instructions must not appear in persisted history: {body}"
    );

    // Bob's enabled skill is injected for Bob, and Alice's enabled skill never leaks to him.
    append_user_message(&app, &bob_token, &bob_session, "bob question").await;
    let bob_turn = run_turn_ok(&app, &bob_token, &bob_session).await;
    assert_eq!(bob_turn["status"], "completed");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 3);
    let bob_context = match requests[2].messages.first() {
        Some(ProviderMessage::System(context)) => context.clone(),
        other => panic!("expected Bob's System context, got {other:?}"),
    };
    assert!(bob_context.contains("Bob skill"), "{bob_context}");
    assert!(bob_context.contains("BOB-ONLY-SKILL"), "{bob_context}");
    assert!(!bob_context.contains("ALICE-ONLY-SKILL"), "{bob_context}");
    assert_eq!(requests[2].messages.len(), 2, "system + bob's user message");

    // Disabling Alice's skill removes it from her next turn's provider request.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{SKILLS_PATH}/{alice_skill_id}"),
                &json!({"enabled": false}),
            ),
            &alice_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false);
    append_user_message(&app, &alice_token, &alice_session, "alice question three").await;
    let third = run_turn_ok(&app, &alice_token, &alice_session).await;
    assert_eq!(third["status"], "completed");
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .messages
            .iter()
            .all(|message| !matches!(message, ProviderMessage::System(_))),
        "disabled skill must disappear from the next turn: {:?}",
        requests[3].messages
    );

    // The stored turns are all terminal (no running turn was left behind by the injection path).
    let scope = SessionScope::new(alice_id, 1);
    let turns = store.list_turns_for(&scope, &alice_session).expect("turns");
    assert_eq!(turns.len(), 3);
    assert!(
        turns
            .iter()
            .all(|turn| turn.status != chiron_store::TurnStatus::Running)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A store whose every operation is unavailable, to prove the turn path fails closed.
struct FailingSkillStore;

impl SkillStore for FailingSkillStore {
    fn try_list_skills(&self, _user: &AuthUser, _query: &SkillQuery) -> SkillOutcome<SkillPage> {
        SkillOutcome::Unavailable
    }

    fn try_create_skill(&self, _user: &AuthUser, _new: NewSkill) -> SkillOutcome<StoreSkill> {
        SkillOutcome::Unavailable
    }

    fn try_get_skill(&self, _user: &AuthUser, _id: &str) -> SkillOutcome<StoreSkill> {
        SkillOutcome::Unavailable
    }

    fn try_update_skill(
        &self,
        _user: &AuthUser,
        _id: &str,
        _update: SkillUpdate,
    ) -> SkillOutcome<StoreSkill> {
        SkillOutcome::Unavailable
    }

    fn try_set_skill_enabled(
        &self,
        _user: &AuthUser,
        _id: &str,
        _enabled: bool,
    ) -> SkillOutcome<StoreSkill> {
        SkillOutcome::Unavailable
    }

    fn try_delete_skill(&self, _user: &AuthUser, _id: &str) -> SkillOutcome<()> {
        SkillOutcome::Unavailable
    }

    fn try_skill_context_for_turn(&self, _user: &AuthUser) -> SkillOutcome<Option<String>> {
        SkillOutcome::Unavailable
    }
}

#[tokio::test]
async fn failing_skill_context_fails_closed_before_calling_provider_or_creating_a_turn() {
    let dir = temp_dir("turn-fail-closed");
    let store = Arc::new(SqliteStore::open(dir.join("store.sqlite3")).expect("open store"));
    let mock = Arc::new(MockProvider::new(vec![text_step("must not be called")]));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store))
        .with_agent(AgentService::new(mock.clone()))
        .with_skills_store(Arc::new(FailingSkillStore));
    state
        .auth_store()
        .create_user(member("alice@example.com", "member"))
        .expect("create user");
    let app = app_from(state);
    let (token, user_id) = login_token(&app, "alice@example.com").await;
    let session_id = create_session(&app, &token, "fail closed").await;
    append_user_message(&app, &token, &session_id, "hello").await;

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    assert!(
        mock.recorded_requests().is_empty(),
        "the provider must not be called when skill context cannot be loaded"
    );
    let scope = SessionScope::new(user_id, 1);
    assert!(
        store
            .list_turns_for(&scope, &session_id)
            .expect("turns")
            .is_empty(),
        "a failed skill context load must not leave a running turn behind"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
