//! Admin HTTP integration tests over the real router + SQLite store.
//!
//! Covers: 401 unauthenticated / 403 member+readonly precedence over bad query and body,
//! tenant-scoped safe user listing/search/pagination, role changes with real RBAC rules
//! (owner vs admin, self-change, last owner, cross-tenant 404), audit rows written in the
//! same transaction (failure rolls the role back and returns 500), audit pagination, and
//! fail-closed 500 when the admin store is missing or failing. No network is used.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::admin::{
    ADMIN_AUDIT_PATH, ADMIN_USER_ITEM_PATH, ADMIN_USERS_PATH, AdminOutcome, AdminStore,
};
use chiron_gateway::auth::{AuthUser, NewUser};
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_gateway::{AppState, SqliteAdminStore};
use chiron_store::{AdminUserPage, AdminUserRecord, AuditPage, SqliteStore, UserUpdate};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50002";
const PASSWORD: &str = "admin-gateway-password";
const OWNER: &str = "owner@example.com";
const ADMIN: &str = "admin@example.com";
const MEMBER: &str = "member@example.com";
const READER: &str = "reader@example.com";
const LEGACY: &str = "legacy@example.com";
const T2_OWNER: &str = "t2owner@example.com";
const T2_MEMBER: &str = "t2member@example.com";

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    let body = serde_json::to_string(body).expect("body must serialize");
    request_with_body(method, uri, &body)
}

fn request_with_body(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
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

async fn login_token(app: &Router, email: &str) -> String {
    let (status, body) = call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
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

fn uri_with_id(id_path: &str, id: &str) -> String {
    id_path.replace("{id}", id)
}

struct Seeded {
    app: Router,
    store: Arc<SqliteStore>,
    _dir: tempfile::TempDir,
}

fn seed_state() -> (AppState, Arc<SqliteStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("store.sqlite3")).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for (email, role, tenant) in [
        (OWNER, "owner", 1),
        (ADMIN, "admin", 1),
        (MEMBER, "member", 1),
        (READER, "readonly", 1),
        (LEGACY, "user", 1),
        (T2_OWNER, "owner", 2),
        (T2_MEMBER, "member", 2),
    ] {
        let created = state
            .auth_store()
            .create_user(member(email, role))
            .expect("create gateway user");
        if tenant != 1 {
            store
                .update_user(&created.id, UserUpdate::new().with_tenant_id(tenant))
                .expect("move user into tenant 2");
        }
    }
    (state, store, dir)
}

fn seeded() -> Seeded {
    let (state, store, dir) = seed_state();
    Seeded {
        app: app_from(state),
        store,
        _dir: dir,
    }
}

fn id_of(store: &SqliteStore, email: &str) -> String {
    store
        .find_user_by_identifier(email)
        .expect("find user")
        .expect("user exists")
        .id
}

async fn get(app: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
    call(app, with_token(request("GET", uri), token)).await
}

async fn patch_role_raw(
    app: &Router,
    target: &str,
    token: &str,
    body: &str,
) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            request_with_body("PATCH", &uri_with_id(ADMIN_USER_ITEM_PATH, target), body),
            token,
        ),
    )
    .await
}

async fn patch_role(app: &Router, target: &str, token: &str, role: &str) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request(
                "PATCH",
                &uri_with_id(ADMIN_USER_ITEM_PATH, target),
                &json!({ "role": role }),
            ),
            token,
        ),
    )
    .await
}

async fn audit_total(app: &Router, token: &str) -> i64 {
    let (status, body) = get(app, ADMIN_AUDIT_PATH, token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["total"].as_i64().expect("audit total")
}

#[tokio::test]
async fn unauthenticated_is_401_and_member_readonly_are_403_before_parameter_parsing() {
    let s = seeded();
    let member_id = id_of(&s.store, MEMBER);
    let item_uri = uri_with_id(ADMIN_USER_ITEM_PATH, &member_id);

    // Unauthenticated: 401 on every admin route, even with otherwise invalid params/body.
    for request in [
        request("GET", &format!("{ADMIN_USERS_PATH}?limit=0")),
        request("GET", &format!("{ADMIN_AUDIT_PATH}?limit=abc")),
        request_with_body("PATCH", &item_uri, "{not-json"),
        request_with_body(
            "PATCH",
            &item_uri,
            &json!({"role":"superadmin"}).to_string(),
        ),
    ] {
        let (status, body) = call(&s.app, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }
    // A bogus bearer token is also 401, not 403.
    let (status, body) = call(
        &s.app,
        with_token(request("GET", ADMIN_USERS_PATH), "chiron_not-a-real-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, ERROR_CODE_UNAUTHORIZED);

    // member and readonly get 403 even when the query or body would be a 400 / 404 / 409.
    for email in [MEMBER, READER] {
        let token = login_token(&s.app, email).await;
        for request in [
            with_token(
                request("GET", &format!("{ADMIN_USERS_PATH}?limit=0")),
                &token,
            ),
            with_token(
                request("GET", &format!("{ADMIN_USERS_PATH}?limit=101&offset=-1")),
                &token,
            ),
            with_token(request("GET", &format!("{ADMIN_USERS_PATH}?q=%zz")), &token),
            with_token(
                request("GET", &format!("{ADMIN_AUDIT_PATH}?limit=0")),
                &token,
            ),
            with_token(
                request("GET", &format!("{ADMIN_AUDIT_PATH}?offset=abc")),
                &token,
            ),
            with_token(request_with_body("PATCH", &item_uri, "{not-json"), &token),
            with_token(request_with_body("PATCH", &item_uri, ""), &token),
            with_token(
                request_with_body("PATCH", &item_uri, r#"{"role":"superadmin"}"#),
                &token,
            ),
            with_token(
                request_with_body(
                    "PATCH",
                    &uri_with_id(ADMIN_USER_ITEM_PATH, "does-not-exist"),
                    r#"{"role":"admin"}"#,
                ),
                &token,
            ),
            with_token(
                request_with_body(
                    "PATCH",
                    &uri_with_id(ADMIN_USER_ITEM_PATH, "t2member"),
                    r#"{"role":"member"}"#,
                ),
                &token,
            ),
        ] {
            let (status, body) = call(&s.app, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{email}: {body}");
            assert_error(&body, ERROR_CODE_FORBIDDEN);
        }
    }
    assert_eq!(
        audit_total(&s.app, &login_token(&s.app, OWNER).await).await,
        0
    );
    assert_eq!(
        s.store.get_user(&member_id).expect("read").unwrap().role,
        "member"
    );

    // admin and owner have real access.
    for email in [ADMIN, OWNER] {
        let token = login_token(&s.app, email).await;
        let (status, body) = get(&s.app, ADMIN_USERS_PATH, &token).await;
        assert_eq!(status, StatusCode::OK, "{email}: {body}");
        assert_eq!(body["data"]["total"], 5);
        let (status, body) = get(&s.app, ADMIN_AUDIT_PATH, &token).await;
        assert_eq!(status, StatusCode::OK, "{email}: {body}");
        assert_eq!(body["data"]["total"], 0);
    }
}

#[tokio::test]
async fn user_list_is_tenant_scoped_searchable_paginated_and_never_exposes_secrets() {
    let s = seeded();
    let token = login_token(&s.app, ADMIN).await;
    let owner_id = id_of(&s.store, OWNER);
    let admin_id = id_of(&s.store, ADMIN);
    let member_id = id_of(&s.store, MEMBER);
    let reader_id = id_of(&s.store, READER);
    let legacy_id = id_of(&s.store, LEGACY);
    let t2_owner_id = id_of(&s.store, T2_OWNER);
    let t2_member_id = id_of(&s.store, T2_MEMBER);

    let (status, body) = get(&s.app, ADMIN_USERS_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["total"], 5);
    assert_eq!(data["limit"], 50);
    assert_eq!(data["offset"], 0);
    let items = data["items"].as_array().expect("items");
    assert_eq!(items.len(), 5);
    let ids: Vec<&str> = items.iter().map(|u| u["id"].as_str().unwrap()).collect();
    for expected in [
        owner_id.as_str(),
        admin_id.as_str(),
        member_id.as_str(),
        reader_id.as_str(),
        legacy_id.as_str(),
    ] {
        assert!(ids.contains(&expected), "missing {expected}: {ids:?}");
    }
    assert!(
        ids.iter()
            .all(|id| *id != t2_owner_id && *id != t2_member_id),
        "tenant 2 users must not leak into tenant 1: {ids:?}"
    );
    let serialized = serde_json::to_string(&body).expect("serialize");
    for needle in [
        "password_hash",
        "passwordHash",
        "argon2",
        "token_hash",
        "secret",
        "$argon2id",
    ] {
        assert!(
            !serialized.contains(needle),
            "admin user response leaked {needle}: {serialized}"
        );
    }
    let owner = items
        .iter()
        .find(|u| u["id"] == owner_id.as_str())
        .expect("owner present");
    assert_eq!(owner["email"], OWNER);
    assert_eq!(owner["role"], "owner");
    assert!(owner["username"].is_string());
    assert!(owner["name"].is_string());
    assert!(owner["createdAt"].as_i64().unwrap() > 0);
    assert!(owner["updatedAt"].as_i64().unwrap() >= owner["createdAt"].as_i64().unwrap());
    assert!(owner.get("password").is_none());
    assert!(owner.get("passwordHash").is_none());

    // Search is a case-insensitive substring over username/name/email/role.
    for (query, expected) in [
        ("member", vec![member_id.as_str()]),
        ("MEMBER", vec![member_id.as_str()]),
        ("admin%40example", vec![admin_id.as_str()]),
        ("owner", vec![owner_id.as_str()]),
        ("readonly", vec![reader_id.as_str()]),
        ("t2", vec![]),
        ("-no-such-user-", vec![]),
    ] {
        let (status, body) = get(
            &s.app,
            &format!("{ADMIN_USERS_PATH}?q={query}&limit=10"),
            &token,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let found: Vec<&str> = body["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["id"].as_str().unwrap())
            .collect();
        assert_eq!(found, expected, "query {query:?}");
        assert_eq!(body["data"]["total"], expected.len() as i64);
    }

    // Pagination keeps a stable total independent of limit/offset.
    let (status, page1) = get(
        &s.app,
        &format!("{ADMIN_USERS_PATH}?limit=2&offset=0"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page1}");
    assert_eq!(page1["data"]["total"], 5);
    assert_eq!(page1["data"]["limit"], 2);
    assert_eq!(page1["data"]["items"].as_array().unwrap().len(), 2);
    let (status, page2) = get(
        &s.app,
        &format!("{ADMIN_USERS_PATH}?limit=2&offset=2"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page2}");
    assert_eq!(page2["data"]["items"].as_array().unwrap().len(), 2);
    let first_ids: Vec<&str> = page1["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_str().unwrap())
        .collect();
    let second_ids: Vec<&str> = page2["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_str().unwrap())
        .collect();
    assert!(
        first_ids.iter().all(|id| !second_ids.contains(id)),
        "pages must not overlap"
    );
    let (status, empty) = get(
        &s.app,
        &format!("{ADMIN_USERS_PATH}?limit=10&offset=50"),
        &token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty}");
    assert_eq!(empty["data"]["items"].as_array().unwrap().len(), 0);
    assert_eq!(empty["data"]["total"], 5);

    // Invalid pagination / overlong search are 400 with a fixed error body.
    let long_q = "q".repeat(101);
    for query in [
        "limit=0".to_owned(),
        "limit=101".to_owned(),
        "limit=abc".to_owned(),
        "offset=-1".to_owned(),
        "offset=abc".to_owned(),
        format!("q={long_q}"),
    ] {
        let (status, body) = get(&s.app, &format!("{ADMIN_USERS_PATH}?{query}"), &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }

    // Tenant 2's owner sees only tenant 2 users.
    let t2_token = login_token(&s.app, T2_OWNER).await;
    let (status, body) = get(&s.app, ADMIN_USERS_PATH, &t2_token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2);
    let ids: Vec<&str> = body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_str().unwrap())
        .collect();
    let mut ids_sorted = ids.clone();
    ids_sorted.sort_unstable();
    let mut expected_t2 = vec![t2_owner_id.as_str(), t2_member_id.as_str()];
    expected_t2.sort_unstable();
    assert_eq!(ids_sorted, expected_t2, "tenant 2 sees only its own users");
}

#[tokio::test]
async fn role_changes_are_audited_enforced_and_cross_tenant_targets_are_404() {
    let s = seeded();
    let owner_token = login_token(&s.app, OWNER).await;
    let admin_token = login_token(&s.app, ADMIN).await;
    let t2_owner_token = login_token(&s.app, T2_OWNER).await;
    let member_id = id_of(&s.store, MEMBER);
    let reader_id = id_of(&s.store, READER);
    let legacy_id = id_of(&s.store, LEGACY);
    let owner_id = id_of(&s.store, OWNER);
    let admin_id = id_of(&s.store, ADMIN);
    let t2_member_id = id_of(&s.store, T2_MEMBER);
    let t2_owner_id = id_of(&s.store, T2_OWNER);

    // --- Real writes by owner and admin -------------------------------------------------
    let (status, body) = patch_role(&s.app, &member_id, &owner_token, "admin").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["data"]["id"], member_id);
    assert_eq!(body["data"]["role"], "admin");
    assert_eq!(
        s.store.get_user(&member_id).expect("read").unwrap().role,
        "admin"
    );
    assert_eq!(audit_total(&s.app, &owner_token).await, 1);

    // The sole owner cannot demote itself: the last-owner guard returns 409, not 403.
    let (status, body) = patch_role(&s.app, &owner_id, &owner_token, "member").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, "conflict");
    assert_eq!(
        s.store.get_user(&owner_id).expect("read").unwrap().role,
        "owner"
    );
    assert_eq!(audit_total(&s.app, &owner_token).await, 1);

    // admin may change a readonly user to member and a legacy "user" to readonly.
    let (status, body) = patch_role(&s.app, &reader_id, &admin_token, "member").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "member");
    let (status, body) = patch_role(&s.app, &legacy_id, &admin_token, "readonly").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "readonly");
    assert_eq!(audit_total(&s.app, &owner_token).await, 3);

    // --- Forbidden / not-found changes do not touch users or audit ----------------------
    let audit_before = audit_total(&s.app, &owner_token).await;
    let forbidden = [
        (ADMIN, &member_id, "member"),  // admin cannot demote a peer admin
        (ADMIN, &owner_id, "readonly"), // admin cannot touch owners
        (ADMIN, &reader_id, "owner"),   // admin cannot grant owner
        (ADMIN, &reader_id, "admin"),   // admin cannot grant admin
        (ADMIN, &admin_id, "member"),   // admin cannot change itself
    ];
    for (actor_email, target, role) in forbidden {
        let token = if actor_email == ADMIN {
            &admin_token
        } else {
            &owner_token
        };
        let (status, body) = patch_role(&s.app, target, token, role).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{actor_email} -> {target} as {role}: {body}"
        );
        assert_error(&body, ERROR_CODE_FORBIDDEN);
    }
    assert_eq!(
        audit_total(&s.app, &owner_token).await,
        audit_before,
        "rejected changes must not write audit rows"
    );

    // Store-level forbidden outcomes are surfaced as HTTP 403 too.
    let admin_token_real = login_token(&s.app, ADMIN).await;
    let (status, body) = patch_role(&s.app, &member_id, &admin_token_real, "member").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);

    // Unknown target, cross-tenant target and invalid ids are safe 404s with identical bodies.
    let (status_missing, body_missing) =
        patch_role(&s.app, "does-not-exist", &owner_token, "member").await;
    let (status_cross, body_cross) =
        patch_role(&s.app, &t2_member_id, &owner_token, "member").await;
    assert_eq!(status_missing, StatusCode::NOT_FOUND, "{body_missing}");
    assert_eq!(status_cross, StatusCode::NOT_FOUND, "{body_cross}");
    assert_error(&body_missing, ERROR_CODE_NOT_FOUND);
    assert_eq!(
        body_missing, body_cross,
        "cross-tenant must look like missing"
    );
    assert_eq!(
        s.store.get_user(&t2_member_id).expect("read").unwrap().role,
        "member",
        "cross-tenant target must be untouched"
    );
    assert_eq!(audit_total(&s.app, &owner_token).await, audit_before);

    // Invalid role values and malformed bodies are 400 and never write.
    for raw in [
        r#"{"role":"superadmin"}"#,
        r#"{"role":"user"}"#,
        r#"{"role":"OWNER"}"#,
        r#"{"role":5}"#,
        r#"{"role":"member","extra":1}"#,
        r#"{}"#,
        r#"{not-json"#,
        "",
    ] {
        let (status, body) = patch_role_raw(&s.app, &reader_id, &owner_token, raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    assert_eq!(
        s.store.get_user(&reader_id).expect("read").unwrap().role,
        "member"
    );
    assert_eq!(audit_total(&s.app, &owner_token).await, audit_before);

    // --- Owner grants owner, audit rows are newest-first and fully populated ------------
    let (status, body) = patch_role(&s.app, &member_id, &owner_token, "owner").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "owner");
    assert_eq!(audit_total(&s.app, &owner_token).await, audit_before + 1);

    // With two owners the last-owner guard no longer applies, but self-change is still
    // forbidden (403) and is not audited.
    let (status, body) = patch_role(&s.app, &owner_id, &owner_token, "member").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);
    assert_eq!(
        s.store.get_user(&owner_id).expect("read").unwrap().role,
        "owner"
    );
    assert_eq!(audit_total(&s.app, &owner_token).await, audit_before + 1);

    let (status, body) = get(
        &s.app,
        &format!("{ADMIN_AUDIT_PATH}?limit=50&offset=0"),
        &admin_token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["total"], audit_before + 1);
    assert_eq!(data["limit"], 50);
    assert_eq!(data["offset"], 0);
    let events = data["items"].as_array().expect("audit items");
    assert_eq!(events.len() as i64, audit_before + 1);
    let latest = &events[0];
    assert_eq!(latest["actorUserId"], owner_id);
    assert_eq!(latest["action"], "admin.user.role_updated");
    assert_eq!(latest["targetType"], "user");
    assert_eq!(latest["targetId"], member_id);
    assert_eq!(latest["tenantId"], 1);
    assert_eq!(latest["details"]["previous_role"], "admin");
    assert_eq!(latest["details"]["new_role"], "owner");
    assert!(latest["createdAt"].as_i64().unwrap() > 0);
    assert!(latest["id"].is_string());

    // All four audit rows are newest-first; the first three writes appear in reverse order.
    let target_ids: Vec<&str> = events
        .iter()
        .map(|e| e["targetId"].as_str().unwrap())
        .collect();
    assert_eq!(
        target_ids,
        vec![
            member_id.as_str(),
            legacy_id.as_str(),
            reader_id.as_str(),
            member_id.as_str()
        ]
    );
    let audit_serialized = serde_json::to_string(&body).expect("serialize");
    for needle in ["password_hash", "argon2", "$argon2id", "token"] {
        assert!(
            !audit_serialized.contains(needle),
            "audit response leaked {needle}: {audit_serialized}"
        );
    }

    // Audit pagination and query validation.
    let (status, page) = get(
        &s.app,
        &format!("{ADMIN_AUDIT_PATH}?limit=2&offset=1"),
        &owner_token,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["data"]["total"], audit_before + 1);
    assert_eq!(page["data"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["data"]["items"][0]["targetId"], legacy_id);
    assert_eq!(page["data"]["items"][1]["targetId"], reader_id);
    for query in ["limit=0", "limit=101", "offset=-1", "offset=abc"] {
        let (status, body) =
            get(&s.app, &format!("{ADMIN_AUDIT_PATH}?{query}"), &owner_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }

    // --- Tenant 2: last owner protection is 409 and audited writes stay in tenant 2 -----
    let (status, body) = patch_role(&s.app, &t2_owner_id, &t2_owner_token, "member").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, "conflict");
    assert_eq!(
        s.store.get_user(&t2_owner_id).expect("read").unwrap().role,
        "owner"
    );
    assert_eq!(audit_total(&s.app, &t2_owner_token).await, 0);

    let (status, body) = patch_role(&s.app, &t2_member_id, &t2_owner_token, "readonly").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "readonly");
    assert_eq!(audit_total(&s.app, &t2_owner_token).await, 1);
    assert_eq!(
        audit_total(&s.app, &owner_token).await,
        audit_before + 1,
        "tenant 2 writes must not appear in tenant 1"
    );
    assert_eq!(
        s.store.get_user(&t2_member_id).expect("read").unwrap().role,
        "readonly"
    );

    // The full tenant-1 user list reflects the real role changes.
    let (status, body) = get(&s.app, ADMIN_USERS_PATH, &owner_token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let roles: Vec<(&str, &str)> = body["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| (u["id"].as_str().unwrap(), u["role"].as_str().unwrap()))
        .collect();
    for (id, role) in [
        (member_id.as_str(), "owner"),
        (legacy_id.as_str(), "readonly"),
        (reader_id.as_str(), "member"),
        (owner_id.as_str(), "owner"),
        (admin_id.as_str(), "admin"),
    ] {
        assert!(
            roles
                .iter()
                .any(|(candidate, actual)| *candidate == id && *actual == role),
            "expected {id} to have role {role}, got {roles:?}"
        );
    }
}

#[tokio::test]
async fn failed_audit_write_returns_500_and_rolls_back_the_role_change() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let db_path = dir.path().join("store.sqlite3");
    let store = Arc::new(SqliteStore::open(&db_path).expect("open sqlite store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for (email, role) in [(OWNER, "owner"), (MEMBER, "member")] {
        state
            .auth_store()
            .create_user(member(email, role))
            .expect("create user");
    }
    let app = app_from(state);
    let token = login_token(&app, OWNER).await;
    let member_id = id_of(&store, MEMBER);

    // Force the audit insert inside the role-change transaction to fail.
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        raw.execute_batch(
            "CREATE TRIGGER block_audit_insert BEFORE INSERT ON audit_events
             BEGIN SELECT RAISE(ABORT, 'audit write blocked'); END;",
        )
        .expect("create blocking trigger");
    }

    let (status, body) = patch_role(&app, &member_id, &token, "admin").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    assert_eq!(
        store.get_user(&member_id).expect("read").unwrap().role,
        "member",
        "the role update must roll back with the failed audit insert"
    );
    let (status, body) = get(&app, ADMIN_AUDIT_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = get(&app, ADMIN_USERS_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"] == member_id && u["role"] == "member")
    );

    // Once the audit write can succeed, the same request succeeds atomically.
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        raw.execute_batch("DROP TRIGGER block_audit_insert;")
            .expect("drop blocking trigger");
    }
    let (status, body) = patch_role(&app, &member_id, &token, "admin").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["role"], "admin");
    assert_eq!(
        store.get_user(&member_id).expect("read").unwrap().role,
        "admin"
    );
    let (status, body) = get(&app, ADMIN_AUDIT_PATH, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["targetId"], member_id);
    assert_eq!(body["data"]["items"][0]["details"]["new_role"], "admin");
}

/// Admin store that always fails: routes must return 500, never a fake empty list/success.
struct FailingAdminStore;

impl AdminStore for FailingAdminStore {
    fn try_list_users(
        &self,
        _user: &AuthUser,
        _limit: u32,
        _offset: u32,
        _query: Option<&str>,
    ) -> AdminOutcome<AdminUserPage> {
        AdminOutcome::Unavailable
    }

    fn try_change_user_role(
        &self,
        _user: &AuthUser,
        _target_user_id: &str,
        _role: &str,
    ) -> AdminOutcome<AdminUserRecord> {
        AdminOutcome::Unavailable
    }

    fn try_list_audit(
        &self,
        _user: &AuthUser,
        _limit: u32,
        _offset: u32,
    ) -> AdminOutcome<AuditPage> {
        AdminOutcome::Unavailable
    }
}

#[tokio::test]
async fn missing_or_failing_admin_store_fails_closed_with_500() {
    // Default in-memory state has no admin store.
    let state = AppState::new(Config::default());
    state
        .auth_store()
        .create_user(member(OWNER, "owner"))
        .expect("create owner");
    let app = app_from(state);
    let token = login_token(&app, OWNER).await;
    let (status, body) = get(&app, ADMIN_USERS_PATH, &token).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    let (status, body) = get(&app, ADMIN_AUDIT_PATH, &token).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    let (status, body) = patch_role(&app, "anyone", &token, "member").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);

    // A failing admin store is also fail-closed for all three routes.
    let state = AppState::new(Config::default()).with_admin_store(Arc::new(FailingAdminStore));
    state
        .auth_store()
        .create_user(member(OWNER, "owner"))
        .expect("create owner");
    let app = app_from(state);
    let token = login_token(&app, OWNER).await;
    for request in [
        with_token(request("GET", ADMIN_USERS_PATH), &token),
        with_token(request("GET", ADMIN_AUDIT_PATH), &token),
        with_token(
            json_request(
                "PATCH",
                &uri_with_id(ADMIN_USER_ITEM_PATH, "someone"),
                &json!({"role": "member"}),
            ),
            &token,
        ),
    ] {
        let (status, body) = call(&app, request).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_error(&body, ERROR_CODE_INTERNAL);
    }

    // Sanity: SqliteAdminStore is constructible from a migrated store.
    let store = Arc::new(SqliteStore::open_in_memory().expect("open in-memory store"));
    let _ = SqliteAdminStore::new(store);
}
