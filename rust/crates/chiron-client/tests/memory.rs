#![cfg(not(target_arch = "wasm32"))]

//! Memory client coverage: URL / body planning, DTO parsing, error mapping, 401 token
//! clearing, and a real SQLite + gateway + client round trip (CRUD, search, isolation, purge,
//! validation, RBAC, persistence).

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, CreateSessionRequest, HttpChironClient,
    MemoryCreateRequest, MemoryItem, MemoryKind, MemoryPurgeRequest, MemoryQuery, MemoryScope,
    MemoryUpdateRequest,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_store::SqliteStore;
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "memory-client-password";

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

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn item_json(id: &str, content: &str) -> Value {
    json!({
        "id": id,
        "content": content,
        "kind": "fact",
        "scope": "user",
        "sessionId": null,
        "tags": ["a"],
        "source": "manual",
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_001_i64
    })
}

fn item(id: &str, content: &str) -> MemoryItem {
    MemoryItem {
        id: id.to_owned(),
        content: content.to_owned(),
        kind: MemoryKind::Fact,
        scope: MemoryScope::User,
        session_id: None,
        tags: vec!["a".to_owned()],
        source: "manual".to_owned(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_001,
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-memory-{label}-{}-{nanos}",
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

async fn stop_gateway(shutdown_tx: oneshot::Sender<()>, server: JoinHandle<()>) {
    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

#[tokio::test]
async fn sqlite_gateway_client_memory_round_trip() {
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
    let (base, shutdown_tx, server) = start_gateway(state).await;

    let alice = client_for_base(&base);
    alice
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");
    let bob = client_for_base(&base);
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");
    let reader = client_for_base(&base);
    reader
        .login("reader@example.com", PASSWORD)
        .await
        .expect("reader login");

    // 初始为空：真实空列表（不是错误）。
    let empty = alice
        .list_memories(&MemoryQuery::new())
        .await
        .expect("empty list");
    assert_eq!(empty.total, 0);
    assert!(empty.items.is_empty());
    assert_eq!(empty.limit, 20);
    assert_eq!(empty.offset, 0);

    // 建会话，用于会话级记忆（会话的 owner 是 alice）。
    let session = alice
        .create_session(&CreateSessionRequest::new("memory e2e"))
        .await
        .expect("create session");

    // 创建：用户级偏好 + 会话级摘要。
    let created = alice
        .create_memory(
            &MemoryCreateRequest::new(
                "Prefers keyword search over vectors",
                MemoryKind::Preference,
                MemoryScope::User,
            )
            .with_tags(["search", "#ui", "ui"]),
        )
        .await
        .expect("create user memory");
    assert_eq!(created.content, "Prefers keyword search over vectors");
    assert_eq!(created.kind, MemoryKind::Preference);
    assert_eq!(created.scope, MemoryScope::User);
    assert_eq!(created.session_id, None);
    assert_eq!(created.tags, vec!["search", "ui"]);
    assert_eq!(created.source, "manual");
    assert!(created.created_at > 0);
    let user_memory_id = created.id.clone();

    let session_memory = alice
        .create_memory(
            &MemoryCreateRequest::new(
                "Decision: keep LIKE-based keyword search",
                MemoryKind::Summary,
                MemoryScope::Session,
            )
            .with_session_id(&session.id)
            .with_tags(["decision"]),
        )
        .await
        .expect("create session memory");
    assert_eq!(session_memory.scope, MemoryScope::Session);
    assert_eq!(
        session_memory.session_id.as_deref(),
        Some(session.id.as_str())
    );
    let session_memory_id = session_memory.id.clone();

    // 列表 / 过滤 / 关键词 / 分页。
    let all = alice
        .list_memories(&MemoryQuery::new())
        .await
        .expect("list all");
    assert_eq!(all.total, 2);
    assert_eq!(all.limit, 20);
    assert_eq!(all.offset, 0);
    assert_eq!(all.items.len(), 2);

    let prefs = alice
        .list_memories(&MemoryQuery::new().with_kind(MemoryKind::Preference))
        .await
        .expect("kind filter");
    assert_eq!(prefs.total, 1);
    assert_eq!(prefs.items[0].id, user_memory_id);

    let session_only = alice
        .list_memories(&MemoryQuery::new().with_scope(MemoryScope::Session))
        .await
        .expect("scope filter");
    assert_eq!(session_only.total, 1);
    assert_eq!(session_only.items[0].id, session_memory_id);

    let by_session = alice
        .list_memories(
            &MemoryQuery::new()
                .with_scope(MemoryScope::Session)
                .with_session_id(&session.id),
        )
        .await
        .expect("session filter");
    assert_eq!(by_session.total, 1);

    let keyword = alice
        .list_memories(&MemoryQuery::new().with_search("keyword vectors"))
        .await
        .expect("keyword filter");
    assert_eq!(keyword.total, 1);
    assert_eq!(keyword.items[0].id, user_memory_id);

    let no_hit = alice
        .list_memories(&MemoryQuery::new().with_search("semantic-embedding"))
        .await
        .expect("no match");
    assert_eq!(no_hit.total, 0);
    assert!(no_hit.items.is_empty());

    let first_page = alice
        .list_memories(&MemoryQuery::new().with_pagination(1, 0))
        .await
        .expect("page one");
    let second_page = alice
        .list_memories(&MemoryQuery::new().with_pagination(1, 1))
        .await
        .expect("page two");
    assert_eq!(first_page.total, 2);
    assert_eq!(first_page.items.len(), 1);
    assert_eq!(second_page.items.len(), 1);
    assert_ne!(first_page.items[0].id, second_page.items[0].id);

    // 读取单条 / 真实 PATCH。
    let fetched = alice.get_memory(&user_memory_id).await.expect("get");
    assert_eq!(fetched, created);
    let updated = alice
        .update_memory(
            &user_memory_id,
            &MemoryUpdateRequest::new()
                .with_content("Prefers SQLite LIKE keyword search")
                .with_kind(MemoryKind::Note)
                .with_tags(["db"]),
        )
        .await
        .expect("update");
    assert_eq!(updated.content, "Prefers SQLite LIKE keyword search");
    assert_eq!(updated.kind, MemoryKind::Note);
    assert_eq!(updated.tags, vec!["db"]);
    assert_eq!(updated.scope, created.scope);
    assert_eq!(updated.created_at, created.created_at);
    assert!(updated.updated_at >= created.updated_at);

    // 旧关键词不再命中。
    let old_keyword = alice
        .list_memories(&MemoryQuery::new().with_search("vectors"))
        .await
        .expect("old keyword");
    assert_eq!(old_keyword.total, 0);

    // 400 校验错误：客户端保持登录；不写入任何内容。
    let invalid = alice
        .create_memory(&MemoryCreateRequest::new(
            "   ",
            MemoryKind::Fact,
            MemoryScope::User,
        ))
        .await
        .expect_err("blank content");
    assert!(
        matches!(invalid, ClientError::HttpStatus { status: 400, .. }),
        "{invalid}"
    );
    let invalid_limit = alice
        .list_memories(&MemoryQuery::new().with_pagination(101, 0))
        .await
        .expect_err("limit over max");
    assert!(
        matches!(invalid_limit, ClientError::HttpStatus { status: 400, .. }),
        "{invalid_limit}"
    );
    let invalid_update = alice
        .update_memory(&user_memory_id, &MemoryUpdateRequest::new())
        .await
        .expect_err("empty update");
    assert!(
        matches!(invalid_update, ClientError::HttpStatus { status: 400, .. }),
        "{invalid_update}"
    );
    let bad_session = alice
        .create_memory(
            &MemoryCreateRequest::new("x", MemoryKind::Note, MemoryScope::Session)
                .with_session_id("sess_missing"),
        )
        .await
        .expect_err("foreign / missing session");
    assert!(
        matches!(bad_session, ClientError::HttpStatus { status: 400, .. }),
        "{bad_session}"
    );
    assert!(alice.is_authenticated());

    // 跨用户隔离：bob 看不到、读不到、改不到、删不到、purge 不到 alice 的条目。
    let bob_list = bob
        .list_memories(&MemoryQuery::new())
        .await
        .expect("bob list");
    assert_eq!(bob_list.total, 0);
    let bob_search = bob
        .list_memories(&MemoryQuery::new().with_search("keyword"))
        .await
        .expect("bob search");
    assert_eq!(bob_search.total, 0);
    for error in [
        bob.get_memory(&user_memory_id).await.expect_err("bob get"),
        bob.update_memory(
            &user_memory_id,
            &MemoryUpdateRequest::new().with_content("stolen"),
        )
        .await
        .expect_err("bob update"),
        bob.delete_memory(&user_memory_id)
            .await
            .expect_err("bob delete"),
    ] {
        assert!(
            matches!(error, ClientError::HttpStatus { status: 404, .. }),
            "{error}"
        );
    }
    assert!(bob.is_authenticated());
    assert_eq!(
        bob.purge_memories(&MemoryPurgeRequest::all())
            .await
            .expect("bob purge"),
        0
    );
    let alice_still = alice
        .get_memory(&user_memory_id)
        .await
        .expect("alice memory still there");
    assert_eq!(alice_still.content, "Prefers SQLite LIKE keyword search");

    // readonly：读可以（空），写 403 且令牌保留。
    let reader_list = reader
        .list_memories(&MemoryQuery::new())
        .await
        .expect("reader list");
    assert_eq!(reader_list.total, 0);
    let reader_create = reader
        .create_memory(&MemoryCreateRequest::new(
            "nope",
            MemoryKind::Fact,
            MemoryScope::User,
        ))
        .await
        .expect_err("reader create");
    assert!(
        matches!(reader_create, ClientError::HttpStatus { status: 403, .. }),
        "{reader_create}"
    );
    assert!(reader.is_authenticated());

    // purge：先按 kind 删除一条，再全量删除；返回真实删除行数。
    let purged = alice
        .purge_memories(&MemoryPurgeRequest::all().with_kind(MemoryKind::Note))
        .await
        .expect("purge notes");
    assert_eq!(purged, 1);
    let remaining = alice
        .list_memories(&MemoryQuery::new())
        .await
        .expect("remaining");
    assert_eq!(remaining.total, 1);
    assert_eq!(remaining.items[0].id, session_memory_id);

    // 为持久化检查再创建一条用户级记忆。
    let persisted = alice
        .create_memory(&MemoryCreateRequest::new(
            "survives restart",
            MemoryKind::Fact,
            MemoryScope::User,
        ))
        .await
        .expect("create persisted");
    let persisted_id = persisted.id.clone();

    // 重启：重新打开 SQLite 并重建网关；登录后仍能读到记忆。
    stop_gateway(shutdown_tx, server).await;
    drop(alice);
    drop(bob);
    drop(reader);
    let reopened = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&reopened));
    let (base, shutdown_tx, server) = start_gateway(state).await;
    let restarted = client_for_base(&base);
    restarted
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login after restart");
    let after_restart = restarted
        .list_memories(&MemoryQuery::new())
        .await
        .expect("list after restart");
    assert_eq!(after_restart.total, 2);
    let still_there = restarted
        .get_memory(&persisted_id)
        .await
        .expect("memory after restart");
    assert_eq!(still_there.content, "survives restart");
    assert_eq!(
        restarted
            .purge_memories(&MemoryPurgeRequest::all())
            .await
            .expect("purge all"),
        2
    );
    assert_eq!(
        restarted
            .list_memories(&MemoryQuery::new())
            .await
            .expect("empty after purge")
            .total,
        0
    );

    // 登出后本地即未认证，不再发请求。
    restarted.logout().await.expect("logout");
    assert!(!restarted.is_authenticated());
    assert!(matches!(
        restarted.list_memories(&MemoryQuery::new()).await,
        Err(ClientError::Unauthenticated(_))
    ));

    stop_gateway(shutdown_tx, server).await;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn memory_requests_encode_urls_and_bodies_and_map_auth_errors() {
    let server = StubServer::start(vec![
        // authenticate for the subsequent memory calls
        StubResponse::json(
            200,
            envelope(json!({
                "token": "chiron_memory_token_0123456789",
                "user": user_json("alice@example.com", "member")
            })),
        ),
        // list
        StubResponse::json(
            200,
            envelope(json!({
                "items": [item_json("mem_1", "first")],
                "total": 1,
                "limit": 5,
                "offset": 2
            })),
        ),
        // get (id contains characters that must be percent-encoded)
        StubResponse::json(200, envelope(item_json("mem/1", "first"))),
        // create
        StubResponse::json(
            201,
            envelope({
                let mut value = item_json("mem_2", "second");
                value["scope"] = json!("session");
                value["sessionId"] = json!("sess_1");
                value
            }),
        ),
        // update
        StubResponse::json(200, envelope(item_json("mem_2", "second updated"))),
        // delete (204)
        StubResponse::empty(204),
        // purge
        StubResponse::json(200, envelope(json!({ "deleted": 3 }))),
        // 401 then no further request
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    let user = client
        .bootstrap_local()
        .await
        .expect("bootstrap through stub");
    assert_eq!(user.id, "usr_1");

    let query = MemoryQuery::new()
        .with_kind(MemoryKind::Fact)
        .with_scope(MemoryScope::Session)
        .with_session_id("sess/1?x=1")
        .with_search("a b&c")
        .with_pagination(5, 2);
    let page = client.list_memories(&query).await.expect("list");
    assert_eq!(page.total, 1);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0], item("mem_1", "first"));
    assert_eq!(page.limit, 5);
    assert_eq!(page.offset, 2);

    let fetched = client.get_memory("mem/1 ?#").await.expect("get");
    assert_eq!(fetched.id, "mem/1");

    let create_request = MemoryCreateRequest::new("second", MemoryKind::Fact, MemoryScope::Session)
        .with_session_id("sess_1")
        .with_tags(["a", "b"]);
    let created = client.create_memory(&create_request).await.expect("create");
    assert_eq!(created.scope, MemoryScope::Session);
    assert_eq!(created.session_id.as_deref(), Some("sess_1"));

    let updated = client
        .update_memory(
            "mem_2",
            &MemoryUpdateRequest::new()
                .with_content("second updated")
                .with_tags(["only"]),
        )
        .await
        .expect("update");
    assert_eq!(updated.content, "second updated");
    let _ = updated;

    client.delete_memory("mem_2").await.expect("delete");
    let deleted = client
        .purge_memories(
            &MemoryPurgeRequest::all()
                .with_scope(MemoryScope::Session)
                .with_kind(MemoryKind::Note)
                .with_session_id("sess_2"),
        )
        .await
        .expect("purge");
    assert_eq!(deleted, 3);

    // 401 clears the token; the next call fails locally without another request.
    let unauthorized = client
        .list_memories(&MemoryQuery::new())
        .await
        .expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let count_before = server.request_count();
    let after = client
        .list_memories(&MemoryQuery::new())
        .await
        .expect_err("local auth");
    assert!(matches!(after, ClientError::Unauthenticated(_)), "{after}");
    assert_eq!(
        server.request_count(),
        count_before,
        "no request after local sign-out"
    );

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        8,
        "bootstrap + list/get/create/update/delete/purge + 401"
    );
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");

    let list = &requests[1];
    assert_eq!(list.method, "GET");
    assert_eq!(
        list.target,
        "/v1/memories?limit=5&offset=2&kind=fact&scope=session&session_id=sess%2F1%3Fx%3D1&q=a+b%26c"
    );
    assert_eq!(
        list.header("authorization"),
        Some("Bearer chiron_memory_token_0123456789")
    );

    let get = &requests[2];
    assert_eq!(get.method, "GET");
    assert_eq!(get.target, "/v1/memories/mem%2F1%20%3F%23");

    let create = &requests[3];
    assert_eq!(create.method, "POST");
    assert_eq!(create.target, "/v1/memories");
    let create_body = create.body_json();
    assert_eq!(create_body["content"], "second");
    assert_eq!(create_body["kind"], "fact");
    assert_eq!(create_body["scope"], "session");
    assert_eq!(create_body["sessionId"], "sess_1");
    assert_eq!(create_body["tags"], json!(["a", "b"]));
    assert!(
        create_body.get("source").is_none(),
        "source is server-controlled"
    );

    let update = &requests[4];
    assert_eq!(update.method, "PATCH");
    assert_eq!(update.target, "/v1/memories/mem_2");
    let update_body = update.body_json();
    assert_eq!(update_body["content"], "second updated");
    assert_eq!(update_body["tags"], json!(["only"]));
    assert!(
        update_body.get("kind").is_none(),
        "absent fields are omitted"
    );
    assert!(update_body.get("scope").is_none());
    assert!(update_body.get("sessionId").is_none());

    let delete = &requests[5];
    assert_eq!(delete.method, "DELETE");
    assert_eq!(delete.target, "/v1/memories/mem_2");

    let purge = &requests[6];
    assert_eq!(purge.method, "POST");
    assert_eq!(purge.target, "/v1/memories/purge");
    let purge_body = purge.body_json();
    assert_eq!(
        purge_body,
        json!({
            "confirm": true,
            "kind": "note",
            "scope": "session",
            "sessionId": "sess_2"
        })
    );

    let failed = &requests[7];
    assert_eq!(failed.method, "GET");
    assert_eq!(failed.target, "/v1/memories?limit=20&offset=0");
}

#[tokio::test]
async fn memory_error_statuses_map_to_http_status_and_keep_token() {
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            envelope(json!({
                "token": "chiron_memory_token_0123456789",
                "user": user_json("alice@example.com", "member")
            })),
        ),
        StubResponse::json(400, error_body("bad_request", "memory payload is invalid")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client.bootstrap_local().await.expect("bootstrap");

    let bad_request = client
        .create_memory(&MemoryCreateRequest::new(
            "x",
            MemoryKind::Fact,
            MemoryScope::User,
        ))
        .await
        .expect_err("400");
    assert!(
        matches!(bad_request, ClientError::HttpStatus { status: 400, .. }),
        "{bad_request}"
    );
    let not_found = client.get_memory("missing").await.expect_err("404");
    assert!(
        matches!(not_found, ClientError::HttpStatus { status: 404, .. }),
        "{not_found}"
    );
    let internal = client
        .list_memories(&MemoryQuery::new())
        .await
        .expect_err("500");
    assert!(
        matches!(internal, ClientError::HttpStatus { status: 500, .. }),
        "{internal}"
    );
    assert!(
        client.is_authenticated(),
        "400/404/500 never clear the token"
    );
}
