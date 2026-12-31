//! Minimal scripted HTTP/1.1 stub server for client integration tests.
//!
//! The server binds `127.0.0.1:0`, serves one scripted response per request, records every
//! request (method, target, lowercase headers, body), and aborts its accept loop plus all
//! connection tasks when dropped. It never touches the real gateway crate or the network.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One request received by the stub server.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// Uppercase HTTP method.
    pub method: String,
    /// Request target as sent on the wire (path and optional query).
    pub target: String,
    /// Header names (lowercase) and trimmed values, in arrival order.
    pub headers: Vec<(String, String)>,
    /// Request body bytes.
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// First header with the given lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Parse the request body as JSON.
    pub fn body_json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).expect("request body must be JSON")
    }

    /// Lossy text of the request body.
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One scripted response. Finite bodies carry `Content-Length`; SSE responses rely on
/// `Connection: close` and the end of the body to terminate the stream.
#[derive(Debug, Clone)]
pub struct StubResponse {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<Vec<u8>>,
    delay: Duration,
    chunk_delay: Duration,
}

impl StubResponse {
    /// A `Content-Type: application/json` response with the given status and body.
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        let body = body.into().into_bytes();
        let mut headers = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Content-Length".to_owned(), body.len().to_string()),
            ("Connection".to_owned(), "close".to_owned()),
        ];
        if body.is_empty() {
            headers.retain(|(name, _)| name != "Content-Type");
        }
        Self {
            status,
            headers,
            chunks: if body.is_empty() {
                Vec::new()
            } else {
                vec![body]
            },
            delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
        }
    }

    /// A response with no body (for example `204 No Content`).
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: vec![
                ("Content-Length".to_owned(), "0".to_owned()),
                ("Connection".to_owned(), "close".to_owned()),
            ],
            chunks: Vec::new(),
            delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
        }
    }

    /// A `200 text/event-stream` response whose body is the given chunks, then EOF.
    pub fn sse(chunks: &[&str]) -> Self {
        Self {
            status: 200,
            headers: vec![
                ("Content-Type".to_owned(), "text/event-stream".to_owned()),
                ("Cache-Control".to_owned(), "no-cache".to_owned()),
                ("Connection".to_owned(), "close".to_owned()),
            ],
            chunks: chunks
                .iter()
                .map(|chunk| chunk.as_bytes().to_vec())
                .collect(),
            delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
        }
    }

    /// A response with arbitrary real bytes and the given `Content-Type` (for example the
    /// attachment content endpoint, which is not a JSON envelope).
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        let mut headers = vec![
            ("Content-Length".to_owned(), body.len().to_string()),
            ("Connection".to_owned(), "close".to_owned()),
        ];
        if !body.is_empty() {
            headers.insert(0, ("Content-Type".to_owned(), content_type.to_owned()));
        }
        Self {
            status,
            headers,
            chunks: if body.is_empty() {
                Vec::new()
            } else {
                vec![body]
            },
            delay: Duration::ZERO,
            chunk_delay: Duration::ZERO,
        }
    }

    /// Wait before writing the status line and headers.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Wait between body chunks (useful for streaming tests).
    pub fn with_chunk_delay(mut self, delay: Duration) -> Self {
        self.chunk_delay = delay;
        self
    }

    /// Append an extra response header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

/// Scripted stub server bound to a random loopback port.
pub struct StubServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: JoinHandle<()>,
}

impl StubServer {
    /// Start a server that answers requests with `responses` in order.
    pub async fn start(responses: Vec<StubResponse>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind stub listener");
        let addr = listener.local_addr().expect("stub listener address");
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handle = tokio::spawn(accept_loop(listener, queue, Arc::clone(&requests)));
        Self {
            addr,
            requests,
            handle,
        }
    }

    /// Base URL clients should be configured with.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Snapshot of all requests received so far.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.requests).clone()
    }

    /// Number of requests received so far.
    pub fn request_count(&self) -> usize {
        lock(&self.requests).len()
    }
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn accept_loop(
    listener: TcpListener,
    queue: Arc<Mutex<VecDeque<StubResponse>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        connections.spawn(handle_connection(stream, Arc::clone(&queue), Arc::clone(&requests)));
                    }
                    Err(_) => break,
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
}

async fn handle_connection(
    mut stream: TcpStream,
    queue: Arc<Mutex<VecDeque<StubResponse>>>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    lock(&requests).push(request);
    let response = lock(&queue).pop_front().unwrap_or_else(unexpected_request);
    write_response(&mut stream, response).await;
    let _ = stream.shutdown().await;
}

fn unexpected_request() -> StubResponse {
    StubResponse::json(
        500,
        r#"{"success":false,"code":"stub_exhausted","message":"stub server received an unexpected request"}"#,
    )
}

async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&temp[..read]);
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut temp).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&temp[..read]);
    }
    body.truncate(content_length);

    Some(RecordedRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn write_response(stream: &mut TcpStream, response: StubResponse) {
    if !response.delay.is_zero() {
        tokio::time::sleep(response.delay).await;
    }
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Stub",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for (index, chunk) in response.chunks.iter().enumerate() {
        if index > 0 && !response.chunk_delay.is_zero() {
            tokio::time::sleep(response.chunk_delay).await;
        }
        if stream.write_all(chunk).await.is_err() {
            return;
        }
        if stream.flush().await.is_err() {
            return;
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
