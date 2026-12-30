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
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_gateway::skills::{
    ERROR_CODE_SKILL_CONFLICT, SKILLS_PATH, SKILL_INSTRUCTIONS_MAX_BYTES, SKILL_MAX_ENABLED,
};
use chiron_store::{SKILL_NAME_MAX_CHARS, SkillOwner, SqliteStore};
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
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("peer must be a socket address");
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
    let (status, body) = call(
        &app,
        with_token(request("GET", SKILLS_PATH), &alice_token),
    )
    .await;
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
    assert_eq!(body["data"]["enabled"], false, "content update keeps enabled state");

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
    assert_eq!(body["data"]["enabled"], true, "failed patches must not change state");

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
        ("PATCH", format!("{SKILLS_PATH}/{id}"), Some(json!({"name":"Stolen"}))),
        ("PATCH", format!("{SKILLS_PATH}/{id}"), Some(json!({"enabled": false}))),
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
    let (status, body) = call(
        &app,
        with_token(request("GET", SKILLS_PATH), &bob_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "cross-user list must not leak Alice's skill");
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{SKILLS_PATH}?q=Code")),
            &bob_token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "cross-user search must not leak Alice's skill");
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
    let (status, body) = call(
        &app,
        with_token(request("GET", SKILLS_PATH), &reader_token),
    )
    .await;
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
    assert!(store
        .get_skill(&SkillOwner::new(alice_id, 1), &id)
        .expect("store get")
        .is_none());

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
        with_token(
            request("GET", &format!("{SKILLS_PATH}/{extra_id}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["enabled"], false, "a 409 must leave the skill disabled");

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
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{method} {uri}: {response}");
        assert_error(&response, ERROR_CODE_INTERNAL);
    }
}
