//! 测试/开发用的最小 MCP stdio 假 server（仅供 `tests/mcp_plugins.rs` 的真实子进程集成测试）。
//!
//! 与引擎的 `mcp_adapter_test_server` 同样的线路协议，但只保留网关接线测试所需的工具：
//! `echo`（只读，回显参数）、`read_info`（只读）、`write_note`（写 note 文件）、`hang`
//! （不响应）、`crash_now`（立即退出）、`fail`（工具级错误）。参数：
//! `--record <path>`（追加 started/call/exiting 行）、`--note-file <path>`（write_note 的
//! 副作用文件）、`--exit-immediately`（启动后立刻退出）。它不属于生产 API。

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

struct Options {
    record: Option<PathBuf>,
    note_file: Option<PathBuf>,
}

struct Server {
    options: Options,
    out: Mutex<io::Stdout>,
    record_lock: Mutex<()>,
}

impl Server {
    fn send(&self, value: &Value) {
        let mut out = self.out.lock().expect("stdout lock");
        let _ = writeln!(out, "{value}");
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
            (Some("initialize"), Some(id)) => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "chiron-gateway-mcp-test-server", "version": "0.1.0" }
                }
            })),
            (Some("notifications/initialized"), _) => {}
            (Some("tools/list"), Some(id)) => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        tool("echo", "Echo the arguments as JSON text", true, false),
                        tool("read_info", "Return read-only information", true, false),
                        tool("write_note", "Append text to the note file", false, true),
                        tool("hang", "Never respond", false, true),
                        tool("crash_now", "Exit the server process immediately", true, false),
                        tool("fail", "Return a tool-level error", false, false)
                    ],
                    "nextCursor": null
                }
            })),
            (Some("tools/call"), Some(id)) => self.call_tool(&id, object.get("params")),
            (Some(other), Some(id)) => self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {other}") }
            })),
            _ => {}
        }
    }

    fn call_tool(&self, id: &Value, params: Option<&Value>) {
        let name = params
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = params
            .and_then(|params| params.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        self.record(&format!("call {name}"));
        match name {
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
            "hang" => thread::sleep(Duration::from_secs(600)),
            "crash_now" => exit(7),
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
        "annotations": { "readOnlyHint": read_only, "destructiveHint": destructive }
    })
}

fn main() {
    let mut options = Options {
        record: None,
        note_file: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--record" => options.record = args.next().map(PathBuf::from),
            "--note-file" => options.note_file = args.next().map(PathBuf::from),
            "--exit-immediately" => exit(3),
            _ => {}
        }
    }
    let server = Arc::new(Server {
        options,
        out: Mutex::new(io::stdout()),
        record_lock: Mutex::new(()),
    });
    server.record("started");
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
    server.record("exiting");
    thread::sleep(Duration::from_millis(100));
}
