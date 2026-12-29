//! Native SSE transport: `GET /v1/events` with bearer auth and reconnects on clean EOF.

use std::time::Duration;

use futures_util::stream;
use reqwest::Response;
use reqwest::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};

use crate::client::EventStream;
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
    async fn next_event(&mut self, max_bytes: usize) -> Result<Option<SseEvent>, ClientError> {
        loop {
            if let Some(event) = self.parser.pop_event() {
                return Ok(Some(event));
            }
            match self.response.chunk().await {
                Ok(Some(chunk)) => self.parser.feed(&chunk, max_bytes)?,
                Ok(None) => return Ok(None),
                Err(error) => return Err(map_transport_error(error)),
            }
        }
    }

    fn last_event_id(&self) -> Option<&str> {
        self.parser.last_event_id()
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
    connection: Option<EventConnection>,
    session_id: Option<String>,
    last_event_id: Option<String>,
    reconnect_delay: Duration,
    finished: bool,
}

/// What one poll of the active connection produced.
enum Step {
    Item(Result<Option<SseEvent>, ClientError>),
    NoConnection,
}

/// Wrap an already-open connection in a stream that reconnects after a clean EOF.
///
/// Clean EOF waits `sse_reconnect_delay` and reconnects with `Last-Event-ID`. Read errors
/// and failed reconnect attempts are yielded once as `Err` and finish the stream.
pub(crate) fn event_stream(
    client: HttpChironClient,
    connection: EventConnection,
    session_id: Option<String>,
) -> EventStream {
    let state = SseState {
        reconnect_delay: client.config_ref().sse_reconnect_delay(),
        client,
        connection: Some(connection),
        session_id,
        last_event_id: None,
        finished: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        let item = next_event(&mut state).await?;
        Some((item, state))
    }))
}

async fn next_event(state: &mut SseState) -> Option<Result<SseEvent, ClientError>> {
    loop {
        if state.finished {
            return None;
        }
        let max_bytes = state.client.config_ref().max_response_bytes();
        let step = match state.connection.as_mut() {
            Some(connection) => Step::Item(connection.next_event(max_bytes).await),
            None => Step::NoConnection,
        };
        match step {
            Step::Item(Ok(Some(event))) => {
                if let Some(id) = &event.id {
                    state.last_event_id = Some(id.clone());
                }
                return Some(Ok(event));
            }
            Step::Item(Ok(None)) => {
                let last_id = state
                    .connection
                    .take()
                    .and_then(|connection| connection.last_event_id().map(str::to_owned));
                if last_id.is_some() {
                    state.last_event_id = last_id;
                }
                tokio::time::sleep(state.reconnect_delay).await;
                match open_event_stream(
                    &state.client,
                    state.session_id.as_deref(),
                    state.last_event_id.as_deref(),
                )
                .await
                {
                    Ok(connection) => state.connection = Some(connection),
                    Err(error) => {
                        state.finished = true;
                        return Some(Err(error));
                    }
                }
            }
            Step::Item(Err(error)) => {
                state.connection = None;
                state.finished = true;
                return Some(Err(error));
            }
            Step::NoConnection => {
                match open_event_stream(
                    &state.client,
                    state.session_id.as_deref(),
                    state.last_event_id.as_deref(),
                )
                .await
                {
                    Ok(connection) => state.connection = Some(connection),
                    Err(error) => {
                        state.finished = true;
                        return Some(Err(error));
                    }
                }
            }
        }
    }
}
