#![cfg(not(target_arch = "wasm32"))]

//! Admin client coverage: URL/body planning, DTO parsing, error mapping, 401 token clearing,
//! and a real SQLite + gateway + client round trip (owner / admin RBAC, role changes audited
//! in the same transaction, audit pagination, cross-tenant 404, last-owner 409, no fake data).
//!
//! The wasm transport shares every endpoint, body and parser with the native transport through
//! `chiron-client::protocol`; these tests run on native only.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    AdminUser, AdminUserPage, AdminUserQuery, AuditQuery, ChironClient, ClientConfig, ClientError,
    HttpChironClient,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_store::{SqliteStore, UserUpdate};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_admin_token_0123456789";
const PASSWORD: &str = "admin-client-password";

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_json(id: &str, role: &str) -> Value {
    json!({
        "id": id,
        "username": "alice",
        "name": "Alice",
        "email": "alice@example.com",
        "role": role,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_001_i64
    })
}

fn user(id: &str, role: &str) -> AdminUser {
    AdminUser {
        id: id.to_owned(),
        username: "alice".to_owned(),
        name: "Alice".to_owned(),
        email: "alice@example.com".to_owned(),
        role: role.to_owned(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_001,
    }
}

fn audit_json() -> Value {
    json!({
        "id": "audit_1",
        "tenantId": 1,
        "actorUserId": "usr_owner",
        "action": "admin.user.role_updated",
        "targetType": "user",
        "targetId": "usr_member",
        "details": {"previous_role": "member", "new_role": "admin"},
        "createdAt": 1_700_000_000_002_i64
    })
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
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
async fn admin_client_plans_requests_parses_real_shapes_and_maps_every_error() {
    let page = json!({
        "items": [user_json("usr_member", "member")],
        "total": 20,
        "limit": 5,
        "offset": 10
    });
    let updated = user_json("usr_member", "admin");
    let audit_page = json!({
        "items": [audit_json()],
        "total": 2,
        "limit": 20,
        "offset": 0
    });
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            envelope(json!({"token": TOKEN_ONE, "user": {
                "id": "usr_owner", "email": "owner@example.com", "name": "Owner", "role": "owner",
                "tenant_id": 1, "password_set": true, "must_change_password": false
            }})),
        ),
        StubResponse::json(200, envelope(page)),
        StubResponse::json(200, envelope(updated.clone())),
        StubResponse::json(200, envelope(audit_page)),
        StubResponse::json(
            400,
            error_body("bad_request", "admin query parameters are invalid"),
        ),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(
            409,
            error_body("conflict", "the last owner of the tenant cannot be demoted"),
        ),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        // A page claiming limit 0 must be rejected, not shown as an empty audit log.
        StubResponse::json(
            200,
            envelope(json!({"items": [], "total": 0, "limit": 0, "offset": 0})),
        ),
        StubResponse::json(401, error_body("unauthorized", "session expired")),
        // Never consumed: local validation and a cleared token must not reach the server.
        StubResponse::json(
            200,
            envelope(json!({"items": [], "total": 0, "limit": 50, "offset": 0})),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    // List users: URL carries limit/offset/q, result parses the gateway's safe projection.
    let query = AdminUserQuery::new()
        .with_search(" review plan ")
        .with_pagination(5, 10);
    let listed = client.list_admin_users(&query).await.expect("list users");
    assert_eq!(
        listed,
        AdminUserPage {
            items: vec![user("usr_member", "member")],
            total: 20,
            limit: 5,
            offset: 10,
        }
    );
    assert!(listed.has_more());

    // Role change: id is percent-encoded, body is exactly {"role":"admin"} (trimmed).
    let changed = client
        .change_admin_user_role("usr/member 1", "  admin  ")
        .await
        .expect("change role");
    assert_eq!(changed, user("usr_member", "admin"));

    // Audit list parses the envelope including the already-redacted details object.
    let audit = client
        .list_admin_audit(&AuditQuery::new().with_pagination(20, 0))
        .await
        .expect("list audit");
    assert_eq!(audit.total, 2);
    assert_eq!(audit.limit, 20);
    assert!(audit.has_more());
    assert_eq!(audit.items.len(), 1);
    let event = &audit.items[0];
    assert_eq!(event.id, "audit_1");
    assert_eq!(event.actor_user_id, "usr_owner");
    assert_eq!(event.action, "admin.user.role_updated");
    assert_eq!(event.target_type, "user");
    assert_eq!(event.target_id, "usr_member");
    assert_eq!(event.details["previous_role"], "member");
    assert_eq!(event.details["new_role"], "admin");
    assert_eq!(event.created_at, 1_700_000_000_002);

    // Verify what actually went over the wire.
    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/admin/users?limit=5&offset=10&q=review+plan"
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some(format!("Bearer {TOKEN_ONE}").as_str())
    );
    assert_eq!(requests[2].method, "PATCH");
    assert_eq!(requests[2].target, "/v1/admin/users/usr%2Fmember%201");
    assert_eq!(requests[2].body_text(), r#"{"role":"admin"}"#);
    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].target, "/v1/admin/audit?limit=20&offset=0");

    // 403/400/404/409/500 are distinct, real errors: never a fake success or empty page.
    assert_http_status(
        client
            .list_admin_users(&AdminUserQuery::new().with_pagination(0, 0))
            .await
            .expect_err("400"),
        400,
        Some("bad_request"),
    );
    assert_http_status(
        client
            .change_admin_user_role("usr_member", "admin")
            .await
            .expect_err("403"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        client
            .change_admin_user_role("usr_missing", "admin")
            .await
            .expect_err("404"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        client
            .change_admin_user_role("usr_owner", "member")
            .await
            .expect_err("409"),
        409,
        Some("conflict"),
    );
    assert_http_status(
        client
            .list_admin_audit(&AuditQuery::new())
            .await
            .expect_err("500"),
        500,
        Some("internal_error"),
    );
    // 403 / 404 / 409 / 500 must not have discarded the token.
    assert!(client.is_authenticated());

    // A structurally invalid success payload is rejected rather than shown as an empty log.
    let error = client
        .list_admin_audit(&AuditQuery::new())
        .await
        .expect_err("malformed audit page");
    assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");

    // Local validation: a blank role never reaches the server.
    let before = server.request_count();
    let error = client
        .change_admin_user_role("usr_member", "   ")
        .await
        .expect_err("blank role");
    assert!(matches!(error, ClientError::Config(_)), "{error}");
    assert_eq!(server.request_count(), before);

    // Server 401 clears the stored token and surfaces Unauthenticated.
    let error = client
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect_err("401");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert!(!client.is_authenticated(), "401 must clear the token");
    let requests_after_401 = server.request_count();
    let error = client
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect_err("no token");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        requests_after_401,
        "a client with no token must fail locally without a request"
    );
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-admin-{label}-{}-{nanos}",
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
async fn sqlite_gateway_client_admin_round_trip_is_audited_and_rbac_enforced() {
    let dir = temp_dir("live");
    let store = Arc::new(SqliteStore::open(dir.join("chiron.db")).expect("open store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    for (email, role) in [
        ("owner@example.com", "owner"),
        ("admin@example.com", "admin"),
        ("member@example.com", "member"),
        ("reader@example.com", "readonly"),
        ("legacy@example.com", "user"),
    ] {
        state
            .auth_store()
            .create_user(member(email, role))
            .expect("create tenant 1 user");
    }
    for (email, role) in [
        ("t2owner@example.com", "owner"),
        ("t2member@example.com", "member"),
    ] {
        let created = state
            .auth_store()
            .create_user(member(email, role))
            .expect("create tenant 2 user");
        store
            .update_user(&created.id, UserUpdate::new().with_tenant_id(2))
            .expect("move user to tenant 2");
    }
    let id_of = |email: &str| -> String {
        store
            .find_user_by_identifier(email)
            .expect("find user")
            .expect("user exists")
            .id
    };
    let owner_id = id_of("owner@example.com");
    let member_id = id_of("member@example.com");
    let t2_member_id = id_of("t2member@example.com");
    let (base, shutdown_tx, server) = start_gateway(state.clone()).await;

    // --- Owner: real list -> search -> role change -> audit ------------------------------
    let owner = client_for_base(&base);
    owner
        .login("owner@example.com", PASSWORD)
        .await
        .expect("owner login");
    let all = owner
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect("list users");
    assert_eq!(all.total, 5, "tenant 1 has five users");
    assert_eq!(all.items.len(), 5);
    assert!(
        all.items.iter().all(|u| u.id != t2_member_id),
        "tenant 2 users must not leak"
    );
    assert!(
        all.items
            .iter()
            .any(|u| u.id == owner_id && u.role == "owner")
    );
    assert!(
        all.items
            .iter()
            .any(|u| u.id == member_id && u.role == "member")
    );
    let serialized = serde_json::to_string(&all).expect("serialize users");
    assert!(!serialized.contains("password"), "{serialized}");
    assert!(!serialized.contains("argon2"), "{serialized}");

    let found = owner
        .list_admin_users(&AdminUserQuery::new().with_search("MEMBER@EXAMPLE"))
        .await
        .expect("search users");
    assert_eq!(found.total, 1);
    assert_eq!(found.items[0].id, member_id);

    let page1 = owner
        .list_admin_users(&AdminUserQuery::new().with_pagination(2, 0))
        .await
        .expect("first page");
    let page2 = owner
        .list_admin_users(&AdminUserQuery::new().with_pagination(2, 2))
        .await
        .expect("second page");
    assert_eq!((page1.total, page2.total), (5, 5));
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page2.items.len(), 2);
    assert!(
        page1
            .items
            .iter()
            .all(|u| !page2.items.iter().any(|other| other.id == u.id)),
        "pages must not overlap"
    );

    let changed = owner
        .change_admin_user_role(&member_id, "admin")
        .await
        .expect("owner promotes member");
    assert_eq!(changed.id, member_id);
    assert_eq!(changed.role, "admin");
    assert_eq!(
        store.get_user(&member_id).expect("read").unwrap().role,
        "admin"
    );

    let audit = owner
        .list_admin_audit(&AuditQuery::new())
        .await
        .expect("audit after change");
    assert_eq!(audit.total, 1);
    assert_eq!(audit.items.len(), 1);
    let event = &audit.items[0];
    assert_eq!(event.tenant_id, 1);
    assert_eq!(event.actor_user_id, owner_id);
    assert_eq!(event.action, "admin.user.role_updated");
    assert_eq!(event.target_type, "user");
    assert_eq!(event.target_id, member_id);
    assert_eq!(event.details["previous_role"], "member");
    assert_eq!(event.details["new_role"], "admin");
    assert!(event.created_at > 0);
    let audit_serialized = serde_json::to_string(&audit).expect("serialize audit");
    for needle in ["password", "argon2", "token"] {
        assert!(!audit_serialized.contains(needle), "{audit_serialized}");
    }

    // Invalid role: real 400, no change and no extra audit row.
    assert_http_status(
        owner
            .change_admin_user_role(&member_id, "superadmin")
            .await
            .expect_err("invalid role"),
        400,
        Some("bad_request"),
    );
    assert_eq!(
        owner
            .list_admin_audit(&AuditQuery::new())
            .await
            .expect("audit")
            .total,
        1
    );

    // Self-demotion of the sole owner: real 409, role unchanged, no audit row.
    assert_http_status(
        owner
            .change_admin_user_role(&owner_id, "member")
            .await
            .expect_err("last owner"),
        409,
        Some("conflict"),
    );
    assert_eq!(
        store.get_user(&owner_id).expect("read").unwrap().role,
        "owner"
    );
    assert_eq!(
        owner
            .list_admin_audit(&AuditQuery::new())
            .await
            .expect("audit")
            .total,
        1
    );

    // Cross-tenant target is an indistinguishable 404; nothing changes.
    assert_http_status(
        owner
            .change_admin_user_role(&t2_member_id, "readonly")
            .await
            .expect_err("cross-tenant"),
        404,
        Some("not_found"),
    );
    assert_eq!(
        store.get_user(&t2_member_id).expect("read").unwrap().role,
        "member"
    );

    // --- Admin: can list and manage plain users, cannot touch owner/admin -----------------
    let admin = client_for_base(&base);
    admin
        .login("admin@example.com", PASSWORD)
        .await
        .expect("admin login");
    let admin_view = admin
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect("admin lists users");
    assert_eq!(admin_view.total, 5);
    assert_http_status(
        admin
            .change_admin_user_role(&owner_id, "member")
            .await
            .expect_err("admin cannot touch owner"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        admin
            .change_admin_user_role(&member_id, "member")
            .await
            .expect_err("admin cannot touch peer admin"),
        403,
        Some("forbidden"),
    );
    assert_http_status(
        admin
            .change_admin_user_role(&id_of("reader@example.com"), "owner")
            .await
            .expect_err("admin cannot grant owner"),
        403,
        Some("forbidden"),
    );
    // Admin can still change a plain user; that write is audited too.
    let reader_id = id_of("reader@example.com");
    let demoted = admin
        .change_admin_user_role(&reader_id, "member")
        .await
        .expect("admin changes readonly to member");
    assert_eq!(demoted.role, "member");
    let audit = admin
        .list_admin_audit(&AuditQuery::new())
        .await
        .expect("admin reads audit");
    assert_eq!(audit.total, 2);
    assert_eq!(audit.items[0].actor_user_id, id_of("admin@example.com"));
    assert_eq!(audit.items[0].target_id, reader_id);

    // --- Member / readonly: real 403, no audit access and no write ------------------------
    for email in ["legacy@example.com", "reader@example.com"] {
        let plain = client_for_base(&base);
        plain.login(email, PASSWORD).await.expect("plain login");
        assert_http_status(
            plain
                .list_admin_users(&AdminUserQuery::new())
                .await
                .expect_err("member list"),
            403,
            Some("forbidden"),
        );
        assert_http_status(
            plain
                .list_admin_audit(&AuditQuery::new())
                .await
                .expect_err("member audit"),
            403,
            Some("forbidden"),
        );
        assert_http_status(
            plain
                .change_admin_user_role(&id_of("owner@example.com"), "member")
                .await
                .expect_err("member role change"),
            403,
            Some("forbidden"),
        );
    }
    assert_eq!(
        store.get_user(&owner_id).expect("read").unwrap().role,
        "owner"
    );

    // --- Tenant 2 stays isolated ----------------------------------------------------------
    let t2 = client_for_base(&base);
    t2.login("t2owner@example.com", PASSWORD)
        .await
        .expect("tenant 2 owner login");
    let t2_users = t2
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect("tenant 2 users");
    assert_eq!(t2_users.total, 2);
    assert!(
        t2_users
            .items
            .iter()
            .all(|u| u.id == t2_member_id || u.id == id_of("t2owner@example.com")),
        "tenant 2 sees only its own users"
    );
    let t2_changed = t2
        .change_admin_user_role(&t2_member_id, "readonly")
        .await
        .expect("tenant 2 role change");
    assert_eq!(t2_changed.role, "readonly");
    let t2_audit = t2
        .list_admin_audit(&AuditQuery::new())
        .await
        .expect("tenant 2 audit");
    assert_eq!(t2_audit.total, 1);
    assert_eq!(t2_audit.items[0].target_id, t2_member_id);
    assert_eq!(t2_audit.items[0].tenant_id, 2);
    assert_eq!(
        owner
            .list_admin_audit(&AuditQuery::new())
            .await
            .expect("tenant 1 audit")
            .total,
        2,
        "tenant 2 writes must not appear in tenant 1"
    );

    // Audit pagination is real: 2 tenant-1 events, one per page.
    let first = owner
        .list_admin_audit(&AuditQuery::new().with_pagination(1, 0))
        .await
        .expect("audit page 1");
    let second = owner
        .list_admin_audit(&AuditQuery::new().with_pagination(1, 1))
        .await
        .expect("audit page 2");
    assert_eq!((first.total, second.total), (2, 2));
    assert_eq!(first.items.len(), 1);
    assert_eq!(second.items.len(), 1);
    assert_ne!(first.items[0].id, second.items[0].id);
    assert!(first.has_more());
    assert!(!second.has_more());

    // A client with no session fails locally as Unauthenticated.
    let anonymous = client_for_base(&base);
    let error = anonymous
        .list_admin_users(&AdminUserQuery::new())
        .await
        .expect_err("anonymous");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");

    let _ = shutdown_tx.send(());
    let _ = server.await;
}
