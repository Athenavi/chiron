//! Client layer between Chiron UIs / shells and the `chiron-gateway` HTTP API.
//!
//! The crate exposes one transport-agnostic async trait, [`ChironClient`], and two kinds of
//! implementation:
//!
//! - native builds get `HttpChironClient`, a `reqwest`-based HTTP/SSE client;
//! - wasm32 builds get `UnavailableClient`, which implements the same trait and returns
//!   [`ClientError::Unsupported`] from every network operation (no browser transport yet).
//!
//! Public data types are reused from `chiron-contract` ([`AuthUser`], [`SessionSummary`],
//! [`SessionListResponse`], [`CreateSessionRequest`]) and re-exported here so UI crates do
//! not need a direct dependency on the contract crate. The client speaks the gateway's
//! current wire format internally: `{ "success": true, "data": ... }` envelopes, the
//! contract login body (its `email` field carries the identifier, which the gateway resolves
//! as email or username), and `items`/RFC 3339 session records. Bare contract-shaped
//! payloads are accepted as well, which keeps the client usable while the gateway converges
//! on the contract DTOs.
//!
//! Security properties of the transport:
//!
//! - session tokens are held privately, never placed in URLs, and redacted from `Debug`;
//! - the bearer token is only sent in the `Authorization` header of the configured gateway;
//! - base URLs are validated (`http`/`https`, no userinfo, query, or fragment);
//! - requests have total and connect timeouts, response bodies and SSE events have size
//!   limits, and redirects are not followed;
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
mod sse;

#[cfg(not(target_arch = "wasm32"))]
mod http;
#[cfg(not(target_arch = "wasm32"))]
mod native_sse;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};

pub use crate::client::{ChironClient, EventStream};
pub use crate::config::{
    ClientConfig, DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_REQUEST_TIMEOUT,
    DEFAULT_SSE_RECONNECT_DELAY,
};
pub use crate::error::{ClientError, TransportErrorKind};
pub use crate::sse::SseEvent;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::http::HttpChironClient;
#[cfg(target_arch = "wasm32")]
pub use crate::wasm::UnavailableClient;
