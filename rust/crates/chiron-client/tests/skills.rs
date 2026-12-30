#![cfg(not(target_arch = "wasm32"))]

//! Skills client coverage: URL/body planning, DTO parsing, 400/401/403/404/409/500 mapping,
//! 401 token clearing, local rejection of invalid updates, and a real SQLite + gateway + client
//! round trip (CRUD, enable / disable, keyword filter, isolation, RBAC and persistence).
//!
//! The wasm transport is compiled for wasm32 and shares every endpoint, body and parser with
//! the native transport through `chiron-client::protocol`; these tests run on native only.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, CreateSkillRequest, HttpChironClient, Skill,
    SkillPage, SkillQuery, UpdateSkillRequest,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_store::SqliteStore;
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_skills_token_0123456789";
const PASSWORD: &str = "skills-client-password";

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_json(email: &str, role: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Owner",
        "role": role,
        "tenant_id": 1,
        "password_set": true,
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

fn skill_json(id: &str, name: &str, enabled: bool) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "PR review",
        "instructions": "Focus on error paths",
        "source": "manual",
        "tags": ["rust"],
        "enabled": enabled,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_001_i64
    })
}

fn skill(id: &str, name: &str, enabled: bool) -> Skill {
    Skill {
        id: id.to_owned(),
        name: name.to_owned(),
        description: "PR review".to_owned(),
        instructions: "Focus on error paths".to_owned(),
        source: "manual".to_owned(),
        tags: vec!["rust".to_owned()],
        enabled,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_001,
    }
}

fn assert_http_status(error: ClientError, expected: u16, code: Option<&str>) {
    match error {
        ClientError::HttpStatus {
            status,
            code: actual,
            ..
        } => {
            assert_eq!(status, expected);
            if let Some(code) = code {
                assert_eq!(actual.as_deref(), Some(code));
            }
        }
        other => panic!("expected HTTP {expected}, got {other:?}"),
    }
}

#[tokio::test]
async fn skills_build_urls_bodies_and_parse_round_trip_payloads() {
    let page = json!({
        "items": [skill_json("skill_1", "Review", false)],
        "total": 3,
        "limit": 5,
        "offset": 10
    });
    let created = skill_json("skill_1", "Review", false);
    let updated = skill_json("skill_1", "Review", false);
    let enabled = skill_json("skill_1", "Review", true);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, envelope(page)),
        StubResponse::json(201, envelope(created)),
        StubResponse::json(200, envelope(updated.clone())),
        StubResponse::json(200, envelope(updated)),
        StubResponse::json(200, envelope(enabled)),
        StubResponse::empty(204),
        StubResponse::json(404, error_body("not_found", "not found")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    let query = SkillQuery::new()
        .with_search("review plan")
        .with_enabled(true)
        .with_pagination(5, 10);
    let listed = client.list_skills(&query).await.expect("list skills");
    assert_eq!(
        listed,
        SkillPage {
            items: vec![skill("skill_1", "Review", false)],
            total: 3,
            limit: 5,
            offset: 10,
        }
    );

    let request = CreateSkillRequest::new("Review", "Focus on error paths")
        .with_description("PR review")
        .with_tags(["rust"]);
    let created_back = client.create_skill(&request).await.expect("create skill");
    assert_eq!(created_back, skill("skill_1", "Review", false));
    assert_eq!(created_back.source, "manual");

    assert_eq!(
        client.get_skill("skill_1").await.expect("get skill"),
        skill("skill_1", "Review", false)
    );
    let changed = client
        .update_skill(
            "skill_1",
            &UpdateSkillRequest::new().with_description("Updated"),
        )
        .await
        .expect("update skill");
    assert_eq!(changed.id, "skill_1");
    let toggled = client
        .set_skill_enabled("skill_1", true)
        .await
        .expect("toggle skill");
    assert!(toggled.enabled);
    client.delete_skill("skill_1").await.expect("delete skill");

    let missing = client.get_skill("skill_missing").await.expect_err("404");
    assert_http_status(missing, 404, Some("not_found"));

    let requests = server.requests();
    assert_eq!(requests.len(), 8, "one request per call, no hidden retries");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/skills?limit=5&offset=10&q=review+plan&enabled=true"
    );
    for recorded in &requests[1..] {
        let expected = format!("Bearer {TOKEN_ONE}");
        assert_eq!(
            recorded.header("authorization"),
            Some(expected.as_str()),
            "every skills request must carry the stored bearer token"
        );
    }
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/skills");
    assert_eq!(
        requests[2].body_json(),
        json!({
            "name": "Review",
            "description": "PR review",
            "instructions": "Focus on error paths",
            "tags": ["rust"]
        })
    );
    assert_eq!(requests[3].target, "/v1/skills/skill_1");
    assert_eq!(requests[4].method, "PATCH");
    assert_eq!(requests[4].body_json(), json!({ "description": "Updated" }));
    assert_eq!(requests[5].method, "PATCH");
    assert_eq!(requests[5].body_json(), json!({ "enabled": true }));
    assert_eq!(requests[6].method, "DELETE");
    assert_eq!(requests[6].target, "/v1/skills/skill_1");
    assert_eq!(requests[7].target, "/v1/skills/skill_missing");
}

#[tokio::test]
async fn skill_errors_map_and_401_clears_the_stored_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(400, error_body("bad_request", "skill is invalid")),
        StubResponse::json(404, error_body("not_found", "not found")),
        StubResponse::json(409, error_body("conflict", "skill conflicts")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("first login");

    let unauthorized = client
        .list_skills(&SkillQuery::new())
        .await
        .expect_err("401 must be surfaced");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    // After a 401 the stored token is dropped locally: the next call makes no request.
    let requests_before = server.request_count();
    let local = client
        .list_skills(&SkillQuery::new())
        .await
        .expect_err("token was cleared");
    assert!(matches!(local, ClientError::Unauthenticated(_)));
    assert_eq!(server.request_count(), requests_before);

    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("second login");
    let create = CreateSkillRequest::new("Review", "Focus on error paths");

    assert_http_status(
        client.create_skill(&create).await.expect_err("403"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        client.create_skill(&create).await.expect_err("400"),
        400,
        Some("bad_request"),
    );
    assert_http_status(
        client.get_skill("missing").await.expect_err("404"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        client.create_skill(&create).await.expect_err("409"),
        409,
        Some("conflict"),
    );
    assert_http_status(
        client
            .list_skills(&SkillQuery::new())
            .await
            .expect_err("500"),
        500,
        Some("internal_error"),
    );

    // 403/400/404/409/500 keep the token, so the next call still reaches the gateway.
    let requests_after_errors = server.request_count();
    let _ = client.list_skills(&SkillQuery::new()).await;
    assert_eq!(
        server.request_count(),
        requests_after_errors + 1,
        "non-401 errors must not clear the token"
    );
}

#[tokio::test]
async fn invalid_updates_and_malformed_payloads_are_rejected() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        // A skill with blank instructions must be rejected as an invalid response.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "skill_bad",
                "name": "Bad",
                "description": "",
                "instructions": "   ",
                "source": "manual",
                "tags": [],
                "enabled": false,
                "createdAt": 1,
                "updatedAt": 2
            })),
        ),
        // A page with limit 0 must be rejected rather than shown as an empty list.
        StubResponse::json(
            200,
            envelope(json!({ "items": [], "total": 0, "limit": 0, "offset": 0 })),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    let before = server.request_count();
    let empty = client
        .update_skill("skill_1", &UpdateSkillRequest::new())
        .await
        .expect_err("empty update is rejected locally");
    assert!(matches!(empty, ClientError::Config(_)));
    let mixed = client
        .update_skill(
            "skill_1",
            &UpdateSkillRequest {
                name: Some("Renamed".to_owned()),
                enabled: Some(true),
                ..UpdateSkillRequest::default()
            },
        )
        .await
        .expect_err("enabled mixed with content is rejected locally");
    assert!(matches!(mixed, ClientError::Config(_)));
    assert_eq!(
        server.request_count(),
        before,
        "invalid updates must not hit the network"
    );

    let bad_skill = client.get_skill("skill_bad").await.expect_err("bad skill");
    assert!(matches!(bad_skill, ClientError::InvalidResponse(_)));
    let bad_page = client
        .list_skills(&SkillQuery::new())
        .await
        .expect_err("bad page");
    assert!(matches!(bad_page, ClientError::InvalidResponse(_)));
}

// ---------------------------------------------------------------------------------------------
// Real gateway round trip
// ---------------------------------------------------------------------------------------------

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-skills-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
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

#[tokio::test]
async fn sqlite_gateway_client_skills_round_trip() {
    let dir = temp_dir("live");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(member("alice@example.com", "member"))
        .expect("create alice");
    state
        .auth_store()
        .create_user(member("bob@example.com", "member"))
        .expect("create bob");
    state
        .auth_store()
        .create_user(member("reader@example.com", "readonly"))
        .expect("create readonly");
    let (base, shutdown_tx, server) = start_gateway(state.clone()).await;

    let alice = client_for_base(&base);
    alice
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");
    let alice_user = alice.current_session().await.expect("alice session");
    let create_request = CreateSkillRequest::new("  Review  ", "Focus on error paths")
        .with_description("PR review")
        .with_tags(["rust", " rust "]);
    let created = alice
        .create_skill(&create_request)
        .await
        .expect("create skill");
    assert_eq!(created.name, "Review");
    assert_eq!(created.description, "PR review");
    assert_eq!(created.tags, vec!["rust".to_owned()]);
    assert_eq!(created.source, "manual");
    assert!(!created.enabled);
    assert!(created.id.starts_with("skill_"));

    // Duplicate names in the same user + tenant are rejected with 409 and do not overwrite.
    let duplicate = alice
        .create_skill(&CreateSkillRequest::new("review", "Replacement"))
        .await
        .expect_err("duplicate name");
    assert_http_status(duplicate, 409, Some("conflict"));
    assert_eq!(
        alice
            .get_skill(&created.id)
            .await
            .expect("get")
            .instructions,
        "Focus on error paths"
    );

    // Real keyword filtering and enabled-state filtering over the live store.
    let by_search = alice
        .list_skills(&SkillQuery::new().with_search("error paths"))
        .await
        .expect("search skills");
    assert_eq!(by_search.total, 1);
    assert_eq!(by_search.items[0].id, created.id);
    let miss = alice
        .list_skills(&SkillQuery::new().with_search("nonexistent-term"))
        .await
        .expect("search miss");
    assert_eq!(miss.total, 0);
    assert_eq!(
        alice
            .list_skills(&SkillQuery::new().with_enabled(true))
            .await
            .expect("enabled")
            .total,
        0
    );

    // Enable / disable are real PATCH calls and persist.
    let enabled = alice
        .set_skill_enabled(&created.id, true)
        .await
        .expect("enable");
    assert!(enabled.enabled);
    assert!(enabled.updated_at > created.updated_at);
    assert_eq!(
        alice
            .list_skills(&SkillQuery::new().with_enabled(true))
            .await
            .expect("enabled after toggle")
            .total,
        1
    );
    let stored = store
        .get_skill(
            &chiron_store::SkillOwner::new(alice_user.id, alice_user.tenant_id.unwrap_or(1) as i64),
            &created.id,
        )
        .expect("store get")
        .expect("exists");
    assert!(stored.enabled);

    // Another user cannot see, read, toggle or delete Alice's skill.
    let bob = client_for_base(&base);
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");
    assert_eq!(
        bob.list_skills(&SkillQuery::new())
            .await
            .expect("bob list")
            .total,
        0
    );
    assert_http_status(
        bob.get_skill(&created.id)
            .await
            .expect_err("cross-user get"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.set_skill_enabled(&created.id, false)
            .await
            .expect_err("cross-user toggle"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.delete_skill(&created.id)
            .await
            .expect_err("cross-user delete"),
        404,
        Some("not_found"),
    );
    assert!(
        alice
            .get_skill(&created.id)
            .await
            .expect("alice still sees it")
            .enabled
    );

    // A readonly user can list but cannot create / update / toggle / delete.
    let reader = client_for_base(&base);
    reader
        .login("reader@example.com", PASSWORD)
        .await
        .expect("reader login");
    assert_eq!(
        reader
            .list_skills(&SkillQuery::new())
            .await
            .expect("reader list")
            .total,
        0
    );
    assert_http_status(
        reader
            .create_skill(&create_request)
            .await
            .expect_err("reader create"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        reader
            .set_skill_enabled(&created.id, false)
            .await
            .expect_err("reader toggle"),
        403,
        Some("forbidden"),
    );

    // Validation failures surface as 400 and leave the stored record untouched.
    assert_http_status(
        alice
            .create_skill(&CreateSkillRequest::new("   ", "instructions"))
            .await
            .expect_err("blank name"),
        400,
        Some("bad_request"),
    );
    assert_http_status(
        alice
            .update_skill(&created.id, &UpdateSkillRequest::new().with_name("   "))
            .await
            .expect_err("blank name update"),
        400,
        Some("bad_request"),
    );

    // Update, disable and delete round-trip through the real gateway.
    let renamed = alice
        .update_skill(
            &created.id,
            &UpdateSkillRequest::new()
                .with_name("Code Review")
                .with_description("")
                .with_tags(Vec::<String>::new()),
        )
        .await
        .expect("rename");
    assert_eq!(renamed.name, "Code Review");
    assert_eq!(renamed.description, "");
    assert!(renamed.tags.is_empty());
    assert!(
        renamed.enabled,
        "content updates must not change enabled state"
    );
    let disabled = alice
        .set_skill_enabled(&created.id, false)
        .await
        .expect("disable");
    assert!(!disabled.enabled);
    alice.delete_skill(&created.id).await.expect("delete");
    assert_http_status(
        alice.get_skill(&created.id).await.expect_err("deleted"),
        404,
        Some("not_found"),
    );
    assert_eq!(
        alice
            .list_skills(&SkillQuery::new())
            .await
            .expect("list")
            .total,
        0
    );

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
    let _ = std::fs::remove_dir_all(&dir);
}
