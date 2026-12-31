//! Two-factor authentication (TOTP + one-time recovery codes) client contract.
//!
//! The gateway exposes five interactive-session endpoints under `/v1/auth/two-factor`:
//! status, setup, enable, disable, and recovery-code regeneration. Every endpoint targets
//! the user carried by the bearer session; no request body can name another user. Valid API
//! keys are rejected by the gateway with 403, so these operations require a signed-in
//! session token. A 401 from any management call therefore means the session is gone and
//! the client drops the token it used.
//!
//! Password login (`POST /v1/auth/session`) accepts an optional second factor. Without a
//! code, an account with 2FA enabled answers 401 `two_factor_required`; the client reports
//! that as [`ClientError::HttpStatus`] with status 401 and the stable
//! [`TWO_FACTOR_REQUIRED_CODE`] code instead of the generic
//! [`ClientError::Unauthenticated`], so callers can ask for the code and retry with
//! [`ChironClient::login_with_second_factor`]. Wrong, expired, and replayed codes keep
//! their stable codes the same way. A failed login never clears an existing session token,
//! because login requests send no bearer token.
//!
//! Secret handling: the setup response carries the pending TOTP secret and otpauth URI,
//! and the enable / regenerate responses carry plaintext recovery codes. Those values are
//! only returned to the caller once; this crate never stores, logs, or serializes them into
//! errors. Their `Debug` implementations are redacted, and response parsers reject a
//! missing or malformed field instead of inventing defaults.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::protocol::{parse_error_body, serialize_request_body, unwrap_envelope};

/// Error code: the password was accepted but a second factor is required.
pub const TWO_FACTOR_REQUIRED_CODE: &str = "two_factor_required";
/// Error code: the submitted second factor is wrong or expired.
pub const TWO_FACTOR_INVALID_CODE: &str = "two_factor_invalid";
/// Error code: the TOTP time step was already consumed.
pub const TWO_FACTOR_REPLAYED_CODE: &str = "two_factor_replayed";
/// Error code: the deployment has no usable encryption key (503, fail-closed).
pub const TWO_FACTOR_KEY_UNAVAILABLE_CODE: &str = "two_factor_key_unavailable";
/// Error code: the deployment has no 2FA storage (503).
pub const TWO_FACTOR_UNAVAILABLE_CODE: &str = "two_factor_unavailable";
/// Error code: setup / enable was requested for an account that already has 2FA.
pub const TWO_FACTOR_ALREADY_ENABLED_CODE: &str = "two_factor_already_enabled";
/// Error code: disable / regenerate was requested for an account without 2FA.
pub const TWO_FACTOR_NOT_ENABLED_CODE: &str = "two_factor_not_enabled";
/// Error code: enable / regenerate needs a pending setup first.
pub const TWO_FACTOR_SETUP_REQUIRED_CODE: &str = "two_factor_setup_required";
/// Error code: local passwordless bootstrap conflicts with 2FA.
///
/// Setup/enable return it as 409, and the local passwordless login path returns it as 403
/// when the account already enabled 2FA. The passwordless bypass is never issued in that
/// case; the caller must sign in with a password and a second factor instead.
pub const TWO_FACTOR_LOCAL_BOOTSTRAP_CODE: &str = "local_bootstrap_two_factor_forbidden";

const TWO_FACTOR_PATH: [&str; 3] = ["v1", "auth", "two-factor"];
const TWO_FACTOR_SETUP_PATH: [&str; 4] = ["v1", "auth", "two-factor", "setup"];
const TWO_FACTOR_ENABLE_PATH: [&str; 4] = ["v1", "auth", "two-factor", "enable"];
const TWO_FACTOR_DISABLE_PATH: [&str; 4] = ["v1", "auth", "two-factor", "disable"];
const TWO_FACTOR_REGENERATE_PATH: [&str; 5] =
    ["v1", "auth", "two-factor", "recovery-codes", "regenerate"];

/// Current two-factor state returned by `GET /v1/auth/two-factor`.
///
/// It never contains a TOTP secret, ciphertext, recovery code, or hash. Every field is
/// required in the wire payload; the parser rejects a response that omits one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorStatus {
    /// Whether 2FA is active for the signed-in account.
    pub enabled: bool,
    /// Whether a setup secret is pending activation.
    pub pending: bool,
    /// Number of unused recovery codes; zero when 2FA is not enabled.
    pub recovery_codes_left: i64,
    /// Unix milliseconds when 2FA was enabled, when the server knows it.
    pub enabled_at: Option<i64>,
    /// Whether the deployment currently has a usable TOTP encryption key.
    pub key_available: bool,
}

impl TwoFactorStatus {
    /// Whether the account is fully protected and has unused recovery codes.
    pub fn has_recovery_codes(&self) -> bool {
        self.enabled && self.recovery_codes_left > 0
    }
}

/// Pending setup material returned by `POST /v1/auth/two-factor/setup`.
///
/// The secret and URI are shown to the user to enroll an authenticator; they are not
/// logged and are not persisted by the client.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorSetup {
    /// Base32 TOTP secret for manual entry.
    pub secret: String,
    /// `otpauth://totp/...` URI for authenticator apps / QR generation.
    pub otpauth_uri: String,
    /// TOTP period in seconds reported by the server.
    pub period: u64,
    /// Number of TOTP digits reported by the server.
    pub digits: u32,
    /// TOTP digest algorithm reported by the server.
    pub algorithm: String,
}

impl fmt::Debug for TwoFactorSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorSetup")
            .field("secret", &"<redacted>")
            .field("otpauth_uri", &"<redacted>")
            .field("period", &self.period)
            .field("digits", &self.digits)
            .field("algorithm", &self.algorithm)
            .finish()
    }
}

/// One-time plaintext recovery codes returned by enable or regenerate.
///
/// The gateway only stores hashes and returns the plaintext list in this one response.
/// Callers must show it once and let it go; do not cache, persist, or log it. The `Debug`
/// implementation is redacted so an accidental `{:?}` cannot reveal a code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorRecoveryCodes {
    /// Whether 2FA is active after this response (the server returns `true`).
    pub enabled: bool,
    /// New plaintext recovery codes; older codes are invalid after a regenerate.
    pub recovery_codes: Vec<String>,
    /// Number of unused recovery codes after this response.
    pub recovery_codes_left: i64,
}

impl TwoFactorRecoveryCodes {
    /// The one-time plaintext codes, in server order.
    pub fn codes(&self) -> &[String] {
        &self.recovery_codes
    }

    /// Number of plaintext codes in this response.
    pub fn len(&self) -> usize {
        self.recovery_codes.len()
    }

    /// Whether the response carried no codes (the parser rejects this).
    pub fn is_empty(&self) -> bool {
        self.recovery_codes.is_empty()
    }
}

impl fmt::Debug for TwoFactorRecoveryCodes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorRecoveryCodes")
            .field("enabled", &self.enabled)
            .field("recovery_codes", &"<redacted>")
            .field("recovery_codes_left", &self.recovery_codes_left)
            .finish()
    }
}

fn two_factor_url(config: &ClientConfig, path: &[&str]) -> Url {
    config.endpoint_url(path)
}

/// Endpoint URL for `GET /v1/auth/two-factor`.
pub(crate) fn status_endpoint(config: &ClientConfig) -> Url {
    two_factor_url(config, &TWO_FACTOR_PATH)
}

/// Endpoint URL for `POST /v1/auth/two-factor/setup`.
pub(crate) fn setup_endpoint(config: &ClientConfig) -> Url {
    two_factor_url(config, &TWO_FACTOR_SETUP_PATH)
}

/// Endpoint URL for `POST /v1/auth/two-factor/enable`.
pub(crate) fn enable_endpoint(config: &ClientConfig) -> Url {
    two_factor_url(config, &TWO_FACTOR_ENABLE_PATH)
}

/// Endpoint URL for `POST /v1/auth/two-factor/disable`.
pub(crate) fn disable_endpoint(config: &ClientConfig) -> Url {
    two_factor_url(config, &TWO_FACTOR_DISABLE_PATH)
}

/// Endpoint URL for `POST /v1/auth/two-factor/recovery-codes/regenerate`.
pub(crate) fn regenerate_endpoint(config: &ClientConfig) -> Url {
    two_factor_url(config, &TWO_FACTOR_REGENERATE_PATH)
}

/// Normalize and validate the 6-digit TOTP code used for `enable`.
pub(crate) fn normalize_enable_code(code: &str) -> Result<String, ClientError> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ClientError::Config(
            "two-factor verification code must be exactly 6 digits".to_owned(),
        ));
    }
    Ok(code.to_owned())
}

/// JSON body for `enable`: `{"code":"123456"}`.
pub(crate) fn enable_body(code: &str) -> Result<Vec<u8>, ClientError> {
    let code = normalize_enable_code(code)?;
    #[derive(Serialize)]
    struct EnableBody<'a> {
        code: &'a str,
    }
    serialize_request_body(&EnableBody { code: &code })
}

/// JSON body for `disable` / regenerate: `{"password":"..."}` when a password is supplied.
///
/// Without a password the body is `{}`. The gateway skips the password check only for
/// passwordless accounts; for accounts with a password it answers 400
/// `invalid_current_password`. The client never invents or stores a password.
pub(crate) fn password_confirm_body(password: Option<&str>) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    struct PasswordBody<'a> {
        password: &'a str,
    }
    match password {
        Some(password) => serialize_request_body(&PasswordBody { password }),
        None => Ok(b"{}".to_vec()),
    }
}

fn invalid_status() -> ClientError {
    ClientError::InvalidResponse(
        "two-factor status response does not match the contract".to_owned(),
    )
}

fn invalid_setup() -> ClientError {
    ClientError::InvalidResponse("two-factor setup response does not match the contract".to_owned())
}

fn invalid_recovery_codes() -> ClientError {
    ClientError::InvalidResponse(
        "two-factor recovery-codes response does not match the contract".to_owned(),
    )
}

fn require_fields(object: &serde_json::Map<String, Value>, fields: &[&str]) -> bool {
    fields.iter().all(|field| object.contains_key(*field))
}

/// Parse `GET /v1/auth/two-factor` and the disable response (both are a status object).
pub(crate) fn parse_status(value: Value) -> Result<TwoFactorStatus, ClientError> {
    let payload = unwrap_envelope(value)?;
    let object = payload.as_object().ok_or_else(invalid_status)?;
    if !require_fields(
        object,
        &[
            "enabled",
            "pending",
            "recoveryCodesLeft",
            "enabledAt",
            "keyAvailable",
        ],
    ) {
        return Err(invalid_status());
    }
    let status: TwoFactorStatus = serde_json::from_value(payload).map_err(|_| invalid_status())?;
    if status.recovery_codes_left < 0
        || status.enabled_at.is_some_and(|enabled_at| enabled_at < 0)
        || (!status.enabled && status.recovery_codes_left != 0)
    {
        return Err(invalid_status());
    }
    Ok(status)
}

/// Parse `POST /v1/auth/two-factor/setup`.
pub(crate) fn parse_setup(value: Value) -> Result<TwoFactorSetup, ClientError> {
    let payload = unwrap_envelope(value)?;
    let object = payload.as_object().ok_or_else(invalid_setup)?;
    if !require_fields(
        object,
        &["secret", "otpauthUri", "period", "digits", "algorithm"],
    ) {
        return Err(invalid_setup());
    }
    let setup: TwoFactorSetup = serde_json::from_value(payload).map_err(|_| invalid_setup())?;
    if setup.secret.trim().is_empty()
        || setup.secret.chars().any(char::is_whitespace)
        || !setup.otpauth_uri.starts_with("otpauth://totp/")
        || setup.period == 0
        || !(6..=10).contains(&setup.digits)
        || setup.algorithm.trim().is_empty()
    {
        return Err(invalid_setup());
    }
    Ok(setup)
}

/// Parse the enable / regenerate response carrying one-time recovery codes.
pub(crate) fn parse_recovery_codes(value: Value) -> Result<TwoFactorRecoveryCodes, ClientError> {
    let payload = unwrap_envelope(value)?;
    let object = payload.as_object().ok_or_else(invalid_recovery_codes)?;
    if !require_fields(object, &["enabled", "recoveryCodes", "recoveryCodesLeft"]) {
        return Err(invalid_recovery_codes());
    }
    let codes: TwoFactorRecoveryCodes =
        serde_json::from_value(payload).map_err(|_| invalid_recovery_codes())?;
    if !codes.enabled
        || codes.recovery_codes.is_empty()
        || codes
            .recovery_codes
            .iter()
            .any(|code| code.trim().is_empty())
        || codes.recovery_codes_left < 0
    {
        return Err(invalid_recovery_codes());
    }
    Ok(codes)
}

/// Whether `error` is the login challenge asking for a second factor.
///
/// Only the structured `two_factor_required` response matches; a generic 401 or a
/// transport failure is never treated as a challenge.
pub fn is_second_factor_required(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::HttpStatus {
            status: 401,
            code: Some(code),
            ..
        } if code == TWO_FACTOR_REQUIRED_CODE
    )
}

/// Whether `status` is one of the stable login second-factor failure codes.
pub(crate) fn is_login_second_factor_code(code: &str) -> bool {
    matches!(
        code,
        TWO_FACTOR_REQUIRED_CODE | TWO_FACTOR_INVALID_CODE | TWO_FACTOR_REPLAYED_CODE
    )
}

/// A stable error code carried by a client HTTP error, if any.
///
/// UI layers can use this to localize 2FA failures without parsing server messages.
pub fn http_error_code(error: &ClientError) -> Option<&str> {
    match error {
        ClientError::HttpStatus { code, .. } => code.as_deref(),
        _ => None,
    }
}

/// Map a login error body to the structured second-factor client error.
///
/// Returns `Some` only for HTTP 401 with one of the `two_factor_*` login codes. The
/// caller must not clear any existing session token for these failures.
pub(crate) fn second_factor_login_error(
    status: u16,
    body: Option<&[u8]>,
    secrets: &[&str],
) -> Option<ClientError> {
    if status != 401 {
        return None;
    }
    let body = body?;
    let (code, message) = parse_error_body(body, secrets);
    let code = code?;
    if !is_login_second_factor_code(&code) {
        return None;
    }
    Some(ClientError::HttpStatus {
        status,
        code: Some(code),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET: &str = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP";
    const RECOVERY: &str = "ABCD-EFGH-JKLM";

    fn setup_payload() -> Value {
        json!({
            "success": true,
            "data": {
                "secret": SECRET,
                "otpauthUri": format!("otpauth://totp/Chiron:ada?secret={SECRET}&issuer=Chiron"),
                "period": 30,
                "digits": 6,
                "algorithm": "SHA1"
            }
        })
    }

    fn recovery_payload() -> Value {
        json!({
            "success": true,
            "data": {
                "enabled": true,
                "recoveryCodes": [RECOVERY],
                "recoveryCodesLeft": 1
            }
        })
    }

    fn status_payload() -> Value {
        json!({
            "success": true,
            "data": {
                "enabled": false,
                "pending": false,
                "recoveryCodesLeft": 0,
                "enabledAt": null,
                "keyAvailable": true
            }
        })
    }

    #[test]
    fn dto_debug_never_exposes_setup_material_or_recovery_codes() {
        let setup = parse_setup(setup_payload()).expect("valid setup");
        let debug = format!("{setup:?}");
        assert!(!debug.contains(SECRET), "secret leaked: {debug}");
        assert!(!debug.contains("otpauth://"), "URI leaked: {debug}");
        assert!(debug.contains("<redacted>"));
        assert_eq!(setup.period, 30);
        assert_eq!(setup.digits, 6);

        let codes = parse_recovery_codes(recovery_payload()).expect("valid recovery codes");
        let debug = format!("{codes:?}");
        assert!(!debug.contains(RECOVERY), "recovery code leaked: {debug}");
        assert!(debug.contains("<redacted>"));
        assert_eq!(codes.codes(), [RECOVERY]);
        assert_eq!(codes.len(), 1);
        assert!(!codes.is_empty());
    }

    #[test]
    fn status_parser_accepts_envelope_and_bare_payload_and_rejects_defaults() {
        let status = parse_status(status_payload()).expect("valid status");
        assert!(!status.enabled);
        assert!(!status.pending);
        assert!(!status.has_recovery_codes());

        let bare = status_payload()["data"].clone();
        assert_eq!(parse_status(bare).expect("bare status"), status);

        let mut missing_enabled_at = status_payload();
        missing_enabled_at["data"]
            .as_object_mut()
            .expect("object")
            .remove("enabledAt");
        assert!(matches!(
            parse_status(missing_enabled_at),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut wrong_type = status_payload();
        wrong_type["data"]["enabled"] = json!("yes");
        assert!(matches!(
            parse_status(wrong_type),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut negative = status_payload();
        negative["data"]["recoveryCodesLeft"] = json!(-1);
        assert!(matches!(
            parse_status(negative),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut inconsistent = status_payload();
        inconsistent["data"]["recoveryCodesLeft"] = json!(3);
        assert!(matches!(
            parse_status(inconsistent),
            Err(ClientError::InvalidResponse(_))
        ));

        let success_false = json!({"success": false, "data": status_payload()["data"].clone()});
        assert!(matches!(
            parse_status(success_false),
            Err(ClientError::InvalidResponse(_))
        ));
    }

    #[test]
    fn setup_parser_rejects_missing_and_malformed_secret_material() {
        for field in ["secret", "otpauthUri", "period", "digits", "algorithm"] {
            let mut payload = setup_payload();
            payload["data"]
                .as_object_mut()
                .expect("object")
                .remove(field);
            assert!(
                matches!(parse_setup(payload), Err(ClientError::InvalidResponse(_))),
                "missing {field} must be rejected"
            );
        }
        for (field, value) in [
            ("secret", json!("")),
            ("secret", json!("has space")),
            ("otpauthUri", json!("https://example.test/otp")),
            ("period", json!(0)),
            ("digits", json!(5)),
            ("digits", json!(11)),
            ("algorithm", json!("")),
        ] {
            let mut payload = setup_payload();
            payload["data"][field] = value;
            assert!(
                matches!(parse_setup(payload), Err(ClientError::InvalidResponse(_))),
                "malformed {field} must be rejected"
            );
        }
    }

    #[test]
    fn recovery_parser_rejects_inactive_empty_and_ill_typed_responses() {
        let mut disabled = recovery_payload();
        disabled["data"]["enabled"] = json!(false);
        assert!(matches!(
            parse_recovery_codes(disabled),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut empty = recovery_payload();
        empty["data"]["recoveryCodes"] = json!([]);
        assert!(matches!(
            parse_recovery_codes(empty),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut blank = recovery_payload();
        blank["data"]["recoveryCodes"] = json!(["   "]);
        assert!(matches!(
            parse_recovery_codes(blank),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut missing = recovery_payload();
        missing["data"]
            .as_object_mut()
            .expect("object")
            .remove("recoveryCodes");
        assert!(matches!(
            parse_recovery_codes(missing),
            Err(ClientError::InvalidResponse(_))
        ));

        let mut wrong = recovery_payload();
        wrong["data"]["recoveryCodes"] = json!("ABCD-EFGH-JKLM");
        assert!(matches!(
            parse_recovery_codes(wrong),
            Err(ClientError::InvalidResponse(_))
        ));
    }

    #[test]
    fn bodies_are_documented_and_enable_rejects_non_six_digit_codes_locally() {
        assert_eq!(
            enable_body(" 123456 ").expect("valid code"),
            br#"{"code":"123456"}"#.to_vec()
        );
        for invalid in ["", "12345", "1234567", "12a456", "12 456"] {
            assert!(
                matches!(enable_body(invalid), Err(ClientError::Config(_))),
                "code {invalid:?} must be rejected"
            );
        }
        assert_eq!(
            password_confirm_body(Some("pass word")).expect("body"),
            br#"{"password":"pass word"}"#.to_vec()
        );
        assert_eq!(password_confirm_body(None).expect("body"), b"{}".to_vec());
    }

    #[test]
    fn login_challenge_mapping_only_matches_stable_two_factor_401_codes() {
        let body = |code: &str| {
            format!(
                r#"{{"success":false,"code":"{code}","message":"two-factor required for {RECOVERY}"}}"#
            )
        };
        let required = second_factor_login_error(
            401,
            Some(body("two_factor_required").as_bytes()),
            &[RECOVERY],
        )
        .expect("challenge");
        assert!(is_second_factor_required(&required));
        match &required {
            ClientError::HttpStatus {
                status,
                code,
                message,
            } => {
                assert_eq!(*status, 401);
                assert_eq!(code.as_deref(), Some("two_factor_required"));
                let message = message.as_deref().unwrap_or_default();
                assert!(!message.contains(RECOVERY), "secret leaked: {message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        for code in ["two_factor_invalid", "two_factor_replayed"] {
            let error = second_factor_login_error(401, Some(body(code).as_bytes()), &[RECOVERY])
                .expect("stable code");
            assert!(!is_second_factor_required(&error));
            assert_eq!(http_error_code(&error), Some(code));
        }
        assert!(
            second_factor_login_error(401, Some(body("unauthorized").as_bytes()), &[]).is_none()
        );
        assert!(
            second_factor_login_error(400, Some(body("two_factor_required").as_bytes()), &[])
                .is_none()
        );
        assert!(second_factor_login_error(401, None, &[]).is_none());
    }
}
