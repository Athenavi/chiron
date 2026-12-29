//! Native HTTP transport for [`ChironClient`].

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use async_trait::async_trait;
use chiron_contract::{
    AuthSessionRequest, AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary,
};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Method, Response, StatusCode};
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::client::{ChironClient, EventStream};
use crate::config::ClientConfig;
use crate::error::{ClientError, TransportErrorKind};

const AUTH_SESSION_PATH: [&str; 3] = ["v1", "auth", "session"];
const SESSIONS_PATH: [&str; 2] = ["v1", "sessions"];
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
    /// A token must be non-empty visible ASCII: it is placed in an HTTP header value.
    fn is_valid(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Session token storage shared by clones of a client.
#[derive(Clone, Default)]
struct AuthState {
    token: Arc<RwLock<Option<Token>>>,
}

impl AuthState {
    fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> RwLockReadGuard<'_, Option<Token>> {
        self.token.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<Token>> {
        self.token.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn token(&self) -> Option<Token> {
        self.read().clone()
    }

    fn set(&self, token: Token) {
        *self.write() = Some(token);
    }

    fn take(&self) -> Option<Token> {
        self.write().take()
    }

    /// Drop the stored token only if it is still the token a failed request used.
    fn clear_if(&self, used: &Token) {
        let mut guard = self.write();
        if guard.as_ref().is_some_and(|current| current.0 == used.0) {
            *guard = None;
        }
    }

    fn is_authenticated(&self) -> bool {
        self.read().is_some()
    }
}

/// Native HTTP transport implementing [`ChironClient`] with `reqwest`.
///
/// The client owns an in-memory bearer token, adds it only as an `Authorization` header,
/// never places it in URLs, and redacts it from `Debug` output. Redirects are not followed
/// (a 3xx response is surfaced as [`ClientError::HttpStatus`]), and system proxy settings
/// are ignored so the bearer token is only sent to the configured gateway.
///
/// Clones share the same session state.
#[derive(Clone)]
pub struct HttpChironClient {
    http: Client,
    config: ClientConfig,
    auth: AuthState,
}

impl fmt::Debug for HttpChironClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpChironClient")
            .field("base_url", &self.config.base_url())
            .field("authenticated", &self.auth.is_authenticated())
            .finish_non_exhaustive()
    }
}

/// How a request obtains its bearer token.
#[derive(Clone, Copy)]
enum RequestAuth<'a> {
    /// Send no `Authorization` header (login and local bootstrap).
    None,
    /// Use the token currently held by the client, failing locally if there is none.
    Stored,
    /// Use a specific token (logout, after taking it out of the shared state).
    Token(&'a Token),
}

impl HttpChironClient {
    /// Build a native HTTP client for `config`.
    ///
    /// Returns [`ClientError::Config`] if the underlying TLS/HTTP transport cannot be
    /// initialized. No network connection is opened until a method is called.
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        let http = Client::builder()
            .user_agent(concat!("chiron-client/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(config.connect_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|error| {
                ClientError::Config(format!(
                    "failed to initialize HTTP transport: {}",
                    error.without_url()
                ))
            })?;
        Ok(Self {
            http,
            config,
            auth: AuthState::new(),
        })
    }

    /// The configuration this client was created with.
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    pub(crate) fn config_ref(&self) -> &ClientConfig {
        &self.config
    }

    pub(crate) fn http_ref(&self) -> &Client {
        &self.http
    }

    pub(crate) fn auth_token(&self) -> Option<Token> {
        self.auth.token()
    }

    async fn execute(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
        body: Option<Vec<u8>>,
        extra_secrets: &[&str],
    ) -> Result<Response, ClientError> {
        let mut builder = self
            .http
            .request(method, url)
            .timeout(self.config.request_timeout())
            .header(ACCEPT, "application/json");
        let used_token = match auth {
            RequestAuth::None => None,
            RequestAuth::Stored => match self.auth.token() {
                Some(token) => Some(token),
                None => {
                    return Err(ClientError::Unauthenticated(
                        "no session token is held".to_owned(),
                    ));
                }
            },
            RequestAuth::Token(token) => Some(token.clone()),
        };
        if let Some(token) = &used_token {
            let value =
                HeaderValue::from_str(&format!("Bearer {}", token.as_str())).map_err(|_| {
                    ClientError::InvalidResponse(
                        "stored session token cannot be sent as a bearer header".to_owned(),
                    )
                })?;
            builder = builder.header(AUTHORIZATION, value);
        }
        if let Some(body) = body {
            builder = builder.header(CONTENT_TYPE, "application/json").body(body);
        }

        let response = builder.send().await.map_err(map_transport_error)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(self
                .map_http_error(response, used_token.as_ref(), extra_secrets)
                .await)
        }
    }

    async fn send_json<B: Serialize + ?Sized>(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
        body: &B,
        extra_secrets: &[&str],
    ) -> Result<Value, ClientError> {
        let body = serde_json::to_vec(body).map_err(|error| {
            ClientError::Config(format!("failed to serialize request body: {error}"))
        })?;
        let response = self
            .execute(method, url, auth, Some(body), extra_secrets)
            .await?;
        self.read_json(response).await
    }

    async fn fetch_json(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<Value, ClientError> {
        let response = self.execute(method, url, auth, None, &[]).await?;
        self.read_json(response).await
    }

    async fn send_no_content(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<(), ClientError> {
        let _response = self.execute(method, url, auth, None, &[]).await?;
        Ok(())
    }

    async fn read_json(&self, response: Response) -> Result<Value, ClientError> {
        let limit = self.config.max_response_bytes();
        let bytes = read_body_limited(response, limit)
            .await
            .map_err(|error| match error {
                ReadBodyError::TooLarge => ClientError::ResponseTooLarge { limit },
                ReadBodyError::Transport(error) => map_transport_error(error),
            })?;
        serde_json::from_slice(&bytes)
            .map_err(|_| ClientError::InvalidResponse("response body is not valid JSON".to_owned()))
    }

    /// Map a non-success HTTP response to [`ClientError`], clearing the used token on 401.
    ///
    /// The body is read under the configured size limit. Only a redacted, truncated message
    /// and a sanitized error code ever leave this function; raw bodies are never included.
    pub(crate) async fn map_http_error(
        &self,
        response: Response,
        used_token: Option<&Token>,
        extra_secrets: &[&str],
    ) -> ClientError {
        let status = response.status();
        let limit = self.config.max_response_bytes();
        let body = read_body_limited(response, limit).await.ok();

        let current = self.auth.token();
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

        let (code, message) = match body.as_deref() {
            Some(body) => parse_error_body(body, &secrets),
            None => (None, None),
        };

        if status == StatusCode::UNAUTHORIZED {
            if let Some(token) = used_token {
                self.auth.clear_if(token);
            }
            return ClientError::Unauthenticated(
                message.unwrap_or_else(|| "authentication required".to_owned()),
            );
        }
        ClientError::HttpStatus {
            status: status.as_u16(),
            code,
            message,
        }
    }

    fn store_issued_token(&self, token: String, user: AuthUser) -> Result<AuthUser, ClientError> {
        if token.is_empty() {
            return Err(ClientError::InvalidResponse(
                "auth response is missing a token".to_owned(),
            ));
        }
        self.auth.set(Token(token));
        Ok(user)
    }
}

#[async_trait]
impl ChironClient for HttpChironClient {
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
        let body = AuthSessionRequest::local();
        let value = self
            .send_json(
                Method::POST,
                self.config.endpoint(&AUTH_SESSION_PATH),
                RequestAuth::None,
                &body,
                &[],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.store_issued_token(token, user)
    }

    async fn login(&self, identifier: &str, password: &str) -> Result<AuthUser, ClientError> {
        // The contract DTO carries the login identifier in its `email` field; the gateway
        // resolves that field as the identifier (email first, then username).
        let body = AuthSessionRequest::password(Some(identifier), password);
        let value = self
            .send_json(
                Method::POST,
                self.config.endpoint(&AUTH_SESSION_PATH),
                RequestAuth::None,
                &body,
                &[password],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.store_issued_token(token, user)
    }

    async fn current_session(&self) -> Result<AuthUser, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                self.config.endpoint(&AUTH_SESSION_PATH),
                RequestAuth::Stored,
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        if !token.is_empty() {
            self.auth.set(Token(token));
        }
        Ok(user)
    }

    async fn logout(&self) -> Result<(), ClientError> {
        // Drop the local token first: logout must sign the client out even if the request
        // fails, is cancelled, or a concurrent login replaces the token while it is in flight.
        let Some(token) = self.auth.take() else {
            return Ok(());
        };
        self.send_no_content(
            Method::DELETE,
            self.config.endpoint(&AUTH_SESSION_PATH),
            RequestAuth::Token(&token),
        )
        .await
    }

    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError> {
        let mut url = self.config.endpoint(&SESSIONS_PATH);
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string())
            .append_pair("offset", &offset.to_string());
        let value = self
            .fetch_json(Method::GET, url, RequestAuth::Stored)
            .await?;
        parse_session_list(value)
    }

    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError> {
        let value = self
            .send_json(
                Method::POST,
                self.config.endpoint(&SESSIONS_PATH),
                RequestAuth::Stored,
                request,
                &[],
            )
            .await?;
        parse_session(value)
    }

    async fn get_session(&self, id: &str) -> Result<SessionSummary, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                self.config.endpoint(&["v1", "sessions", id]),
                RequestAuth::Stored,
            )
            .await?;
        parse_session(value)
    }

    async fn delete_session(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            Method::DELETE,
            self.config.endpoint(&["v1", "sessions", id]),
            RequestAuth::Stored,
        )
        .await
    }

    async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
        let connection = crate::native_sse::open_event_stream(self, None).await?;
        Ok(crate::native_sse::event_stream(self.clone(), connection))
    }

    fn is_authenticated(&self) -> bool {
        self.auth.is_authenticated()
    }
}

/// Why reading a finite response body stopped.
enum ReadBodyError {
    TooLarge,
    Transport(reqwest::Error),
}

/// Read a response body while enforcing `limit` on both `Content-Length` and actual bytes.
async fn read_body_limited(mut response: Response, limit: usize) -> Result<Vec<u8>, ReadBodyError> {
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if let Some(length) = response.content_length()
        && length > limit_u64
    {
        return Err(ReadBodyError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await.map_err(ReadBodyError::Transport)? {
            Some(chunk) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(ReadBodyError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            None => return Ok(body),
        }
    }
}

/// Map a `reqwest` failure into a stable transport category without exposing URLs.
pub(crate) fn map_transport_error(error: reqwest::Error) -> ClientError {
    let kind = if error.is_timeout() {
        TransportErrorKind::Timeout
    } else if error.is_connect() {
        TransportErrorKind::Connect
    } else if error.is_body() {
        TransportErrorKind::Body
    } else {
        TransportErrorKind::Request
    };
    let message = sanitize_server_message(&error.without_url().to_string(), &[]);
    ClientError::Transport { kind, message }
}

/// Extract and sanitize `code` / `message` from a gateway error body.
///
/// Non-JSON bodies, and JSON error bodies whose message is not a string, contribute nothing.
fn parse_error_body(body: &[u8], secrets: &[&str]) -> (Option<String>, Option<String>) {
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

/// The fields a session payload must have after envelope removal.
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
            created_at: wire_timestamp_to_millis(self.created_at)?,
            updated_at: wire_timestamp_to_millis(self.updated_at)?,
        })
    }
}

fn wire_timestamp_to_millis(value: Option<WireTimestamp>) -> Result<i64, ClientError> {
    match value {
        None => Ok(0),
        Some(WireTimestamp::Millis(millis)) => Ok(millis),
        Some(WireTimestamp::Text(text)) => parse_rfc3339_millis(&text).ok_or_else(|| {
            ClientError::InvalidResponse(
                "session timestamp is not a valid RFC 3339 instant".to_owned(),
            )
        }),
    }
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

fn parse_auth_payload(value: Value) -> Result<(String, AuthUser), ClientError> {
    let payload = unwrap_envelope(value)?;
    let auth: AuthPayload = serde_json::from_value(payload).map_err(|_| invalid_auth())?;
    if !auth.token.is_empty() && !Token::is_valid(&auth.token) {
        return Err(ClientError::InvalidResponse(
            "auth response contains an invalid token".to_owned(),
        ));
    }
    Ok((auth.token, auth.user))
}

fn parse_session(value: Value) -> Result<SessionSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireSession = serde_json::from_value(payload).map_err(|_| invalid_session())?;
    wire.into_summary()
}

fn parse_session_list(value: Value) -> Result<SessionListResponse, ClientError> {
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

    #[test]
    fn token_debug_is_redacted() {
        let token = Token("chiron_super_secret_value".to_owned());
        let debug = format!("{token:?}");
        assert!(!debug.contains("chiron_super_secret_value"));
        assert_eq!(debug, REDACTED);
        assert!(Token::is_valid("chiron_abc-123"));
        assert!(!Token::is_valid(""));
        assert!(!Token::is_valid("has space"));
        assert!(!Token::is_valid("line\nbreak"));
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
}
