#![cfg(not(target_arch = "wasm32"))]

//! Knowledge client coverage: URL / body planning (including percent-encoding and query
//! escaping), DTO parsing and validation, error mapping and token clearing, plus a real
//! SQLite + gateway + HTTP client round trip. The gateway runs on an ephemeral loopback
//! port against a temporary database; no external network or real user data is used.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, CreateKnowledgeBaseRequest,
    CreateKnowledgeDocumentRequest, HttpChironClient, KnowledgeBasePage, KnowledgeDocumentSummary,
    KnowledgeSearchQuery, UpdateKnowledgeDocumentRequest,
};
use chiron_gateway::AppState;
use chiron_gateway::config::Config;
use chiron_gateway::router;
use chiron_store::{KnowledgeOwner, SqliteStore};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;

const TOKEN_ONE: &str = "chiron_knowledge_token_0123456789";
const PASSWORD: &str = "knowledge-client-password";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json(email: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Alice",
        "role": "member",
        "tenant_id": 1,
        "password_set": true,
        "must_change_password": false
    })
}

fn auth_envelope(token: &str, email: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(email) }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn base_json(id: &str, name: &str, updated_at: i64) -> Value {
    json!({
        "id": id,
        "name": name,
        "description": "Team notes",
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": updated_at
    })
}

fn summary_json(id: &str, title: &str, format: &str, bytes: u64) -> Value {
    json!({
        "id": id,
        "kbId": "kb/1 x",
        "title": title,
        "source": "wiki",
        "tags": ["ops", "runbook"],
        "format": format,
        "contentBytes": bytes,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_500_i64
    })
}

fn doc_json(id: &str, title: &str, content: &str, format: &str) -> Value {
    let mut doc = summary_json(id, title, format, content.len() as u64);
    doc["content"] = json!(content);
    doc
}

fn search_page(query: &str, hits: Value, total: u64, limit: u32, offset: u32) -> Value {
    json!({
        "items": hits,
        "total": total,
        "limit": limit,
        "offset": offset,
        "query": query
    })
}

async fn login_stub(client: &HttpChironClient) {
    let user = client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");
    assert_eq!(user.email, "alice@example.com");
}

#[tokio::test]
async fn knowledge_builds_urls_and_bodies_and_parses_round_trip_payloads() {
    let base_new = base_json("kb_new", "New base", 1_700_000_002_000);
    let base_old = base_json("kb_old", "Old base", 1_700_000_001_000);
    let base_created = base_json("kb/1 x", "New base", 1_700_000_002_000);
    let base_renamed = base_json("kb/1 x", "Renamed base", 1_700_000_003_000);
    let document = doc_json("doc_1", "Runbook", "hello", "markdown");
    let summary = summary_json("doc_1", "Runbook", "markdown", 5);
    let created_doc = doc_json("doc_1", "Runbook", "hello world", "markdown");
    let updated_doc = doc_json("doc_1", "New title", "hello world", "text");
    let hit = json!({
        "document": summary_json("doc_1", "Runbook", "markdown", 11),
        "snippet": "…hello world…"
    });
    let search_page_json = search_page("rust notes", json!([hit.clone()]), 3, 5, 2);
    let empty_search_page = search_page("nothing", json!([]), 0, 20, 0);

    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com")), // login
        StubResponse::json(
            200,
            envelope(json!({
                "items": [base_new.clone(), base_old.clone()],
                "total": 3, "limit": 2, "offset": 1
            })),
        ), // list bases
        StubResponse::json(201, envelope(base_created.clone())),                // create base
        StubResponse::json(200, envelope(base_created.clone())),                // get base
        StubResponse::json(200, envelope(base_renamed.clone())),                // rename base
        StubResponse::empty(204),                                               // delete base
        StubResponse::json(
            200,
            envelope(json!({
                "items": [summary.clone()],
                "total": 1, "limit": 20, "offset": 0
            })),
        ), // list docs
        StubResponse::json(201, envelope(created_doc.clone())),                 // create doc
        StubResponse::json(200, envelope(document.clone())),                    // get doc
        StubResponse::json(200, envelope(updated_doc.clone())),                 // update doc
        StubResponse::empty(204),                                               // delete doc
        StubResponse::json(200, envelope(search_page_json.clone())),            // search
        StubResponse::json(200, envelope(empty_search_page)),                   // search no hits
        StubResponse::json(404, error_body("not_found", "resource not found")), // missing base
        StubResponse::json(400, error_body("bad_request", "knowledge base is invalid")), // invalid rename
        StubResponse::json(401, error_body("unauthorized", "authentication required")), // expired token
    ])
    .await;
    let client = client_for(&server);
    login_stub(&client).await;

    let page = client
        .list_knowledge_bases(2, 1, Some("rust notes"))
        .await
        .expect("list bases");
    assert_eq!(
        page,
        KnowledgeBasePage {
            items: vec![
                chiron_client::KnowledgeBase {
                    id: "kb_new".to_owned(),
                    name: "New base".to_owned(),
                    description: "Team notes".to_owned(),
                    created_at: 1_700_000_000_000,
                    updated_at: 1_700_000_002_000,
                },
                chiron_client::KnowledgeBase {
                    id: "kb_old".to_owned(),
                    name: "Old base".to_owned(),
                    description: "Team notes".to_owned(),
                    created_at: 1_700_000_000_000,
                    updated_at: 1_700_000_001_000,
                },
            ],
            total: 3,
            limit: 2,
            offset: 1,
        }
    );
    assert!(!page.has_more(), "offset 1 + 2 items reaches total 3");

    let created = client
        .create_knowledge_base(
            &CreateKnowledgeBaseRequest::new("New base").with_description("Team notes"),
        )
        .await
        .expect("create base");
    assert_eq!(created.id, "kb/1 x");
    assert_eq!(created.name, "New base");

    let fetched = client.get_knowledge_base("kb/1 x").await.expect("get base");
    assert_eq!(fetched, created);
    let renamed = client
        .rename_knowledge_base("kb/1 x", "Renamed base")
        .await
        .expect("rename base");
    assert_eq!(renamed.name, "Renamed base");
    assert!(renamed.updated_at > created.updated_at);
    client
        .delete_knowledge_base("kb/1 x")
        .await
        .expect("delete base");

    let docs = client
        .list_knowledge_documents("kb/1 x", 20, 0, None)
        .await
        .expect("list docs");
    assert_eq!(docs.total, 1);
    assert_eq!(docs.items.len(), 1);
    assert_eq!(docs.items[0].id, "doc_1");
    assert_eq!(docs.items[0].title, "Runbook");
    assert_eq!(docs.items[0].tags, vec!["ops", "runbook"]);
    assert!(!docs.has_more());

    let new_doc = CreateKnowledgeDocumentRequest::new("Runbook", "hello world")
        .with_format("markdown")
        .with_source("wiki")
        .with_tags(["ops", "runbook"]);
    let created_doc_resp = client
        .create_knowledge_document("kb/1 x", &new_doc)
        .await
        .expect("create doc");
    assert_eq!(created_doc_resp.content, "hello world");
    assert_eq!(created_doc_resp.summary.content_bytes, 11);
    assert_eq!(created_doc_resp.summary.format, "markdown");

    let doc = client
        .get_knowledge_document("kb/1 x", "doc?#")
        .await
        .expect("get doc");
    assert_eq!(
        doc,
        chiron_client::KnowledgeDocument {
            summary: KnowledgeDocumentSummary {
                id: "doc_1".to_owned(),
                kb_id: "kb/1 x".to_owned(),
                title: "Runbook".to_owned(),
                source: Some("wiki".to_owned()),
                tags: vec!["ops".to_owned(), "runbook".to_owned()],
                format: "markdown".to_owned(),
                content_bytes: 5,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_000_500,
            },
            content: "hello".to_owned(),
        }
    );

    // An empty update is rejected locally and consumes no server response.
    let local_error = client
        .update_knowledge_document("kb/1 x", "doc?#", &UpdateKnowledgeDocumentRequest::new())
        .await
        .expect_err("empty update must be rejected locally");
    assert!(
        matches!(local_error, ClientError::Config(_)),
        "{local_error:?}"
    );

    let update = UpdateKnowledgeDocumentRequest::new()
        .with_title("New title")
        .with_format("text")
        .with_source("")
        .with_tags(["ops", "runbook"]);
    let updated = client
        .update_knowledge_document("kb/1 x", "doc?#", &update)
        .await
        .expect("update doc");
    assert_eq!(updated.summary.title, "New title");
    assert_eq!(updated.summary.format, "text");
    assert_eq!(updated.content, "hello world");
    client
        .delete_knowledge_document("kb/1 x", "doc?#")
        .await
        .expect("delete doc");

    let search = client
        .search_knowledge(
            &KnowledgeSearchQuery::new("rust notes")
                .with_kb_id("kb/1 x")
                .with_pagination(5, 2),
        )
        .await
        .expect("search");
    assert_eq!(search.query, "rust notes");
    assert_eq!(search.total, 3);
    assert_eq!(search.limit, 5);
    assert_eq!(search.offset, 2);
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].snippet, "…hello world…");
    assert_eq!(search.items[0].document.id, "doc_1");
    assert!(!search.has_more(), "1 item at offset 2 of 3 leaves no more");
    let empty = client
        .search_knowledge(&KnowledgeSearchQuery::new("nothing"))
        .await
        .expect("empty search");
    assert_eq!(empty.total, 0);
    assert!(empty.items.is_empty());
    assert_eq!(empty.query, "nothing");

    // 404 keeps the token and maps to HttpStatus with the server's code/message.
    let missing = client
        .get_knowledge_base("kb_missing")
        .await
        .expect_err("missing base");
    match missing {
        ClientError::HttpStatus {
            status,
            code,
            message,
        } => {
            assert_eq!(status, 404);
            assert_eq!(code.as_deref(), Some("not_found"));
            assert_eq!(message.as_deref(), Some("resource not found"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(client.is_authenticated());
    // 400 keeps the token too.
    let invalid = client
        .rename_knowledge_base("kb_bad", " ")
        .await
        .expect_err("invalid rename");
    assert!(
        matches!(invalid, ClientError::HttpStatus { status: 400, .. }),
        "{invalid:?}"
    );
    assert!(client.is_authenticated());
    // 401 drops the stored token and returns Unauthenticated.
    let expired = client
        .list_knowledge_bases(20, 0, None)
        .await
        .expect_err("expired token");
    assert!(
        matches!(expired, ClientError::Unauthenticated(_)),
        "{expired:?}"
    );
    assert!(!client.is_authenticated());
    // Later calls fail locally without contacting the server.
    let no_token = client
        .get_knowledge_base("kb_1")
        .await
        .expect_err("no token");
    assert!(
        matches!(no_token, ClientError::Unauthenticated(_)),
        "{no_token:?}"
    );

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        16,
        "no request was sent for the local failures"
    );
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/knowledge/bases?limit=2&offset=1&q=rust+notes"
    );
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/knowledge/bases");
    assert_eq!(
        requests[2].body_json(),
        json!({ "name": "New base", "description": "Team notes" })
    );
    // Path ids are opaque single segments: `/`, spaces, `?` and `#` are percent-encoded.
    assert_eq!(requests[3].target, "/v1/knowledge/bases/kb%2F1%20x");
    assert_eq!(requests[4].method, "PATCH");
    assert_eq!(requests[4].target, "/v1/knowledge/bases/kb%2F1%20x");
    assert_eq!(requests[4].body_json(), json!({ "name": "Renamed base" }));
    assert_eq!(requests[5].method, "DELETE");
    assert_eq!(requests[5].target, "/v1/knowledge/bases/kb%2F1%20x");
    assert_eq!(requests[5].body.len(), 0);
    assert_eq!(
        requests[6].target,
        "/v1/knowledge/bases/kb%2F1%20x/documents?limit=20&offset=0"
    );
    assert_eq!(requests[7].method, "POST");
    assert_eq!(
        requests[7].target,
        "/v1/knowledge/bases/kb%2F1%20x/documents"
    );
    assert_eq!(
        requests[7].body_json(),
        json!({
            "title": "Runbook",
            "content": "hello world",
            "format": "markdown",
            "source": "wiki",
            "tags": ["ops", "runbook"]
        })
    );
    assert_eq!(
        requests[8].target,
        "/v1/knowledge/bases/kb%2F1%20x/documents/doc%3F%23"
    );
    assert_eq!(requests[9].method, "PATCH");
    assert_eq!(
        requests[9].target,
        "/v1/knowledge/bases/kb%2F1%20x/documents/doc%3F%23"
    );
    // Only the supplied update fields are sent (empty source is explicit to clear it).
    assert_eq!(
        requests[9].body_json(),
        json!({
            "title": "New title",
            "format": "text",
            "source": "",
            "tags": ["ops", "runbook"]
        })
    );
    assert_eq!(requests[10].method, "DELETE");
    assert_eq!(
        requests[10].target,
        "/v1/knowledge/bases/kb%2F1%20x/documents/doc%3F%23"
    );
    assert_eq!(
        requests[11].target,
        "/v1/knowledge/search?q=rust+notes&kb_id=kb%2F1+x&limit=5&offset=2"
    );
    assert_eq!(
        requests[12].target,
        "/v1/knowledge/search?q=nothing&limit=20&offset=0"
    );
    // Every authenticated knowledge request carried the bearer token.
    for request in &requests[1..] {
        assert_eq!(
            request.header("authorization"),
            Some("Bearer chiron_knowledge_token_0123456789"),
            "{request:?}"
        );
    }
}

#[tokio::test]
async fn malformed_knowledge_payloads_are_rejected_as_invalid_responses() {
    let bad_doc = doc_json("doc_1", "Runbook", "hello", "markdown"); // contentBytes says 5
    let mut wrong_bytes = bad_doc.clone();
    wrong_bytes["contentBytes"] = json!(4);
    let mut wrong_format = bad_doc.clone();
    wrong_format["format"] = json!("pdf");
    let mut too_long_title = bad_doc.clone();
    too_long_title["title"] = json!("t".repeat(201));
    let mut zero_content = bad_doc.clone();
    zero_content["content"] = json!("");
    zero_content["contentBytes"] = json!(0);
    let zero_limit_page = json!({"items": [], "total": 0, "limit": 0, "offset": 0});
    let mut total_too_small = json!({
        "items": [summary_json("doc_1", "Runbook", "markdown", 5)],
        "total": 0, "limit": 20, "offset": 0
    });
    total_too_small["total"] = json!(0);
    let blank_search_query = search_page("  ", json!([]), 0, 20, 0);

    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com")),
        StubResponse::json(200, envelope(wrong_bytes)),
        StubResponse::json(200, envelope(wrong_format)),
        StubResponse::json(200, envelope(too_long_title)),
        StubResponse::json(200, envelope(zero_content)),
        StubResponse::json(200, envelope(zero_limit_page.clone())),
        StubResponse::json(200, envelope(total_too_small)),
        StubResponse::json(200, envelope(blank_search_query)),
    ])
    .await;
    let client = client_for(&server);
    login_stub(&client).await;

    for result in [
        client
            .get_knowledge_document("kb/1", "doc_1")
            .await
            .map(|_| ()),
        client
            .get_knowledge_document("kb/1", "doc_2")
            .await
            .map(|_| ()),
        client
            .get_knowledge_document("kb/1", "doc_3")
            .await
            .map(|_| ()),
        client
            .get_knowledge_document("kb/1", "doc_4")
            .await
            .map(|_| ()),
        client.list_knowledge_bases(20, 0, None).await.map(|_| ()),
        client
            .list_knowledge_documents("kb/1", 20, 0, None)
            .await
            .map(|_| ()),
        client
            .search_knowledge(&KnowledgeSearchQuery::new("alpha"))
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(ClientError::InvalidResponse(_))),
            "malformed payload must be rejected: {result:?}"
        );
    }
    assert_eq!(server.request_count(), 8);
    // A 401 followed by a locally-failing call would be the only way past; nothing here
    // cleared the token because every error was a payload contract violation.
    assert!(client.is_authenticated());
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-knowledge-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn spawn_gateway(
    state: AppState,
) -> (String, oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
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

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

#[tokio::test]
async fn real_sqlite_gateway_and_client_round_trip_knowledge() {
    let dir = temp_dir("e2e");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let (base_url, shutdown, server) = spawn_gateway(state).await;
    let client = client_for_base(&base_url);

    // Real local-owner bootstrap against the SQLite-backed gateway.
    let owner = client.bootstrap_local().await.expect("bootstrap owner");
    assert_eq!(owner.role, "owner");
    assert!(client.is_authenticated());

    // Create two knowledge bases and read them back through the API.
    let first = client
        .create_knowledge_base(
            &CreateKnowledgeBaseRequest::new("  Engineering notes  ").with_description("Runbooks"),
        )
        .await
        .expect("create first base");
    assert_eq!(first.name, "Engineering notes");
    assert_eq!(first.description, "Runbooks");
    assert!(first.id.starts_with("kb_"));
    let second = client
        .create_knowledge_base(&CreateKnowledgeBaseRequest::new("Product docs"))
        .await
        .expect("create second base");
    let listed = client
        .list_knowledge_bases(20, 0, None)
        .await
        .expect("list bases");
    assert_eq!(listed.total, 2);
    assert_eq!(listed.items.len(), 2);
    let searched = client
        .list_knowledge_bases(20, 0, Some("runbooks"))
        .await
        .expect("filter bases");
    assert_eq!(searched.total, 1);
    assert_eq!(searched.items[0].id, first.id);
    let first_page = client
        .list_knowledge_bases(1, 0, None)
        .await
        .expect("first page");
    assert_eq!(first_page.items.len(), 1);
    assert!(first_page.has_more());
    let second_page = client
        .list_knowledge_bases(1, 1, None)
        .await
        .expect("second page");
    assert_eq!(second_page.items.len(), 1);
    assert!(second_page.items[0].id != first_page.items[0].id);
    assert_eq!(
        client
            .get_knowledge_base(&first.id)
            .await
            .expect("get base"),
        first
    );

    // Create two real documents; the gateway stores them in SQLite.
    let runbook = client
        .create_knowledge_document(
            &first.id,
            &CreateKnowledgeDocumentRequest::new(
                "  Deploy runbook  ",
                "Rotate keys, then restart the gateway.\nUse 100% care.",
            )
            .with_format("markdown")
            .with_source("wiki")
            .with_tags(["ops", " runbook ", "ops"]),
        )
        .await
        .expect("create runbook");
    assert_eq!(runbook.summary.title, "Deploy runbook");
    assert_eq!(runbook.summary.kb_id, first.id);
    assert_eq!(runbook.summary.tags, vec!["ops", "runbook"]);
    assert_eq!(runbook.summary.source.as_deref(), Some("wiki"));
    assert_eq!(runbook.summary.format, "markdown");
    assert_eq!(
        runbook.content,
        "Rotate keys, then restart the gateway.\nUse 100% care."
    );
    assert_eq!(runbook.summary.content_bytes, runbook.content.len() as u64);
    let other = client
        .create_knowledge_document(
            &second.id,
            &CreateKnowledgeDocumentRequest::new("Roadmap", "Rotate the roadmap quarterly.")
                .with_format("text"),
        )
        .await
        .expect("create second doc");
    assert_eq!(other.summary.format, "text");
    assert_eq!(other.summary.tags, Vec::<String>::new());

    let fetched = client
        .get_knowledge_document(&first.id, &runbook.summary.id)
        .await
        .expect("get runbook");
    assert_eq!(fetched, runbook);
    let documents = client
        .list_knowledge_documents(&first.id, 20, 0, None)
        .await
        .expect("list docs");
    assert_eq!(documents.total, 1);
    assert_eq!(documents.items, vec![runbook.summary.clone()]);
    let filtered = client
        .list_knowledge_documents(&first.id, 20, 0, Some("100%"))
        .await
        .expect("filter docs");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.items[0].id, runbook.summary.id);

    // Real keyword search: matches title and body, all terms required, snippets returned,
    // scoped by knowledge base and by user.
    let search = client
        .search_knowledge(&KnowledgeSearchQuery::new("rotate restart"))
        .await
        .expect("search");
    assert_eq!(search.total, 1, "{search:?}");
    assert_eq!(search.items[0].document.id, runbook.summary.id);
    assert!(
        search.items[0].snippet.contains("Rotate keys"),
        "{search:?}"
    );
    let in_first = client
        .search_knowledge(&KnowledgeSearchQuery::new("100%").with_kb_id(&first.id))
        .await
        .expect("search in base");
    assert_eq!(in_first.total, 1);
    assert_eq!(in_first.items[0].document.id, runbook.summary.id);
    let in_second = client
        .search_knowledge(&KnowledgeSearchQuery::new("rotate").with_kb_id(&second.id))
        .await
        .expect("search other base");
    assert_eq!(in_second.total, 1);
    assert_eq!(in_second.items[0].document.id, other.summary.id);
    let none = client
        .search_knowledge(&KnowledgeSearchQuery::new("zebra-unicorn"))
        .await
        .expect("empty search");
    assert_eq!(none.total, 0);
    assert!(none.items.is_empty());
    assert_eq!(none.query, "zebra-unicorn");

    // Update through the client really saves: a fresh GET returns the new values.
    let updated = client
        .update_knowledge_document(
            &first.id,
            &runbook.summary.id,
            &UpdateKnowledgeDocumentRequest::new()
                .with_title("Deploy checklist")
                .with_content("Rotate keys, then restart the gateway. Proofread twice.")
                .with_format("text")
                .with_source("runbook")
                .with_tags(["ops"]),
        )
        .await
        .expect("update doc");
    assert_eq!(updated.summary.title, "Deploy checklist");
    assert_eq!(updated.summary.format, "text");
    assert_eq!(updated.summary.source.as_deref(), Some("runbook"));
    assert_eq!(updated.summary.tags, vec!["ops"]);
    assert_eq!(
        updated.content,
        "Rotate keys, then restart the gateway. Proofread twice."
    );
    let reread = client
        .get_knowledge_document(&first.id, &runbook.summary.id)
        .await
        .expect("reread");
    assert_eq!(reread, updated);
    let renamed = client
        .rename_knowledge_base(&first.id, "Engineering handbook")
        .await
        .expect("rename base");
    assert_eq!(renamed.name, "Engineering handbook");
    assert_eq!(renamed.description, "Runbooks");
    assert_eq!(
        client
            .get_knowledge_base(&first.id)
            .await
            .expect("get renamed"),
        renamed
    );

    // Error semantics through the real HTTP stack: 400 / 404 keep the token.
    let blank = client
        .create_knowledge_base(&CreateKnowledgeBaseRequest::new("   "))
        .await
        .expect_err("blank name must be 400");
    assert!(
        matches!(blank, ClientError::HttpStatus { status: 400, .. }),
        "{blank:?}"
    );
    let oversized = client
        .update_knowledge_document(
            &first.id,
            &runbook.summary.id,
            &UpdateKnowledgeDocumentRequest::new().with_content("z".repeat(32 * 1024 + 1)),
        )
        .await
        .expect_err("oversized body must be 400");
    assert!(
        matches!(oversized, ClientError::HttpStatus { status: 400, .. }),
        "{oversized:?}"
    );
    let blank_search = client
        .search_knowledge(&KnowledgeSearchQuery::new("   "))
        .await
        .expect_err("blank query must be 400");
    assert!(
        matches!(blank_search, ClientError::HttpStatus { status: 400, .. }),
        "{blank_search:?}"
    );
    let missing_base = client
        .get_knowledge_base("kb_missing")
        .await
        .expect_err("missing base");
    assert!(
        matches!(missing_base, ClientError::HttpStatus { status: 404, .. }),
        "{missing_base:?}"
    );
    let wrong_base = client
        .get_knowledge_document(&second.id, &runbook.summary.id)
        .await
        .expect_err("document in the wrong base");
    assert!(
        matches!(wrong_base, ClientError::HttpStatus { status: 404, .. }),
        "{wrong_base:?}"
    );
    let missing_kb_search = client
        .search_knowledge(&KnowledgeSearchQuery::new("rotate").with_kb_id("kb_missing"))
        .await
        .expect_err("search in missing base");
    assert!(
        matches!(
            missing_kb_search,
            ClientError::HttpStatus { status: 404, .. }
        ),
        "{missing_kb_search:?}"
    );
    assert!(
        client.is_authenticated(),
        "4xx responses must not clear the token"
    );
    // The failed oversized update did not change the stored document.
    assert_eq!(
        client
            .get_knowledge_document(&first.id, &runbook.summary.id)
            .await
            .expect("still there"),
        updated
    );

    // Delete the document: it disappears from reads and search hits.
    client
        .delete_knowledge_document(&first.id, &runbook.summary.id)
        .await
        .expect("delete doc");
    let gone = client
        .get_knowledge_document(&first.id, &runbook.summary.id)
        .await
        .expect_err("deleted doc");
    assert!(
        matches!(gone, ClientError::HttpStatus { status: 404, .. }),
        "{gone:?}"
    );
    let after_delete = client
        .search_knowledge(&KnowledgeSearchQuery::new("proofread"))
        .await
        .expect("search after delete");
    assert_eq!(
        after_delete.total, 0,
        "deleted document must not be searchable"
    );

    // Delete the knowledge base: its remaining documents go with it.
    client
        .delete_knowledge_base(&first.id)
        .await
        .expect("delete base");
    let gone_base = client
        .get_knowledge_base(&first.id)
        .await
        .expect_err("deleted base");
    assert!(
        matches!(gone_base, ClientError::HttpStatus { status: 404, .. }),
        "{gone_base:?}"
    );
    let remaining = client
        .list_knowledge_bases(20, 0, None)
        .await
        .expect("list after delete");
    assert_eq!(remaining.total, 1);
    assert_eq!(remaining.items[0].id, second.id);

    // The data was really persisted in the SQLite file on disk, not kept only in the client
    // or the HTTP layer: read it with a separate store connection.
    drop(client);
    drop(store);
    let _ = shutdown.send(());
    server.await.expect("gateway task");
    let on_disk = SqliteStore::open(&path).expect("reopen sqlite file");
    let owner = KnowledgeOwner::new(
        owner.id.clone(),
        owner
            .tenant_id
            .expect("tenant")
            .try_into()
            .expect("tenant fits i64"),
    );
    let bases = on_disk
        .list_knowledge_bases(&owner, 20, 0, None)
        .expect("list on disk");
    assert_eq!(bases.total, 1);
    assert_eq!(bases.items[0].name, "Product docs");
    let docs = on_disk
        .list_knowledge_documents(&owner, &second.id, 20, 0, None)
        .expect("list docs on disk")
        .expect("base exists on disk");
    assert_eq!(docs.total, 1);
    assert_eq!(docs.items[0].id, other.summary.id);
    drop(on_disk);
    let _ = std::fs::remove_dir_all(&dir);
}
