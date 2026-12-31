#![cfg(not(target_arch = "wasm32"))]

mod support;

use chiron_client::{
    ATTACHMENT_MAX_BYTES, ATTACHMENTS_MAX_PER_MESSAGE, ChironClient, ClientConfig, ClientError,
    HttpChironClient, UploadAttachmentRequest,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_attachment_token_one_0123456789abcdef";
const SESSION_ID: &str = "sess/one?x y";
const ENCODED_SESSION: &str = "sess%2Fone%3Fx%20y";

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

fn attachment_json(id: &str, message_id: Option<&str>) -> Value {
    json!({
        "id": id,
        "sessionId": SESSION_ID,
        "messageId": message_id,
        "filename": "notes.md",
        "mediaType": "text/markdown",
        "size": 5,
        "sha256": "a".repeat(64),
        "createdAt": 1_700_000_000_000i64,
        "state": if message_id.is_some() { "bound" } else { "pending" }
    })
}

fn message_attachment_json(id: &str) -> Value {
    json!({
        "id": id,
        "filename": "notes.md",
        "mediaType": "text/markdown",
        "size": 5,
        "sha256": "a".repeat(64)
    })
}

fn upload_request() -> UploadAttachmentRequest {
    UploadAttachmentRequest::from_bytes("../notes.md", " text/markdown ", b"hello")
}

#[tokio::test]
async fn upload_list_get_download_and_delete_round_trip() {
    let attachment_id = "att/1?x";
    let upload = json!({"success": true, "data": attachment_json(attachment_id, None)}).to_string();
    let list = json!({
        "success": true,
        "data": {"items": [attachment_json(attachment_id, None)], "total": 1}
    })
    .to_string();
    let raw_content = vec![0u8, 1, 2, 0xff, b'{'];
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(201, upload),
        StubResponse::json(200, list),
        StubResponse::json(
            200,
            attachment_json(attachment_id, Some("msg_9")).to_string(),
        ),
        StubResponse::bytes(200, "application/octet-stream", raw_content.clone()),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let request = upload_request();
    let uploaded = client
        .upload_attachment(SESSION_ID, &request)
        .await
        .expect("upload attachment");
    assert_eq!(uploaded.id, attachment_id);
    assert_eq!(uploaded.session_id, SESSION_ID);
    assert_eq!(uploaded.filename, "notes.md");
    assert_eq!(uploaded.media_type, "text/markdown");
    assert_eq!(uploaded.size, 5);
    assert_eq!(uploaded.message_id, None);
    assert!(uploaded.is_pending());
    assert!(!uploaded.is_bound());
    assert!(uploaded.is_text());

    let listed = client
        .list_session_attachments(SESSION_ID)
        .await
        .expect("list attachments");
    assert_eq!(listed.total, 1);
    assert_eq!(listed.items, vec![uploaded.clone()]);
    assert!(listed.has_pending());

    let fetched = client
        .get_attachment(SESSION_ID, attachment_id)
        .await
        .expect("get attachment metadata");
    assert_eq!(fetched.id, attachment_id);
    assert_eq!(fetched.message_id.as_deref(), Some("msg_9"));
    assert!(fetched.is_bound());

    let content = client
        .get_attachment_content(SESSION_ID, attachment_id)
        .await
        .expect("download attachment content");
    assert_eq!(content, raw_content, "content endpoint returns raw bytes");

    client
        .delete_attachment(SESSION_ID, attachment_id)
        .await
        .expect("delete pending attachment");

    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    let bearer = format!("Bearer {TOKEN_ONE}");
    let collection = format!("/v1/sessions/{ENCODED_SESSION}/attachments");
    let item = format!("/v1/sessions/{ENCODED_SESSION}/attachments/att%2F1%3Fx");

    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].target, collection);
    assert_eq!(requests[1].header("authorization"), Some(bearer.as_str()));
    assert_eq!(requests[1].header("content-type"), Some("application/json"));
    assert_eq!(
        requests[1].body_json(),
        json!({
            "filename": "notes.md",
            "mediaType": "text/markdown",
            "dataBase64": "aGVsbG8="
        })
    );

    assert_eq!(requests[2].method, "GET");
    assert_eq!(requests[2].target, collection);
    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].target, item);
    assert_eq!(requests[4].method, "GET");
    assert_eq!(requests[4].target, format!("{item}/content"));
    assert_eq!(requests[5].method, "DELETE");
    assert_eq!(requests[5].target, item);
}

#[tokio::test]
async fn message_history_and_send_round_trip_carry_attachment_metadata() {
    let page = json!({
        "success": true,
        "data": {
            "items": [
                {
                    "id": "msg_1",
                    "session_id": SESSION_ID,
                    "seq": 1,
                    "role": "user",
                    "content": "see attached",
                    "created_at": "2024-02-29T00:00:00Z",
                    "attachments": [message_attachment_json("att_1")]
                },
                {
                    "id": "msg_2",
                    "session_id": SESSION_ID,
                    "seq": 2,
                    "role": "assistant",
                    "content": "got it",
                    "created_at": "2024-02-29T00:00:01Z"
                }
            ],
            "total": 2
        }
    })
    .to_string();
    let sent = json!({
        "success": true,
        "data": {
            "id": "msg_3",
            "session_id": SESSION_ID,
            "seq": 3,
            "role": "user",
            "content": "",
            "created_at": "2024-03-01T12:34:56Z",
            "attachments": [message_attachment_json("att_1")]
        }
    })
    .to_string();
    let turn = json!({
        "success": true,
        "data": {
            "turn_id": "turn_1",
            "status": "completed",
            "messages": [],
            "input_tokens": 1,
            "output_tokens": 2,
            "error": null
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, page),
        StubResponse::json(201, sent.clone()),
        StubResponse::json(201, sent),
        StubResponse::json(200, turn.clone()),
        StubResponse::json(200, turn),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let history = client.list_messages(SESSION_ID).await.expect("history");
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[0].attachments.len(), 1);
    assert_eq!(history.messages[0].attachments[0].id, "att_1");
    assert_eq!(history.messages[0].attachments[0].filename, "notes.md");
    assert_eq!(
        history.messages[0].attachments[0].media_type,
        "text/markdown"
    );
    assert_eq!(history.messages[0].attachments[0].size, 5);
    assert_eq!(history.messages[0].attachments[0].sha256, "a".repeat(64));
    assert!(history.messages[0].attachments[0].is_text());
    assert!(history.messages[1].attachments.is_empty());

    let ids = vec!["att_1".to_owned()];
    let message = client
        .send_message_with_attachments(SESSION_ID, "", &ids)
        .await
        .expect("send attachment-only message");
    assert_eq!(message.id, "msg_3");
    assert_eq!(message.content, "");
    assert_eq!(message.attachments.len(), 1);

    let legacy_message = client
        .send_message(SESSION_ID, "plain")
        .await
        .expect("legacy send");
    assert_eq!(legacy_message.id, "msg_3");

    let result = client
        .run_turn_with_attachments(SESSION_ID, &ids)
        .await
        .expect("turn with attachments");
    assert_eq!(result.turn_id, "turn_1");
    client.run_turn(SESSION_ID).await.expect("legacy turn");

    let requests = server.requests();
    let messages_path = format!("/v1/sessions/{ENCODED_SESSION}/messages");
    let turns_path = format!("/v1/sessions/{ENCODED_SESSION}/turns");
    assert_eq!(requests[2].target, messages_path);
    assert_eq!(
        requests[2].body_json(),
        json!({"content": "", "attachmentIds": ["att_1"]})
    );
    assert_eq!(requests[3].target, messages_path);
    assert_eq!(requests[3].body_json(), json!({"content": "plain"}));
    assert!(requests[3].body_json().get("attachmentIds").is_none());
    assert_eq!(requests[4].target, turns_path);
    assert_eq!(requests[4].body_json(), json!({"attachmentIds": ["att_1"]}));
    assert_eq!(requests[5].target, turns_path);
    assert_eq!(requests[5].body_json(), json!({}));
}

#[tokio::test]
async fn local_validation_rejects_bad_input_without_contacting_the_gateway() {
    let server = StubServer::start(vec![StubResponse::json(200, auth_envelope(TOKEN_ONE))]).await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");
    let requests_after_login = server.request_count();

    let bad_requests = [
        UploadAttachmentRequest::from_bytes("", "text/plain", b"hello"),
        UploadAttachmentRequest::from_bytes("notes.txt", "text/html", b"hello"),
        UploadAttachmentRequest::new("notes.txt", "text/plain", "not base64!"),
        UploadAttachmentRequest::new("notes.txt", "text/plain", "aGVsbG8"),
        UploadAttachmentRequest::new("notes.txt", "text/plain", ""),
        UploadAttachmentRequest::new("notes.txt", "text/plain", "//8="),
        UploadAttachmentRequest::from_bytes("notes.txt", "application/json", b"{oops"),
        UploadAttachmentRequest::from_bytes("notes.txt", "image/png", b"not a png"),
        UploadAttachmentRequest::from_bytes("notes.txt", "text/plain", b""),
        UploadAttachmentRequest::from_bytes(
            "notes.txt",
            "text/plain",
            &vec![b'a'; ATTACHMENT_MAX_BYTES + 1],
        ),
        UploadAttachmentRequest::from_bytes("../   ", "text/plain", b"hello"),
    ];
    for request in &bad_requests {
        let error = client
            .upload_attachment(SESSION_ID, request)
            .await
            .expect_err("bad upload must be rejected locally");
        assert!(
            matches!(error, ClientError::Config(_)),
            "expected local Config error, got {error}"
        );
    }
    assert_eq!(server.request_count(), requests_after_login);
    assert!(client.is_authenticated());

    let too_many: Vec<String> = (0..=ATTACHMENTS_MAX_PER_MESSAGE)
        .map(|index| format!("att_{index}"))
        .collect();
    let error = client
        .send_message_with_attachments(SESSION_ID, "hello", &too_many)
        .await
        .expect_err("too many ids must be rejected locally");
    assert!(matches!(error, ClientError::Config(_)));
    let error = client
        .run_turn_with_attachments(SESSION_ID, &too_many)
        .await
        .expect_err("too many ids must be rejected locally");
    assert!(matches!(error, ClientError::Config(_)));
    let duplicate = vec!["att_1".to_owned(), "att_1".to_owned()];
    let error = client
        .send_message_with_attachments(SESSION_ID, "hello", &duplicate)
        .await
        .expect_err("duplicate ids must be rejected locally");
    assert!(matches!(error, ClientError::Config(_)));
    assert_eq!(server.request_count(), requests_after_login);
}

#[tokio::test]
async fn malformed_and_mismatched_metadata_are_invalid_responses() {
    let bad_state = json!({
        "success": true,
        "data": {
            "id": "att_1",
            "sessionId": SESSION_ID,
            "messageId": null,
            "filename": "notes.md",
            "mediaType": "text/markdown",
            "size": 5,
            "sha256": "a".repeat(64),
            "createdAt": 1,
            "state": "bound"
        }
    })
    .to_string();
    let foreign_session = json!({
        "success": true,
        "data": {
            "items": [{
                "id": "att_1",
                "sessionId": "sess_other",
                "messageId": null,
                "filename": "notes.md",
                "mediaType": "text/markdown",
                "size": 5,
                "sha256": "a".repeat(64),
                "createdAt": 1,
                "state": "pending"
            }],
            "total": 1
        }
    })
    .to_string();
    let bad_total = json!({
        "success": true,
        "data": {"items": [], "total": 3}
    })
    .to_string();
    let bad_message = json!({
        "success": true,
        "data": {
            "items": [{
                "id": "msg_1",
                "session_id": SESSION_ID,
                "seq": 1,
                "role": "user",
                "content": "hi",
                "created_at": "2024-02-29T00:00:00Z",
                "attachments": [{
                    "id": "att_1",
                    "filename": "notes.md",
                    "mediaType": "text/markdown",
                    "size": 5,
                    "sha256": "not-a-digest"
                }]
            }],
            "total": 1
        }
    })
    .to_string();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(200, bad_state),
        StubResponse::json(200, foreign_session),
        StubResponse::json(200, bad_total),
        StubResponse::json(200, bad_message),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    for error in [
        client
            .get_attachment(SESSION_ID, "att_1")
            .await
            .expect_err("state/message mismatch"),
        client
            .list_session_attachments(SESSION_ID)
            .await
            .expect_err("foreign session"),
        client
            .list_session_attachments(SESSION_ID)
            .await
            .expect_err("bad total"),
        client
            .list_messages(SESSION_ID)
            .await
            .expect_err("bad message attachment metadata"),
    ] {
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "expected InvalidResponse, got {error}"
        );
    }
    assert!(client.is_authenticated(), "invalid payloads keep the token");
}

#[tokio::test]
async fn http_errors_are_redacted_and_401_clears_the_token() {
    let conflict = json!({
        "success": false,
        "code": "attachment_conflict",
        "error": "conflict",
        "message": format!("already bound; token {TOKEN_ONE} leaked")
    })
    .to_string();
    let unauthorized =
        r#"{"success":false,"code":"unauthorized","message":"token expired"}"#.to_owned();
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE)),
        StubResponse::json(409, conflict),
        StubResponse::json(401, unauthorized),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = client
        .delete_attachment(SESSION_ID, "att_1")
        .await
        .expect_err("bound attachment conflict");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &error
    else {
        panic!("expected HttpStatus, got {error}");
    };
    assert_eq!(*status, 409);
    assert_eq!(code.as_deref(), Some("attachment_conflict"));
    let message = message.as_deref().expect("redacted server message");
    assert!(!message.contains(TOKEN_ONE), "token must be redacted");
    assert!(message.contains("already bound"));
    assert!(client.is_authenticated(), "409 keeps the token");

    let error = client
        .get_attachment_content(SESSION_ID, "att_1")
        .await
        .expect_err("401 must clear the session");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert!(!client.is_authenticated());
    let requests_after_401 = server.request_count();

    let error = client
        .list_session_attachments(SESSION_ID)
        .await
        .expect_err("no token means a local failure");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        requests_after_401,
        "a cleared token must not send another request"
    );
}
