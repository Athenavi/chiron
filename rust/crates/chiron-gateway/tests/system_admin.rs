//! Admin 系统 / 诊断 / 监控 / 服务接口的真实集成测试。
//!
//! 使用真实 SQLite + `AppState` + axum router，不访问网络、不使用假指标。覆盖：
//! 401/403（含 API Key 仍被拒绝）、owner/admin 可读、租户级计数隔离、真实插入数据与计数
//! 一致、能力 flags 随注入状态变化、设置 restartPending、无存储 503 与查询失败 500 的
//! fail-closed 固定错误，以及响应不泄露数据库路径 / 凭据 / 业务内容。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_engine::Provider;
use chiron_engine::workspace::Workspace;
use chiron_engine::{MockProvider, MockStep};
use chiron_gateway::AppState;
use chiron_gateway::auth::{AuthStore, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_gateway::system_admin::{
    ADMIN_DATABASE_STATUS_PATH, ADMIN_DIAGNOSTICS_PATH, ADMIN_DIAGNOSTICS_SUMMARY_PATH,
    ADMIN_MONITOR_OVERVIEW_PATH, ADMIN_SERVICE_PATH, ADMIN_SYSTEM_PATH,
    ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES, ERROR_CODE_SYSTEM_UNAVAILABLE,
    ERROR_MESSAGE_SYSTEM_STORE_UNAVAILABLE,
};
use chiron_store::{
    NewMessage, NewSession, SCHEMA_VERSION, SessionScope, SqliteStore, UserUpdate, now_ms,
};
use http_body_util::BodyExt;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50003";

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
            serde_json::to_vec(body).expect("body must serialize"),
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

async fn get(app: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
    call(app, with_token(request("GET", uri), token)).await
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["message"].is_string(), "{body}");
}

fn new_user(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: None,
    }
}

fn add_user(
    state: &AppState,
    store: &SqliteStore,
    email: &str,
    role: &str,
    tenant: i64,
) -> (String, String) {
    let created = state
        .auth_store()
        .create_user(new_user(email, role))
        .expect("create gateway user");
    if tenant != 1 {
        store
            .update_user(&created.id, UserUpdate::new().with_tenant_id(tenant))
            .expect("move user into tenant");
    }
    let token = state.auth_store().issue_token(&created);
    (created.id, token)
}

struct Fixture {
    app: Router,
    store: Arc<SqliteStore>,
    dir: tempfile::TempDir,
    owner: String,
    admin: String,
    member: String,
    readonly: String,
    t2_owner: String,
    owner_id: String,
    t2_owner_id: String,
}

fn seeded() -> Fixture {
    let dir = tempfile::tempdir().expect("create temp dir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("store.sqlite3")).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let (owner_id, owner) = add_user(&state, &store, "owner@example.com", "owner", 1);
    let (_, admin) = add_user(&state, &store, "admin@example.com", "admin", 1);
    let (_, member) = add_user(&state, &store, "member@example.com", "member", 1);
    let (_, readonly) = add_user(&state, &store, "readonly@example.com", "readonly", 1);
    let (t2_owner_id, t2_owner) = add_user(&state, &store, "t2owner@example.com", "owner", 2);
    Fixture {
        app: app_from(state),
        store,
        dir,
        owner,
        admin,
        member,
        readonly,
        t2_owner,
        owner_id,
        t2_owner_id,
    }
}

fn create_session_with_messages(
    store: &SqliteStore,
    owner_id: &str,
    tenant: i64,
    title: &str,
    messages: &[&str],
) -> String {
    let scope = SessionScope::new(owner_id, tenant);
    let session = store
        .create_session(NewSession::new(scope.clone(), title))
        .expect("create session");
    for message in messages {
        store
            .append_message_for(&scope, &session.id, NewMessage::new("user", *message))
            .expect("append message");
    }
    session.id
}

/// 直接向真实 SQLite 插入每租户一行的诊断测试数据；所有外键/作用域触发器都保持开启。
fn insert_tenant_rows(conn: &Connection, tenant: i64, user: &str, session_id: &str, turn_id: &str) {
    let now = now_ms();
    let expires_at = now + 60_000;
    let suffix = tenant.to_string();
    let sha = "0".repeat(64);
    let key_hash = format!("{tenant:064x}");
    let device_key_id = "0".repeat(32);

    conn.execute(
        "INSERT INTO turns (id, session_id, status, started_at, finished_at, error, model,
                            input_tokens, output_tokens)
         VALUES (?1, ?2, 'completed', ?3, ?3, NULL, NULL, NULL, NULL)",
        params![turn_id, session_id, now],
    )
    .expect("insert turn");
    conn.execute(
        "INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
         VALUES (?1, ?2, 'test', '{}', ?3)",
        params![session_id, turn_id, now],
    )
    .expect("insert run event");
    conn.execute(
        "INSERT INTO notifications (id, tenant_id, user_id, kind, session_id, turn_id, detail,
                                    dedupe_key, read_at, created_at)
         VALUES (?1, ?2, ?3, 'turn_failed', ?4, ?5, NULL, 'diag-key', NULL, ?6)",
        params![
            format!("notif-{suffix}"),
            tenant,
            user,
            session_id,
            turn_id,
            now
        ],
    )
    .expect("insert notification");
    conn.execute(
        "INSERT INTO memories (id, tenant_id, user_id, content, kind, scope, session_id, tags,
                               source, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'diag-memory', 'fact', 'user', NULL, '[]', 'manual', ?4, ?4)",
        params![format!("mem-{suffix}"), tenant, user, now],
    )
    .expect("insert memory");
    conn.execute(
        "INSERT INTO knowledge_bases (id, tenant_id, user_id, name, description, created_at,
                                      updated_at)
         VALUES (?1, ?2, ?3, 'diag-kb', '', ?4, ?4)",
        params![format!("kb-{suffix}"), tenant, user, now],
    )
    .expect("insert knowledge base");
    conn.execute(
        "INSERT INTO knowledge_documents (id, kb_id, tenant_id, user_id, title, content, format,
                                          source, tags, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'diag-doc', 'diag-content', 'text', NULL, '[]', ?5, ?5)",
        params![
            format!("doc-{suffix}"),
            format!("kb-{suffix}"),
            tenant,
            user,
            now
        ],
    )
    .expect("insert knowledge document");
    conn.execute(
        "INSERT INTO knowledge_chunks (id, doc_id, kb_id, tenant_id, user_id, chunk_index,
                                       content, content_hash, char_count, byte_count, char_offset,
                                       byte_offset, heading, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, 'diag-content', '0123456789abcdef', 1, 1, 0, 0, NULL, ?6)",
        params![
            format!("chunk-{suffix}"),
            format!("doc-{suffix}"),
            format!("kb-{suffix}"),
            tenant,
            user,
            now
        ],
    )
    .expect("insert knowledge chunk");
    conn.execute(
        "INSERT INTO ingest_jobs (id, doc_id, kb_id, tenant_id, user_id, status, total_chunks,
                                  processed_chunks, progress, error, created_at, started_at,
                                  finished_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', 0, 0, 0, NULL, ?6, NULL, NULL, ?6)",
        params![
            format!("job-{suffix}"),
            format!("doc-{suffix}"),
            format!("kb-{suffix}"),
            tenant,
            user,
            now
        ],
    )
    .expect("insert ingest job");
    conn.execute(
        "INSERT INTO media_assets (id, tenant_id, user_id, filename, media_type, size, sha256,
                                   storage_key, created_at)
         VALUES (?1, ?2, ?3, 'diag.txt', 'text/plain', 1, ?4, ?5, ?6)",
        params![
            format!("media-{suffix}"),
            tenant,
            user,
            sha,
            format!("blob_diag_{tenant}"),
            now
        ],
    )
    .expect("insert media asset");
    conn.execute(
        "INSERT INTO attachments (id, tenant_id, user_id, session_id, message_id, filename,
                                  media_type, size, sha256, storage_key, created_at)
         VALUES (?1, ?2, ?3, ?4, NULL, 'diag.txt', 'text/plain', 1, ?5, ?6, ?7)",
        params![
            format!("att-{suffix}"),
            tenant,
            user,
            session_id,
            sha,
            format!("att_diag_{tenant}"),
            now
        ],
    )
    .expect("insert attachment");
    conn.execute(
        "INSERT INTO agents (id, tenant_id, user_id, name, name_key, description, instructions,
                             model, tools, visibility, enabled, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'diag-agent', 'diag-agent', '', 'diag', NULL, '[]', 'private', 1,
                 ?4, ?4)",
        params![format!("agent-{suffix}"), tenant, user, now],
    )
    .expect("insert agent");
    conn.execute(
        "INSERT INTO skills (id, tenant_id, user_id, name, name_key, description, instructions,
                             source, tags, enabled, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'diag-skill', 'diag-skill', '', 'diag', 'manual', '[]', 1, ?4, ?4)",
        params![format!("skill-{suffix}"), tenant, user, now],
    )
    .expect("insert skill");
    conn.execute(
        "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
         VALUES (?1, ?2, 'diag-tool', 0, ?3)",
        params![tenant, user, now],
    )
    .expect("insert tool preference");
    conn.execute(
        "INSERT INTO mcp_servers (tenant_id, id, program, args, env, enabled, enabled_tools,
                                  disabled_tools, approval_policy, request_timeout_ms,
                                  call_timeout_ms, shutdown_timeout_ms, max_frame_bytes,
                                  max_total_output_bytes, max_in_flight, max_tools_list_pages,
                                  max_tools, max_result_chars, created_at, updated_at)
         VALUES (?1, 'diag', 'diag-program', '[]', '[]', 1, '[]', '[]', 'require_for_all', 1000,
                 1000, 1000, 1024, 4096, 1, 1, 1, 1, ?2, ?2)",
        params![tenant, now],
    )
    .expect("insert mcp server");
    conn.execute(
        "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix,
                               scopes, created_at, last_used_at, revoked_at)
         VALUES (?1, ?2, ?3, 'diag-key', ?4, 'chiron_', 'diag', '[\"chat:read\"]', ?5, NULL, NULL)",
        params![format!("apikey-{suffix}"), tenant, user, key_hash, now],
    )
    .expect("insert api key");
    conn.execute(
        "INSERT INTO audit_events (id, tenant_id, actor_user_id, action, target_type, target_id,
                                   details, created_at)
         VALUES (?1, ?2, ?3, 'diag.test', 'system', '', '{}', ?4)",
        params![format!("audit-{suffix}"), tenant, user, now],
    )
    .expect("insert audit event");
    conn.execute(
        "INSERT INTO devices (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                              created_at, updated_at, last_seen_at, revoked_at, revoked_by)
         VALUES (?1, ?2, 'diag-device', 'ed25519', ?3, 'pk', ?4, ?4, NULL, NULL, NULL)",
        params![tenant, user, device_key_id, now],
    )
    .expect("insert device");
    conn.execute(
        "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
         VALUES (?1, ?2, '{\"theme\":\"chiron-dark\",\"language\":\"zh-CN\"}', ?3)",
        params![tenant, user, now],
    )
    .expect("insert user preference");
    conn.execute(
        "INSERT INTO turn_approvals (id, turn_id, session_id, tenant_id, user_id, status,
                                     tool_call_id, tool_name, arguments, edited_arguments, decision,
                                     decision_reason, recovery_policy, recovery_reason, created_at,
                                     updated_at, expires_at, decided_at, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'waiting_approval', 'call-1', 'diag-tool', '{}', NULL, NULL,
                 NULL, 'expire', NULL, ?6, ?6, ?7, NULL, NULL)",
        params![
            format!("approval-{suffix}"),
            turn_id,
            session_id,
            tenant,
            user,
            now,
            expires_at
        ],
    )
    .expect("insert turn approval");
}

struct Counted {
    fixture: Fixture,
    tenant1_session: String,
    tenant2_session: String,
}

fn counted() -> Counted {
    let fixture = seeded();
    let tenant1_session = create_session_with_messages(
        &fixture.store,
        &fixture.owner_id,
        1,
        "tenant-one-a",
        &["first", "second"],
    );
    create_session_with_messages(
        &fixture.store,
        &fixture.owner_id,
        1,
        "tenant-one-b",
        &["third"],
    );
    let tenant2_session = create_session_with_messages(
        &fixture.store,
        &fixture.t2_owner_id,
        2,
        "tenant-two",
        &["other tenant"],
    );

    let conn =
        Connection::open(fixture.dir.path().join("store.sqlite3")).expect("open diagnostic db");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign keys");
    insert_tenant_rows(&conn, 1, &fixture.owner_id, &tenant1_session, "turn-t1");
    insert_tenant_rows(&conn, 2, &fixture.t2_owner_id, &tenant2_session, "turn-t2");
    Counted {
        fixture,
        tenant1_session,
        tenant2_session,
    }
}

#[tokio::test]
async fn admin_read_endpoints_require_login_and_admin_role_and_reject_api_keys() {
    let f = seeded();
    let endpoints = [
        ADMIN_SYSTEM_PATH,
        ADMIN_DIAGNOSTICS_PATH,
        ADMIN_DIAGNOSTICS_SUMMARY_PATH,
        ADMIN_MONITOR_OVERVIEW_PATH,
        ADMIN_SERVICE_PATH,
        ADMIN_DATABASE_STATUS_PATH,
    ];

    for path in endpoints {
        let (status, body) = call(&f.app, request("GET", path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }
    for token in [&f.member, &f.readonly] {
        for path in endpoints {
            let (status, body) = get(&f.app, path, token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            assert_error(&body, ERROR_CODE_FORBIDDEN);
        }
    }
    for token in [&f.owner, &f.admin] {
        for path in endpoints {
            let (status, body) = get(&f.app, path, token).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        }
    }

    // API Keys cannot carry admin:read; an owner's key must still be rejected.
    let (status, created) = call(
        &f.app,
        with_token(
            json_request(
                "POST",
                "/v1/api-keys",
                &json!({ "name": "diagnostics-test", "scopes": ["chat:read"] }),
            ),
            &f.owner,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let key = created["data"]["key"]
        .as_str()
        .expect("create response must carry the plaintext key once")
        .to_owned();
    let (status, body) = get(&f.app, ADMIN_SYSTEM_PATH, &key).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);
}

#[tokio::test]
async fn memory_state_reports_honest_runtime_and_store_endpoints_fail_closed() {
    let state = AppState::new(Config::default());
    let owner = state
        .auth_store()
        .create_user(new_user("memory-owner@example.com", "owner"))
        .expect("create in-memory owner");
    let token = state.auth_store().issue_token(&owner);
    let app = app_from(state);

    let (status, body) = get(&app, ADMIN_SYSTEM_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["service"]["name"], "chiron-gateway");
    assert_eq!(data["service"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(data["service"]["apiVersion"], "v1");
    assert_eq!(data["versions"]["gateway"], env!("CARGO_PKG_VERSION"));
    assert_eq!(data["versions"]["store"], chiron_store::STORE_VERSION);
    assert_eq!(data["tenant"]["id"], 1);
    assert_eq!(data["tenant"]["role"], "owner");
    assert_eq!(data["runtime"]["backend"], "memory");
    assert_eq!(data["runtime"]["persistent"], false);
    assert_eq!(data["runtime"]["sqlite"], false);
    assert_eq!(data["runtime"]["databaseAvailable"], false);
    assert!(data["runtime"]["startedAt"].as_i64().unwrap_or(0) > 0);
    assert!(data["runtime"]["uptimeSeconds"].is_u64());
    for flag in [
        "agent",
        "provider",
        "workspace",
        "knowledge",
        "media",
        "mcp",
        "skills",
        "agentProfiles",
        "memory",
        "notifications",
        "attachments",
        "apiKeys",
        "usage",
        "twoFactor",
        "modelProviders",
        "pluginPreferences",
        "market",
        "admin",
    ] {
        assert_eq!(data["capabilities"][flag], false, "capability {flag}");
    }

    let (status, body) = get(&app, ADMIN_SERVICE_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let service = &body["data"];
    assert_eq!(service["protocol"], "http");
    assert_eq!(service["apiVersion"], "v1");
    assert_eq!(service["tls"]["configured"], false);
    assert_eq!(service["tls"]["termination"], "none");
    assert!(service["port"].as_u64().unwrap_or(0) > 0);
    assert!(
        service["listenAddress"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    assert_eq!(service["runtime"]["backend"], "memory");
    assert_eq!(service["injected"]["auth"], true);
    assert_eq!(service["injected"]["sessions"], true);
    assert_eq!(service["injected"]["admin"], false);
    assert_eq!(service["capabilities"]["workspace"], false);

    for path in [
        ADMIN_DATABASE_STATUS_PATH,
        ADMIN_DIAGNOSTICS_PATH,
        ADMIN_DIAGNOSTICS_SUMMARY_PATH,
        ADMIN_MONITOR_OVERVIEW_PATH,
    ] {
        let (status, body) = get(&app, path, &token).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert_error(&body, ERROR_CODE_SYSTEM_UNAVAILABLE);
        assert_eq!(body["message"], ERROR_MESSAGE_SYSTEM_STORE_UNAVAILABLE);
    }
}

#[tokio::test]
async fn diagnostics_report_real_tenant_counts_and_isolate_other_tenants() {
    let c = counted();
    let f = &c.fixture;
    assert!(!c.tenant1_session.is_empty());
    assert!(!c.tenant2_session.is_empty());

    let (status, body) = get(&f.app, ADMIN_DIAGNOSTICS_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["tenantId"], 1);
    assert_eq!(data["database"]["engine"], "sqlite");
    assert_eq!(data["database"]["connected"], true);
    assert_eq!(
        data["database"]["schemaVersion"].as_u64(),
        Some(u64::from(SCHEMA_VERSION))
    );
    assert_eq!(
        data["database"]["expectedSchemaVersion"].as_u64(),
        Some(u64::from(SCHEMA_VERSION))
    );
    assert_eq!(data["database"]["schemaMatches"], true);
    assert_eq!(data["database"]["healthQueryOk"], true);
    assert_eq!(data["database"]["integrity"]["check"], "quick_check");
    assert_eq!(data["database"]["integrity"]["ok"], true);
    assert!(data["database"]["file"]["fileBytes"].as_u64().unwrap_or(0) > 0);
    assert!(data["database"]["file"]["pageCount"].as_u64().unwrap_or(0) > 0);
    assert!(data["database"]["file"]["pageSize"].as_u64().unwrap_or(0) > 0);
    assert!(data["database"]["file"]["freelistPages"].is_u64());
    assert!(
        data["database"]["file"]["journalMode"]
            .as_str()
            .is_some_and(|mode| !mode.is_empty())
    );

    let counts = &data["database"]["counts"];
    assert_eq!(counts["users"].as_u64(), Some(4));
    assert_eq!(counts["sessions"].as_u64(), Some(2));
    assert_eq!(counts["messages"].as_u64(), Some(3));
    assert_eq!(counts["turns"].as_u64(), Some(1));
    assert_eq!(counts["runEvents"].as_u64(), Some(1));
    assert_eq!(counts["notifications"].as_u64(), Some(1));
    assert_eq!(counts["memories"].as_u64(), Some(1));
    assert_eq!(counts["knowledgeBases"].as_u64(), Some(1));
    assert_eq!(counts["knowledgeDocuments"].as_u64(), Some(1));
    assert_eq!(counts["knowledgeChunks"].as_u64(), Some(1));
    assert_eq!(counts["ingestJobs"].as_u64(), Some(1));
    assert_eq!(counts["mediaAssets"].as_u64(), Some(1));
    assert_eq!(counts["attachments"].as_u64(), Some(1));
    assert_eq!(counts["agents"].as_u64(), Some(1));
    assert_eq!(counts["skills"].as_u64(), Some(1));
    assert_eq!(counts["toolPreferences"].as_u64(), Some(1));
    assert_eq!(counts["mcpServers"].as_u64(), Some(1));
    assert_eq!(counts["apiKeys"].as_u64(), Some(1));
    assert_eq!(counts["auditEvents"].as_u64(), Some(1));
    assert_eq!(counts["devices"].as_u64(), Some(1));
    assert_eq!(counts["userPreferences"].as_u64(), Some(1));
    assert_eq!(counts["turnApprovals"].as_u64(), Some(1));

    assert_eq!(data["workspace"]["configured"], false);
    assert_eq!(data["workspace"]["available"], false);
    assert_eq!(data["media"]["configured"], false);
    assert_eq!(data["media"]["available"], false);
    assert_eq!(data["settings"]["totalKeys"], 11);
    assert_eq!(data["settings"]["restartPendingCount"], 0);
    assert_eq!(data["settings"]["requiresRestartCount"], 4);
    assert!(data["settings"].get("effective").is_none());
    assert!(data["settings"].get("stored").is_none());

    // Tenant 2 sees its own single-user/single-session counts, never tenant 1's data.
    let (status, body) = get(&f.app, ADMIN_DIAGNOSTICS_PATH, &f.t2_owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let t2 = &body["data"];
    assert_eq!(t2["tenantId"], 2);
    assert_eq!(t2["database"]["counts"]["users"].as_u64(), Some(1));
    assert_eq!(t2["database"]["counts"]["sessions"].as_u64(), Some(1));
    assert_eq!(t2["database"]["counts"]["messages"].as_u64(), Some(1));
    assert_eq!(t2["database"]["counts"]["turns"].as_u64(), Some(1));
    assert_eq!(t2["database"]["counts"]["notifications"].as_u64(), Some(1));
    assert_eq!(t2["database"]["counts"]["mediaAssets"].as_u64(), Some(1));

    // No paths, credentials, or inserted business content leak through any view.
    let dir_text = f.dir.path().to_string_lossy().into_owned();
    let text = body.to_string();
    for forbidden in [
        dir_text.as_str(),
        "store.sqlite3",
        "password",
        "password_hash",
        "token_hash",
        "key_hash",
        "sha256",
        "diag-content",
        "diag-memory",
        "diag-key",
        "owner@example.com",
        "t2owner@example.com",
    ] {
        assert!(!text.contains(forbidden), "leaked {forbidden} in {text}");
    }
}

#[tokio::test]
async fn database_status_monitor_and_summary_share_the_same_real_counts() {
    let c = counted();
    let f = &c.fixture;

    let (status, body) = get(&f.app, ADMIN_DATABASE_STATUS_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let database = &body["data"]["database"];
    assert_eq!(
        database["schemaVersion"].as_u64(),
        Some(u64::from(SCHEMA_VERSION))
    );
    assert_eq!(database["counts"]["sessions"].as_u64(), Some(2));
    assert_eq!(database["counts"]["messages"].as_u64(), Some(3));
    assert_eq!(database["counts"]["turns"].as_u64(), Some(1));

    let (status, body) = get(&f.app, ADMIN_MONITOR_OVERVIEW_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let overview = &body["data"];
    assert_eq!(overview["tenantId"], 1);
    assert_eq!(overview["turns"]["available"], true);
    assert_eq!(overview["turns"]["total"].as_u64(), Some(1));
    assert_eq!(overview["database"]["counts"]["turns"].as_u64(), Some(1));
    assert_eq!(overview["database"]["counts"]["sessions"].as_u64(), Some(2));
    assert_eq!(overview["requests"]["available"], false);
    assert!(
        overview["requests"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert_eq!(overview["queues"]["available"], false);
    assert!(
        overview["queues"]["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );
    assert_eq!(overview["resources"]["cpu"]["available"], false);
    assert_eq!(overview["resources"]["memory"]["available"], false);
    assert!(overview["resources"]["cpu"].get("value").is_none());
    assert!(overview["resources"]["memory"].get("value").is_none());
    assert!(overview["process"]["startedAt"].as_i64().unwrap_or(0) > 0);
    assert!(overview["process"]["uptimeSeconds"].is_u64());

    let (status, body) = get(&f.app, ADMIN_DIAGNOSTICS_SUMMARY_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let summary = &body["data"];
    assert_eq!(summary["tenantId"], 1);
    assert_eq!(summary["database"]["counts"]["sessions"].as_u64(), Some(2));
    assert_eq!(summary["database"]["counts"]["messages"].as_u64(), Some(3));
    assert_eq!(summary["settings"]["totalKeys"], 11);
    assert_eq!(summary["counts"]["error"], 0);
    let checks = summary["checks"]
        .as_array()
        .expect("checks must be an array");
    let database_check = checks
        .iter()
        .find(|check| check["id"] == "database")
        .expect("database check");
    assert_eq!(database_check["status"], "ok", "{database_check}");
    let agent_check = checks
        .iter()
        .find(|check| check["id"] == "agent")
        .expect("agent check");
    assert_eq!(agent_check["status"], "unknown", "{agent_check}");
    assert_eq!(summary["status"], "ok");
}

#[tokio::test]
async fn capability_flags_follow_real_injection_and_storage_stats_are_bounded() {
    let f = seeded();

    // Baseline SQLite state: DB-backed stores are injected, but no agent/workspace/media.
    let (status, body) = get(&f.app, ADMIN_SYSTEM_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let baseline = &body["data"]["capabilities"];
    assert_eq!(baseline["agent"], false);
    assert_eq!(baseline["provider"], false);
    assert_eq!(baseline["workspace"], false);
    assert_eq!(baseline["media"], false);
    assert_eq!(baseline["knowledge"], true);
    assert_eq!(baseline["mcp"], true);
    assert_eq!(baseline["agentProfiles"], true);
    assert_eq!(baseline["twoFactor"], true);
    assert_eq!(baseline["admin"], true);
    assert_eq!(body["data"]["runtime"]["backend"], "sqlite");
    assert_eq!(body["data"]["runtime"]["persistent"], true);
    assert_eq!(body["data"]["runtime"]["databaseAvailable"], true);

    let workspace_dir = f.dir.path().join("workspace");
    let media_dir = f.dir.path().join("media");
    let workspace = Workspace::prepare(&workspace_dir).expect("prepare workspace");
    std::fs::write(workspace_dir.join("one.txt"), b"hello").expect("write workspace file");
    std::fs::create_dir_all(workspace_dir.join("sub")).expect("create nested workspace dir");
    std::fs::write(workspace_dir.join("sub").join("two.txt"), b"abc").expect("write nested file");

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(Vec::<MockStep>::new()));
    let state = AppState::with_sqlite_store(
        Config {
            media_root: Some(media_dir.clone()),
            ..Config::default()
        },
        Arc::clone(&f.store),
    )
    .with_workspace(Arc::new(workspace))
    .with_provider(provider, Some("test-model".to_owned()));
    std::fs::write(media_dir.join("blob_manual"), b"data").expect("write media file");
    let app = app_from(state);

    let (status, body) = get(&app, ADMIN_SYSTEM_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let injected = &body["data"]["capabilities"];
    assert_eq!(injected["agent"], true);
    assert_eq!(injected["provider"], true);
    assert_eq!(injected["workspace"], true);
    assert_eq!(injected["media"], true);
    assert_eq!(injected["knowledge"], true);
    assert_eq!(injected["mcp"], true);
    assert_eq!(injected["agentProfiles"], true);

    let (status, body) = get(&app, ADMIN_SERVICE_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let service = &body["data"];
    assert_eq!(service["capabilities"]["agent"], true);
    assert_eq!(service["injected"]["agent"], true);
    assert_eq!(service["injected"]["workspace"], true);
    assert_eq!(service["injected"]["media"], true);
    assert_eq!(service["injected"]["admin"], true);

    let (status, body) = get(&app, ADMIN_DIAGNOSTICS_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["workspace"]["configured"], true);
    assert_eq!(data["workspace"]["available"], true);
    assert_eq!(data["workspace"]["readable"], true);
    assert_eq!(data["workspace"]["fileCount"].as_u64(), Some(2));
    assert_eq!(data["workspace"]["totalBytes"].as_u64(), Some(8));
    assert_eq!(data["workspace"]["truncated"], false);
    assert_eq!(
        data["workspace"]["maxEntries"].as_u64(),
        Some(ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES)
    );
    assert_eq!(data["media"]["configured"], true);
    assert_eq!(data["media"]["available"], true);
    assert_eq!(data["media"]["readable"], true);
    assert_eq!(data["media"]["fileCount"].as_u64(), Some(1));
    assert_eq!(data["media"]["totalBytes"].as_u64(), Some(4));
    assert_eq!(data["media"]["truncated"], false);
}

#[tokio::test]
async fn restart_pending_settings_are_counted_without_exposing_values() {
    let f = seeded();
    let (status, body) = call(
        &f.app,
        with_token(
            json_request(
                "PUT",
                "/v1/admin/settings/max_body_bytes",
                &json!({ "value": 131072, "expectedRevision": 0 }),
            ),
            &f.owner,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["restartPending"], true);

    let (status, body) = get(&f.app, ADMIN_DIAGNOSTICS_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let settings = &body["data"]["settings"];
    assert_eq!(settings["totalKeys"], 11);
    let keys = settings["keys"].as_array().expect("settings keys");
    assert_eq!(keys.len(), 11);
    assert!(
        keys.iter()
            .any(|key| key.as_str() == Some("max_body_bytes"))
    );
    assert_eq!(settings["requiresRestartCount"], 4);
    assert_eq!(settings["restartPendingCount"], 1);
    assert_eq!(settings["restartPendingKeys"], json!(["max_body_bytes"]));
    assert_eq!(settings["sources"]["databaseSource"], 1);
    assert_eq!(settings["sources"]["defaultSource"], 10);
    assert_eq!(settings["sources"]["configSource"], 0);
    assert!(settings.get("effective").is_none());
    assert!(settings.get("stored").is_none());

    let (status, body) = get(&f.app, ADMIN_DIAGNOSTICS_SUMMARY_PATH, &f.owner).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "warn");
    let settings_check = body["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .find(|check| check["id"] == "settings")
        .expect("settings check");
    assert_eq!(settings_check["status"], "warn", "{settings_check}");
}

#[tokio::test]
async fn store_query_failure_is_a_fixed_500_without_internal_details() {
    let f = seeded();
    let conn = Connection::open(f.dir.path().join("store.sqlite3")).expect("open diagnostic db");
    conn.execute_batch("DROP TABLE audit_events;")
        .expect("drop table to force a real query failure");

    for path in [
        ADMIN_DATABASE_STATUS_PATH,
        ADMIN_DIAGNOSTICS_PATH,
        ADMIN_DIAGNOSTICS_SUMMARY_PATH,
        ADMIN_MONITOR_OVERVIEW_PATH,
    ] {
        let (status, body) = get(&f.app, path, &f.owner).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}: {body}");
        assert_error(&body, ERROR_CODE_INTERNAL);
        let text = body.to_string();
        assert!(!text.contains("audit_events"), "{text}");
        assert!(!text.contains("no such table"), "{text}");
        assert!(!text.contains("SELECT"), "{text}");
    }
}
