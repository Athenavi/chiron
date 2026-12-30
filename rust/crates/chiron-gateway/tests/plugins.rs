//! `GET /v1/plugins` 只读运行时扩展清单的集成测试。
//!
//! 工具来自真实的 `ToolRegistry`（仅 stub 工具替换注册项），Provider 是真实的
//! OpenAI-compatible Provider 描述；不发起任何上游或外网请求。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::Workspace;
use chiron_engine::{
    ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Tool, ToolDefinition, ToolError,
    ToolFuture, ToolRegistry,
};
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_UNAUTHORIZED};
use chiron_gateway::plugins::{PLUGINS_PATH, PLUGINS_REASON_AGENT_NOT_CONFIGURED};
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
                    "usage": false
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
                {"name": "alpha", "description": "alpha stub tool description"},
                {"name": "zeta", "description": "zeta stub tool description"}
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
                "usage": true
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
