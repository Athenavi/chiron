#![cfg(not(target_arch = "wasm32"))]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, CreateSessionRequest, HttpChironClient, SseEvent,
};
use chiron_engine::{MockProvider, MockStep, ProviderEvent, Usage};
use chiron_gateway::{AppState, EventScope, router};
use chiron_store::SqliteStore;
use futures_util::StreamExt;
use tokio::sync::oneshot;

#[tokio::test]
async fn client_and_gateway_round_trip_auth_sessions_and_sse() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let state = AppState::default();
    let app = router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("serve test gateway");
    });

    let config = ClientConfig::new(&format!("http://{addr}")).expect("valid gateway URL");
    let client = HttpChironClient::new(config).expect("client initializes");
    assert!(!client.is_authenticated());

    let owner = client
        .bootstrap_local()
        .await
        .expect("local owner bootstrap");
    assert_eq!(owner.email, "owner@chiron.local");
    assert_eq!(owner.role, "owner");
    assert!(client.is_authenticated());

    let created = client
        .create_session(&CreateSessionRequest::new("client gateway smoke"))
        .await
        .expect("create session through client");
    assert_eq!(created.title, "client gateway smoke");

    let page = client
        .list_sessions(20, 0)
        .await
        .expect("list sessions through client");
    assert_eq!(page.total, Some(1));
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].id, created.id);

    let fetched = client
        .get_session(&created.id)
        .await
        .expect("read session through client");
    assert_eq!(fetched, created);

    let empty = client
        .list_messages(&created.id)
        .await
        .expect("list an empty transcript through client");
    assert_eq!(empty.total, 0);
    assert!(empty.messages.is_empty());

    let first_content = "  Hello <script>alert('x')</script> & {\"json\":true}\nline two  ";
    let first = client
        .send_message(&created.id, first_content)
        .await
        .expect("send the first message through client");
    assert_eq!(first.session_id, created.id);
    assert_eq!(first.seq, 1);
    assert_eq!(first.role, "user");
    assert_eq!(first.content, first_content);
    assert!(first.created_at > 0);

    let second_content = "第二条消息 🙂";
    let second = client
        .send_message(&created.id, second_content)
        .await
        .expect("send the second message through client");
    assert_eq!(second.session_id, created.id);
    assert_eq!(second.seq, 2);
    assert_eq!(second.role, "user");
    assert_eq!(second.content, second_content);
    assert_ne!(second.id, first.id);

    let transcript = client
        .list_messages(&created.id)
        .await
        .expect("list messages through client");
    assert_eq!(transcript.total, 2);
    assert_eq!(transcript.messages, vec![first, second]);

    // The gateway exposes POST /v1/sessions/{id}/turns. This default in-memory AppState has
    // no agent/provider attached, so a turn reports the documented 503; that still exercises
    // the real route, `{}` body, bearer auth, and error mapping without faking assistant
    // output. The full send -> completed turn -> transcript flow needs a SQLite-backed
    // AppState with a provided provider (covered by gateway-side tests).
    let unavailable = client
        .run_turn(&created.id)
        .await
        .expect_err("a turn without a configured provider");
    assert!(
        matches!(unavailable, ClientError::HttpStatus { status: 503, .. }),
        "{unavailable}"
    );
    assert!(
        client.is_authenticated(),
        "a 503 from turns must not clear the token"
    );
    let missing_turn = client
        .run_turn("sess_missing")
        .await
        .expect_err("a turn for a missing session");
    assert!(
        matches!(missing_turn, ClientError::HttpStatus { status: 404, .. }),
        "{missing_turn}"
    );
    assert!(client.is_authenticated());

    let missing = client
        .list_messages("sess_missing")
        .await
        .expect_err("messages of a missing session");
    assert!(
        matches!(missing, ClientError::HttpStatus { status: 404, .. }),
        "{missing}"
    );

    let mut events = client
        .subscribe_events()
        .await
        .expect("authenticated SSE subscription");
    let ready = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("ready event timeout")
        .expect("SSE stream ended before ready")
        .expect("ready event error");
    assert_eq!(ready.event, "ready");

    let tenant_id = i64::try_from(owner.tenant_id.expect("owner tenant id"))
        .expect("tenant id fits gateway scope");
    state
        .event_bus()
        .publish(EventScope::tenant(tenant_id), "client-gateway-event");
    let event = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("broadcast timeout")
        .expect("SSE stream ended before broadcast")
        .expect("broadcast event error");
    assert_eq!(event.event, "message");
    assert_eq!(event.data, "client-gateway-event");
    drop(events);

    client.logout().await.expect("logout through client");
    assert!(!client.is_authenticated());
    assert!(matches!(
        client.list_sessions(20, 0).await,
        Err(ClientError::Unauthenticated(_))
    ));

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

#[tokio::test]
async fn client_maps_the_real_gateway_cancel_and_approval_routes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(AppState::default()).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("serve test gateway");
    });

    let config = ClientConfig::new(&format!("http://{addr}")).expect("valid gateway URL");
    let client = HttpChironClient::new(config).expect("client initializes");
    client
        .bootstrap_local()
        .await
        .expect("local owner bootstrap");

    // No turn is running, so the real cancel route reports 404 and keeps the token.
    let no_turn = client
        .cancel_turn("sess_missing")
        .await
        .expect_err("no active turn");
    assert!(
        matches!(no_turn, ClientError::HttpStatus { status: 404, .. }),
        "{no_turn}"
    );
    assert!(client.is_authenticated());

    // The real approval route validates the body before looking up a ticket: `edit`
    // without `arguments` is a route-level 400, not the router's fallback 404.
    let invalid_edit = client
        .respond_approval("sess_missing", "call_missing", "edit", None, None)
        .await
        .expect_err("edit requires arguments");
    assert!(
        matches!(invalid_edit, ClientError::HttpStatus { status: 400, .. }),
        "{invalid_edit}"
    );
    assert!(client.is_authenticated());

    // A well-formed decision for an unknown ticket reports 404 and keeps the token.
    let no_approval = client
        .respond_approval(
            "sess_missing",
            "call_missing",
            "approve",
            None,
            Some("looks good"),
        )
        .await
        .expect_err("no pending approval");
    assert!(
        matches!(no_approval, ClientError::HttpStatus { status: 404, .. }),
        "{no_approval}"
    );
    assert!(client.is_authenticated());

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

#[tokio::test]
async fn client_runs_a_real_gateway_turn_and_reads_the_assistant_message_back() {
    let store = SqliteStore::open_in_memory().expect("open in-memory sqlite store");
    store.migrate().expect("migrate in-memory sqlite store");
    let step: MockStep = Ok(vec![
        ProviderEvent::TextDelta("Hello from the mock provider".to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens: 11,
                output_tokens: 7,
            },
        },
    ]);
    let state = AppState::with_sqlite_store(Default::default(), Arc::new(store)).with_provider(
        Arc::new(MockProvider::new(vec![step])),
        Some("mock-model".to_owned()),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("serve test gateway");
    });

    let config = ClientConfig::new(&format!("http://{addr}")).expect("valid gateway URL");
    let client = HttpChironClient::new(config).expect("client initializes");
    let owner = client
        .bootstrap_local()
        .await
        .expect("local owner bootstrap");
    assert_eq!(owner.email, "owner@chiron.local");

    let created = client
        .create_session(&CreateSessionRequest::new("turn smoke"))
        .await
        .expect("create session");
    let sent = client
        .send_message(&created.id, "hello")
        .await
        .expect("send user message");
    assert_eq!(sent.seq, 1);
    assert_eq!(sent.role, "user");

    let turn = client
        .run_turn(&created.id)
        .await
        .expect("completed gateway turn");
    assert!(turn.turn_id.starts_with("turn_"), "{}", turn.turn_id);
    assert_eq!(turn.status, "completed");
    assert_eq!(turn.input_tokens, 11);
    assert_eq!(turn.output_tokens, 7);
    assert_eq!(turn.error, None);
    assert_eq!(turn.messages.len(), 1);
    let assistant = &turn.messages[0];
    assert_eq!(assistant.session_id, created.id);
    assert_eq!(assistant.seq, 2);
    assert_eq!(assistant.role, "assistant");
    assert_eq!(assistant.content, "Hello from the mock provider");
    assert!(
        assistant.created_at > 0,
        "gateway RFC 3339 timestamps convert to Unix milliseconds"
    );

    let transcript = client
        .list_messages(&created.id)
        .await
        .expect("read transcript after the turn");
    assert_eq!(transcript.total, 2);
    assert_eq!(transcript.messages, vec![sent.clone(), assistant.clone()]);

    client.logout().await.expect("logout");
    assert!(!client.is_authenticated());

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

fn record_run_event(
    event: &SseEvent,
    text: &mut String,
    text_events: &mut usize,
    saw_done: &mut bool,
) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
        return;
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("text") => {
            if let Some(delta) = value
                .pointer("/data/content")
                .and_then(serde_json::Value::as_str)
            {
                text.push_str(delta);
                *text_events += 1;
            }
        }
        Some("done") => *saw_done = true,
        _ => {}
    }
}

#[tokio::test]
async fn session_subscription_receives_real_gateway_text_run_events() {
    let store = SqliteStore::open_in_memory().expect("open in-memory sqlite store");
    store.migrate().expect("migrate in-memory sqlite store");
    let step: MockStep = Ok(vec![
        ProviderEvent::TextDelta("Hello ".to_owned()),
        ProviderEvent::TextDelta("流式世界".to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens: 3,
                output_tokens: 4,
            },
        },
    ]);
    let state = AppState::with_sqlite_store(Default::default(), Arc::new(store)).with_provider(
        Arc::new(MockProvider::new(vec![step])),
        Some("mock-model".to_owned()),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("serve test gateway");
    });

    let config = ClientConfig::new(&format!("http://{addr}")).expect("valid gateway URL");
    let client = HttpChironClient::new(config).expect("client initializes");
    client
        .bootstrap_local()
        .await
        .expect("local owner bootstrap");
    let created = client
        .create_session(&CreateSessionRequest::new("streaming turn smoke"))
        .await
        .expect("create session");
    client
        .send_message(&created.id, "hello")
        .await
        .expect("send user message");

    // Subscribe before the turn starts, exactly like the Chat UI does, so no early text
    // event can be missed.
    let mut events = client
        .subscribe_events_for_session(&created.id)
        .await
        .expect("session-scoped SSE subscription");
    let ready = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("ready timeout")
        .expect("SSE stream ended before ready")
        .expect("ready error");
    assert_eq!(ready.event, "ready");

    let turn = client.run_turn(&created.id);
    tokio::pin!(turn);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    let mut text_events = 0usize;
    let mut saw_done = false;
    let turn_result = loop {
        tokio::select! {
            result = &mut turn => break result.expect("completed gateway turn"),
            item = events.next() => {
                match item {
                    Some(Ok(event)) => record_run_event(&event, &mut text, &mut text_events, &mut saw_done),
                    Some(Err(error)) => panic!("session SSE event error: {error}"),
                    None => panic!("session SSE stream ended before the turn completed"),
                }
            }
            _ = tokio::time::sleep_until(deadline) => panic!("timed out waiting for the turn"),
        }
    };

    // The turn response and the SSE connection travel over separate HTTP connections, so
    // drain any run events that were published before the response but arrive afterwards.
    while text_events < 2 || !saw_done {
        let item = tokio::time::timeout(Duration::from_secs(2), events.next())
            .await
            .expect("run event timeout")
            .expect("session SSE stream ended before all run events arrived")
            .expect("session SSE run event error");
        record_run_event(&item, &mut text, &mut text_events, &mut saw_done);
    }
    drop(events);

    assert_eq!(text_events, 2, "one text event per provider delta");
    assert_eq!(text, "Hello 流式世界");
    assert_eq!(turn_result.status, "completed");
    assert_eq!(turn_result.messages.len(), 1);
    assert_eq!(turn_result.messages[0].role, "assistant");
    assert_eq!(turn_result.messages[0].content, text);

    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}
