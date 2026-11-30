//! A fake AgentCore Gateway on a loopback port, for end-to-end tests that need
//! no AWS. It fronts two kinds of target, as a real gateway does:
//!
//! - MCP tools at `/mcp`, such as a web search or a knowledge base. It answers
//!   the `initialize` handshake, `tools/list`, and `tools/call` by method, not
//!   by order, because the daemon's calls arrive in no fixed order.
//! - An AgentCore Memory at the REST routes `/<target>/memories/<id>/…`: list,
//!   get, retrieve, the events that write-back sends, and the record that
//!   the copy of a note makes.
//!
//! It records each request, so a test can tell which source each call reached.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

use crate::mount::Source;

const MEMORY_ARN: &str =
    "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mockmem-abcdefghij";
const MEMORY_TARGET: &str = "stashmem";

/// The bearer token that every mount passes to its daemon. See `Source::bearer`.
pub const TOKEN: &str = "mock-gateway-token";

/// One tool the gateway lists, and what its `tools/call` returns as the text of
/// its one content block.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    /// The answer to a call whose arguments hold one of `answers`.
    pub payload: Value,
    /// Words that a call's arguments must hold, in any case, to get `payload`.
    /// Empty: every call gets it.
    pub answers: Vec<String>,
    /// The answer to every other call: what the tool returns when it finds
    /// nothing.
    pub miss: Value,
}

/// One record in the fake memory.
#[derive(Clone)]
pub struct Record {
    pub id: String,
    pub namespace: String,
    pub text: String,
    /// Whether a listing returns the record. A record that is not listed is
    /// on disk only after a retrieval finds it.
    pub listed: bool,
    /// Retrieval returns the record only for a query that holds one of these
    /// words, in any case. Empty: any query in its scope finds it.
    pub answers: Vec<String>,
}

/// One request the gateway received.
#[derive(Clone, Debug)]
pub struct Call {
    pub http_method: String,
    pub path: String,
    pub authorization: Option<String>,
    /// The JSON-RPC method, or empty for a `GET` or a memory route.
    pub method: String,
    /// `params.name` of a `tools/call`.
    pub tool: Option<String>,
    /// `params.arguments` of a `tools/call`.
    pub arguments: Value,
    /// The whole request body.
    pub body: Value,
}

#[derive(Default)]
struct Store {
    tools: Vec<Tool>,
    records: Vec<Record>,
    refuse_records: bool,
    /// How many of the next writes of an event fail, and their HTTP status.
    failing_events: (usize, &'static str),
    /// The strategy type that the metadata of a record names, by its id.
    strategies: Vec<(String, &'static str)>,
}

pub struct MockGateway {
    url: String,
    store: Arc<Mutex<Store>>,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl MockGateway {
    /// Listen until the test process exits, with no tools until `serve`.
    pub fn start() -> MockGateway {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("the bound address")
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(Mutex::new(Store::default()));
        let (recorded, stored) = (Arc::clone(&calls), Arc::clone(&store));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let recorded = Arc::clone(&recorded);
                let stored = Arc::clone(&stored);
                thread::spawn(move || serve(stream, &stored, &recorded));
            }
        });
        MockGateway { url, store, calls }
    }

    /// The memory that this gateway fronts, as source `name`.
    pub fn memory_source(&self, name: &'static str) -> Source {
        Source::new(name, MEMORY_ARN)
            .through(&self.url, MEMORY_TARGET)
            .bearer()
    }

    /// List and answer `tools` from now on. A tool's payload can name this
    /// gateway's `url`, which is known only after `start`.
    pub fn serve(&self, tools: Vec<Tool>) {
        self.store.lock().expect("store poisoned").tools = tools;
    }

    /// Hold `records` in the fake memory from now on.
    pub fn remember(&self, records: Vec<Record>) {
        self.store.lock().expect("store poisoned").records = records;
    }

    /// Name `strategy`, such as `USER_PREFERENCE`, as the strategy type of
    /// the record `id`, in its metadata, as the service does for a record
    /// that a strategy extracted.
    pub fn strategy(&self, id: &str, strategy: &'static str) {
        let mut store = self.store.lock().expect("store poisoned");
        store.strategies.push((id.to_string(), strategy));
    }

    /// Refuse each record that a `BatchCreateMemoryRecords` makes, as the
    /// service refuses a record that fails its check, until a call with `false`.
    pub fn refuse_records(&self, refuse: bool) {
        self.store.lock().expect("store poisoned").refuse_records = refuse;
    }

    /// The base URL, `http://127.0.0.1:<port>`.
    /// Answer the next `times` writes of an event with the HTTP `status`, such
    /// as `503 Service Unavailable`, and each one after them as the memory
    /// does. Each write is in [`Self::events`], also one that fails.
    pub fn fail_events(&self, times: usize, status: &'static str) {
        self.store.lock().expect("store poisoned").failing_events = (times, status);
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The MCP endpoint that a `gateway/<connector>` source names.
    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.url)
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("call log poisoned").clone()
    }

    /// The arguments of each `tools/call` to `tool`, in order.
    pub fn calls_to(&self, tool: &str) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|call| call.tool.as_deref() == Some(tool))
            .map(|call| call.arguments)
            .collect()
    }

    /// The `(scope, query)` of each memory retrieval, in order. The scope is
    /// the namespace, or the namespace path for a subtree.
    pub fn retrievals(&self) -> Vec<(String, String)> {
        self.calls()
            .into_iter()
            .filter(|call| call.path.ends_with("/retrieve"))
            .map(|call| {
                (
                    scope(&call.body).0,
                    call.body["searchCriteria"]["searchQuery"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    }

    /// The body of each event that write-back sent to the memory.
    pub fn events(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|call| call.path.ends_with("/events"))
            .map(|call| call.body)
            .collect()
    }

    /// Each request to a gateway route: MCP at `/mcp`, or the memory.
    pub fn gateway_calls(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.path.starts_with("/mcp") || call.path.contains("/memories/"))
            .collect()
    }
}

/// The text of each conversational turn in a write-back event, as `(role, text)`.
pub fn turns(event: &Value) -> Vec<(String, String)> {
    event["payload"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|turn| {
            (
                turn["conversational"]["role"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                turn["conversational"]["content"]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect()
}

/// The namespace a memory request names, and whether it covers the subtree.
fn scope(body: &Value) -> (String, bool) {
    match (body["namespace"].as_str(), body["namespacePath"].as_str()) {
        (Some(namespace), _) => (namespace.to_string(), false),
        (None, Some(path)) => (path.to_string(), true),
        (None, None) => (String::new(), true),
    }
}

fn in_scope(record: &Record, (namespace, subtree): &(String, bool)) -> bool {
    let trimmed = |text: &str| text.trim_end_matches('/').to_string();
    if *subtree {
        // By whole path segments: `/actor/e2e` is not a parent of `/actor/e2e_reader`.
        let parent = namespace.trim_end_matches('/');
        let own = record.namespace.trim_end_matches('/');
        own == parent
            || own
                .strip_prefix(parent)
                .is_some_and(|rest| rest.starts_with('/'))
    } else {
        trimmed(&record.namespace) == trimmed(namespace)
    }
}

fn summary(record: &Record, strategies: &[(String, &'static str)]) -> Value {
    let mut summary = json!({
        "memoryRecordId": record.id,
        "content": { "text": record.text },
        "namespaces": [record.namespace],
        "createdAt": 1_790_000_000,
        "memoryStrategyId": "mock",
        "score": 0.9,
    });
    if let Some((_, strategy)) = strategies.iter().find(|(id, _)| *id == record.id) {
        summary["metadata"] = json!({
            "x-amz-agentcore-memory-strategyType": { "stringValue": strategy }
        });
    }
    summary
}

/// The answer of a memory route, or `None` for a path that is not one.
fn memory_reply(
    http_method: &str,
    path: &str,
    body: &Value,
    records: &[Record],
    strategies: &[(String, &'static str)],
    refuse: bool,
) -> Option<Value> {
    if !path.contains("/memories/") {
        return None;
    }
    if http_method == "GET" {
        let id = path.rsplit('/').next().unwrap_or_default();
        return Some(match records.iter().find(|record| record.id == id) {
            Some(record) => json!({ "memoryRecord": summary(record, strategies) }),
            None => json!({ "message": "no such record" }),
        });
    }
    let scope = scope(body);
    if path.ends_with("/memoryRecords") {
        let listed = records
            .iter()
            .filter(|record| record.listed && in_scope(record, &scope))
            .map(|record| summary(record, strategies))
            .collect::<Vec<_>>();
        return Some(json!({ "memoryRecordSummaries": listed }));
    }
    if path.ends_with("/retrieve") {
        let query = body["searchCriteria"]["searchQuery"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase();
        let found = records
            .iter()
            .filter(|record| in_scope(record, &scope))
            .filter(|record| {
                record.answers.is_empty()
                    || record
                        .answers
                        .iter()
                        .any(|word| query.contains(&word.to_lowercase()))
            })
            .map(|record| summary(record, strategies))
            .collect::<Vec<_>>();
        return Some(json!({ "memoryRecordSummaries": found }));
    }
    // The made record is not kept, because no test lists it.
    if path.ends_with("/memoryRecords/batchCreate") {
        return Some(if refuse {
            json!({ "successfulRecords": [], "failedRecords": [
                { "errorCode": 400, "errorMessage": "refused by the mock gateway" }] })
        } else {
            json!({ "successfulRecords": [{ "memoryRecordId": "mock-note", "status": "SUCCEEDED" }],
                    "failedRecords": [] })
        });
    }
    if path.ends_with("/events") {
        return Some(json!({ "event": { "eventId": "mock-event" } }));
    }
    Some(json!({ "message": "unknown memory route" }))
}

fn serve(stream: TcpStream, store: &Mutex<Store>, calls: &Mutex<Vec<Call>>) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let http_method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut length = 0;
    let mut authorization = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap_or(0),
                "authorization" => authorization = Some(value.trim().to_string()),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    let method = request["method"].as_str().unwrap_or_default().to_string();
    let tool = request["params"]["name"].as_str().map(str::to_string);
    calls.lock().expect("call log poisoned").push(Call {
        http_method: http_method.clone(),
        path: path.clone(),
        authorization,
        method: method.clone(),
        tool: tool.clone(),
        arguments: request["params"]["arguments"].clone(),
        body: request.clone(),
    });
    let (tools, records, strategies, refuse, failing) = {
        let mut store = store.lock().expect("store poisoned");
        let failing = match store.failing_events {
            (left, status) if left > 0 && path.ends_with("/events") => {
                store.failing_events = (left - 1, status);
                Some(status)
            }
            _ => None,
        };
        (
            store.tools.clone(),
            store.records.clone(),
            store.strategies.clone(),
            store.refuse_records,
            failing,
        )
    };

    let (status, content_type, body) = if let Some(status) = failing {
        (
            status,
            "application/json",
            json!({ "message": "failing on purpose" }).to_string(),
        )
    } else if let Some(reply) =
        memory_reply(&http_method, &path, &request, &records, &strategies, refuse)
    {
        ("200 OK", "application/json", reply.to_string())
    } else if method == "notifications/initialized" {
        ("202 Accepted", "application/json", String::new())
    } else {
        let id = request["id"].clone();
        let reply = match method.as_str() {
            "initialize" => json!({ "jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": request["params"]["protocolVersion"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mock-gateway", "version": "1" } } }),
            "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools":
                tools.iter().map(|tool| json!({
                    "name": tool.name,
                    "inputSchema": { "type": "object" },
                })).collect::<Vec<_>>() } }),
            "tools/call" => match tools
                .iter()
                .find(|known| Some(&known.name) == tool.as_ref())
            {
                Some(known) => {
                    let asked = request["params"]["arguments"].to_string().to_lowercase();
                    let found = known.answers.is_empty()
                        || known
                            .answers
                            .iter()
                            .any(|word| asked.contains(&word.to_lowercase()));
                    let payload = if found { &known.payload } else { &known.miss };
                    json!({ "jsonrpc": "2.0", "id": id, "result": {
                        "isError": false,
                        "content": [{ "type": "text", "text": payload.to_string() }] } })
                }
                None => json!({ "jsonrpc": "2.0", "id": id,
                    "error": { "code": -32602, "message": "Unknown tool" } }),
            },
            _ => json!({ "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": "Method not found" } }),
        };
        ("200 OK", "application/json", reply.to_string())
    };

    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
}
