#![cfg(not(target_arch = "wasm32"))]

//! Agents client coverage: URL/body planning, DTO parsing, error mapping, 401 token clearing,
//! local rejection of invalid updates, and a real SQLite + gateway + client round trip (CRUD,
//! keyword search / enabled filter / pagination, enable / disable, a real one-shot run with
//! `MockProvider` recording the injected profile instructions, cross-user isolation and RBAC).
//!
//! The wasm transport is compiled for wasm32 and shares every endpoint, body and parser with
//! the native transport through `chiron-client::protocol`; these tests run on native only.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    AGENT_RUN_MESSAGE_MAX_BYTES, AgentPage, AgentProfile, AgentQuery, AgentRunResult, ChironClient,
    ClientConfig, ClientError, CreateAgentRequest, HttpChironClient, TurnResult,
    UpdateAgentRequest,
};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, ProviderMessage, Usage};
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::{AgentOwner, SqliteStore};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_agents_token_0123456789";
const PASSWORD: &str = "agents-client-password";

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

fn agent_json(id: &str, name: &str, enabled: bool) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "PR review",
        "instructions": "Focus on error paths",
        "model": "gpt-test",
        "tools": ["read_file"],
        "visibility": "private",
        "enabled": enabled,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_001_i64
    })
}

fn agent(id: &str, name: &str, enabled: bool) -> AgentProfile {
    AgentProfile {
        id: id.to_owned(),
        name: name.to_owned(),
        description: "PR review".to_owned(),
        instructions: "Focus on error paths".to_owned(),
        model: Some("gpt-test".to_owned()),
        tools: vec!["read_file".to_owned()],
        visibility: "private".to_owned(),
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
async fn agents_build_urls_bodies_and_parse_round_trip_payloads() {
    let page = json!({
        "items": [agent_json("agent_1", "Review", false)],
        "total": 3,
        "limit": 5,
        "offset": 10
    });
    let created = agent_json("agent_1", "Review", true);
    let updated = agent_json("agent_1", "Review", true);
    let toggled = agent_json("agent_1", "Review", false);
    let run = json!({
        "sessionId": "sess_run_1",
        "agentId": "agent_1",
        "agentName": "Review",
        "turn": {
            "turn_id": "turn_run_1",
            "status": "completed",
            "messages": [],
            "input_tokens": 3,
            "output_tokens": 2,
            "error": null
        }
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, envelope(page)),
        StubResponse::json(201, envelope(created)),
        StubResponse::json(200, envelope(updated.clone())),
        StubResponse::json(200, envelope(updated)),
        StubResponse::json(200, envelope(toggled)),
        StubResponse::json(200, envelope(run)),
        StubResponse::empty(204),
        StubResponse::json(404, error_body("not_found", "not found")),
        // A profile claiming a visibility the gateway does not support must be rejected.
        StubResponse::json(
            200,
            envelope({
                let mut bad = agent_json("agent_bad", "Bad", true);
                bad["visibility"] = json!("public");
                bad
            }),
        ),
        // A page with limit 0 must be rejected rather than shown as an empty list.
        StubResponse::json(
            200,
            envelope(json!({ "items": [], "total": 0, "limit": 0, "offset": 0 })),
        ),
        StubResponse::json(401, error_body("unauthorized", "session expired")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    let query = AgentQuery::new()
        .with_search("review plan")
        .with_enabled(true)
        .with_pagination(5, 10);
    let listed = client.list_agents(&query).await.expect("list agents");
    assert_eq!(
        listed,
        AgentPage {
            items: vec![agent("agent_1", "Review", false)],
            total: 3,
            limit: 5,
            offset: 10,
        }
    );

    let request = CreateAgentRequest::new("Review", "Focus on error paths")
        .with_description("PR review")
        .with_model("gpt-test")
        .with_tools(["read_file"]);
    let created_back = client.create_agent(&request).await.expect("create agent");
    assert_eq!(created_back, agent("agent_1", "Review", true));

    assert_eq!(
        client.get_agent("agent_1").await.expect("get agent"),
        agent("agent_1", "Review", true)
    );
    let changed = client
        .update_agent(
            "agent_1",
            &UpdateAgentRequest::new()
                .with_description("Updated")
                .clear_model()
                .with_tools(["grep"]),
        )
        .await
        .expect("update agent");
    assert_eq!(changed.id, "agent_1");
    let enabled = client
        .set_agent_enabled("agent_1", false)
        .await
        .expect("toggle agent");
    assert!(!enabled.enabled);
    let ran = client
        .run_agent("agent_1", "hello profile")
        .await
        .expect("run agent");
    assert_eq!(
        ran,
        AgentRunResult {
            session_id: "sess_run_1".to_owned(),
            agent_id: "agent_1".to_owned(),
            agent_name: "Review".to_owned(),
            turn: TurnResult {
                turn_id: "turn_run_1".to_owned(),
                status: "completed".to_owned(),
                messages: Vec::new(),
                input_tokens: 3,
                output_tokens: 2,
                error: None,
            },
        }
    );
    client.delete_agent("agent_1").await.expect("delete agent");

    let missing = client.get_agent("agent_missing").await.expect_err("404");
    assert_http_status(missing, 404, Some("not_found"));

    let bad_visibility = client
        .get_agent("agent_bad")
        .await
        .expect_err("public visibility is not a valid agent");
    assert!(matches!(bad_visibility, ClientError::InvalidResponse(_)));
    let bad_page = client
        .list_agents(&AgentQuery::new())
        .await
        .expect_err("zero-limit page is invalid");
    assert!(matches!(bad_page, ClientError::InvalidResponse(_)));

    // A 401 on an authenticated request drops the token and maps to Unauthenticated.
    let unauthorized = client
        .get_agent("agent_1")
        .await
        .expect_err("401 must map to Unauthenticated");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    let after_401 = client
        .list_agents(&AgentQuery::new())
        .await
        .expect_err("token was dropped");
    assert!(matches!(after_401, ClientError::Unauthenticated(_)));

    // A fresh login works again; the client is not permanently broken.
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        12,
        "invalid updates and the post-401 call must not hit the network"
    );
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/agents?limit=5&offset=10&q=review+plan&enabled=true"
    );
    for recorded in &requests[1..] {
        let expected = format!("Bearer {TOKEN_ONE}");
        assert_eq!(
            recorded.header("authorization"),
            Some(expected.as_str()),
            "every agents request must carry the stored bearer token"
        );
    }
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/agents");
    assert_eq!(
        requests[2].body_json(),
        json!({
            "name": "Review",
            "description": "PR review",
            "instructions": "Focus on error paths",
            "model": "gpt-test",
            "tools": ["read_file"],
            "enabled": true
        })
    );
    assert_eq!(requests[3].target, "/v1/agents/agent_1");
    assert_eq!(requests[4].method, "PATCH");
    assert_eq!(
        requests[4].body_json(),
        json!({ "description": "Updated", "model": null, "tools": ["grep"] })
    );
    assert_eq!(requests[5].method, "PATCH");
    assert_eq!(requests[5].body_json(), json!({ "enabled": false }));
    assert_eq!(requests[6].method, "POST");
    assert_eq!(requests[6].target, "/v1/agents/agent_1/run");
    assert_eq!(
        requests[6].body_json(),
        json!({ "message": "hello profile" })
    );
    assert_eq!(requests[7].method, "DELETE");
    assert_eq!(requests[7].target, "/v1/agents/agent_1");
    assert_eq!(requests[8].target, "/v1/agents/agent_missing");
    // The invalid payloads were real responses; only the local validation calls stayed offline.
    assert_eq!(requests[9].target, "/v1/agents/agent_bad");
    assert_eq!(requests[10].target, "/v1/agents?limit=20&offset=0");
    assert_eq!(requests[11].target, "/v1/agents/agent_1");

    // Local request validation never touches the network.
    let before = server.request_count();
    let empty = client
        .update_agent("agent_1", &UpdateAgentRequest::new())
        .await
        .expect_err("empty update is rejected locally");
    assert!(matches!(empty, ClientError::Config(_)));
    let bad_visibility = client
        .update_agent(
            "agent_1",
            &UpdateAgentRequest::new().with_visibility("public"),
        )
        .await
        .expect_err("unsupported visibility is rejected locally");
    assert!(matches!(bad_visibility, ClientError::Config(_)));
    let blank_run = client
        .run_agent("agent_1", "   ")
        .await
        .expect_err("blank run message is rejected locally");
    assert!(matches!(blank_run, ClientError::Config(_)));
    let oversized_run = client
        .run_agent("agent_1", &"x".repeat(AGENT_RUN_MESSAGE_MAX_BYTES + 1))
        .await
        .expect_err("oversized run message is rejected locally");
    assert!(matches!(oversized_run, ClientError::Config(_)));
    assert_eq!(AGENT_RUN_MESSAGE_MAX_BYTES, 48 * 1024);
    assert_eq!(
        server.request_count(),
        before,
        "invalid requests must not hit the network"
    );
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
        "chiron-client-agents-{label}-{}-{nanos}",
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
async fn sqlite_gateway_client_agents_round_trip_and_real_run() {
    let dir = temp_dir("live");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let mock = Arc::new(MockProvider::new(vec![text_step("profile reply")]));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store))
        .with_agent(AgentService::new(mock.clone()).with_model("mock-model"));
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
    let (base, shutdown_tx, server) = start_gateway(state.clone()).await;

    let alice = client_for_base(&base);
    alice
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");
    let alice_user = alice.current_session().await.expect("alice session");

    // Create: real 201, server-side normalization, defaults.
    let instructions = "PROFILE-INSTRUCTIONS-7c1d: answer in one short sentence.";
    let created = alice
        .create_agent(
            &CreateAgentRequest::new("  Code Reviewer  ", instructions)
                .with_description("  reviews pull requests  ")
                .with_model("  saved-model-not-wired  ")
                .with_tools([" read_file ", "", "read_file", "grep"]),
        )
        .await
        .expect("create agent");
    assert!(created.id.starts_with("agent_"));
    assert_eq!(created.name, "Code Reviewer");
    assert_eq!(created.description, "reviews pull requests");
    assert_eq!(created.instructions, instructions);
    assert_eq!(created.model.as_deref(), Some("saved-model-not-wired"));
    assert_eq!(
        created.tools,
        vec!["read_file".to_owned(), "grep".to_owned()]
    );
    assert_eq!(created.visibility, "private");
    assert!(created.enabled);

    // Duplicate name (case-insensitive) → 409; the stored row is unchanged.
    assert_http_status(
        alice
            .create_agent(&CreateAgentRequest::new("code reviewer", "replacement"))
            .await
            .expect_err("duplicate name"),
        409,
        Some("conflict"),
    );
    assert_eq!(
        alice
            .get_agent(&created.id)
            .await
            .expect("get")
            .instructions,
        instructions
    );

    // A second profile makes totals/pagination real.
    let second = alice
        .create_agent(&CreateAgentRequest::new("Writer", "writes docs"))
        .await
        .expect("create second");
    assert_eq!(second.name, "Writer");

    // Keyword search (name / description only) and enabled filter run over SQLite.
    let by_search = alice
        .list_agents(&AgentQuery::new().with_search("reviewer pull"))
        .await
        .expect("search");
    assert_eq!(by_search.total, 1);
    assert_eq!(by_search.items[0].id, created.id);
    let miss = alice
        .list_agents(&AgentQuery::new().with_search(instructions))
        .await
        .expect("instructions are not searched");
    assert_eq!(miss.total, 0);

    let first_page = alice
        .list_agents(&AgentQuery::new().with_pagination(1, 0))
        .await
        .expect("first page");
    assert_eq!(first_page.total, 2);
    assert_eq!(first_page.items.len(), 1);
    assert!(first_page.has_more());
    let second_page = alice
        .list_agents(&AgentQuery::new().with_pagination(1, 1))
        .await
        .expect("second page");
    assert_eq!(second_page.total, 2);
    assert_eq!(second_page.items.len(), 1);
    assert!(!second_page.has_more());
    assert_ne!(first_page.items[0].id, second_page.items[0].id);

    // Toggle: real PATCH, visible in the filtered list.
    let disabled = alice
        .set_agent_enabled(&created.id, false)
        .await
        .expect("disable");
    assert!(!disabled.enabled);
    assert!(
        alice
            .list_agents(&AgentQuery::new().with_enabled(true))
            .await
            .expect("enabled list")
            .items
            .iter()
            .all(|item| item.enabled)
    );
    assert_eq!(
        alice
            .list_agents(&AgentQuery::new().with_enabled(false))
            .await
            .expect("disabled list")
            .total,
        1
    );

    // A disabled profile cannot run: 409 agent_disabled, no provider call, no session.
    let sessions_before = alice
        .list_sessions(100, 0)
        .await
        .expect("sessions before")
        .total
        .unwrap_or(0);
    assert_http_status(
        alice
            .run_agent(&created.id, "must not run")
            .await
            .expect_err("disabled"),
        409,
        Some("agent_disabled"),
    );
    assert_eq!(mock.recorded_requests().len(), 0);
    assert_eq!(
        alice
            .list_sessions(100, 0)
            .await
            .expect("sessions after")
            .total
            .unwrap_or(0),
        sessions_before
    );

    // Enable and run: one real turn; the provider receives the profile instructions first.
    alice
        .set_agent_enabled(&created.id, true)
        .await
        .expect("enable");
    let ran = alice
        .run_agent(&created.id, "hello profile")
        .await
        .expect("run agent");
    assert_eq!(ran.agent_id, created.id);
    assert_eq!(ran.agent_name, "Code Reviewer");
    assert!(ran.session_id.starts_with("sess_"));
    assert_eq!(ran.turn.status, "completed");
    assert_eq!(ran.turn.messages.len(), 1);
    assert_eq!(ran.turn.messages[0].content, "profile reply");

    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 1, "exactly one provider call for the run");
    let messages = &requests[0].messages;
    assert!(
        matches!(&messages[0], ProviderMessage::System(text) if text == instructions),
        "profile instructions must be the first system message: {messages:?}"
    );
    assert!(
        messages.iter().any(
            |message| matches!(message, ProviderMessage::User(text) if text == "hello profile")
        )
    );
    assert!(
        requests[0].tools.is_empty(),
        "saved profile tools must not be presented as active"
    );

    // The run is persisted as a real session owned by alice, with no system message stored.
    let sessions = alice.list_sessions(100, 0).await.expect("sessions");
    assert!(
        sessions
            .sessions
            .iter()
            .any(|session| session.id == ran.session_id && session.title == "Code Reviewer"),
        "{sessions:?}"
    );
    let stored_messages = alice
        .list_messages(&ran.session_id)
        .await
        .expect("messages");
    assert_eq!(stored_messages.messages.len(), 2);
    assert_eq!(stored_messages.messages[0].role, "user");
    assert_eq!(stored_messages.messages[0].content, "hello profile");
    assert_eq!(stored_messages.messages[1].role, "assistant");
    assert_eq!(stored_messages.messages[1].content, "profile reply");
    assert!(
        stored_messages
            .messages
            .iter()
            .all(|message| message.role != "system")
    );

    // Update content fields (model cleared / description emptied / tools changed): enabled stays.
    let updated = alice
        .update_agent(
            &created.id,
            &UpdateAgentRequest::new()
                .with_name("Reviewer")
                .with_description("")
                .with_instructions("new instructions")
                .clear_model()
                .with_tools(["grep"]),
        )
        .await
        .expect("update");
    assert_eq!(updated.name, "Reviewer");
    assert_eq!(updated.description, "");
    assert_eq!(updated.instructions, "new instructions");
    assert!(updated.model.is_none());
    assert_eq!(updated.tools, vec!["grep".to_owned()]);
    assert!(updated.enabled, "content updates must not change enabled");

    // Real SQLite row, scoped to alice's user + tenant.
    let owner = AgentOwner::new(
        alice_user.id.clone(),
        i64::try_from(alice_user.tenant_id.unwrap_or(1)).expect("tenant id fits in i64"),
    );
    let stored = store
        .get_agent(&owner, &created.id)
        .expect("store get")
        .expect("exists");
    assert_eq!(stored.name, "Reviewer");
    assert_eq!(
        store
            .get_agent(&AgentOwner::new("bob", owner.tenant_id()), &created.id)
            .expect("foreign get"),
        None
    );

    // Another user cannot see, read, update, toggle, run or delete alice's profiles.
    let bob = client_for_base(&base);
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");
    assert_eq!(
        bob.list_agents(&AgentQuery::new())
            .await
            .expect("bob list")
            .total,
        0
    );
    let calls_before = mock.recorded_requests().len();
    assert_http_status(
        bob.get_agent(&created.id)
            .await
            .expect_err("cross-user get"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.update_agent(&created.id, &UpdateAgentRequest::new().with_name("Stolen"))
            .await
            .expect_err("cross-user update"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.set_agent_enabled(&created.id, false)
            .await
            .expect_err("cross-user toggle"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.run_agent(&created.id, "steal")
            .await
            .expect_err("cross-user run"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.delete_agent(&created.id)
            .await
            .expect_err("cross-user delete"),
        404,
        Some("not_found"),
    );
    assert_eq!(mock.recorded_requests().len(), calls_before);
    assert_eq!(
        alice
            .get_agent(&created.id)
            .await
            .expect("alice still sees it")
            .name,
        "Reviewer"
    );

    // Readonly may list but never write or run.
    let reader = client_for_base(&base);
    reader
        .login("reader@example.com", PASSWORD)
        .await
        .expect("reader login");
    assert_eq!(
        reader
            .list_agents(&AgentQuery::new())
            .await
            .expect("reader list")
            .total,
        0
    );
    assert_http_status(
        reader
            .create_agent(&CreateAgentRequest::new("Nope", "x"))
            .await
            .expect_err("reader create"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        reader
            .run_agent(&created.id, "hi")
            .await
            .expect_err("reader run"),
        403,
        Some("forbidden"),
    );

    // Server-side validation surfaces as 400 and leaves the stored record untouched.
    assert_http_status(
        alice
            .create_agent(&CreateAgentRequest::new("   ", "instructions"))
            .await
            .expect_err("blank name"),
        400,
        Some("bad_request"),
    );
    assert_http_status(
        alice
            .update_agent(
                &created.id,
                &UpdateAgentRequest::new().with_instructions("   "),
            )
            .await
            .expect_err("blank instructions"),
        400,
        Some("bad_request"),
    );
    let blank = alice
        .run_agent(&created.id, "   ")
        .await
        .expect_err("blank run message rejected locally as Config");
    assert!(matches!(blank, ClientError::Config(_)));
    assert_eq!(
        alice
            .get_agent(&created.id)
            .await
            .expect("still stored")
            .name,
        "Reviewer"
    );

    // Delete → 204, then 404, and the total really drops.
    alice.delete_agent(&created.id).await.expect("delete agent");
    assert_http_status(
        alice.get_agent(&created.id).await.expect_err("deleted"),
        404,
        Some("not_found"),
    );
    assert_eq!(
        alice
            .list_agents(&AgentQuery::new())
            .await
            .expect("list after delete")
            .total,
        1
    );

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
    let _ = std::fs::remove_dir_all(&dir);
}
