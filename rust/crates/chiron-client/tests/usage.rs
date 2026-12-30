#![cfg(not(target_arch = "wasm32"))]

//! `get_usage` client coverage: shared wire shape, URL building, error mapping, and a real
//! gateway / SQLite round trip.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, UsageDay, UsageModelBucket,
    UsageQuery, UsageStatusBucket, UsageSummary, UsageTotals,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use chiron_store::{NewSession, NewTurn, SessionScope, SqliteStore, TurnOutcome};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_usage_token_0123456789abcdef";
const OWNER_EMAIL: &str = "owner@local";
const PASSWORD: &str = "usage-client-password";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json(email: &str, role: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Owner",
        "role": role,
        "tenant_id": 1,
        "password_set": false,
        "must_change_password": false
    })
}

fn auth_envelope(token: &str, email: &str, role: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(email, role) }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn full_usage_data() -> Value {
    json!({
        "from": 1000,
        "to": 2000,
        "total": {
            "turns": 3,
            "inputTokens": 120,
            "outputTokens": 45,
            "turnsMissingTokens": 1
        },
        "days": [{
            "date": "2026-01-01",
            "turns": 3,
            "inputTokens": 120,
            "outputTokens": 45,
            "turnsMissingTokens": 1
        }],
        "byStatus": [{
            "status": "completed",
            "turns": 3,
            "inputTokens": 120,
            "outputTokens": 45,
            "turnsMissingTokens": 1
        }],
        "byModel": [
            {
                "model": "model-a",
                "turns": 2,
                "inputTokens": 119,
                "outputTokens": 44,
                "turnsMissingTokens": 0
            },
            {
                "model": null,
                "turns": 1,
                "inputTokens": 1,
                "outputTokens": 1,
                "turnsMissingTokens": 1
            }
        ]
    })
}

fn full_usage_summary() -> UsageSummary {
    UsageSummary {
        from: Some(1000),
        to: Some(2000),
        total: UsageTotals {
            turns: 3,
            input_tokens: 120,
            output_tokens: 45,
            turns_missing_tokens: 1,
        },
        days: vec![UsageDay {
            date: "2026-01-01".to_owned(),
            turns: 3,
            input_tokens: 120,
            output_tokens: 45,
            turns_missing_tokens: 1,
        }],
        by_status: vec![UsageStatusBucket {
            status: "completed".to_owned(),
            turns: 3,
            input_tokens: 120,
            output_tokens: 45,
            turns_missing_tokens: 1,
        }],
        by_model: vec![
            UsageModelBucket {
                model: Some("model-a".to_owned()),
                turns: 2,
                input_tokens: 119,
                output_tokens: 44,
                turns_missing_tokens: 0,
            },
            UsageModelBucket {
                model: None,
                turns: 1,
                input_tokens: 1,
                output_tokens: 1,
                turns_missing_tokens: 1,
            },
        ],
    }
}

#[tokio::test]
async fn usage_builds_query_urls_and_parses_full_and_missing_payloads() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(200, envelope(full_usage_data())),
        StubResponse::json(200, envelope(json!({}))),
        StubResponse::json(
            200,
            json!({
                "total": {
                    "turns": 1,
                    "inputTokens": 2,
                    "outputTokens": 3
                },
                "days": []
            })
            .to_string(),
        ),
        StubResponse::json(
            200,
            envelope(json!({ "from": null, "to": null, "total": {} })),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let full = client
        .get_usage(&UsageQuery::new().from_ms(1000).to_ms(2000))
        .await
        .expect("full usage");
    assert_eq!(full, full_usage_summary());

    let empty = client
        .get_usage(&UsageQuery::new().from_ms(5))
        .await
        .expect("empty usage");
    assert_eq!(empty, UsageSummary::default());

    let bare = client
        .get_usage(&UsageQuery::new())
        .await
        .expect("bare usage object");
    assert_eq!(bare.from, None);
    assert_eq!(bare.to, None);
    assert_eq!(
        bare.total,
        UsageTotals {
            turns: 1,
            input_tokens: 2,
            output_tokens: 3,
            turns_missing_tokens: 0,
        }
    );
    assert!(bare.days.is_empty());
    assert!(bare.by_status.is_empty());
    assert!(bare.by_model.is_empty());

    let missing_fields = client
        .get_usage(&UsageQuery {
            from: None,
            to: Some(7),
        })
        .await
        .expect("missing fields default");
    assert_eq!(missing_fields, UsageSummary::default());

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN_ONE}");
    for (request, target) in requests[1..].iter().zip([
        "/v1/usage?from=1000&to=2000",
        "/v1/usage?from=5",
        "/v1/usage",
        "/v1/usage?to=7",
    ]) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, target);
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert!(request.body.is_empty());
    }
    for request in &requests {
        assert!(!request.target.contains(TOKEN_ONE));
        assert!(!request.body_text().contains(TOKEN_ONE));
    }
}

#[tokio::test]
async fn usage_maps_errors_and_a_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, OWNER_EMAIL, "owner")),
        StubResponse::json(400, error_body("bad_request", "usage range is invalid")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let invalid = client
        .get_usage(&UsageQuery::new().from_ms(10).to_ms(5))
        .await
        .expect_err("400");
    assert_eq!(
        invalid,
        ClientError::HttpStatus {
            status: 400,
            code: Some("bad_request".to_owned()),
            message: Some("usage range is invalid".to_owned()),
        }
    );
    assert!(client.is_authenticated(), "a 400 must keep the token");

    let forbidden = client.get_usage(&UsageQuery::new()).await.expect_err("403");
    assert!(
        matches!(forbidden, ClientError::HttpStatus { status: 403, .. }),
        "{forbidden}"
    );
    assert!(client.is_authenticated(), "a 403 must keep the token");

    let failed = client.get_usage(&UsageQuery::new()).await.expect_err("500");
    assert!(
        matches!(failed, ClientError::HttpStatus { status: 500, .. }),
        "{failed}"
    );
    assert!(client.is_authenticated(), "a 500 must keep the token");

    let unauthorized = client.get_usage(&UsageQuery::new()).await.expect_err("401");
    assert_eq!(
        unauthorized,
        ClientError::Unauthenticated("authentication required".to_owned())
    );
    assert!(!client.is_authenticated());

    let requests_before = server.request_count();
    let local = client
        .get_usage(&UsageQuery::new())
        .await
        .expect_err("no token after 401");
    assert!(matches!(local, ClientError::Unauthenticated(_)), "{local}");
    assert_eq!(
        server.request_count(),
        requests_before,
        "a signed-out client must not contact the gateway"
    );
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-client-usage-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn start_gateway(state: AppState) -> (String, oneshot::Sender<()>, JoinHandle<()>) {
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
    (format!("http://{addr}"), shutdown_tx, server)
}

async fn stop_gateway(shutdown_tx: oneshot::Sender<()>, server: JoinHandle<()>) {
    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_with_role(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

#[tokio::test]
async fn client_usage_round_trip_real_gateway_ranges_isolation_and_errors() {
    let dir = temp_dir("gateway");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Default::default(), Arc::clone(&store));
    let alice = state
        .auth_store()
        .create_user(NewUser::with_password("alice@example.com", PASSWORD))
        .expect("create alice");
    state
        .auth_store()
        .create_user(NewUser::with_password("bob@example.com", PASSWORD))
        .expect("create bob");
    state
        .auth_store()
        .create_user(user_with_role("guest@example.com", "guest"))
        .expect("create guest");

    // Alice owns two turns with real token counts; Bob has no turns at all.
    let scope = SessionScope::new(&alice.id, alice.tenant_id);
    let session = store
        .create_session(NewSession::new(scope.clone(), "usage round trip"))
        .expect("create session");
    let first = store
        .create_turn_for(&scope, &session.id, NewTurn::new().with_model("model-a"))
        .expect("create first turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &first.id,
            TurnOutcome::completed().with_tokens(100, 50),
        )
        .expect("finish first turn");
    tokio::time::sleep(Duration::from_millis(25)).await;
    let second = store
        .create_turn_for(&scope, &session.id, NewTurn::new().with_model("model-b"))
        .expect("create second turn");
    store
        .finish_turn_for(
            &scope,
            &session.id,
            &second.id,
            TurnOutcome::completed().with_tokens(7, 3),
        )
        .expect("finish second turn");
    assert!(
        first.started_at < second.started_at,
        "the two turns must have distinct start times for the range check"
    );

    let (base, shutdown_tx, server) = start_gateway(state).await;
    let alice_client = client_for_base(&base);
    alice_client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");

    // No bounds: both turns, their real token sum, and consistent day/model/status buckets.
    let full = alice_client
        .get_usage(&UsageQuery::new())
        .await
        .expect("full usage through real gateway");
    assert_eq!(full.from, None);
    assert_eq!(full.to, None);
    assert_eq!(
        full.total,
        UsageTotals {
            turns: 2,
            input_tokens: 107,
            output_tokens: 53,
            turns_missing_tokens: 0,
        }
    );
    assert_eq!(
        full.days.iter().map(|day| day.turns).sum::<u64>(),
        full.total.turns
    );
    assert_eq!(
        full.days.iter().map(|day| day.input_tokens).sum::<u64>(),
        full.total.input_tokens
    );
    assert!(full.days.iter().all(|day| day.date.len() == 10));
    assert_eq!(full.by_status.len(), 1);
    assert_eq!(full.by_status[0].status, "completed");
    assert_eq!(full.by_status[0].turns, 2);
    assert_eq!(full.by_model.len(), 2);
    assert_eq!(
        full.by_model[0].model.as_deref(),
        Some("model-a"),
        "models are ordered by name"
    );
    assert_eq!(full.by_model[0].input_tokens, 100);
    assert_eq!(full.by_model[1].model.as_deref(), Some("model-b"));
    assert_eq!(full.by_model[1].output_tokens, 3);

    // Half-open range starting exactly at the second turn includes only that turn.
    let range = alice_client
        .get_usage(
            &UsageQuery::new()
                .from_ms(second.started_at)
                .to_ms(second.started_at + 1),
        )
        .await
        .expect("bounded usage through real gateway");
    assert_eq!(range.from, Some(second.started_at));
    assert_eq!(range.to, Some(second.started_at + 1));
    assert_eq!(
        range.total,
        UsageTotals {
            turns: 1,
            input_tokens: 7,
            output_tokens: 3,
            turns_missing_tokens: 0,
        }
    );
    assert_eq!(range.by_model.len(), 1);
    assert_eq!(range.by_model[0].model.as_deref(), Some("model-b"));

    // A valid range with no turns returns zeros and empty arrays, not an error.
    let empty = alice_client
        .get_usage(&UsageQuery {
            from: Some(0),
            to: Some(1),
        })
        .await
        .expect("empty range through real gateway");
    assert_eq!(
        empty,
        UsageSummary {
            from: Some(0),
            to: Some(1),
            ..UsageSummary::default()
        }
    );

    // Another user sees their own (empty) usage, never Alice's.
    let bob = client_for_base(&base);
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");
    assert_eq!(
        bob.get_usage(&UsageQuery::new()).await.expect("bob usage"),
        UsageSummary::default()
    );

    // A role without chat:read gets 403 and keeps its token.
    let guest = client_for_base(&base);
    guest
        .login("guest@example.com", PASSWORD)
        .await
        .expect("guest login");
    let forbidden = guest
        .get_usage(&UsageQuery::new())
        .await
        .expect_err("guest must be forbidden");
    assert_eq!(
        forbidden,
        ClientError::HttpStatus {
            status: 403,
            code: Some("forbidden".to_owned()),
            message: Some("insufficient permissions".to_owned()),
        }
    );
    assert!(guest.is_authenticated());

    // Invalid ranges are rejected by the gateway with 400 and keep the token.
    let invalid = alice_client
        .get_usage(&UsageQuery::new().from_ms(10).to_ms(5))
        .await
        .expect_err("reversed range");
    assert!(
        matches!(invalid, ClientError::HttpStatus { status: 400, .. }),
        "{invalid}"
    );
    let negative = alice_client
        .get_usage(&UsageQuery::new().from_ms(-1))
        .await
        .expect_err("negative range");
    assert!(
        matches!(negative, ClientError::HttpStatus { status: 400, .. }),
        "{negative}"
    );
    assert!(alice_client.is_authenticated());

    alice_client.logout().await.expect("logout");
    assert!(matches!(
        alice_client.get_usage(&UsageQuery::new()).await,
        Err(ClientError::Unauthenticated(_))
    ));

    stop_gateway(shutdown_tx, server).await;
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
