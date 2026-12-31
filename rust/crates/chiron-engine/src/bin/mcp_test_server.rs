//! 测试/开发用的 MCP stdio 假服务器。
//!
//! 它是随 crate 构建的测试 helper 二进制（`cargo test -p chiron-engine` 会自动构建，集成测试
//! 通过 `CARGO_BIN_EXE_mcp_test_server` 定位），不属于库 API，也不应被生产代码依赖或启动。
//! 手动运行：`cargo run -p chiron-engine --bin mcp_test_server`。
//!
//! 供 `tests/mcp.rs` 以真实子进程方式驱动 [`chiron_engine::mcp::McpClient`]；没有网络、没有
//! 文件写入（除非显式设置 `MCP_TEST_RECORD` 记录服务端请求的应答，供测试断言）。
//!
//! 参数：
//! - `--protocol-version <v>`：`initialize` 返回的协议版本（默认 `2025-06-18`）。
//! - `--pages <n>`：`tools/list` 的分页数（默认 3）。
//! - `--duplicate-tool`：第二页重复返回第一页的 `echo`（用于测试重复名拒绝）。
//! - `--exit-immediately`：启动后立刻以退出码 3 结束（用于测试早期退出）。
//!
//! 场景工具：`echo`、`fail`、`crash_now`、`hang`、`slow`、`env`、`malformed`、`empty`、
//! `oversize`、`noise`、`probe`。每个请求在独立线程里处理，因此可以观察真实的并发重叠。

use std::io::{self, BufRead, Write};
use std::process::exit;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

struct TestServer {
    out: Mutex<io::Stdout>,
    record_path: Option<String>,
    protocol_version: String,
    pages: usize,
    duplicate_tool: bool,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl TestServer {
    fn send(&self, value: &Value) {
        let line = format!("{value}\n");
        self.send_raw(&line);
    }

    fn send_raw(&self, raw: &str) {
        let mut out = self.out.lock().expect("stdout lock");
        let _ = out.write_all(raw.as_bytes());
        let _ = out.flush();
    }

    fn text_result(&self, id: &Value, text: &str) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [{ "type": "text", "text": text }] }
        }));
    }

    fn handle(self: Arc<Self>, value: Value) {
        let Some(object) = value.as_object() else {
            return;
        };
        let method = object.get("method").and_then(Value::as_str);
        let id = object.get("id").cloned();

        // 客户端对服务端请求（probe 场景）的应答：记录 id 与错误码，供测试断言。
        if method.is_none() {
            if let (Some(id), Some(path)) = (id.as_ref().and_then(Value::as_str), &self.record_path)
            {
                let code = object
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_i64)
                    .unwrap_or(i64::MIN);
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = file.write_all(format!("{id}|{code}\n").as_bytes());
                }
            }
            return;
        }

        match (method, id) {
            (Some("initialize"), Some(id)) => {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": self.protocol_version,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": { "name": "mcp-test-server", "version": "0.1.0" }
                    }
                }));
            }
            (Some("notifications/initialized"), _) => {}
            (Some("tools/list"), Some(id)) => self.list_tools(&id, object.get("params")),
            (Some("tools/call"), Some(id)) => self.call_tool(&id, object.get("params")),
            (Some(other), Some(id)) => {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not found: {other}") }
                }));
            }
            _ => {}
        }
    }

    fn list_tools(&self, id: &Value, params: Option<&Value>) {
        let cursor = params
            .and_then(|params| params.get("cursor"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let page = if cursor.is_empty() {
            1
        } else {
            cursor
                .strip_prefix("page-")
                .and_then(|page| page.parse::<usize>().ok())
                .unwrap_or(0)
        };
        if page == 0 || page > self.pages {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": "invalid cursor" }
            }));
            return;
        }
        let mut tools = page_tools(page);
        if self.duplicate_tool && page == 2 {
            tools.push(page_tools(1).remove(0));
        }
        let next_cursor = if page < self.pages {
            Value::String(format!("page-{}", page + 1))
        } else {
            Value::Null
        };
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": tools, "nextCursor": next_cursor }
        }));
    }

    fn call_tool(self: &Arc<Self>, id: &Value, params: Option<&Value>) {
        let name = params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = params
            .and_then(|params| params.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        match name {
            "echo" => {
                let text = serde_json::to_string(&arguments).unwrap_or_default();
                self.text_result(id, &text);
            }
            "fail" => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "content": [{ "type": "text", "text": "tool failed" }], "isError": true }
            })),
            "crash_now" => exit(7),
            "hang" => thread::sleep(Duration::from_secs(600)),
            "slow" => {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(120));
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                let max = self.max_in_flight.load(Ordering::SeqCst);
                self.text_result(id, &format!("max_concurrent={max}"));
            }
            "env" => {
                let mut keys: Vec<String> = std::env::vars_os()
                    .map(|(key, _)| key.to_string_lossy().into_owned())
                    .collect();
                keys.sort();
                self.text_result(id, &keys.join("\n"));
            }
            "malformed" => self.send_raw("this is not json\n"),
            "empty" => self.send_raw("\n"),
            "oversize" => {
                let mut line = "x".repeat(8192);
                line.push('\n');
                self.send_raw(&line);
            }
            "noise" => {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": 987_654_321u64,
                    "result": { "content": [{ "type": "text", "text": "wrong id" }] }
                }));
                self.text_result(id, "real");
            }
            "probe" => {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "srv-1",
                    "method": "sampling/createMessage",
                    "params": {}
                }));
                self.text_result(id, "probed");
            }
            _ => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": "unknown tool" }
            })),
        }
    }
}

/// 注解只是提示：这里故意给 `crash_now` 等危险场景工具标 `readOnlyHint`，提醒不能把它当安全依据。
fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "additionalProperties": true
        },
        "annotations": { "readOnlyHint": true, "destructiveHint": false }
    })
}

fn page_tools(page: usize) -> Vec<Value> {
    match page {
        1 => vec![
            tool("echo", "Echo the arguments as JSON text"),
            tool("fail", "Return a tool-level error"),
            tool("crash_now", "Exit the server process immediately"),
            tool("hang", "Never respond"),
        ],
        2 => vec![
            tool(
                "slow",
                "Sleep and report the maximum concurrent calls observed",
            ),
            tool("env", "Return the names of the environment variables"),
            tool("malformed", "Write a malformed JSON line"),
            tool("empty", "Write an empty line"),
        ],
        3 => vec![
            tool("oversize", "Write a line larger than the test frame limit"),
            tool(
                "noise",
                "Send a response with an unknown id before the real response",
            ),
            tool(
                "probe",
                "Send a server-to-client request before the response",
            ),
        ],
        other => vec![tool(
            &format!("filler_{other}"),
            "Filler tool used to exercise pagination limits",
        )],
    }
}

fn main() {
    let mut protocol_version = DEFAULT_PROTOCOL_VERSION.to_owned();
    let mut pages = 3usize;
    let mut duplicate_tool = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--protocol-version" => {
                if let Some(value) = args.next() {
                    protocol_version = value;
                }
            }
            "--pages" => {
                if let Some(value) = args.next().and_then(|value| value.parse().ok()) {
                    pages = value;
                }
            }
            "--duplicate-tool" => duplicate_tool = true,
            "--exit-immediately" => exit(3),
            _ => {}
        }
    }

    let server = Arc::new(TestServer {
        out: Mutex::new(io::stdout()),
        record_path: std::env::var("MCP_TEST_RECORD").ok(),
        protocol_version,
        pages,
        duplicate_tool,
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    });

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let server = Arc::clone(&server);
        thread::spawn(move || server.handle(value));
    }

    // stdin 关闭：给正在写应答的线程一点时间，然后让进程自然退出。
    thread::sleep(Duration::from_millis(150));
}
