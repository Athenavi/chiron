#![cfg(not(target_arch = "wasm32"))]

//! Notification client coverage: URL/body planning, DTO parsing, error mapping, token clearing,
//! and a real SQLite + gateway + client round trip (live failed turn, interrupted recovery,
//! mark-read / mark-all-read, isolation and RBAC).

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    AVAILABLE_NOTIFICATION_KINDS, ChironClient, ClientConfig, ClientError, HttpChironClient,
    NOTIFICATION_KIND_TURN_FAILED, NOTIFICATION_KIND_TURN_INTERRUPTED, NotificationDeleteResult,
    NotificationItem, NotificationListResponse, NotificationReadResult, NotificationsReadAllResult,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::TURN_RECOVERY_REASON;
use chiron_gateway::router;
use chiron_store::{NewSession, NewTurn, SessionScope, SqliteStore, TurnOutcome, UserUpdate};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_notifications_token_0123456789";
const PASSWORD: &str = "notifications-client-password";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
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

fn item_json(id: &str, kind: &str, read_at: Option<i64>) -> Value {
    json!({
        "id": id,
        "kind": kind,
        "sessionId": "sess_1",
        "turnId": format!("turn_{id}"),
        "detail": "provider failed",
        "readAt": read_at,
        "createdAt": 1_700_000_000_000_i64
    })
}

fn item(id: &str, kind: &str, read_at: Option<i64>) -> NotificationItem {
    NotificationItem {
        id: id.to_owned(),
        kind: kind.to_owned(),
        session_id: "sess_1".to_owned(),
        turn_id: format!("turn_{id}"),
        detail: Some("provider failed".to_owned()),
        read_at,
        created_at: 1_700_000_000_000,
    }
}

async fn login_stub(client: &HttpChironClient) {
    let user = client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");
    assert_eq!(user.email, "alice@example.com");
}

#[tokio::test]
async fn notifications_build_urls_bodies_and_parse_round_trip_payloads() {
    let page = json!({
        "items": [
            item_json("ntf_new", NOTIFICATION_KIND_TURN_FAILED, None),
            item_json("ntf_old", NOTIFICATION_KIND_TURN_INTERRUPTED, Some(1_700_000_001_000_i64))
        ],
        "total": 5,
        "unread": 3,
        "limit": 2,
        "offset": 0
    });
    let unread_page = json!({
        "items": [item_json("ntf_new", NOTIFICATION_KIND_TURN_FAILED, None)],
        "total": 3,
        "unread": 3,
        "limit": 20,
        "offset": 0
    });
    let read_payload = json!({
        "notification": item_json("ntf_new", NOTIFICATION_KIND_TURN_FAILED, Some(1_700_000_002_000_i64)),
        "unread": 2
    });
    let read_all_payload = json!({ "updated": 2, "unread": 0, "readAt": 1_700_000_003_000_i64 });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "owner")),
        StubResponse::json(200, envelope(page.clone())),
        StubResponse::json(200, envelope(unread_page.clone())),
        StubResponse::json(200, envelope(read_payload.clone())),
        StubResponse::json(200, envelope(read_all_payload.clone())),
        StubResponse::json(200, envelope(read_payload.clone())),
    ])
    .await;
    let client = client_for(&server);
    login_stub(&client).await;

    let listed = client
        .list_notifications(2, 0, false)
        .await
        .expect("list all");
    assert_eq!(
        listed,
        NotificationListResponse {
            items: vec![
                item("ntf_new", NOTIFICATION_KIND_TURN_FAILED, None),
                item(
                    "ntf_old",
                    NOTIFICATION_KIND_TURN_INTERRUPTED,
                    Some(1_700_000_001_000)
                ),
            ],
            total: 5,
            unread: 3,
            limit: 2,
            offset: 0,
        }
    );
    assert!(listed.has_more());
    assert!(listed.items[0].is_unread());
    assert!(!listed.items[1].is_unread());
    assert!(listed.items.iter().all(NotificationItem::has_known_kind));
    assert_eq!(
        AVAILABLE_NOTIFICATION_KINDS,
        [
            NOTIFICATION_KIND_TURN_FAILED,
            NOTIFICATION_KIND_TURN_INTERRUPTED
        ]
    );

    let unread = client
        .list_notifications(20, 0, true)
        .await
        .expect("list unread");
    assert_eq!(unread.total, 3);
    assert_eq!(unread.unread, 3);
    assert!(
        unread.has_more(),
        "1 of 3 matching unread notifications loaded"
    );
    assert_eq!(
        unread.items,
        vec![item("ntf_new", NOTIFICATION_KIND_TURN_FAILED, None)]
    );

    let read = client
        .mark_notification_read("ntf_new")
        .await
        .expect("mark read");
    assert_eq!(
        read,
        NotificationReadResult {
            notification: item(
                "ntf_new",
                NOTIFICATION_KIND_TURN_FAILED,
                Some(1_700_000_002_000)
            ),
            unread: 2,
        }
    );

    let read_all = client
        .mark_all_notifications_read()
        .await
        .expect("mark all read");
    assert_eq!(
        read_all,
        NotificationsReadAllResult {
            updated: 2,
            unread: 0,
            read_at: 1_700_000_003_000,
        }
    );

    // 特殊字符 id 必须作为单个路径段被百分号编码；服务端收到的 body 是 `{}`。
    let encoded = client
        .mark_notification_read("id/with space?#")
        .await
        .expect("encoded id");
    assert_eq!(encoded.notification.id, "ntf_new");

    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    for (index, request) in requests.iter().enumerate().skip(1) {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN_ONE}").as_str()),
            "request {index} must authenticate with the stored bearer token"
        );
    }
    assert_eq!(requests[1].target, "/v1/notifications?limit=2&offset=0");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[2].target,
        "/v1/notifications?limit=20&offset=0&unread=true"
    );
    assert_eq!(requests[3].target, "/v1/notifications/ntf_new/read");
    assert_eq!(requests[3].method, "POST");
    assert_eq!(requests[3].body_json(), json!({}));
    assert_eq!(requests[4].target, "/v1/notifications/read-all");
    assert_eq!(requests[4].method, "POST");
    assert_eq!(requests[4].body_json(), json!({}));
    assert_eq!(
        requests[5].target,
        "/v1/notifications/id%2Fwith%20space%3F%23/read"
    );
    assert_eq!(requests[5].body_json(), json!({}));
}

#[tokio::test]
async fn notifications_map_errors_keep_or_clear_the_token_like_other_endpoints() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "owner")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(400, error_body("bad_request", "invalid pagination")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(200, r#"{"success":true,"data":{"items":"not-an-array"}}"#),
        StubResponse::json(
            200,
            envelope(json!({
                "items": [{
                    "id": "   ",
                    "kind": "turn_failed",
                    "sessionId": "sess_1",
                    "turnId": "turn_1",
                    "createdAt": 1
                }],
                "total": 1,
                "unread": 1,
                "limit": 20,
                "offset": 0
            })),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    login_stub(&client).await;

    let forbidden = client
        .list_notifications(20, 0, false)
        .await
        .expect_err("403");
    assert_eq!(
        forbidden,
        ClientError::HttpStatus {
            status: 403,
            code: Some("forbidden".to_owned()),
            message: Some("insufficient permissions".to_owned()),
        }
    );
    assert!(client.is_authenticated());

    let bad_request = client
        .list_notifications(0, 0, false)
        .await
        .expect_err("400");
    assert!(
        matches!(bad_request, ClientError::HttpStatus { status: 400, .. }),
        "{bad_request}"
    );
    assert!(client.is_authenticated());

    let not_found = client
        .mark_notification_read("missing")
        .await
        .expect_err("404");
    assert!(
        matches!(not_found, ClientError::HttpStatus { status: 404, .. }),
        "{not_found}"
    );
    assert!(client.is_authenticated());

    let unavailable = client.mark_all_notifications_read().await.expect_err("500");
    assert!(
        matches!(unavailable, ClientError::HttpStatus { status: 500, .. }),
        "{unavailable}"
    );
    assert!(client.is_authenticated());

    let malformed = client
        .list_notifications(20, 0, false)
        .await
        .expect_err("malformed");
    assert!(
        matches!(malformed, ClientError::InvalidResponse(_)),
        "{malformed}"
    );
    let blank_required_field = client
        .list_notifications(20, 0, false)
        .await
        .expect_err("blank id");
    assert!(
        matches!(blank_required_field, ClientError::InvalidResponse(_)),
        "{blank_required_field}"
    );
    assert!(client.is_authenticated());

    // 401 清除本地令牌；后续调用在本地即失败，不再发请求。
    let unauthorized = client
        .list_notifications(20, 0, false)
        .await
        .expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let before = server.request_count();
    let after = client
        .list_notifications(20, 0, false)
        .await
        .expect_err("signed out");
    assert!(matches!(after, ClientError::Unauthenticated(_)), "{after}");
    assert_eq!(server.request_count(), before);
}

#[tokio::test]
async fn notification_delete_and_clear_plan_urls_bodies_and_parse_results() {
    let deleted = json!({ "deleted": 1, "unread": 2, "total": 4 });
    let cleared_read = json!({ "deleted": 1, "unread": 2, "total": 2 });
    let cleared_all = json!({ "deleted": 2, "unread": 0, "total": 0 });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "owner")),
        StubResponse::json(200, envelope(deleted.clone())),
        StubResponse::json(200, envelope(deleted.clone())),
        StubResponse::json(200, envelope(cleared_read.clone())),
        StubResponse::json(200, envelope(cleared_all.clone())),
        StubResponse::json(404, error_body("not_found", "resource not found")),
    ])
    .await;
    let client = client_for(&server);
    login_stub(&client).await;

    let result = client
        .delete_notification("ntf_1")
        .await
        .expect("delete notification");
    assert_eq!(
        result,
        NotificationDeleteResult {
            deleted: 1,
            unread: 2,
            total: 4,
        }
    );
    // 特殊字符 id 必须作为单个路径段被百分号编码。
    let encoded = client
        .delete_notification("id/with space?#")
        .await
        .expect("encoded delete");
    assert_eq!(encoded, result);

    let cleared_read = client
        .clear_read_notifications()
        .await
        .expect("clear read notifications");
    assert_eq!(
        cleared_read,
        NotificationDeleteResult {
            deleted: 1,
            unread: 2,
            total: 2,
        }
    );
    let cleared_all = client
        .clear_all_notifications()
        .await
        .expect("clear all notifications");
    assert_eq!(
        cleared_all,
        NotificationDeleteResult {
            deleted: 2,
            unread: 0,
            total: 0,
        }
    );

    // 不存在 / 已被删除（或属于他人）的 id 是 HTTP 404；令牌保留。
    let missing = client
        .delete_notification("missing")
        .await
        .expect_err("404 delete");
    assert!(
        matches!(missing, ClientError::HttpStatus { status: 404, .. }),
        "{missing}"
    );
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    for (index, request) in requests.iter().enumerate().skip(1) {
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN_ONE}").as_str()),
            "request {index} must authenticate with the stored bearer token"
        );
    }
    assert_eq!(requests[1].method, "DELETE");
    assert_eq!(requests[1].target, "/v1/notifications/ntf_1");
    assert!(
        requests[1].body.is_empty(),
        "single delete must not send a JSON body"
    );
    assert_eq!(requests[2].method, "DELETE");
    assert_eq!(
        requests[2].target,
        "/v1/notifications/id%2Fwith%20space%3F%23"
    );
    assert_eq!(requests[3].method, "POST");
    assert_eq!(requests[3].target, "/v1/notifications/clear-read");
    assert_eq!(requests[3].body_json(), json!({}));
    assert_eq!(requests[4].method, "POST");
    assert_eq!(requests[4].target, "/v1/notifications/clear-all");
    assert_eq!(requests[4].body_json(), json!({}));
    assert_eq!(requests[5].method, "DELETE");
    assert_eq!(requests[5].target, "/v1/notifications/missing");
    assert!(requests[5].body.is_empty());
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-notifications-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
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

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_with_role(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

fn seed_failed_turn(
    store: &SqliteStore,
    owner_id: &str,
    tenant_id: i64,
    title: &str,
) -> (String, String) {
    let scope = SessionScope::new(owner_id, tenant_id);
    let session = store
        .create_session(NewSession::new(scope.clone(), title))
        .expect("create session");
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create running turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &turn.id,
            TurnOutcome::failed("client round trip failure"),
        )
        .expect("finish failed turn");
    (session.id, turn.id)
}

#[tokio::test]
async fn client_notifications_round_trip_real_gateway_producers_isolation_and_errors() {
    let dir = temp_dir("gateway");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));

    // 先建账号（此时没有任何 running 回合，恢复是空操作），再预置一个进程中断遗留的
    // running 回合；重新构造网关状态触发真实的 recover_running_turns 生产者。
    let (alice, bob, carol, guest) = {
        let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
        let alice = state
            .auth_store()
            .create_user(NewUser::with_password("alice@example.com", PASSWORD))
            .expect("create alice");
        let bob = state
            .auth_store()
            .create_user(NewUser::with_password("bob@example.com", PASSWORD))
            .expect("create bob");
        let carol = state
            .auth_store()
            .create_user(NewUser::with_password("carol@example.com", PASSWORD))
            .expect("create carol");
        let guest = state
            .auth_store()
            .create_user(user_with_role("guest@example.com", "guest"))
            .expect("create guest");
        store
            .update_user(&carol.id, UserUpdate::new().with_tenant_id(2))
            .expect("move carol to tenant 2");
        (alice, bob, carol, guest)
    };
    let alice_scope = SessionScope::new(&alice.id, alice.tenant_id);
    let alice_session = store
        .create_session(NewSession::new(alice_scope.clone(), "interrupted session"))
        .expect("create alice session");
    let alice_interrupted_turn = store
        .create_turn_for(&alice_scope, &alice_session.id, NewTurn::new())
        .expect("create running turn");

    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    assert_eq!(
        store
            .list_notifications(
                &chiron_store::NotificationScope::new(&alice.id, alice.tenant_id),
                20,
                0,
                false
            )
            .expect("list after recovery")
            .total,
        1,
        "startup recovery must have produced the interrupted notification"
    );
    // 恢复后真实失败的回合（store 事务与 live 回合共用 finish_turn_for）。
    let (alice_session_failed, _) =
        seed_failed_turn(&store, &alice.id, alice.tenant_id, "failed session");
    let (bob_session, _) = seed_failed_turn(&store, &bob.id, bob.tenant_id, "bob session");
    // carol 的本地记录仍是迁移前的 tenant 1，但数据库与登录令牌已把她放到 tenant 2：
    // 通知必须归属于 tenant 2，才能在 carol 自己的作用域里被看到。
    let (carol_session, _) = seed_failed_turn(&store, &carol.id, 2, "carol session");

    let (base, shutdown_tx, server) = start_gateway(state).await;
    let alice_client = client_for_base(&base);
    alice_client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");

    // 两种真实生产者各一条：失败回合（较新）在前，恢复中断（较早）在后。
    let page = alice_client
        .list_notifications(20, 0, false)
        .await
        .expect("alice list");
    assert_eq!(page.total, 2, "{page:?}");
    assert_eq!(page.unread, 2);
    assert_eq!(page.limit, 20);
    assert_eq!(page.offset, 0);
    assert_eq!(page.items.len(), 2);
    assert!(!page.has_more());
    assert_eq!(page.items[0].kind, NOTIFICATION_KIND_TURN_FAILED);
    assert_eq!(page.items[0].session_id, alice_session_failed);
    assert_eq!(
        page.items[0].detail.as_deref(),
        Some("client round trip failure")
    );
    assert_eq!(page.items[1].kind, NOTIFICATION_KIND_TURN_INTERRUPTED);
    assert_eq!(page.items[1].session_id, alice_session.id);
    assert_eq!(page.items[1].turn_id, alice_interrupted_turn.id);
    assert_eq!(page.items[1].detail.as_deref(), Some(TURN_RECOVERY_REASON));
    assert!(page.items.iter().all(NotificationItem::is_unread));
    assert!(page.items.iter().all(NotificationItem::has_known_kind));

    // 分页：limit=1 两页覆盖全部，unread 始终是全量未读数。
    let first = alice_client
        .list_notifications(1, 0, false)
        .await
        .expect("first page");
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.total, 2);
    assert_eq!(first.unread, 2);
    assert!(first.has_more());
    let second = alice_client
        .list_notifications(1, 1, false)
        .await
        .expect("second page");
    assert_eq!(second.items.len(), 1);
    assert!(!second.has_more());
    assert_ne!(first.items[0].id, second.items[0].id);

    // 单条已读：真实未读数递减；重复标记幂等保留 readAt。
    let target = page.items[0].clone();
    let read = alice_client
        .mark_notification_read(&target.id)
        .await
        .expect("mark read");
    let read_at = read.notification.read_at.expect("readAt is persisted");
    assert!(read_at > 0);
    assert_eq!(read.notification.id, target.id);
    assert_eq!(read.unread, 1);
    let again = alice_client
        .mark_notification_read(&target.id)
        .await
        .expect("mark read again");
    assert_eq!(again.notification.read_at, Some(read_at));
    assert_eq!(again.unread, 1);

    let unread_page = alice_client
        .list_notifications(20, 0, true)
        .await
        .expect("unread page");
    assert_eq!(unread_page.total, 1);
    assert_eq!(unread_page.unread, 1);
    assert_eq!(unread_page.items.len(), 1);
    assert_eq!(unread_page.items[0].id, page.items[1].id);

    // 全部已读：updated 只计这次新标记的那 1 条；readAll 后未读为 0。
    let read_all = alice_client
        .mark_all_notifications_read()
        .await
        .expect("mark all read");
    assert_eq!(read_all.updated, 1);
    assert_eq!(read_all.unread, 0);
    assert!(read_all.read_at > 0);
    let again_all = alice_client
        .mark_all_notifications_read()
        .await
        .expect("mark all read again");
    assert_eq!(again_all.updated, 0);
    assert_eq!(again_all.unread, 0);
    let all_after = alice_client
        .list_notifications(20, 0, false)
        .await
        .expect("all after read");
    assert!(all_after.items.iter().all(|item| item.read_at.is_some()));
    assert!(
        all_after
            .items
            .iter()
            .find(|item| item.id == target.id)
            .and_then(|item| item.read_at)
            == Some(read_at),
        "mark-all must not overwrite the earlier single-read readAt"
    );
    let unread_after = alice_client
        .list_notifications(20, 0, true)
        .await
        .expect("unread after mark all");
    assert_eq!(unread_after.items.len(), 0);
    assert_eq!(unread_after.total, 0);
    assert_eq!(unread_after.unread, 0);

    // 其他用户只看到自己的通知，且不能标记 alice 的通知（404），alice 的已读状态不变。
    let bob_client = client_for_base(&base);
    bob_client
        .login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");
    let bob_page = bob_client
        .list_notifications(20, 0, false)
        .await
        .expect("bob list");
    assert_eq!(bob_page.total, 1);
    assert_eq!(bob_page.unread, 1);
    assert_eq!(bob_page.items[0].session_id, bob_session);
    let foreign = bob_client
        .mark_notification_read(&page.items[1].id)
        .await
        .expect_err("bob cannot mark alice's notification");
    assert!(
        matches!(foreign, ClientError::HttpStatus { status: 404, .. }),
        "{foreign}"
    );
    assert!(bob_client.is_authenticated());
    let alice_still_read = alice_client
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after bob attempts");
    assert_eq!(alice_still_read.unread, 0);
    assert_eq!(alice_still_read.total, 2);

    // 另一租户只看到自己的通知（同 id 不同租户严格隔离）。
    let carol_client = client_for_base(&base);
    carol_client
        .login("carol@example.com", PASSWORD)
        .await
        .expect("carol login");
    let carol_page = carol_client
        .list_notifications(20, 0, false)
        .await
        .expect("carol list");
    assert_eq!(carol_page.total, 1);
    assert_eq!(carol_page.unread, 1);
    assert_eq!(carol_page.items[0].session_id, carol_session);

    // 无 chat:read / chat:write 权限的角色得到 403 且保留令牌。
    let guest_client = client_for_base(&base);
    guest_client
        .login("guest@example.com", PASSWORD)
        .await
        .expect("guest login");
    let forbidden = guest_client
        .list_notifications(20, 0, false)
        .await
        .expect_err("guest cannot list");
    assert!(
        matches!(forbidden, ClientError::HttpStatus { status: 403, .. }),
        "{forbidden}"
    );
    let forbidden_write = guest_client
        .mark_all_notifications_read()
        .await
        .expect_err("guest cannot mark read");
    assert!(
        matches!(forbidden_write, ClientError::HttpStatus { status: 403, .. }),
        "{forbidden_write}"
    );
    assert!(guest_client.is_authenticated());
    assert!(!guest.id.is_empty());
    assert!(!bob.id.is_empty());

    // 非法分页/过滤参数由网关 400 拒绝并保留令牌。
    for (limit, offset, unread_only) in [(0, 0, false), (101, 0, false), (20, 0, false)] {
        let result = alice_client
            .list_notifications(limit, offset, unread_only)
            .await;
        if (limit, offset, unread_only) == (20, 0, false) {
            result.expect("valid pagination");
        } else {
            let error = result.expect_err("invalid pagination");
            assert!(
                matches!(error, ClientError::HttpStatus { status: 400, .. }),
                "{error}"
            );
            assert!(alice_client.is_authenticated());
        }
    }

    // 未登录客户端在本地即返回 Unauthenticated，不发出请求。
    let anonymous = client_for_base(&base);
    let unauthorized = anonymous
        .list_notifications(20, 0, false)
        .await
        .expect_err("anonymous");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );

    // 重启（重新打开数据库并重新构造网关）：通知与已读状态保留，恢复不会重复通知。
    stop_gateway(shutdown_tx, server).await;
    let reopened = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&reopened));
    let (base, shutdown_tx, server) = start_gateway(state).await;
    let restarted = client_for_base(&base);
    restarted
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login after restart");
    let after_restart = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after restart");
    assert_eq!(
        after_restart.total, 2,
        "no duplicate notification after restart"
    );
    assert_eq!(after_restart.unread, 0);
    assert!(
        after_restart
            .items
            .iter()
            .all(|item| item.read_at.is_some())
    );

    // 删除单条与清空（已读 / 全部）：重启后的真实往返。此时 alice 仍持有 2 条已读通知。
    // 重启换了监听端口：bob / carol 必须用新 base 重新登录（旧 client 指向已停止的旧服务）。
    let bob_client = client_for_base(&base);
    bob_client
        .login("bob@example.com", PASSWORD)
        .await
        .expect("bob login after restart");
    let carol_client = client_for_base(&base);
    carol_client
        .login("carol@example.com", PASSWORD)
        .await
        .expect("carol login after restart");
    let bob_foreign_delete = bob_client
        .delete_notification(&page.items[0].id)
        .await
        .expect_err("bob cannot delete alice's notification");
    assert!(
        matches!(
            bob_foreign_delete,
            ClientError::HttpStatus { status: 404, .. }
        ),
        "{bob_foreign_delete}"
    );
    assert!(bob_client.is_authenticated());
    let bob_missing_delete = bob_client
        .delete_notification("missing-notification")
        .await
        .expect_err("unknown id is 404");
    assert!(
        matches!(
            bob_missing_delete,
            ClientError::HttpStatus { status: 404, .. }
        ),
        "{bob_missing_delete}"
    );
    let alice_after_foreign_delete = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after bob's delete attempts");
    assert_eq!(alice_after_foreign_delete.total, 2);
    assert_eq!(alice_after_foreign_delete.unread, 0);

    // alice 删除自己的第一条已读通知：总数减一、未读数不变；重复删除返回 404。
    let deleted_one = restarted
        .delete_notification(&page.items[0].id)
        .await
        .expect("delete own notification");
    assert_eq!(
        deleted_one,
        NotificationDeleteResult {
            deleted: 1,
            unread: 0,
            total: 1,
        }
    );
    let alice_after_delete = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after delete");
    assert_eq!(
        (alice_after_delete.total, alice_after_delete.unread),
        (1, 0)
    );
    assert_eq!(alice_after_delete.items[0].id, page.items[1].id);
    let repeat_delete = restarted
        .delete_notification(&page.items[0].id)
        .await
        .expect_err("deleting an already deleted notification is 404");
    assert!(
        matches!(repeat_delete, ClientError::HttpStatus { status: 404, .. }),
        "{repeat_delete}"
    );

    // bob（另一用户）：标记自己的通知已读后清空已读，只删除自己的那 1 条；重复清空 deleted=0。
    let bob_read = bob_client
        .mark_notification_read(&bob_page.items[0].id)
        .await
        .expect("bob mark read");
    assert_eq!(bob_read.unread, 0);
    let bob_cleared_read = bob_client
        .clear_read_notifications()
        .await
        .expect("bob clear read");
    assert_eq!(
        bob_cleared_read,
        NotificationDeleteResult {
            deleted: 1,
            unread: 0,
            total: 0,
        }
    );
    let bob_after_clear = bob_client
        .list_notifications(20, 0, false)
        .await
        .expect("bob list after clear-read");
    assert_eq!((bob_after_clear.total, bob_after_clear.unread), (0, 0));
    let bob_cleared_again = bob_client
        .clear_read_notifications()
        .await
        .expect("bob clear read again");
    assert_eq!(
        bob_cleared_again,
        NotificationDeleteResult {
            deleted: 0,
            unread: 0,
            total: 0,
        }
    );
    // bob 的清空不影响 alice 或 carol（另一租户）。
    assert_eq!(
        restarted
            .list_notifications(20, 0, false)
            .await
            .expect("alice after bob clear")
            .total,
        1
    );
    assert_eq!(
        carol_client
            .list_notifications(20, 0, false)
            .await
            .expect("carol after bob clear")
            .total,
        1
    );

    // 真实生产者仍可用：再为 alice 产生 2 条未读失败回合通知（现在 1 条已读 + 2 条未读）。
    let _ = seed_failed_turn(&store, &alice.id, alice.tenant_id, "clear round trip 1");
    let _ = seed_failed_turn(&store, &alice.id, alice.tenant_id, "clear round trip 2");
    let three = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list with new producer notifications");
    assert_eq!((three.total, three.unread), (3, 2));

    // 清空已读：只删除 1 条已读，保留 2 条未读。
    let cleared_read = restarted
        .clear_read_notifications()
        .await
        .expect("alice clear read");
    assert_eq!(
        cleared_read,
        NotificationDeleteResult {
            deleted: 1,
            unread: 2,
            total: 2,
        }
    );
    let after_clear_read = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after clear-read");
    assert_eq!((after_clear_read.total, after_clear_read.unread), (2, 2));
    assert!(
        after_clear_read
            .items
            .iter()
            .all(NotificationItem::is_unread)
    );

    // 清空全部：删除剩余 2 条未读；真实未读数与总数归零，重复调用 deleted=0。
    let cleared_all = restarted
        .clear_all_notifications()
        .await
        .expect("alice clear all");
    assert_eq!(
        cleared_all,
        NotificationDeleteResult {
            deleted: 2,
            unread: 0,
            total: 0,
        }
    );
    let after_clear_all = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after clear-all");
    assert_eq!((after_clear_all.total, after_clear_all.unread), (0, 0));
    assert!(after_clear_all.items.is_empty());
    let cleared_all_again = restarted
        .clear_all_notifications()
        .await
        .expect("alice clear all again");
    assert_eq!(
        cleared_all_again,
        NotificationDeleteResult {
            deleted: 0,
            unread: 0,
            total: 0,
        }
    );
    // 清空之后，真实失败回合仍会重新产生新的未读通知（清空不是禁用生产者）。
    let _ = seed_failed_turn(&store, &alice.id, alice.tenant_id, "after clear-all");
    let after_new_failure = restarted
        .list_notifications(20, 0, false)
        .await
        .expect("alice list after a new failure");
    assert_eq!((after_new_failure.total, after_new_failure.unread), (1, 1));
    assert_eq!(
        after_new_failure.items[0].kind,
        NOTIFICATION_KIND_TURN_FAILED
    );

    restarted.logout().await.expect("logout");
    assert!(matches!(
        restarted.list_notifications(20, 0, false).await,
        Err(ClientError::Unauthenticated(_))
    ));

    stop_gateway(shutdown_tx, server).await;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
