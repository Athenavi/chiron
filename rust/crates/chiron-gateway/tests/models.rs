//! Models 只读配置与真实探活路由的集成测试。
//!
//! 使用本机回环临时端口上的手写 OpenAI-compatible stub 作为上游；被测 Provider 是真实的
//! `OpenAiCompatibleProvider`，经 `AgentService` 注入 SQLite 网关状态。不访问外网。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::{
    ApiKey, MockProvider, MockStep, OpenAiCompatibleConfig, OpenAiCompatibleProvider, Provider,
};
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_INVALID_MODEL_PROVIDER,
    ERROR_CODE_MODEL_PROVIDER_CONFLICT, ERROR_CODE_PROBE_IN_PROGRESS,
    ERROR_CODE_PROVIDER_UNAVAILABLE, ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_PROBE_IN_PROGRESS,
    ERROR_MESSAGE_PROVIDER_UNAVAILABLE, ERROR_MESSAGE_UNAUTHORIZED, MODELS_REASON_NOT_CONFIGURED,
};
use chiron_gateway::router::router;
use chiron_gateway::{AgentService, AppState};
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const API_KEY: &str = "sk-gateway-models-secret-0123456789";
const MODEL: &str = "stub-models-gpt";

// ---------------------------------------------------------------------------
// 手写回环 OpenAI-compatible stub
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct StubRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl StubRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

enum Reply {
    Bytes(Vec<u8>),
    Hang,
}

type Responder = dyn Fn(&StubRequest) -> Reply + Send + Sync + 'static;

struct StubServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<StubRequest>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl StubServer {
    async fn spawn<F>(respond: F) -> Self
    where
        F: Fn(&StubRequest) -> Reply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback stub");
        let addr = listener.local_addr().expect("read stub address");
        let requests: Arc<Mutex<Vec<StubRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let respond: Arc<Responder> = Arc::new(respond);
        let recorded = Arc::clone(&requests);
        let accept = tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let respond = Arc::clone(&respond);
                connections.push(tokio::spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    recorded
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(request.clone());
                    match respond(&request) {
                        Reply::Bytes(bytes) => {
                            let _ = stream.write_all(&bytes).await;
                            let _ = stream.shutdown().await;
                        }
                        Reply::Hang => {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    }
                }));
            }
        });
        Self {
            addr,
            requests,
            tasks: vec![accept],
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<StubRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<StubRequest> {
    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + content_length {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some(StubRequest {
        method,
        target,
        headers,
        body: buffer[header_end..buffer.len().min(header_end + content_length)].to_vec(),
    })
}

fn json_response(status: u16, body: &str) -> Reply {
    Reply::Bytes(
        format!(
            "HTTP/1.1 {status} status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn sse_ok() -> Reply {
    Reply::Bytes(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
          data: {\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}\n\n\
          data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
          data: [DONE]\n\n"
            .to_vec(),
    )
}

// ---------------------------------------------------------------------------
// 网关测试辅助
// ---------------------------------------------------------------------------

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

async fn get_models(app: &Router, token: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(with_token(request("GET", "/v1/models"), token))
        .await
        .expect("request must not fail");
    read_body(response).await
}

async fn probe_models(app: &Router, token: &str) -> (StatusCode, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", "/v1/models/probe", &json!({})),
            token,
        ))
        .await
        .expect("request must not fail");
    read_body(response).await
}

async fn login_token(app: &Router, email: &str, password: &str) -> String {
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": password }),
        ))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::OK);
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

async fn provider_list(app: &Router, token: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(request("GET", "/v1/models/providers"), token))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn create_provider(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", "/v1/models/providers", body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn update_provider(app: &Router, token: &str, id: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("PUT", &format!("/v1/models/providers/{id}"), body),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn delete_provider(app: &Router, token: &str, id: &str) -> StatusCode {
    let response = app
        .clone()
        .oneshot(with_token(
            request("DELETE", &format!("/v1/models/providers/{id}")),
            token,
        ))
        .await
        .expect("request must not fail");
    response.status()
}

async fn set_default_provider(app: &Router, token: &str, id: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request(
                "POST",
                &format!("/v1/models/providers/{id}/default"),
                &json!({}),
            ),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn probe_provider(app: &Router, token: &str, id: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request(
                "POST",
                &format!("/v1/models/providers/{id}/probe"),
                &json!({}),
            ),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": title })),
            token,
        ))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::CREATED);
    body["data"]["id"].as_str().expect("session id").to_owned()
}

async fn append_user_message(app: &Router, token: &str, session_id: &str, content: &str) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": content }),
            ),
            token,
        ))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "append message failed: {body}");
}

async fn run_turn(app: &Router, token: &str, session_id: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/turns"),
                &json!({}),
            ),
            token,
        ))
        .await
        .expect("request must not fail");
    status_json(response).await
}

fn sqlite_state(config: Config) -> (tempfile::TempDir, AppState, Arc<SqliteStore>) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let path = dir.path().join("models.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(config, Arc::clone(&store));
    (dir, state, store)
}

fn openai_provider(stub: &StubServer, response_timeout: Duration) -> Arc<dyn Provider> {
    Arc::new(
        OpenAiCompatibleProvider::new(
            OpenAiCompatibleConfig::new(stub.base_url(), MODEL, ApiKey::new(API_KEY))
                .with_response_timeout(response_timeout),
        )
        .expect("build real provider"),
    )
}

fn state_with_provider(
    provider: Arc<dyn Provider>,
    config: Config,
) -> (tempfile::TempDir, AppState) {
    let (dir, state, _store) = sqlite_state(config);
    let agent = AgentService::new(provider)
        .with_model(MODEL)
        .with_redacted_secret(API_KEY);
    (dir, state.with_agent(agent))
}

#[tokio::test]
async fn models_read_requires_bearer_then_chat_read_and_reports_unconfigured() {
    let app = app_from(AppState::default());

    let response = app
        .clone()
        .oneshot(request("GET", "/v1/models"))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    assert_eq!(body["message"], ERROR_MESSAGE_UNAUTHORIZED);

    let token = bootstrap_owner(&app).await;
    let (status, bytes) = get_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        body,
        json!({
            "success": true,
            "data": {
                "configured": false,
                "provider": null,
                "reason": MODELS_REASON_NOT_CONFIGURED
            }
        })
    );
    assert!(
        !String::from_utf8_lossy(&bytes)
            .to_ascii_lowercase()
            .contains("api_key"),
        "unconfigured response must not carry credential fields"
    );

    // 探活需要已注入 Provider：未配置时 503，而不是 200 + ok。
    let (status, bytes) = probe_models(&app, &token).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["code"], ERROR_CODE_PROVIDER_UNAVAILABLE);
    assert_eq!(body["message"], ERROR_MESSAGE_PROVIDER_UNAVAILABLE);
    assert_eq!(body["success"], false);
}

#[tokio::test]
async fn models_probe_requires_authentication_and_chat_write() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(SqliteStore::open(dir.path().join("models.db")).expect("store"));
    let state = AppState::with_sqlite_store(Config::default(), store);
    let reader = state
        .auth_store()
        .create_user(chiron_gateway::auth::NewUser {
            email: "reader@example.com".to_owned(),
            username: String::new(),
            name: "Reader".to_owned(),
            role: "readonly".to_owned(),
            password: Some("models-test-password".to_owned()),
        })
        .expect("create readonly");
    assert!(!reader.id.is_empty());
    let app = app_from(state);

    // 未认证先于 403/503：探活没有 Bearer 时是 401。
    let response = app
        .clone()
        .oneshot(json_request("POST", "/v1/models/probe", &json!({})))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": "reader@example.com", "password": "models-test-password" }),
        ))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::OK);
    let reader_token = body["data"]["token"].as_str().expect("token").to_owned();

    // readonly 有 chat:read 但无 chat:write：配置可读，探活被 403 拒绝。
    let (status, _) = get_models(&app, &reader_token).await;
    assert_eq!(status, StatusCode::OK);
    let (status, bytes) = probe_models(&app, &reader_token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);
}

#[tokio::test]
async fn models_returns_safe_provider_description_and_probes_with_real_stub_round_trip() {
    let stub = StubServer::spawn(|_| sse_ok()).await;
    let (_dir, state) = state_with_provider(
        openai_provider(&stub, Duration::from_secs(5)),
        Config::default(),
    );
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let (status, bytes) = get_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let encoded = String::from_utf8_lossy(&bytes);
    assert!(!encoded.contains(API_KEY), "models response leaked API key");
    assert!(
        !encoded.contains("apiKey"),
        "models response has a key field"
    );
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        body["data"],
        json!({
            "configured": true,
            "provider": {
                "providerType": "openai_compatible",
                "protocol": "openai_chat_completions",
                "model": MODEL,
                "credentialsConfigured": true,
                "endpointOrigin": stub.origin(),
                "probeSupported": true
            },
            "reason": null
        })
    );
    assert!(
        !body["data"]["provider"]["endpointOrigin"]
            .as_str()
            .expect("origin")
            .contains("/v1"),
        "endpointOrigin must not include the path"
    );

    let (status, bytes) = probe_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let encoded = String::from_utf8_lossy(&bytes);
    assert!(!encoded.contains(API_KEY), "probe response leaked API key");
    assert!(!encoded.contains("apiKey"));
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["data"]["status"], "ok");
    assert_eq!(body["data"]["code"], "ok");
    assert_eq!(body["data"]["retryable"], false);
    assert_eq!(body["data"]["httpStatus"], Value::Null);
    assert_eq!(body["data"]["model"], MODEL);
    assert!(body["data"]["latencyMs"].is_u64());

    let requests = stub.requests();
    assert_eq!(requests.len(), 1, "probe must reach the real provider once");
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/v1/chat/completions");
    let expected_auth = format!("Bearer {API_KEY}");
    assert_eq!(
        request.header("authorization"),
        Some(expected_auth.as_str())
    );
    let probe_body: Value = serde_json::from_slice(&request.body).expect("probe body is JSON");
    assert_eq!(probe_body["model"], MODEL);
    assert_eq!(
        probe_body["messages"][0]["content"],
        "Reply with the single word OK."
    );

    // GET 不触发上游调用；只有显式探活才发请求。
    let (status, _) = get_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stub.requests().len(), 1);
}

#[tokio::test]
async fn upstream_auth_and_server_failures_are_classified_without_breaking_gateway_auth() {
    let statuses = [401u16, 500u16];
    for upstream_status in statuses {
        let stub = StubServer::spawn(move |_| {
            json_response(
                upstream_status,
                &format!(
                    "{{\"error\":{{\"message\":\"upstream rejected credential {API_KEY}\"}}}}"
                ),
            )
        })
        .await;
        let (_dir, state) = state_with_provider(
            openai_provider(&stub, Duration::from_secs(5)),
            Config::default(),
        );
        let app = app_from(state);
        let token = bootstrap_owner(&app).await;

        let (status, bytes) = probe_models(&app, &token).await;
        // 上游 401/500 不得伪装成网关 200 + ok，也不能冒充网关自身的 401/403。
        assert_eq!(status, StatusCode::OK, "upstream status {upstream_status}");
        let encoded = String::from_utf8_lossy(&bytes);
        assert!(!encoded.contains(API_KEY), "probe body leaked API key");
        assert!(!encoded.contains("upstream rejected credential"));
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["status"], "failed");
        assert_eq!(body["data"]["httpStatus"], upstream_status);
        let expected_code = if upstream_status == 401 {
            "upstream_unauthorized"
        } else {
            "upstream_server_error"
        };
        assert_eq!(body["data"]["code"], expected_code);
        let expected_retryable = upstream_status != 401;
        assert_eq!(body["data"]["retryable"], expected_retryable);

        // 网关会话仍有效：同一个 token 仍可读取配置。
        let (status, _) = get_models(&app, &token).await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn models_probe_timeout_is_reported_as_a_failed_probe() {
    let stub = StubServer::spawn(|_| Reply::Hang).await;
    let (_dir, state) = state_with_provider(
        openai_provider(&stub, Duration::from_secs(30)),
        Config {
            request_timeout: Duration::from_millis(500),
            ..Config::default()
        },
    );
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let started = std::time::Instant::now();
    let (status, bytes) = probe_models(&app, &token).await;
    let elapsed = started.elapsed();
    assert_eq!(
        status,
        StatusCode::OK,
        "probe timeout is classified, not an opaque HTTP error"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "probe must honor the bounded timeout"
    );
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["code"], "timeout");
    assert_eq!(body["data"]["retryable"], true);
    assert_eq!(body["data"]["httpStatus"], Value::Null);
    assert!(body["data"]["latencyMs"].as_u64().expect("latency") >= 350);
}

#[tokio::test]
async fn models_probe_rejects_a_second_concurrent_probe() {
    let started = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&started);
    let stub = StubServer::spawn(move |_| {
        flag.store(true, Ordering::SeqCst);
        Reply::Hang
    })
    .await;
    let (_dir, state) = state_with_provider(
        openai_provider(&stub, Duration::from_secs(30)),
        Config {
            request_timeout: Duration::from_millis(800),
            ..Config::default()
        },
    );
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let first_app = app.clone();
    let first_token = token.clone();
    let first = tokio::spawn(async move { probe_models(&first_app, &first_token).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first probe must reach the upstream");

    let (status, bytes) = probe_models(&app, &token).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["code"], ERROR_CODE_PROBE_IN_PROGRESS);
    assert_eq!(body["message"], ERROR_MESSAGE_PROBE_IN_PROGRESS);

    let (status, first_bytes) = first.await.expect("first probe task must finish");
    assert_eq!(status, StatusCode::OK);
    let first_body: Value = serde_json::from_slice(&first_bytes).expect("json");
    assert_eq!(first_body["data"]["code"], "timeout");
    assert_eq!(
        stub.requests().len(),
        1,
        "rejected concurrent probe must not call upstream"
    );
}

#[tokio::test]
async fn mock_provider_is_reported_as_mock_and_never_probed_as_ok() {
    let (_dir, state, _store) = sqlite_state(Config::default());
    let state = state.with_agent(AgentService::new(Arc::new(MockProvider::new(Vec::new()))));
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let (status, bytes) = get_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["data"]["configured"], true);
    assert_eq!(body["data"]["provider"]["providerType"], "mock");
    assert_eq!(body["data"]["provider"]["probeSupported"], false);
    assert_eq!(body["data"]["provider"]["credentialsConfigured"], false);

    let (status, bytes) = probe_models(&app, &token).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(body["data"]["status"], "unsupported");
    assert_eq!(body["data"]["code"], "probe_unsupported");
    assert_ne!(body["data"]["status"], "ok");
}

// ---------------------------------------------------------------------------
// 部署级 Provider 注册表：RBAC、CRUD、校验、无明文密钥
// ---------------------------------------------------------------------------

const PROVIDER_PASSWORD: &str = "provider-test-password-14";
const MISSING_ENV_NAME: &str = "CHIRON_TEST_UNSET_PROVIDER_KEY_14";

#[tokio::test]
async fn provider_registry_crud_requires_admin_and_never_stores_plaintext_secrets() {
    let (dir, state, _store) = sqlite_state(Config::default());
    let state = state.with_agent(AgentService::new(Arc::new(MockProvider::new(Vec::<
        MockStep,
    >::new()))));
    state
        .auth_store()
        .create_user(NewUser::with_password(
            "provider-member@example.com",
            PROVIDER_PASSWORD,
        ))
        .expect("create member");
    let app = app_from(state);
    let owner = bootstrap_owner(&app).await;
    let member = login_token(&app, "provider-member@example.com", PROVIDER_PASSWORD).await;

    // 未认证一律 401。
    let response = app
        .clone()
        .oneshot(request("GET", "/v1/models/providers"))
        .await
        .expect("request must not fail");
    let (status, body) = status_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);

    // 非管理员可读列表（只读），但 canManage=false；旧环境变量 Provider 作为 fallback 展示。
    let (status, body) = provider_list(&app, &member).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["canManage"], false);
    assert_eq!(body["data"]["effectiveSource"], "environment");
    assert_eq!(body["data"]["effectiveProviderId"], Value::Null);
    assert_eq!(body["data"]["legacyProvider"]["providerType"], "mock");
    assert_eq!(body["data"]["items"], json!([]));

    let (status, body) = provider_list(&app, &owner).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["canManage"], true);

    let primary_body = json!({
        "name": "Primary",
        "kind": "openai_compatible",
        "baseUrl": "http://127.0.0.1:9/v1",
        "apiKeyEnv": MISSING_ENV_NAME,
        "models": ["m1", "m2"],
        "defaultModel": "m2",
        "enabled": true
    });

    // 非管理员不能创建 / 修改 / 删除 / 设默认 / 探活。
    let (status, body) = create_provider(&app, &member, &primary_body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], ERROR_CODE_FORBIDDEN);

    // 看起来是密钥的值被当作凭据引用提交时拒绝，且响应不回显。
    let leak = "sk-live-secret-provider-0123456789";
    let mut secret_body = primary_body.clone();
    secret_body["name"] = json!("Leaky");
    secret_body["apiKeyEnv"] = json!(leak);
    let (status, body) = create_provider(&app, &owner, &secret_body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_INVALID_MODEL_PROVIDER);
    assert!(!body.to_string().contains(leak));

    // 非法 URL（凭据/query/协议）与未知 kind 均拒绝。
    for base_url in [
        "https://user:password@example.test/v1",
        "https://example.test/v1?api_key=query-secret",
        "ftp://example.test/v1",
    ] {
        let mut body = primary_body.clone();
        body["name"] = json!(format!("Bad URL {base_url}"));
        body["baseUrl"] = json!(base_url);
        let (status, error) = create_provider(&app, &owner, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "base URL {base_url}");
        assert_eq!(error["code"], ERROR_CODE_INVALID_MODEL_PROVIDER);
        assert!(!error.to_string().contains("query-secret"));
        assert!(!error.to_string().contains("password"));
    }
    let mut bad_kind = primary_body.clone();
    bad_kind["name"] = json!("Anthropic");
    bad_kind["kind"] = json!("anthropic_messages");
    let (status, body) = create_provider(&app, &owner, &bad_kind).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], ERROR_CODE_INVALID_MODEL_PROVIDER);

    // 合法创建：只保存环境变量名；缺失环境变量只影响 credentialConfigured 与运行期。
    let (status, body) = create_provider(&app, &owner, &primary_body).await;
    assert_eq!(status, StatusCode::CREATED);
    let primary = &body["data"];
    let primary_id = primary["id"].as_str().expect("provider id").to_owned();
    assert_eq!(primary["name"], "Primary");
    assert_eq!(primary["kind"], "openai_compatible");
    assert_eq!(primary["baseUrl"], "http://127.0.0.1:9/v1");
    assert_eq!(primary["apiKeyEnv"], MISSING_ENV_NAME);
    assert_eq!(primary["credentialConfigured"], false);
    assert_eq!(primary["models"], json!(["m1", "m2"]));
    assert_eq!(primary["defaultModel"], "m2");
    assert_eq!(primary["enabled"], true);
    assert_eq!(primary["isDefault"], false);
    assert!(primary.get("apiKey").is_none());
    assert!(!body.to_string().contains(leak));

    // 大小写不敏感重名 409。
    let mut duplicate = primary_body.clone();
    duplicate["name"] = json!("primary");
    let (status, body) = create_provider(&app, &owner, &duplicate).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], ERROR_CODE_MODEL_PROVIDER_CONFLICT);

    // 第二个 Provider（keyless）可用于默认/禁用约束。
    let secondary_body = json!({
        "name": "Secondary",
        "baseUrl": "http://127.0.0.1:9/v1",
        "models": ["s1"],
        "enabled": true
    });
    let (status, body) = create_provider(&app, &owner, &secondary_body).await;
    assert_eq!(status, StatusCode::CREATED);
    let secondary_id = body["data"]["id"].as_str().expect("provider id").to_owned();

    for (status, _) in [
        update_provider(&app, &member, &primary_id, &primary_body).await,
        (delete_provider(&app, &member, &primary_id).await, json!({})),
        set_default_provider(&app, &member, &primary_id).await,
        probe_provider(&app, &member, &primary_id).await,
    ] {
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // 设默认：列表显示 registry 来源与默认 id；旧 Provider 仍可展示为 fallback 信息。
    let (status, body) = set_default_provider(&app, &owner, &primary_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["isDefault"], true);
    let (status, body) = provider_list(&app, &owner).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["effectiveSource"], "registry");
    assert_eq!(body["data"]["effectiveProviderId"], primary_id);
    assert_eq!(body["data"]["legacyProvider"]["providerType"], "mock");
    assert_eq!(body["data"]["items"][0]["id"], primary_id);
    assert_eq!(body["data"]["items"][0]["isDefault"], true);

    // 默认 Provider 不能禁用（409）。
    let mut disable_primary = primary_body.clone();
    disable_primary["enabled"] = json!(false);
    let (status, body) = update_provider(&app, &owner, &primary_id, &disable_primary).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], ERROR_CODE_MODEL_PROVIDER_CONFLICT);
    let (_, body) = provider_list(&app, &owner).await;
    let items = body["data"]["items"].as_array().expect("items");
    assert!(
        items.iter().any(|item| item["id"] == primary_id
            && item["enabled"] == true
            && item["isDefault"] == true),
        "rejected update must not disable the default provider"
    );

    // 非默认 Provider 可以禁用；禁用后不能设默认。
    let mut disable_secondary = secondary_body.clone();
    disable_secondary["enabled"] = json!(false);
    let (status, body) = update_provider(&app, &owner, &secondary_id, &disable_secondary).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["enabled"], false);
    let (status, body) = set_default_provider(&app, &owner, &secondary_id).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a disabled provider must not become the default: {body}"
    );
    assert_eq!(body["code"], ERROR_CODE_MODEL_PROVIDER_CONFLICT);

    // 数据库层只保存环境变量名，不含任何 API key 值的可能性已被创建路径排除。
    let raw = rusqlite::Connection::open(dir.path().join("models.db")).expect("open raw db");
    let stored_ref: Option<String> = raw
        .query_row(
            "SELECT api_key_env FROM model_providers WHERE id = ?1",
            rusqlite::params![primary_id],
            |row| row.get(0),
        )
        .expect("stored credential reference");
    assert_eq!(stored_ref.as_deref(), Some(MISSING_ENV_NAME));
    let raw_dump: String = raw
        .query_row(
            "SELECT COALESCE(group_concat(name || '|' || base_url || '|' || COALESCE(api_key_env, ''), '|'), '')
             FROM model_providers",
            [],
            |row| row.get(0),
        )
        .expect("raw provider rows");
    assert!(!raw_dump.contains(leak));
    assert!(!raw_dump.contains("query-secret"));

    // 删除默认 Provider 后回退旧环境变量 Provider；再删返回 404。
    assert_eq!(
        delete_provider(&app, &owner, &primary_id).await,
        StatusCode::NO_CONTENT
    );
    let (status, body) = provider_list(&app, &owner).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["effectiveSource"], "environment");
    assert_eq!(body["data"]["effectiveProviderId"], Value::Null);
    assert!(
        body["data"]["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["id"] != primary_id)
    );
    assert_eq!(
        delete_provider(&app, &owner, &primary_id).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        delete_provider(&app, &owner, &secondary_id).await,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn registered_provider_probe_uses_real_upstream_and_classifies_missing_env() {
    let stub = StubServer::spawn(|_| sse_ok()).await;
    let failing = StubServer::spawn(|_| {
        json_response(
            401,
            "{\"error\":{\"message\":\"upstream rejected credential\",\"type\":\"invalid_request_error\"}}",
        )
    })
    .await;
    let (_dir, state, _store) = sqlite_state(Config::default());
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;

    let (status, body) = create_provider(
        &app,
        &token,
        &json!({
            "name": "NeedsEnv",
            "baseUrl": stub.base_url(),
            "apiKeyEnv": MISSING_ENV_NAME,
            "models": ["m-env"],
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let env_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert_eq!(body["data"]["credentialConfigured"], false);

    let (status, body) = create_provider(
        &app,
        &token,
        &json!({
            "name": "Keyless",
            "baseUrl": stub.base_url(),
            "models": ["m-keyless", "m-extra"],
            "defaultModel": "m-keyless",
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let keyless_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert_eq!(body["data"]["credentialConfigured"], false);

    let (status, body) = create_provider(
        &app,
        &token,
        &json!({
            "name": "Failing",
            "baseUrl": failing.base_url(),
            "models": ["m-fail"],
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let failing_id = body["data"]["id"].as_str().expect("id").to_owned();

    // 缺失环境变量：不访问上游，返回 200 + credential_unavailable，且不伪造成功。
    let (status, body) = probe_provider(&app, &token, &env_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["code"], "credential_unavailable");
    assert_eq!(body["data"]["httpStatus"], Value::Null);
    assert_eq!(body["data"]["model"], "m-env");
    assert_eq!(
        stub.requests().len(),
        0,
        "missing env must not call upstream"
    );

    // keyless Provider 真实探活到 stub，模型来自记录；不发送 Authorization 头。
    let (status, body) = probe_provider(&app, &token, &keyless_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["status"], "ok");
    assert_eq!(body["data"]["code"], "ok");
    assert_eq!(body["data"]["model"], "m-keyless");
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/v1/chat/completions");
    assert_eq!(requests[0].header("authorization"), None);
    let probe_body: Value =
        serde_json::from_slice(&requests[0].body).expect("probe body must be JSON");
    assert_eq!(probe_body["model"], "m-keyless");
    assert_eq!(
        probe_body["messages"][0]["content"],
        "Reply with the single word OK."
    );

    // 上游 401 以 200 + failed/upstream_unauthorized 返回，不冒充网关鉴权失败。
    let (status, body) = probe_provider(&app, &token, &failing_id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["status"], "failed");
    assert_eq!(body["data"]["code"], "upstream_unauthorized");
    assert_eq!(body["data"]["httpStatus"], 401);
    assert!(!body.to_string().contains("upstream rejected credential"));

    // 未认证、不存在的 Provider 仍按 HTTP 语义处理。
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/v1/models/providers/{keyless_id}/probe"),
            &json!({}),
        ))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let (status, body) = probe_provider(&app, &token, "prov_missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
}

#[tokio::test]
async fn switching_default_provider_changes_the_next_chat_turn_without_restart() {
    let legacy_stub = StubServer::spawn(|_| sse_ok()).await;
    let alpha_stub = StubServer::spawn(|_| sse_ok()).await;
    let beta_stub = StubServer::spawn(|_| sse_ok()).await;
    let (dir, state, _store) = sqlite_state(Config::default());
    let state = state.with_agent(
        AgentService::new(openai_provider(&legacy_stub, Duration::from_secs(5)))
            .with_model(MODEL)
            .with_redacted_secret(API_KEY),
    );
    let app = app_from(state);
    let token = bootstrap_owner(&app).await;
    let session = create_session(&app, &token, "runtime provider switch").await;
    append_user_message(&app, &token, &session, "hello").await;

    // 没有注册表默认 Provider：回退旧环境变量 Provider。
    let (status, body) = run_turn(&app, &token, &session).await;
    assert_eq!(status, StatusCode::OK, "turn failed: {body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(legacy_stub.requests().len(), 1);
    assert_eq!(alpha_stub.requests().len(), 0);
    assert_eq!(beta_stub.requests().len(), 0);
    let db_path = dir.path().join("models.db");
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        let model: Option<String> = raw
            .query_row(
                "SELECT model FROM turns ORDER BY rowid DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("latest turn model");
        assert_eq!(model.as_deref(), Some(MODEL));
    }

    // 创建两个本地 stub Provider；创建本身不改变运行时。
    let (status, alpha) = create_provider(
        &app,
        &token,
        &json!({
            "name": "Alpha",
            "baseUrl": alpha_stub.base_url(),
            "models": ["model-alpha"],
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let alpha_id = alpha["data"]["id"].as_str().expect("alpha id").to_owned();
    let (status, beta) = create_provider(
        &app,
        &token,
        &json!({
            "name": "Beta",
            "baseUrl": beta_stub.base_url(),
            "models": ["model-beta", "model-beta-2"],
            "defaultModel": "model-beta",
            "enabled": true
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let beta_id = beta["data"]["id"].as_str().expect("beta id").to_owned();

    // 仍无默认：继续走旧 Provider，不意外切换。
    let (status, body) = run_turn(&app, &token, &session).await;
    assert_eq!(status, StatusCode::OK, "turn failed: {body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(legacy_stub.requests().len(), 2);
    assert_eq!(alpha_stub.requests().len(), 0);
    assert_eq!(beta_stub.requests().len(), 0);

    // 设默认 Alpha：下一次回合必须真实请求 Alpha，且使用其 defaultModel。
    let (status, body) = set_default_provider(&app, &token, &alpha_id).await;
    assert_eq!(status, StatusCode::OK, "set default failed: {body}");
    let (status, body) = run_turn(&app, &token, &session).await;
    assert_eq!(status, StatusCode::OK, "turn failed: {body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(legacy_stub.requests().len(), 2);
    assert_eq!(alpha_stub.requests().len(), 1);
    assert_eq!(beta_stub.requests().len(), 0);
    let alpha_body: Value =
        serde_json::from_slice(&alpha_stub.requests()[0].body).expect("alpha request JSON");
    assert_eq!(alpha_body["model"], "model-alpha");
    assert_eq!(alpha_stub.requests()[0].header("authorization"), None);

    // 切换默认到 Beta（无需重启）：下一次回合请求 Beta。
    let (status, body) = set_default_provider(&app, &token, &beta_id).await;
    assert_eq!(status, StatusCode::OK, "switch default failed: {body}");
    let (status, body) = run_turn(&app, &token, &session).await;
    assert_eq!(status, StatusCode::OK, "turn failed: {body}");
    assert_eq!(body["data"]["status"], "completed");
    assert_eq!(legacy_stub.requests().len(), 2);
    assert_eq!(
        alpha_stub.requests().len(),
        1,
        "Alpha must not be called again"
    );
    assert_eq!(beta_stub.requests().len(), 1);
    let beta_body: Value =
        serde_json::from_slice(&beta_stub.requests()[0].body).expect("beta request JSON");
    assert_eq!(beta_body["model"], "model-beta");

    // 真实回合记录写入所选模型，证明持久化元数据与运行时一致。
    let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
    let total_turns: i64 = raw
        .query_row("SELECT COUNT(*) FROM turns", [], |row| row.get(0))
        .expect("count turns");
    assert_eq!(total_turns, 4);
    let last_model: Option<String> = raw
        .query_row(
            "SELECT model FROM turns ORDER BY rowid DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("latest turn model");
    assert_eq!(last_model.as_deref(), Some("model-beta"));
    let registry_default: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM model_providers WHERE is_default = 1",
            [],
            |row| row.get(0),
        )
        .expect("count defaults");
    assert_eq!(registry_default, 1);
}
