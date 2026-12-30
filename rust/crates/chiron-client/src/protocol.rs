//! Wire protocol shared by the native and browser transports.
//!
//! Everything here is transport-agnostic and compiled for every target: auth state, request
//! planning (endpoints and JSON bodies), envelope unwrapping, session DTO conversion,
//! error redaction, and RFC 3339 parsing. Platform transports only move bytes and map
//! runtime errors; they never parse gateway payloads on their own.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chiron_contract::{
    AuthSessionRequest, AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::client::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, DEFAULT_LANGUAGE, DEFAULT_THEME, MessageListResponse,
    MessageSummary, MessageToolCall, TurnResult, UserPreferences,
};
use crate::config::ClientConfig;
use crate::error::ClientError;

/// Path of the auth session endpoint.
pub(crate) const AUTH_SESSION_PATH: [&str; 3] = ["v1", "auth", "session"];
/// Path of the session collection endpoint.
pub(crate) const SESSIONS_PATH: [&str; 2] = ["v1", "sessions"];
/// Path of the current-user preferences endpoint.
pub(crate) const PREFERENCES_PATH: [&str; 2] = ["v1", "preferences"];
/// Path of the SSE endpoint.
pub(crate) const EVENTS_PATH: [&str; 2] = ["v1", "events"];
/// MIME type required for an SSE response.
pub(crate) const EVENT_STREAM_MIME: &str = "text/event-stream";
/// Header used to resume an SSE stream after a clean EOF.
pub(crate) const LAST_EVENT_ID_HEADER: &str = "last-event-id";
const MAX_SERVER_MESSAGE_CHARS: usize = 240;
const MAX_ERROR_CODE_CHARS: usize = 64;
const REDACTED: &str = "[REDACTED]";
/// Lower-case prefixes of well-known credential formats, plus the gateway's own tokens.
const TOKEN_PREFIXES: [&str; 15] = [
    "chiron_",
    "sk-",
    "pk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "akia",
    "asia",
];

/// A session token. `Debug` never reveals its value.
#[derive(Clone)]
pub(crate) struct Token(String);

impl Token {
    /// Wrap an already validated token.
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    /// A token must be non-empty visible ASCII: it is placed in an HTTP header value.
    pub(crate) fn is_valid(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
    }

    /// The raw token value, for the `Authorization` header only.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// The `Authorization` header value that carries this token.
    pub(crate) fn bearer_value(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Session token storage shared by clones of a client, on every target.
#[derive(Clone, Default)]
pub(crate) struct AuthState {
    token: Arc<RwLock<Option<Token>>>,
}

impl AuthState {
    /// An empty auth state (no token held).
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Option<Token>> {
        self.token.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<Token>> {
        self.token.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clone the currently held token, if any.
    pub(crate) fn token(&self) -> Option<Token> {
        self.read().clone()
    }

    /// Replace the held token.
    pub(crate) fn set(&self, token: Token) {
        *self.write() = Some(token);
    }

    /// Remove and return the held token.
    pub(crate) fn take(&self) -> Option<Token> {
        self.write().take()
    }

    /// Drop the stored token only if it is still the token a failed request used.
    pub(crate) fn clear_if(&self, used: &Token) {
        let mut guard = self.write();
        if guard.as_ref().is_some_and(|current| current.0 == used.0) {
            *guard = None;
        }
    }

    /// Whether a token is currently held (local check only).
    pub(crate) fn is_authenticated(&self) -> bool {
        self.read().is_some()
    }

    /// Store the token issued by a successful login/bootstrap and return the user.
    ///
    /// An empty token is rejected without changing the held token.
    pub(crate) fn store_issued_token(
        &self,
        token: String,
        user: AuthUser,
    ) -> Result<AuthUser, ClientError> {
        if token.is_empty() {
            return Err(ClientError::InvalidResponse(
                "auth response is missing a token".to_owned(),
            ));
        }
        self.set(Token::new(token));
        Ok(user)
    }

    /// Map a non-success HTTP status and its bounded error body to [`ClientError`].
    ///
    /// A 401 clears the token only when it is the token the request used, so a rejected
    /// login or a stale concurrent request never discards a newer session. Only redacted,
    /// truncated error text and a sanitized code leave this function.
    pub(crate) fn map_http_error(
        &self,
        status: u16,
        body: Option<&[u8]>,
        used_token: Option<&Token>,
        extra_secrets: &[&str],
    ) -> ClientError {
        let current = self.token();
        let mut secrets: Vec<&str> = Vec::new();
        if let Some(token) = current.as_ref() {
            secrets.push(token.as_str());
        }
        if let Some(token) = used_token
            && !secrets.contains(&token.as_str())
        {
            secrets.push(token.as_str());
        }
        secrets.extend_from_slice(extra_secrets);

        let (code, message) = match body {
            Some(body) => parse_error_body(body, &secrets),
            None => (None, None),
        };

        if status == 401 {
            if let Some(token) = used_token {
                self.clear_if(token);
            }
            return ClientError::Unauthenticated(
                message.unwrap_or_else(|| "authentication required".to_owned()),
            );
        }
        ClientError::HttpStatus {
            status,
            code,
            message,
        }
    }
}

/// How a request obtains its bearer token.
#[derive(Clone, Copy)]
pub(crate) enum RequestAuth<'a> {
    /// Send no `Authorization` header (login and local bootstrap).
    None,
    /// Use the token currently held by the client, failing locally if there is none.
    Stored,
    /// Use a specific token (logout, after taking it out of the shared state).
    Token(&'a Token),
}

impl RequestAuth<'_> {
    /// Resolve this request's auth mode against the shared token state.
    pub(crate) fn resolve(self, auth: &AuthState) -> Result<Option<Token>, ClientError> {
        match self {
            Self::None => Ok(None),
            Self::Stored => match auth.token() {
                Some(token) => Ok(Some(token)),
                None => Err(ClientError::Unauthenticated(
                    "no session token is held".to_owned(),
                )),
            },
            Self::Token(token) => Ok(Some(token.clone())),
        }
    }
}

/// Endpoint URL for auth session operations (`/v1/auth/session`).
pub(crate) fn auth_endpoint(config: &ClientConfig) -> Url {
    config.endpoint(&AUTH_SESSION_PATH)
}

/// Endpoint URL for the session collection (`/v1/sessions`).
pub(crate) fn sessions_endpoint(config: &ClientConfig) -> Url {
    config.endpoint(&SESSIONS_PATH)
}

/// Endpoint URL for one session (`/v1/sessions/{id}`, id percent-encoded).
pub(crate) fn session_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint(&["v1", "sessions", id])
}

/// Endpoint URL for the current user's preferences (`/v1/preferences`).
pub(crate) fn preferences_endpoint(config: &ClientConfig) -> Url {
    config.endpoint(&PREFERENCES_PATH)
}

/// Endpoint URL for a session's messages (`/v1/sessions/{id}/messages`, id percent-encoded).
pub(crate) fn messages_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint(&["v1", "sessions", session_id, "messages"])
}

/// Endpoint URL for starting a turn (`/v1/sessions/{id}/turns`, id percent-encoded).
pub(crate) fn turns_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint(&["v1", "sessions", session_id, "turns"])
}

/// Endpoint URL for a paginated session list (`/v1/sessions?limit=&offset=`).
pub(crate) fn sessions_page_endpoint(config: &ClientConfig, limit: u32, offset: u32) -> Url {
    let mut url = config.endpoint(&SESSIONS_PATH);
    url.query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("offset", &offset.to_string());
    url
}

/// Endpoint URL for the SSE stream (`/v1/events`).
pub(crate) fn events_endpoint(config: &ClientConfig) -> Url {
    config.endpoint(&EVENTS_PATH)
}

/// Endpoint URL for one session's SSE stream (`/v1/events?session_id=<encoded>`).
///
/// The session id is appended with `query_pairs_mut`, which percent-encodes it as a single
/// query value; it can neither add path segments nor inject extra query parameters.
pub(crate) fn events_for_session_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    let mut url = events_endpoint(config);
    url.query_pairs_mut().append_pair("session_id", session_id);
    url
}

/// Serialize a request body to JSON, mapping failures to [`ClientError::Config`].
pub(crate) fn serialize_request_body<T: Serialize + ?Sized>(
    body: &T,
) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(body)
        .map_err(|error| ClientError::Config(format!("failed to serialize request body: {error}")))
}

/// JSON body for local owner bootstrap (`{"mode":"local"}`).
pub(crate) fn bootstrap_local_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&AuthSessionRequest::local())
}

/// JSON body for password login (the contract `email` field carries the identifier).
pub(crate) fn password_login_body(
    identifier: &str,
    password: &str,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&AuthSessionRequest::password(Some(identifier), password))
}

/// JSON body for session creation.
pub(crate) fn create_session_body(request: &CreateSessionRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// Body of `PATCH /v1/sessions/{id}`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct RenameSessionBody<'a> {
    title: &'a str,
}

/// JSON body for renaming a session (`{"title":"..."}`).
pub(crate) fn rename_session_body(title: &str) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&RenameSessionBody { title })
}

/// Body of `PUT /v1/preferences`; the gateway rejects unknown or missing fields.
#[derive(Serialize)]
struct SavePreferencesBody<'a> {
    theme: &'a str,
    language: &'a str,
}

/// JSON body for saving preferences (`{"theme":"...","language":"..."}`).
pub(crate) fn save_preferences_body(preferences: &UserPreferences) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&SavePreferencesBody {
        theme: &preferences.theme,
        language: &preferences.language,
    })
}

/// Body of `POST /v1/sessions/{id}/messages`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct SendMessageBody<'a> {
    content: &'a str,
}

/// JSON body for appending a user message (`{"content":"..."}`).
pub(crate) fn send_message_body(content: &str) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&SendMessageBody { content })
}

/// Body of `POST /v1/sessions/{id}/turns`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct RunTurnBody {}

/// JSON body for starting a turn (`{}`).
pub(crate) fn run_turn_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&RunTurnBody {})
}

/// Endpoint URL for cancelling a session's running turn
/// (`/v1/sessions/{id}/cancel`, id percent-encoded).
pub(crate) fn cancel_turn_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint(&["v1", "sessions", session_id, "cancel"])
}

/// Endpoint URL for answering a tool approval
/// (`/v1/sessions/{id}/approvals/{tool_call_id}`, both ids percent-encoded as one segment).
pub(crate) fn approval_endpoint(
    config: &ClientConfig,
    session_id: &str,
    tool_call_id: &str,
) -> Url {
    config.endpoint(&["v1", "sessions", session_id, "approvals", tool_call_id])
}

/// Body of `POST /v1/sessions/{id}/cancel`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct CancelTurnBody {}

/// JSON body for cancelling a running turn (`{}`).
pub(crate) fn cancel_turn_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&CancelTurnBody {})
}

/// Approval decisions accepted locally before the request is sent to the gateway.
pub(crate) const APPROVAL_DECISIONS: [&str; 3] = ["approve", "reject", "edit"];

/// Validate an approval decision against the three values the gateway accepts.
///
/// Invalid input is a local request-construction error ([`ClientError::Config`]) and no
/// request is sent; the gateway still validates the decision and every other field.
pub(crate) fn validate_approval_decision(decision: &str) -> Result<(), ClientError> {
    if APPROVAL_DECISIONS.contains(&decision) {
        Ok(())
    } else {
        Err(ClientError::Config(
            "approval decision must be one of `approve`, `reject`, or `edit`".to_owned(),
        ))
    }
}

/// Body of `POST /v1/sessions/{id}/approvals/{tool_call_id}`.
///
/// `arguments` and `reason` are omitted entirely when absent; a present value is serialized
/// unchanged (including an explicit JSON `null`).
#[derive(Serialize)]
struct RespondApprovalBody<'a> {
    decision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// JSON body for answering a tool approval (`{"decision":...}` plus optional fields).
///
/// The decision is validated locally; `arguments` and `reason` are only serialized when
/// they are `Some`, and `arguments` is preserved verbatim.
pub(crate) fn respond_approval_body(
    decision: &str,
    arguments: Option<&Value>,
    reason: Option<&str>,
) -> Result<Vec<u8>, ClientError> {
    validate_approval_decision(decision)?;
    serialize_request_body(&RespondApprovalBody {
        decision,
        arguments,
        reason,
    })
}

/// Decode a gateway JSON body without echoing its contents on failure.
pub(crate) fn parse_json_body(bytes: &[u8]) -> Result<Value, ClientError> {
    serde_json::from_slice(bytes)
        .map_err(|_| ClientError::InvalidResponse("response body is not valid JSON".to_owned()))
}

/// Whether `value` can be placed verbatim in an HTTP header value.
///
/// Accepts visible ASCII and horizontal tab, matching the native `HeaderValue` parser for
/// the header values the client generates itself.
pub(crate) fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (0x20..=0x7E).contains(&byte))
}

/// Validate an SSE event id before it is sent back as `Last-Event-ID`.
pub(crate) fn validate_last_event_id(value: &str) -> Result<(), ClientError> {
    if is_valid_header_value(value) {
        Ok(())
    } else {
        Err(ClientError::InvalidResponse(
            "event id cannot be sent as a Last-Event-ID header".to_owned(),
        ))
    }
}

/// Extract and sanitize `code` / `message` from a gateway error body.
///
/// Non-JSON bodies, and JSON error bodies whose message is not a string, contribute nothing.
pub(crate) fn parse_error_body(body: &[u8], secrets: &[&str]) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return (None, None);
    };
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .map(|raw| sanitize_error_code(raw, secrets))
        .filter(|code| !code.is_empty());
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .map(|raw| sanitize_server_message(raw, secrets))
        .filter(|message| !message.is_empty());
    (code, message)
}

fn sanitize_error_code(raw: &str, secrets: &[&str]) -> String {
    let redacted = sanitize_server_message(raw, secrets);
    redacted
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(MAX_ERROR_CODE_CHARS)
        .collect()
}

/// Redact known secrets and token-like substrings, collapse whitespace, and truncate.
///
/// Used for server-provided error text and transport messages. The result is bounded to
/// [`MAX_SERVER_MESSAGE_CHARS`] characters plus an ellipsis when truncation happened.
pub(crate) fn sanitize_server_message(raw: &str, secrets: &[&str]) -> String {
    let mut text = raw.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, REDACTED);
        }
    }
    let text = redact_token_patterns(&text);
    let text = redact_sensitive_values(&text);

    let mut cleaned = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                cleaned.push(' ');
                pending_space = false;
            }
            cleaned.push(ch);
        }
    }

    if cleaned.chars().count() > MAX_SERVER_MESSAGE_CHARS {
        let mut truncated: String = cleaned.chars().take(MAX_SERVER_MESSAGE_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        cleaned
    }
}

/// Replace token-like runs (`chiron_…`, `sk-…`, `Bearer …`, long digit-bearing runs).
fn redact_token_patterns(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if starts_with_ignore_ascii_case(&bytes[index..], b"bearer")
            && (index == 0 || !is_token_char(bytes[index - 1]))
        {
            let mut cursor = index + b"bearer".len();
            if cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                let token_start = cursor;
                while cursor < bytes.len()
                    && !bytes[cursor].is_ascii_whitespace()
                    && !matches!(
                        bytes[cursor],
                        b',' | b';' | b'"' | b'\'' | b')' | b']' | b'}'
                    )
                {
                    cursor += 1;
                }
                if cursor > token_start {
                    output.push_str(REDACTED);
                    index = cursor;
                    continue;
                }
            }
        }
        if is_token_char(bytes[index]) {
            let start = index;
            let mut end = index;
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            let run = &text[start..end];
            if should_redact_run(run) {
                output.push_str(REDACTED);
            } else {
                output.push_str(run);
            }
            index = end;
            continue;
        }
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

fn should_redact_run(run: &str) -> bool {
    let lower = run.to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|prefix| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() >= 4)
    }) {
        return true;
    }
    if lower.starts_with("eyj") {
        return run.len() >= 16;
    }
    run.len() >= 24 && run.bytes().any(|byte| byte.is_ascii_digit())
}

/// Redact the value of `key=value` / `key: value` pairs whose key looks sensitive.
///
/// This catches short secrets that do not match a token prefix or a long random run, for
/// example `api_key=abc123` or `"client_secret": "s3cr3t"`. Authorization headers are
/// redacted to the end of the line because their value may contain spaces (`Basic …`).
fn redact_sensitive_values(text: &str) -> String {
    const SENSITIVE_KEYS: [&str; 18] = [
        "proxy-authorization",
        "authorization",
        "client_secret",
        "client-secret",
        "access_token",
        "access-token",
        "refresh_token",
        "refresh-token",
        "private_key",
        "private-key",
        "passphrase",
        "api_key",
        "api-key",
        "apikey",
        "password",
        "passwd",
        "secret",
        "token",
    ];

    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    'scan: while index < bytes.len() {
        for key in SENSITIVE_KEYS {
            let key_bytes = key.as_bytes();
            if !starts_with_ignore_ascii_case(&bytes[index..], key_bytes) {
                continue;
            }
            if index > 0 && is_key_run_byte(bytes[index - 1]) {
                continue;
            }
            let after_key = index + key_bytes.len();
            if after_key < bytes.len() && is_key_run_byte(bytes[after_key]) {
                continue;
            }
            let mut cursor = after_key;
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            // A quoted key such as `"token": "…"` has its closing quote before the separator.
            if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
                cursor += 1;
                while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                    cursor += 1;
                }
            }
            if cursor >= bytes.len() || !matches!(bytes[cursor], b'=' | b':') {
                continue;
            }
            let separator = cursor;
            output.push_str(&text[index..=separator]);
            index = separator + 1;
            if key.contains("authorization") {
                while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                    index += 1;
                }
                output.push_str(REDACTED);
                continue 'scan;
            }
            while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
                output.push(' ');
                index += 1;
            }
            let quote = if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                output.push(quote as char);
                index += 1;
                Some(quote)
            } else {
                None
            };
            let value_start = index;
            while index < bytes.len() {
                let byte = bytes[index];
                if let Some(quote) = quote {
                    if byte == quote {
                        break;
                    }
                } else if byte.is_ascii_whitespace()
                    || matches!(byte, b'&' | b',' | b';' | b'"' | b'\'' | b'<' | b'>')
                {
                    break;
                }
                index += 1;
            }
            if index > value_start {
                output.push_str(REDACTED);
            }
            if let Some(quote) = quote
                && index < bytes.len()
                && bytes[index] == quote
            {
                output.push(quote as char);
                index += 1;
            }
            continue 'scan;
        }
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

fn is_key_run_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The fields an auth payload must have after envelope removal.
#[derive(Deserialize)]
struct AuthPayload {
    #[serde(default)]
    token: String,
    user: AuthUser,
}

/// A session record in either the gateway's snake_case/RFC 3339 shape or the contract's
/// camelCase/millisecond shape.
#[derive(Deserialize)]
struct WireSession {
    id: String,
    title: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, rename = "created_at", alias = "createdAt")]
    created_at: Option<WireTimestamp>,
    #[serde(default, rename = "updated_at", alias = "updatedAt")]
    updated_at: Option<WireTimestamp>,
}

/// A timestamp that is either Unix milliseconds (contract) or an RFC 3339 string (gateway).
#[derive(Deserialize)]
#[serde(untagged)]
enum WireTimestamp {
    Millis(i64),
    Text(String),
}

impl WireSession {
    fn into_summary(self) -> Result<SessionSummary, ClientError> {
        Ok(SessionSummary {
            id: self.id,
            title: self.title,
            model: self.model,
            created_at: wire_timestamp_to_millis(self.created_at, "session")?,
            updated_at: wire_timestamp_to_millis(self.updated_at, "session")?,
        })
    }
}

fn wire_timestamp_to_millis(
    value: Option<WireTimestamp>,
    record: &str,
) -> Result<i64, ClientError> {
    match value {
        None => Ok(0),
        Some(WireTimestamp::Millis(millis)) => Ok(millis),
        Some(WireTimestamp::Text(text)) => parse_rfc3339_millis(&text).ok_or_else(|| {
            ClientError::InvalidResponse(format!(
                "{record} timestamp is not a valid RFC 3339 instant"
            ))
        }),
    }
}

/// A message record in either the gateway's snake_case/RFC 3339 shape or the contract's
/// camelCase/millisecond shape.
#[derive(Deserialize)]
struct WireMessage {
    id: String,
    #[serde(rename = "session_id", alias = "sessionId")]
    session_id: String,
    seq: i64,
    role: String,
    content: String,
    #[serde(default, rename = "created_at", alias = "createdAt")]
    created_at: Option<WireTimestamp>,
    #[serde(default, rename = "tool_calls", alias = "toolCalls")]
    tool_calls: Vec<WireMessageToolCall>,
    #[serde(default, rename = "tool_call_id", alias = "toolCallId")]
    tool_call_id: Option<String>,
    #[serde(default, rename = "is_error", alias = "isError")]
    is_error: Option<bool>,
}

/// One historical tool call in either wire naming convention. Its fields have the same
/// spelling in snake_case and camelCase.
#[derive(Deserialize)]
struct WireMessageToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl WireMessage {
    fn into_summary(self) -> Result<MessageSummary, ClientError> {
        Ok(MessageSummary {
            id: self.id,
            session_id: self.session_id,
            seq: self.seq,
            role: self.role,
            content: self.content,
            created_at: wire_timestamp_to_millis(self.created_at, "message")?,
            tool_calls: self
                .tool_calls
                .into_iter()
                .map(|call| MessageToolCall {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                })
                .collect(),
            tool_call_id: self.tool_call_id,
            is_error: self.is_error,
        })
    }
}

/// A message page in either the gateway's `items` shape or the contract's `messages` shape.
#[derive(Deserialize)]
struct WireMessagePage {
    #[serde(alias = "messages")]
    items: Vec<WireMessage>,
    #[serde(default)]
    total: Option<u64>,
}

/// The current gateway's paginated session list (`items` / `total`).
#[derive(Deserialize)]
struct GatewaySessionPage {
    items: Vec<WireSession>,
    #[serde(default)]
    total: Option<u64>,
}

/// The contract-shaped session list (`sessions` / `total` / `nextCursor`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContractSessionPage {
    sessions: Vec<WireSession>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    next_cursor: Option<String>,
}

fn invalid_auth() -> ClientError {
    ClientError::InvalidResponse("auth response does not match the contract".to_owned())
}

fn invalid_session() -> ClientError {
    ClientError::InvalidResponse("session response does not match the contract".to_owned())
}

fn invalid_session_list() -> ClientError {
    ClientError::InvalidResponse("session list response does not match the contract".to_owned())
}

fn invalid_preferences() -> ClientError {
    ClientError::InvalidResponse("preferences response does not match the contract".to_owned())
}

fn invalid_message() -> ClientError {
    ClientError::InvalidResponse("message response does not match the contract".to_owned())
}

fn invalid_message_list() -> ClientError {
    ClientError::InvalidResponse("message list response does not match the contract".to_owned())
}

fn invalid_turn() -> ClientError {
    ClientError::InvalidResponse("turn response does not match the contract".to_owned())
}

/// Remove the optional gateway `{ "success": true, "data": ... }` envelope.
fn unwrap_envelope(value: Value) -> Result<Value, ClientError> {
    match value.get("success").and_then(Value::as_bool) {
        Some(true) => value.get("data").cloned().ok_or_else(|| {
            ClientError::InvalidResponse("gateway success envelope is missing `data`".to_owned())
        }),
        Some(false) => Err(ClientError::InvalidResponse(
            "gateway reported `success: false` with a success HTTP status".to_owned(),
        )),
        None => Ok(value),
    }
}

/// Parse an auth payload into its issued token (possibly empty) and user.
pub(crate) fn parse_auth_payload(value: Value) -> Result<(String, AuthUser), ClientError> {
    let payload = unwrap_envelope(value)?;
    let auth: AuthPayload = serde_json::from_value(payload).map_err(|_| invalid_auth())?;
    if !auth.token.is_empty() && !Token::is_valid(&auth.token) {
        return Err(ClientError::InvalidResponse(
            "auth response contains an invalid token".to_owned(),
        ));
    }
    Ok((auth.token, auth.user))
}

/// Parse one session payload, in either gateway or contract shape.
pub(crate) fn parse_session(value: Value) -> Result<SessionSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireSession = serde_json::from_value(payload).map_err(|_| invalid_session())?;
    wire.into_summary()
}

/// Parse either the gateway's `items` page or the contract's `sessions` page.
pub(crate) fn parse_session_list(value: Value) -> Result<SessionListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let Some(object) = payload.as_object() else {
        return Err(invalid_session_list());
    };
    if object.contains_key("items") {
        let page: GatewaySessionPage =
            serde_json::from_value(payload).map_err(|_| invalid_session_list())?;
        let sessions = page
            .items
            .into_iter()
            .map(WireSession::into_summary)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SessionListResponse {
            sessions,
            total: page.total,
            next_cursor: None,
        })
    } else if object.contains_key("sessions") {
        let page: ContractSessionPage =
            serde_json::from_value(payload).map_err(|_| invalid_session_list())?;
        let sessions = page
            .sessions
            .into_iter()
            .map(WireSession::into_summary)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SessionListResponse {
            sessions,
            total: page.total,
            next_cursor: page.next_cursor,
        })
    } else {
        Err(invalid_session_list())
    }
}

/// Preferences wire shape; both fields are optional so missing data falls back to defaults.
#[derive(Deserialize)]
struct WirePreferences {
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    language: Option<String>,
}

/// Parse a preferences payload from the gateway envelope or a bare camelCase object.
///
/// Missing fields, wrong value strings, and values the client does not know fall back to the
/// safe defaults ([`DEFAULT_THEME`] / [`DEFAULT_LANGUAGE`]) rather than being handed to the
/// UI. A payload that is not a JSON object, or has a non-string field, is an invalid response.
pub(crate) fn parse_preferences(value: Value) -> Result<UserPreferences, ClientError> {
    let payload = unwrap_envelope(value)?;
    if !payload.is_object() {
        return Err(invalid_preferences());
    }
    let wire: WirePreferences =
        serde_json::from_value(payload).map_err(|_| invalid_preferences())?;
    let theme = wire
        .theme
        .filter(|theme| AVAILABLE_THEMES.contains(&theme.as_str()))
        .unwrap_or_else(|| DEFAULT_THEME.to_owned());
    let language = wire
        .language
        .filter(|language| AVAILABLE_LANGUAGES.contains(&language.as_str()))
        .unwrap_or_else(|| DEFAULT_LANGUAGE.to_owned());
    Ok(UserPreferences { theme, language })
}

/// Parse one message payload, in either gateway or contract shape.
pub(crate) fn parse_message(value: Value) -> Result<MessageSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireMessage = serde_json::from_value(payload).map_err(|_| invalid_message())?;
    wire.into_summary()
}

/// Parse a message page from the gateway's `items` shape or the contract's `messages` shape.
pub(crate) fn parse_message_list(value: Value) -> Result<MessageListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let Some(object) = payload.as_object() else {
        return Err(invalid_message_list());
    };
    if !object.contains_key("items") && !object.contains_key("messages") {
        return Err(invalid_message_list());
    }
    let page: WireMessagePage =
        serde_json::from_value(payload).map_err(|_| invalid_message_list())?;
    let messages = page
        .items
        .into_iter()
        .map(WireMessage::into_summary)
        .collect::<Result<Vec<_>, _>>()?;
    let total = match page.total {
        Some(total) => usize::try_from(total).map_err(|_| invalid_message_list())?,
        None => messages.len(),
    };
    Ok(MessageListResponse { messages, total })
}

/// A turn record returned by `POST /v1/sessions/{id}/turns`.
///
/// The gateway sends snake_case fields and RFC 3339 message timestamps; camelCase aliases
/// let the client also read its own serialized [`TurnResult`] as a bare payload.
#[derive(Deserialize)]
struct WireTurn {
    #[serde(rename = "turn_id", alias = "turnId")]
    turn_id: String,
    status: String,
    #[serde(default)]
    messages: Vec<WireMessage>,
    #[serde(default, rename = "input_tokens", alias = "inputTokens")]
    input_tokens: u64,
    #[serde(default, rename = "output_tokens", alias = "outputTokens")]
    output_tokens: u64,
    #[serde(default)]
    error: Option<String>,
}

/// Parse a turn result from the gateway envelope or a bare camelCase payload.
///
/// Only the three terminal statuses (`completed`, `failed`, `cancelled`) are accepted.
/// Failure detail is redacted with the same token-pattern sanitizer as gateway error
/// messages; an empty detail is treated as absent.
pub(crate) fn parse_turn_result(value: Value) -> Result<TurnResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireTurn = serde_json::from_value(payload).map_err(|_| invalid_turn())?;
    if !matches!(wire.status.as_str(), "completed" | "failed" | "cancelled") {
        return Err(invalid_turn());
    }
    let messages = wire
        .messages
        .into_iter()
        .map(WireMessage::into_summary)
        .collect::<Result<Vec<_>, _>>()?;
    let error = wire
        .error
        .map(|raw| sanitize_server_message(&raw, &[]))
        .filter(|message| !message.is_empty());
    Ok(TurnResult {
        turn_id: wire.turn_id,
        status: wire.status,
        messages,
        input_tokens: wire.input_tokens,
        output_tokens: wire.output_tokens,
        error,
    })
}

/// Parse an RFC 3339 instant with second or up to nanosecond fractional precision.
///
/// Accepts `Z`/`z` or a numeric offset (`+HH:MM` / `-HH:MM`). Fractional seconds beyond
/// milliseconds are truncated. Returns Unix milliseconds.
fn parse_rfc3339_millis(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_digits_i64(raw.get(0..4)?)?;
    let month = parse_digits_u32(raw.get(5..7)?)?;
    let day = parse_digits_u32(raw.get(8..10)?)?;
    let hour = parse_digits_u32(raw.get(11..13)?)?;
    let minute = parse_digits_u32(raw.get(14..16)?)?;
    let second = parse_digits_u32(raw.get(17..19)?)?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &raw[19..];
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut scale = 100i64;
        for byte in fraction[..digits].bytes().take(3) {
            millis += i64::from(byte - b'0') * scale;
            scale /= 10;
        }
        rest = &fraction[digits..];
    }

    let offset_seconds = if rest.eq_ignore_ascii_case("Z") {
        0i64
    } else {
        let offset = rest.as_bytes();
        if offset.len() != 6 || !matches!(offset[0], b'+' | b'-') || offset[3] != b':' {
            return None;
        }
        let hours = parse_digits_u32(rest.get(1..3)?)?;
        let minutes = parse_digits_u32(rest.get(4..6)?)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        let magnitude = i64::from(hours) * 3600 + i64::from(minutes) * 60;
        if offset[0] == b'-' {
            -magnitude
        } else {
            magnitude
        }
    };

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_seconds)?;
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn parse_digits_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn parse_digits_i64(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = i64::from(month) - 3;
    let shifted_month = if month_index < 0 {
        month_index + 12
    } else {
        month_index
    };
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_json() -> Value {
        serde_json::json!({
            "id": "usr_1",
            "email": "alice@example.com",
            "name": "Alice",
            "role": "member",
            "tenant_id": 1,
            "password_set": true,
            "must_change_password": false
        })
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = Token::new("chiron_super_secret_value".to_owned());
        let debug = format!("{token:?}");
        assert!(!debug.contains("chiron_super_secret_value"));
        assert_eq!(debug, REDACTED);
        assert!(Token::is_valid("chiron_abc-123"));
        assert!(!Token::is_valid(""));
        assert!(!Token::is_valid("has space"));
        assert!(!Token::is_valid("line\nbreak"));
        assert_eq!(token.bearer_value(), "Bearer chiron_super_secret_value");
    }

    #[test]
    fn sanitizes_server_messages() {
        let secret = "chiron_supersecret_0123456789";
        let message = format!(
            " failed with token {secret}, Bearer abc.def-123, sk-live-ABCDEF0123456789, password=hunter2-secret\nnext\tline "
        );
        let sanitized = sanitize_server_message(&message, &["hunter2-secret"]);
        for leaked in [
            secret,
            "abc.def-123",
            "sk-live-ABCDEF0123456789",
            "hunter2-secret",
            "\n",
            "\t",
        ] {
            assert!(
                !sanitized.contains(leaked),
                "leaked {leaked:?}: {sanitized}"
            );
        }
        assert!(sanitized.contains(REDACTED));
        assert!(sanitized.starts_with("failed with token"));
        assert!(sanitized.contains("password=[REDACTED]"));
        assert!(!sanitized.contains("  "));
    }

    #[test]
    fn sanitizes_long_runs_and_truncates() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let sanitized = sanitize_server_message(&format!("id {hex} done"), &[]);
        assert!(!sanitized.contains(hex));
        assert!(sanitized.contains(REDACTED));

        let long = "x".repeat(MAX_SERVER_MESSAGE_CHARS + 50);
        let sanitized = sanitize_server_message(&long, &[]);
        assert_eq!(sanitized.chars().count(), MAX_SERVER_MESSAGE_CHARS + 1);
        assert!(sanitized.ends_with('…'));

        // Ordinary prose is left intact.
        assert_eq!(
            sanitize_server_message("invalid email or password", &[]),
            "invalid email or password"
        );
        assert_eq!(sanitize_server_message("  ", &[]), "");
    }

    #[test]
    fn sanitizes_sensitive_assignments_with_short_values() {
        for (raw, secret) in [
            ("token=abc123", "abc123"),
            ("password: hunter2", "hunter2"),
            ("api_key=\"short-key\"", "short-key"),
            ("x-api-key: k-12345", "k-12345"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            (r#"{"client_secret":"s3cr3t"}"#, "s3cr3t"),
        ] {
            let sanitized = sanitize_server_message(raw, &[]);
            assert!(
                !sanitized.contains(secret),
                "{raw} leaked {secret}: {sanitized}"
            );
            assert!(sanitized.contains(REDACTED), "{raw} -> {sanitized}");
        }
        assert_eq!(
            sanitize_server_message("invalid email or password", &[]),
            "invalid email or password"
        );
        assert_eq!(
            sanitize_server_message("token expired", &[]),
            "token expired"
        );
        assert_eq!(
            sanitize_server_message("password=[REDACTED]", &[]),
            "password=[REDACTED]"
        );
    }

    #[test]
    fn error_codes_are_filtered_and_redacted() {
        let (code, message) = parse_error_body(
            br#"{"success":false,"code":"bad<request>","message":"missing title"}"#,
            &[],
        );
        assert_eq!(code.as_deref(), Some("badrequest"));
        assert_eq!(message.as_deref(), Some("missing title"));

        let (code, message) =
            parse_error_body(br#"{"error":"invalid email or password"}"#, &["hunter2"]);
        assert_eq!(code, None);
        assert_eq!(message.as_deref(), Some("invalid email or password"));

        let (code, message) = parse_error_body(b"not json at all", &[]);
        assert_eq!((code, message), (None, None));
    }

    #[test]
    fn parses_gateway_rfc3339_timestamps() {
        assert_eq!(
            parse_rfc3339_millis("2023-11-14T22:13:20Z"),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
        assert_eq!(
            parse_rfc3339_millis("2023-11-15T00:13:20+02:00"),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_rfc3339_millis("2023-11-14T17:13:20-05:00"),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_rfc3339_millis("1970-01-01T00:00:00.123456Z"),
            Some(123)
        );
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00.1Z"), Some(100));

        for invalid in [
            "1700000000",
            "2023-11-14 22:13:20Z",
            "2023-13-01T00:00:00Z",
            "2023-02-30T00:00:00Z",
            "2023-11-14T24:00:00Z",
            "2023-11-14T22:13:20",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20+2:00",
            "not-a-date",
        ] {
            assert_eq!(parse_rfc3339_millis(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn auth_state_401_clears_only_the_token_the_request_used() {
        let auth = AuthState::new();
        let token_a = Token::new("chiron_token_a_0123456789".to_owned());
        let token_b = Token::new("chiron_token_b_0123456789".to_owned());
        auth.set(token_a.clone());

        let error = auth.map_http_error(
            403,
            Some(br#"{"code":"forbidden","message":"denied"}"#),
            Some(&token_a),
            &[],
        );
        assert_eq!(
            error,
            ClientError::HttpStatus {
                status: 403,
                code: Some("forbidden".to_owned()),
                message: Some("denied".to_owned()),
            }
        );
        assert!(auth.is_authenticated(), "a 403 must not clear the token");

        // A stale request (used token_b) failing with 401 must not clear the newer token_a.
        let error =
            auth.map_http_error(401, Some(br#"{"message":"expired"}"#), Some(&token_b), &[]);
        assert_eq!(error, ClientError::Unauthenticated("expired".to_owned()));
        assert!(
            auth.is_authenticated(),
            "a 401 for a token that is no longer current must not clear the current token"
        );

        // A login (no token used) failing with 401 must leave an existing session intact.
        let error = auth.map_http_error(401, Some(br#"{"error":"bad password"}"#), None, &[]);
        assert_eq!(
            error,
            ClientError::Unauthenticated("bad password".to_owned())
        );
        assert!(
            auth.is_authenticated(),
            "a failed login must not clear an existing token"
        );

        let error = auth.map_http_error(401, None, Some(&token_a), &[]);
        assert_eq!(
            error,
            ClientError::Unauthenticated("authentication required".to_owned())
        );
        assert!(!auth.is_authenticated());
    }

    #[test]
    fn auth_state_redacts_tokens_and_extra_secrets_from_errors() {
        let auth = AuthState::new();
        let token = Token::new("chiron_current_secret_0123456789".to_owned());
        auth.set(token.clone());
        let body = serde_json::json!({
            "code": "unauthorized",
            "message": "token chiron_current_secret_0123456789 rejected for password=hunter2-secret",
        })
        .to_string();
        let error = auth.map_http_error(
            401,
            Some(body.as_bytes()),
            Some(&token),
            &["hunter2-secret"],
        );
        let ClientError::Unauthenticated(message) = &error else {
            panic!("expected Unauthenticated, got {error:?}");
        };
        assert!(!message.contains("chiron_current_secret_0123456789"));
        assert!(!message.contains("hunter2-secret"));
        assert!(message.contains(REDACTED), "{message}");
        assert!(!auth.is_authenticated());
    }

    #[test]
    fn request_auth_modes_resolve_against_shared_state() {
        let auth = AuthState::new();
        assert!(RequestAuth::None.resolve(&auth).expect("none").is_none());
        assert_eq!(
            RequestAuth::Stored.resolve(&auth).expect_err("no token"),
            ClientError::Unauthenticated("no session token is held".to_owned())
        );
        let token = Token::new("chiron_explicit_0123456789".to_owned());
        assert!(
            RequestAuth::Token(&token)
                .resolve(&auth)
                .expect("explicit")
                .is_some()
        );
        auth.set(token.clone());
        assert_eq!(
            RequestAuth::Stored
                .resolve(&auth)
                .expect("stored")
                .expect("token")
                .as_str(),
            token.as_str()
        );
    }

    #[test]
    fn store_issued_token_rejects_empty_without_replacing_state() {
        let auth = AuthState::new();
        let error = auth
            .store_issued_token(
                String::new(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect_err("empty token");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "auth response is missing a token")
        );
        assert!(!auth.is_authenticated());

        let auth = AuthState::new();
        let first = auth
            .store_issued_token(
                "chiron_first_0123456789".to_owned(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect("first");
        assert_eq!(first.email, "alice@example.com");
        assert_eq!(
            auth.token().expect("stored").as_str(),
            "chiron_first_0123456789"
        );
        let second = auth
            .store_issued_token(
                "chiron_second_0123456789".to_owned(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect("second");
        assert_eq!(second.id, first.id);
        assert_eq!(
            auth.token().expect("replaced").as_str(),
            "chiron_second_0123456789"
        );

        let error = auth
            .store_issued_token(String::new(), second)
            .expect_err("empty token");
        assert!(matches!(error, ClientError::InvalidResponse(_)));
        assert_eq!(
            auth.token().expect("still stored").as_str(),
            "chiron_second_0123456789"
        );
    }

    #[test]
    fn parses_auth_envelopes_and_bare_contract_payloads() {
        let envelope = serde_json::json!({
            "success": true,
            "data": { "token": "chiron_abc_0123456789", "user": user_json() }
        });
        let (token, user) = parse_auth_payload(envelope).expect("envelope");
        assert_eq!(token, "chiron_abc_0123456789");
        assert_eq!(user.email, "alice@example.com");

        let bare = serde_json::json!({
            "token": "chiron_bare_0123456789",
            "user": {
                "id": "usr_2",
                "email": "bob@example.com",
                "name": "Bob",
                "role": "owner",
                "tenantId": 7,
                "passwordSet": true,
                "mustChangePassword": false
            }
        });
        let (token, user) = parse_auth_payload(bare).expect("bare contract");
        assert_eq!(token, "chiron_bare_0123456789");
        assert_eq!(user.tenant_id, Some(7));
        assert_eq!(user.password_set, Some(true));

        let (token, _) = parse_auth_payload(serde_json::json!({
            "success": true,
            "data": { "token": "", "user": user_json() }
        }))
        .expect("empty token is allowed for current_session");
        assert!(token.is_empty());

        for (payload, expected) in [
            (
                serde_json::json!({ "success": true }),
                "gateway success envelope is missing `data`",
            ),
            (
                serde_json::json!({ "success": false, "data": {} }),
                "gateway reported `success: false` with a success HTTP status",
            ),
            (
                serde_json::json!({ "success": true, "data": { "token": "bad token", "user": user_json() } }),
                "auth response contains an invalid token",
            ),
            (
                serde_json::json!({ "success": true, "data": { "token": "chiron_x" } }),
                "auth response does not match the contract",
            ),
        ] {
            let error = parse_auth_payload(payload).expect_err(expected);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == expected),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn parses_sessions_in_gateway_and_contract_shapes() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "id": "sess_1",
                "title": "第一会话",
                "created_at": "2023-11-14T22:13:20Z",
                "updated_at": "2023-11-14T22:14:20Z"
            }
        });
        let summary = parse_session(gateway).expect("gateway session");
        assert_eq!(summary.id, "sess_1");
        assert_eq!(summary.title, "第一会话");
        assert_eq!(summary.model, None);
        assert_eq!(summary.created_at, 1_700_000_000_000);
        assert_eq!(summary.updated_at, 1_700_000_060_000);

        let bare = serde_json::json!({
            "id": "sess_2",
            "title": "Contract",
            "model": "m1",
            "createdAt": 11,
            "updatedAt": 22
        });
        let summary = parse_session(bare).expect("bare contract session");
        assert_eq!(summary.model.as_deref(), Some("m1"));
        assert_eq!(summary.created_at, 11);
        assert_eq!(summary.updated_at, 22);

        let missing_updated = serde_json::json!({
            "id": "sess_3",
            "title": "No updated",
            "created_at": "1970-01-01T00:00:00Z"
        });
        let summary = parse_session(missing_updated).expect("missing updated_at defaults to 0");
        assert_eq!(summary.created_at, 0);
        assert_eq!(summary.updated_at, 0);

        let bad_timestamp = serde_json::json!({
            "id": "sess_4",
            "title": "Bad",
            "created_at": "not-a-date"
        });
        let error = parse_session(bad_timestamp).expect_err("bad timestamp");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "session timestamp is not a valid RFC 3339 instant")
        );

        let wrong_shape = serde_json::json!({
            "success": true,
            "data": { "id": "s", "title": "t", "created_at": { "secret": "chiron_shape_secret" } }
        });
        let error = parse_session(wrong_shape).expect_err("wrong shape");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "session response does not match the contract")
        );
        assert!(!error.to_string().contains("chiron_shape_secret"));
    }

    #[test]
    fn parses_gateway_and_contract_session_pages() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    { "id": "a", "title": "A", "created_at": "2024-02-29T00:00:00Z", "updated_at": "2024-02-29T00:00:01Z" },
                    { "id": "b", "title": "B", "created_at": "1970-01-01T00:00:00Z", "updated_at": "1970-01-01T00:00:00Z" }
                ],
                "total": 42,
                "limit": 20,
                "offset": 40
            }
        });
        let page = parse_session_list(gateway).expect("gateway page");
        assert_eq!(page.total, Some(42));
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.sessions.len(), 2);
        assert_eq!(page.sessions[0].created_at, 1_709_164_800_000);
        assert_eq!(page.sessions[0].updated_at, 1_709_164_801_000);
        assert_eq!(page.sessions[1].id, "b");

        let contract = serde_json::json!({
            "sessions": [
                { "id": "c", "title": "C", "model": "m1", "createdAt": 11, "updatedAt": 22 }
            ],
            "total": 1,
            "nextCursor": "cursor-2"
        });
        let page = parse_session_list(contract).expect("contract page");
        assert_eq!(page.total, Some(1));
        assert_eq!(page.next_cursor.as_deref(), Some("cursor-2"));
        assert_eq!(page.sessions[0].model.as_deref(), Some("m1"));
        assert_eq!(page.sessions[0].created_at, 11);

        let missing_pages = [
            serde_json::json!({ "other": [] }),
            serde_json::json!([]),
            serde_json::json!({ "items": "not-a-list" }),
            serde_json::json!({ "success": false }),
        ];
        for payload in missing_pages {
            let error = parse_session_list(payload).expect_err("invalid page");
            assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");
        }
    }

    #[test]
    fn plans_endpoints_and_request_bodies_identically_on_every_target() {
        let config = ClientConfig::new("https://gateway.example.test/api").expect("config");
        assert_eq!(
            auth_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/auth/session"
        );
        assert_eq!(
            sessions_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/sessions"
        );
        assert_eq!(
            events_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/events"
        );
        assert_eq!(
            events_for_session_endpoint(&config, "sess/1 ?&x=2#frag").as_str(),
            "https://gateway.example.test/api/v1/events?session_id=sess%2F1+%3F%26x%3D2%23frag"
        );
        assert_eq!(
            session_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d"
        );
        assert_eq!(
            messages_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/messages"
        );
        assert_eq!(
            turns_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/turns"
        );
        assert_eq!(
            cancel_turn_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/cancel"
        );
        assert_eq!(
            approval_endpoint(&config, "sess/a b?c#d", "call/x y?z#w").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/approvals/call%2Fx%20y%3Fz%23w"
        );
        assert_eq!(
            sessions_page_endpoint(&config, 20, 40).as_str(),
            "https://gateway.example.test/api/v1/sessions?limit=20&offset=40"
        );

        let body: Value =
            serde_json::from_slice(&bootstrap_local_body().expect("local body")).expect("json");
        assert_eq!(body, serde_json::json!({ "mode": "local" }));

        let body: Value = serde_json::from_slice(
            &password_login_body("alice@example.com", "correct horse").expect("login body"),
        )
        .expect("json");
        assert_eq!(
            body,
            serde_json::json!({
                "email": "alice@example.com",
                "password": "correct horse",
                "mode": "password"
            })
        );

        let request = CreateSessionRequest::new("第一会话").with_model("model-x");
        let body: Value =
            serde_json::from_slice(&create_session_body(&request).expect("create body"))
                .expect("json");
        assert_eq!(
            body,
            serde_json::json!({ "title": "第一会话", "model": "model-x" })
        );

        let content = "  hello <b>世界</b> & {\"json\":true}\nline two  ";
        let body: Value =
            serde_json::from_slice(&send_message_body(content).expect("send message body"))
                .expect("json");
        assert_eq!(body, serde_json::json!({ "content": content }));

        assert_eq!(
            serde_json::from_slice::<Value>(&run_turn_body().expect("run turn body"))
                .expect("json"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&cancel_turn_body().expect("cancel turn body"))
                .expect("json"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(
                &respond_approval_body(
                    "edit",
                    Some(&serde_json::json!({ "path": "/tmp" })),
                    Some("why")
                )
                .expect("approval body")
            )
            .expect("json"),
            serde_json::json!({
                "decision": "edit",
                "arguments": { "path": "/tmp" },
                "reason": "why"
            })
        );
    }

    #[test]
    fn parses_messages_in_gateway_and_contract_shapes() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    {
                        "id": "msg_1",
                        "session_id": "sess_1",
                        "seq": 1,
                        "role": "user",
                        "content": "  first <b>msg</b>  ",
                        "created_at": "2024-02-29T00:00:00Z"
                    },
                    {
                        "id": "msg_2",
                        "session_id": "sess_1",
                        "seq": 2,
                        "role": "assistant",
                        "content": "第二条消息 🙂",
                        "created_at": "2024-02-29T00:00:01.250Z"
                    }
                ],
                "total": 2
            }
        });
        let page = parse_message_list(gateway).expect("gateway message page");
        assert_eq!(page.total, 2);
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].id, "msg_1");
        assert_eq!(page.messages[0].session_id, "sess_1");
        assert_eq!(page.messages[0].seq, 1);
        assert_eq!(page.messages[0].role, "user");
        assert_eq!(page.messages[0].content, "  first <b>msg</b>  ");
        assert_eq!(page.messages[0].created_at, 1_709_164_800_000);
        assert_eq!(page.messages[1].seq, 2);
        assert_eq!(page.messages[1].content, "第二条消息 🙂");
        assert_eq!(page.messages[1].created_at, 1_709_164_801_250);

        let camel = serde_json::json!({
            "messages": [
                {
                    "id": "msg_3",
                    "sessionId": "sess_2",
                    "seq": 7,
                    "role": "assistant",
                    "content": "contract",
                    "createdAt": 11
                }
            ],
            "total": 9
        });
        let page = parse_message_list(camel).expect("contract message page");
        assert_eq!(page.total, 9);
        assert_eq!(page.messages[0].session_id, "sess_2");
        assert_eq!(page.messages[0].created_at, 11);

        let single = parse_message(serde_json::json!({
            "success": true,
            "data": {
                "id": "msg_4",
                "session_id": "sess_1",
                "seq": 3,
                "role": "user",
                "content": "raw",
                "created_at": "2023-11-14T22:13:20Z"
            }
        }))
        .expect("gateway message");
        assert_eq!(single.content, "raw");
        assert_eq!(single.created_at, 1_700_000_000_000);

        let bare = parse_message(serde_json::json!({
            "id": "msg_5",
            "sessionId": "sess_2",
            "seq": 1,
            "role": "user",
            "content": "x",
            "createdAt": 42
        }))
        .expect("contract message");
        assert_eq!(bare.created_at, 42);

        let default_total = parse_message_list(serde_json::json!({ "items": [] }))
            .expect("missing total defaults to the item count");
        assert_eq!(default_total.total, 0);
        assert!(default_total.messages.is_empty());

        let bad_timestamp = serde_json::json!({
            "items": [{
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "user",
                "content": "x",
                "created_at": "yesterday"
            }]
        });
        let error = parse_message_list(bad_timestamp).expect_err("bad timestamp");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "message timestamp is not a valid RFC 3339 instant"),
            "{error}"
        );

        for payload in [
            serde_json::json!({ "other": [] }),
            serde_json::json!([]),
            serde_json::json!({ "items": "not-a-list", "total": 0 }),
            serde_json::json!({ "success": false }),
        ] {
            let error = parse_message_list(payload).expect_err("invalid page");
            assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");
        }

        let wrong_shape = serde_json::json!({
            "success": true,
            "data": {
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "user",
                "content": "x",
                "created_at": { "secret": "chiron_message_shape_secret" }
            }
        });
        let error = parse_message(wrong_shape).expect_err("wrong shape");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "message response does not match the contract"),
            "{error}"
        );
        assert!(!error.to_string().contains("chiron_message_shape_secret"));
    }

    #[test]
    fn message_dtos_use_camel_case_and_unix_millis() {
        let summary = MessageSummary {
            id: "msg_1".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 3,
            role: "user".to_owned(),
            content: "hello".to_owned(),
            created_at: 1_700_000_000_000,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: None,
        };
        let value = serde_json::to_value(&summary).expect("serialize message");
        assert_eq!(
            value,
            serde_json::json!({
                "id": "msg_1",
                "sessionId": "sess_1",
                "seq": 3,
                "role": "user",
                "content": "hello",
                "createdAt": 1_700_000_000_000i64
            })
        );
        let back: MessageSummary = serde_json::from_value(value).expect("deserialize message");
        assert_eq!(back, summary);

        let page = MessageListResponse::new(vec![summary]);
        assert_eq!(page.total, 1);
        assert_eq!(page.messages.len(), 1);
        let page = page.with_total(5);
        assert_eq!(page.total, 5);
        let value = serde_json::to_value(&page).expect("serialize page");
        assert_eq!(value["messages"][0]["sessionId"], "sess_1");
        assert_eq!(value["total"], 5);
    }

    #[test]
    fn message_tool_fields_accept_snake_case_and_camel_case_wire_names() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    {
                        "id": "msg_a",
                        "session_id": "sess_1",
                        "seq": 1,
                        "role": "assistant",
                        "content": "",
                        "created_at": "1970-01-01T00:00:00Z",
                        "tool_calls": [
                            {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}"},
                            {"id": "call_2", "name": "read", "arguments": "{}"}
                        ]
                    },
                    {
                        "id": "msg_t",
                        "session_id": "sess_1",
                        "seq": 2,
                        "role": "tool",
                        "content": "tool output",
                        "created_at": "1970-01-01T00:00:01Z",
                        "tool_call_id": "call_1",
                        "is_error": true
                    }
                ],
                "total": 2
            }
        });
        let page = parse_message_list(gateway).expect("gateway snake_case tool fields");
        assert_eq!(
            page.messages[0].tool_calls,
            vec![
                MessageToolCall {
                    id: "call_1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: "{\"value\":\"original\"}".to_owned(),
                },
                MessageToolCall {
                    id: "call_2".to_owned(),
                    name: "read".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ]
        );
        assert_eq!(page.messages[0].tool_call_id, None);
        assert_eq!(page.messages[0].is_error, None);
        assert_eq!(page.messages[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(page.messages[1].is_error, Some(true));
        assert!(page.messages[1].tool_calls.is_empty());

        let camel = serde_json::json!({
            "messages": [
                {
                    "id": "msg_ac",
                    "sessionId": "sess_2",
                    "seq": 3,
                    "role": "assistant",
                    "content": "checking",
                    "createdAt": 10,
                    "toolCalls": [
                        {"id": "call_3", "name": "search", "arguments": "{\"q\":\"x\"}"}
                    ]
                },
                {
                    "id": "msg_tc",
                    "sessionId": "sess_2",
                    "seq": 4,
                    "role": "tool",
                    "content": "found",
                    "createdAt": 11,
                    "toolCallId": "call_3",
                    "isError": false
                }
            ],
            "total": 2
        });
        let page = parse_message_list(camel).expect("contract camelCase tool fields");
        assert_eq!(
            page.messages[0].tool_calls,
            vec![MessageToolCall {
                id: "call_3".to_owned(),
                name: "search".to_owned(),
                arguments: "{\"q\":\"x\"}".to_owned(),
            }]
        );
        assert_eq!(page.messages[1].tool_call_id.as_deref(), Some("call_3"));
        assert_eq!(page.messages[1].is_error, Some(false));

        let turn = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_tools",
                "status": "completed",
                "messages": [{
                    "id": "msg_a",
                    "session_id": "sess_1",
                    "seq": 1,
                    "role": "assistant",
                    "content": "",
                    "created_at": "1970-01-01T00:00:00Z",
                    "toolCalls": [
                        {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}"}
                    ]
                }, {
                    "id": "msg_t",
                    "sessionId": "sess_1",
                    "seq": 2,
                    "role": "tool",
                    "content": "tool output",
                    "createdAt": 1000,
                    "toolCallId": "call_1",
                    "isError": false
                }],
                "input_tokens": 1,
                "output_tokens": 2,
                "error": null
            }
        }))
        .expect("turn result carries tool fields");
        assert_eq!(turn.messages[0].tool_calls.len(), 1);
        assert_eq!(turn.messages[0].tool_calls[0].id, "call_1");
        assert_eq!(turn.messages[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(turn.messages[1].is_error, Some(false));
    }

    #[test]
    fn message_tool_fields_serialize_camel_case_and_old_fixtures_keep_defaults() {
        let arguments = "{\"value\":\"line1\\nline2\"}".to_owned();
        let call = MessageToolCall {
            id: "call_1".to_owned(),
            name: "echo".to_owned(),
            arguments: arguments.clone(),
        };
        let assistant = MessageSummary {
            id: "msg_a".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 1,
            role: "assistant".to_owned(),
            content: String::new(),
            created_at: 1_700_000_000_000,
            tool_calls: vec![call.clone()],
            tool_call_id: None,
            is_error: None,
        };
        let value = serde_json::to_value(&assistant).expect("serialize assistant DTO");
        assert_eq!(
            value["toolCalls"],
            serde_json::json!([{
                "id": "call_1",
                "name": "echo",
                "arguments": "{\"value\":\"line1\\nline2\"}",
            }])
        );
        assert!(value.get("toolCallId").is_none());
        assert!(value.get("isError").is_none());
        assert_eq!(value["content"], "");
        assert_eq!(
            serde_json::from_value::<MessageSummary>(value.clone()).expect("round-trip assistant"),
            assistant
        );
        assert_eq!(
            serde_json::from_value::<MessageToolCall>(value["toolCalls"][0].clone())
                .expect("round-trip tool call"),
            call
        );

        let tool = MessageSummary {
            id: "msg_t".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 2,
            role: "tool".to_owned(),
            content: "tool output".to_owned(),
            created_at: 1_700_000_001_000,
            tool_calls: Vec::new(),
            tool_call_id: Some("call_1".to_owned()),
            is_error: Some(true),
        };
        let value = serde_json::to_value(&tool).expect("serialize tool DTO");
        assert_eq!(value["toolCallId"], "call_1");
        assert_eq!(value["isError"], true);
        assert!(value.get("toolCalls").is_none());
        assert_eq!(
            serde_json::from_value::<MessageSummary>(value).expect("round-trip tool"),
            tool
        );

        // Old gateway / contract fixtures without any tool fields keep empty defaults.
        let legacy_gateway = parse_message(serde_json::json!({
            "id": "msg_old",
            "session_id": "sess_1",
            "seq": 1,
            "role": "assistant",
            "content": "legacy",
            "created_at": "2023-11-14T22:13:20Z"
        }))
        .expect("legacy gateway fixture");
        assert!(legacy_gateway.tool_calls.is_empty());
        assert_eq!(legacy_gateway.tool_call_id, None);
        assert_eq!(legacy_gateway.is_error, None);
        let legacy_contract: MessageSummary = serde_json::from_value(serde_json::json!({
            "id": "msg_old",
            "sessionId": "sess_1",
            "seq": 1,
            "role": "assistant",
            "content": "legacy",
            "createdAt": 1
        }))
        .expect("legacy contract fixture");
        assert!(legacy_contract.tool_calls.is_empty());
        assert_eq!(legacy_contract.tool_call_id, None);
        assert_eq!(legacy_contract.is_error, None);
    }

    #[test]
    fn validates_last_event_id_header_values() {
        for valid in ["7", "evt-42", "", "a b\tc"] {
            assert!(validate_last_event_id(valid).is_ok(), "{valid:?}");
            assert!(is_valid_header_value(valid), "{valid:?}");
        }
        for invalid in [
            "line\nbreak",
            "carriage\rreturn",
            "nul\0byte",
            "non-ascii-é",
        ] {
            let error = validate_last_event_id(invalid).expect_err(invalid);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == "event id cannot be sent as a Last-Event-ID header"),
                "{invalid:?}: {error}"
            );
        }
    }

    #[test]
    fn rejects_non_json_bodies_without_echoing_them() {
        let error = parse_json_body(b"not json chiron_secret_0123456789").expect_err("invalid");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
            "{error}"
        );
        assert!(!error.to_string().contains("chiron_secret_0123456789"));
        assert_eq!(
            parse_json_body(br#"{"success":true}"#).expect("json"),
            serde_json::json!({ "success": true })
        );
    }

    #[test]
    fn parses_completed_failed_and_cancelled_turns() {
        let completed = serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_1",
                "status": "completed",
                "messages": [
                    {
                        "id": "msg_3",
                        "session_id": "sess_1",
                        "seq": 3,
                        "role": "assistant",
                        "content": "Done <b>now</b>",
                        "created_at": "2024-02-29T00:00:01.250Z"
                    },
                    {
                        "id": "msg_4",
                        "session_id": "sess_1",
                        "seq": 4,
                        "role": "tool",
                        "content": "tool output",
                        "created_at": "2024-02-29T00:00:02Z"
                    }
                ],
                "input_tokens": 120,
                "output_tokens": 45,
                "error": null
            }
        });
        let turn = parse_turn_result(completed).expect("completed turn");
        assert_eq!(turn.turn_id, "turn_1");
        assert_eq!(turn.status, "completed");
        assert_eq!(turn.input_tokens, 120);
        assert_eq!(turn.output_tokens, 45);
        assert_eq!(turn.error, None);
        assert_eq!(turn.messages.len(), 2);
        assert_eq!(turn.messages[0].id, "msg_3");
        assert_eq!(turn.messages[0].role, "assistant");
        assert_eq!(turn.messages[0].content, "Done <b>now</b>");
        assert_eq!(turn.messages[0].created_at, 1_709_164_801_250);
        assert_eq!(turn.messages[1].id, "msg_4");
        assert_eq!(turn.messages[1].role, "tool");
        assert_eq!(turn.messages[1].created_at, 1_709_164_802_000);

        let failed = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_2",
                "status": "failed",
                "messages": [],
                "input_tokens": 10,
                "output_tokens": 0,
                "error": "provider returned 500"
            }
        }))
        .expect("failed turn");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error.as_deref(), Some("provider returned 500"));
        assert!(failed.messages.is_empty());

        let cancelled = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_3",
                "status": "cancelled",
                "messages": [],
                "input_tokens": 0,
                "output_tokens": 0,
                "error": null
            }
        }))
        .expect("cancelled turn");
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.error, None);

        // Omitted optional fields default: no messages, zero tokens, no error.
        let minimal = parse_turn_result(serde_json::json!({
            "turn_id": "turn_4",
            "status": "completed"
        }))
        .expect("minimal bare turn");
        assert!(minimal.messages.is_empty());
        assert_eq!(minimal.input_tokens, 0);
        assert_eq!(minimal.output_tokens, 0);
        assert_eq!(minimal.error, None);

        // The camelCase shape of the public DTO is accepted and round-trips.
        let dto = TurnResult {
            turn_id: "turn_5".to_owned(),
            status: "completed".to_owned(),
            messages: vec![MessageSummary {
                id: "msg_5".to_owned(),
                session_id: "sess_2".to_owned(),
                seq: 5,
                role: "assistant".to_owned(),
                content: "hello".to_owned(),
                created_at: 42,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: None,
            }],
            input_tokens: 1,
            output_tokens: 2,
            error: Some("note".to_owned()),
        };
        let value = serde_json::to_value(&dto).expect("serialize turn");
        assert_eq!(value["turnId"], "turn_5");
        assert_eq!(value["inputTokens"], 1);
        assert_eq!(value["outputTokens"], 2);
        assert_eq!(value["messages"][0]["sessionId"], "sess_2");
        assert_eq!(value["messages"][0]["createdAt"], 42);
        assert_eq!(value["error"], "note");
        assert_eq!(parse_turn_result(value).expect("bare camelCase turn"), dto);
    }

    #[test]
    fn rejects_malformed_turn_payloads_and_redacts_the_error_field() {
        for (payload, expected) in [
            (
                serde_json::json!({ "success": true, "data": {} }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({ "turn_id": "t", "status": "running" }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({ "turn_id": "t", "status": "completed", "input_tokens": -1 }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({
                    "turn_id": "t",
                    "status": "completed",
                    "messages": [{
                        "id": "m",
                        "session_id": "s",
                        "seq": 1,
                        "role": "assistant",
                        "content": "x",
                        "created_at": "not-a-date"
                    }]
                }),
                "message timestamp is not a valid RFC 3339 instant",
            ),
            (
                serde_json::json!({ "success": true }),
                "gateway success envelope is missing `data`",
            ),
            (
                serde_json::json!({ "success": false, "data": {} }),
                "gateway reported `success: false` with a success HTTP status",
            ),
        ] {
            let error = parse_turn_result(payload).expect_err(expected);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == expected),
                "unexpected error: {error}"
            );
        }

        let secret = "chiron_turn_secret_0123456789";
        let turn = parse_turn_result(serde_json::json!({
            "turn_id": "t",
            "status": "failed",
            "error": format!("provider rejected key sk-live-ABCDEF0123456789 for token {secret} password=hunter2"),
            "extra": secret
        }))
        .expect("turn with redacted error");
        let error = turn.error.expect("error detail");
        assert!(!error.contains(secret), "{error}");
        assert!(!error.contains("sk-live-ABCDEF0123456789"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains(REDACTED), "{error}");

        let empty = parse_turn_result(serde_json::json!({
            "turn_id": "t",
            "status": "failed",
            "error": "   "
        }))
        .expect("blank error");
        assert_eq!(empty.error, None);
    }

    #[test]
    fn approval_bodies_cover_every_decision_and_omit_absent_fields() {
        assert_eq!(
            respond_approval_body("approve", None, None).expect("approve"),
            br#"{"decision":"approve"}"#.to_vec()
        );
        assert_eq!(
            respond_approval_body("reject", None, Some("not allowed")).expect("reject"),
            br#"{"decision":"reject","reason":"not allowed"}"#.to_vec()
        );

        let arguments = serde_json::json!({
            "path": "/tmp/out.txt",
            "nested": { "n": 1, "ok": true },
            "items": [1, "two", null]
        });
        for decision in APPROVAL_DECISIONS {
            let body = respond_approval_body(decision, Some(&arguments), Some("edited"))
                .expect("valid decision");
            let value: Value = serde_json::from_slice(&body).expect("body JSON");
            assert_eq!(value["decision"], decision);
            assert_eq!(value["arguments"], arguments, "arguments must be verbatim");
            assert_eq!(value["reason"], "edited");
            assert_eq!(
                value.as_object().map(serde_json::Map::len),
                Some(3),
                "no unexpected fields"
            );
        }

        // `Some` is always included: an explicit null arguments value and an empty reason
        // survive, while `None` removes each field entirely.
        let null_args =
            respond_approval_body("reject", Some(&Value::Null), Some("")).expect("explicit null");
        assert_eq!(
            serde_json::from_slice::<Value>(&null_args).expect("body JSON"),
            serde_json::json!({ "decision": "reject", "arguments": null, "reason": "" })
        );
        assert_eq!(
            String::from_utf8(null_args).expect("utf8"),
            r#"{"decision":"reject","arguments":null,"reason":""}"#
        );

        let string_args = respond_approval_body("edit", Some(&serde_json::json!("[1,2]")), None)
            .expect("string arguments");
        assert_eq!(
            serde_json::from_slice::<Value>(&string_args).expect("body JSON"),
            serde_json::json!({ "decision": "edit", "arguments": "[1,2]" })
        );
    }

    #[test]
    fn invalid_approval_decisions_are_rejected_locally() {
        for invalid in ["", "Approve", "approved", "approve ", "reject\n", "unknown"] {
            let error = validate_approval_decision(invalid).expect_err(invalid);
            assert!(
                matches!(
                    &error,
                    ClientError::Config(message)
                        if message == "approval decision must be one of `approve`, `reject`, or `edit`"
                ),
                "{invalid:?}: {error}"
            );
            let error =
                respond_approval_body(invalid, Some(&Value::Null), Some("why")).expect_err(invalid);
            assert!(
                matches!(error, ClientError::Config(_)),
                "{invalid:?}: {error}"
            );
        }
        for valid in APPROVAL_DECISIONS {
            assert!(validate_approval_decision(valid).is_ok(), "{valid:?}");
        }
    }
}
