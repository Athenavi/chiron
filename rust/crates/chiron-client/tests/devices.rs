#![cfg(not(target_arch = "wasm32"))]

//! Device-management client coverage against the scripted HTTP stub.
//!
//! The shape here is the standalone server's real `GET /v1/devices` and
//! `DELETE /v1/devices/{id}` contract: `{success, data:{devices:[...]}}`, snake_case fields
//! including the server-computed `online` flag, all owned devices (revoked ones included), and
//! a revocation receipt carrying `device_id`, `revoked`, and `revoked_at`. Tests cover strict
//! parsing (missing/ill-typed fields are rejected, never defaulted), real error statuses and
//! redaction, 401 token clearing, local blank-id validation, and single-segment URL encoding.
//!
//! The wasm transport shares every endpoint, parser, and error mapper with the native
//! transport through `chiron-client::protocol`; these tests run on native only.

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, Device, DeviceList, HttpChironClient,
    RevokeDeviceResult,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_device_token_0123456789";
const PASSWORD: &str = "device-client-password";

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid server URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn login_response() -> StubResponse {
    StubResponse::json(
        200,
        envelope(json!({"token": TOKEN_ONE, "user": {
            "id": "usr_owner", "email": "owner@example.com", "name": "Owner", "role": "owner",
            "tenant_id": 1, "password_set": true, "must_change_password": false
        }})),
    )
}

fn device_json(
    id: &str,
    online: bool,
    revoked_at: Option<i64>,
    last_seen_at: Option<i64>,
) -> Value {
    json!({
        "device_id": id,
        "key_id": "0123456789abcdef0123456789abcdef",
        "algorithm": "ed25519",
        "created_at": 1_700_000_000_000_i64,
        "updated_at": 1_700_000_000_200_i64,
        "last_seen_at": last_seen_at,
        "revoked_at": revoked_at,
        "online": online
    })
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
async fn devices_list_revoke_use_real_shapes_encoded_ids_and_preserve_real_errors() {
    let server = StubServer::start(vec![
        login_response(),
        StubResponse::json(
            200,
            envelope(json!({"devices": [
                device_json("device-1", true, None, Some(1_700_000_000_100)),
                device_json("device-2", false, Some(1_700_000_000_250), None)
            ]})),
        ),
        StubResponse::json(
            200,
            envelope(json!({
                "device_id": "dev/ice 1?x#y",
                "revoked": true,
                "revoked_at": 1_700_000_000_300_i64
            })),
        ),
        StubResponse::json(404, error_body("not_found", "device not found")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(
            500,
            error_body(
                "internal_error",
                &format!(
                    "failed for {TOKEN_ONE}; retry with Bearer {TOKEN_ONE} or \
                     chiron_leak_0123456789abcdef using sk-live-ABCDEF0123456789"
                ),
            ),
        ),
        StubResponse::json(401, error_body("unauthorized", "session expired")),
        // Never consumed: local validation and a cleared token must not reach the server.
        StubResponse::json(500, error_body("unexpected_request", "must not be sent")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    // List: exact server fields, including online / last_seen_at / revoked_at. No defaults.
    let listed = client.list_devices().await.expect("list devices");
    assert_eq!(
        listed,
        DeviceList {
            devices: vec![
                Device {
                    device_id: "device-1".to_owned(),
                    key_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    algorithm: "ed25519".to_owned(),
                    created_at: 1_700_000_000_000,
                    updated_at: 1_700_000_000_200,
                    last_seen_at: Some(1_700_000_000_100),
                    revoked_at: None,
                    online: true,
                },
                Device {
                    device_id: "device-2".to_owned(),
                    key_id: "0123456789abcdef0123456789abcdef".to_owned(),
                    algorithm: "ed25519".to_owned(),
                    created_at: 1_700_000_000_000,
                    updated_at: 1_700_000_000_200,
                    last_seen_at: None,
                    revoked_at: Some(1_700_000_000_250),
                    online: false,
                },
            ],
        }
    );
    assert!(!listed.devices[0].is_revoked());
    assert!(listed.devices[1].is_revoked());
    assert!(!listed.is_empty());
    assert_eq!(listed.len(), 2);

    // Revoke: the id is percent-encoded as a single path segment and the receipt is parsed.
    let revoked = client
        .revoke_device("dev/ice 1?x#y")
        .await
        .expect("revoke device");
    assert_eq!(
        revoked,
        RevokeDeviceResult {
            device_id: "dev/ice 1?x#y".to_owned(),
            revoked: true,
            revoked_at: Some(1_700_000_000_300),
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/devices");
    assert_eq!(
        requests[1].header("authorization"),
        Some(format!("Bearer {TOKEN_ONE}").as_str())
    );
    assert_eq!(requests[2].method, "DELETE");
    assert_eq!(requests[2].target, "/v1/devices/dev%2Fice%201%3Fx%23y");
    assert_eq!(
        requests[2].header("authorization"),
        Some(format!("Bearer {TOKEN_ONE}").as_str())
    );
    assert!(requests[2].body.is_empty(), "revoke sends no body");

    // Unknown / cross-user ids are the server's indistinguishable 404; the token remains.
    assert_http_status(
        client
            .revoke_device("missing-device")
            .await
            .expect_err("404"),
        404,
        Some("not_found"),
    );
    // 403 is preserved as a real status, not shown as an empty list; the token remains.
    assert_http_status(
        client.list_devices().await.expect_err("403"),
        403,
        Some("forbidden"),
    );
    assert!(client.is_authenticated());

    // 500 keeps its status; server text is redacted and bounded, and the token is kept.
    let error = client.revoke_device("device-2").await.expect_err("500");
    match error {
        ClientError::HttpStatus {
            status: 500,
            code,
            message,
        } => {
            assert_eq!(code.as_deref(), Some("internal_error"));
            let message = message.expect("bounded server message");
            assert!(message.contains("[REDACTED]"), "{message}");
            for secret in [
                TOKEN_ONE,
                "chiron_leak_0123456789abcdef",
                "sk-live-ABCDEF0123456789",
            ] {
                assert!(!message.contains(secret), "leaked {secret}: {message}");
            }
        }
        other => panic!("expected HTTP 500, got {other:?}"),
    }
    assert!(client.is_authenticated(), "non-401 errors keep the token");

    // A blank id fails locally with Config and never reaches the server.
    let before = server.request_count();
    for blank in ["", "   ", "\t\n"] {
        let error = client.revoke_device(blank).await.expect_err("blank id");
        assert!(
            matches!(error, ClientError::Config(_)),
            "{blank:?}: {error}"
        );
    }
    assert_eq!(
        server.request_count(),
        before,
        "blank device ids must not be sent to the server"
    );

    // 401 clears the stored token; later calls fail locally without another request.
    let error = client.list_devices().await.expect_err("401");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert!(!client.is_authenticated(), "401 must clear the token");
    let after_401 = server.request_count();
    let error = client.list_devices().await.expect_err("no token");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    let error = client
        .revoke_device("device-1")
        .await
        .expect_err("no token");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        after_401,
        "a client with no token must fail locally"
    );

    // Verify the sequence on the wire: the 404 used the literal id, and 401 was the last call.
    let requests = server.requests();
    assert_eq!(requests.len(), 7);
    assert_eq!(requests[3].target, "/v1/devices/missing-device");
    assert_eq!(requests[6].target, "/v1/devices");
}

#[tokio::test]
async fn malformed_or_untruthful_device_payloads_are_rejected_not_defaulted() {
    let valid = |online: bool| device_json("device-1", online, None, Some(1_700_000_000_100));
    let without = |field: &str| {
        let mut device = valid(true);
        device.as_object_mut().expect("object").remove(field);
        device
    };
    let wrong_type = {
        let mut device = valid(true);
        device["online"] = json!("true");
        device
    };
    let negative_created = {
        let mut device = valid(true);
        device["created_at"] = json!(-1);
        device
    };
    let updated_before_created = {
        let mut device = valid(true);
        device["updated_at"] = json!(1_699_999_999_999_i64);
        device
    };
    let blank_id = {
        let mut device = valid(true);
        device["device_id"] = json!("   ");
        device
    };
    let invalid_list = [
        ("missing devices key", envelope(json!({}))),
        ("null devices", envelope(json!({"devices": null}))),
        (
            "missing online",
            envelope(json!({"devices": [without("online")]})),
        ),
        (
            "online not a bool",
            envelope(json!({"devices": [wrong_type]})),
        ),
        (
            "missing key_id",
            envelope(json!({"devices": [without("key_id")]})),
        ),
        (
            "missing last_seen_at",
            envelope(json!({"devices": [without("last_seen_at")]})),
        ),
        (
            "missing revoked_at",
            envelope(json!({"devices": [without("revoked_at")]})),
        ),
        (
            "negative created_at",
            envelope(json!({"devices": [negative_created]})),
        ),
        (
            "updated before created",
            envelope(json!({"devices": [updated_before_created]})),
        ),
        ("blank device id", envelope(json!({"devices": [blank_id]}))),
    ];
    let invalid_revoke = [
        (
            "missing revoked",
            json!({"device_id": "device-1", "revoked_at": 1_700_000_000_300_i64}),
        ),
        (
            "revoked false",
            json!({"device_id": "device-1", "revoked": false, "revoked_at": 1_700_000_000_300_i64}),
        ),
        (
            "revoked_at null",
            json!({"device_id": "device-1", "revoked": true, "revoked_at": null}),
        ),
        (
            "revoked_at missing",
            json!({"device_id": "device-1", "revoked": true}),
        ),
        (
            "negative revoked_at",
            json!({"device_id": "device-1", "revoked": true, "revoked_at": -1}),
        ),
        (
            "blank device id",
            json!({"device_id": " ", "revoked": true, "revoked_at": 1_700_000_000_300_i64}),
        ),
    ];

    let mut responses = vec![login_response()];
    responses.extend(
        invalid_list
            .iter()
            .map(|(_, body)| StubResponse::json(200, body.clone())),
    );
    responses.extend(
        invalid_revoke
            .iter()
            .map(|(_, body)| StubResponse::json(200, envelope(body.clone()))),
    );
    let scripted = 1 + invalid_list.len() + invalid_revoke.len();
    let server = StubServer::start(responses).await;
    let client = client_for_base(&server.base_url());
    client
        .login("owner@example.com", PASSWORD)
        .await
        .expect("stub login");

    for (label, _) in invalid_list {
        let error = client.list_devices().await.expect_err(label);
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{label}: {error}"
        );
    }
    for (label, _) in invalid_revoke {
        let error = client.revoke_device("device-1").await.expect_err(label);
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{label}: {error}"
        );
    }
    assert_eq!(
        server.request_count(),
        scripted,
        "every malformed response must have been consumed by its own request"
    );
    assert!(
        client.is_authenticated(),
        "invalid 200 payloads keep the token"
    );
}

#[tokio::test]
async fn device_calls_without_a_session_fail_locally() {
    let server = StubServer::start(vec![]).await;
    let client = client_for_base(&server.base_url());
    let error = client.list_devices().await.expect_err("no session");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    let error = client
        .revoke_device("device-1")
        .await
        .expect_err("no session");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(server.request_count(), 0);
}
