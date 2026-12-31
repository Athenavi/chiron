#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::time::Duration;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, MessageSummary, TurnResult,
};
use serde_json::json;
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_turn_token_one_0123456789abcdef";
const TOKEN_TWO: &str = "chiron_turn_token_two_fedcba9876543210";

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

#[tokio::test]
async fn run_turn_posts_an_empty_object_and_maps_the_completed_turn() {
    let session_id = "sess/one?x#y z";
    let assistant_at = "2023-11-14T22:13:21.500Z";
    let tool_at = "2023-11-14T22:13:22Z";
    let turn = json!({
        "success": true,
        "data": {
            "turn_id": "turn_1",
            "status": "completed",
            "messages": [
                {
                    "id": "msg_3",
                    "session_id": session_id,
                    "seq": 3,
                    "role": "assistant",
                    "content": "Hello from the model",
                    "created_at": assistant_at,
                    "tool_calls": [{
                        "id": "call_1",
                        "name": "echo",
                        "arguments": "{\"value\":\"hello\"}"
                    }]
                },
                {
                    "id": "msg_4",
                    "session_id": session_id,
                    "seq": 4,
                    "role": "tool",
                    "content": "echo {\"ok\":true}",
                    "created_at": tool_at,
                    "tool_call_id": "call_1",
                    "is_error": false
                }
            ],
            "input_tokens": 120,
            "output_tokens": 45,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, turn),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let result = client.run_turn(session_id).await.expect("completed turn");
    assert_eq!(result.turn_id, "turn_1");
    assert_eq!(result.status, "completed");
    assert_eq!(result.input_tokens, 120);
    assert_eq!(result.output_tokens, 45);
    assert_eq!(result.error, None);
    assert_eq!(
        result.messages,
        vec![
            MessageSummary {
                id: "msg_3".to_owned(),
                session_id: session_id.to_owned(),
                seq: 3,
                role: "assistant".to_owned(),
                content: "Hello from the model".to_owned(),
                created_at: 1_700_000_001_500,
                tool_calls: vec![chiron_client::MessageToolCall {
                    id: "call_1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: "{\"value\":\"hello\"}".to_owned(),
                }],
                tool_call_id: None,
                is_error: None,
                attachments: Vec::new(),
            },
            MessageSummary {
                id: "msg_4".to_owned(),
                session_id: session_id.to_owned(),
                seq: 4,
                role: "tool".to_owned(),
                content: "echo {\"ok\":true}".to_owned(),
                created_at: 1_700_000_002_000,
                tool_calls: Vec::new(),
                tool_call_id: Some("call_1".to_owned()),
                is_error: Some(false),
                attachments: Vec::new(),
            },
        ]
    );
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(
        requests[1].target,
        "/v1/sessions/sess%2Fone%3Fx%23y%20z/turns"
    );
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[1].header("accept"), Some("application/json"));
    assert_eq!(requests[1].header("content-type"), Some("application/json"));
    assert_eq!(requests[1].body_json(), json!({}));
    assert_eq!(requests[1].body, b"{}".to_vec());
    assert!(!requests[1].target.contains(TOKEN_ONE));
}

#[tokio::test]
async fn run_turn_accepts_camel_case_and_base_paths_but_requires_zero_or_more_messages() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(
            200,
            json!({
                "success": true,
                "data": {
                    "turnId": "turn_c",
                    "status": "completed",
                    "messages": [{
                        "id": "msg_c",
                        "sessionId": "sess_c",
                        "seq": 2,
                        "role": "assistant",
                        "content": "contract",
                        "createdAt": 22
                    }],
                    "inputTokens": 3,
                    "outputTokens": 4,
                    "error": null
                }
            })
            .to_string(),
        ),
        StubResponse::json(200, r#"{"success":true,"data":{"items":[],"total":0}}"#),
    ])
    .await;
    let base = format!("{}/api/", server.base_url());
    let config = ClientConfig::new(&base).expect("base URL with prefix");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let result = client.run_turn("sess_c").await.expect("camelCase turn");
    assert_eq!(
        result,
        TurnResult {
            turn_id: "turn_c".to_owned(),
            status: "completed".to_owned(),
            messages: vec![MessageSummary {
                id: "msg_c".to_owned(),
                session_id: "sess_c".to_owned(),
                seq: 2,
                role: "assistant".to_owned(),
                content: "contract".to_owned(),
                created_at: 22,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: None,
                attachments: Vec::new(),
            }],
            input_tokens: 3,
            output_tokens: 4,
            error: None,
        }
    );

    // The pre-existing message endpoints keep working unchanged alongside turns.
    let page = client.list_messages("sess_c").await.expect("list messages");
    assert!(page.messages.is_empty());

    let requests = server.requests();
    assert_eq!(requests[1].target, "/api/v1/sessions/sess_c/turns");
    assert_eq!(requests[2].target, "/api/v1/sessions/sess_c/messages");
}

#[tokio::test]
async fn run_turn_maps_failed_and_cancelled_statuses_and_keeps_the_token() {
    let failed = json!({
        "success": true,
        "data": {
            "turn_id": "turn_failed",
            "status": "failed",
            "messages": [{
                "id": "msg_partial",
                "session_id": "sess_1",
                "seq": 2,
                "role": "assistant",
                "content": "partial",
                "created_at": "1970-01-01T00:00:00Z"
            }],
            "input_tokens": 11,
            "output_tokens": 2,
            "error": "provider unavailable"
        }
    })
    .to_string();
    let cancelled = json!({
        "success": true,
        "data": {
            "turn_id": "turn_cancelled",
            "status": "cancelled",
            "messages": [],
            "input_tokens": 0,
            "output_tokens": 0,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, failed),
        StubResponse::json(200, cancelled),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let failed = client.run_turn("sess_1").await.expect("failed turn result");
    assert_eq!(failed.turn_id, "turn_failed");
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.error.as_deref(), Some("provider unavailable"));
    assert_eq!(failed.input_tokens, 11);
    assert_eq!(failed.output_tokens, 2);
    assert_eq!(failed.messages.len(), 1);
    assert_eq!(failed.messages[0].id, "msg_partial");
    assert_eq!(failed.messages[0].role, "assistant");

    let cancelled = client
        .run_turn("sess_1")
        .await
        .expect("cancelled turn result");
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(cancelled.error, None);
    assert!(cancelled.messages.is_empty());
    assert!(
        client.is_authenticated(),
        "a failed or cancelled turn is a successful HTTP response and keeps the token"
    );
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn run_turn_classifies_503_404_and_500_and_keeps_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(
            503,
            r#"{"success":false,"code":"provider_unavailable","message":"no provider is configured"}"#,
        ),
        StubResponse::json(
            404,
            r#"{"success":false,"code":"not_found","message":"session not found"}"#,
        ),
        StubResponse::json(
            500,
            "internal failure chiron_turn_body_secret_0123456789 <html>",
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    assert_eq!(
        client.run_turn("sess_1").await.expect_err("503"),
        ClientError::HttpStatus {
            status: 503,
            code: Some("provider_unavailable".to_owned()),
            message: Some("no provider is configured".to_owned()),
        }
    );
    assert_eq!(
        client.run_turn("missing").await.expect_err("404"),
        ClientError::HttpStatus {
            status: 404,
            code: Some("not_found".to_owned()),
            message: Some("session not found".to_owned()),
        }
    );
    let error = client.run_turn("sess_1").await.expect_err("500");
    assert_eq!(
        error,
        ClientError::HttpStatus {
            status: 500,
            code: None,
            message: None,
        }
    );
    assert!(!error.to_string().contains("chiron_turn_body_secret"));
    assert!(
        client.is_authenticated(),
        "503/404/500 must not clear the token"
    );
    assert_eq!(server.request_count(), 4);
}

#[tokio::test]
async fn run_turn_401_clears_the_token_and_later_calls_fail_fast() {
    let unauthorized = r#"{"success":false,"code":"unauthorized","message":"session expired"}"#;
    let completed = json!({
        "success": true,
        "data": {
            "turn_id": "turn_2",
            "status": "completed",
            "messages": [],
            "input_tokens": 1,
            "output_tokens": 1,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(401, unauthorized),
        StubResponse::json(200, auth_envelope(TOKEN_TWO)),
        StubResponse::json(200, completed),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.run_turn("sess_1").await.expect_err("401");
    assert_eq!(
        error,
        ClientError::Unauthenticated("session expired".to_owned())
    );
    assert!(!client.is_authenticated());

    let error = client.run_turn("sess_1").await.expect_err("signed out");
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
    let result = client
        .run_turn("sess_1")
        .await
        .expect("turn after re-login");
    assert_eq!(result.turn_id, "turn_2");
    let bearer_two = format!("Bearer {TOKEN_TWO}");
    assert_eq!(
        server.requests()[3].header("authorization"),
        Some(bearer_two.as_str())
    );
}

#[tokio::test]
async fn run_turn_rejects_empty_data_and_invalid_json_without_echoing_bodies() {
    let secret = "chiron_turn_payload_secret_0123456789";
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, r#"{"success":true,"data":{}}"#),
        StubResponse::json(200, format!("not json {secret}")),
        StubResponse::json(
            200,
            format!(r#"{{"success":false,"code":"nope","message":"hidden {secret}"}}"#),
        ),
        StubResponse::json(
            200,
            format!(
                r#"{{"success":true,"data":{{"turn_id":"t","status":"running","extra":"{secret}"}}}}"#
            ),
        ),
        StubResponse::json(
            200,
            format!(
                r#"{{"success":true,"data":{{"turn_id":"t","status":"completed","messages":[{{"id":"m","session_id":"s","seq":1,"role":"assistant","content":"x","created_at":{{"secret":"{secret}"}}}}]}}}}"#
            ),
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.run_turn("sess_1").await.expect_err("empty data");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "turn response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client.run_turn("sess_1").await.expect_err("non-JSON");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client.run_turn("sess_1").await.expect_err("success false");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "gateway reported `success: false` with a success HTTP status"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client.run_turn("sess_1").await.expect_err("unknown status");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "turn response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .run_turn("sess_1")
        .await
        .expect_err("wrong timestamp shape");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "turn response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    assert!(
        client.is_authenticated(),
        "invalid success payloads must not clear the token"
    );
}

#[tokio::test]
async fn oversized_turn_responses_are_rejected() {
    let limit = 1024;
    let big_secret = "chiron_turn_oversized_secret_0123456789";
    let big_turn = json!({
        "success": true,
        "data": {
            "turn_id": "turn_big",
            "status": "completed",
            "messages": [{
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "assistant",
                "content": big_secret.repeat(100),
                "created_at": "1970-01-01T00:00:00Z"
            }],
            "input_tokens": 0,
            "output_tokens": 0,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, big_turn),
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

    let error = client.run_turn("s").await.expect_err("oversized turn");
    assert_eq!(error, ClientError::ResponseTooLarge { limit });
    assert!(!error.to_string().contains(big_secret));
    assert!(client.is_authenticated());
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn run_turn_uses_the_turn_timeout_not_the_finite_request_timeout() {
    let turn = json!({
        "success": true,
        "data": {
            "turn_id": "turn_long",
            "status": "completed",
            "messages": [],
            "input_tokens": 0,
            "output_tokens": 0,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, turn).with_delay(Duration::from_millis(150)),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_request_timeout(Duration::from_millis(40))
        .expect("request timeout")
        .with_turn_timeout(Duration::from_millis(500))
        .expect("turn timeout");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let result = client
        .run_turn("sess_long")
        .await
        .expect("turn timeout must outlive the finite request timeout");
    assert_eq!(result.turn_id, "turn_long");
    assert_eq!(result.status, "completed");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn run_agent_uses_the_turn_timeout_not_the_finite_request_timeout() {
    let run = json!({
        "success": true,
        "data": {
            "sessionId": "sess_agent",
            "agentId": "agent_1",
            "agentName": "Agent",
            "turn": {
                "turn_id": "turn_agent",
                "status": "completed",
                "messages": [],
                "input_tokens": 0,
                "output_tokens": 0,
                "error": null
            }
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, run).with_delay(Duration::from_millis(150)),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_request_timeout(Duration::from_millis(40))
        .expect("request timeout")
        .with_turn_timeout(Duration::from_millis(500))
        .expect("turn timeout");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let result = client
        .run_agent("agent_1", "hello")
        .await
        .expect("agent run timeout must outlive the finite request timeout");
    assert_eq!(result.session_id, "sess_agent");
    assert_eq!(result.turn.turn_id, "turn_agent");
    assert_eq!(result.turn.status, "completed");
    assert_eq!(server.request_count(), 2);
}
