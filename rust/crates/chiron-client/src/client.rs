//! Transport-agnostic client trait and event stream alias.

use std::pin::Pin;

use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::error::ClientError;
use crate::sse::SseEvent;

/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`].
///
/// On native targets the stream is `Send`; on wasm32 it is a plain boxed stream so the
/// same trait definition works without threads.
#[cfg(not(target_arch = "wasm32"))]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + Send + 'static>>;
/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`].
#[cfg(target_arch = "wasm32")]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + 'static>>;

/// One message in a session transcript.
///
/// The gateway returns `created_at` as an RFC 3339 string; the client converts it to Unix
/// milliseconds. Serialized field names are camelCase (`sessionId`, `createdAt`), matching
/// the contract DTOs.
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

    /// Whether this client currently holds a session token.
    ///
    /// This is a local check only; it does not prove that the token is still valid on the
    /// gateway.
    fn is_authenticated(&self) -> bool;
}
