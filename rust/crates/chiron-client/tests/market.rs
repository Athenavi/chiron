#![cfg(not(target_arch = "wasm32"))]

//! Market client coverage: shared URL / body planning, DTO validation, error mapping, 401 token
//! clearing, and a real SQLite + gateway + HTTP client round trip for catalog and install.
//!
//! All fixtures are local temporary files or loopback servers; no external network is used.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, MarketKind, MarketPage, MarketQuery,
    SkillQuery,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::Config;
use chiron_gateway::router;
use chiron_store::{SkillOwner, SkillQuery as StoreSkillQuery, SqliteStore};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "market-client-password";
const INSTRUCTIONS: &str = "Review the change for correctness and missing tests.";
// SHA-256 of INSTRUCTIONS (UTF-8), lowercase hex.
const INSTRUCTIONS_SHA256: &str =
    "sha256:ba9e63e0b4e6d6504a77e4bcea15f14c48abe13b559701866370866ce35889ee";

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

fn auth_envelope(token: &str, email: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(email, "member") }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn market_item_json(id: &str, kind: &str, installable: bool) -> Value {
    let mut item = json!({
        "id": id,
        "name": "Code Review",
        "description": "Review a change for correctness.",
        "version": "1.0.0",
        "kind": kind,
        "tags": ["review", "rust"]
    });
    if installable {
        item["instructions"] = json!(INSTRUCTIONS);
        item["checksum"] = json!(INSTRUCTIONS_SHA256);
    }
    item["installable"] = json!(installable);
    item
}

fn page_json(items: Vec<Value>, total: u64, limit: u32, offset: u32) -> Value {
    json!({
        "items": items,
        "total": total,
        "limit": limit,
        "offset": offset
    })
}

fn skill_json(id: &str, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "Review a change for correctness.",
        "instructions": INSTRUCTIONS,
        "source": "manual",
        "tags": ["review", "rust"],
        "enabled": false,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_001_i64
    })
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

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-market-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn member(email: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: "member".to_owned(),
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

async fn stop_gateway(shutdown_tx: oneshot::Sender<()>, server: JoinHandle<()>) {
    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

#[tokio::test]
async fn market_urls_bodies_dtos_and_install_parse_over_http() {
    let page = page_json(
        vec![market_item_json("code-review", "skill", true)],
        11,
        5,
        10,
    );
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            auth_envelope("chiron_market_token", "alice@example.com"),
        ),
        StubResponse::json(200, envelope(page)),
        StubResponse::json(201, envelope(skill_json("skill_1", "Code Review"))),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    let query = MarketQuery::new()
        .with_search("review plan")
        .with_kind(MarketKind::Skill)
        .with_pagination(5, 10);
    let catalog = client
        .list_market_catalog(&query)
        .await
        .expect("list catalog");
    assert_eq!(
        catalog,
        MarketPage {
            items: vec![chiron_client::MarketEntry {
                id: "code-review".to_owned(),
                name: "Code Review".to_owned(),
                description: "Review a change for correctness.".to_owned(),
                version: "1.0.0".to_owned(),
                kind: MarketKind::Skill,
                tags: vec!["review".to_owned(), "rust".to_owned()],
                instructions: Some(INSTRUCTIONS.to_owned()),
                checksum: Some(INSTRUCTIONS_SHA256.to_owned()),
                installable: true,
            }],
            total: 11,
            limit: 5,
            offset: 10,
        }
    );
    assert!(!catalog.has_more());

    let installed = client
        .install_market_skill("code review")
        .await
        .expect("install via real client method");
    assert_eq!(installed.id, "skill_1");
    assert_eq!(installed.name, "Code Review");
    assert!(!installed.enabled);
    assert_eq!(installed.source, "manual");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "no hidden retries");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/market/catalog?limit=5&offset=10&q=review+plan&kind=skill"
    );
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/market/items/code%20review/install");
    assert_eq!(requests[2].body_json(), json!({}));
    for recorded in &requests[1..] {
        assert_eq!(
            recorded.header("authorization"),
            Some("Bearer chiron_market_token"),
            "every Market request must carry the stored bearer token"
        );
    }
}

#[tokio::test]
async fn market_errors_map_distinctly_and_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            auth_envelope("chiron_market_token", "alice@example.com"),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
        StubResponse::json(
            200,
            auth_envelope("chiron_market_token", "alice@example.com"),
        ),
        StubResponse::json(
            503,
            error_body("market_not_configured", "market index is not configured"),
        ),
        StubResponse::json(
            503,
            error_body("market_index_unavailable", "market index is unavailable"),
        ),
        StubResponse::json(
            422,
            error_body("market_index_invalid", "market index is invalid"),
        ),
        StubResponse::json(400, error_body("not_installable", "not installable")),
        StubResponse::json(409, error_body("conflict", "conflict")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(404, error_body("not_found", "market item not found")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("first login");
    let query = MarketQuery::new();

    let unauthorized = client
        .list_market_catalog(&query)
        .await
        .expect_err("401 must surface");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    assert!(!client.is_authenticated());
    let requests_before = server.request_count();
    let local = client
        .list_market_catalog(&query)
        .await
        .expect_err("token was cleared");
    assert!(matches!(local, ClientError::Unauthenticated(_)));
    assert_eq!(server.request_count(), requests_before);

    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("second login");
    assert_http_status(
        client
            .list_market_catalog(&query)
            .await
            .expect_err("unconfigured"),
        503,
        Some("market_not_configured"),
    );
    assert_http_status(
        client
            .list_market_catalog(&query)
            .await
            .expect_err("missing index"),
        503,
        Some("market_index_unavailable"),
    );
    assert_http_status(
        client
            .list_market_catalog(&query)
            .await
            .expect_err("invalid index"),
        422,
        Some("market_index_invalid"),
    );
    assert_http_status(
        client
            .install_market_skill("agent-only")
            .await
            .expect_err("not installable"),
        400,
        Some("not_installable"),
    );
    assert_http_status(
        client
            .install_market_skill("code-review")
            .await
            .expect_err("conflict"),
        409,
        Some("conflict"),
    );
    assert_http_status(
        client
            .install_market_skill("code-review")
            .await
            .expect_err("storage failure"),
        500,
        Some("internal_error"),
    );
    assert_http_status(
        client
            .install_market_skill("missing")
            .await
            .expect_err("not found"),
        404,
        Some("not_found"),
    );
    assert_eq!(server.request_count(), 2 + 1 + 7);
}

#[tokio::test]
async fn malformed_catalog_pages_are_rejected_without_leaking_server_text() {
    let mut item = market_item_json("code-review", "skill", true);
    item["name"] = json!("<script>alert('market-xss')</script>");
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            auth_envelope("chiron_market_token", "alice@example.com"),
        ),
        StubResponse::json(200, envelope(page_json(vec![item], 1, 20, 0))),
        StubResponse::json(
            200,
            envelope(page_json(
                vec![market_item_json("code-review", "skill", true)],
                1,
                20,
                0,
            )),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login");
    let query = MarketQuery::new();

    let invalid = client
        .list_market_catalog(&query)
        .await
        .expect_err("HTML-like text must be rejected");
    assert!(matches!(invalid, ClientError::InvalidResponse(_)));
    let rendered = invalid.to_string();
    assert!(!rendered.contains("script"));
    assert!(!rendered.contains("market-xss"));
    assert!(
        client.is_authenticated(),
        "malformed payload keeps the token"
    );

    let valid = client
        .list_market_catalog(&query)
        .await
        .expect("next response is accepted");
    assert_eq!(valid.total, 1);
    assert_eq!(valid.items[0].id, "code-review");
}

#[tokio::test]
async fn real_gateway_and_client_market_install_round_trip_isolated_by_user() {
    let dir = temp_dir("live");
    let index_path = dir.join("market.json");
    let index = json!({
        "formatVersion": 1,
        "entries": [
            {
                "id": "code-review",
                "name": "Code Review",
                "description": "Review a change for correctness.",
                "version": "1.0.0",
                "kind": "skill",
                "tags": ["review", "rust"],
                "instructions": INSTRUCTIONS,
                "checksum": INSTRUCTIONS_SHA256
            },
            {
                "id": "helper-agent",
                "name": "Helper Agent",
                "description": "Catalog metadata for an agent profile.",
                "version": "2.1.0",
                "kind": "agent",
                "tags": ["assistant"]
            }
        ]
    });
    std::fs::write(
        &index_path,
        serde_json::to_vec(&index).expect("serialize test index"),
    )
    .expect("write test index");

    let store_path = dir.join("market.sqlite3");
    let store = Arc::new(SqliteStore::open(&store_path).expect("open store"));
    let state = AppState::with_sqlite_store(
        Config {
            market_index: Some(index_path),
            ..Config::default()
        },
        Arc::clone(&store),
    );
    state
        .auth_store()
        .create_user(member("alice@example.com"))
        .expect("create alice");
    state
        .auth_store()
        .create_user(member("bob@example.com"))
        .expect("create bob");
    let (base, shutdown, server) = start_gateway(state).await;
    let alice = client_for_base(&base);
    let bob = client_for_base(&base);
    let alice_user = alice
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");

    // Real catalog read through the client.
    let catalog = alice
        .list_market_catalog(
            &MarketQuery::new()
                .with_search("review")
                .with_kind(MarketKind::Skill),
        )
        .await
        .expect("catalog via real gateway");
    assert_eq!(catalog.total, 1);
    assert_eq!(catalog.items[0].id, "code-review");
    assert!(catalog.items[0].installable);
    assert_eq!(catalog.items[0].instructions.as_deref(), Some(INSTRUCTIONS));

    // Install through the real client/gateway/store chain.
    let installed = alice
        .install_market_skill("code-review")
        .await
        .expect("install via real gateway");
    assert!(installed.id.starts_with("skill_"));
    assert_eq!(installed.name, "Code Review");
    assert_eq!(installed.instructions, INSTRUCTIONS);
    assert_eq!(installed.source, "manual");
    assert!(!installed.enabled);

    // The existing Skills client API reads the persisted row back.
    let alice_skills = alice
        .list_skills(&SkillQuery::new())
        .await
        .expect("skills via real gateway");
    assert_eq!(alice_skills.total, 1);
    assert_eq!(alice_skills.items[0].id, installed.id);
    assert!(!alice_skills.items[0].enabled);
    let bob_skills = bob
        .list_skills(&SkillQuery::new())
        .await
        .expect("bob skills");
    assert_eq!(bob_skills.total, 0, "Alice's install must not leak to Bob");

    // Re-install is a real 409 and does not duplicate or overwrite Alice's row.
    assert_http_status(
        alice
            .install_market_skill("code-review")
            .await
            .expect_err("duplicate"),
        409,
        Some("conflict"),
    );
    let alice_skills = alice
        .list_skills(&SkillQuery::new())
        .await
        .expect("skills after conflict");
    assert_eq!(alice_skills.total, 1);

    // Bob can install his own independent copy.
    let bob_installed = bob
        .install_market_skill("code-review")
        .await
        .expect("bob install");
    assert_ne!(bob_installed.id, installed.id);
    assert_eq!(
        bob.list_skills(&SkillQuery::new())
            .await
            .expect("bob skills")
            .total,
        1
    );
    assert_eq!(
        alice
            .list_skills(&SkillQuery::new())
            .await
            .expect("alice skills")
            .items[0]
            .id,
        installed.id
    );

    // Verify the row directly in SQLite under Alice's owner scope, not only through HTTP.
    let owner = SkillOwner::new(
        alice_user.id.clone(),
        i64::try_from(alice_user.tenant_id.unwrap_or(1)).expect("tenant id"),
    );
    let stored = store
        .list_skills(&owner, &StoreSkillQuery::new())
        .expect("read store");
    assert_eq!(stored.total, 1);
    assert_eq!(stored.items[0].id, installed.id);
    assert!(!stored.items[0].enabled);

    stop_gateway(shutdown, server).await;
}
