//! Native HTTP transport for [`ChironClient`].
//!
//! Wire format, auth state, error redaction, and response parsing live in
//! [`crate::protocol`] so the browser transport shares them exactly.

use std::fmt;

use async_trait::async_trait;
use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Method, Response};
use serde_json::Value;
use url::Url;

use crate::client::{
    ChironClient, EventStream, MessageListResponse, MessageSummary, TurnResult, UserPreferences,
};
use crate::config::ClientConfig;
use crate::error::{ClientError, TransportErrorKind};
use crate::protocol::{
    self, AuthState, RequestAuth, Token, parse_auth_payload, parse_json_body, parse_message,
    parse_message_list, parse_preferences, parse_session, parse_session_list, parse_turn_result,
    sanitize_server_message,
};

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
        let used_token = auth.resolve(&self.auth)?;
        if let Some(token) = &used_token {
            let value = HeaderValue::from_str(&token.bearer_value()).map_err(|_| {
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

    async fn send_json(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
        body: Vec<u8>,
        extra_secrets: &[&str],
    ) -> Result<Value, ClientError> {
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

    /// Send a JSON body and accept any 2xx response without reading or interpreting it.
    async fn post_json_ignoring_response(
        &self,
        url: Url,
        body: Vec<u8>,
    ) -> Result<(), ClientError> {
        let _response = self
            .execute(Method::POST, url, RequestAuth::Stored, Some(body), &[])
            .await?;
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
        parse_json_body(&bytes)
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
        self.auth
            .map_http_error(status.as_u16(), body.as_deref(), used_token, extra_secrets)
    }
}

#[async_trait]
impl ChironClient for HttpChironClient {
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
        let body = protocol::bootstrap_local_body()?;
        let value = self
            .send_json(
                Method::POST,
                protocol::auth_endpoint(&self.config),
                RequestAuth::None,
                body,
                &[],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.auth.store_issued_token(token, user)
    }

    async fn login(&self, identifier: &str, password: &str) -> Result<AuthUser, ClientError> {
        // The contract DTO carries the login identifier in its `email` field; the gateway
        // resolves that field as the identifier (email first, then username).
        let body = protocol::password_login_body(identifier, password)?;
        let value = self
            .send_json(
                Method::POST,
                protocol::auth_endpoint(&self.config),
                RequestAuth::None,
                body,
                &[password],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.auth.store_issued_token(token, user)
    }

    async fn current_session(&self) -> Result<AuthUser, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::auth_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        if !token.is_empty() {
            self.auth.set(Token::new(token));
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
            protocol::auth_endpoint(&self.config),
            RequestAuth::Token(&token),
        )
        .await
    }

    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::sessions_page_endpoint(&self.config, limit, offset),
                RequestAuth::Stored,
            )
            .await?;
        parse_session_list(value)
    }

    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError> {
        let body = protocol::create_session_body(request)?;
        let value = self
            .send_json(
                Method::POST,
                protocol::sessions_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_session(value)
    }

    async fn get_session(&self, id: &str) -> Result<SessionSummary, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::session_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_session(value)
    }

    async fn delete_session(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            Method::DELETE,
            protocol::session_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary, ClientError> {
        let body = protocol::rename_session_body(title)?;
        let value = self
            .send_json(
                Method::PATCH,
                protocol::session_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_session(value)
    }

    async fn get_preferences(&self) -> Result<UserPreferences, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::preferences_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_preferences(value)
    }

    async fn save_preferences(
        &self,
        preferences: &UserPreferences,
    ) -> Result<UserPreferences, ClientError> {
        let body = protocol::save_preferences_body(preferences)?;
        let value = self
            .send_json(
                Method::PUT,
                protocol::preferences_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_preferences(value)
    }

    async fn list_messages(&self, session_id: &str) -> Result<MessageListResponse, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::messages_endpoint(&self.config, session_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_message_list(value)
    }

    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError> {
        let body = protocol::send_message_body(content)?;
        let value = self
            .send_json(
                Method::POST,
                protocol::messages_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_message(value)
    }

    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError> {
        let body = protocol::run_turn_body()?;
        let value = self
            .send_json(
                Method::POST,
                protocol::turns_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_turn_result(value)
    }

    async fn cancel_turn(&self, session_id: &str) -> Result<(), ClientError> {
        let body = protocol::cancel_turn_body()?;
        self.post_json_ignoring_response(
            protocol::cancel_turn_endpoint(&self.config, session_id),
            body,
        )
        .await
    }

    async fn respond_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        decision: &str,
        arguments: Option<serde_json::Value>,
        reason: Option<&str>,
    ) -> Result<(), ClientError> {
        let body = protocol::respond_approval_body(decision, arguments.as_ref(), reason)?;
        self.post_json_ignoring_response(
            protocol::approval_endpoint(&self.config, session_id, tool_call_id),
            body,
        )
        .await
    }

    async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
        let connection = crate::native_sse::open_event_stream(self, None, None).await?;
        Ok(crate::native_sse::event_stream(
            self.clone(),
            connection,
            None,
        ))
    }

    async fn subscribe_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<EventStream, ClientError> {
        let connection = crate::native_sse::open_event_stream(self, Some(session_id), None).await?;
        Ok(crate::native_sse::event_stream(
            self.clone(),
            connection,
            Some(session_id.to_owned()),
        ))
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
