#![cfg(not(target_arch = "wasm32"))]

mod support;

use chiron_client::{
    AGENT_RUN_MESSAGE_MAX_BYTES, ChironClient, ClientConfig, ClientError, HttpChironClient,
    MessageListResponse,
};
use serde_json::json;
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_message_token_one_0123456789abcdef";
const TOKEN_TWO: &str = "chiron_message_token_two_fedcba9876543210";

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
async fn list_and_send_messages_round_trip_with_auth_and_encoded_paths() {
    let session_id = "sess/one?x#y z";
    let first_content = "  Hello <script>alert('x')</script> & {\"json\":true}\nline two  ";
    let list = json!({
        "success": true,
        "data": {
            "items": [
                {
                    "id": "msg_1",
                    "session_id": session_id,
                    "seq": 1,
                    "role": "user",
                    "content": first_content,
                    "created_at": "2024-02-29T00:00:00Z"
                },
                {
                    "id": "msg_2",
                    "session_id": session_id,
                    "seq": 2,
                    "role": "assistant",
                    "content": "第二条消息 🙂",
                    "created_at": "2024-02-29T00:00:01.250Z"
                }
            ],
            "total": 2,
            "limit": 50,
            "offset": 0
        }
    })
    .to_string();
    let sent_content = "  new message <b>bold</b> & \"quoted\"\n末尾  ";
    let sent = json!({
        "success": true,
        "data": {
            "id": "msg_3",
            "session_id": session_id,
            "seq": 3,
            "role": "user",
            "content": sent_content,
            "created_at": "2024-03-01T12:34:56Z"
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, list),
        StubResponse::json(201, sent),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let page = client
        .list_messages(session_id)
        .await
        .expect("list messages");
    assert_eq!(page.total, 2);
    assert_eq!(page.messages.len(), 2);
    assert_eq!(page.messages[0].id, "msg_1");
    assert_eq!(page.messages[0].session_id, session_id);
    assert_eq!(page.messages[0].seq, 1);
    assert_eq!(page.messages[0].role, "user");
    assert_eq!(page.messages[0].content, first_content);
    assert_eq!(page.messages[0].created_at, 1_709_164_800_000);
    assert_eq!(page.messages[1].seq, 2);
    assert_eq!(page.messages[1].content, "第二条消息 🙂");
    assert_eq!(page.messages[1].created_at, 1_709_164_801_250);

    let message = client
        .send_message(session_id, sent_content)
        .await
        .expect("send message");
    assert_eq!(message.id, "msg_3");
    assert_eq!(message.session_id, session_id);
    assert_eq!(message.seq, 3);
    assert_eq!(message.role, "user");
    assert_eq!(message.content, sent_content);
    assert_eq!(message.created_at, 1_709_296_496_000);
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let bearer = format!("Bearer {TOKEN_ONE}");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/sessions/sess%2Fone%3Fx%23y%20z/messages"
    );
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[1].header("accept"), Some("application/json"));
    assert_eq!(requests[1].header("content-type"), None);
    assert!(requests[1].body.is_empty());

    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, requests[1].target);
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[2].header("accept"), Some("application/json"));
    assert_eq!(requests[2].header("content-type"), Some("application/json"));
    let expected_body = json!({ "content": sent_content });
    assert_eq!(requests[2].body_json(), expected_body);
    assert_eq!(
        requests[2].body,
        serde_json::to_vec(&expected_body).expect("serialize expected body")
    );
}

#[tokio::test]
async fn messages_accept_contract_numeric_timestamps_and_camel_case() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(
            200,
            json!({
                "messages": [
                    {
                        "id": "msg_c1",
                        "sessionId": "sess_c",
                        "seq": 1,
                        "role": "user",
                        "content": "contract",
                        "createdAt": 11
                    },
                    {
                        "id": "msg_c2",
                        "sessionId": "sess_c",
                        "seq": 2,
                        "role": "assistant",
                        "content": "",
                        "createdAt": 12,
                        "toolCalls": [{
                            "id": "call_c",
                            "name": "echo",
                            "arguments": "{\"value\":\"camel\"}"
                        }]
                    },
                    {
                        "id": "msg_c3",
                        "sessionId": "sess_c",
                        "seq": 3,
                        "role": "tool",
                        "content": "tool result",
                        "createdAt": 13,
                        "toolCallId": "call_c",
                        "isError": true
                    }
                ],
                "total": 3
            })
            .to_string(),
        ),
        StubResponse::json(
            201,
            json!({
                "id": "msg_c4",
                "sessionId": "sess_c",
                "seq": 4,
                "role": "user",
                "content": "sent",
                "createdAt": 22
            })
            .to_string(),
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let page = client
        .list_messages("sess_c")
        .await
        .expect("camelCase list");
    assert_eq!(page.total, 3);
    assert_eq!(page.messages.len(), 3);
    assert_eq!(page.messages[0].session_id, "sess_c");
    assert_eq!(page.messages[0].created_at, 11);
    assert_eq!(page.messages[0].seq, 1);
    assert!(page.messages[0].tool_calls.is_empty());
    assert_eq!(page.messages[0].tool_call_id, None);
    assert_eq!(page.messages[0].is_error, None);
    assert_eq!(
        page.messages[1].tool_calls,
        vec![chiron_client::MessageToolCall {
            id: "call_c".to_owned(),
            name: "echo".to_owned(),
            arguments: "{\"value\":\"camel\"}".to_owned(),
        }]
    );
    assert_eq!(page.messages[1].created_at, 12);
    assert_eq!(page.messages[2].tool_call_id.as_deref(), Some("call_c"));
    assert_eq!(page.messages[2].is_error, Some(true));
    assert_eq!(page.messages[2].created_at, 13);

    let sent = client
        .send_message("sess_c", "sent")
        .await
        .expect("camelCase send");
    assert_eq!(sent.id, "msg_c4");
    assert_eq!(sent.session_id, "sess_c");
    assert_eq!(sent.created_at, 22);
    assert!(sent.tool_calls.is_empty());
    assert_eq!(sent.tool_call_id, None);
    assert_eq!(sent.is_error, None);
}

#[tokio::test]
async fn message_requests_report_not_found_and_keep_the_token() {
    let not_found = json!({
        "success": false,
        "code": "not_found",
        "message": "session not found"
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(404, not_found.clone()),
        StubResponse::json(404, not_found),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    for error in [
        client.list_messages("missing").await.expect_err("list 404"),
        client
            .send_message("missing", "hi")
            .await
            .expect_err("send 404"),
    ] {
        assert_eq!(
            error,
            ClientError::HttpStatus {
                status: 404,
                code: Some("not_found".to_owned()),
                message: Some("session not found".to_owned()),
            }
        );
    }
    assert!(client.is_authenticated(), "a 404 must not clear the token");
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn unauthorized_message_requests_clear_the_token_and_fail_fast() {
    let unauthorized = r#"{"success":false,"code":"unauthorized","message":"session expired"}"#;
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(401, unauthorized),
        StubResponse::json(200, auth_envelope(TOKEN_TWO)),
        StubResponse::json(401, unauthorized),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.list_messages("sess_1").await.expect_err("list 401");
    assert_eq!(
        error,
        ClientError::Unauthenticated("session expired".to_owned())
    );
    assert!(!client.is_authenticated());
    let error = client
        .list_messages("sess_1")
        .await
        .expect_err("signed-out list");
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
    let error = client
        .send_message("sess_1", "hello")
        .await
        .expect_err("send 401");
    assert_eq!(
        error,
        ClientError::Unauthenticated("session expired".to_owned())
    );
    assert!(!client.is_authenticated());
    let error = client
        .send_message("sess_1", "hello")
        .await
        .expect_err("signed-out send");
    assert_eq!(
        error,
        ClientError::Unauthenticated("no session token is held".to_owned())
    );
    assert_eq!(
        server.request_count(),
        4,
        "a signed-out client must not call the gateway"
    );
    assert_eq!(
        server.requests()[3].header("authorization"),
        Some(format!("Bearer {TOKEN_TWO}").as_str())
    );
}

#[tokio::test]
async fn invalid_message_payloads_are_classified_and_do_not_echo_bodies() {
    let secret = "chiron_message_body_secret_0123456789";
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, format!("not json {secret}")),
        StubResponse::json(
            200,
            format!(
                r#"{{"success":true,"data":{{"items":[{{"id":"m","session_id":"s","seq":1,"role":"user","content":"x","created_at":{{"secret":"{secret}"}}}}]}}}}"#
            ),
        ),
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"items":[{"id":"m","session_id":"s","seq":1,"role":"user","content":"x","created_at":"yesterday"}]}}"#,
        ),
        StubResponse::json(
            200,
            r#"{"success":true,"data":{"items":"not-a-list","total":0}}"#,
        ),
        StubResponse::json(
            200,
            format!(r#"{{"success":false,"code":"nope","message":"hidden {secret}"}}"#),
        ),
        StubResponse::json(201, format!("not json {secret}")),
        StubResponse::json(
            201,
            format!(
                r#"{{"success":true,"data":{{"id":"m","session_id":"s","seq":1,"role":"user","content":"x","created_at":{{"secret":"{secret}"}}}}}}"#
            ),
        ),
        StubResponse::json(
            201,
            r#"{"success":true,"data":{"id":"m","session_id":"s","seq":1,"role":"user","content":"x","created_at":"yesterday"}}"#,
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client.list_messages("s").await.expect_err("non-JSON list");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .list_messages("s")
        .await
        .expect_err("wrong field type");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "message list response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .list_messages("s")
        .await
        .expect_err("bad list timestamp");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "message timestamp is not a valid RFC 3339 instant"),
        "{error}"
    );

    let error = client
        .list_messages("s")
        .await
        .expect_err("items is not a list");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "message list response does not match the contract"),
        "{error}"
    );

    let error = client.list_messages("s").await.expect_err("success false");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "gateway reported `success: false` with a success HTTP status"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .send_message("s", "hi")
        .await
        .expect_err("non-JSON send");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .send_message("s", "hi")
        .await
        .expect_err("wrong send shape");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "message response does not match the contract"),
        "{error}"
    );
    assert!(!error.to_string().contains(secret));

    let error = client
        .send_message("s", "hi")
        .await
        .expect_err("bad send timestamp");
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "message timestamp is not a valid RFC 3339 instant"),
        "{error}"
    );

    assert!(
        client.is_authenticated(),
        "invalid responses must not clear the token"
    );
}

#[tokio::test]
async fn oversized_message_responses_are_rejected() {
    let limit = 1024;
    let big_secret = "chiron_message_oversized_secret_0123456789";
    let big_list = json!({
        "success": true,
        "data": {
            "items": [{
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "user",
                "content": big_secret.repeat(100),
                "created_at": "2024-02-29T00:00:00Z"
            }],
            "total": 1
        }
    })
    .to_string();
    let big_message = json!({
        "success": true,
        "data": {
            "id": "m",
            "session_id": "s",
            "seq": 1,
            "role": "user",
            "content": big_secret.repeat(100),
            "created_at": "2024-02-29T00:00:00Z"
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, big_list),
        StubResponse::json(201, big_message),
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

    assert_eq!(
        client.list_messages("s").await.expect_err("oversized list"),
        ClientError::ResponseTooLarge { limit }
    );
    assert_eq!(
        client
            .send_message("s", "hi")
            .await
            .expect_err("oversized send"),
        ClientError::ResponseTooLarge { limit }
    );
    assert!(
        client.is_authenticated(),
        "an oversized response must not clear the token"
    );
    assert_eq!(server.request_count(), 3);
}

#[tokio::test]
async fn message_endpoints_preserve_a_base_path_prefix() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, r#"{"success":true,"data":{"items":[],"total":0}}"#),
        StubResponse::json(
            201,
            r#"{"success":true,"data":{"id":"m","session_id":"s","seq":1,"role":"user","content":"hi","created_at":"1970-01-01T00:00:00Z"}}"#,
        ),
    ])
    .await;
    let base = format!("{}/api/", server.base_url());
    let config = ClientConfig::new(&base).expect("base URL with prefix");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let page = client.list_messages("sess_1").await.expect("list");
    assert_eq!(page, MessageListResponse::new(Vec::new()));
    let sent = client.send_message("sess_1", "hi").await.expect("send");
    assert_eq!(sent.created_at, 0);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].target, "/api/v1/sessions/sess_1/messages");
    assert_eq!(requests[2].target, "/api/v1/sessions/sess_1/messages");
}

#[tokio::test]
async fn oversized_messages_are_rejected_locally_before_a_request() {
    let client =
        HttpChironClient::new(ClientConfig::new("https://gateway.example.test").expect("url"))
            .expect("client");
    let content = "x".repeat(AGENT_RUN_MESSAGE_MAX_BYTES + 1);
    let error = client
        .send_message("sess_1", &content)
        .await
        .expect_err("an oversized message must fail locally");
    assert!(matches!(error, ClientError::Config(_)), "{error:?}");
}
