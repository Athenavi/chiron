#![cfg(not(target_arch = "wasm32"))]

//! Plugins runtime inventory client coverage: wire parsing (envelope and bare), provider and
//! capability DTOs, contract rejection, error mapping, and one real `client -> gateway -> real
//! ToolRegistry` round trip. No external network is used.

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, ModelProviderInfo, PluginsInfo,
    RuntimeCapabilities, RuntimeToolInfo,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_plugins_token_0123456789abcdef";
const MODEL: &str = "stub-plugins-gpt";
const LEAK: &str = "sk-should-not-leak-0123456789";
const SCHEMA_SECRET: &str = "sk-tool-parameter-secret-0123456789";
const INTERNAL_PATH: &str = "/srv/internal/plugins-secret-script";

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
        "apiKey": LEAK
    })
}

fn configured_data() -> Value {
    json!({
        "agentConfigured": true,
        "tools": [
            {
                "name": "alpha",
                "description": "alpha tool description",
                // Parameter schemas never reach the DTO; these markers must not leak.
                "parameters": {
                    "properties": {
                        "command": {
                            "default": SCHEMA_SECRET,
                            "description": INTERNAL_PATH
                        }
                    }
                }
            },
            {"name": "zeta", "description": "zeta tool description", "enabled": true}
        ],
        "provider": provider_data(),
        "reason": null,
        "capabilities": {
            "workspace": true,
            "skills": true,
            "memory": true,
            "knowledge": true,
            "notifications": true,
            "agents": true,
            "usage": true,
            "toolPreferences": true
        },
        "apiKey": LEAK
    })
}

fn expected_configured() -> PluginsInfo {
    PluginsInfo {
        agent_configured: true,
        tools: vec![
            RuntimeToolInfo {
                name: "alpha".to_owned(),
                description: "alpha tool description".to_owned(),
                enabled: true,
            },
            RuntimeToolInfo {
                name: "zeta".to_owned(),
                description: "zeta tool description".to_owned(),
                enabled: true,
            },
        ],
        provider: Some(ModelProviderInfo {
            provider_type: "openai_compatible".to_owned(),
            protocol: "openai_chat_completions".to_owned(),
            model: Some(MODEL.to_owned()),
            credentials_configured: true,
            endpoint_origin: Some("https://gateway.example.test:8443".to_owned()),
            probe_supported: true,
        }),
        reason: None,
        capabilities: RuntimeCapabilities {
            workspace: true,
            skills: true,
            memory: true,
            knowledge: true,
            notifications: true,
            agents: true,
            usage: true,
            tool_preferences: true,
        },
    }
}

fn assert_no_leak<T: std::fmt::Debug + serde::Serialize>(value: &T) {
    let debug = format!("{value:?}");
    for leaked in [LEAK, SCHEMA_SECRET, INTERNAL_PATH, "parameters", "apiKey"] {
        assert!(!debug.contains(leaked), "Debug leaked {leaked:?}: {debug}");
    }
    let json = serde_json::to_string(value).expect("serialize DTO");
    for leaked in [LEAK, SCHEMA_SECRET, INTERNAL_PATH, "parameters", "apiKey"] {
        assert!(
            !json.contains(leaked),
            "serialized DTO leaked {leaked:?}: {json}"
        );
    }
}

#[tokio::test]
async fn plugins_parses_envelopes_bare_payloads_and_rejects_inconsistent_contracts() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, envelope(configured_data())),
        // Bare (unwrapped) camelCase payload is accepted as well.
        StubResponse::json(200, configured_data().to_string()),
        StubResponse::json(
            200,
            envelope(json!({
                "agentConfigured": false,
                "tools": [],
                "provider": null,
                "reason": "agent_not_configured",
                "capabilities": {"workspace": false, "skills": false}
            })),
        ),
        // configured=true without a provider is a contract violation.
        StubResponse::json(
            200,
            envelope(json!({"agentConfigured": true, "tools": [], "provider": null})),
        ),
        // An unconfigured gateway cannot report tools.
        StubResponse::json(
            200,
            envelope(json!({
                "agentConfigured": false,
                "tools": [{"name": "ghost", "description": "must not be accepted"}],
                "provider": null
            })),
        ),
        // Endpoint origin with userinfo, path, and query is rejected.
        StubResponse::json(
            200,
            envelope(json!({
                "agentConfigured": true,
                "tools": [],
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
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let configured = client.get_plugins().await.expect("configured inventory");
    assert_eq!(configured, expected_configured());
    assert_no_leak(&configured);

    let bare = client.get_plugins().await.expect("bare inventory payload");
    assert_eq!(bare, expected_configured());

    let unconfigured = client
        .get_plugins()
        .await
        .expect("unconfigured is explicit");
    assert!(!unconfigured.agent_configured);
    assert!(unconfigured.tools.is_empty());
    assert!(unconfigured.provider.is_none());
    assert_eq!(unconfigured.reason.as_deref(), Some("agent_not_configured"));
    // Missing capability fields default to false: presence is never assumed.
    assert_eq!(unconfigured.capabilities, RuntimeCapabilities::default());

    for _ in 0..3 {
        assert!(matches!(
            client.get_plugins().await,
            Err(ClientError::InvalidResponse(_))
        ));
    }
    // Invalid payloads must not discard the session token.
    assert!(client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 7, "bootstrap + six get_plugins calls");
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, "/v1/plugins");
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
    }
}

#[tokio::test]
async fn plugins_gateway_errors_map_to_statuses_and_401_drops_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(404, error_body("not_found", "route not found")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    assert!(matches!(
        client.get_plugins().await,
        Err(ClientError::HttpStatus { status: 403, code: Some(code), .. }) if code == "forbidden"
    ));
    assert!(matches!(
        client.get_plugins().await,
        Err(ClientError::HttpStatus { status: 500, code: Some(code), .. }) if code == "internal_error"
    ));
    assert!(matches!(
        client.get_plugins().await,
        Err(ClientError::HttpStatus { status: 404, .. })
    ));
    assert!(matches!(
        client.get_plugins().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated(), "401 must drop the stored token");

    let count = server.request_count();
    assert!(matches!(
        client.get_plugins().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert_eq!(
        server.request_count(),
        count,
        "no request is sent without a token"
    );
}

#[tokio::test]
async fn plugins_tool_toggle_puts_enabled_body_and_maps_auth_errors() {
    let mut disabled = configured_data();
    disabled["tools"][0]["enabled"] = json!(false);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, envelope(disabled)),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let info = client
        .set_plugin_tool_enabled("tool/with space", false)
        .await
        .expect("toggle parses merged inventory");
    assert!(info.agent_configured);
    assert!(!info.tools[0].enabled);
    assert!(info.tools[1].enabled);
    assert!(info.capabilities.tool_preferences);
    assert_no_leak(&info);

    // 403/503 等写入失败映射为 HttpStatus 且保留会话 token。
    assert!(matches!(
        client.set_plugin_tool_enabled("alpha", true).await,
        Err(ClientError::HttpStatus { status: 403, code: Some(code), .. }) if code == "forbidden"
    ));
    assert!(client.is_authenticated());
    // 401 清除 token。
    assert!(matches!(
        client.set_plugin_tool_enabled("alpha", true).await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated());

    let requests = server.requests();
    assert_eq!(requests.len(), 4, "bootstrap + three PUT calls");
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(request.method, "PUT");
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
    }
    // 工具名作为单个不透明路径段编码；请求体只包含 enabled。
    assert_eq!(requests[1].target, "/v1/plugins/tools/tool%2Fwith%20space");
    assert_eq!(requests[1].body_json(), json!({ "enabled": false }));
    assert_eq!(requests[2].target, "/v1/plugins/tools/alpha");
    assert_eq!(requests[2].body_json(), json!({ "enabled": true }));
}

// ---------------------------------------------------------------------------
// 真实链路：client -> gateway -> AgentService -> 真实 ToolRegistry（stub tools）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugins_client_round_trips_through_a_real_gateway_and_tool_registry() {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use chiron_engine::{
        ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Tool, ToolDefinition, ToolError,
        ToolFuture, ToolRegistry,
    };
    use chiron_gateway::config::Config;
    use chiron_gateway::{AgentService, AppState, router};
    use chiron_store::SqliteStore;
    use serde_json::Map;

    const UPSTREAM_KEY: &str = "sk-upstream-plugins-e2e-secret-0123456789";
    const UPSTREAM_MODEL: &str = "stub-plugins-e2e-model";

    struct StubTool {
        name: &'static str,
        description: &'static str,
    }

    impl Tool for StubTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_owned(),
                description: self.description.to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "default": SCHEMA_SECRET,
                            "description": INTERNAL_PATH
                        }
                    }
                }),
            }
        }

        fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
            Box::pin(async { Err(ToolError::new("stub tool must not be executed")) })
        }
    }

    let mut registry = ToolRegistry::new();
    // Registered out of order; ToolRegistry::definitions sorts by name.
    registry
        .register(
            StubTool {
                name: "zeta",
                description: "zeta e2e tool",
            },
            false,
        )
        .expect("register zeta");
    registry
        .register(
            StubTool {
                name: "alpha",
                description: "alpha e2e tool",
            },
            true,
        )
        .expect("register alpha");

    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        "http://127.0.0.1:9/v1".to_owned(),
        UPSTREAM_MODEL,
        ApiKey::new(UPSTREAM_KEY),
    ))
    .expect("real OpenAI-compatible provider");
    let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory store"));
    let state = AppState::with_sqlite_store(Config::default(), store).with_agent(
        AgentService::new(Arc::new(provider))
            .with_model(UPSTREAM_MODEL)
            .with_redacted_secret(UPSTREAM_KEY)
            .with_tools(Arc::new(registry)),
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

    let info = client
        .get_plugins()
        .await
        .expect("read runtime inventory via real gateway");
    assert!(info.agent_configured);
    assert_eq!(info.reason, None);
    assert_eq!(
        info.tools,
        vec![
            RuntimeToolInfo {
                name: "alpha".to_owned(),
                description: "alpha e2e tool".to_owned(),
                enabled: true,
            },
            RuntimeToolInfo {
                name: "zeta".to_owned(),
                description: "zeta e2e tool".to_owned(),
                enabled: true,
            },
        ]
    );
    let provider = info.provider.as_ref().expect("configured provider");
    assert_eq!(provider.provider_type, "openai_compatible");
    assert_eq!(provider.protocol, "openai_chat_completions");
    assert_eq!(provider.model.as_deref(), Some(UPSTREAM_MODEL));
    assert!(provider.credentials_configured);
    assert!(provider.probe_supported);
    assert_eq!(
        provider.endpoint_origin.as_deref(),
        Some("http://127.0.0.1:9")
    );
    assert_eq!(
        info.capabilities,
        RuntimeCapabilities {
            workspace: false,
            skills: true,
            memory: true,
            knowledge: true,
            notifications: true,
            agents: true,
            usage: true,
            tool_preferences: true,
        }
    );

    // 真实写入：停用 alpha 后，PUT 返回合并后的清单，随后的 GET 读回同一持久状态。
    let toggled = client
        .set_plugin_tool_enabled("alpha", false)
        .await
        .expect("toggle via real gateway");
    assert!(toggled.agent_configured);
    assert_eq!(
        toggled.tools,
        vec![
            RuntimeToolInfo {
                name: "alpha".to_owned(),
                description: "alpha e2e tool".to_owned(),
                enabled: false,
            },
            RuntimeToolInfo {
                name: "zeta".to_owned(),
                description: "zeta e2e tool".to_owned(),
                enabled: true,
            },
        ]
    );
    assert_eq!(
        toggled.provider, info.provider,
        "toggle response keeps the safe provider description"
    );
    let refreshed = client
        .get_plugins()
        .await
        .expect("read inventory after toggle");
    assert_eq!(refreshed.tools, toggled.tools);
    assert!(refreshed.capabilities.tool_preferences);

    let encoded = serde_json::to_string(&info).expect("serialize inventory");
    let encoded_toggled = serde_json::to_string(&toggled).expect("serialize toggle response");
    for leaked in [
        UPSTREAM_KEY,
        SCHEMA_SECRET,
        INTERNAL_PATH,
        "parameters",
        "command",
    ] {
        assert!(
            !encoded.contains(leaked),
            "inventory DTO leaked {leaked:?}: {encoded}"
        );
        assert!(
            !encoded_toggled.contains(leaked),
            "toggle DTO leaked {leaked:?}: {encoded_toggled}"
        );
    }

    server.abort();
}
