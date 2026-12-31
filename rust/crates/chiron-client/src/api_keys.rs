//! User API key management (`GET/POST /v1/api-keys`, `GET/DELETE /v1/api-keys/{id}`).
//!
//! The gateway scopes every operation to the signed-in user and tenant carried by the
//! interactive session token. API keys themselves cannot manage keys: presenting one to
//! these routes returns 403, so a 401 here means the session is gone (handled by the shared
//! transport error mapper, which clears the stored token). List, detail, and revocation
//! responses contain only masked metadata. The plaintext credential appears exactly once in
//! the create response as `key`; this module never logs, persists, or includes it in an
//! error, and [`CreatedApiKey`] redacts it from `Debug` output.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::protocol::{serialize_request_body, unwrap_envelope};

/// Scopes accepted by the gateway for user API keys, in canonical order.
pub const API_KEY_ALLOWED_SCOPES: [&str; 3] = ["chat:read", "chat:write", "tools:execute"];
/// Least-privilege scope selected by default when no scope is requested.
pub const API_KEY_DEFAULT_SCOPE: &str = "chat:read";
/// Maximum API key name length in Unicode characters (the gateway trims first).
pub const API_KEY_NAME_MAX_CHARS: usize = 128;

const API_KEY_PATHS: [&str; 2] = ["v1", "api-keys"];
const API_KEY_TOKEN_PREFIX: &str = "chiron_ak_";
const API_KEY_RANDOM_HEX_CHARS: usize = 64;
const API_KEY_DISPLAY_PREFIX_CHARS: usize = 16;
const API_KEY_DISPLAY_SUFFIX_CHARS: usize = 4;
const API_KEY_FIELDS: [&str; 10] = [
    "id",
    "name",
    "keyPrefix",
    "keySuffix",
    "maskedKey",
    "scopes",
    "createdAt",
    "lastUsedAt",
    "revokedAt",
    "revoked",
];

/// Masked metadata for one user API key.
///
/// The response never contains the plaintext key or its hash, and this type has no field for
/// either. All fields are required on the wire (nullable timestamps must still be present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKey {
    /// Opaque resource id.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Non-secret display prefix.
    pub key_prefix: String,
    /// Non-secret display suffix.
    pub key_suffix: String,
    /// Server-rendered masked key (`prefix...suffix`).
    pub masked_key: String,
    /// Granted scopes, a non-empty subset of [`API_KEY_ALLOWED_SCOPES`].
    pub scopes: Vec<String>,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last authenticated use in Unix milliseconds, or `None` if never used.
    pub last_used_at: Option<i64>,
    /// Revocation time in Unix milliseconds, or `None` if still active.
    pub revoked_at: Option<i64>,
    /// Whether the server has revoked this key.
    pub revoked: bool,
}

impl ApiKey {
    /// Whether the server reports this key as revoked.
    pub fn is_revoked(&self) -> bool {
        self.revoked
    }
}

/// Result of `POST /v1/api-keys`: masked metadata plus the one-time plaintext key.
///
/// The gateway returns `key` only in this response. Display it once, then drop it; do not
/// persist, cache, log, or put it in an error. `Debug` redacts the plaintext value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedApiKey {
    /// The freshly created key's masked metadata.
    #[serde(flatten)]
    pub api_key: ApiKey,
    /// One-time plaintext credential.
    pub key: String,
}

impl fmt::Debug for CreatedApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedApiKey")
            .field("api_key", &self.api_key)
            .field("key", &"<redacted>")
            .finish()
    }
}

fn api_key_url(config: &ClientConfig, id: Option<&str>) -> Url {
    match id {
        Some(id) => config.endpoint_url(&["v1", "api-keys", id]),
        None => config.endpoint_url(&API_KEY_PATHS),
    }
}

/// Endpoint URL for the signed-in user's API keys (`/v1/api-keys`).
pub(crate) fn api_keys_endpoint(config: &ClientConfig) -> Url {
    api_key_url(config, None)
}

/// Endpoint URL for one API key (`/v1/api-keys/{id}`, percent-encoded as one segment).
pub(crate) fn api_key_endpoint(config: &ClientConfig, id: &str) -> Url {
    api_key_url(config, Some(id))
}

/// Reject a blank API key id locally; other values are encoded and decided by the server.
pub(crate) fn ensure_api_key_id(id: &str) -> Result<(), ClientError> {
    if id.trim().is_empty() {
        return Err(ClientError::Config(
            "api key id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Normalize a key name to the gateway's trimmed 1..=128 character form.
pub(crate) fn normalize_api_key_name(raw: &str) -> Result<String, ClientError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ClientError::Config(
            "api key name must not be empty".to_owned(),
        ));
    }
    if name.chars().count() > API_KEY_NAME_MAX_CHARS {
        return Err(ClientError::Config(format!(
            "api key name must be at most {API_KEY_NAME_MAX_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

/// Validate scopes against the gateway whitelist, dedupe, and put them in canonical order.
pub(crate) fn normalize_api_key_scopes(scopes: &[String]) -> Result<Vec<String>, ClientError> {
    if scopes.is_empty()
        || scopes
            .iter()
            .any(|scope| !API_KEY_ALLOWED_SCOPES.contains(&scope.as_str()))
    {
        return Err(ClientError::Config(
            "api key scopes must be a non-empty subset of chat:read, chat:write, tools:execute"
                .to_owned(),
        ));
    }
    Ok(API_KEY_ALLOWED_SCOPES
        .iter()
        .filter(|allowed| scopes.iter().any(|scope| scope == **allowed))
        .map(|allowed| (*allowed).to_owned())
        .collect())
}

/// JSON body for `POST /v1/api-keys`: exactly `{"name":"...","scopes":[...]}`.
pub(crate) fn create_api_key_body(name: &str, scopes: &[String]) -> Result<Vec<u8>, ClientError> {
    let name = normalize_api_key_name(name)?;
    let scopes = normalize_api_key_scopes(scopes)?;
    #[derive(Serialize)]
    struct CreateApiKeyBody<'a> {
        name: &'a str,
        scopes: &'a [String],
    }
    serialize_request_body(&CreateApiKeyBody {
        name: &name,
        scopes: &scopes,
    })
}

fn invalid_api_key() -> ClientError {
    ClientError::InvalidResponse("api key response does not match the contract".to_owned())
}

fn invalid_created_api_key() -> ClientError {
    ClientError::InvalidResponse("created api key response does not match the contract".to_owned())
}

fn require_fields(object: &serde_json::Map<String, Value>, fields: &[&str]) -> bool {
    fields.iter().all(|field| object.contains_key(*field))
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn valid_display_prefix(prefix: &str) -> bool {
    prefix.len() == API_KEY_DISPLAY_PREFIX_CHARS
        && prefix.starts_with(API_KEY_TOKEN_PREFIX)
        && prefix[API_KEY_TOKEN_PREFIX.len()..]
            .bytes()
            .all(is_lower_hex)
}

fn valid_display_suffix(suffix: &str) -> bool {
    suffix.len() == API_KEY_DISPLAY_SUFFIX_CHARS && suffix.bytes().all(is_lower_hex)
}

fn valid_plaintext_key(key: &str) -> bool {
    key.len() == API_KEY_TOKEN_PREFIX.len() + API_KEY_RANDOM_HEX_CHARS
        && key.starts_with(API_KEY_TOKEN_PREFIX)
        && key[API_KEY_TOKEN_PREFIX.len()..].bytes().all(is_lower_hex)
}

fn validate_api_key(key: &ApiKey) -> Result<(), ClientError> {
    let name_trimmed = key.name.trim();
    if key.id.trim() != key.id
        || key.id.is_empty()
        || name_trimmed.is_empty()
        || name_trimmed.chars().count() > API_KEY_NAME_MAX_CHARS
        || !valid_display_prefix(&key.key_prefix)
        || !valid_display_suffix(&key.key_suffix)
        || key.masked_key != format!("{}...{}", key.key_prefix, key.key_suffix)
        || key.scopes.is_empty()
        || key
            .scopes
            .iter()
            .any(|scope| !API_KEY_ALLOWED_SCOPES.contains(&scope.as_str()))
        || key
            .scopes
            .iter()
            .enumerate()
            .any(|(index, scope)| key.scopes[..index].contains(scope))
        || key.created_at < 0
        || key.last_used_at.is_some_and(|used| used < key.created_at)
        || key
            .revoked_at
            .is_some_and(|revoked| revoked < key.created_at)
        || key.revoked != key.revoked_at.is_some()
    {
        return Err(invalid_api_key());
    }
    Ok(())
}

/// Parse one masked API key object (bare or inside the gateway success envelope).
pub(crate) fn parse_api_key(value: Value) -> Result<ApiKey, ClientError> {
    let payload = unwrap_envelope(value)?;
    let object = payload.as_object().ok_or_else(invalid_api_key)?;
    if !require_fields(object, &API_KEY_FIELDS) {
        return Err(invalid_api_key());
    }
    let key: ApiKey = serde_json::from_value(payload).map_err(|_| invalid_api_key())?;
    validate_api_key(&key)?;
    Ok(key)
}

/// Parse `GET /v1/api-keys`: a JSON array of masked metadata objects.
pub(crate) fn parse_api_key_list(value: Value) -> Result<Vec<ApiKey>, ClientError> {
    let payload = unwrap_envelope(value)?;
    let raw_keys = payload.as_array().ok_or_else(invalid_api_key)?;
    raw_keys
        .iter()
        .cloned()
        .map(parse_api_key)
        .collect::<Result<Vec<_>, _>>()
}

/// Parse `POST /v1/api-keys`: complete metadata plus the single plaintext `key`.
pub(crate) fn parse_created_api_key(value: Value) -> Result<CreatedApiKey, ClientError> {
    let payload = unwrap_envelope(value)?;
    let object = payload.as_object().ok_or_else(invalid_created_api_key)?;
    if !require_fields(object, &API_KEY_FIELDS) || !object.contains_key("key") {
        return Err(invalid_created_api_key());
    }
    let created: CreatedApiKey =
        serde_json::from_value(payload).map_err(|_| invalid_created_api_key())?;
    validate_api_key(&created.api_key).map_err(|_| invalid_created_api_key())?;
    if !valid_plaintext_key(&created.key)
        || created.api_key.key_prefix != created.key[..API_KEY_DISPLAY_PREFIX_CHARS]
        || created.api_key.key_suffix
            != created.key[created.key.len() - API_KEY_DISPLAY_SUFFIX_CHARS..]
    {
        return Err(invalid_created_api_key());
    }
    Ok(created)
}

/// Parse the `DELETE /v1/api-keys/{id}` receipt, which must confirm a revocation timestamp.
pub(crate) fn parse_revoked_api_key(value: Value) -> Result<ApiKey, ClientError> {
    let key = parse_api_key(value)?;
    if !key.revoked || key.revoked_at.is_none() {
        return Err(invalid_api_key());
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FULL_KEY: &str =
        "chiron_ak_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn metadata() -> Value {
        json!({
            "id": "ak_1",
            "name": "laptop",
            "keyPrefix": &FULL_KEY[..16],
            "keySuffix": &FULL_KEY[FULL_KEY.len() - 4..],
            "maskedKey": format!("{}...{}", &FULL_KEY[..16], &FULL_KEY[FULL_KEY.len() - 4..]),
            "scopes": ["chat:read"],
            "createdAt": 1_700_000_000_000_i64,
            "lastUsedAt": null,
            "revokedAt": null,
            "revoked": false
        })
    }

    #[test]
    fn metadata_parser_rejects_missing_nullable_fields_and_never_requires_a_hash() {
        let key = parse_api_key(metadata()).expect("valid metadata");
        assert_eq!(key.id, "ak_1");
        assert!(!key.is_revoked());
        let json = serde_json::to_string(&key).expect("serialize");
        assert!(!json.contains("keyHash"));
        assert!(!json.contains(FULL_KEY));

        for field in API_KEY_FIELDS {
            let mut missing = metadata();
            missing.as_object_mut().expect("object").remove(field);
            assert!(
                matches!(parse_api_key(missing), Err(ClientError::InvalidResponse(_))),
                "missing {field} must be rejected"
            );
        }
        let with_hash = {
            let mut value = metadata();
            value["keyHash"] = json!("a".repeat(64));
            value
        };
        let parsed = parse_api_key(with_hash).expect("unknown hash field is ignored");
        assert!(!format!("{parsed:?}").contains(&"a".repeat(64)));
    }

    #[test]
    fn metadata_validation_rejects_inconsistent_times_masks_scopes_and_revocation() {
        let invalid = [
            ("id", json!("")),
            ("name", json!("   ")),
            ("name", json!("n".repeat(129))),
            ("keyPrefix", json!("chiron_ak_zzzzzz")),
            ("keySuffix", json!("ZZZZ")),
            ("maskedKey", json!("wrong")),
            ("scopes", json!([])),
            ("scopes", json!(["admin:write"])),
            ("scopes", json!(["chat:read", "chat:read"])),
            ("createdAt", json!(-1)),
            ("lastUsedAt", json!(999)),
            ("revokedAt", json!(999)),
            ("revoked", json!(true)),
        ];
        for (field, value) in invalid {
            let mut payload = metadata();
            payload[field] = value;
            if field == "revoked" {
                payload["revokedAt"] = Value::Null;
            }
            if field == "revokedAt" {
                payload["revoked"] = json!(true);
            }
            assert!(
                matches!(parse_api_key(payload), Err(ClientError::InvalidResponse(_))),
                "invalid {field} must be rejected"
            );
        }
    }

    #[test]
    fn created_parser_requires_one_complete_key_matching_the_metadata() {
        let mut created = metadata_arr();
        assert_eq!(created["key"], json!(FULL_KEY));

        let parsed = parse_created_api_key(created.clone()).expect("valid created key");
        assert_eq!(parsed.key, FULL_KEY);
        let debug = format!("{parsed:?}");
        assert!(!debug.contains(FULL_KEY), "plaintext leaked: {debug}");
        assert!(debug.contains("<redacted>"));

        created.as_object_mut().expect("object").remove("key");
        assert!(matches!(
            parse_created_api_key(created),
            Err(ClientError::InvalidResponse(_))
        ));

        for (field, value) in [
            ("key", json!("")),
            ("key", json!("chiron_ak_short")),
            ("key", json!(FULL_KEY.to_uppercase())),
            ("key", json!("x".repeat(FULL_KEY.len()))),
            ("keyPrefix", json!("chiron_ak_ffffff")),
        ] {
            let mut payload = metadata_arr();
            payload[field] = value;
            assert!(
                matches!(
                    parse_created_api_key(payload),
                    Err(ClientError::InvalidResponse(_))
                ),
                "invalid {field} must be rejected"
            );
        }
    }

    #[test]
    fn list_and_revoke_parsers_return_only_metadata_and_require_a_revocation_receipt() {
        let list = parse_api_key_list(json!([])).expect("empty list");
        assert!(list.is_empty());
        let one = parse_api_key_list(json!([metadata()])).expect("one key");
        assert_eq!(one.len(), 1);
        assert!(
            parse_api_key_list(metadata()).is_err(),
            "object is not a list"
        );

        assert!(parse_revoked_api_key(metadata()).is_err());
        let mut revoked = metadata();
        revoked["revoked"] = json!(true);
        revoked["revokedAt"] = json!(1_700_000_000_500_i64);
        let receipt = parse_revoked_api_key(revoked).expect("revocation receipt");
        assert!(receipt.is_revoked());
    }

    #[test]
    fn request_validation_normalizes_names_and_scopes_without_secret_text() {
        let body = create_api_key_body(
            "  laptop  ",
            &[
                "chat:write".to_owned(),
                "chat:read".to_owned(),
                "chat:read".to_owned(),
            ],
        )
        .expect("valid body");
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(
            value,
            json!({"name": "laptop", "scopes": ["chat:read", "chat:write"]})
        );

        for name in ["", "   ", &"n".repeat(129)] {
            assert!(matches!(
                normalize_api_key_name(name),
                Err(ClientError::Config(_))
            ));
        }
        for scopes in [
            vec![],
            vec!["admin:write".to_owned()],
            vec!["chat:read".to_owned(), "unknown".to_owned()],
        ] {
            assert!(
                matches!(
                    normalize_api_key_scopes(&scopes),
                    Err(ClientError::Config(_))
                ),
                "{scopes:?}"
            );
        }
    }

    fn metadata_arr() -> Value {
        let mut value = metadata();
        value["key"] = json!(FULL_KEY);
        value
    }
}
