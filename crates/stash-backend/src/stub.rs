#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test double compiled outside cfg(test), which clippy.toml's test exemption misses"
)]
//! A local HTTP server with scripted responses and request recording.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    /// The HTTP method, as it arrived.
    pub method: String,
    /// Request target, including the query string.
    pub path: String,
    /// Lowercased header names.
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl RecordedRequest {
    /// The body as JSON, or `Null` if it was empty or not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// A scripted HTTP response.
#[derive(Clone, Debug)]
pub struct StubResponse {
    pub status: u16,
    pub content_type: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
    /// How long the stub waits before it answers.
    pub delay: std::time::Duration,
    /// How long the stub waits between the head of its answer and the body.
    pub body_delay: std::time::Duration,
}

impl StubResponse {
    /// A successful response with a JSON body.
    pub fn json(value: Value) -> Self {
        StubResponse::status(200, &value.to_string())
    }

    /// A response with the given status and body.
    pub fn status(status: u16, body: &str) -> Self {
        StubResponse {
            status,
            content_type: "application/json".to_string(),
            body: body.to_string(),
            headers: Vec::new(),
            delay: std::time::Duration::ZERO,
            body_delay: std::time::Duration::ZERO,
        }
    }

    /// A successful `text/event-stream` response with `events` as its data.
    pub fn stream(events: &[Value]) -> Self {
        let body: String = events
            .iter()
            .map(|event| format!("event: message\ndata: {event}\n\n"))
            .collect();
        StubResponse {
            content_type: "text/event-stream".to_string(),
            ..StubResponse::status(200, &body)
        }
    }

    /// The `initialize` result of an MCP server, with `session` as its
    /// `Mcp-Session-Id` if it gives one.
    pub fn mcp_initialized(session: Option<&str>) -> Self {
        let mut response = StubResponse::json(serde_json::json!({
            "jsonrpc": "2.0", "id": 0,
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "stub", "version": "1" }
            }
        }));
        if let Some(session) = session {
            response = response.with_header("mcp-session-id", session);
        }
        response
    }

    /// The `202 Accepted` with no body that answers a notification.
    pub fn accepted() -> Self {
        StubResponse::status(202, "")
    }

    pub fn with_delay(mut self, delay: std::time::Duration) -> Self {
        self.delay = delay;
        self
    }

    /// The answer sends its head at once and its body after `delay`, as a
    /// slow download does.
    pub fn with_body_delay(mut self, delay: std::time::Duration) -> Self {
        self.body_delay = delay;
        self
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// A local endpoint that answers HTTP from a script.
pub struct StubEndpoint {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    server: JoinHandle<()>,
}

impl StubEndpoint {
    /// Serve responses in order, repeating the last when exhausted.
    pub async fn serving(responses: Vec<StubResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port");
        let port = listener.local_addr().expect("bound address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));

        let log = requests.clone();
        let server = tokio::spawn(async move {
            let script = Arc::new(Mutex::new(Script {
                remaining: responses.into_iter().collect(),
                last: None,
            }));
            // An idle persistent connection must not block requests on another connection.
            while let Ok((stream, _)) = listener.accept().await {
                let (log, script) = (log.clone(), script.clone());
                tokio::spawn(async move {
                    serve_connection(stream, &log, &script).await;
                });
            }
        });

        StubEndpoint {
            base_url: format!("http://127.0.0.1:{port}"),
            requests,
            server,
        }
    }

    /// An MCP server: it answers the handshake with no session, then
    /// `responses` in order.
    pub async fn mcp(responses: Vec<StubResponse>) -> Self {
        let mut script = vec![
            StubResponse::mcp_initialized(None),
            StubResponse::accepted(),
        ];
        script.extend(responses);
        StubEndpoint::serving(script).await
    }

    /// Server origin without a path.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Every request received, in order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("request log poisoned").clone()
    }

    /// Each request after the MCP handshake of [`mcp`](Self::mcp), in order.
    pub fn calls(&self) -> Vec<RecordedRequest> {
        self.requests()
            .into_iter()
            .filter(|request| {
                let method = request.json()["method"].clone();
                method != "initialize" && method != "notifications/initialized"
            })
            .collect()
    }
}

impl Drop for StubEndpoint {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Responses shared across all connections.
struct Script {
    remaining: std::collections::VecDeque<StubResponse>,
    last: Option<StubResponse>,
}

impl Script {
    /// Return the next response, repeating the last when exhausted.
    fn next(&mut self) -> StubResponse {
        match self.remaining.pop_front() {
            Some(response) => {
                self.last = Some(response.clone());
                response
            }
            None => self
                .last
                .clone()
                .unwrap_or_else(|| StubResponse::status(500, "the stub has no scripted response")),
        }
    }
}

/// One connection, serving requests until the client closes it.
async fn serve_connection(
    mut stream: TcpStream,
    log: &Arc<Mutex<Vec<RecordedRequest>>>,
    script: &Arc<Mutex<Script>>,
) {
    loop {
        let Some(request) = read_request(&mut stream).await else {
            return;
        };
        log.lock().expect("request log poisoned").push(request);

        let response = script.lock().expect("script poisoned").next();
        tokio::time::sleep(response.delay).await;
        if write_response(&mut stream, &response).await.is_none() {
            return;
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(at) = find(&buffer, b"\r\n\r\n") {
            break at;
        }
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    // Only the first line contains the method and request target.
    let mut request_line = head.lines().next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_string();
    let path = request_line.next().unwrap_or_default().to_string();

    let mut headers = BTreeMap::new();
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(length);

    Some(RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

async fn write_response(stream: &mut TcpStream, response: &StubResponse) -> Option<()> {
    let body = &response.body;
    let mut head = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: {}\r\ncontent-length: {}\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        body.len(),
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes()).await.ok()?;
    if !response.body_delay.is_zero() {
        stream.flush().await.ok()?;
        tokio::time::sleep(response.body_delay).await;
    }
    stream.write_all(body.as_bytes()).await.ok()?;
    stream.flush().await.ok()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
