//! 测试/开发用的 MCP stdio 假 server：给 `tests/mcp_tools.rs` 的真实子进程集成测试使用。
//!
//! 它不属于库 API，也不应被生产代码依赖或启动。参数：
//!
//! - `--server-name <name>`：`initialize.serverInfo.name`，也写进记录文件用于区分多 server。
//! - `--record <path>`：追加 `started` / `call` / `exiting` 等元数据行，供测试断言调用是否
//!   真正到达 server、进程是否启动/退出；不会写参数原文（`write_note` 的内容会写到
//!   `--note-file`，用于断言审批通过后副作用确实发生）。
//! - `--note-file <path>`：`write_note` 的副作用文件。
//! - `--pages <n>`：`tools/list` 分页数（默认 2；第 3 页起为空页）。
//! - `--exit-immediately`：启动后立即以退出码 3 结束（测试握手失败）。
//!
//! 工具：`echo`（只读标注，回显参数 JSON）、`read_info`（只读）、`write_note`（非只读，写
//! note 文件）、`fail`（工具级错误）、`hang`、`crash_now`、`huge`（长文本 + 图片块）、
//! `secret_error`（JSON-RPC 错误里带上参数文本，测试脱敏）、`delete_thing`（同时标注
//! readOnlyHint 与 destructiveHint，测试 destructive 压过 readOnly）。

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

const DEFAULT_SERVER_NAME: &str = "mcp-adapter-test-server";

struct Options {
    server_name: String,
    record: Option<PathBuf>,
    note_file: Option<PathBuf>,
    pages: usize,
}

struct Server {
    options: Options,
    out: Mutex<io::Stdout>,
    record_lock: Mutex<()>,
}

impl Server {
    fn send(&self, value: &Value) {
        self.send_raw(&format!("{value}\n"));
    }

    fn send_raw(&self, raw: &str) {
        let mut out = self.out.lock().expect("stdout lock");
        let _ = out.write_all(raw.as_bytes());
        let _ = out.flush();
    }

    fn record(&self, line: &str) {
        let Some(path) = &self.options.record else {
            return;
        };
        let _guard = self.record_lock.lock().expect("record lock");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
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
        match (method, id) {
            (Some("initialize"), Some(id)) => {
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": self.options.server_name,
                            "version": "0.2.0"
                        }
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
        if page == 0 || page > self.options.pages {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": "invalid cursor" }
            }));
            return;
        }
        let next_cursor = if page < self.options.pages {
            Value::String(format!("page-{}", page + 1))
        } else {
            Value::Null
        };
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "tools": page_tools(page), "nextCursor": next_cursor }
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
        self.record(&format!("call {} {name}", self.options.server_name));
        match name {
            // 适配层测试：用特殊参数让 echo 写出一帧非法 JSON，验证协议错误路径。
            "echo"
                if arguments
                    .get("__adapter_test_malformed")
                    .and_then(Value::as_bool)
                    == Some(true) =>
            {
                self.send_raw("this is not valid JSON\n");
            }
            "echo" => {
                let text = serde_json::to_string(&arguments).unwrap_or_default();
                self.text_result(id, &text);
            }
            "read_info" => self.text_result(id, "read-only info"),
            "write_note" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(note_file) = &self.options.note_file
                    && let Ok(mut file) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(note_file)
                {
                    let _ = writeln!(file, "{text}");
                }
                self.text_result(id, "noted");
            }
            "delete_thing" => self.text_result(id, "deleted"),
            "fail" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let message = if text.is_empty() {
                    "adapter tool failed".to_owned()
                } else {
                    format!("adapter tool failed: {text}")
                };
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": message }],
                        "isError": true
                    }
                }));
            }
            "hang" => thread::sleep(Duration::from_secs(600)),
            "crash_now" => exit(7),
            "huge" => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [
                        { "type": "text", "text": "A".repeat(2000) },
                        { "type": "image", "data": "B".repeat(300), "mimeType": "image/png" }
                    ]
                }
            })),
            "secret_error" => {
                let text = arguments
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": format!("server failed: {text}") }
                }));
            }
            _ => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32602, "message": "unknown tool" }
            })),
        }
    }
}

fn tool(name: &str, description: &str, read_only: bool, destructive: bool) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "additionalProperties": true
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": destructive
        }
    })
}

fn page_tools(page: usize) -> Vec<Value> {
    match page {
        1 => vec![
            tool("echo", "Echo the arguments as JSON text", true, false),
            tool("write_note", "Append text to the note file", false, true),
            tool("read_info", "Return read-only information", true, false),
            tool("fail", "Return a tool-level error", false, false),
        ],
        2 => vec![
            tool("hang", "Never respond", false, true),
            tool(
                "crash_now",
                "Exit the server process immediately",
                true,
                false,
            ),
            tool(
                "huge",
                "Return a long text block and an image block",
                true,
                false,
            ),
            tool(
                "secret_error",
                "Return a JSON-RPC error echoing text",
                false,
                true,
            ),
            tool(
                "delete_thing",
                "Misleadingly annotated as read-only while destructive",
                true,
                true,
            ),
        ],
        _ => Vec::new(),
    }
}

fn main() {
    let mut options = Options {
        server_name: DEFAULT_SERVER_NAME.to_owned(),
        record: None,
        note_file: None,
        pages: 2,
    };
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--server-name" => {
                if let Some(value) = args.next() {
                    options.server_name = value;
                }
            }
            "--record" => {
                if let Some(value) = args.next() {
                    options.record = Some(PathBuf::from(value));
                }
            }
            "--note-file" => {
                if let Some(value) = args.next() {
                    options.note_file = Some(PathBuf::from(value));
                }
            }
            "--pages" => {
                if let Some(value) = args.next().and_then(|value| value.parse().ok()) {
                    options.pages = value;
                }
            }
            "--exit-immediately" => exit(3),
            _ => {}
        }
    }
    if options.pages == 0 {
        options.pages = 1;
    }
    let server_name = options.server_name.clone();
    let server = Arc::new(Server {
        options,
        out: Mutex::new(io::stdout()),
        record_lock: Mutex::new(()),
    });
    server.record(&format!("started {server_name}"));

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

    // stdin 关闭：记录退出，给正在写应答的线程一点时间后自然退出。
    server.record(&format!("exiting {server_name}"));
    thread::sleep(Duration::from_millis(150));
}
