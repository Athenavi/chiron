//! `GET /v1/plugins` 只读运行时扩展清单的集成测试。
//!
//! 工具来自真实的 `ToolRegistry`（仅 stub 工具替换注册项），Provider 是真实的
//! OpenAI-compatible Provider 描述；不发起任何上游或外网请求。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::Workspace;
use chiron_engine::{
    ApiKey, MockProvider, MockStep, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    ProviderEvent, Tool, ToolCall, ToolDefinition, ToolError, ToolFuture, ToolRegistry, Usage,
};
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_AGENT_UNAVAILABLE, ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::plugins::{
    ERROR_CODE_TOOL_NOT_FOUND, ERROR_MESSAGE_TOOL_NOT_FOUND, PLUGINS_PATH,
    PLUGINS_REASON_AGENT_NOT_CONFIGURED, PLUGINS_TOOLS_PATH,
};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const PROVIDER_KEY: &str = "sk-gateway-plugins-secret-0123456789";
const SCHEMA_SECRET: &str = "sk-tool-parameter-secret-0123456789";
const INTERNAL_PATH: &str = "/srv/internal/plugins-secret-script";
const MODEL: &str = "stub-plugins-model";

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(body).expect("body must serialize"),
        ))
        .expect("request must build")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER
        .parse()
        .expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

async fn read_body(response: axum::response::Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    (status, bytes.to_vec())
}

async fn status_json(response: axum::response::Response) -> (StatusCode, Value) {
    let (status, bytes) = read_body(response).await;
    (
        status,
        serde_json::from_slice(&bytes).expect("body must be valid json"),
    )
}

async fn get_plugins(app: &Router, token: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(with_token(request("GET", PLUGINS_PATH), token))
        .await
        .expect("request must not fail");
    read_body(response).await
}

fn tool_path(name: &str) -> String {
    format!("{PLUGINS_TOOLS_PATH}/{name}")
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn put_tool(app: &Router, token: &str, name: &str, enabled: bool) -> (StatusCode, Value) {
    send(
        app,
        with_token(
            json_request("PUT", &tool_path(name), &json!({ "enabled": enabled })),
            token,
        ),
    )
    .await
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = send(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": title })),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"]
        .as_str()
        .expect("session id must be a string")
        .to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) {
    let (status, body) = send(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": content }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn run_turn(app: &Router, token: &str, session_id: &str) -> (StatusCode, Value) {
    send(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            token,
        ),
    )
    .await
}

async fn login(app: &Router, email: &str, password: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": password }),
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn bootstrap_owner(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::OK);
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

fn create_user(state: &AppState, email: &str, role: &str, password: &str) {
    let user = state
        .auth_store()
        .create_user(NewUser {
            email: email.to_owned(),
            username: String::new(),
            name: "Plugins Test User".to_owned(),
            role: role.to_owned(),
            password: Some(password.to_owned()),
        })
        .expect("create test user");
    assert!(!user.id.is_empty());
}

/// 只需要名称/描述与一份带敏感值的参数 schema 的测试工具；执行不会被调用。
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
                        "description": format!("run {INTERNAL_PATH}"),
                        "default": SCHEMA_SECRET
                    }
                },
                "x-internal": INTERNAL_PATH
            }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        Box::pin(async { Err(ToolError::new("stub tool must not be executed")) })
    }
}

fn stub_registry() -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    // 故意乱序注册，响应必须按注册表定义（名称排序）返回。
    registry
        .register(
            StubTool {
                name: "zeta",
                description: "zeta stub tool description",
            },
            false,
        )
        .expect("register zeta");
    registry
        .register(
            StubTool {
                name: "alpha",
                description: "alpha stub tool description",
            },
            true,
        )
        .expect("register alpha");
    Arc::new(registry)
}

#[tokio::test]
async fn plugins_read_requires_bearer_then_chat_read_and_reports_unconfigured() {
    let state = AppState::default();
    create_user(
        &state,
        "reader@example.com",
        "readonly",
        "plugins-test-password",
    );
    create_user(
        &state,
        "guest@example.com",
        "guest",
        "plugins-test-password",
    );
    let app = app_from(state);

    // 未认证：401，不返回任何清单字段。
    let response = app
        .clone()
        .oneshot(request("GET", PLUGINS_PATH))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    assert!(body.get("data").is_none());

    // readonly 拥有 chat:read：真实未配置状态，不是错误或演示条目。
    let (status, body) = login(&app, "reader@example.com", "plugins-test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reader_token = body["data"]["token"].as_str().expect("token").to_owned();
    let (status, bytes) = get_plugins(&app, &reader_token).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        body,
        json!({
            "success": true,
            "data": {
                "agentConfigured": false,
                "tools": [],
                "provider": null,
                "reason": PLUGINS_REASON_AGENT_NOT_CONFIGURED,
                "capabilities": {
                    "workspace": false,
                    "skills": false,
                    "memory": false,
                    "knowledge": false,
                    "notifications": false,
                    "agents": false,
                    "usage": false,
                    "toolPreferences": false
                }
            }
        })
    );

    // 缺少 chat:read 的角色：403。
    let (status, body) = login(&app, "guest@example.com", "plugins-test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let guest_token = body["data"]["token"].as_str().expect("token").to_owned();
    let response = app
        .clone()
        .oneshot(with_token(request("GET", PLUGINS_PATH), &guest_token))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);

    // 只读：没有写入口（POST 不会成功）。
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", PLUGINS_PATH, &json!({})),
            &reader_token,
        ))
        .await
        .expect("request must not fail");
    let (status, _) = read_body(response).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    // 没有 Agent 服务时，启停写入是真实的 503，而不是假成功。
    let owner_token = bootstrap_owner(&app).await;
    let (status, body) = put_tool(&app, &owner_token, "alpha", false).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["code"], ERROR_CODE_AGENT_UNAVAILABLE);
}

#[tokio::test]
async fn plugins_returns_real_registry_tools_provider_and_capabilities_without_leaking() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let store = Arc::new(SqliteStore::open(dir.path().join("plugins.db")).expect("open store"));
    let workspace = Workspace::open_existing(dir.path()).expect("open existing workspace");
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        "http://127.0.0.1:9/v1".to_owned(),
        MODEL,
        ApiKey::new(PROVIDER_KEY),
    ))
    .expect("build real provider description");
    let agent = AgentService::new(Arc::new(provider))
        .with_model(MODEL)
        .with_redacted_secret(PROVIDER_KEY)
        .with_tools(stub_registry());
    let state = AppState::with_sqlite_store(Config::default(), store)
        .with_workspace(Arc::new(workspace))
        .with_agent(agent);
    create_user(
        &state,
        "guest@example.com",
        "guest",
        "plugins-test-password",
    );
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let (status, bytes) = get_plugins(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let encoded = String::from_utf8_lossy(&bytes);
    for forbidden in [
        PROVIDER_KEY,
        SCHEMA_SECRET,
        INTERNAL_PATH,
        "parameters",
        "x-internal",
        "command",
        "apiKey",
        "\"parameters\"",
    ] {
        assert!(
            !encoded.contains(forbidden),
            "plugins response must not leak {forbidden:?}: {encoded}"
        );
    }
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        body["data"],
        json!({
            "agentConfigured": true,
            "tools": [
                {"name": "alpha", "description": "alpha stub tool description", "enabled": true},
                {"name": "zeta", "description": "zeta stub tool description", "enabled": true}
            ],
            "provider": {
                "providerType": "openai_compatible",
                "protocol": "openai_chat_completions",
                "model": MODEL,
                "credentialsConfigured": true,
                "endpointOrigin": "http://127.0.0.1:9",
                "probeSupported": true
            },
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
            }
        })
    );
    assert!(
        !body["data"]["provider"]["endpointOrigin"]
            .as_str()
            .expect("origin")
            .contains("/v1"),
        "provider origin must not include the configured path"
    );

    // 角色权限不足仍先于内容返回 403。
    let (status, body) = login(&app, "guest@example.com", "plugins-test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let guest_token = body["data"]["token"].as_str().expect("token").to_owned();
    let response = app
        .clone()
        .oneshot(with_token(request("GET", PLUGINS_PATH), &guest_token))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
}

#[tokio::test]
async fn plugins_tool_toggle_requires_chat_write_is_scoped_and_returns_merged_inventory() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let store =
        Arc::new(SqliteStore::open(dir.path().join("plugins-toggle.db")).expect("open store"));
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
        "http://127.0.0.1:9/v1".to_owned(),
        MODEL,
        ApiKey::new(PROVIDER_KEY),
    ))
    .expect("build real provider description");
    let agent = AgentService::new(Arc::new(provider))
        .with_model(MODEL)
        .with_tools(stub_registry());
    let state = AppState::with_sqlite_store(Config::default(), store).with_agent(agent);
    create_user(
        &state,
        "reader@example.com",
        "readonly",
        "plugins-test-password",
    );
    create_user(
        &state,
        "member@example.com",
        "member",
        "plugins-test-password",
    );
    let app = app_from(state);
    let owner_token = bootstrap_owner(&app).await;
    let (status, body) = login(&app, "reader@example.com", "plugins-test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reader_token = body["data"]["token"].as_str().expect("token").to_owned();
    let (status, body) = login(&app, "member@example.com", "plugins-test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let member_token = body["data"]["token"].as_str().expect("token").to_owned();

    // 未认证：401。
    let response = app
        .clone()
        .oneshot(json_request(
            "PUT",
            &tool_path("alpha"),
            &json!({ "enabled": false }),
        ))
        .await
        .expect("request must not fail");
    let (status, _) = read_body(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // readonly 只有 chat:read：403，不写偏好。
    let (status, body) = put_tool(&app, &reader_token, "alpha", false).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);

    // 请求体非法：400。
    for invalid in [
        json!({}),
        json!({ "enabled": false, "extra": 1 }),
        json!({ "enabled": "false" }),
    ] {
        let (status, body) = send(
            &app,
            with_token(
                json_request("PUT", &tool_path("alpha"), &invalid),
                &owner_token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid} -> {body}");
    }

    // 未知工具：404 且不写任何偏好。
    let (status, body) = put_tool(&app, &owner_token, "ghost", false).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_TOOL_NOT_FOUND);
    assert_eq!(body["message"], ERROR_MESSAGE_TOOL_NOT_FOUND);
    let (status, body) = send(&app, with_token(request("GET", PLUGINS_PATH), &owner_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], true);
    assert_eq!(body["data"]["tools"][1]["enabled"], true);

    // 停用 alpha：返回合并后的完整清单（工具、Provider、能力都还在）。
    let (status, body) = put_tool(&app, &owner_token, "alpha", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["agentConfigured"], true);
    assert_eq!(
        body["data"]["tools"][0],
        json!({
            "name": "alpha",
            "description": "alpha stub tool description",
            "enabled": false
        })
    );
    assert_eq!(body["data"]["tools"][1]["name"], "zeta");
    assert_eq!(body["data"]["tools"][1]["enabled"], true);
    assert!(body["data"]["provider"].is_object());
    assert_eq!(body["data"]["capabilities"]["toolPreferences"], true);
    let encoded = body.to_string();
    for forbidden in [
        PROVIDER_KEY,
        SCHEMA_SECRET,
        INTERNAL_PATH,
        "parameters",
        "x-internal",
        "command",
    ] {
        assert!(
            !encoded.contains(forbidden),
            "toggle response must not leak {forbidden:?}: {encoded}"
        );
    }

    // 当前用户的 GET 反映停用；其他用户看到的是自己的默认启用状态。
    let (status, body) = send(&app, with_token(request("GET", PLUGINS_PATH), &owner_token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], false);
    let (status, body) = send(
        &app,
        with_token(request("GET", PLUGINS_PATH), &member_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], true);

    // member 停用 alpha 后，owner 已停用；owner 重新启用后 member 仍保持停用。
    let (status, body) = put_tool(&app, &member_token, "alpha", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], false);
    let (status, body) = put_tool(&app, &owner_token, "alpha", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], true);
    let (status, body) = send(
        &app,
        with_token(request("GET", PLUGINS_PATH), &member_token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], false);
    // zeta 从未被切换：仍默认启用。
    assert_eq!(body["data"]["tools"][1]["enabled"], true);

    // 重复应用同一状态是幂等的成功。
    let (status, body) = put_tool(&app, &owner_token, "alpha", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["enabled"], true);
    assert_eq!(body["data"]["tools"][1]["enabled"], true);
}

/// 记录执行次数的测试工具；只为运行时禁用测试提供可观察的真实执行。
struct CountingTool {
    name: &'static str,
    calls: Arc<AtomicUsize>,
}

impl Tool for CountingTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: format!("{} counting tool", self.name),
            parameters: json!({ "type": "object" }),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        let calls = Arc::clone(&self.calls);
        let name = self.name;
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<String, ToolError>(format!("{name} executed"))
        })
    }
}

fn tool_call_step(call: ToolCall) -> MockStep {
    Ok(vec![
        ProviderEvent::ToolCall(call),
        ProviderEvent::Finished {
            finish_reason: Some("tool_calls".to_owned()),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    ])
}

fn text_step(text: &str) -> MockStep {
    Ok(vec![
        ProviderEvent::TextDelta(text.to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    ])
}

#[tokio::test]
async fn disabled_tools_are_hidden_from_the_provider_and_rejected_at_execution() {
    let alpha_calls = Arc::new(AtomicUsize::new(0));
    let zeta_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(
            CountingTool {
                name: "alpha",
                calls: Arc::clone(&alpha_calls),
            },
            false,
        )
        .expect("register alpha");
    registry
        .register(
            CountingTool {
                name: "zeta",
                calls: Arc::clone(&zeta_calls),
            },
            false,
        )
        .expect("register zeta");
    // 模型先尝试调用已停用的 zeta（应被拒绝），再调用启用的 alpha（应执行）。
    let mock = Arc::new(MockProvider::new(vec![
        tool_call_step(ToolCall::new("call_disabled", "zeta", "{}")),
        tool_call_step(ToolCall::new("call_enabled", "alpha", "{}")),
        text_step("done"),
    ]));
    let agent = AgentService::new(mock.clone())
        .with_model("runtime-model")
        .with_tools(Arc::new(registry));
    let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory store"));
    let state = AppState::with_sqlite_store(Config::default(), store).with_agent(agent);
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    // 只停用 zeta；alpha 保持默认启用。
    let (status, body) = put_tool(&app, &token, "zeta", false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tools"][0]["name"], "alpha");
    assert_eq!(body["data"]["tools"][0]["enabled"], true);
    assert_eq!(body["data"]["tools"][1]["name"], "zeta");
    assert_eq!(body["data"]["tools"][1]["enabled"], false);

    let session_id = create_session(&app, &token, "plugins runtime").await;
    append_user_message(&app, &token, &session_id, "use zeta then alpha").await;
    let (status, body) = run_turn(&app, &token, &session_id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "completed", "{body}");

    // Provider 的每一次请求都只看到启用中的工具：停用的 zeta 不暴露。
    let requests = mock.recorded_requests();
    assert_eq!(requests.len(), 3, "zeta call, alpha call, final text");
    for request in &requests {
        let names: Vec<&str> = request
            .tools
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["alpha"],
            "disabled tool leaked into provider tools"
        );
    }
    assert_eq!(
        zeta_calls.load(Ordering::SeqCst),
        0,
        "disabled tool must never execute"
    );
    assert_eq!(
        alpha_calls.load(Ordering::SeqCst),
        1,
        "enabled tool still executes"
    );

    // 模型仍尝试调用停用工具时，执行层按未知工具拒绝（纵深防御），并留下错误工具结果。
    let messages = body["data"]["messages"].as_array().expect("turn messages");
    let zeta_result = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call_disabled")
        .expect("disabled tool result message");
    assert_eq!(zeta_result["is_error"], true);
    assert!(
        zeta_result["content"]
            .as_str()
            .expect("tool result content")
            .contains("unknown tool: zeta"),
        "unexpected disabled tool result: {zeta_result}"
    );
    let alpha_result = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "call_enabled")
        .expect("enabled tool result message");
    assert_eq!(alpha_result["is_error"], false);
    assert_eq!(alpha_result["content"], "alpha executed");
}
