//! MCP stdio 客户端的真实子进程集成测试。
//!
//! 假服务器是 `src/bin/mcp_test_server.rs`（测试 helper 二进制）；`cargo test` 会先构建包内
//! 二进制，测试通过 Cargo 注入的 `CARGO_BIN_EXE_mcp_test_server` 定位。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chiron_engine::CancelHandle;
use chiron_engine::mcp::{McpClient, McpClientConfig, McpContent, McpError};
use serde_json::{Map, Value, json};
use tokio::time::sleep;

/// 生成不重复的临时文件名（并行测试互不干扰）。
fn unique_temp_file(prefix: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "chiron-{prefix}-{}-{serial}.txt",
        std::process::id()
    ))
}

/// 定位测试用 MCP 假服务器（随 crate 构建的测试 helper 二进制）。
fn test_server() -> PathBuf {
    let server = PathBuf::from(env!("CARGO_BIN_EXE_mcp_test_server"));
    assert!(
        server.is_file(),
        "missing MCP test server at {}; run `cargo test -p chiron-engine`",
        server.display()
    );
    server
}

fn config(args: &[&str]) -> McpClientConfig {
    McpClientConfig::new(test_server())
        .with_args(args.iter().copied())
        .with_request_timeout(Duration::from_secs(10))
        .with_call_timeout(Duration::from_secs(10))
        .with_shutdown_timeout(Duration::from_secs(5))
}

fn no_args() -> Map<String, Value> {
    Map::new()
}

async fn wait_stopped(client: &McpClient) {
    for _ in 0..150 {
        if !client.is_running() {
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
    panic!("MCP client did not stop in time");
}

async fn connected(config: McpClientConfig) -> McpClient {
    let client = McpClient::connect(config).await.expect("connect");
    client.list_tools().await.expect("list tools");
    client
}

#[tokio::test]
async fn mcp_handshake_paginates_tools_and_calls_them() {
    let client = McpClient::connect(config(&[])).await.expect("connect");
    assert_eq!(client.protocol_version(), "2025-06-18");
    assert_eq!(client.server_info().name, "mcp-test-server");
    assert_eq!(client.server_info().version, "0.1.0");
    assert!(client.capabilities().tools);
    assert!(!client.capabilities().tools_list_changed);
    assert!(client.is_running());
    assert!(client.tools().is_empty());

    let tools = client.list_tools().await.expect("list tools");
    assert_eq!(tools.len(), 11, "4 + 4 + 3 tools across three pages");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names[0], "echo");
    assert!(names.contains(&"probe"));
    assert!(names.contains(&"noise"));
    assert_eq!(client.tools(), tools);

    let echo = tools
        .iter()
        .find(|tool| tool.name == "echo")
        .expect("echo tool");
    assert!(echo.description.contains("Echo"));
    assert_eq!(echo.input_schema["type"], "object");
    assert_eq!(echo.input_schema["properties"]["text"]["type"], "string");
    assert!(echo.annotations.read_only_hint);

    let arguments = json!({ "message": "hello", "count": 2 });
    let result = client
        .call_tool("echo", arguments.as_object().expect("object").clone())
        .await
        .expect("call echo");
    assert!(!result.is_error);
    assert_eq!(result.content.len(), 1);
    assert!(matches!(result.content[0], McpContent::Text { .. }));
    assert_eq!(result.text(), arguments.to_string());
    assert!(result.structured_content.is_none());

    let failed = client
        .call_tool("fail", no_args())
        .await
        .expect("fail is a tool-level result");
    assert!(failed.is_error);
    assert_eq!(failed.text(), "tool failed");

    let unknown = client.call_tool("not_a_tool", no_args()).await;
    assert!(
        matches!(unknown, Err(McpError::UnknownTool { .. })),
        "{unknown:?}"
    );

    // 未知工具不会发送到服务端，也不会破坏会话。
    let after_unknown = client
        .call_tool("echo", no_args())
        .await
        .expect("echo again");
    assert_eq!(after_unknown.text(), "{}");

    client.shutdown().await;
    assert!(!client.is_running());
    assert_eq!(client.stop_error(), Some(McpError::NotRunning));
    assert!(client.tools().is_empty());
    assert!(matches!(
        client.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
    assert!(matches!(
        client.list_tools().await,
        Err(McpError::NotRunning)
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn mcp_negotiates_older_protocol_and_rejects_unknown_versions() {
    let older = McpClient::connect(config(&["--protocol-version", "2025-03-26"]))
        .await
        .expect("older protocol version is supported");
    assert_eq!(older.protocol_version(), "2025-03-26");
    older.list_tools().await.expect("tools with 2025-03-26");
    older.shutdown().await;

    let error = McpClient::connect(config(&["--protocol-version", "1999-01-01"]))
        .await
        .expect_err("unknown protocol version must be rejected");
    match error {
        McpError::UnsupportedProtocolVersion { version } => assert_eq!(version, "1999-01-01"),
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn mcp_enforces_tool_list_limits_and_rejects_duplicates() {
    let limited = McpClient::connect(config(&["--pages", "4"]).with_max_tools_list_pages(2))
        .await
        .expect("connect");
    let error = limited.list_tools().await.expect_err("page limit");
    assert!(
        matches!(error, McpError::TooManyPages { limit: 2 }),
        "{error:?}"
    );
    wait_stopped(&limited).await;
    assert!(limited.tools().is_empty());

    let duplicate = McpClient::connect(config(&["--duplicate-tool"]))
        .await
        .expect("connect");
    let error = duplicate.list_tools().await.expect_err("duplicate name");
    assert!(matches!(error, McpError::Protocol { .. }), "{error:?}");
    wait_stopped(&duplicate).await;
    assert!(duplicate.tools().is_empty());
    assert!(matches!(
        duplicate.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
}

#[tokio::test]
async fn mcp_call_timeout_stops_the_server_without_retry() {
    let client = McpClient::connect(config(&[]).with_call_timeout(Duration::from_millis(150)))
        .await
        .expect("connect");
    client.list_tools().await.expect("list tools");

    let error = client
        .call_tool("hang", no_args())
        .await
        .expect_err("must time out");
    assert!(
        matches!(error, McpError::Timeout { millis: 150 }),
        "{error:?}"
    );
    wait_stopped(&client).await;
    assert!(matches!(
        client.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
    // 不会自动重启：再次 connect 只能由调用方显式发起。
    assert!(!client.is_running());
}

#[tokio::test]
async fn mcp_cancelling_a_call_terminates_the_session() {
    let client = connected(config(&[])).await;
    let cancel = CancelHandle::new();
    let waiter = client.clone();
    let trigger = cancel.clone();
    let task = tokio::spawn(async move {
        let result = waiter
            .call_tool_cancellable("hang", no_args(), &trigger)
            .await;
        (waiter, result)
    });

    sleep(Duration::from_millis(150)).await;
    cancel.cancel();
    let (client, result) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel task timed out")
        .expect("cancel task panicked");
    assert!(matches!(result, Err(McpError::Cancelled)), "{result:?}");
    wait_stopped(&client).await;
    assert!(matches!(
        client.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
}

#[tokio::test]
async fn mcp_server_crash_is_a_structured_error() {
    let client = connected(config(&[])).await;
    let error = client
        .call_tool("crash_now", no_args())
        .await
        .expect_err("crash must fail the call");
    match &error {
        McpError::ServerExited { status } => {
            assert!(status.contains('7'), "unexpected status: {status}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    wait_stopped(&client).await;
    assert_eq!(client.stop_error(), Some(error));
    assert!(matches!(
        client.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
}

#[tokio::test]
async fn mcp_process_exit_before_handshake_is_reported() {
    let error = McpClient::connect(config(&["--exit-immediately"]))
        .await
        .expect_err("early exit must fail connect");
    match error {
        McpError::ServerExited { status } => {
            assert!(status.contains('3'), "unexpected status: {status}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn mcp_rejects_oversized_frame_and_stops() {
    let client = McpClient::connect(config(&[]).with_max_frame_bytes(4096))
        .await
        .expect("connect");
    client
        .list_tools()
        .await
        .expect("list tools fit in 4096 bytes");
    let error = client
        .call_tool("oversize", no_args())
        .await
        .expect_err("oversized frame must be rejected");
    assert!(
        matches!(error, McpError::FrameTooLarge { limit: 4096, .. }),
        "{error:?}"
    );
    wait_stopped(&client).await;
    assert!(client.tools().is_empty());
}

#[tokio::test]
async fn mcp_rejects_malformed_and_empty_frames() {
    for tool in ["malformed", "empty"] {
        let client = connected(config(&[])).await;
        let error = client
            .call_tool(tool, no_args())
            .await
            .expect_err("bad frame must be rejected");
        assert!(
            matches!(error, McpError::Protocol { .. }),
            "{tool}: {error:?}"
        );
        wait_stopped(&client).await;
        assert!(matches!(
            client.call_tool("echo", no_args()).await,
            Err(McpError::NotRunning)
        ));
    }
}

#[tokio::test]
async fn mcp_ignores_unknown_response_ids() {
    let client = connected(config(&[])).await;
    let result = client
        .call_tool("noise", no_args())
        .await
        .expect("matching response wins");
    assert_eq!(result.text(), "real");
    assert!(client.is_running());
    let echo = client
        .call_tool("echo", no_args())
        .await
        .expect("still usable");
    assert_eq!(echo.text(), "{}");
    client.shutdown().await;
}

#[tokio::test]
async fn mcp_answers_server_requests_with_method_not_found() {
    let record = unique_temp_file("mcp-probe");
    let _ = std::fs::remove_file(&record);
    let client = McpClient::connect(
        config(&[]).with_env("MCP_TEST_RECORD", record.to_string_lossy().into_owned()),
    )
    .await
    .expect("connect");
    client.list_tools().await.expect("list tools");
    let result = client.call_tool("probe", no_args()).await.expect("probe");
    assert_eq!(result.text(), "probed");

    let mut contents = String::new();
    for _ in 0..150 {
        if let Ok(text) = std::fs::read_to_string(&record)
            && text.contains("srv-1|-32601")
        {
            contents = text;
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let _ = std::fs::remove_file(&record);
    assert!(
        contents.contains("srv-1|-32601"),
        "server request was not answered with -32601: {contents:?}"
    );
    assert!(client.is_running());
    client.shutdown().await;
}

#[tokio::test]
async fn mcp_child_environment_is_allowlisted() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "test precondition: the parent has CARGO_MANIFEST_DIR"
    );
    let client = connected(config(&[]).with_env("MCP_TEST_EXPLICIT", "1")).await;
    let result = client.call_tool("env", no_args()).await.expect("env tool");
    let text = result.text();
    let keys: Vec<&str> = text.lines().collect();
    assert!(
        keys.iter()
            .any(|key| key.eq_ignore_ascii_case("MCP_TEST_EXPLICIT")),
        "explicit env is missing: {keys:?}"
    );
    assert!(
        !keys
            .iter()
            .any(|key| key.eq_ignore_ascii_case("CARGO_MANIFEST_DIR")),
        "parent env leaked into the child: {keys:?}"
    );
    assert!(
        !keys
            .iter()
            .any(|key| key.eq_ignore_ascii_case("CARGO_PKG_VERSION")),
        "parent env leaked into the child: {keys:?}"
    );
    assert!(
        keys.len() < 32,
        "child environment is not minimal: {keys:?}"
    );
    client.shutdown().await;
}

#[tokio::test]
async fn mcp_in_flight_cap_serializes_calls() {
    let serial = connected(config(&[])).await;
    let (first, second) = tokio::join!(
        serial.call_tool("slow", no_args()),
        serial.call_tool("slow", no_args())
    );
    assert_eq!(first.expect("first slow call").text(), "max_concurrent=1");
    assert_eq!(second.expect("second slow call").text(), "max_concurrent=1");

    let parallel = connected(config(&[]).with_max_in_flight(2)).await;
    let (first, second) = tokio::join!(
        parallel.call_tool("slow", no_args()),
        parallel.call_tool("slow", no_args())
    );
    assert_eq!(
        first.expect("first parallel call").text(),
        "max_concurrent=2"
    );
    assert_eq!(
        second.expect("second parallel call").text(),
        "max_concurrent=2"
    );

    serial.shutdown().await;
    parallel.shutdown().await;
}

#[tokio::test]
async fn mcp_spawn_failure_is_structured() {
    let missing = unique_temp_file("mcp-missing").with_file_name("missing-server.exe");
    let error = McpClient::connect(McpClientConfig::new(missing))
        .await
        .expect_err("missing program must fail to spawn");
    assert!(matches!(error, McpError::Spawn { .. }), "{error:?}");
}

#[tokio::test]
async fn mcp_rejects_oversized_requests_without_stopping() {
    let client = McpClient::connect(config(&[]).with_max_frame_bytes(4096))
        .await
        .expect("connect");
    client
        .list_tools()
        .await
        .expect("list tools fit in 4096 bytes");
    let big = Map::from_iter([("text".to_owned(), Value::String("a".repeat(5000)))]);
    let error = client
        .call_tool("echo", big)
        .await
        .expect_err("oversized request must be rejected");
    assert!(
        matches!(error, McpError::RequestTooLarge { limit: 4096, .. }),
        "{error:?}"
    );
    assert!(
        client.is_running(),
        "a caller-side limit must not kill the session"
    );
    let small = client
        .call_tool("echo", no_args())
        .await
        .expect("small call");
    assert_eq!(small.text(), "{}");
    client.shutdown().await;
}

#[tokio::test]
async fn mcp_enforces_total_output_limit() {
    let client = McpClient::connect(config(&[]).with_max_total_output_bytes(8192))
        .await
        .expect("connect");
    client
        .list_tools()
        .await
        .expect("handshake and tools fit in 8192 bytes");
    let big = Map::from_iter([("text".to_owned(), Value::String("a".repeat(9000)))]);
    let error = client
        .call_tool("echo", big)
        .await
        .expect_err("cumulative output limit must trip");
    assert!(
        matches!(error, McpError::OutputLimitExceeded { limit: 8192 }),
        "{error:?}"
    );
    wait_stopped(&client).await;
    assert!(matches!(
        client.call_tool("echo", no_args()).await,
        Err(McpError::NotRunning)
    ));
}
