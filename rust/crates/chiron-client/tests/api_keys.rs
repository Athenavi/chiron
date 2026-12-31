#![cfg(not(target_arch = "wasm32"))]

//! API key client coverage against the scripted HTTP stub.
//!
//! The contract exercised here is the gateway's real `/v1/api-keys` surface: an envelope
//! carrying a bare array for list, one masked object for get/delete, and one masked object
//! plus the single plaintext `key` for create. Tests cover request shapes and path encoding,
//! strict metadata and create parsing, one-time key redaction, preserved HTTP statuses,
//! redacted errors, token clearing on 401, and local validation. The wasm transport shares
//! the DTOs, parsers, request bodies, and error mapper through `chiron-client`.

mod support;

use chiron_client::{
    ApiKey, ChironClient, ClientConfig, ClientError, CreatedApiKey, HttpChironClient,
};
use serde_json::{Value, json};
use support::{RecordedRequest, StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_api_keys_session_0123456789";
const PASSWORD: &str = "api-keys-client-password";
const FULL_KEY: &str = "chiron_ak_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const KEY_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CREATED_AT: i64 = 1_700_000_000_000;
const REVOKED_AT: i64 = 1_700_000_000_500;

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid server URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "message": message, "error": message }).to_string()
}

fn login_response() -> StubResponse {
    StubResponse::json(
        200,
        envelope(json!({
            "token": TOKEN_ONE,
            "user": {
                "id": "usr_owner",
                "email": "owner@example.com",
                "name": "Owner",
                "role": "owner",
                "tenant_id": 1,
                "password_set": true,
                "must_change_password": false
            }
        })),
    )
}

fn key_prefix() -> &'static str {
    &FULL_KEY[..16]
}

fn key_suffix() -> &'static str {
    &FULL_KEY[FULL_KEY.len() - 4..]
}

fn key_json(id: &str, name: &str, last_used_at: Option<i64>, revoked_at: Option<i64>) -> Value {
    json!({
        "id": id,
        "name": name,
        "keyPrefix": key_prefix(),
        "keySuffix": key_suffix(),
        "maskedKey": format!("{}...{}", key_prefix(), key_suffix()),
        "scopes": ["chat:read", "chat:write"],
        "createdAt": CREATED_AT,
        "lastUsedAt": last_used_at,
        "revokedAt": revoked_at,
        "revoked": revoked_at.is_some(),
        "keyHash": KEY_HASH,
    })
}

fn created_json(id: &str, name: &str) -> Value {
    let mut key = key_json(id, name, None, None);
    key["key"] = json!(FULL_KEY);
    key
}

fn assert_http_status(error: &ClientError, expected_status: u16, expected_code: Option<&str>) {
    match error {
        ClientError::HttpStatus {
            status,
            code,
            message,
        } => {
            assert_eq!(*status, expected_status, "unexpected status: {error:?}");
            assert_eq!(code.as_deref(), expected_code, "unexpected code: {error:?}");
            if let Some(message) = message {
                assert!(!message.contains(TOKEN_ONE), "token leaked: {message}");
                assert!(
                    !message.contains(FULL_KEY),
                    "plaintext key leaked: {message}"
                );
                assert!(!message.contains(KEY_HASH), "key hash leaked: {message}");
            }
        }
        other => panic!("expected HTTP {expected_status}, got {other:?}"),
    }
}

fn assert_request(request: &RecordedRequest, method: &str, target: &str) {
    assert_eq!(request.method, method);
    assert_eq!(request.target, target);
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {TOKEN_ONE}").as_str())
    );
}

#[tokio::test]
async fn api_key_round_trip_uses_documented_shapes_and_reveals_one_redacted_plaintext() {
    let encoded_target = "/v1/api-keys/ak_live%2F1%20%3F";
    let server = StubServer::start(vec![
        login_response(),
        StubResponse::json(200, envelope(json!([]))),
        StubResponse::json(
            200,
            envelope(json!([
                key_json("ak_used", "notebook", Some(CREATED_AT + 100), None),
                key_json("ak_revoked", "old laptop", None, Some(REVOKED_AT)),
            ])),
        ),
        StubResponse::json(201, envelope(created_json("ak_new", "laptop"))),
        StubResponse::json(
            200,
            envelope(key_json(
                "ak_live/1 ?",
                "laptop",
                Some(CREATED_AT + 200),
                None,
            )),
        ),
        StubResponse::json(
            200,
            envelope(key_json(
                "ak_live/1 ?",
                "laptop",
                Some(CREATED_AT + 200),
                Some(REVOKED_AT),
            )),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    assert!(
        client.list_api_keys().await.expect("empty list").is_empty(),
        "an explicit empty array is an empty list, not an error"
    );

    let listed = client.list_api_keys().await.expect("list api keys");
    assert_eq!(
        listed,
        vec![
            ApiKey {
                id: "ak_used".to_owned(),
                name: "notebook".to_owned(),
                key_prefix: key_prefix().to_owned(),
                key_suffix: key_suffix().to_owned(),
                masked_key: format!("{}...{}", key_prefix(), key_suffix()),
                scopes: vec!["chat:read".to_owned(), "chat:write".to_owned()],
                created_at: CREATED_AT,
                last_used_at: Some(CREATED_AT + 100),
                revoked_at: None,
                revoked: false,
            },
            ApiKey {
                id: "ak_revoked".to_owned(),
                name: "old laptop".to_owned(),
                key_prefix: key_prefix().to_owned(),
                key_suffix: key_suffix().to_owned(),
                masked_key: format!("{}...{}", key_prefix(), key_suffix()),
                scopes: vec!["chat:read".to_owned(), "chat:write".to_owned()],
                created_at: CREATED_AT,
                last_used_at: None,
                revoked_at: Some(REVOKED_AT),
                revoked: true,
            },
        ]
    );
    assert!(!listed[0].is_revoked());
    assert!(listed[1].is_revoked());
    let listed_debug = format!("{listed:?}");
    assert!(!listed_debug.contains(FULL_KEY));
    assert!(!listed_debug.contains(KEY_HASH));
    assert!(!listed_debug.to_ascii_lowercase().contains("keyhash"));
    assert!(!listed_debug.to_ascii_lowercase().contains("key_hash"));

    let created = client
        .create_api_key(
            "  laptop  ",
            &[
                "chat:write".to_owned(),
                "chat:read".to_owned(),
                "chat:read".to_owned(),
            ],
        )
        .await
        .expect("create api key");
    assert_eq!(
        created,
        CreatedApiKey {
            api_key: ApiKey {
                id: "ak_new".to_owned(),
                name: "laptop".to_owned(),
                key_prefix: key_prefix().to_owned(),
                key_suffix: key_suffix().to_owned(),
                masked_key: format!("{}...{}", key_prefix(), key_suffix()),
                scopes: vec!["chat:read".to_owned(), "chat:write".to_owned()],
                created_at: CREATED_AT,
                last_used_at: None,
                revoked_at: None,
                revoked: false,
            },
            key: FULL_KEY.to_owned(),
        }
    );
    let created_debug = format!("{created:?}");
    assert!(
        !created_debug.contains(FULL_KEY),
        "the one-time key leaked through Debug: {created_debug}"
    );
    assert!(created_debug.contains("<redacted>"));
    assert!(!format!("{client:?}").contains(TOKEN_ONE));

    let detail = client
        .get_api_key("ak_live/1 ?")
        .await
        .expect("get api key");
    assert_eq!(detail.id, "ak_live/1 ?");
    assert_eq!(detail.last_used_at, Some(CREATED_AT + 200));
    assert!(!detail.revoked);
    assert!(!format!("{detail:?}").contains(FULL_KEY));

    let revoked = client
        .revoke_api_key("ak_live/1 ?")
        .await
        .expect("revoke api key");
    assert_eq!(revoked.id, "ak_live/1 ?");
    assert!(revoked.is_revoked());
    assert_eq!(revoked.revoked_at, Some(REVOKED_AT));

    let requests = server.requests();
    assert_eq!(requests.len(), 6, "unexpected requests: {requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    let expected = [
        ("GET", "/v1/api-keys"),
        ("GET", "/v1/api-keys"),
        ("POST", "/v1/api-keys"),
        ("GET", encoded_target),
        ("DELETE", encoded_target),
    ];
    for (request, (method, target)) in requests[1..].iter().zip(expected) {
        assert_request(request, method, target);
    }
    assert_eq!(
        requests[3].body_json(),
        json!({
            "name": "laptop",
            "scopes": ["chat:read", "chat:write"]
        }),
        "create trims the name and canonicalizes scopes"
    );
    assert!(requests[4].body.is_empty(), "get sends no body");
    assert!(requests[5].body.is_empty(), "revoke sends no body");
    assert_eq!(
        requests[5].header("accept"),
        Some("application/json"),
        "revoke accepts the JSON receipt parsed by the client"
    );
}

#[tokio::test]
async fn malformed_or_non_revoking_responses_are_rejected_without_inventing_state() {
    let missing_nullable = {
        let mut key = key_json("ak_1", "laptop", None, None);
        key.as_object_mut().expect("object").remove("lastUsedAt");
        key
    };
    let wrong_type = {
        let mut key = key_json("ak_1", "laptop", None, None);
        key["scopes"] = json!("chat:read");
        key
    };
    let missing_key = {
        let mut created = key_json("ak_new", "laptop", None, None);
        created.as_object_mut().expect("object").remove("key");
        created
    };
    let missing_revoked_at = {
        let mut key = key_json("ak_1", "laptop", None, None);
        key.as_object_mut().expect("object").remove("revokedAt");
        key
    };
    let not_revoked_receipt = key_json("ak_1", "laptop", None, None);
    let server = StubServer::start(vec![
        login_response(),
        StubResponse::json(200, envelope(json!([missing_nullable]))),
        StubResponse::json(200, envelope(json!([wrong_type]))),
        StubResponse::json(201, envelope(missing_key)),
        StubResponse::json(200, envelope(missing_revoked_at)),
        StubResponse::json(200, envelope(not_revoked_receipt)),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    let list_error = client.list_api_keys().await.expect_err("missing nullable");
    assert!(
        matches!(list_error, ClientError::InvalidResponse(_)),
        "{list_error:?}"
    );
    assert!(!list_error.to_string().contains("lastUsedAt"));

    let list_error = client.list_api_keys().await.expect_err("ill-typed scopes");
    assert!(
        matches!(list_error, ClientError::InvalidResponse(_)),
        "{list_error:?}"
    );

    let create_error = client
        .create_api_key("laptop", &["chat:read".to_owned()])
        .await
        .expect_err("create without key");
    assert!(
        matches!(create_error, ClientError::InvalidResponse(_)),
        "{create_error:?}"
    );
    assert!(!format!("{create_error:?}").contains(FULL_KEY));

    let get_error = client
        .get_api_key("ak_1")
        .await
        .expect_err("missing nullable");
    assert!(
        matches!(get_error, ClientError::InvalidResponse(_)),
        "{get_error:?}"
    );

    let revoke_error = client.revoke_api_key("ak_1").await.expect_err("no receipt");
    assert!(
        matches!(revoke_error, ClientError::InvalidResponse(_)),
        "{revoke_error:?}"
    );
    assert!(
        client.is_authenticated(),
        "invalid success payloads are not authentication failures"
    );
    assert_eq!(server.request_count(), 6);
}

#[tokio::test]
async fn http_errors_keep_their_status_redact_secrets_and_only_401_clears_the_token() {
    let echoed = format!(
        "failed for {TOKEN_ONE}, key {FULL_KEY}, hash {KEY_HASH}, using sk-live-LEAK0123456789"
    );
    let server = StubServer::start(vec![
        login_response(),
        StubResponse::json(400, error_body("bad_request", &echoed)),
        StubResponse::json(403, error_body("forbidden", &echoed)),
        StubResponse::json(404, error_body("not_found", &echoed)),
        StubResponse::json(409, error_body("conflict", &echoed)),
        StubResponse::json(429, error_body("too_many_requests", &echoed)),
        StubResponse::json(503, error_body("service_unavailable", &echoed)),
        StubResponse::json(401, error_body("unauthorized", &echoed)),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    let error = client
        .create_api_key("laptop", &["chat:read".to_owned()])
        .await
        .expect_err("400");
    assert_http_status(&error, 400, Some("bad_request"));
    assert!(
        !format!("{error:?}").contains(FULL_KEY),
        "plaintext key leaked through Debug"
    );
    assert!(client.is_authenticated(), "400 keeps the token");

    let error = client.list_api_keys().await.expect_err("403");
    assert_http_status(&error, 403, Some("forbidden"));
    assert!(client.is_authenticated(), "403 keeps the token");

    let error = client.get_api_key("ak_missing").await.expect_err("404");
    assert_http_status(&error, 404, Some("not_found"));
    assert!(client.is_authenticated(), "404 keeps the token");

    let error = client.revoke_api_key("ak_missing").await.expect_err("409");
    assert_http_status(&error, 409, Some("conflict"));
    assert!(client.is_authenticated(), "409 keeps the token");

    let error = client.list_api_keys().await.expect_err("429");
    assert_http_status(&error, 429, Some("too_many_requests"));
    assert!(client.is_authenticated(), "429 keeps the token");

    let error = client.get_api_key("ak_unavailable").await.expect_err("503");
    assert_http_status(&error, 503, Some("service_unavailable"));
    assert!(client.is_authenticated(), "503 keeps the token");

    let error = client
        .create_api_key("laptop", &["chat:read".to_owned()])
        .await
        .expect_err("401");
    assert!(
        matches!(error, ClientError::Unauthenticated(_)),
        "{error:?}"
    );
    assert!(!format!("{error:?}").contains(FULL_KEY));
    assert!(
        !client.is_authenticated(),
        "401 must clear the stored token"
    );

    let before = server.request_count();
    let error = client.list_api_keys().await.expect_err("no token");
    assert!(
        matches!(error, ClientError::Unauthenticated(_)),
        "{error:?}"
    );
    let error = client.get_api_key("ak_1").await.expect_err("no token");
    assert!(
        matches!(error, ClientError::Unauthenticated(_)),
        "{error:?}"
    );
    let error = client.revoke_api_key("ak_1").await.expect_err("no token");
    assert!(
        matches!(error, ClientError::Unauthenticated(_)),
        "{error:?}"
    );
    assert_eq!(
        server.request_count(),
        before,
        "after 401, authenticated methods must fail locally"
    );
    assert_eq!(server.requests().len(), 8);
}

#[tokio::test]
async fn invalid_local_input_and_blank_ids_fail_without_reaching_the_server() {
    let server = StubServer::start(vec![login_response()]).await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");
    let before = server.request_count();

    for name in ["", "   ", "\t\n", &"n".repeat(129)] {
        let error = client
            .create_api_key(name, &["chat:read".to_owned()])
            .await
            .expect_err("invalid name");
        assert!(
            matches!(error, ClientError::Config(_)),
            "{name:?}: {error:?}"
        );
    }
    for scopes in [
        vec![],
        vec!["admin:read".to_owned()],
        vec!["users:manage".to_owned()],
        vec!["chat:read".to_owned(), "unknown".to_owned()],
    ] {
        let error = client
            .create_api_key("laptop", &scopes)
            .await
            .expect_err("invalid scopes");
        assert!(
            matches!(error, ClientError::Config(_)),
            "{scopes:?}: {error:?}"
        );
    }
    for blank in ["", "   ", "\t\n"] {
        let error = client.get_api_key(blank).await.expect_err("blank id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "{blank:?}: {error:?}"
        );
        let error = client.revoke_api_key(blank).await.expect_err("blank id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "{blank:?}: {error:?}"
        );
    }

    assert_eq!(
        server.request_count(),
        before,
        "local validation must not reach the server"
    );
    assert!(client.is_authenticated());
}
