#![cfg(not(target_arch = "wasm32"))]

//! Models introspection and probe client coverage: wire shapes, endpoint/method/body,
//! error mapping, and secret-free DTOs. Uses the scripted loopback stub (no external network).

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient,
    MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE, ModelProbeResult, ModelProbeStatus, ModelProviderInfo,
    ModelProviderInput, ModelsInfo,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_models_token_0123456789abcdef";
const MODEL: &str = "stub-models-gpt";
const LEAK: &str = "sk-should-not-leak-0123456789";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json() -> Value {
    json!({
        "id": "usr_1",
        "email": "owner@local",
        "name": "Owner",
        "role": "owner",
        "tenant_id": 1,
        "password_set": false,
        "must_change_password": false
    })
}

fn auth_envelope() -> String {
    json!({
        "success": true,
        "data": { "token": TOKEN, "user": user_json() }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn provider_data() -> Value {
    json!({
        "providerType": "openai_compatible",
        "protocol": "openai_chat_completions",
        "model": MODEL,
        "credentialsConfigured": true,
        "endpointOrigin": "https://gateway.example.test:8443",
        "probeSupported": true,
        // Unknown fields (including a field that should never be forwarded) are dropped.
        "apiKey": LEAK
    })
}

fn configured_data() -> Value {
    json!({
        "configured": true,
        "provider": provider_data(),
        "reason": null,
        "apiKey": LEAK
    })
}

fn assert_no_leak<T: std::fmt::Debug + serde::Serialize>(value: &T) {
    let debug = format!("{value:?}");
    assert!(
        !debug.contains(LEAK),
        "Debug leaked a credential-like field: {debug}"
    );
    let json = serde_json::to_string(value).expect("serialize DTO");
    assert!(!json.contains(LEAK), "serialized DTO leaked: {json}");
}

#[tokio::test]
async fn models_parses_configured_unconfigured_and_rejects_inconsistent_payloads() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, envelope(configured_data())),
        // Bare (unwrapped) camelCase payload is accepted as well.
        StubResponse::json(
            200,
            json!({
                "configured": true,
                "provider": provider_data(),
                "reason": null
            })
            .to_string(),
        ),
        StubResponse::json(
            200,
            envelope(json!({
                "configured": false,
                "provider": null,
                "reason": "provider_not_configured"
            })),
        ),
        // configured=true without a provider is a contract violation.
        StubResponse::json(200, envelope(json!({ "configured": true }))),
        // endpointOrigin with credentials, a path, and a query must not reach the UI.
        StubResponse::json(
            200,
            envelope(json!({
                "configured": true,
                "provider": {
                    "providerType": "openai_compatible",
                    "protocol": "openai_chat_completions",
                    "model": MODEL,
                    "credentialsConfigured": true,
                    "endpointOrigin": "https://user:secret@example.test/v1?api_key=x",
                    "probeSupported": true
                }
            })),
        ),
        // A provider without type/protocol is invalid.
        StubResponse::json(
            200,
            envelope(json!({
                "configured": true,
                "provider": {
                    "providerType": "",
                    "protocol": "openai_chat_completions",
                    "model": MODEL,
                    "credentialsConfigured": false,
                    "endpointOrigin": null,
                    "probeSupported": false
                }
            })),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let configured = client.get_models().await.expect("configured models");
    assert_eq!(
        configured,
        ModelsInfo {
            configured: true,
            provider: Some(ModelProviderInfo {
                provider_type: "openai_compatible".to_owned(),
                protocol: "openai_chat_completions".to_owned(),
                model: Some(MODEL.to_owned()),
                credentials_configured: true,
                endpoint_origin: Some("https://gateway.example.test:8443".to_owned()),
                probe_supported: true,
            }),
            reason: None,
        }
    );
    assert_no_leak(&configured);

    let bare = client.get_models().await.expect("bare models payload");
    assert!(bare.configured);
    assert_eq!(
        bare.provider.as_ref().and_then(|p| p.model.as_deref()),
        Some(MODEL)
    );

    let unconfigured = client.get_models().await.expect("unconfigured is explicit");
    assert!(!unconfigured.configured);
    assert!(unconfigured.provider.is_none());
    assert_eq!(
        unconfigured.reason.as_deref(),
        Some("provider_not_configured")
    );

    assert!(matches!(
        client.get_models().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        client.get_models().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        client.get_models().await,
        Err(ClientError::InvalidResponse(_))
    ));
    // Invalid payloads must not discard the session token.
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 7, "bootstrap + six get_models calls");
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/v1/models");
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
    }
}

#[tokio::test]
async fn probe_round_trip_uses_post_probe_and_parses_all_statuses() {
    let ok = json!({
        "status": "ok",
        "code": "ok",
        "retryable": false,
        "httpStatus": null,
        "latencyMs": 37,
        "model": MODEL,
        "apiKey": LEAK
    });
    let failed = json!({
        "status": "failed",
        "code": "upstream_unauthorized",
        "retryable": false,
        "httpStatus": 401,
        "latencyMs": 12,
        "model": MODEL
    });
    let unsupported = json!({
        "status": "unsupported",
        "code": "probe_unsupported",
        "retryable": false,
        "httpStatus": null,
        "latencyMs": 0,
        "model": null
    });
    let inconsistent = json!({
        "status": "ok",
        "code": "upstream_unauthorized",
        "retryable": false,
        "httpStatus": 401,
        "latencyMs": 12,
        "model": MODEL
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, envelope(ok)),
        StubResponse::json(200, failed.to_string()),
        StubResponse::json(200, envelope(unsupported)),
        StubResponse::json(200, envelope(inconsistent)),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let result = client.probe_models().await.expect("ok probe");
    assert_eq!(
        result,
        ModelProbeResult {
            status: ModelProbeStatus::Ok,
            code: "ok".to_owned(),
            retryable: false,
            http_status: None,
            latency_ms: 37,
            model: Some(MODEL.to_owned()),
        }
    );
    assert!(result.is_ok());
    assert!(!result.is_unsupported());
    assert_no_leak(&result);

    let result = client
        .probe_models()
        .await
        .expect("failed probe is still a parsed result");
    assert_eq!(result.status, ModelProbeStatus::Failed);
    assert_eq!(result.code, "upstream_unauthorized");
    assert_eq!(result.http_status, Some(401));
    assert!(!result.retryable);
    assert!(!result.is_ok());
    assert_no_leak(&result);

    let result = client.probe_models().await.expect("unsupported probe");
    assert_eq!(result.status, ModelProbeStatus::Unsupported);
    assert_eq!(result.code, "probe_unsupported");
    assert!(result.is_unsupported());
    assert!(!result.is_ok());

    assert!(matches!(
        client.probe_models().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(
        client.is_authenticated(),
        "contract error must not clear the token"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/v1/models/probe");
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
        let body: Value = request.body_json();
        assert_eq!(body, json!({}));
        assert!(!request.body_text().contains(LEAK));
    }
}

#[tokio::test]
async fn models_and_probe_gateway_errors_are_not_disguised_as_success() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(
            429,
            error_body("probe_in_progress", "a provider probe is already running"),
        ),
        StubResponse::json(
            503,
            error_body("provider_unavailable", "provider is not configured"),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    assert!(matches!(
        client.get_models().await,
        Err(ClientError::HttpStatus { status: 403, code: Some(code), .. }) if code == "forbidden"
    ));
    assert!(matches!(
        client.get_models().await,
        Err(ClientError::HttpStatus { status: 500, code: Some(code), .. }) if code == "internal_error"
    ));
    assert!(matches!(
        client.probe_models().await,
        Err(ClientError::HttpStatus { status: 429, code: Some(code), .. }) if code == "probe_in_progress"
    ));
    assert!(matches!(
        client.probe_models().await,
        Err(ClientError::HttpStatus { status: 503, code: Some(code), .. }) if code == "provider_unavailable"
    ));
    assert!(matches!(
        client.get_models().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated(), "401 must drop the stored token");

    let count = server.request_count();
    assert!(matches!(
        client.get_models().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert_eq!(
        server.request_count(),
        count,
        "no request is sent without a token"
    );
}

#[tokio::test]
async fn probe_401_clears_the_session_and_returns_unauthenticated() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");
    assert!(client.is_authenticated());

    assert!(matches!(
        client.probe_models().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated());
}

// ---------------------------------------------------------------------------
// 真实链路：client -> gateway -> AgentService -> OpenAI-compatible provider -> 回环 stub
// ---------------------------------------------------------------------------

#[tokio::test]
async fn models_client_round_trips_through_a_real_gateway_and_provider_stub() {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use chiron_engine::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider};
    use chiron_gateway::config::Config;
    use chiron_gateway::{AgentService, AppState, router};
    use chiron_store::SqliteStore;

    const UPSTREAM_KEY: &str = "sk-upstream-models-e2e-secret-0123456789";
    const UPSTREAM_MODEL: &str = "stub-e2e-model";

    let upstream = StubServer::start(vec![StubResponse::sse(&[
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ])])
    .await;
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        format!("{}/v1", upstream.base_url()),
        UPSTREAM_MODEL,
        ApiKey::new(UPSTREAM_KEY),
    ))
    .expect("real OpenAI-compatible provider");
    let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory store"));
    let state = AppState::with_sqlite_store(Config::default(), store).with_agent(
        AgentService::new(Arc::new(provider))
            .with_model(UPSTREAM_MODEL)
            .with_redacted_secret(UPSTREAM_KEY),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve test gateway");
    });

    let config = ClientConfig::new(&format!("http://{addr}")).expect("valid gateway URL");
    let client = HttpChironClient::new(config).expect("client initializes");
    client
        .bootstrap_local()
        .await
        .expect("local owner bootstrap");

    let models = client
        .get_models()
        .await
        .expect("read models via real gateway");
    assert!(models.configured);
    assert_eq!(models.reason, None);
    let provider = models
        .provider
        .as_ref()
        .expect("configured provider description");
    assert_eq!(provider.provider_type, "openai_compatible");
    assert_eq!(provider.protocol, "openai_chat_completions");
    assert_eq!(provider.model.as_deref(), Some(UPSTREAM_MODEL));
    assert!(provider.credentials_configured);
    assert!(provider.probe_supported);
    let origin = upstream.base_url();
    assert_eq!(provider.endpoint_origin.as_deref(), Some(origin.as_str()));
    assert_no_leak(&models);
    assert!(
        !serde_json::to_string(&models)
            .expect("serialize")
            .contains(UPSTREAM_KEY),
        "models response leaked the upstream key"
    );

    let probe = client.probe_models().await.expect("probe via real gateway");
    assert_eq!(probe.status, ModelProbeStatus::Ok);
    assert_eq!(probe.code, "ok");
    assert_eq!(probe.model.as_deref(), Some(UPSTREAM_MODEL));
    assert!(!probe.retryable);
    assert_no_leak(&probe);
    assert!(
        !serde_json::to_string(&probe)
            .expect("serialize")
            .contains(UPSTREAM_KEY),
        "probe response leaked the upstream key"
    );

    let requests = upstream.requests();
    assert_eq!(requests.len(), 1, "probe must reach the real provider once");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/v1/chat/completions");
    let expected_auth = format!("Bearer {UPSTREAM_KEY}");
    assert_eq!(
        request.header("authorization"),
        Some(expected_auth.as_str())
    );
    let body: Value = request.body_json();
    assert_eq!(body["model"], UPSTREAM_MODEL);
    assert_eq!(
        body["messages"][0]["content"],
        "Reply with the single word OK."
    );

    server.abort();
}

fn provider_input() -> ModelProviderInput {
    ModelProviderInput::new(
        "Gamma",
        "http://127.0.0.1:9/v1",
        vec!["m1".to_owned(), "m2".to_owned()],
    )
    .with_api_key_env("CHIRON_TEST_PROVIDER_KEY")
    .with_default_model("m2")
}

fn provider_record_json(id: &str, name: &str, is_default: bool, enabled: bool) -> Value {
    json!({
        "id": id,
        "name": name,
        "kind": "openai_compatible",
        "baseUrl": "http://127.0.0.1:9/v1",
        "apiKeyEnv": "CHIRON_TEST_PROVIDER_KEY",
        "credentialConfigured": false,
        "models": ["m1", "m2"],
        "defaultModel": "m2",
        "enabled": enabled,
        "isDefault": is_default,
        "createdAt": 10,
        "updatedAt": 11,
        // Unknown fields, including something that looks like a credential, are dropped.
        "apiKey": LEAK
    })
}

fn provider_list_data(
    effective_source: &str,
    effective_provider_id: Option<&str>,
    legacy_provider: Option<Value>,
    items: Vec<Value>,
) -> Value {
    json!({
        "canManage": true,
        "effectiveSource": effective_source,
        "effectiveProviderId": effective_provider_id,
        "legacyProvider": legacy_provider,
        "items": items
    })
}

#[tokio::test]
async fn provider_registry_round_trip_uses_expected_endpoints_and_secret_free_dtos() {
    let created_record = provider_record_json("prov_3", "Gamma", false, true);
    let updated_record = provider_record_json("prov_2", "Bravo Updated", false, true);
    let mut default_record = provider_record_json("prov_2", "Bravo Updated", true, true);
    default_record["isDefault"] = json!(true);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            200,
            envelope(provider_list_data(
                "registry",
                Some("prov_1"),
                Some(provider_data()),
                vec![
                    provider_record_json("prov_1", "Alpha", true, true),
                    provider_record_json("prov_2", "Bravo", false, true),
                ],
            )),
        ),
        StubResponse::json(201, envelope(created_record.clone())),
        StubResponse::json(200, envelope(updated_record.clone())),
        StubResponse::json(200, envelope(default_record.clone())),
        StubResponse::json(
            200,
            envelope(json!({
                "status": "ok",
                "code": "ok",
                "retryable": false,
                "httpStatus": null,
                "latencyMs": 21,
                "model": "m2"
            })),
        ),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let list = client.get_providers().await.expect("provider list");
    assert!(list.can_manage);
    assert!(list.uses_registry_default());
    assert_eq!(list.effective_source, "registry");
    assert_eq!(list.effective_provider_id.as_deref(), Some("prov_1"));
    assert_eq!(list.items.len(), 2);
    assert_eq!(list.items[0].id, "prov_1");
    assert!(list.items[0].is_default);
    assert!(!list.items[0].credential_configured);
    assert_eq!(
        list.items[0].api_key_env.as_deref(),
        Some("CHIRON_TEST_PROVIDER_KEY")
    );
    assert_eq!(
        list.legacy_provider
            .as_ref()
            .map(|provider| provider.provider_type.as_str()),
        Some("openai_compatible")
    );
    assert_no_leak(&list);

    let input = provider_input();
    let created = client
        .create_provider(&input)
        .await
        .expect("create provider");
    assert_eq!(created.id, "prov_3");
    assert_eq!(created.name, "Gamma");
    assert_no_leak(&created);

    let updated = client
        .update_provider("prov_2", &input)
        .await
        .expect("update provider");
    assert_eq!(updated.name, "Bravo Updated");
    assert_no_leak(&updated);

    let default = client
        .set_default_provider("prov_2")
        .await
        .expect("set default");
    assert!(default.is_default);
    assert_no_leak(&default);

    let probe = client
        .probe_provider("prov_2")
        .await
        .expect("probe provider");
    assert_eq!(probe.status, ModelProbeStatus::Ok);
    assert_eq!(probe.model.as_deref(), Some("m2"));
    assert_no_leak(&probe);

    client
        .delete_provider("prov_2")
        .await
        .expect("delete provider");
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 7, "auth + six provider-registry calls");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/models/providers");
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/models/providers");
    let create_body = requests[2].body_json();
    assert_eq!(
        create_body,
        json!({
            "name": "Gamma",
            "kind": MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE,
            "baseUrl": "http://127.0.0.1:9/v1",
            "apiKeyEnv": "CHIRON_TEST_PROVIDER_KEY",
            "models": ["m1", "m2"],
            "defaultModel": "m2",
            "enabled": true
        })
    );
    assert!(!requests[2].body_text().contains(LEAK));
    assert_eq!(requests[3].method, "PUT");
    assert_eq!(requests[3].target, "/v1/models/providers/prov_2");
    assert_eq!(requests[4].method, "POST");
    assert_eq!(requests[4].target, "/v1/models/providers/prov_2/default");
    assert_eq!(requests[5].method, "POST");
    assert_eq!(requests[5].target, "/v1/models/providers/prov_2/probe");
    assert_eq!(requests[6].method, "DELETE");
    assert_eq!(requests[6].target, "/v1/models/providers/prov_2");
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
    }
}

#[tokio::test]
async fn provider_registry_rejects_bad_payloads_and_maps_api_errors() {
    let bad_record = provider_record_json("prov_bad", "Bad", false, true);
    let mut bad_record = bad_record;
    bad_record["baseUrl"] = json!("https://user:password@example.test/v1?api_key=query-secret");
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        // effectiveSource=registry without an effective id.
        StubResponse::json(
            200,
            envelope(provider_list_data("registry", None, None, vec![])),
        ),
        // effectiveSource=registry but the effective id is not the default item.
        StubResponse::json(
            200,
            envelope(provider_list_data(
                "registry",
                Some("prov_missing"),
                None,
                vec![provider_record_json("prov_1", "Alpha", true, true)],
            )),
        ),
        // environment source without legacy provider.
        StubResponse::json(
            200,
            envelope(provider_list_data("environment", None, None, vec![])),
        ),
        // 201 with an unsafe base URL and embedded secret.
        StubResponse::json(201, envelope(bad_record)),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(
            409,
            error_body(
                "model_provider_conflict",
                "model provider conflicts with an existing configuration",
            ),
        ),
        StubResponse::json(
            400,
            error_body(
                "invalid_model_provider",
                "model provider configuration is invalid",
            ),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    assert!(matches!(
        client.get_providers().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        client.get_providers().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        client.get_providers().await,
        Err(ClientError::InvalidResponse(_))
    ));
    let input = provider_input();
    assert!(matches!(
        client.create_provider(&input).await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(matches!(
        client.create_provider(&input).await,
        Err(ClientError::HttpStatus {
            status: 403,
            code: Some(code),
            ..
        }) if code == "forbidden"
    ));
    assert!(matches!(
        client.create_provider(&input).await,
        Err(ClientError::HttpStatus {
            status: 409,
            code: Some(code),
            ..
        }) if code == "model_provider_conflict"
    ));
    assert!(matches!(
        client.create_provider(&input).await,
        Err(ClientError::HttpStatus {
            status: 400,
            code: Some(code),
            ..
        }) if code == "invalid_model_provider"
    ));
    assert!(client.is_authenticated(), "non-401 errors keep the token");

    assert!(matches!(
        client.delete_provider("prov_2").await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated(), "401 must drop the stored token");
}
