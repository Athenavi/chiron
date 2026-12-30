#![cfg(not(target_arch = "wasm32"))]

mod support;

use std::time::Duration;

use chiron_client::{ChironClient, ClientConfig, ClientError, HttpChironClient};
use futures_util::StreamExt;
use serde_json::json;
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_sse_token_0123456789abcdef";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn auth_envelope() -> String {
    json!({
        "success": true,
        "data": {
            "token": TOKEN,
            "user": {
                "id": "usr_1",
                "email": "alice@example.com",
                "name": "Alice",
                "role": "member",
                "tenant_id": 1,
                "password_set": true,
                "must_change_password": false
            }
        }
    })
    .to_string()
}

fn expect_error<T>(result: Result<T, ClientError>) -> ClientError {
    match result {
        Ok(_) => panic!("expected a client error"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn event_stream_sends_bearer_header_and_parses_events() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&[
            "event: ready\ndata: gateway-ready\n\n",
            "event: message\ndata: {\"kind\":\"run_event\"}\n\n",
        ]),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");
    let mut stream = client.subscribe_events().await.expect("subscribe");

    let ready = stream
        .next()
        .await
        .expect("ready item")
        .expect("ready event");
    assert_eq!(ready.event, "ready");
    assert_eq!(ready.data, "gateway-ready");
    assert_eq!(ready.id, None);

    let message = stream
        .next()
        .await
        .expect("message item")
        .expect("message event");
    assert_eq!(message.event, "message");
    assert_eq!(message.data, "{\"kind\":\"run_event\"}");
    drop(stream);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let request = &requests[1];
    assert_eq!(request.method, "GET");
    assert_eq!(request.target, "/v1/events");
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(request.header("authorization"), Some(bearer.as_str()));
    assert_eq!(request.header("accept"), Some("text/event-stream"));
    assert_eq!(request.header("cache-control"), Some("no-cache"));
    assert!(request.body.is_empty());
}

#[tokio::test]
async fn clean_eof_reconnects_with_last_event_id_and_auth() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["id: 7\nevent: message\ndata: first\n\n"]),
        StubResponse::sse(&["id: 8\nevent: message\ndata: second\n\n"]),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_millis(20))
        .expect("delay");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let first = stream
        .next()
        .await
        .expect("first item")
        .expect("first event");
    assert_eq!(first.data, "first");
    assert_eq!(first.id.as_deref(), Some("7"));

    let second = stream
        .next()
        .await
        .expect("second item")
        .expect("second event");
    assert_eq!(second.data, "second");
    assert_eq!(second.id.as_deref(), Some("8"));
    drop(stream);

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "expected login plus two SSE connections");
    let bearer = format!("Bearer {TOKEN}");
    for request in &requests[1..] {
        assert_eq!(request.target, "/v1/events");
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert_eq!(request.header("accept"), Some("text/event-stream"));
    }
    assert_eq!(requests[1].header("last-event-id"), None);
    assert_eq!(requests[2].header("last-event-id"), Some("7"));
}

#[tokio::test]
async fn unauthorized_reconnect_clears_token_and_ends_stream() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["event: ready\ndata: gateway-ready\n\n"]),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","message":"stream unauthorized"}"#,
        ),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_millis(20))
        .expect("delay");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let ready = stream
        .next()
        .await
        .expect("ready item")
        .expect("ready event");
    assert_eq!(ready.event, "ready");

    let failure = stream
        .next()
        .await
        .expect("error item")
        .expect_err("reconnect must fail");
    assert_eq!(
        failure,
        ClientError::Unauthenticated("stream unauthorized".to_owned())
    );
    assert!(
        !client.is_authenticated(),
        "a 401 on reconnect must drop the token"
    );
    assert!(
        stream.next().await.is_none(),
        "the stream must finish after a terminal error"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(requests[2].target, "/v1/events");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
}

#[tokio::test]
async fn unauthorized_subscribe_returns_error_and_clears_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","message":"missing chat:read"}"#,
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = expect_error(client.subscribe_events().await);
    assert_eq!(
        error,
        ClientError::Unauthenticated("missing chat:read".to_owned())
    );
    assert!(!client.is_authenticated());
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        server.requests()[1].header("authorization"),
        Some(bearer.as_str())
    );
}

#[tokio::test]
async fn non_event_stream_response_is_rejected() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, r#"{"success":true,"data":{}}"#),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = expect_error(client.subscribe_events().await);
    assert!(
        matches!(&error, ClientError::InvalidResponse(message) if message == "event stream response is not `text/event-stream`"),
        "{error}"
    );
    assert!(client.is_authenticated());
}

#[tokio::test]
async fn session_subscription_encodes_the_session_id_and_parses_ready_and_run_events() {
    let session_id = "sess/1 ?x=2&y=3#frag";
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&[
            "event: ready\ndata: gateway-ready\n\n",
            "event: message\ndata: {\"id\":\"turn_1:1\",\"seq\":1,\"type\":\"text\",\"data\":{\"content\":\"Hel\"}}\n\n",
        ]),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");
    let mut stream = client
        .subscribe_events_for_session(session_id)
        .await
        .expect("session subscription");

    let ready = stream
        .next()
        .await
        .expect("ready item")
        .expect("ready event");
    assert_eq!(ready.event, "ready");
    assert_eq!(ready.data, "gateway-ready");

    let message = stream
        .next()
        .await
        .expect("message item")
        .expect("run event");
    assert_eq!(message.event, "message");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&message.data).expect("run event JSON"),
        json!({
            "id": "turn_1:1",
            "seq": 1,
            "type": "text",
            "data": { "content": "Hel" }
        })
    );
    drop(stream);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let request = &requests[1];
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.target,
        "/v1/events?session_id=sess%2F1+%3Fx%3D2%26y%3D3%23frag"
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(request.header("authorization"), Some(bearer.as_str()));
    assert_eq!(request.header("accept"), Some("text/event-stream"));
    assert_eq!(request.header("cache-control"), Some("no-cache"));
    assert!(request.body.is_empty());
}

#[tokio::test]
async fn session_subscription_reconnects_with_the_same_query_auth_and_last_event_id() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["id: 7\nevent: message\ndata: first\n\n"]),
        StubResponse::sse(&["id: 8\nevent: message\ndata: second\n\n"]),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_millis(20))
        .expect("delay");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client
        .subscribe_events_for_session("sess 1/2")
        .await
        .expect("session subscription");
    let first = stream
        .next()
        .await
        .expect("first item")
        .expect("first event");
    assert_eq!(first.data, "first");
    assert_eq!(first.id.as_deref(), Some("7"));

    let second = stream
        .next()
        .await
        .expect("second item")
        .expect("second event");
    assert_eq!(second.data, "second");
    assert_eq!(second.id.as_deref(), Some("8"));
    drop(stream);

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "expected login plus two SSE connections");
    let bearer = format!("Bearer {TOKEN}");
    for request in &requests[1..] {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/v1/events?session_id=sess+1%2F2");
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert_eq!(request.header("accept"), Some("text/event-stream"));
    }
    assert_eq!(requests[1].header("last-event-id"), None);
    assert_eq!(requests[2].header("last-event-id"), Some("7"));
}

#[tokio::test]
async fn unauthorized_session_subscription_returns_error_and_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","message":"missing chat:read"}"#,
        ),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let error = expect_error(chiron_client::subscribe_events_for_session(&client, "sess 1").await);
    assert_eq!(
        error,
        ClientError::Unauthenticated("missing chat:read".to_owned())
    );
    assert!(!client.is_authenticated());
    let bearer = format!("Bearer {TOKEN}");
    let request = &server.requests()[1];
    assert_eq!(request.target, "/v1/events?session_id=sess+1");
    assert_eq!(request.header("authorization"), Some(bearer.as_str()));
}

#[tokio::test]
async fn unauthorized_session_subscription_reconnect_keeps_the_query_and_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["event: ready\ndata: gateway-ready\n\n"]),
        StubResponse::json(
            401,
            r#"{"success":false,"code":"unauthorized","message":"stream unauthorized"}"#,
        ),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_millis(20))
        .expect("delay");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client
        .subscribe_events_for_session("sess/9")
        .await
        .expect("session subscription");
    let ready = stream
        .next()
        .await
        .expect("ready item")
        .expect("ready event");
    assert_eq!(ready.event, "ready");
    let failure = stream
        .next()
        .await
        .expect("error item")
        .expect_err("reconnect must fail");
    assert_eq!(
        failure,
        ClientError::Unauthenticated("stream unauthorized".to_owned())
    );
    assert!(!client.is_authenticated());
    assert!(
        stream.next().await.is_none(),
        "the stream must finish after a terminal error"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].target, "/v1/events?session_id=sess%2F9",
        "initial handshake target"
    );
    assert_eq!(
        requests[2].target, "/v1/events?session_id=sess%2F9",
        "reconnect must preserve the encoded session query"
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
}

#[tokio::test]
async fn idle_event_stream_times_out_and_stops_after_configured_reconnect_attempts() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&[": heartbeat\n\n", ": heartbeat\n\n"])
            .with_chunk_delay(Duration::from_millis(300)),
        StubResponse::sse(&[": heartbeat\n\n", ": heartbeat\n\n"])
            .with_chunk_delay(Duration::from_millis(300)),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_idle_timeout(Duration::from_millis(80))
        .expect("idle")
        .with_sse_reconnect_delay(Duration::from_millis(10))
        .expect("delay")
        .with_sse_reconnect_max_delay(Duration::from_millis(20))
        .expect("max delay")
        .with_sse_reconnect_max_attempts(1)
        .expect("attempts");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let error = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("idle timeout must complete")
        .expect("stream item")
        .expect_err("idle stream must eventually fail");
    assert!(
        matches!(
            error,
            ClientError::Transport {
                kind: chiron_client::TransportErrorKind::Timeout,
                ..
            }
        ),
        "expected idle timeout, got {error:?}"
    );
    assert!(
        stream.next().await.is_none(),
        "the stream must finish after its reconnect budget is exhausted"
    );
    assert_eq!(
        server.requests().len(),
        3,
        "login, initial SSE, and exactly one reconnect attempt"
    );
}

#[tokio::test]
async fn idle_timeout_reconnects_and_preserves_last_event_id() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["id: 7\nevent: message\ndata: first\n\n", ": heartbeat\n\n"])
            .with_chunk_delay(Duration::from_millis(300)),
        StubResponse::sse(&["id: 8\nevent: message\ndata: second\n\n"]),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_idle_timeout(Duration::from_millis(80))
        .expect("idle")
        .with_sse_reconnect_delay(Duration::from_millis(10))
        .expect("delay")
        .with_sse_reconnect_max_delay(Duration::from_millis(20))
        .expect("max delay")
        .with_sse_reconnect_max_attempts(2)
        .expect("attempts");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let first = stream
        .next()
        .await
        .expect("first item")
        .expect("first event");
    assert_eq!(first.data, "first");
    assert_eq!(first.id.as_deref(), Some("7"));

    let second = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("idle reconnect must complete")
        .expect("second item")
        .expect("second event");
    assert_eq!(second.data, "second");
    assert_eq!(second.id.as_deref(), Some("8"));
    drop(stream);

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "login and two SSE connections");
    assert_eq!(requests[2].header("last-event-id"), Some("7"));
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(requests[2].header("authorization"), Some(bearer.as_str()));
}

#[tokio::test]
async fn server_retry_shortens_the_next_reconnect() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["retry: 1\nevent: message\ndata: first\n\n"]),
        StubResponse::sse(&["id: 8\nevent: message\ndata: second\n\n"]),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_secs(5))
        .expect("delay")
        .with_sse_reconnect_max_delay(Duration::from_secs(5))
        .expect("max delay")
        .with_sse_reconnect_max_attempts(2)
        .expect("attempts");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let first = stream
        .next()
        .await
        .expect("first item")
        .expect("first event");
    assert_eq!(first.data, "first");

    let second = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("server retry must shorten the reconnect delay")
        .expect("second item")
        .expect("second event");
    assert_eq!(second.data, "second");
    drop(stream);

    assert_eq!(server.requests().len(), 3);
}

#[tokio::test]
async fn sse_event_size_limit_is_reported_without_retrying() {
    let large = format!("data: {}\n\n", "x".repeat(64));
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&[large.as_str()]),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_max_sse_event_bytes(32)
        .expect("event limit");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let error = stream
        .next()
        .await
        .expect("stream item")
        .expect_err("oversized event must fail");
    assert_eq!(error, ClientError::ResponseTooLarge { limit: 32 });
    assert!(stream.next().await.is_none());
    assert_eq!(
        server.requests().len(),
        2,
        "a size violation must not be retried"
    );
}

#[tokio::test]
async fn retryable_reconnect_errors_are_bounded_and_terminal_after_the_budget() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::sse(&["id: 1\nevent: message\ndata: first\n\n"]),
        StubResponse::json(
            503,
            r#"{"success":false,"code":"unavailable","message":"try later"}"#,
        ),
        StubResponse::json(
            503,
            r#"{"success":false,"code":"unavailable","message":"try later"}"#,
        ),
    ])
    .await;
    let config = ClientConfig::new(&server.base_url())
        .expect("url")
        .with_sse_reconnect_delay(Duration::from_millis(1))
        .expect("delay")
        .with_sse_reconnect_max_delay(Duration::from_millis(2))
        .expect("max delay")
        .with_sse_reconnect_max_attempts(2)
        .expect("attempts");
    let client = HttpChironClient::new(config).expect("client");
    client
        .login("alice@example.com", "pw")
        .await
        .expect("login");

    let mut stream = client.subscribe_events().await.expect("subscribe");
    let first = stream
        .next()
        .await
        .expect("first item")
        .expect("first event");
    assert_eq!(first.data, "first");

    let error = stream
        .next()
        .await
        .expect("terminal error item")
        .expect_err("retry budget must finish with the last error");
    assert!(
        matches!(error, ClientError::HttpStatus { status: 503, .. }),
        "expected the last 503, got {error:?}"
    );
    assert!(stream.next().await.is_none());
    assert_eq!(
        server.requests().len(),
        4,
        "login, initial SSE, and two bounded reconnect attempts"
    );
}
