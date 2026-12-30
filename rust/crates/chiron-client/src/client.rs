//! Transport-agnostic client trait and event stream alias.

use std::pin::Pin;

use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::error::ClientError;
use crate::sse::SseEvent;

/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`] and
/// [`ChironClient::subscribe_events_for_session`].
///
/// On native targets the stream is `Send`; on wasm32 it is a plain boxed stream so the
/// same trait definition works without threads.
#[cfg(not(target_arch = "wasm32"))]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + Send + 'static>>;
/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`] and
/// [`ChironClient::subscribe_events_for_session`].
#[cfg(target_arch = "wasm32")]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + 'static>>;

/// `chiron-light` theme wire value, matching `chiron-ui`'s `ThemeName` serialization.
pub const THEME_LIGHT: &str = "chiron-light";
/// `chiron-dark` theme wire value, matching `chiron-ui`'s `ThemeName` serialization.
pub const THEME_DARK: &str = "chiron-dark";
/// Theme values accepted by the gateway's preferences API.
pub const AVAILABLE_THEMES: [&str; 2] = [THEME_LIGHT, THEME_DARK];
/// Default theme: Chiron Dark, matching the desktop and web shell boot defaults.
pub const DEFAULT_THEME: &str = THEME_DARK;
/// `zh-CN` language wire value.
pub const LANGUAGE_ZH_CN: &str = "zh-CN";
/// `en-US` language wire value.
pub const LANGUAGE_EN_US: &str = "en-US";
/// `ar` language wire value (right-to-left).
pub const LANGUAGE_AR: &str = "ar";
/// Language values accepted by the gateway's preferences API (in settings display order).
pub const AVAILABLE_LANGUAGES: [&str; 3] = [LANGUAGE_ZH_CN, LANGUAGE_EN_US, LANGUAGE_AR];
/// Default language: Simplified Chinese, matching the desktop and web shell boot defaults.
pub const DEFAULT_LANGUAGE: &str = LANGUAGE_ZH_CN;

/// Per-user UI preferences: the DTO of `GET /v1/preferences` and `PUT /v1/preferences`.
///
/// `Default` gives the same safe values the gateway returns when a user has never saved
/// preferences (Chiron Dark and `zh-CN`). `save_preferences` sends the struct verbatim;
/// the gateway validates it and rejects unknown values with HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferences {
    /// Theme wire value, one of [`AVAILABLE_THEMES`].
    pub theme: String,
    /// Language wire value, one of [`AVAILABLE_LANGUAGES`].
    pub language: String,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_owned(),
            language: DEFAULT_LANGUAGE.to_owned(),
        }
    }
}

impl UserPreferences {
    /// Build preferences from a theme and language wire value.
    pub fn new(theme: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            theme: theme.into(),
            language: language.into(),
        }
    }

    /// Whether both values are ones the gateway accepts.
    pub fn is_valid(&self) -> bool {
        AVAILABLE_THEMES.contains(&self.theme.as_str())
            && AVAILABLE_LANGUAGES.contains(&self.language.as_str())
    }
}

/// One message in a session transcript.
///
/// The gateway returns `created_at` as an RFC 3339 string; the client converts it to Unix
/// milliseconds. Serialized field names are camelCase (`sessionId`, `createdAt`), matching
/// the contract DTOs. Empty optional tool fields are omitted when serialized, so transcripts
/// without tool calls keep their original wire shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSummary {
    /// Message id.
    pub id: String,
    /// Id of the session that owns the message.
    pub session_id: String,
    /// Position of the message within its session, starting at 1 and increasing by one.
    pub seq: i64,
    /// Message role, for example `user` or `assistant`.
    pub role: String,
    /// Message body, preserved verbatim by the gateway.
    pub content: String,
    /// Creation time as Unix milliseconds.
    pub created_at: i64,
    /// Tool calls made by this assistant message, in conversation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<MessageToolCall>,
    /// Tool call id answered by this tool-result message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Whether this tool-result message represents an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// One historical tool call attached to an assistant message.
///
/// `arguments` is the raw JSON string preserved verbatim by the gateway; the UI is responsible
/// for any display truncation. Serialized field names are already lower-case in camelCase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageToolCall {
    /// Tool call id.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments string, preserved verbatim.
    pub arguments: String,
}

/// A session transcript, in the order returned by the gateway (ascending `seq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListResponse {
    /// Messages ordered by [`MessageSummary::seq`].
    #[serde(default)]
    pub messages: Vec<MessageSummary>,
    /// Total number of messages in the session (not just this page).
    #[serde(default)]
    pub total: usize,
}

impl MessageListResponse {
    /// Build a response for `messages` with `total` set to their count.
    pub fn new(messages: Vec<MessageSummary>) -> Self {
        let total = messages.len();
        Self { messages, total }
    }

    /// Replace the total message count reported by the server.
    pub fn with_total(mut self, total: usize) -> Self {
        self.total = total;
        self
    }
}

/// Result of one model turn started by [`ChironClient::run_turn`].
///
/// `status` is the gateway's terminal value: `completed`, `failed`, or `cancelled`.
/// `messages` holds only the assistant/tool messages generated by this turn (not the whole
/// transcript); `error` carries redacted failure detail when the gateway reported one.
/// Serialized field names are camelCase, matching the other client DTOs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResult {
    /// Identifier of the turn.
    pub turn_id: String,
    /// Terminal turn status: `completed`, `failed`, or `cancelled`.
    pub status: String,
    /// Assistant and tool messages generated during the turn.
    pub messages: Vec<MessageSummary>,
    /// Number of prompt tokens consumed by the turn.
    pub input_tokens: u64,
    /// Number of completion tokens produced by the turn.
    pub output_tokens: u64,
    /// Redacted failure detail reported by the gateway, if any.
    pub error: Option<String>,
}

/// Asynchronous operations a UI or shell needs from the Chiron gateway.
///
/// The trait is transport-agnostic: every target uses `HttpChironClient`, which is
/// `reqwest`-based on native builds and Fetch/`ReadableStream`-based on wasm32. Methods
/// return `chiron-contract` DTOs, except for the client-owned [`MessageSummary`] and
/// [`MessageListResponse`] message types; session tokens stay inside the implementation
/// and are never returned to callers.
///
/// Authentication state:
/// - a successful [`login`](Self::login) or [`bootstrap_local`](Self::bootstrap_local)
///   stores the issued token and replaces any previous token;
/// - an authenticated request that receives HTTP 401 drops the token it used and returns
///   [`ClientError::Unauthenticated`]; later authenticated calls fail locally until the
///   caller signs in again;
/// - [`logout`](Self::logout) drops the local token before contacting the gateway, so the
///   client is signed out even if the request fails or is cancelled;
/// - a failed `login` / `bootstrap_local` (HTTP 401) does not discard a token that is
///   already held, because no token was sent for that request.
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
pub trait ChironClient: Send + Sync {
    /// Local owner bootstrap: `POST /v1/auth/session` with the contract's local-mode body.
    ///
    /// Returns the owner and stores the issued token. A 401 (bootstrap disabled or local
    /// credentials required by the server) is reported as [`ClientError::Unauthenticated`].
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError>;

    /// Password login: `POST /v1/auth/session` with an identifier (email or username) and
    /// a password. The wire body is the contract `AuthSessionRequest`, whose `email` field
    /// carries the identifier for the gateway to resolve.
    ///
    /// On success the issued token replaces any previous token and the user is returned.
    /// Wrong credentials are reported as [`ClientError::Unauthenticated`] without discarding
    /// a token that is already held.
    async fn login(&self, identifier: &str, password: &str) -> Result<AuthUser, ClientError>;

    /// Read the current session: `GET /v1/auth/session` using the stored bearer token.
    ///
    /// A 401 drops the stored token. Calling this without a stored token fails locally with
    /// [`ClientError::Unauthenticated`].
    async fn current_session(&self) -> Result<AuthUser, ClientError>;

    /// Log out: drop the local token and send `DELETE /v1/auth/session` when one was held.
    ///
    /// The local token is removed before the request is sent, so the client is signed out
    /// even when the request fails or is cancelled. Without a held token this is a no-op
    /// that returns `Ok(())` without contacting the gateway.
    async fn logout(&self) -> Result<(), ClientError>;

    /// List sessions: `GET /v1/sessions?limit=&offset=`.
    ///
    /// Pagination bounds are enforced by the gateway and surface as
    /// [`ClientError::HttpStatus`].
    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError>;

    /// Create a session: `POST /v1/sessions`.
    ///
    /// The returned summary reflects the server's record. The current gateway does not
    /// persist `model`, so `SessionSummary::model` is `None` even when a model was requested.
    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError>;

    /// Read a session by id: `GET /v1/sessions/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded.
    async fn get_session(&self, id: &str) -> Result<SessionSummary, ClientError>;

    /// Delete a session by id: `DELETE /v1/sessions/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded.
    async fn delete_session(&self, id: &str) -> Result<(), ClientError>;

    /// Rename a session: `PATCH /v1/sessions/{id}` with `{"title":"..."}`.
    ///
    /// The gateway trims the title and enforces the session title limit; a blank, missing,
    /// or too-long title is rejected with HTTP 400 and leaves the session unchanged. The id
    /// is treated as one opaque path segment and percent-encoded. The updated session summary
    /// is returned. A 401 drops the stored token and returns [`ClientError::Unauthenticated`];
    /// other gateway failures (400, 403, 404, 500) keep the token and map to
    /// [`ClientError::HttpStatus`].
    async fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary, ClientError>;

    /// Read the signed-in user's UI preferences: `GET /v1/preferences`.
    ///
    /// Missing fields or values the client does not recognize are parsed as the safe defaults
    /// ([`UserPreferences::default`]), so a newer or older gateway cannot inject a theme the UI
    /// cannot render. A 401 drops the stored token and returns [`ClientError::Unauthenticated`];
    /// other gateway failures map to [`ClientError::HttpStatus`].
    async fn get_preferences(&self) -> Result<UserPreferences, ClientError>;

    /// Save the signed-in user's UI preferences: `PUT /v1/preferences`.
    ///
    /// The body is exactly `{"theme":"...","language":"..."}`; the gateway validates the values
    /// and rejects unknown values or fields with HTTP 400 (surfaced as
    /// [`ClientError::HttpStatus`]). The saved preferences returned by the gateway are parsed
    /// with the same fallbacks as [`ChironClient::get_preferences`]. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`].
    async fn save_preferences(
        &self,
        preferences: &UserPreferences,
    ) -> Result<UserPreferences, ClientError>;

    /// Read a session's messages: `GET /v1/sessions/{id}/messages`.
    ///
    /// The messages are returned in the gateway's order (ascending `seq`), with RFC 3339
    /// timestamps converted to Unix milliseconds. The id is treated as one opaque path
    /// segment and percent-encoded. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`].
    async fn list_messages(&self, session_id: &str) -> Result<MessageListResponse, ClientError>;

    /// Append a user message: `POST /v1/sessions/{id}/messages` with `{"content":"..."}`.
    ///
    /// The gateway validates and stores the content verbatim, and the returned summary is
    /// the message record the server created. The id is treated as one opaque path segment
    /// and percent-encoded. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`].
    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError>;

    /// Run one agent turn: `POST /v1/sessions/{id}/turns` with `{}`.
    ///
    /// The gateway executes the stored session transcript (model, tools, approvals) and
    /// returns the completed, failed, or cancelled turn with the assistant/tool messages it
    /// produced. The id is treated as one opaque path segment and percent-encoded. A 401
    /// drops the stored token and returns [`ClientError::Unauthenticated`]; gateway failures
    /// such as 404 or 503 keep the token and map to [`ClientError::HttpStatus`].
    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError>;

    /// Request cancellation of a session's running turn:
    /// `POST /v1/sessions/{id}/cancel` with `{}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. Any 2xx response
    /// (normally 200) is accepted as "cancellation requested"; the response payload is
    /// neither interpreted nor returned. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; gateway failures such as 404 (unknown session) or
    /// 409 (no running turn) keep the token and map to [`ClientError::HttpStatus`] with the
    /// same redacted code/message as every other request.
    async fn cancel_turn(&self, session_id: &str) -> Result<(), ClientError>;

    /// Answer a pending tool approval:
    /// `POST /v1/sessions/{id}/approvals/{tool_call_id}`.
    ///
    /// `decision` must be one of `approve`, `reject`, or `edit`; any other value is rejected
    /// locally with [`ClientError::Config`] before a request is sent (the gateway validates
    /// it again). Both ids are treated as single opaque path segments and percent-encoded,
    /// so characters such as `/`, spaces, `?`, and `#` cannot change the request target.
    ///
    /// The JSON body always carries `"decision"`. `arguments` is included only when it is
    /// `Some` and is sent verbatim (including an explicit JSON `null`); `reason` is included
    /// only when it is `Some`. Any 2xx response is accepted and its payload is neither
    /// interpreted nor returned. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; gateway failures such as 400 (invalid decision or
    /// arguments), 404 (unknown session or tool call), or 409 (approval no longer pending)
    /// keep the token and map to [`ClientError::HttpStatus`] with the same redacted
    /// code/message as every other request.
    async fn respond_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        decision: &str,
        arguments: Option<serde_json::Value>,
        reason: Option<&str>,
    ) -> Result<(), ClientError>;

    /// Open the gateway event stream: `GET /v1/events` (`text/event-stream`).
    ///
    /// When a token is held it is sent as `Authorization: Bearer` (the gateway is adding
    /// `chat:read` protection to this endpoint). The call resolves once the response headers
    /// have arrived; HTTP and connection errors are returned directly. A clean server-side
    /// EOF on either transport reconnects after `ClientConfig::sse_reconnect_delay` and
    /// sends `Last-Event-ID` when an event id was seen. Read errors and failed reconnect
    /// attempts are yielded as `Err` and end the stream. A 401 while connecting or
    /// reconnecting drops the token and yields [`ClientError::Unauthenticated`]. Dropping
    /// the stream closes the connection (on wasm32 it aborts the active fetch).
    async fn subscribe_events(&self) -> Result<EventStream, ClientError>;

    /// Open the gateway event stream scoped to one session:
    /// `GET /v1/events?session_id=<percent-encoded>` (`text/event-stream`).
    ///
    /// The session id is sent as a single query value using form-url encoding, never as a
    /// path segment or raw query text, so characters such as `/`, `?`, `&`, and `#` cannot
    /// change the request target. Transport, authentication, SSE parsing, clean-EOF
    /// reconnection, and `Last-Event-ID` behavior are identical to
    /// [`subscribe_events`](Self::subscribe_events), except that reconnects keep the same
    /// `session_id` query value. A 401 while connecting or reconnecting drops the token and
    /// yields [`ClientError::Unauthenticated`]. Dropping the stream closes the connection.
    ///
    /// The gateway filters session-scoped bus events to this session while still delivering
    /// tenant- and user-level events visible to the authenticated user. Each event's `data`
    /// is a complete `RunEvent` JSON payload (for example
    /// `{"id":"turn_1:1","seq":1,"type":"text","data":{"content":"delta"}}`).
    async fn subscribe_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<EventStream, ClientError>;

    /// Whether this client currently holds a session token.
    ///
    /// This is a local check only; it does not prove that the token is still valid on the
    /// gateway.
    fn is_authenticated(&self) -> bool;
}

/// Convenience wrapper around [`ChironClient::subscribe_events_for_session`].
///
/// The returned stream has the same handshake, reconnect, `Last-Event-ID`, 401, and drop
/// semantics as the trait method.
pub async fn subscribe_events_for_session(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<EventStream, ClientError> {
    client.subscribe_events_for_session(session_id).await
}
