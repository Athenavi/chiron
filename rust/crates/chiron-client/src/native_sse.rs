//! Native SSE transport: `GET /v1/events` with bearer auth and reconnects on clean EOF.

use std::time::Duration;

use futures_util::stream;
use reqwest::Response;
use reqwest::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};

use crate::client::EventStream;
use crate::config::{
    ClientTransportPolicy, sse_backoff_delay, sse_idle_timeout_error, sse_jitter_seed,
    sse_reconnect_base,
};
use crate::error::{ClientError, TransportErrorKind};
use crate::http::{HttpChironClient, map_transport_error};
use crate::protocol::{
    EVENT_STREAM_MIME, LAST_EVENT_ID_HEADER, events_endpoint, events_for_session_endpoint,
    validate_last_event_id,
};
use crate::sse::{SseEvent, SseParser};

/// One open `text/event-stream` response and its incremental parser.
pub(crate) struct EventConnection {
    response: Response,
    parser: SseParser,
}

impl EventConnection {
    async fn next_event(
        &mut self,
        max_bytes: usize,
        idle_timeout: Duration,
    ) -> Result<Option<SseEvent>, ClientError> {
        loop {
            if let Some(event) = self.parser.pop_event() {
                return Ok(Some(event));
            }
            match tokio::time::timeout(idle_timeout, self.response.chunk()).await {
                Ok(Ok(Some(chunk))) => self.parser.feed(&chunk, max_bytes)?,
                Ok(Ok(None)) => return Ok(None),
                Ok(Err(error)) => return Err(map_transport_error(error)),
                Err(_) => return Err(sse_idle_timeout_error(idle_timeout)),
            }
        }
    }

    fn last_event_id(&self) -> Option<&str> {
        self.parser.last_event_id()
    }

    fn retry_delay(&self) -> Option<Duration> {
        self.parser.retry_delay()
    }
}

/// Open `GET /v1/events` (or `/v1/events?session_id=...`), validating the status and content
/// type before returning.
///
/// A held token is sent as `Authorization: Bearer`; `Last-Event-ID` is added on reconnects.
/// A 401 clears the token used for this attempt and maps to [`ClientError::Unauthenticated`].
pub(crate) async fn open_event_stream(
    client: &HttpChironClient,
    session_id: Option<&str>,
    last_event_id: Option<&str>,
) -> Result<EventConnection, ClientError> {
    let config = client.config_ref();
    let url = match session_id {
        Some(session_id) => events_for_session_endpoint(config, session_id),
        None => events_endpoint(config),
    };
    let mut builder = client
        .http_ref()
        .get(url)
        .header(ACCEPT, EVENT_STREAM_MIME)
        .header(CACHE_CONTROL, "no-cache");
    if let Some(last_event_id) = last_event_id {
        validate_last_event_id(last_event_id)?;
        builder = builder.header(LAST_EVENT_ID_HEADER, last_event_id);
    }
    let token = client.auth_token();
    if let Some(token) = &token {
        let value = HeaderValue::from_str(&token.bearer_value()).map_err(|_| {
            ClientError::InvalidResponse(
                "stored session token cannot be sent as a bearer header".to_owned(),
            )
        })?;
        builder = builder.header(AUTHORIZATION, value);
    }

    // Bound the handshake (connect + response headers); the stream itself may stay open.
    let timeout = config.request_timeout();
    let response = match tokio::time::timeout(timeout, builder.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(map_transport_error(error)),
        Err(_) => {
            return Err(ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                message: format!(
                    "event stream handshake timed out after {} ms",
                    timeout.as_millis()
                ),
            });
        }
    };
    if !response.status().is_success() {
        return Err(client.map_http_error(response, token.as_ref(), &[]).await);
    }
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .unwrap_or("");
    if !mime.eq_ignore_ascii_case(EVENT_STREAM_MIME) {
        return Err(ClientError::InvalidResponse(
            "event stream response is not `text/event-stream`".to_owned(),
        ));
    }
    Ok(EventConnection {
        response,
        parser: SseParser::new(),
    })
}

struct SseState {
    client: HttpChironClient,
    policy: ClientTransportPolicy,
    connection: Option<EventConnection>,
    session_id: Option<String>,
    last_event_id: Option<String>,
    server_retry: Option<Duration>,
    reconnect_attempts: u32,
    last_reconnect_error: Option<ClientError>,
    jitter_seed: u64,
    finished: bool,
}

/// Whether a stream error may be retried by reconnecting with `Last-Event-ID`.
///
/// Authentication, authorization, malformed responses, and size violations are terminal.
/// Transport failures and retryable HTTP statuses (429 and 5xx) are transient.
fn is_retryable_stream_error(error: &ClientError) -> bool {
    match error {
        ClientError::Transport { .. } => true,
        ClientError::HttpStatus { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}

/// Wrap an already-open connection in a stream that reconnects after a clean EOF or a
/// transient read/reconnect failure.
///
/// Reconnect attempts use bounded exponential backoff with jitter. The attempt counter
/// resets only after a real event is delivered; repeated empty connections eventually stop
/// with the last error. Authentication and protocol errors remain terminal.
pub(crate) fn event_stream(
    client: HttpChironClient,
    connection: EventConnection,
    session_id: Option<String>,
) -> EventStream {
    let policy = client.config_ref().policy().clone();
    let state = SseState {
        client,
        policy,
        connection: Some(connection),
        session_id,
        last_event_id: None,
        server_retry: None,
        reconnect_attempts: 0,
        last_reconnect_error: None,
        jitter_seed: sse_jitter_seed(),
        finished: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        let item = next_event(&mut state).await?;
        Some((item, state))
    }))
}

async fn reconnect(state: &mut SseState) -> Option<Result<SseEvent, ClientError>> {
    loop {
        if state.reconnect_attempts >= state.policy.sse_reconnect_max_attempts() {
            state.finished = true;
            let error =
                state
                    .last_reconnect_error
                    .take()
                    .unwrap_or_else(|| ClientError::Transport {
                        kind: TransportErrorKind::Request,
                        message: "event stream reconnect attempts exhausted".to_owned(),
                    });
            return Some(Err(error));
        }
        let base = sse_reconnect_base(
            state.server_retry,
            state.policy.sse_reconnect_delay(),
            state.policy.sse_reconnect_max_delay(),
        );
        let delay = sse_backoff_delay(
            base,
            state.policy.sse_reconnect_max_delay(),
            state.reconnect_attempts,
            state.jitter_seed,
        );
        tokio::time::sleep(delay).await;
        state.reconnect_attempts = state.reconnect_attempts.saturating_add(1);
        match open_event_stream(
            &state.client,
            state.session_id.as_deref(),
            state.last_event_id.as_deref(),
        )
        .await
        {
            Ok(connection) => {
                state.connection = Some(connection);
                return None;
            }
            Err(error) => {
                if !is_retryable_stream_error(&error) {
                    state.finished = true;
                    return Some(Err(error));
                }
                state.last_reconnect_error = Some(error);
            }
        }
    }
}

async fn next_event(state: &mut SseState) -> Option<Result<SseEvent, ClientError>> {
    loop {
        if state.finished {
            return None;
        }
        if let Some(connection) = state.connection.as_mut() {
            let max_bytes = state.policy.max_sse_event_bytes();
            let idle_timeout = state.policy.sse_idle_timeout();
            let step = connection.next_event(max_bytes, idle_timeout).await;
            state.server_retry = connection.retry_delay().or(state.server_retry);
            match step {
                Ok(Some(event)) => {
                    if let Some(id) = &event.id {
                        state.last_event_id = Some(id.clone());
                    }
                    state.reconnect_attempts = 0;
                    state.last_reconnect_error = None;
                    return Some(Ok(event));
                }
                Ok(None) => {
                    if let Some(connection) = state.connection.take() {
                        if let Some(retry) = connection.retry_delay() {
                            state.server_retry = Some(retry);
                        }
                        if let Some(id) = connection.last_event_id() {
                            state.last_event_id = Some(id.to_owned());
                        }
                    }
                    if let Some(outcome) = reconnect(state).await {
                        return Some(outcome);
                    }
                }
                Err(error) => {
                    state.connection = None;
                    if !is_retryable_stream_error(&error) {
                        state.finished = true;
                        return Some(Err(error));
                    }
                    state.last_reconnect_error = Some(error);
                    if let Some(outcome) = reconnect(state).await {
                        return Some(outcome);
                    }
                }
            }
        } else if let Some(outcome) = reconnect(state).await {
            return Some(outcome);
        }
    }
}
