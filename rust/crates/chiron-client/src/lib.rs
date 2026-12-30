//! Client layer between Chiron UIs / shells and the `chiron-gateway` HTTP API.
//!
//! The crate exposes one transport-agnostic async trait, [`ChironClient`], and one HTTP/SSE
//! implementation, [`HttpChironClient`], on every target:
//!
//! - native builds use `reqwest` for HTTP and SSE, with a separate connect timeout, no
//!   redirects, and no system proxy;
//! - wasm32 builds use the browser Fetch API with an `AbortController` total timeout and
//!   `ReadableStream` bodies for finite responses and SSE (never `EventSource`, so the
//!   bearer token stays in the `Authorization` header). Browser fetch has no separate
//!   connect timeout or proxy control, and the gateway must allow the web origin through
//!   CORS for `Authorization` (plus `Cache-Control` and `Last-Event-ID` for SSE).
//!
//! Public data types are reused from `chiron-contract` ([`AuthUser`], [`SessionSummary`],
//! [`SessionListResponse`], [`CreateSessionRequest`]) and re-exported here so UI crates do
//! not need a direct dependency on the contract crate. Message DTOs ([`MessageSummary`],
//! [`MessageListResponse`]) and the turn DTO ([`TurnResult`]) are owned by this crate and
//! re-exported from the crate root.
//! The client speaks the gateway's current wire format internally:
//! `{ "success": true, "data": ... }` envelopes, the contract login body (its `email`
//! field carries the identifier, which the gateway resolves as email or username), and
//! `items`/RFC 3339 session and message records. Bare contract-shaped payloads (camelCase
//! fields and millisecond timestamps) are accepted as well, which keeps the client usable
//! while the gateway converges on the contract DTOs.
//!
//! `POST /v1/sessions/{id}/turns` starts one agent turn for the stored transcript and
//! returns a [`TurnResult`] containing the assistant/tool messages the turn produced. It is
//! a blocking request until the turn reaches a terminal state; [`ChironClient::subscribe_events_for_session`]
//! opens a session-scoped `GET /v1/events?session_id=...` SSE stream whose `data` frames are
//! complete `RunEvent` JSON objects, so a UI can render `type = "text"` deltas while
//! `run_turn` is still in flight and reconcile with the persisted messages when it returns.
//! [`ChironClient::subscribe_events`] keeps the original unscoped `/v1/events` behavior.
//!
//! Security properties of the transport:
//!
//! - session tokens are held privately, never placed in URLs, and redacted from `Debug`;
//! - the bearer token is only sent in the `Authorization` header of the configured gateway;
//! - base URLs are validated (`http`/`https`, no userinfo, query, or fragment);
//! - requests have a total timeout (native builds also apply a connect timeout), response
//!   bodies and SSE events have size limits, redirects are not followed, and the browser
//!   transport rejects opaque or redirected responses;
//! - server error messages are redacted (known secrets plus token-like substrings) and
//!   truncated before becoming part of [`ClientError::HttpStatus`] or
//!   [`ClientError::Unauthenticated`].
//!
//! ```no_run
//! use chiron_client::{ChironClient, ClientConfig, CreateSessionRequest, HttpChironClient};
//!
//! # async fn demo() -> Result<(), chiron_client::ClientError> {
//! let config = ClientConfig::new("http://127.0.0.1:8787")?;
//! let client = HttpChironClient::new(config)?;
//! let owner = client.bootstrap_local().await?;
//! let summary = client.create_session(&CreateSessionRequest::new("hello")).await?;
//! let _ = (owner, summary);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod client;
mod config;
mod error;
mod protocol;
mod sse;

#[cfg(not(target_arch = "wasm32"))]
mod http;
#[cfg(not(target_arch = "wasm32"))]
mod native_sse;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};

pub use crate::client::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, ChironClient, DEFAULT_LANGUAGE, DEFAULT_THEME,
    EventStream, LANGUAGE_AR, LANGUAGE_EN_US, LANGUAGE_ZH_CN, MessageListResponse, MessageSummary,
    MessageToolCall, THEME_DARK, THEME_LIGHT, TurnResult, UserPreferences,
    subscribe_events_for_session,
};
pub use crate::config::{
    ClientConfig, DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_REQUEST_TIMEOUT,
    DEFAULT_SSE_RECONNECT_DELAY,
};
pub use crate::error::{ClientError, TransportErrorKind};
pub use crate::sse::SseEvent;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::http::HttpChironClient;
#[cfg(target_arch = "wasm32")]
pub use crate::wasm::HttpChironClient;
