#![cfg(not(target_arch = "wasm32"))]

//! Client coverage for two-factor authentication against the scripted HTTP stub.
//!
//! The gateway contract exercised here is `GET/POST /v1/auth/two-factor*`, the optional
//! second factor on `POST /v1/auth/session`, and the stable `two_factor_*` error codes.
//! Tests cover request shapes, one-time secret handling, strict parsing, redacted error
//! messages, 401 token clearing, and the rule that a failed login never discards an
//! existing session. The wasm transport shares every endpoint, parser, and error mapper
//! through `chiron-client`'s protocol module, so these tests run on native only.

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, TWO_FACTOR_INVALID_CODE,
    TWO_FACTOR_KEY_UNAVAILABLE_CODE, TWO_FACTOR_NOT_ENABLED_CODE, TWO_FACTOR_REPLAYED_CODE,
    TWO_FACTOR_REQUIRED_CODE, TwoFactorRecoveryCodes, TwoFactorSetup, TwoFactorStatus,
    http_error_code, is_second_factor_required,
};
use serde_json::{Value, json};
use support::{RecordedRequest, StubResponse, StubServer};

const TOKEN_ONE: &str = "chiron_two_factor_token_0123456789";
const TOKEN_TWO: &str = "chiron_two_factor_token_abcdefghij";
const PASSWORD: &str = "two-factor-client-password";
const CONFIRM_PASSWORD: &str = "confirm-Pass-2FA!";
const TOTP_CODE: &str = "123456";
const SETUP_SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
const RECOVERY_ONE: &str = "ABCD-EFGH-JKLM";
const RECOVERY_TWO: &str = "NPQR-STUV-WXYZ";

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

fn auth_response(token: &str) -> StubResponse {
    StubResponse::json(
        200,
        envelope(json!({
            "token": token,
            "user": {
                "id": "usr_owner",
                "email": "ada@example.com",
                "name": "Ada Lovelace",
                "role": "owner",
                "tenant_id": 1,
                "password_set": true,
                "must_change_password": false
            }
        })),
    )
}

fn status_body(enabled: bool, pending: bool, left: i64) -> String {
    envelope(json!({
        "enabled": enabled,
        "pending": pending,
        "recoveryCodesLeft": left,
        "enabledAt": if enabled { json!(1_700_000_000_000_i64) } else { Value::Null },
        "keyAvailable": true
    }))
}

fn setup_body() -> String {
    envelope(json!({
        "secret": SETUP_SECRET,
        "otpauthUri": format!("otpauth://totp/Chiron:ada?secret={SETUP_SECRET}&issuer=Chiron"),
        "period": 30,
        "digits": 6,
        "algorithm": "SHA1"
    }))
}

fn recovery_body(codes: &[&str]) -> String {
    envelope(json!({
        "enabled": true,
        "recoveryCodes": codes,
        "recoveryCodesLeft": codes.len()
    }))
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
                assert!(
                    !message.contains(TOKEN_ONE) && !message.contains(TOKEN_TWO),
                    "bearer token leaked into error message: {message}"
                );
            }
        }
        other => panic!("expected HTTP {expected_status}, got {other:?}"),
    }
}

fn assert_request(request: &RecordedRequest, method: &str, target: &str) {
    assert_eq!(request.method, method);
    assert_eq!(request.target, target);
}

fn bearer(request: &RecordedRequest) -> Option<&str> {
    request.header("authorization")
}

#[tokio::test]
async fn two_factor_management_round_trip_uses_documented_shapes_and_one_time_results() {
    let server = StubServer::start(vec![
        auth_response(TOKEN_ONE),
        StubResponse::json(200, status_body(false, false, 0)),
        StubResponse::json(200, setup_body()),
        StubResponse::json(200, recovery_body(&[RECOVERY_ONE, RECOVERY_TWO])),
        StubResponse::json(200, status_body(true, false, 2)),
        StubResponse::json(200, status_body(false, false, 0)),
        StubResponse::json(200, recovery_body(&[RECOVERY_ONE])),
        StubResponse::json(200, status_body(false, false, 0)),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("ada@example.com", PASSWORD)
        .await
        .expect("login");

    let status = client.two_factor_status().await.expect("status");
    assert_eq!(
        status,
        TwoFactorStatus {
            enabled: false,
            pending: false,
            recovery_codes_left: 0,
            enabled_at: None,
            key_available: true,
        }
    );
    assert!(!status.has_recovery_codes());

    let setup = client.setup_two_factor().await.expect("setup");
    assert_eq!(
        setup,
        TwoFactorSetup {
            secret: SETUP_SECRET.to_owned(),
            otpauth_uri: format!("otpauth://totp/Chiron:ada?secret={SETUP_SECRET}&issuer=Chiron"),
            period: 30,
            digits: 6,
            algorithm: "SHA1".to_owned(),
        }
    );
    let setup_debug = format!("{setup:?}");
    assert!(
        !setup_debug.contains(SETUP_SECRET),
        "setup secret leaked: {setup_debug}"
    );
    assert!(
        !setup_debug.contains("otpauth://"),
        "setup URI leaked: {setup_debug}"
    );

    // The code is trimmed before it is sent and before it is registered as a secret.
    let codes = client.enable_two_factor(" 123456 ").await.expect("enable");
    assert_eq!(
        codes,
        TwoFactorRecoveryCodes {
            enabled: true,
            recovery_codes: vec![RECOVERY_ONE.to_owned(), RECOVERY_TWO.to_owned()],
            recovery_codes_left: 2,
        }
    );
    assert_eq!(codes.codes(), [RECOVERY_ONE, RECOVERY_TWO]);
    assert_eq!(codes.len(), 2);
    assert!(!codes.is_empty());
    let codes_debug = format!("{codes:?}");
    assert!(
        !codes_debug.contains(RECOVERY_ONE),
        "recovery code leaked: {codes_debug}"
    );
    assert!(
        !codes_debug.contains(RECOVERY_TWO),
        "recovery code leaked: {codes_debug}"
    );

    let enabled = client.two_factor_status().await.expect("enabled status");
    assert!(enabled.enabled);
    assert!(enabled.has_recovery_codes());
    assert_eq!(enabled.recovery_codes_left, 2);

    let disabled = client
        .disable_two_factor(Some(CONFIRM_PASSWORD))
        .await
        .expect("disable");
    assert!(!disabled.enabled);

    let regenerated = client
        .regenerate_two_factor_recovery_codes(Some(CONFIRM_PASSWORD))
        .await
        .expect("regenerate");
    assert_eq!(regenerated.codes(), [RECOVERY_ONE]);
    assert_eq!(regenerated.recovery_codes_left, 1);

    // A passwordless account sends no password field; the gateway skips re-authentication.
    let disabled_again = client
        .disable_two_factor(None)
        .await
        .expect("passwordless disable");
    assert!(!disabled_again.enabled);

    let requests = server.requests();
    assert_eq!(requests.len(), 8, "unexpected requests: {requests:?}");
    assert_request(&requests[0], "POST", "/v1/auth/session");
    assert_eq!(bearer(&requests[0]), None);
    let expected = [
        ("GET", "/v1/auth/two-factor"),
        ("POST", "/v1/auth/two-factor/setup"),
        ("POST", "/v1/auth/two-factor/enable"),
        ("GET", "/v1/auth/two-factor"),
        ("POST", "/v1/auth/two-factor/disable"),
        ("POST", "/v1/auth/two-factor/recovery-codes/regenerate"),
        ("POST", "/v1/auth/two-factor/disable"),
    ];
    for (request, (method, target)) in requests[1..].iter().zip(expected) {
        assert_request(request, method, target);
        assert_eq!(
            bearer(request),
            Some(format!("Bearer {TOKEN_ONE}").as_str()),
            "management request must use the stored session"
        );
    }
    assert_eq!(requests[2].body_text(), "{}");
    assert_eq!(requests[3].body_json(), json!({ "code": TOTP_CODE }));
    assert_eq!(
        requests[5].body_json(),
        json!({ "password": CONFIRM_PASSWORD })
    );
    assert_eq!(
        requests[6].body_json(),
        json!({ "password": CONFIRM_PASSWORD })
    );
    assert_eq!(requests[7].body_json(), json!({}));
}

#[tokio::test]
async fn login_second_factor_is_optional_structured_and_never_clears_an_existing_session() {
    let server = StubServer::start(vec![
        auth_response(TOKEN_ONE),
        StubResponse::json(
            401,
            error_body(
                TWO_FACTOR_REQUIRED_CODE,
                "two-factor verification code required",
            ),
        ),
        StubResponse::json(
            401,
            error_body(
                TWO_FACTOR_INVALID_CODE,
                "invalid two-factor verification code",
            ),
        ),
        StubResponse::json(
            401,
            error_body(
                TWO_FACTOR_REPLAYED_CODE,
                "two-factor verification code was already used",
            ),
        ),
        auth_response(TOKEN_TWO),
        StubResponse::json(401, error_body("unauthorized", "invalid email or password")),
        StubResponse::json(200, status_body(false, false, 0)),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("ada@example.com", PASSWORD)
        .await
        .expect("first login");
    assert!(client.is_authenticated());

    // Password-only login on a 2FA account asks for the second factor instead of looking
    // like a wrong password, and the already-held session token must survive.
    let challenge = client
        .login("ada@example.com", PASSWORD)
        .await
        .expect_err("second factor required");
    assert!(is_second_factor_required(&challenge));
    assert_http_status(&challenge, 401, Some(TWO_FACTOR_REQUIRED_CODE));
    assert_eq!(http_error_code(&challenge), Some(TWO_FACTOR_REQUIRED_CODE));
    assert!(
        client.is_authenticated(),
        "challenge must not clear the held token"
    );

    let wrong = client
        .login_with_second_factor("ada@example.com", PASSWORD, TOTP_CODE)
        .await
        .expect_err("wrong code");
    assert_http_status(&wrong, 401, Some(TWO_FACTOR_INVALID_CODE));
    assert_eq!(http_error_code(&wrong), Some(TWO_FACTOR_INVALID_CODE));
    assert!(!is_second_factor_required(&wrong));
    assert!(
        client.is_authenticated(),
        "invalid code must not clear the held token"
    );

    let replayed = client
        .login_with_second_factor("ada@example.com", PASSWORD, TOTP_CODE)
        .await
        .expect_err("replayed code");
    assert_http_status(&replayed, 401, Some(TWO_FACTOR_REPLAYED_CODE));
    assert_eq!(http_error_code(&replayed), Some(TWO_FACTOR_REPLAYED_CODE));
    assert!(
        client.is_authenticated(),
        "replayed code must not clear the held token"
    );

    let user = client
        .login_with_second_factor("ada@example.com", PASSWORD, RECOVERY_ONE)
        .await
        .expect("second factor accepted");
    assert_eq!(user.email, "ada@example.com");
    assert!(client.is_authenticated());

    // A wrong password still maps to the historical Unauthenticated error and still does
    // not clear the token issued by the successful second-factor login.
    let wrong_password = client
        .login("ada@example.com", "wrong-password")
        .await
        .expect_err("wrong password");
    assert!(
        matches!(wrong_password, ClientError::Unauthenticated(ref message) if message == "invalid email or password"),
        "unexpected wrong-password error: {wrong_password:?}"
    );
    assert!(
        client.is_authenticated(),
        "wrong password must not clear the held token"
    );

    // The new token is the one used by authenticated calls.
    client
        .two_factor_status()
        .await
        .expect("status with new token");

    let requests = server.requests();
    assert_eq!(requests.len(), 7, "unexpected requests: {requests:?}");
    for request in &requests[..5] {
        assert_request(request, "POST", "/v1/auth/session");
        assert_eq!(bearer(request), None, "login must not send a bearer token");
    }
    let challenge_body = requests[1].body_json();
    assert_eq!(challenge_body["email"], json!("ada@example.com"));
    assert_eq!(challenge_body["password"], json!(PASSWORD));
    for (request, code) in [
        (&requests[2], TOTP_CODE),
        (&requests[3], TOTP_CODE),
        (&requests[4], RECOVERY_ONE),
    ] {
        let body = request.body_json();
        assert_eq!(body["email"], json!("ada@example.com"));
        assert_eq!(body["password"], json!(PASSWORD));
        assert_eq!(body["code"], json!(code));
    }
    assert_eq!(
        bearer(&requests[6]),
        Some(format!("Bearer {TOKEN_TWO}").as_str())
    );
}

#[tokio::test]
async fn two_factor_errors_keep_real_statuses_redact_secrets_and_401_clears_the_token() {
    let token_echo = format!("failed for {TOKEN_ONE} using Bearer {TOKEN_ONE}");
    let server = StubServer::start(vec![
        auth_response(TOKEN_ONE),
        StubResponse::json(403, error_body("forbidden", &token_echo)),
        StubResponse::json(
            503,
            error_body(
                TWO_FACTOR_KEY_UNAVAILABLE_CODE,
                &format!("key missing; {token_echo}"),
            ),
        ),
        StubResponse::json(429, error_body("too_many_requests", "slow down")),
        StubResponse::json(
            400,
            error_body(
                TWO_FACTOR_INVALID_CODE,
                &format!("rejected code {TOTP_CODE} for {TOKEN_ONE}"),
            ),
        ),
        StubResponse::json(
            400,
            error_body(
                "invalid_current_password",
                &format!("current password {CONFIRM_PASSWORD} was rejected"),
            ),
        ),
        StubResponse::json(409, error_body(TWO_FACTOR_NOT_ENABLED_CODE, "not enabled")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
        // Never consumed: after the 401 cleared the token, local auth fails before sending.
        StubResponse::json(200, status_body(false, false, 0)),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("ada@example.com", PASSWORD)
        .await
        .expect("login");

    let forbidden = client.two_factor_status().await.expect_err("403");
    assert_http_status(&forbidden, 403, Some("forbidden"));
    if let ClientError::HttpStatus { message, .. } = &forbidden {
        let message = message.as_deref().expect("redacted message is retained");
        assert!(!message.contains(TOKEN_ONE), "token leaked: {message}");
        assert!(
            message.contains("REDACTED"),
            "expected redaction marker: {message}"
        );
    }
    assert!(client.is_authenticated(), "403 must keep the session");

    let unavailable = client
        .setup_two_factor()
        .await
        .expect_err("key unavailable");
    assert_http_status(&unavailable, 503, Some(TWO_FACTOR_KEY_UNAVAILABLE_CODE));
    assert!(client.is_authenticated(), "503 must keep the session");

    let limited = client.two_factor_status().await.expect_err("rate limited");
    assert_http_status(&limited, 429, Some("too_many_requests"));
    assert!(client.is_authenticated(), "429 must keep the session");

    let invalid = client
        .enable_two_factor(TOTP_CODE)
        .await
        .expect_err("invalid code");
    assert_http_status(&invalid, 400, Some(TWO_FACTOR_INVALID_CODE));
    if let ClientError::HttpStatus { message, .. } = &invalid {
        let message = message.as_deref().expect("redacted message is retained");
        assert!(!message.contains(TOTP_CODE), "TOTP code leaked: {message}");
        assert!(!message.contains(TOKEN_ONE), "token leaked: {message}");
        assert!(
            message.contains("REDACTED"),
            "expected redaction marker: {message}"
        );
    }
    assert!(client.is_authenticated(), "400 must keep the session");

    let wrong_password = client
        .disable_two_factor(Some(CONFIRM_PASSWORD))
        .await
        .expect_err("wrong current password");
    assert_http_status(&wrong_password, 400, Some("invalid_current_password"));
    if let ClientError::HttpStatus { message, .. } = &wrong_password {
        let message = message.as_deref().expect("redacted message is retained");
        assert!(
            !message.contains(CONFIRM_PASSWORD),
            "password leaked: {message}"
        );
    }
    assert!(client.is_authenticated(), "400 must keep the session");

    let not_enabled = client
        .regenerate_two_factor_recovery_codes(Some(CONFIRM_PASSWORD))
        .await
        .expect_err("not enabled");
    assert_http_status(&not_enabled, 409, Some(TWO_FACTOR_NOT_ENABLED_CODE));
    assert!(client.is_authenticated(), "409 must keep the session");

    let expired = client
        .two_factor_status()
        .await
        .expect_err("session expired");
    assert!(
        matches!(expired, ClientError::Unauthenticated(_)),
        "{expired:?}"
    );
    assert!(!client.is_authenticated(), "401 must clear the used token");

    let local = client
        .two_factor_status()
        .await
        .expect_err("no token is held");
    assert!(
        matches!(local, ClientError::Unauthenticated(ref message) if message == "no session token is held"),
        "unexpected local error: {local:?}"
    );
    assert_eq!(
        server.request_count(),
        8,
        "the local call must not reach the server"
    );

    let requests = server.requests();
    for (index, target) in [
        (1, "/v1/auth/two-factor"),
        (2, "/v1/auth/two-factor/setup"),
        (3, "/v1/auth/two-factor"),
        (4, "/v1/auth/two-factor/enable"),
        (5, "/v1/auth/two-factor/disable"),
        (6, "/v1/auth/two-factor/recovery-codes/regenerate"),
        (7, "/v1/auth/two-factor"),
    ] {
        assert_request(
            &requests[index],
            if index == 1 || index == 3 || index == 7 {
                "GET"
            } else {
                "POST"
            },
            target,
        );
    }
}

#[tokio::test]
async fn malformed_two_factor_success_payloads_are_rejected_without_clearing_the_session() {
    let server = StubServer::start(vec![
        auth_response(TOKEN_ONE),
        // Missing recoveryCodesLeft: must not be defaulted to zero.
        StubResponse::json(
            200,
            envelope(json!({
                "enabled": false,
                "pending": false,
                "enabledAt": null,
                "keyAvailable": true
            })),
        ),
        // A bare HTTP URL is not an otpauth URI.
        StubResponse::json(
            200,
            envelope(json!({
                "secret": SETUP_SECRET,
                "otpauthUri": "https://example.test/otp",
                "period": 30,
                "digits": 6,
                "algorithm": "SHA1"
            })),
        ),
        // Enable must carry the one-time codes; an empty list is not a success.
        StubResponse::json(
            200,
            envelope(json!({ "enabled": true, "recoveryCodes": [], "recoveryCodesLeft": 0 })),
        ),
        // `enabled` must be the boolean true after regenerate.
        StubResponse::json(
            200,
            envelope(json!({
                "enabled": "true",
                "recoveryCodes": [RECOVERY_ONE],
                "recoveryCodesLeft": 1
            })),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("ada@example.com", PASSWORD)
        .await
        .expect("login");

    for result in [
        client.two_factor_status().await.map(|_| ()),
        client.setup_two_factor().await.map(|_| ()),
        client.enable_two_factor(TOTP_CODE).await.map(|_| ()),
        client
            .regenerate_two_factor_recovery_codes(Some(CONFIRM_PASSWORD))
            .await
            .map(|_| ()),
    ] {
        assert!(
            matches!(result, Err(ClientError::InvalidResponse(_))),
            "malformed success payload was accepted: {result:?}"
        );
        assert!(
            client.is_authenticated(),
            "invalid response must keep the session"
        );
    }
    assert_eq!(
        server.request_count(),
        5,
        "each malformed call is one request"
    );
}

#[tokio::test]
async fn enable_rejects_bad_codes_locally_without_sending_a_request() {
    let server = StubServer::start(vec![auth_response(TOKEN_ONE)]).await;
    let client = client_for_base(&server.base_url());
    client
        .login("ada@example.com", PASSWORD)
        .await
        .expect("login");
    assert!(client.is_authenticated());

    for invalid in ["", "12345", "1234567", "12a456", "12 456", "１２３４５６"] {
        let error = client
            .enable_two_factor(invalid)
            .await
            .expect_err("invalid TOTP code must fail locally");
        assert!(
            matches!(error, ClientError::Config(_)),
            "code {invalid:?} produced {error:?}"
        );
    }
    let empty_code = client
        .login_with_second_factor("ada@example.com", PASSWORD, "   ")
        .await
        .expect_err("empty second factor must fail locally");
    assert!(
        matches!(empty_code, ClientError::Config(_)),
        "{empty_code:?}"
    );

    assert_eq!(
        server.request_count(),
        1,
        "only the initial login reached the server"
    );
    assert!(
        client.is_authenticated(),
        "local validation must not clear the token"
    );
}
