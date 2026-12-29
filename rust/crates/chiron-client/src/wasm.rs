//! wasm32 placeholder backend.
//!
//! There is no browser HTTP transport in this crate yet. [`UnavailableClient`] implements
//! the full [`ChironClient`] trait so UI code can compile and link for wasm32, but every
//! network operation fails explicitly with [`ClientError::Unsupported`] instead of
//! pretending to succeed.

use async_trait::async_trait;
use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};

use crate::client::{ChironClient, EventStream};
use crate::config::ClientConfig;
use crate::error::ClientError;

/// A wasm32 client with no transport: every operation returns [`ClientError::Unsupported`].
///
/// It keeps the validated [`ClientConfig`] so callers can construct it the same way as the
/// native client. Dropping in a browser transport later only requires a new implementation
/// of [`ChironClient`]; the trait and DTO surface stay unchanged.
#[derive(Debug, Clone)]
pub struct UnavailableClient {
    config: ClientConfig,
}

impl UnavailableClient {
    /// Create the placeholder for `config`; this performs no network work.
    pub fn new(config: ClientConfig) -> Self {
        Self { config }
    }

    /// The configuration this client was created with.
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }
}

fn unsupported() -> ClientError {
    ClientError::Unsupported(
        "the wasm32 build of chiron-client has no HTTP transport yet".to_owned(),
    )
}

#[async_trait(?Send)]
impl ChironClient for UnavailableClient {
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
        Err(unsupported())
    }

    async fn login(&self, _identifier: &str, _password: &str) -> Result<AuthUser, ClientError> {
        Err(unsupported())
    }

    async fn current_session(&self) -> Result<AuthUser, ClientError> {
        Err(unsupported())
    }

    async fn logout(&self) -> Result<(), ClientError> {
        Err(unsupported())
    }

    async fn list_sessions(
        &self,
        _limit: u32,
        _offset: u32,
    ) -> Result<SessionListResponse, ClientError> {
        Err(unsupported())
    }

    async fn create_session(
        &self,
        _request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError> {
        Err(unsupported())
    }

    async fn get_session(&self, _id: &str) -> Result<SessionSummary, ClientError> {
        Err(unsupported())
    }

    async fn delete_session(&self, _id: &str) -> Result<(), ClientError> {
        Err(unsupported())
    }

    async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
        Err(unsupported())
    }

    fn is_authenticated(&self) -> bool {
        false
    }
}
