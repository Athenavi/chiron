//! 真实 HTTP 集成测试：绑定 `127.0.0.1:0`（端口由系统分配），不启动 GUI、不访问外网。
//!
//! 覆盖：`/healthz`、经 `ConnectInfo` 的本地 owner 引导、创建会话/消息、无 Agent 时 turns 503、
//! 启动时注入 Provider（对本地 mock 返回 500 时得到 200 + failed 回合而非 503）、
//! 跨重启持久化、注入 shutdown 通道后的优雅退出，以及 `check_health` 的失败分支。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use chiron_cli::{AgentMode, CliError, ServerOptions, agent_mode_from_lookup, bind, check_health};
use chiron_gateway::config::{DEFAULT_HEALTH_PATH, ERROR_CODE_AGENT_UNAVAILABLE};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;

const WAIT: Duration = Duration::from_secs(10);

fn disabled_agent() -> AgentMode {
    AgentMode::Disabled("test fixture: agent intentionally disabled".to_owned())
}

fn server_options(dir: &TempDir, agent: AgentMode) -> ServerOptions {
    ServerOptions {
        data_dir: dir.path().to_path_buf(),
        bind: "127.0.0.1:0".parse().expect("valid loopback address"),
        allow_non_loopback: false,
        agent,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("HTTP client")
}

/// 已启动的测试服务器与用于优雅关闭的句柄。
struct RunningServer {
    addr: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), CliError>>,
}

async fn start(gateway: chiron_cli::Gateway) -> RunningServer {
    let addr = gateway.local_addr();
    let (shutdown, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        gateway
            .serve(async move {
                let _ = rx.await;
            })
            .await
    });
    RunningServer {
        addr,
        shutdown,
        task,
    }
}

async fn stop(server: RunningServer) {
    let RunningServer {
        addr,
        shutdown,
        task,
    } = server;
    let _ = shutdown.send(());
    let result = tokio::time::timeout(WAIT, task)
        .await
        .unwrap_or_else(|_| panic!("server at {addr} did not stop within {WAIT:?}"));
    result
        .expect("server task must not panic")
        .expect("server must stop cleanly");
}

async fn read_json(response: reqwest::Response) -> Value {
    let status = response.status();
    let bytes = response.bytes().await.expect("read response body");
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        panic!(
            "invalid JSON in HTTP {status} response: {error}: {}",
            String::from_utf8_lossy(&bytes)
        )
    })
}

/// 通过真实回环 TCP 连接做本地 owner 免口令引导；成功依赖网关的 `ConnectInfo`。
async fn bootstrap_token(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/v1/auth/session"))
        .send()
        .await
        .expect("bootstrap request");
    assert_eq!(
        response.status(),
        200,
        "local loopback bootstrap must succeed through ConnectInfo"
    );
    let body = read_json(response).await;
    assert_eq!(body["success"], json!(true));
    assert_eq!(body["data"]["user"]["role"], json!("owner"));
    assert_eq!(body["data"]["user"]["email"], json!("owner@chiron.local"));
    body["data"]["token"]
        .as_str()
        .expect("bootstrap token string")
        .to_owned()
}

/// 极简本地 HTTP 服务：接受一个连接、读取请求后写死响应；仅用于模拟 Provider/健康检查对端。
fn spawn_raw_http(status: &'static str, body: &'static str) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind raw HTTP listener");
    let addr = listener.local_addr().expect("raw HTTP listener address");
    std::thread::spawn(move || {
        use std::io::{Read, Write};

        if let Ok((mut stream, _)) = listener.accept() {
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_persists_auth_sessions_and_messages_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let client = http_client();

    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway");
    let database_path = gateway.database_path().to_path_buf();
    assert!(database_path.ends_with("chiron.db"));
    assert!(!gateway.agent_enabled());
    assert_ne!(gateway.local_addr().port(), 0);

    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);

    // 1. /healthz：网关原始响应与 CLI 的 check_health 都通过
    let health = client
        .get(format!("{base}{DEFAULT_HEALTH_PATH}"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), 200);
    assert_eq!(read_json(health).await, json!({"status": "ok"}));
    let report = check_health(&base).await.expect("CLI health check passes");
    assert_eq!(report.endpoint, format!("{base}/healthz"));
    assert_eq!(report.status, 200);

    // 2. 本地 owner 引导（真实来源地址必须是回环）
    let token = bootstrap_token(&client, &base).await;
    assert!(token.starts_with("chiron_"));

    // 3. 创建会话
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": "cli integration"}))
        .send()
        .await
        .expect("create session request");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    assert_eq!(created["data"]["title"], json!("cli integration"));

    // 4. 追加消息
    let message = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .json(&json!({"content": "hello from chiron-cli"}))
        .send()
        .await
        .expect("create message request");
    assert_eq!(message.status(), 201);
    let message = read_json(message).await;
    assert_eq!(message["data"]["role"], json!("user"));
    assert_eq!(message["data"]["content"], json!("hello from chiron-cli"));
    assert_eq!(message["data"]["seq"], json!(1));

    // 5. 读回消息（按 seq 升序）
    let listed = client
        .get(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list messages request");
    assert_eq!(listed.status(), 200);
    let listed = read_json(listed).await;
    assert_eq!(listed["data"]["total"], json!(1));
    assert_eq!(
        listed["data"]["items"][0]["content"],
        json!("hello from chiron-cli")
    );

    // 6. 没有注入 Agent：turns 返回 503 service_unavailable，但服务继续可用
    let turn = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(turn.status(), 503);
    let turn = read_json(turn).await;
    assert_eq!(turn["code"], json!(ERROR_CODE_AGENT_UNAVAILABLE));

    stop(server).await;

    // 7. 跨重启：同一 SQLite 重新装配，旧 token、会话与消息仍然有效
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("rebind gateway");
    assert_eq!(gateway.database_path(), database_path.as_path());
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);

    let sessions = client
        .get(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list sessions after restart");
    assert_eq!(sessions.status(), 200);
    let sessions = read_json(sessions).await;
    assert_eq!(sessions["data"]["total"], json!(1));
    assert_eq!(sessions["data"]["items"][0]["id"], json!(session_id));

    let messages = client
        .get(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list messages after restart");
    assert_eq!(messages.status(), 200);
    let messages = read_json(messages).await;
    assert_eq!(messages["data"]["total"], json!(1));
    assert_eq!(
        messages["data"]["items"][0]["content"],
        json!("hello from chiron-cli")
    );

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabled_agent_is_injected_and_provider_failure_is_a_failed_turn_not_503() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock_provider = spawn_raw_http("500 Internal Server Error", "{}");
    let env: HashMap<&str, String> = HashMap::from([
        ("CHIRON_OPENAI_API_KEY", "sk-cli-test-secret".to_owned()),
        ("CHIRON_OPENAI_MODEL", "cli-test-model".to_owned()),
        (
            "CHIRON_OPENAI_BASE_URL",
            format!("http://{mock_provider}/v1"),
        ),
    ]);
    let agent = agent_mode_from_lookup(|key| env.get(key).cloned());
    assert!(
        agent.is_enabled(),
        "fixture env must enable the agent: {}",
        agent.disabled_reason().unwrap_or_default()
    );

    let gateway = bind(&server_options(&dir, agent))
        .await
        .expect("bind gateway with agent");
    assert!(gateway.agent_enabled());
    let server = start(gateway).await;
    let base = format!("http://{}", server.addr);
    let client = http_client();

    let token = bootstrap_token(&client, &base).await;
    let created = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth(&token)
        .json(&json!({"title": "agent turn"}))
        .send()
        .await
        .expect("create session request");
    assert_eq!(created.status(), 201);
    let created = read_json(created).await;
    let session_id = created["data"]["id"]
        .as_str()
        .expect("session id string")
        .to_owned();
    let message = client
        .post(format!("{base}/v1/sessions/{session_id}/messages"))
        .bearer_auth(&token)
        .json(&json!({"content": "ping"}))
        .send()
        .await
        .expect("create message request");
    assert_eq!(message.status(), 201);

    // Provider 指向本地 mock 并收到 500：网关把 Provider 失败收尾为 200 + failed 回合，
    // 而不是未注入 Agent 时的 503。整个测试只访问 127.0.0.1。
    let turn = client
        .post(format!("{base}/v1/sessions/{session_id}/turns"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .expect("turn request");
    assert_eq!(
        turn.status(),
        200,
        "provider failure must be a failed turn, not 503"
    );
    let turn = read_json(turn).await;
    assert_eq!(turn["success"], json!(true));
    assert_eq!(turn["data"]["status"], json!("failed"));

    stop(server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_signal_stops_the_server_and_closes_the_listener() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = bind(&server_options(&dir, disabled_agent()))
        .await
        .expect("bind gateway");
    let addr = gateway.local_addr();
    let (shutdown, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        gateway
            .serve(async move {
                let _ = rx.await;
            })
            .await
    });

    let response = http_client()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .expect("health request before shutdown");
    assert_eq!(response.status(), 200);

    shutdown.send(()).expect("shutdown receiver must be alive");
    tokio::time::timeout(WAIT, task)
        .await
        .expect("server must stop promptly after the shutdown signal")
        .expect("server task must not panic")
        .expect("server must stop cleanly");

    // 监听 socket 已释放：新连接应失败，而不是继续有机会被处理。
    assert!(
        tokio::net::TcpStream::connect(addr).await.is_err(),
        "listener at {addr} must be closed after shutdown"
    );
}

#[tokio::test]
async fn bind_rejects_non_loopback_before_touching_the_filesystem() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("never-created");
    let options = ServerOptions {
        data_dir: data_dir.clone(),
        bind: "0.0.0.0:0".parse().expect("valid non-loopback address"),
        allow_non_loopback: false,
        agent: disabled_agent(),
    };
    let error = bind(&options)
        .await
        .err()
        .expect("non-loopback bind must be refused");
    assert!(matches!(error, CliError::Usage(_)));
    assert_eq!(error.exit_code(), 2);
    let message = error.to_string();
    assert!(message.contains("non-loopback"), "{message}");
    assert!(message.contains("--allow-non-loopback"), "{message}");
    assert!(
        !data_dir.exists(),
        "a refused bind must not create the data directory"
    );
}

#[tokio::test]
async fn health_check_fails_on_non_2xx_invalid_json_and_unexpected_payloads() {
    let status_500 = spawn_raw_http("500 Internal Server Error", "{\"status\":\"ok\"}");
    let error = check_health(&format!("http://{status_500}"))
        .await
        .expect_err("HTTP 500 must fail");
    assert_eq!(error.exit_code(), 1);
    let message = error.to_string();
    assert!(message.contains("HTTP 500"), "{message}");

    let redirect = spawn_raw_http("302 Found", "{\"status\":\"ok\"}");
    let error = check_health(&format!("http://{redirect}"))
        .await
        .expect_err("redirects must not be followed");
    assert!(error.to_string().contains("HTTP 302"), "{error}");

    let invalid_json = spawn_raw_http("200 OK", "definitely not json");
    let error = check_health(&format!("http://{invalid_json}"))
        .await
        .expect_err("invalid JSON must fail");
    let message = error.to_string();
    assert!(message.contains("invalid JSON"), "{message}");
    assert!(
        !message.contains("definitely"),
        "body must not leak: {message}"
    );

    let wrong_status = spawn_raw_http("200 OK", "{\"status\":\"down\"}");
    let error = check_health(&format!("http://{wrong_status}"))
        .await
        .expect_err("status != ok must fail");
    let message = error.to_string();
    assert!(message.contains("unexpected payload"), "{message}");

    let non_string_status = spawn_raw_http("200 OK", "{\"status\":1}");
    let error = check_health(&format!("http://{non_string_status}"))
        .await
        .expect_err("non-string status must fail");
    assert!(error.to_string().contains("unexpected payload"), "{error}");

    let not_an_object = spawn_raw_http("200 OK", "[\"ok\"]");
    let error = check_health(&format!("http://{not_an_object}"))
        .await
        .expect_err("non-object JSON must fail");
    assert!(error.to_string().contains("unexpected payload"), "{error}");
}
