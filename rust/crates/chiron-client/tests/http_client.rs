#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::time::Duration;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, CreateSessionRequest, HttpChironClient,
    TransportErrorKind,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_token_one_0123456789abcdef";
const TOKEN_TWO: &str = "chiron_token_two_fedcba9876543210";
const OWNER_EMAIL: &str = "owner@local";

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
        "password_set": false,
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

fn session_envelope(id: &str, title: &str, created_at: &str, updated_at: &str) -> String {
    json!({
        "success": true,
        "data": { "id": id, "title": title, "created_at": created_at, "updated_at": updated_at }
    })
    .to_string()
}

#[tokio::test]
async fn local_owner_bootstrap_reads_current_session_and_logs_out() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    assert!(!client.is_authenticated());

    let owner = client.bootstrap_local().await.expect("local bootstrap");
    assert_eq!(owner.email, OWNER_EMAIL);
    assert_eq!(owner.name, "Owner");
    assert_eq!(owner.role, "owner");
    assert!(client.is_authenticated());

    let debug = format!("{client:?}");
    assert!(debug.contains("authenticated: true"), "{debug}");
    assert!(debug.contains(&server.base_url()), "{debug}");
    assert!(!debug.contains(TOKEN_ONE), "{debug}");

    let current = client.current_session().await.expect("current session");
    assert_eq!(current, owner);

    client.logout().await.expect("logout");
    assert!(!client.is_authenticated());

    let error = client.current_session().await.expect_err("signed out");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        3,
        "a signed-out client must not call the gateway"
    );

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(requests[0].body_json(), json!({ "mode": "local" }));
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(requests[0].header("authorization"), None);

    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/auth/session");
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert!(requests[1].body.is_empty());

    assert_eq!(requests[2].method, "DELETE");
    assert_eq!(requests[2].target, "/v1/auth/session");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
    assert!(requests[2].body.is_empty());

    for request in &requests {
        assert!(!request.target.contains(TOKEN_ONE), "{}", request.target);
        assert!(!request.body_text().contains(TOKEN_ONE));
    }
}

#[tokio::test]
async fn logout_without_a_token_is_a_local_noop() {
    let server = StubServer::start(Vec::new()).await;
    let client = client_for(&server);
    client.logout().await.expect("no-op logout");
    assert!(!client.is_authenticated());
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn password_login_replaces_token_and_never_exposes_it() {
    let password = "correct horse battery staple";
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, auth_envelope(TOKEN_TWO, "alice@example.com", "member")),
        StubResponse::json(200, auth_envelope(TOKEN_TWO, "alice@example.com", "member")),
    ])
    .await;
    let client = client_for(&server);

    let first = client
        .login("alice@example.com", password)
        .await
        .expect("first login");
    assert_eq!(first.email, "alice@example.com");
    assert_eq!(first.role, "member");
    assert!(client.is_authenticated());

    let debug = format!("{client:?}");
    assert!(!debug.contains(TOKEN_ONE), "{debug}");
    assert!(!debug.contains(password), "{debug}");
    assert!(!format!("{first:?}").contains(TOKEN_ONE));

    let second = client.login("alice", password).await.expect("second login");
    assert_eq!(second.email, "alice@example.com");
    let current = client.current_session().await.expect("current session");
    assert_eq!(current.email, "alice@example.com");

    let requests = server.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(
        requests[0].body_json(),
        json!({ "email": "alice@example.com", "password": password, "mode": "password" })
    );
    assert_eq!(requests[0].header("authorization"), None);
    assert_eq!(
        requests[1].body_json(),
        json!({ "email": "alice", "password": password, "mode": "password" })
    );
    let bearer_two = format!("Bearer {TOKEN_TWO}");
    assert_eq!(requests[2].target, "/v1/auth/session");
    assert_eq!(
        requests[2].header("authorization"),
        Some(bearer_two.as_str())
    );
}

#[tokio::test]
async fn rejected_login_does_not_discard_an_existing_session() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","error":"invalid email or password","message":"invalid email or password"}"#,
        ),
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "right-password")
        .await
        .expect("login");

    let error = client
        .login("alice@example.com", "wrong-password")
        .await
        .expect_err("bad password");
    assert_eq!(
        error,
        ClientError::Unauthenticated("invalid email or password".to_owned()),
        "{error}"
    );
    assert!(
        client.is_authenticated(),
        "a failed login must not clear an existing token"
    );
    client
        .current_session()
        .await
        .expect("the old token still works");

    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(
        server.requests()[2].header("authorization"),
        Some(bearer.as_str())
    );
}

#[tokio::test]
async fn authenticated_401_clears_token_and_later_calls_fail_fast() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","message":"session expired"}"#,
        ),
        StubResponse::json(200, auth_envelope(TOKEN_TWO, "alice@example.com", "member")),
        StubResponse::json(
            201,
            session_envelope(
                "sess_new",
                "fresh",
                "2023-11-14T22:13:20Z",
                "2023-11-14T22:13:20Z",
            ),
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.current_session().await.expect_err("401");
    assert_eq!(
        error,
        ClientError::Unauthenticated("session expired".to_owned()),
        "{error}"
    );
    assert!(!client.is_authenticated());
    let debug = format!("{client:?}");
    assert!(!debug.contains("authenticated: true"), "{debug}");
    assert!(!debug.contains(TOKEN_ONE), "{debug}");

    let error = client
        .list_sessions(20, 0)
        .await
        .expect_err("no token left");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        2,
        "a missing token must fail before any request"
    );

    client
        .login("alice@example.com", "pw")
        .await
        .expect("re-login");
    let created = client
        .create_session(&CreateSessionRequest::new("fresh"))
        .await
        .expect("create after re-login");
    assert_eq!(created.id, "sess_new");
    let bearer_two = format!("Bearer {TOKEN_TWO}");
    assert_eq!(
        server.requests()[3].header("authorization"),
        Some(bearer_two.as_str())
    );
}

#[tokio::test]
async fn sessions_create_list_read_and_delete_round_trip() {
    let list = json!({
        "success": true,
        "data": {
            "items": [
                {
                    "id": "sess_two",
                    "title": "Second",
                    "created_at": "2024-02-29T00:00:00Z",
                    "updated_at": "2024-02-29T00:00:01Z"
                },
                {
                    "id": "sess_three",
                    "title": "Third",
                    "created_at": "1970-01-01T00:00:00Z",
                    "updated_at": "1970-01-01T00:00:00Z"
                }
            ],
            "total": 42,
            "limit": 20,
            "offset": 40
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(
            201,
            session_envelope(
                "sess_one",
                "第一会话",
                "2023-11-14T22:13:20Z",
                "2023-11-14T22:14:20Z",
            ),
        ),
        StubResponse::json(200, list),
        StubResponse::json(
            200,
            session_envelope(
                "sess_one",
                "第一会话",
                "2023-11-14T22:13:20Z",
                "2023-11-14T22:14:20Z",
            ),
        ),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let request = CreateSessionRequest::new("第一会话").with_model("model-x");
    let created = client.create_session(&request).await.expect("create");
    assert_eq!(created.id, "sess_one");
    assert_eq!(created.title, "第一会话");
    assert_eq!(created.model, None, "the current gateway ignores model");
    assert_eq!(created.created_at, 1_700_000_000_000);
    assert_eq!(created.updated_at, 1_700_000_060_000);

    let page = client.list_sessions(20, 40).await.expect("list");
    assert_eq!(page.total, Some(42));
    assert_eq!(page.next_cursor, None);
    assert_eq!(page.sessions.len(), 2);
    assert_eq!(page.sessions[0].id, "sess_two");
    assert_eq!(page.sessions[0].title, "Second");
    assert_eq!(page.sessions[0].model, None);
    assert_eq!(page.sessions[0].created_at, 1_709_164_800_000);
    assert_eq!(page.sessions[0].updated_at, 1_709_164_801_000);
    assert_eq!(page.sessions[1].id, "sess_three");
    assert_eq!(page.sessions[1].created_at, 0);
    assert_eq!(page.sessions[1].updated_at, 0);

    let fetched = client.get_session("sess_one").await.expect("get");
    assert_eq!(fetched, created);

    client.delete_session("sess_one").await.expect("delete");

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN_ONE}");
    for request in &requests[1..] {
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
    }
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, "/v1/sessions");
    assert_eq!(
        requests[1].body_json(),
        json!({ "title": "第一会话", "model": "model-x" })
    );
    assert_eq!(requests[2].method, "GET");
    assert_eq!(requests[2].target, "/v1/sessions?limit=20&offset=40");
    assert_eq!(requests[2].header("accept"), Some("application/json"));
    assert!(requests[2].body.is_empty());
    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].target, "/v1/sessions/sess_one");
    assert_eq!(requests[4].method, "DELETE");
    assert_eq!(requests[4].target, "/v1/sessions/sess_one");
    assert!(requests[4].body.is_empty());
}

#[tokio::test]
async fn accepts_unwrapped_contract_shaped_payloads() {
    let login = json!({
        "token": TOKEN_ONE,
        "user": {
            "id": "usr_9",
            "email": "bob@example.com",
            "name": "Bob",
            "role": "member",
            "tenantId": 7,
            "passwordSet": true,
            "mustChangePassword": false
        }
    })
    .to_string();
    let list = json!({
        "sessions": [
            { "id": "sess_c", "title": "Contract", "model": "m1", "createdAt": 11, "updatedAt": 22 }
        ],
        "total": 1,
        "nextCursor": "cursor-2"
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, login),
        StubResponse::json(200, list),
    ])
    .await;
    let client = client_for(&server);

    let user = client.login("bob", "pw").await.expect("login");
    assert_eq!(user.tenant_id, Some(7));
    assert_eq!(user.password_set, Some(true));
    assert_eq!(user.must_change_password, Some(false));

    let page = client.list_sessions(1, 0).await.expect("list");
    assert_eq!(page.total, Some(1));
    assert_eq!(page.next_cursor.as_deref(), Some("cursor-2"));
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].model.as_deref(), Some("m1"));
    assert_eq!(page.sessions[0].created_at, 11);
    assert_eq!(page.sessions[0].updated_at, 22);
}

#[tokio::test]
async fn base_path_prefix_and_session_id_encoding_are_preserved() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(
            200,
            session_envelope(
                "sess/2",
                "Encoded",
                "2023-11-14T22:13:20Z",
                "2023-11-14T22:13:20Z",
            ),
        ),
        StubResponse::empty(204),
    ])
    .await;
    let base = format!("{}/api/", server.base_url());
    let config = ClientConfig::new(&base).expect("base URL with prefix");
    let client = HttpChironClient::new(config).expect("client");

    client.bootstrap_local().await.expect("bootstrap");
    let session = client.get_session("sess/2").await.expect("encoded get");
    assert_eq!(session.id, "sess/2");
    client
        .delete_session("sess/2")
        .await
        .expect("encoded delete");

    let requests = server.requests();
    assert_eq!(requests[0].target, "/api/v1/auth/session");
    assert_eq!(requests[1].target, "/api/v1/sessions/sess%2F2");
    assert_eq!(requests[2].target, "/api/v1/sessions/sess%2F2");
    assert_eq!(requests[2].method, "DELETE");
}

#[tokio::test]
async fn http_status_errors_are_categorized_and_secrets_are_redacted() {
    let secret_error = json!({
        "success": false,
        "code": "forbidden",
        "error": "denied",
        "message": format!(
            "denied for token {TOKEN_ONE}; retry with Bearer {TOKEN_ONE} or chiron_leak_0123456789abcdef using sk-live-ABCDEF0123456789"
        )
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(
            404,
            r#"{"success":false,"code":"not_found","error":"session not found","message":"session not found"}"#,
        ),
        StubResponse::json(403, secret_error),
        StubResponse::json(
            500,
            "internal failure chiron_raw_body_secret_0123456789 <html>",
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let missing = client.get_session("missing").await.expect_err("404");
    assert_eq!(
        missing,
        ClientError::HttpStatus {
            status: 404,
            code: Some("not_found".to_owned()),
            message: Some("session not found".to_owned()),
        }
    );

    let denied = client.get_session("forbidden").await.expect_err("403");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &denied
    else {
        panic!("expected HttpStatus, got {denied:?}");
    };
    assert_eq!(*status, 403);
    assert_eq!(code.as_deref(), Some("forbidden"));
    let message = message.as_deref().expect("sanitized message");
    for leaked in [
        TOKEN_ONE,
        "chiron_leak_0123456789abcdef",
        "sk-live-ABCDEF0123456789",
    ] {
        assert!(!message.contains(leaked), "leaked {leaked}: {message}");
        assert!(
            !denied.to_string().contains(leaked),
            "leaked {leaked}: {denied}"
        );
    }
    assert!(message.contains("[REDACTED]"), "{message}");
    assert!(
        message.chars().count() <= 241,
        "{}",
        message.chars().count()
    );

    let broken = client.get_session("broken").await.expect_err("500");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &broken
    else {
        panic!("expected HttpStatus, got {broken:?}");
    };
    assert_eq!(*status, 500);
    assert_eq!(*code, None);
    assert_eq!(*message, None, "non-JSON error bodies are never echoed");
    assert!(!broken.to_string().contains("chiron_raw_body_secret"));
    assert!(
        client.is_authenticated(),
        "403/404/500 must not clear the token"
    );
}

#[tokio::test]
async fn invalid_success_payloads_never_echo_the_response_body() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, "this is not json chiron_invalid_secret_0123456789"),
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"id":"s","title":"t","created_at":{"secret":"chiron_shape_secret_0123456789"}}}"#,
        ),
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"id":"s","title":"t","created_at":"not-a-date","updated_at":"2023-11-14T22:13:20Z"}}"#,
        ),
        StubResponse::json(
            200,
            r#"{"success":false,"code":"nope","message":"hidden chiron_body_message_secret_0123456789"}"#,
        ),
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"id":"s","title":"t","created_at":"2023-11-14T22:13:20Z"}}"#,
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.get_session("one").await.expect_err("non-json");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
        "{error}"
    );
    assert!(!error.to_string().contains("chiron_invalid_secret"));

    let error = client
        .get_session("two")
        .await
        .expect_err("wrong field type");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "session response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains("chiron_shape_secret"));

    let error = client
        .get_session("three")
        .await
        .expect_err("bad timestamp");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "session timestamp is not a valid RFC 3339 instant"),
        "{error}"
    );

    let error = client.get_session("four").await.expect_err("success false");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "gateway reported `success: false` with a success HTTP status"),
        "{error}"
    );
    assert!(!error.to_string().contains("chiron_body_message_secret"));

    let session = client
        .get_session("five")
        .await
        .expect("a missing updated_at defaults to 0");
    assert_eq!(session.updated_at, 0);
    assert_eq!(session.created_at, 1_700_000_000_000);
}

#[tokio::test]
async fn oversized_response_bodies_are_rejected() {
    let limit = 1024;
    let big_secret = "chiron_oversized_secret_0123456789";
    let big_list = json!({
        "success": true,
        "data": { "items": [], "total": 0, "pad": big_secret.repeat(100) }
    })
    .to_string();
    let big_error = format!("{}{}", "e".repeat(limit + 100), big_secret);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, big_list),
        StubResponse::json(500, big_error),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_max_response_bytes(limit)
        .expect("limit");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.list_sessions(20, 0).await.expect_err("too big");
    assert_eq!(error, ClientError::ResponseTooLarge { limit });

    let error = client
        .get_session("big-error")
        .await
        .expect_err("oversized error body");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &error
    else {
        panic!("expected HttpStatus, got {error:?}");
    };
    assert_eq!(*status, 500);
    assert_eq!(*code, None);
    assert_eq!(*message, None);
    assert!(!error.to_string().contains(big_secret));
}

#[tokio::test]
async fn slow_responses_map_to_a_timeout_transport_error() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, r#"{"success":true,"data":{"items":[],"total":0}}"#)
            .with_delay(Duration::from_secs(2)),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_request_timeout(Duration::from_millis(100))
        .expect("timeout");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.list_sessions(20, 0).await.expect_err("timeout");
    let ClientError::Transport { kind, message } = &error else {
        panic!("expected Transport, got {error:?}");
    };
    assert_eq!(*kind, TransportErrorKind::Timeout);
    assert!(!message.is_empty());
    assert!(!error.to_string().contains(TOKEN_ONE));
    assert!(
        client.is_authenticated(),
        "a timeout must not clear the token"
    );
}

#[tokio::test]
async fn auth_responses_without_a_usable_token_are_rejected() {
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            json!({ "success": true, "data": { "token": "", "user": user_json("a@b.c", "member") } })
                .to_string(),
        ),
        StubResponse::json(
            200,
            json!({ "success": true, "data": { "token": "bad token", "user": user_json("a@b.c", "member") } })
                .to_string(),
        ),
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "a@b.c", "member")),
    ])
    .await;
    let client = client_for(&server);

    let error = client.bootstrap_local().await.expect_err("missing token");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "auth response is missing a token"),
        "{error}"
    );
    assert!(!client.is_authenticated());

    let error = client.bootstrap_local().await.expect_err("invalid token");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "auth response contains an invalid token"),
        "{error}"
    );
    assert!(!client.is_authenticated());

    client
        .bootstrap_local()
        .await
        .expect("a valid token is stored");
    assert!(client.is_authenticated());
}
