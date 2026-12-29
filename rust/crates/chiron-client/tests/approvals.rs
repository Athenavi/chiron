#![cfg(not(target_arch = "wasm32"))]

mod support;

use chiron_client::{ChironClient, ClientConfig, ClientError, HttpChironClient};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_approval_token_one_0123456789abcdef";
const TOKEN_TWO: &str = "chiron_approval_token_two_fedcba9876543210";
const INVALID_DECISION_MESSAGE: &str =
    "approval decision must be one of `approve`, `reject`, or `edit`";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn auth_envelope(token: &str) -> String {
    json!({
        "success": true,
        "data": {
            "token": token,
            "user": {
                "id": "usr_1",
                "email": "alice@example.com",
                "name": "Alice",
                "role": "member",
                "tenant_id": 1,
                "password_set": true,
                "must_change_password": false
            }
        }
    })
    .to_string()
}

/// Start a stub whose first response is a successful login, then log the client in.
async fn logged_in(responses: Vec<StubResponse>) -> (StubServer, HttpChironClient) {
    let mut scripted = vec![StubResponse::json(200, auth_envelope(TOKEN_ONE))];
    scripted.extend(responses);
    let server = StubServer::start(scripted).await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");
    (server, client)
}

#[tokio::test]
async fn cancel_turn_posts_an_empty_object_to_the_encoded_session_path() {
    let (server, client) = logged_in(vec![
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"cancelled":true,"note":"ignored"}}"#,
        ),
        StubResponse::empty(204),
    ])
    .await;
    let session_id = "sess/one?x#y z";

    client
        .cancel_turn(session_id)
        .await
        .expect("a 200 cancel response is accepted");
    assert!(client.is_authenticated());

    let dyn_client: &dyn ChironClient = &client;
    dyn_client
        .cancel_turn(session_id)
        .await
        .expect("a 204 cancel response is accepted through the trait object");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let bearer = format!("Bearer {TOKEN_ONE}");
    for request in &requests[1..] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/v1/sessions/sess%2Fone%3Fx%23y%20z/cancel");
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(request.body, b"{}".to_vec());
        assert!(!request.target.contains(TOKEN_ONE));
    }
    assert!(
        client.is_authenticated(),
        "a 2xx cancel response keeps the token"
    );
}

#[tokio::test]
async fn cancel_turn_classifies_404_409_and_403_and_redacts_error_bodies() {
    let (server, client) = logged_in(vec![
        StubResponse::json(
            404,
            r#"{"success":false,"code":"not_found","message":"session not found"}"#,
        ),
        StubResponse::json(
            409,
            r#"{"success":false,"code":"conflict","message":"turn is not running"}"#,
        ),
        StubResponse::json(
            500,
            format!("internal failure chiron_cancel_body_secret_0123456789 {TOKEN_ONE} <html>"),
        ),
        StubResponse::json(
            403,
            json!({
                "success": false,
                "code": "forbidden",
                "message": format!(
                    "denied for token {TOKEN_ONE} using sk-live-ABCDEF0123456789"
                )
            })
            .to_string(),
        ),
    ])
    .await;

    assert_eq!(
        client.cancel_turn("sess_1").await.expect_err("404"),
        ClientError::HttpStatus {
            status: 404,
            code: Some("not_found".to_owned()),
            message: Some("session not found".to_owned()),
        }
    );
    assert_eq!(
        client.cancel_turn("sess_1").await.expect_err("409"),
        ClientError::HttpStatus {
            status: 409,
            code: Some("conflict".to_owned()),
            message: Some("turn is not running".to_owned()),
        }
    );

    let error = client.cancel_turn("sess_1").await.expect_err("500");
    assert_eq!(
        error,
        ClientError::HttpStatus {
            status: 500,
            code: None,
            message: None,
        }
    );
    let rendered = error.to_string();
    for leaked in ["chiron_cancel_body_secret_0123456789", TOKEN_ONE] {
        assert!(!rendered.contains(leaked), "leaked {leaked}: {rendered}");
    }

    let error = client.cancel_turn("sess_1").await.expect_err("403");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &error
    else {
        panic!("expected HttpStatus, got {error:?}");
    };
    assert_eq!(*status, 403);
    assert_eq!(code.as_deref(), Some("forbidden"));
    let message = message.as_deref().expect("sanitized message");
    for leaked in [TOKEN_ONE, "sk-live-ABCDEF0123456789"] {
        assert!(!message.contains(leaked), "leaked {leaked}: {message}");
        assert!(
            !error.to_string().contains(leaked),
            "leaked {leaked}: {error}"
        );
    }
    assert!(message.contains("[REDACTED]"), "{message}");
    assert!(
        client.is_authenticated(),
        "403/404/409/500 must not clear the token"
    );
    assert_eq!(server.request_count(), 5);
}

#[tokio::test]
async fn cancel_turn_401_clears_the_token_and_later_calls_fail_locally() {
    let unauthorized = json!({
        "success": false,
        "code": "unauthorized",
        "message": format!("token {TOKEN_ONE} expired")
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(401, unauthorized),
        StubResponse::json(200, auth_envelope(TOKEN_TWO)),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.cancel_turn("sess_1").await.expect_err("401");
    let ClientError::Unauthenticated(message) = &error else {
        panic!("expected Unauthenticated, got {error:?}");
    };
    assert!(!message.contains(TOKEN_ONE), "leaked token: {message}");
    assert!(message.contains("[REDACTED]"), "{message}");
    assert!(!client.is_authenticated());
    let debug = format!("{client:?}");
    assert!(!debug.contains(TOKEN_ONE), "{debug}");

    let error = client.cancel_turn("sess_1").await.expect_err("signed out");
    assert_eq!(
        error,
        ClientError::Unauthenticated("no session token is held".to_owned())
    );
    assert_eq!(
        server.request_count(),
        2,
        "a signed-out client must not call the gateway"
    );

    client
        .login("alice@example.com", "pw")
        .await
        .expect("re-login");
    client
        .cancel_turn("sess_1")
        .await
        .expect("cancel after re-login");
    let bearer_two = format!("Bearer {TOKEN_TWO}");
    assert_eq!(
        server.requests()[3].header("authorization"),
        Some(bearer_two.as_str())
    );
}

#[tokio::test]
async fn respond_approval_sends_approve_reject_and_edit_bodies() {
    let (server, client) = logged_in(vec![
        StubResponse::json(200, r#"{"success":true,"data":{"status":"approved"}}"#),
        StubResponse::empty(204),
        StubResponse::json(200, "{}"),
        StubResponse::json(200, r#"{"success":true}"#),
        StubResponse::empty(204),
        StubResponse::json(200, "{}"),
    ])
    .await;
    let session_id = "sess_1";
    let tool_call_id = "call_1";
    let arguments = json!({
        "path": "/tmp/out.txt",
        "nested": { "n": 1, "ok": true },
        "items": [1, "two", null]
    });

    let dyn_client: &dyn ChironClient = &client;
    dyn_client
        .respond_approval(session_id, tool_call_id, "approve", None, None)
        .await
        .expect("approve through the trait object");
    client
        .respond_approval(
            session_id,
            tool_call_id,
            "reject",
            None,
            Some("not allowed"),
        )
        .await
        .expect("reject");
    client
        .respond_approval(
            session_id,
            tool_call_id,
            "edit",
            Some(arguments.clone()),
            Some("changed path"),
        )
        .await
        .expect("edit");
    client
        .respond_approval(session_id, tool_call_id, "edit", Some(json!("[1,2]")), None)
        .await
        .expect("string arguments are preserved verbatim");
    client
        .respond_approval(
            session_id,
            tool_call_id,
            "reject",
            Some(Value::Null),
            Some(""),
        )
        .await
        .expect("explicit null arguments and empty reason are included");
    client
        .respond_approval(
            session_id,
            tool_call_id,
            "approve",
            Some(json!([1, 2, 3])),
            None,
        )
        .await
        .expect("array arguments");
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 7);
    let bearer = format!("Bearer {TOKEN_ONE}");
    for request in &requests[1..] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/v1/sessions/sess_1/approvals/call_1");
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert_eq!(request.header("accept"), Some("application/json"));
        assert_eq!(request.header("content-type"), Some("application/json"));
    }

    assert_eq!(requests[1].body, br#"{"decision":"approve"}"#.to_vec());
    assert_eq!(
        requests[2].body,
        br#"{"decision":"reject","reason":"not allowed"}"#.to_vec()
    );
    assert_eq!(
        requests[3].body_json(),
        json!({
            "decision": "edit",
            "arguments": arguments.clone(),
            "reason": "changed path"
        })
    );
    assert_eq!(requests[3].body_json()["arguments"], arguments);
    assert_eq!(
        requests[4].body_json(),
        json!({ "decision": "edit", "arguments": "[1,2]" })
    );
    assert_eq!(
        requests[5].body_json(),
        json!({ "decision": "reject", "arguments": null, "reason": "" })
    );
    assert!(
        requests[5]
            .body_json()
            .as_object()
            .expect("object")
            .contains_key("arguments"),
        "Some(Value::Null) is serialized as an explicit null"
    );
    assert_eq!(
        requests[6].body_json(),
        json!({ "decision": "approve", "arguments": [1, 2, 3] })
    );

    let approve = requests[1].body_json();
    let approve = approve.as_object().expect("object");
    assert!(!approve.contains_key("arguments"), "{approve:?}");
    assert!(!approve.contains_key("reason"), "{approve:?}");
    let array_args = requests[6].body_json();
    let array_args = array_args.as_object().expect("object");
    assert!(!array_args.contains_key("reason"), "{array_args:?}");
}

#[tokio::test]
async fn respond_approval_percent_encodes_both_ids_as_single_path_segments() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, "{}"),
        StubResponse::json(200, "{}"),
    ])
    .await;
    let base = format!("{}/api/", server.base_url());
    let config = ClientConfig::new(&base).expect("base URL with prefix");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    client
        .respond_approval("sess/a b?c#d", "call/x y?z#w", "approve", None, None)
        .await
        .expect("encoded ids");
    client
        .respond_approval("sess/%é", "call/%é", "reject", None, None)
        .await
        .expect("percent and unicode ids");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].target,
        "/api/v1/sessions/sess%2Fa%20b%3Fc%23d/approvals/call%2Fx%20y%3Fz%23w"
    );
    assert_eq!(
        requests[2].target,
        "/api/v1/sessions/sess%2F%25%C3%A9/approvals/call%2F%25%C3%A9"
    );
    assert_eq!(requests[1].body_json(), json!({ "decision": "approve" }));
    assert_eq!(requests[2].body_json(), json!({ "decision": "reject" }));
}

#[tokio::test]
async fn respond_approval_classifies_400_404_409_403_and_500() {
    let (server, client) = logged_in(vec![
        StubResponse::json(
            400,
            r#"{"success":false,"code":"bad_request","message":"decision must be approve, reject or edit"}"#,
        ),
        StubResponse::json(
            404,
            r#"{"success":false,"code":"not_found","message":"approval not found"}"#,
        ),
        StubResponse::json(
            409,
            r#"{"success":false,"code":"conflict","message":"approval already resolved"}"#,
        ),
        StubResponse::json(
            500,
            format!(
                "internal failure chiron_approval_body_secret_0123456789 {TOKEN_ONE} <html>"
            ),
        ),
        StubResponse::json(
            403,
            json!({
                "success": false,
                "code": "forbidden",
                "message": format!(
                    "denied for token {TOKEN_ONE} using sk-live-ABCDEF0123456789"
                )
            })
            .to_string(),
        ),
    ])
    .await;

    assert_eq!(
        client
            .respond_approval("sess_1", "call_1", "approve", None, None)
            .await
            .expect_err("400"),
        ClientError::HttpStatus {
            status: 400,
            code: Some("bad_request".to_owned()),
            message: Some("decision must be approve, reject or edit".to_owned()),
        }
    );
    assert_eq!(
        client
            .respond_approval("sess_1", "missing", "reject", None, None)
            .await
            .expect_err("404"),
        ClientError::HttpStatus {
            status: 404,
            code: Some("not_found".to_owned()),
            message: Some("approval not found".to_owned()),
        }
    );
    assert_eq!(
        client
            .respond_approval("sess_1", "call_1", "edit", Some(json!({})), None)
            .await
            .expect_err("409"),
        ClientError::HttpStatus {
            status: 409,
            code: Some("conflict".to_owned()),
            message: Some("approval already resolved".to_owned()),
        }
    );

    let error = client
        .respond_approval("sess_1", "call_1", "approve", None, None)
        .await
        .expect_err("500");
    assert_eq!(
        error,
        ClientError::HttpStatus {
            status: 500,
            code: None,
            message: None,
        }
    );
    let rendered = error.to_string();
    for leaked in ["chiron_approval_body_secret_0123456789", TOKEN_ONE] {
        assert!(!rendered.contains(leaked), "leaked {leaked}: {rendered}");
    }

    let error = client
        .respond_approval("sess_1", "call_1", "approve", None, None)
        .await
        .expect_err("403");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &error
    else {
        panic!("expected HttpStatus, got {error:?}");
    };
    assert_eq!(*status, 403);
    assert_eq!(code.as_deref(), Some("forbidden"));
    let message = message.as_deref().expect("sanitized message");
    for leaked in [TOKEN_ONE, "sk-live-ABCDEF0123456789"] {
        assert!(!message.contains(leaked), "leaked {leaked}: {message}");
        assert!(
            !error.to_string().contains(leaked),
            "leaked {leaked}: {error}"
        );
    }
    assert!(message.contains("[REDACTED]"), "{message}");
    assert!(
        client.is_authenticated(),
        "400/403/404/409/500 must not clear the token"
    );
    assert_eq!(server.request_count(), 6);
}

#[tokio::test]
async fn respond_approval_401_clears_the_token_and_later_calls_fail_locally() {
    let unauthorized = json!({
        "success": false,
        "code": "unauthorized",
        "message": format!("token {TOKEN_ONE} expired")
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(401, unauthorized),
        StubResponse::json(200, auth_envelope(TOKEN_TWO)),
        StubResponse::json(200, "{}"),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client
        .respond_approval("sess_1", "call_1", "approve", None, None)
        .await
        .expect_err("401");
    let ClientError::Unauthenticated(message) = &error else {
        panic!("expected Unauthenticated, got {error:?}");
    };
    assert!(!message.contains(TOKEN_ONE), "leaked token: {message}");
    assert!(message.contains("[REDACTED]"), "{message}");
    assert!(!client.is_authenticated());

    let error = client
        .respond_approval("sess_1", "call_1", "approve", None, None)
        .await
        .expect_err("signed out");
    assert_eq!(
        error,
        ClientError::Unauthenticated("no session token is held".to_owned())
    );
    assert_eq!(
        server.request_count(),
        2,
        "a signed-out client must not call the gateway"
    );

    client
        .login("alice@example.com", "pw")
        .await
        .expect("re-login");
    client
        .respond_approval("sess_1", "call_1", "reject", None, Some("no"))
        .await
        .expect("approval after re-login");
    let bearer_two = format!("Bearer {TOKEN_TWO}");
    assert_eq!(
        server.requests()[3].header("authorization"),
        Some(bearer_two.as_str())
    );
}

#[tokio::test]
async fn invalid_approval_decisions_are_rejected_locally_without_a_request() {
    let (server, client) = logged_in(Vec::new()).await;
    let arguments = json!({ "path": "/tmp/out.txt" });

    for invalid in [
        "", "Approve", "approved", "approve ", "reject\n", "edit?", "unknown",
    ] {
        let error = client
            .respond_approval(
                "sess_1",
                "call_1",
                invalid,
                Some(arguments.clone()),
                Some("why"),
            )
            .await
            .expect_err(invalid);
        assert_eq!(
            error,
            ClientError::Config(INVALID_DECISION_MESSAGE.to_owned()),
            "{invalid:?}"
        );
    }

    assert_eq!(
        server.request_count(),
        1,
        "only the login request may reach the gateway"
    );
    assert!(
        client.is_authenticated(),
        "local validation must not touch auth state"
    );
}
