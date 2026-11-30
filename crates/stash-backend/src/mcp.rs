//! An MCP client: the `initialize` handshake, the tool list, and each tool
//! call, over Streamable HTTP (`mcp_http`) or over the stdin and stdout of a
//! local server (`stdio`). Over stdio, it can wait for
//! `notifications/tools/list_changed`.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::capability::MAX_CALL_DURATION;
use crate::error::{BackendError, BackendErrorKind, Result, clip};
use crate::jsonrpc::RpcError;
use crate::mcp_http::HttpSession;
use crate::observe::{api, tool_api};
use crate::rest::RestClient;
use crate::stdio::{self, StdioClient};
use crate::tools::{ContentBlock, ToolDescriptor, ToolOutput};

/// The `MCP-Protocol-Version` header, unless the source sets its own. AgentCore
/// Gateway refuses older versions, and `2026-07-28` needs a `_meta` block that
/// this client does not send.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";

const MAX_TOOL_PAGES: usize = 100;

/// The longest answer to a `tools/call`. The tool has run when its answer
/// arrives, so a small cap loses a result that the agent may then ask for
/// again. It is half the longest message from a stdio server, so a longer
/// answer is refused while the server keeps serving.
const MAX_CALL_ANSWER_BYTES: usize = 32 * 1024 * 1024;

/// How long discovery waits for one more `notifications/tools/list_changed`
/// from a server that says it sends them, before it keeps the last list.
const TOOLS_QUIET: Duration = Duration::from_secs(3);

/// The longest that discovery waits for a server's tool list to stop changing.
const MAX_TOOLS_SETTLE: Duration = Duration::from_secs(15);

/// How a request may be sent.
#[derive(Clone, Copy)]
enum Delivery {
    /// A read, such as a listing or a search. Its answer has no size cap.
    Repeatable,
    /// A call that can have side effects, and whose result becomes files: its
    /// answer is at most [`MAX_CALL_ANSWER_BYTES`]. It is sent again only when
    /// the server says that it did not run it.
    Once,
}

impl Delivery {
    fn max_answer_bytes(self) -> usize {
        match self {
            Delivery::Repeatable => usize::MAX,
            Delivery::Once => MAX_CALL_ANSWER_BYTES,
        }
    }
}

/// One page of a `tools/list` result.
#[derive(Deserialize)]
struct ToolsPage {
    tools: Vec<ToolDescriptor>,
    #[serde(default, rename = "nextCursor")]
    next_cursor: Option<String>,
}

/// How a client starts a session.
enum Server {
    Http(Arc<RestClient>),
    /// A local server, started for each session. Each request waits at most
    /// `timeout`.
    Stdio {
        start: stdio::Start,
        timeout: Duration,
    },
}

/// A server addressed over MCP. The `mcp` kind and each Gateway kind share this
/// one client, so a change here reaches each of them, and no kind adds its own.
pub struct McpClient {
    server: Server,
    /// The version that `initialize` asks for.
    protocol_version: String,
    /// The session of the last `initialize` that worked. Held across the
    /// handshake, so that concurrent first calls run it once.
    session: Mutex<Option<Arc<Session>>>,
    /// The `instructions` of the first `initialize` answer that had any.
    instructions: OnceLock<String>,
}

/// What `initialize` agreed with the server.
enum Session {
    Http(HttpSession),
    /// The local server that the handshake ran on. It stops when the last
    /// call of the session ends.
    Stdio {
        client: Box<StdioClient>,
        /// The longest that a request waits, unless it gives its own wait.
        timeout: Duration,
        /// The server said that it sends `notifications/tools/list_changed`
        /// (`capabilities.tools.listChanged`).
        lists_changes: bool,
    },
}

impl Session {
    /// A `wait` replaces the timeout of the session for this request.
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        max_bytes: usize,
        wait: Option<Duration>,
    ) -> Result<Value, RpcError> {
        match self {
            Session::Http(session) => session.request(method, params, max_bytes, wait).await,
            Session::Stdio {
                client, timeout, ..
            } => {
                let wait = wait.unwrap_or(*timeout);
                client.request(method, params, max_bytes, wait).await
            }
        }
    }

    async fn notify(&self, method: &str) -> Result<(), RpcError> {
        match self {
            Session::Http(session) => session.notify(method).await,
            Session::Stdio { client, .. } => client.notify(method, None).await,
        }
    }
}

impl McpClient {
    /// A server at the URL of `rest`.
    pub fn http(rest: Arc<RestClient>) -> Self {
        McpClient::over(Server::Http(rest))
    }

    /// A local server that `start` runs the first time that the client needs
    /// it, reached over the child's stdin and stdout. Each request waits at
    /// most `timeout`.
    pub fn stdio(start: stdio::Start, timeout: Duration) -> Self {
        McpClient::over(Server::Stdio { start, timeout })
    }

    fn over(server: Server) -> Self {
        McpClient {
            server,
            protocol_version: DEFAULT_PROTOCOL_VERSION.to_string(),
            session: Mutex::new(None),
            instructions: OnceLock::new(),
        }
    }

    /// What the server said in its handshake about how to use it
    /// (`instructions`). `None` before the first handshake, and for a server
    /// that said nothing.
    pub fn instructions(&self) -> Option<String> {
        self.instructions.get().cloned()
    }

    /// Set the version that `initialize` asks for.
    pub fn with_protocol_version(mut self, version: impl Into<String>) -> Self {
        self.protocol_version = version.into();
        self
    }

    /// Stops the local server of the session, and waits for it to end. A
    /// later call starts a new server. A server at a URL has no process, so
    /// this does nothing.
    pub async fn stop(&self) {
        if matches!(self.server, Server::Http(_)) {
            return;
        }
        let session = self.session.lock().await.take();
        if let Some(Session::Stdio { client, .. }) = session.as_deref() {
            client.stop().await;
        }
    }

    /// Whether the server says within `quiet` that its tool list changed, or
    /// said it since the last request. Only a stdio server whose handshake
    /// said that it sends the notification can say it; for each other server,
    /// this is `false` at once.
    async fn tools_changed_within(&self, quiet: Duration) -> bool {
        let session = self.session.lock().await.clone();
        match session.as_deref() {
            Some(Session::Stdio {
                client,
                lists_changes: true,
                ..
            }) => client.tools_changed_within(quiet).await,
            _ => false,
        }
    }

    /// Lists the server's tools now, so that a source whose server cannot list
    /// them fails to start, and does not serve an empty tree. The cost: a server
    /// that is down at the start stays missing until the mount starts again.
    pub async fn discover_tools(&self) -> Result<Vec<ToolDescriptor>> {
        self.discover_tools_within(TOOLS_QUIET, MAX_TOOLS_SETTLE)
            .await
    }

    /// [`discover_tools`](Self::discover_tools). A server can list a first set
    /// of tools, and add the others as they load, so the list that it gives
    /// after each `notifications/tools/list_changed` replaces the one before,
    /// until none comes for `quiet`, or for at most `max_settle`. A list that
    /// fails keeps the one before it.
    async fn discover_tools_within(
        &self,
        quiet: Duration,
        max_settle: Duration,
    ) -> Result<Vec<ToolDescriptor>> {
        let mut listed = self.tools_list().await?;
        let deadline = tokio::time::Instant::now() + max_settle;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() || !self.tools_changed_within(quiet.min(left)).await {
                return Ok(listed);
            }
            match self.tools_list().await {
                Ok(again) => listed = again,
                Err(error) => {
                    tracing::warn!(
                        "the tools of a server that changed could not be listed again: {error}"
                    );
                    return Ok(listed);
                }
            }
        }
    }

    /// List all tools, following pagination cursors. A server that repeats a
    /// cursor, or has more than [`MAX_TOOL_PAGES`] pages, is malformed.
    async fn tools_list(&self) -> Result<Vec<ToolDescriptor>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.take().map(|c| json!({ "cursor": c }));
            let listed = self.call("tools/list", params, Delivery::Repeatable, None);
            let result = api("tools/list", listed).await?;
            let page: ToolsPage = serde_json::from_value(result).map_err(|e| {
                BackendError::malformed(format!("tools/list returned a malformed result: {e}"))
            })?;
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen.insert(next.clone()) {
                        return Err(BackendError::malformed(format!(
                            "tools/list repeated the cursor {:?}",
                            clip(&next)
                        )));
                    }
                    cursor = Some(next);
                }
                _ => return Ok(tools),
            }
        }
        Err(BackendError::malformed(format!(
            "tools/list has more than {MAX_TOOL_PAGES} pages"
        )))
    }

    /// Invoke a tool that only reads, such as a search: a lost session sends
    /// it again, and its answer has no size cap. A failure that the tool
    /// reports is an answer with `is_error`. With a `wait`, for a tool that can answer
    /// later than the client's timeout, the call's own request waits up to
    /// `wait`, and each other request keeps the client's timeout.
    pub async fn tools_call(
        &self,
        api: &str,
        name: &str,
        arguments: Value,
        wait: Option<Duration>,
    ) -> Result<ToolOutput> {
        self.call_tool(api, name, arguments, Delivery::Repeatable, wait)
            .await
    }

    /// Invoke a tool that can have side effects, for the agent: it is sent
    /// once, its request waits up to [`MAX_CALL_DURATION`], as long as
    /// `Mounted` waits for the call, and its answer is at most
    /// [`MAX_CALL_ANSWER_BYTES`].
    pub async fn tools_call_once(
        &self,
        api: &str,
        name: &str,
        arguments: Value,
    ) -> Result<ToolOutput> {
        let wait = Some(MAX_CALL_DURATION);
        self.call_tool(api, name, arguments, Delivery::Once, wait)
            .await
    }

    async fn call_tool(
        &self,
        label: &str,
        name: &str,
        arguments: Value,
        delivery: Delivery,
        wait: Option<Duration>,
    ) -> Result<ToolOutput> {
        let params = json!({ "name": name, "arguments": arguments });
        let called = self.call("tools/call", Some(params), delivery, wait);
        // A server names its tools, and a label stays short.
        let result = api(tool_api(label), called).await?;

        match ToolOutput::deserialize(&result) {
            Ok(output) => Ok(output),
            // Strict parsing reads the whole result before `isError`, so a tool
            // that reported its own failure in an off-spec envelope would lose
            // the diagnostic it sent. Keep it as a tool failure, with whatever
            // text can still be recovered.
            Err(_) if result.get("isError").and_then(Value::as_bool) == Some(true) => {
                Ok(salvage(&result))
            }
            Err(e) => Err(BackendError::malformed(format!(
                "tools/call returned a malformed result: {e}"
            ))),
        }
    }

    /// Send a JSON-RPC request in the session, and check for protocol errors.
    /// A request that the server did not process goes once more in a new
    /// session: one that did not reach a stdio server, one whose HTTP
    /// connection could not be opened, or one that an HTTP server answered 404
    /// for its session. When a stdio server exits after the
    /// request went, the client starts a new session, and sends only a
    /// [`Delivery::Repeatable`] request once more. A stdio server that did not
    /// answer in time may never answer, so the next request starts a new one.
    async fn call(
        &self,
        method: &str,
        params: Option<Value>,
        delivery: Delivery,
        wait: Option<Duration>,
    ) -> Result<Value> {
        let session = self.session().await?;
        let limit = delivery.max_answer_bytes();
        let error = match session.request(method, params.clone(), limit, wait).await {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let again = match &error {
            RpcError::NotSent(_) => true,
            RpcError::Lost(_) => matches!(delivery, Delivery::Repeatable),
            RpcError::Failed(timeout)
                if timeout.kind == BackendErrorKind::Timeout
                    && matches!(*session, Session::Stdio { .. }) =>
            {
                false
            }
            RpcError::Failed(_) | RpcError::Rpc { .. } => {
                return Err(error.into_backend_error(method));
            }
        };
        self.forget(&session).await;
        if !again {
            return Err(error.into_backend_error(method));
        }
        let session = self.session().await?;
        let answered = session.request(method, params, limit, wait).await;
        answered.map_err(|error| error.into_backend_error(method))
    }

    async fn session(&self) -> Result<Arc<Session>> {
        let mut held = self.session.lock().await;
        if let Some(session) = held.as_ref() {
            return Ok(Arc::clone(session));
        }
        let session = Arc::new(self.initialize().await?);
        *held = Some(Arc::clone(&session));
        Ok(session)
    }

    /// Drops `stale`, unless another call has already replaced it.
    async fn forget(&self, stale: &Arc<Session>) {
        let mut held = self.session.lock().await;
        if held
            .as_ref()
            .is_some_and(|session| Arc::ptr_eq(session, stale))
        {
            *held = None;
        }
    }

    async fn initialize(&self) -> Result<Session> {
        let params = json!({
            "protocolVersion": self.protocol_version,
            "capabilities": {},
            "clientInfo": { "name": "stash", "version": env!("CARGO_PKG_VERSION") },
        });
        const INITIALIZE: &str = "initialize";
        let failed = |error: RpcError| error.into_backend_error(INITIALIZE);
        let (session, result) = match &self.server {
            Server::Http(rest) => {
                let open = || {
                    let opened =
                        HttpSession::open(Arc::clone(rest), &self.protocol_version, params.clone());
                    api(INITIALIZE, opened)
                };
                // A handshake that did not leave goes once more, on a new connection.
                let opened = match open().await {
                    Err(RpcError::NotSent(_)) => open().await,
                    answered => answered,
                };
                let (session, result) = opened.map_err(failed)?;
                (Session::Http(session), result)
            }
            Server::Stdio { start, timeout } => {
                let client = start().await?;
                let handshake = client.request(INITIALIZE, Some(params), usize::MAX, *timeout);
                let result = api(INITIALIZE, handshake).await.map_err(failed)?;
                let lists_changes = result
                    .pointer("/capabilities/tools/listChanged")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let session = Session::Stdio {
                    client: Box::new(client),
                    timeout: *timeout,
                    lists_changes,
                };
                (session, result)
            }
        };
        if result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .is_none()
        {
            return Err(no_protocol_version(
                &result,
                matches!(self.server, Server::Http(_)),
            ));
        }
        let instructions = result.get("instructions").and_then(Value::as_str);
        if let Some(instructions) = instructions.map(str::trim).filter(|text| !text.is_empty()) {
            self.instructions
                .get_or_init(|| crate::shown::cut(instructions, MAX_INSTRUCTIONS_CHARS));
        }
        const INITIALIZED: &str = "notifications/initialized";
        api(INITIALIZED, session.notify(INITIALIZED))
            .await
            .map_err(|error| error.into_backend_error(INITIALIZED))?;
        Ok(session)
    }
}

/// The most characters of a server's `instructions` that the client keeps. Each
/// session with the `stash mcp` server pays for the text, and a harness cuts a
/// server's instructions also: Claude Code keeps 4,096 characters.
const MAX_INSTRUCTIONS_CHARS: usize = 4096;

/// The most characters of an `initialize` answer that its error shows. The
/// hint and the answer then fit in the 200 characters that an agent sees of
/// the error.
const ANSWER_SHOWN: usize = 40;

/// The error of an `initialize` answer with no `protocolVersion`. An HTTP
/// server that is not MCP answers so, as a Gateway does at a URL without
/// `/mcp`, so for `http` the hint names the URL path, before the start of the
/// answer.
fn no_protocol_version(answer: &Value, http: bool) -> BackendError {
    let hint = match http {
        true => {
            "; check that the URL is the MCP endpoint of the server, such as a Gateway URL that ends with /mcp"
        }
        false => "",
    };
    let answer = crate::error::clip_to(&answer.to_string(), ANSWER_SHOWN);
    BackendError::malformed(format!(
        "initialize returned no protocolVersion{hint} (the answer was {answer})"
    ))
}

/// The answer of a tool failure whose result breaks the schema. Only each
/// block's type and text are recovered — enough to carry the tool's own
/// diagnostic — since the shape the rest would be read into is what failed.
fn salvage(result: &Value) -> ToolOutput {
    let content = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .map(|block| ContentBlock {
                    kind: block
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    text: block
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    extra: Map::new(),
                })
                .collect()
        })
        .unwrap_or_default();

    ToolOutput {
        content,
        is_error: true,
        structured_content: None,
        extra: Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stub::{StubEndpoint, StubResponse};

    fn client(base: &str) -> McpClient {
        waiting(base, Duration::from_secs(5))
    }

    /// A client of `base` whose requests wait at most `timeout`.
    fn waiting(base: &str, timeout: Duration) -> McpClient {
        let rest = RestClient::new(base, crate::Auth::Anonymous, timeout)
            .expect("a loopback endpoint is allowed");
        McpClient::http(Arc::new(rest))
    }

    async fn tools_list_answering(result: Value) -> Result<Vec<ToolDescriptor>> {
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1, "result": result
        }))])
        .await;
        client(stub.base_url()).tools_list().await
    }

    #[tokio::test]
    async fn every_request_of_the_handshake_and_the_call_carries_the_user_agent() {
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1, "result": { "tools": [] }
        }))])
        .await;

        client(stub.base_url())
            .tools_list()
            .await
            .expect("the stub lists no tools");

        let requests = stub.requests();
        assert_eq!(requests.len(), 3, "initialize, initialized, tools/list");
        for request in &requests {
            assert!(
                request
                    .header("user-agent")
                    .is_some_and(|agent| agent.starts_with("stash/")),
                "{request:?}"
            );
        }
    }

    #[tokio::test]
    async fn tools_list_posts_jsonrpc_to_the_mcp_endpoint_with_the_protocol_header() {
        let tool = json!({
            "name": "web-search-tool___WebSearch",
            "description": "Search the web.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"]
            },
            "outputSchema": {
                "type": "object",
                "properties": { "results": { "type": "array" } }
            },
            "title": "Web search",
            "annotations": { "readOnlyHint": true, "vendorHint": "search" },
            "_meta": { "vendor": { "version": 2 } },
            "extension": [1, "two", { "enabled": true }]
        });
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "tools": [tool] }
        }))])
        .await;

        let tools = client(stub.base_url())
            .tools_list()
            .await
            .expect("the stub answers");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "web-search-tool___WebSearch");
        assert_eq!(tools[0].description.as_deref(), Some("Search the web."));
        assert_eq!(tools[0].input_schema["required"][0], "query");
        assert_eq!(tools[0].output_schema.as_ref(), Some(&tool["outputSchema"]));
        assert_eq!(serde_json::to_value(&tools[0]).unwrap(), tool);

        let request = &stub.calls()[0];
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.header("mcp-protocol-version"),
            Some(DEFAULT_PROTOCOL_VERSION)
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(request.json()["method"], "tools/list");
    }

    #[tokio::test]
    async fn descriptors_accept_absent_optional_fields_and_input_schema() {
        let tools = tools_list_answering(json!({ "tools": [{ "name": "Search" }] }))
            .await
            .unwrap();
        let tool = &tools[0];

        assert_eq!(tool.name, "Search");
        assert_eq!(tool.description, None);
        assert_eq!(tool.input_schema, Value::Null);
        assert_eq!(tool.output_schema, None);
        assert!(tool.extra.is_empty());
        assert_eq!(
            serde_json::to_value(tool).unwrap(),
            json!({ "name": "Search", "inputSchema": null })
        );
    }

    #[tokio::test]
    async fn an_invalid_descriptor_or_a_missing_tools_array_is_a_protocol_error() {
        for result in [
            json!({ "tools": [{ "inputSchema": {} }] }),
            json!({ "tools": [{ "name": 1 }] }),
            json!({ "tools": [{ "name": "Search", "description": [] }] }),
            json!({ "tools": [null] }),
            json!({}),
        ] {
            let err = tools_list_answering(result.clone()).await.unwrap_err();
            assert_eq!(err.kind, BackendErrorKind::Malformed, "{result}: {err}");
        }
    }

    #[tokio::test]
    async fn tools_list_follows_next_cursor() {
        let stub = StubEndpoint::mcp(vec![
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "tools": [ { "name": "a", "inputSchema": {} } ], "nextCursor": "c2" }
            })),
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "tools": [ { "name": "b", "inputSchema": {} } ] }
            })),
        ])
        .await;

        let tools = client(stub.base_url()).tools_list().await.unwrap();
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let requests = stub.calls();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].json()["params"]["cursor"], "c2");
    }

    #[tokio::test]
    async fn tools_call_parses_the_websearch_envelope() {
        // WebSearch returns JSON inside a text block.
        let inner = json!({
            "id": "3b1879ca",
            "results": [ {
                "text": "Rust 1.98.0 was released on 2026-08-20.",
                "url": "https://doc.rust-lang.org/stable/releases.html",
                "title": "Rust Release Notes",
                "publishedDate": "2026-08-20"
            } ]
        })
        .to_string();
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "isError": false, "content": [ { "type": "text", "text": inner } ] }
        }))])
        .await;

        let result = client(stub.base_url())
            .tools_call(
                "web-search-tool___WebSearch",
                "web-search-tool___WebSearch",
                json!({ "query": "latest rust" }),
                None,
            )
            .await
            .expect("the stub answers");

        assert_eq!(result.content.len(), 1);
        assert_eq!(result.content[0].kind, "text");
        assert!(!result.extra.contains_key("isError"));
        let payload: Value =
            serde_json::from_str(result.content[0].text.as_deref().unwrap()).unwrap();
        assert_eq!(
            payload["results"][0]["url"],
            "https://doc.rust-lang.org/stable/releases.html"
        );

        let request = &stub.calls()[0];
        assert_eq!(request.json()["method"], "tools/call");
        assert_eq!(
            request.json()["params"]["name"],
            "web-search-tool___WebSearch"
        );
        assert_eq!(
            request.json()["params"]["arguments"]["query"],
            "latest rust"
        );
    }

    async fn tool_result(payload: Value) -> Result<ToolOutput> {
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1, "result": payload
        }))])
        .await;
        client(stub.base_url())
            .tools_call("arbitrary-tool", "arbitrary-tool", json!({}), None)
            .await
    }

    #[tokio::test]
    async fn tool_output_preserves_structured_data_mixed_blocks_and_extensions() {
        let payload = json!({
            "structuredContent": { "count": 2, "items": [{ "id": "a" }, { "id": "b" }] },
            "_meta": { "requestId": "req-1" },
            "extension": { "next": "cursor-2" },
            "content": [
                { "type": "text", "text": "Two matches.", "annotations": { "priority": 0.8 } },
                { "type": "image", "data": "aW1hZ2U=", "mimeType": "image/png" },
                {
                    "type": "resource",
                    "resource": { "uri": "resource://report", "text": "Full report" }
                },
                { "type": "future-block", "payload": [1, true, { "nested": null }] }
            ]
        });
        let result = tool_result(payload.clone()).await.unwrap();

        assert_eq!(result.content.len(), 4);
        assert_eq!(result.content[0].text.as_deref(), Some("Two matches."));
        assert_eq!(result.content[1].kind, "image");
        assert_eq!(result.content[3].kind, "future-block");
        assert_eq!(
            result.structured_content.as_ref().unwrap().get("count"),
            Some(&json!(2))
        );
        assert_eq!(serde_json::to_value(&result).unwrap(), payload);
    }

    #[tokio::test]
    async fn structured_output_can_have_no_content_blocks() {
        let result = tool_result(json!({
            "content": [],
            "structuredContent": { "answer": 42 }
        }))
        .await
        .unwrap();

        assert!(result.content.is_empty());
        assert_eq!(
            result.structured_content.unwrap().get("answer"),
            Some(&json!(42))
        );
    }

    #[tokio::test]
    async fn a_tool_reported_error_preserves_its_output() {
        let payload = json!({
            "isError": true,
            "content": [{ "type": "text", "text": "Record does not exist" }],
            "structuredContent": { "code": "NOT_FOUND" },
            "_meta": { "requestId": "req-2" }
        });
        let output = tool_result(payload.clone()).await.unwrap();

        assert!(output.is_error);
        assert_eq!(serde_json::to_value(output).unwrap(), payload);
    }

    #[tokio::test]
    async fn malformed_tool_output_is_not_an_empty_success() {
        for payload in [
            Value::Null,
            json!({}),
            json!({ "content": null }),
            json!({ "content": {} }),
            json!({ "content": [], "isError": "false" }),
            json!({ "content": [{ "text": "missing type" }] }),
            json!({ "content": [{ "type": 7 }] }),
            json!({ "content": [{ "type": "text", "text": 7 }] }),
        ] {
            let err = tool_result(payload.clone())
                .await
                .expect_err("malformed output");
            assert_eq!(err.kind, BackendErrorKind::Malformed, "{payload}: {err}");
        }
    }

    #[tokio::test]
    async fn a_malformed_tool_failure_keeps_its_diagnostic() {
        // An off-spec envelope (no block `type`) that still reports the tool's
        // own failure: the diagnostic is the useful part, so it must survive.
        let output = tool_result(json!({
            "isError": true,
            "content": [{ "text": "query too long" }]
        }))
        .await
        .unwrap();

        assert!(output.is_error);
        assert_eq!(output.content[0].text.as_deref(), Some("query too long"));
    }

    #[tokio::test]
    async fn a_tool_failure_without_content_is_still_a_tool_failure() {
        let output = tool_result(json!({ "isError": true })).await.unwrap();

        assert!(output.is_error);
        assert!(output.content.is_empty());
    }

    #[tokio::test]
    async fn a_json_rpc_error_message_is_kept_whole_on_one_line() {
        let long = "x".repeat(5000);
        let sent = format!("{long}\nforged line");
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "error": { "code": -32603, "message": sent }
        }))])
        .await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        assert_eq!(err.kind, BackendErrorKind::Other);
        assert_eq!(
            err.code.as_deref(),
            Some(format!("tools/list: JSON-RPC error -32603: {long} forged line").as_str())
        );
    }

    #[tokio::test]
    async fn a_call_within_a_longer_wait_outlasts_the_clients_timeout_and_a_plain_call_does_not() {
        let late = || {
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "content": [{ "type": "text", "text": "done" }] }
            }))
            .with_delay(Duration::from_millis(1500))
        };
        let short = |stub: &StubEndpoint| waiting(stub.base_url(), Duration::from_secs(1));

        let stub = StubEndpoint::mcp(vec![late()]).await;
        let output = short(&stub)
            .tools_call("slow", "slow", json!({}), Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(output.content[0].text.as_deref(), Some("done"));

        let stub = StubEndpoint::mcp(vec![late()]).await;
        let failed = short(&stub)
            .tools_call("slow", "slow", json!({}), None)
            .await
            .unwrap_err();
        let error = failed;
        assert_eq!(error.kind, BackendErrorKind::Timeout);
    }

    #[tokio::test]
    async fn an_http_error_is_a_transport_failure() {
        let stub = StubEndpoint::mcp(vec![StubResponse::status(
            400,
            &json!({
                "jsonrpc": "2.0", "id": 1,
                "error": { "code": -32600, "message": "Unsupported protocol version: 2025-11-25" }
            })
            .to_string(),
        )])
        .await;

        let err = client(stub.base_url())
            .tools_list()
            .await
            .expect_err("400 is not a result");
        assert!(
            err.code.as_deref().unwrap_or_default().contains("HTTP 400"),
            "{err}"
        );
    }

    /// The outcome of the last `request` span that closed.
    fn last_outcome(spans: &crate::spans::SpanLog) -> String {
        spans
            .take_named("request")
            .last()
            .and_then(|span| span.field("stash.outcome"))
            .expect("a request that ended")
            .to_owned()
    }

    #[tokio::test]
    async fn a_jsonrpc_error_in_a_200_ends_the_request_with_the_class_of_its_code() {
        for (code, outcome) in [
            (-32601, "unsupported"),
            (-32602, "validation"),
            (-32000, "other"),
        ] {
            let (spans, _guard) = crate::spans::capture();
            let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "error": { "code": code, "message": "no" }
            }))])
            .await;

            client(stub.base_url())
                .tools_call("t", "t", json!({}), None)
                .await
                .unwrap_err();

            assert_eq!(last_outcome(&spans), outcome, "{code}");
        }
    }

    #[tokio::test]
    async fn a_200_that_is_not_a_response_ends_the_request_as_malformed() {
        for body in [
            StubResponse::status(200, "this is not json"),
            StubResponse::stream(&[json!({ "jsonrpc": "2.0", "id": 99, "result": {} })]),
        ] {
            let (spans, _guard) = crate::spans::capture();
            let stub = StubEndpoint::mcp(vec![body]).await;

            let error = client(stub.base_url())
                .tools_call("t", "t", json!({}), None)
                .await
                .unwrap_err();

            assert_eq!(error.kind, BackendErrorKind::Malformed, "{error:?}");
            assert_eq!(last_outcome(&spans), "malformed");
        }
    }

    #[tokio::test]
    async fn a_tool_result_with_is_error_was_served_and_the_request_is_ok() {
        let (spans, _guard) = crate::spans::capture();
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "isError": true, "content": [{ "type": "text", "text": "bad" }] }
        }))])
        .await;

        let output = client(stub.base_url())
            .tools_call("t", "t", json!({}), None)
            .await
            .unwrap();

        assert!(output.is_error);
        assert_eq!(last_outcome(&spans), "ok");
    }

    #[tokio::test]
    async fn a_failure_that_the_tool_reports_is_an_answer_and_a_failed_call_is_an_error_and_neither_goes_again()
     {
        let stub = StubEndpoint::mcp(vec![
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "isError": true, "content": [{ "type": "text", "text": "bad q" }] }
            })),
            StubResponse::status(500, "down"),
        ])
        .await;
        let client = client(stub.base_url());

        let reported = client
            .tools_call_once("Search", "Search", json!({}))
            .await
            .unwrap();
        let failed = client
            .tools_call_once("Search", "Search", json!({}))
            .await
            .unwrap_err();

        assert!(reported.is_error);
        assert_eq!(reported.content[0].text.as_deref(), Some("bad q"));
        assert!(failed.to_string().contains("HTTP 500"), "{failed}");
        let methods: Vec<Value> = stub
            .calls()
            .iter()
            .map(|request| request.json()["method"].clone())
            .collect();
        assert_eq!(
            methods,
            ["tools/call", "tools/call"],
            "a failed call is not retried"
        );
    }

    #[tokio::test]
    async fn a_call_for_the_agent_waits_for_the_call_duration_and_not_the_clients_timeout() {
        let stub = StubEndpoint::mcp(vec![
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "content": [{ "type": "text", "text": "done" }] }
            }))
            .with_delay(Duration::from_millis(1500)),
        ])
        .await;
        let client = waiting(stub.base_url(), Duration::from_secs(1));

        let output = client
            .tools_call_once("Search", "Search", json!({}))
            .await
            .unwrap();

        assert_eq!(output.content[0].text.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn a_tool_with_a_name_over_64_bytes_is_named_invoke() {
        let (spans, _guard) = crate::spans::capture();
        let long = "x".repeat(65);
        let kept = "y".repeat(64);
        let empty = || {
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [] } }))
        };
        let stub = StubEndpoint::mcp(vec![empty(), empty()]).await;
        let client = client(stub.base_url());

        client
            .tools_call_once(&long, &long, json!({}))
            .await
            .unwrap();
        client
            .tools_call_once(&kept, &kept, json!({}))
            .await
            .unwrap();

        let apis: Vec<String> = spans
            .take_named("request")
            .iter()
            .map(|span| {
                span.inherited("stash.source.operation")
                    .unwrap_or("none")
                    .to_owned()
            })
            .collect();
        assert_eq!(
            apis,
            ["initialize", "notifications/initialized", "invoke", &kept]
        );
    }

    #[tokio::test]
    async fn a_jsonrpc_error_has_the_kind_of_its_code_and_keeps_its_message() {
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1,
            "error": { "code": -32601, "message": "Method not found" }
        }))])
        .await;

        let err = client(stub.base_url())
            .tools_call("arbitrary-tool", "arbitrary-tool", json!({}), None)
            .await
            .unwrap_err();
        assert_eq!(
            err.kind,
            BackendErrorKind::Unsupported,
            "-32601 is method not found"
        );
        let message = err.to_string();
        assert!(
            message.contains("tools/call: JSON-RPC error -32601: Method not found"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn the_default_protocol_version_is_one_agentcore_gateway_accepts() {
        // AgentCore Gateway lists ["2025-11-25", "2026-07-28"] in its "Unsupported
        // protocol version" error. It refuses 2026-07-28 without a `_meta` block, which
        // this client does not send.
        const GATEWAY_SUPPORTED: [&str; 1] = ["2025-11-25"];
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1, "result": { "tools": [] }
        }))])
        .await;

        let _ = client(stub.base_url()).tools_list().await.unwrap();
        let requests = stub.requests();
        let sent = requests[0].header("mcp-protocol-version");
        assert!(
            sent.is_some_and(|v| GATEWAY_SUPPORTED.contains(&v)),
            "default MCP-Protocol-Version {sent:?} is not in {GATEWAY_SUPPORTED:?}"
        );
    }

    #[tokio::test]
    async fn an_overridden_protocol_version_is_sent() {
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 1, "result": { "tools": [] }
        }))])
        .await;

        let _ = client(stub.base_url())
            .with_protocol_version("2026-07-28")
            .tools_list()
            .await
            .unwrap();
        assert_eq!(
            stub.requests()[0].header("mcp-protocol-version"),
            Some("2026-07-28")
        );
    }

    fn methods(stub: &StubEndpoint) -> Vec<Value> {
        stub.requests()
            .iter()
            .map(|request| request.json()["method"].clone())
            .collect()
    }

    fn no_tools() -> StubResponse {
        StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "tools": [] } }))
    }

    #[tokio::test]
    async fn the_handshake_runs_once_before_the_first_call_and_names_the_client() {
        let stub = StubEndpoint::mcp(vec![no_tools()]).await;
        let client = client(stub.base_url());

        client.tools_list().await.unwrap();
        client.tools_list().await.unwrap();

        assert_eq!(
            methods(&stub),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/list"
            ]
        );
        let requests = stub.requests();
        let initialize = requests[0].json();
        assert_eq!(
            initialize["params"]["protocolVersion"],
            DEFAULT_PROTOCOL_VERSION
        );
        assert_eq!(initialize["params"]["clientInfo"]["name"], "stash");
        let notice = requests[1].json();
        assert!(notice.get("id").is_none(), "a notification has no id");
    }

    #[tokio::test]
    async fn each_request_after_the_handshake_carries_the_session_and_the_agreed_version() {
        let initialized = StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0,
            "result": { "protocolVersion": "2025-06-18", "capabilities": {} }
        }))
        .with_header("mcp-session-id", "session-1");
        let stub =
            StubEndpoint::serving(vec![initialized, StubResponse::accepted(), no_tools()]).await;

        client(stub.base_url()).tools_list().await.unwrap();

        let requests = stub.requests();
        assert_eq!(requests[0].header("mcp-session-id"), None);
        for later in &requests[1..] {
            assert_eq!(later.header("mcp-session-id"), Some("session-1"));
            assert_eq!(later.header("mcp-protocol-version"), Some("2025-06-18"));
        }
    }

    /// A stub whose handshake answers with `result`, and which lists no tools.
    async fn answering(result: Value) -> StubEndpoint {
        let initialized =
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": result }));
        StubEndpoint::serving(vec![initialized, StubResponse::accepted(), no_tools()]).await
    }

    #[tokio::test]
    async fn the_client_keeps_the_instructions_of_the_handshake() {
        let stub = answering(json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "instructions": "Give each ticker in upper case.\n"
        }))
        .await;
        let client = client(stub.base_url());
        assert_eq!(client.instructions(), None, "no handshake yet");

        client.tools_list().await.unwrap();

        assert_eq!(
            client.instructions().as_deref(),
            Some("Give each ticker in upper case.")
        );
    }

    #[tokio::test]
    async fn instructions_longer_than_the_limit_are_cut_and_say_so() {
        let stub = answering(json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "instructions": "line\n".repeat(MAX_INSTRUCTIONS_CHARS)
        }))
        .await;
        let client = client(stub.base_url());

        client.tools_list().await.unwrap();

        let kept = client.instructions().unwrap();
        assert_eq!(kept.chars().count(), MAX_INSTRUCTIONS_CHARS + 1);
        assert!(kept.starts_with("line\nline\n"), "the lines stay");
        assert!(kept.ends_with('…'), "the cut shows");
    }

    #[tokio::test]
    async fn a_server_with_blank_instructions_or_none_has_no_instructions() {
        for result in [
            json!({ "protocolVersion": "2025-06-18", "capabilities": {} }),
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "instructions": " \n" }),
        ] {
            let stub = answering(result).await;
            let client = client(stub.base_url());

            client.tools_list().await.unwrap();

            assert_eq!(client.instructions(), None);
        }
    }

    #[tokio::test]
    async fn a_server_that_forgets_the_session_gets_a_new_handshake_and_the_request_once_more() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::mcp_initialized(Some("session-1")),
            StubResponse::accepted(),
            StubResponse::status(404, "no such session"),
            StubResponse::mcp_initialized(Some("session-2")),
            StubResponse::accepted(),
            no_tools(),
        ])
        .await;

        client(stub.base_url()).tools_list().await.unwrap();

        assert_eq!(
            methods(&stub),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ]
        );
        let last = stub.requests().last().unwrap().clone();
        assert_eq!(last.header("mcp-session-id"), Some("session-2"));
    }

    #[tokio::test]
    async fn a_404_with_no_session_is_an_error_and_is_not_sent_again() {
        let stub = StubEndpoint::mcp(vec![
            StubResponse::status(404, "no such path"),
            StubResponse::mcp_initialized(None),
            StubResponse::accepted(),
            no_tools(),
        ])
        .await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        assert_eq!(err.kind, BackendErrorKind::NotFound);
        assert_eq!(
            methods(&stub),
            ["initialize", "notifications/initialized", "tools/list"]
        );
    }

    #[tokio::test]
    async fn a_failed_handshake_is_an_error_and_runs_again_on_the_next_call() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::status(503, "starting"),
            StubResponse::mcp_initialized(None),
            StubResponse::accepted(),
            no_tools(),
        ])
        .await;
        let client = client(stub.base_url());

        assert!(client.tools_list().await.is_err());
        client.tools_list().await.unwrap();

        assert_eq!(
            methods(&stub),
            [
                "initialize",
                "initialize",
                "notifications/initialized",
                "tools/list"
            ]
        );
    }

    #[tokio::test]
    async fn an_initialize_result_with_no_protocol_version_is_a_protocol_error() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0, "result": { "capabilities": {} }
        }))])
        .await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        assert_eq!(err.kind, BackendErrorKind::Malformed, "{err}");
    }

    #[tokio::test]
    async fn an_initialize_answer_that_is_not_mcp_is_shown_and_the_error_names_the_mcp_path() {
        let long = "x".repeat(500);
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0, "result": { "message": long }
        }))])
        .await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        let shown = err.clipped().to_string();
        assert!(
            shown.contains("a Gateway URL that ends with /mcp (the answer was {\"message\":\"xxx"),
            "the hint and the start of the answer fit in what the agent sees: {shown}"
        );
        assert!(shown.contains("x…)"), "a long answer is cut: {shown}");
    }

    #[tokio::test]
    async fn an_event_stream_answer_is_read_for_the_response_with_the_request_id() {
        let stub = StubEndpoint::mcp(vec![StubResponse::stream(&[
            json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 99, "result": { "tools": [{ "name": "wrong" }] } }),
            json!({ "jsonrpc": "2.0", "id": 2, "result": { "tools": [{ "name": "right" }] } }),
        ])])
        .await;

        let tools = client(stub.base_url()).tools_list().await.unwrap();

        assert_eq!(tools[0].name, "right");
    }

    #[tokio::test]
    async fn an_event_stream_with_no_response_to_the_request_is_a_protocol_error() {
        let stub = StubEndpoint::mcp(vec![StubResponse::stream(&[json!({
            "jsonrpc": "2.0", "method": "notifications/progress", "params": {}
        })])])
        .await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        let message = err.to_string();
        assert!(message.contains("no response"), "{message}");
    }

    fn page(cursor: &str) -> StubResponse {
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0,
            "result": { "tools": [{ "name": cursor }], "nextCursor": cursor }
        }))
    }

    #[tokio::test]
    async fn a_repeated_cursor_is_a_protocol_error_and_not_a_loop() {
        let stub = StubEndpoint::mcp(vec![page("again")]).await;

        let listed =
            tokio::time::timeout(Duration::from_secs(5), client(stub.base_url()).tools_list())
                .await
                .expect("the listing ends");

        let message = listed.expect_err("the listing fails").to_string();
        assert!(message.contains("repeated the cursor"), "{message}");
        assert_eq!(stub.calls().len(), 2);
    }

    #[tokio::test]
    async fn a_listing_longer_than_the_page_cap_is_a_protocol_error() {
        let pages = (0..=MAX_TOOL_PAGES)
            .map(|n| page(&format!("c{n}")))
            .collect();
        let stub = StubEndpoint::mcp(pages).await;

        let err = client(stub.base_url()).tools_list().await.unwrap_err();

        let message = err.to_string();
        assert!(message.contains("more than 100 pages"), "{message}");
        assert_eq!(stub.calls().len(), MAX_TOOL_PAGES);
    }

    #[tokio::test]
    async fn concurrent_first_calls_run_one_handshake() {
        let stub = StubEndpoint::mcp(vec![no_tools()]).await;
        let client = client(stub.base_url());

        let (first, second) = tokio::join!(client.tools_list(), client.tools_list());

        first.unwrap();
        second.unwrap();
        let methods = methods(&stub);
        let handshakes = methods.iter().filter(|m| *m == "initialize").count();
        assert_eq!(handshakes, 1, "{methods:?}");
    }

    #[tokio::test]
    async fn forgetting_a_session_that_another_call_replaced_keeps_the_new_one() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::mcp_initialized(Some("old")),
            StubResponse::accepted(),
            StubResponse::mcp_initialized(Some("new")),
            StubResponse::accepted(),
        ])
        .await;
        let client = client(stub.base_url());
        let stale = client.session().await.unwrap();
        *client.session.lock().await = None;
        let fresh = client.session().await.unwrap();

        client.forget(&stale).await;

        let held = client.session.lock().await.clone().unwrap();
        assert!(Arc::ptr_eq(&held, &fresh));
        client.forget(&fresh).await;
        assert!(client.session.lock().await.is_none());
    }

    #[tokio::test]
    async fn structured_content_of_any_json_value_is_kept() {
        for structured in [json!([{ "id": 1 }]), json!("text"), json!(3)] {
            let result = tool_result(json!({ "content": [], "structuredContent": structured }))
                .await
                .unwrap();
            assert_eq!(result.structured_content, Some(structured));
        }
    }

    #[tokio::test]
    async fn a_configured_header_is_never_one_that_a_source_request_sends() {
        use aws_credential_types::Credentials;
        use aws_credential_types::provider::SharedCredentialsProvider;

        let stub = StubEndpoint::serving(vec![
            StubResponse::mcp_initialized(Some("session-1")),
            StubResponse::accepted(),
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "content": [] } })),
        ])
        .await;
        let signed = RestClient::new(
            stub.base_url(),
            crate::Auth::SigV4 {
                credentials: SharedCredentialsProvider::new(
                    Credentials::for_tests_with_session_token(),
                ),
                region: "us-east-1".to_string(),
                service: "bedrock-agentcore".to_string(),
            },
            Duration::from_secs(5),
        )
        .unwrap();

        McpClient::http(Arc::new(signed))
            .tools_call_once("t", "t", json!({}))
            .await
            .unwrap();

        let mut sent: Vec<String> = stub
            .requests()
            .iter()
            .flat_map(|request| request.headers.keys().map(|name| name.to_lowercase()))
            .collect();
        sent.sort();
        sent.dedup();
        assert!(sent.contains(&"mcp-session-id".to_string()), "{sent:?}");
        for name in sent {
            let table = format!("{name:?} = {{ env = \"T\" }}");
            assert!(
                toml::from_str::<crate::Headers>(&table).is_err(),
                "a request sends {name}, so `headers` must refuse it"
            );
        }
    }

    #[tokio::test]
    async fn a_tool_call_is_sent_again_in_a_new_session_after_a_session_404() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::mcp_initialized(Some("session-1")),
            StubResponse::accepted(),
            StubResponse::status(404, "no such session"),
            StubResponse::mcp_initialized(Some("session-2")),
            StubResponse::accepted(),
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "content": [] } })),
        ])
        .await;

        client(stub.base_url())
            .tools_call_once("write_file", "write_file", json!({}))
            .await
            .expect("a 404 for the session means the server did not run the call");

        let calls = methods(&stub)
            .iter()
            .filter(|method| *method == "tools/call")
            .count();
        assert_eq!(calls, 2);
        let last = stub.requests().last().unwrap().clone();
        assert_eq!(last.header("mcp-session-id"), Some("session-2"));
    }

    #[tokio::test]
    async fn a_tool_answer_of_several_mib_is_kept_whole() {
        let big = "y".repeat(3 * 1024 * 1024);
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0,
            "result": { "content": [{ "type": "text", "text": big }] }
        }))])
        .await;

        let output = client(stub.base_url())
            .tools_call_once("read", "read", json!({}))
            .await
            .unwrap();

        assert_eq!(
            output.content[0].text.as_deref().map(str::len),
            Some(big.len())
        );
    }

    #[tokio::test]
    async fn a_tool_answer_larger_than_the_cap_is_malformed_and_a_read_is_not_capped() {
        let big = "x".repeat(MAX_CALL_ANSWER_BYTES);
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0,
            "result": { "content": [{ "type": "text", "text": big }], "tools": [] }
        }))])
        .await;
        let client = client(stub.base_url());

        let err = client
            .tools_call_once("read", "read", json!({}))
            .await
            .unwrap_err();

        assert_eq!(err.kind, BackendErrorKind::Malformed);
        assert!(
            err.code
                .as_deref()
                .unwrap_or_default()
                .contains(&format!("larger than {MAX_CALL_ANSWER_BYTES} bytes")),
            "{err}"
        );
        assert!(client.tools_list().await.is_ok());
        assert!(
            client
                .tools_call("read", "read", json!({}), None)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_reading_tool_call_is_sent_again_in_a_new_session() {
        let stub = StubEndpoint::serving(vec![
            StubResponse::mcp_initialized(Some("session-1")),
            StubResponse::accepted(),
            StubResponse::status(404, "no such session"),
            StubResponse::mcp_initialized(Some("session-2")),
            StubResponse::accepted(),
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "content": [] } })),
        ])
        .await;

        client(stub.base_url())
            .tools_call("search", "search", json!({}), None)
            .await
            .unwrap();

        let last = stub.requests().last().unwrap().clone();
        assert_eq!(last.json()["method"], "tools/call");
        assert_eq!(last.header("mcp-session-id"), Some("session-2"));
    }

    mod over_stdio {
        use super::*;
        use crate::stdio::fake::{Reply, Script, Seen, starter};
        use std::sync::Arc;

        fn result(message: &Value, result: Value) -> Reply {
            Reply::Lines(vec![
                json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string(),
            ])
        }

        /// The answer to `initialize` and nothing for a notification, for a
        /// script that only cares about the other methods.
        fn handshake(message: &Value) -> Option<Reply> {
            match message["method"].as_str()? {
                "initialize" => Some(result(
                    message,
                    json!({ "protocolVersion": "2025-11-25", "capabilities": {} }),
                )),
                _ if message.get("id").is_none() => Some(Reply::Silence),
                _ => None,
            }
        }

        fn link(script: Script, timeout: Duration) -> (McpClient, Seen) {
            let (start, seen) = starter(script);
            let start = crate::stdio::fake::boxed(start);
            (McpClient::stdio(start, timeout), seen)
        }

        fn client(script: Script) -> (McpClient, Seen) {
            link(script, Duration::from_secs(5))
        }

        #[tokio::test]
        async fn a_stdio_server_gets_the_handshake_and_its_answer_is_found_among_other_lines() {
            let (client, seen) = client(Arc::new(|message, _| {
                handshake(message).unwrap_or_else(|| match message["method"].as_str() {
                    Some("tools/list") => Reply::Lines(vec![
                        json!({ "jsonrpc": "2.0", "method": "notifications/message",
                                "params": { "data": "listing" } })
                        .to_string(),
                        "a log line that is not JSON".to_string(),
                        json!({ "jsonrpc": "2.0", "id": 999, "result": {} }).to_string(),
                        json!({ "jsonrpc": "2.0", "id": message["id"],
                                "result": { "tools": [{ "name": "git_status" }] } })
                        .to_string(),
                    ]),
                    _ => Reply::Silence,
                })
            }));

            let tools = client.tools_list().await.unwrap();

            assert_eq!(tools[0].name, "git_status");
            assert_eq!(
                seen.methods(),
                ["initialize", "notifications/initialized", "tools/list"]
            );
            assert_eq!(seen.starts(), 1);
        }

        #[tokio::test]
        async fn a_stdio_server_that_exits_is_started_again_and_a_listing_is_sent_once_more() {
            let (client, seen) = client(Arc::new(|message, start| {
                handshake(message).unwrap_or_else(|| match (message["method"].as_str(), start) {
                    (Some("tools/list"), 1) => Reply::Exit,
                    (Some("tools/list"), _) => result(message, json!({ "tools": [] })),
                    _ => Reply::Silence,
                })
            }));

            client.tools_list().await.unwrap();

            assert_eq!(seen.starts(), 2);
            assert_eq!(
                seen.methods(),
                [
                    "initialize",
                    "notifications/initialized",
                    "tools/list",
                    "initialize",
                    "notifications/initialized",
                    "tools/list"
                ]
            );
        }

        #[tokio::test]
        async fn a_tool_call_to_a_stdio_server_that_exits_is_not_sent_again() {
            let (client, seen) = client(Arc::new(|message, _| {
                handshake(message).unwrap_or_else(|| match message["method"].as_str() {
                    Some("tools/call") => Reply::Exit,
                    Some("tools/list") => result(message, json!({ "tools": [] })),
                    _ => Reply::Silence,
                })
            }));

            let failed = client
                .tools_call_once("commit", "commit", json!({}))
                .await
                .unwrap_err();

            let error = failed;
            assert_eq!(error.kind, BackendErrorKind::Unavailable);
            assert!(
                error
                    .code
                    .as_deref()
                    .unwrap_or_default()
                    .contains("fake-server exited"),
                "{error}"
            );
            let calls = |seen: &Seen| seen.methods().iter().filter(|m| *m == "tools/call").count();
            assert_eq!(
                calls(&seen),
                1,
                "the tool may have run, so it is not called again"
            );
            client.tools_list().await.unwrap();
            assert_eq!(seen.starts(), 2, "the next request starts the server again");
        }

        #[tokio::test]
        async fn a_stdio_answer_larger_than_the_cap_is_malformed_and_the_server_keeps_serving() {
            let (client, seen) = client(Arc::new(|message, _| {
                handshake(message).unwrap_or_else(|| match message["method"].as_str() {
                    Some("tools/call") => result(
                        message,
                        json!({ "content": [{ "type": "text", "text": "x".repeat(MAX_CALL_ANSWER_BYTES) }] }),
                    ),
                    Some("tools/list") => result(message, json!({ "tools": [] })),
                    _ => Reply::Silence,
                })
            }));

            let failed = client
                .tools_call_once("read", "read", json!({}))
                .await
                .unwrap_err();

            let error = failed;
            assert_eq!(error.kind, BackendErrorKind::Malformed);
            client.tools_list().await.unwrap();
            assert_eq!(seen.starts(), 1, "the long line was read whole");
        }

        #[tokio::test]
        async fn a_stdio_answer_of_exactly_the_cap_fits() {
            let (client, _) = client(Arc::new(|message, _| {
                handshake(message).unwrap_or_else(|| {
                    let empty = json!({ "jsonrpc": "2.0", "id": message["id"],
                                        "result": { "content": [], "pad": "" } })
                    .to_string();
                    let pad = "x".repeat(MAX_CALL_ANSWER_BYTES - empty.len());
                    Reply::Lines(vec![
                        json!({ "jsonrpc": "2.0", "id": message["id"],
                                "result": { "content": [], "pad": pad } })
                        .to_string(),
                    ])
                })
            }));

            assert!(
                client
                    .tools_call_once("read", "read", json!({}))
                    .await
                    .is_ok()
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_stdio_call_within_a_longer_wait_outlasts_the_links_timeout() {
            let late = |message: &Value, _| {
                handshake(message).unwrap_or_else(|| match message["method"].as_str() {
                    Some("tools/call") => Reply::After(
                        Duration::from_secs(45),
                        vec![
                            json!({ "jsonrpc": "2.0", "id": message["id"],
                                    "result": { "content": [{ "type": "text", "text": "done" }] } })
                            .to_string(),
                        ],
                    ),
                    _ => Reply::Silence,
                })
            };
            let (waiting, _) = link(Arc::new(late), Duration::from_secs(30));
            let output = waiting
                .tools_call("slow", "slow", json!({}), Some(Duration::from_secs(60)))
                .await
                .unwrap();
            assert_eq!(output.content[0].text.as_deref(), Some("done"));

            let (plain, _) = link(Arc::new(late), Duration::from_secs(30));
            let failed = plain
                .tools_call("slow", "slow", json!({}), None)
                .await
                .unwrap_err();
            let error = failed;
            assert_eq!(error.kind, BackendErrorKind::Timeout);
        }

        #[tokio::test(start_paused = true)]
        async fn a_stdio_server_that_does_not_answer_times_out_and_is_dropped() {
            let (client, seen) = link(
                Arc::new(|message, _| handshake(message).unwrap_or(Reply::Silence)),
                Duration::from_secs(30),
            );

            let failed = tokio::time::timeout(Duration::from_secs(60), client.tools_list())
                .await
                .expect("the request's own timeout ends it")
                .unwrap_err();

            let error = failed;
            assert_eq!(error.kind, BackendErrorKind::Timeout);
            assert_eq!(seen.starts(), 1);
        }

        #[tokio::test]
        async fn over_stdio_a_jsonrpc_error_classifies_the_request_and_the_handshake_is_named() {
            let (spans, _guard) = crate::spans::capture();
            let (client, _) = client(Arc::new(|message, _| {
                handshake(message).unwrap_or_else(|| {
                    Reply::Lines(vec![
                        json!({
                            "jsonrpc": "2.0", "id": message["id"],
                            "error": { "code": -32602, "message": "no" }
                        })
                        .to_string(),
                    ])
                })
            }));

            client
                .tools_call("t", "t", json!({}), None)
                .await
                .unwrap_err();

            let apis: Vec<_> = spans
                .take_named("request")
                .iter()
                .map(|span| {
                    (
                        span.inherited("stash.source.operation").unwrap().to_owned(),
                        span.field("stash.outcome").unwrap().to_owned(),
                    )
                })
                .collect();
            assert_eq!(
                apis,
                [
                    ("initialize".to_owned(), "ok".to_owned()),
                    ("notifications/initialized".to_owned(), "ok".to_owned()),
                    ("t".to_owned(), "validation".to_owned()),
                ]
            );
        }

        #[tokio::test(start_paused = true)]
        async fn a_tool_call_waits_for_its_own_deadline_and_not_the_links_timeout() {
            let late = |message: &Value, _| {
                handshake(message).unwrap_or_else(|| match message["method"].as_str() {
                    Some("tools/call") => Reply::After(
                        Duration::from_secs(45),
                        vec![
                            json!({ "jsonrpc": "2.0", "id": message["id"],
                                    "result": { "content": [{ "type": "text", "text": "done" }] } })
                            .to_string(),
                        ],
                    ),
                    _ => Reply::Silence,
                })
            };
            let (client, _) = link(Arc::new(late), Duration::from_secs(30));
            let output = client
                .tools_call_once("slow", "slow", json!({}))
                .await
                .unwrap();
            assert_eq!(output.content[0].text.as_deref(), Some("done"));
        }

        #[tokio::test(start_paused = true)]
        async fn a_tool_call_after_a_timeout_goes_to_a_new_server() {
            let (client, seen) = link(
                Arc::new(|message, start| {
                    handshake(message).unwrap_or_else(|| match start {
                        1 => Reply::Silence,
                        _ => result(message, json!({ "content": [] })),
                    })
                }),
                Duration::from_secs(30),
            );

            assert!(
                client
                    .tools_call_once("read", "read", json!({}))
                    .await
                    .is_err()
            );
            client
                .tools_call_once("read", "read", json!({}))
                .await
                .expect("the call did not reach the dropped server, so it goes to a new one");

            assert_eq!(seen.starts(), 2);
        }

        #[tokio::test]
        async fn a_tool_call_after_the_server_exited_while_idle_goes_to_a_new_server() {
            let (client, seen) = client(Arc::new(|message, start| {
                handshake(message).unwrap_or_else(|| match (message["method"].as_str(), start) {
                    (Some("tools/list"), 1) => Reply::LinesThenExit(vec![
                        json!({ "jsonrpc": "2.0", "id": message["id"],
                                "result": { "tools": [] } })
                        .to_string(),
                    ]),
                    _ => result(message, json!({ "content": [] })),
                })
            }));
            client.tools_list().await.unwrap();
            // Let the first server finish exiting before the call.
            tokio::time::sleep(Duration::from_millis(50)).await;

            client
                .tools_call_once("commit", "commit", json!({}))
                .await
                .unwrap();

            assert_eq!(seen.starts(), 2);
            let calls = seen.methods().iter().filter(|m| *m == "tools/call").count();
            assert_eq!(calls, 1, "only the new server got the call");
        }

        #[tokio::test]
        async fn a_command_that_cannot_start_fails_with_its_name() {
            let program = "/nonexistent/stash-mcp-server";
            let start = stdio::start(program, program, &[], &Default::default());
            let client = McpClient::stdio(start, Duration::from_secs(5));

            let failed = client.tools_list().await.unwrap_err();

            assert!(
                failed
                    .to_string()
                    .contains("could not start /nonexistent/stash-mcp-server"),
                "{failed}"
            );
        }
    }

    /// [`McpClient::discover_tools`].
    mod discovery {
        use super::*;

        async fn discover(stub: &StubEndpoint) -> Result<Vec<ToolDescriptor>> {
            client(stub.base_url()).discover_tools().await
        }

        fn tools_list(tools: Value) -> StubResponse {
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "tools": tools } }))
        }

        fn down() -> StubResponse {
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 0, "error": { "code": -32603, "message": "down" }
            }))
        }

        fn methods(stub: &StubEndpoint) -> Vec<Value> {
            stub.calls()
                .iter()
                .map(|request| request.json()["method"].clone())
                .collect()
        }

        fn names(tools: &[ToolDescriptor]) -> Vec<&str> {
            tools.iter().map(|tool| tool.name.as_str()).collect()
        }

        #[tokio::test]
        async fn discovering_at_start_runs_once_and_a_failure_fails_the_source() {
            // Each start has its own client, so each runs its own handshake.
            let handshake = || {
                [
                    StubResponse::mcp_initialized(None),
                    StubResponse::accepted(),
                ]
            };
            let mut script = handshake().to_vec();
            script.push(down());
            script.extend(handshake());
            script.push(tools_list(json!([{ "name": "Search" }])));
            let stub = StubEndpoint::serving(script).await;

            assert!(discover(&stub).await.is_err());
            discover(&stub).await.unwrap();
            assert_eq!(methods(&stub), ["tools/list", "tools/list"]);
        }

        #[tokio::test]
        async fn a_server_with_no_tools_lists_none() {
            let stub = StubEndpoint::mcp(vec![tools_list(json!([]))]).await;

            assert!(discover(&stub).await.unwrap().is_empty());
            assert_eq!(methods(&stub), ["tools/list"]);
        }

        mod after_a_tools_change {
            use super::*;
            use crate::stdio::fake::{Reply, Script, Seen, starter};
            use std::sync::atomic::{AtomicUsize, Ordering};

            fn answer(message: &Value, result: Value) -> String {
                json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string()
            }

            fn listing(message: &Value, names: &[&str]) -> String {
                let tools: Vec<Value> = names.iter().map(|name| json!({ "name": name })).collect();
                answer(message, json!({ "tools": tools }))
            }

            fn changed() -> String {
                json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
                    .to_string()
            }

            fn sends_changes() -> Value {
                json!({ "tools": { "listChanged": true } })
            }

            /// A client of a stdio server that answers `initialize` with
            /// `capabilities`, and its n-th `tools/list` with `list(n, message)`.
            fn server(
                capabilities: Value,
                list: impl Fn(usize, &Value) -> Reply + Send + Sync + 'static,
            ) -> (McpClient, Seen) {
                let lists = AtomicUsize::new(0);
                let script: Script = Arc::new(move |message, _| match message["method"].as_str() {
                    Some("initialize") => Reply::Lines(vec![answer(
                        message,
                        json!({ "protocolVersion": "2025-11-25", "capabilities": capabilities }),
                    )]),
                    Some("tools/list") => list(lists.fetch_add(1, Ordering::SeqCst) + 1, message),
                    Some("tools/call") => {
                        Reply::Lines(vec![answer(message, json!({ "content": [] }))])
                    }
                    _ => Reply::Silence,
                });
                let (start, seen) = starter(script);
                let start = crate::stdio::fake::boxed(start);
                (McpClient::stdio(start, Duration::from_secs(5)), seen)
            }

            /// A server that lists `load_more`, says that its tools changed, and
            /// then lists `read` and `search`.
            fn loads_more_tools() -> (McpClient, Seen) {
                server(sends_changes(), |n, message| match n {
                    1 => Reply::LinesThenAfter(
                        vec![listing(message, &["load_more"])],
                        Duration::from_millis(100),
                        vec![changed()],
                    ),
                    _ => Reply::Lines(vec![listing(message, &["read", "search"])]),
                })
            }

            /// The tools of `client`, with a short wait for each more change.
            async fn discover(client: &McpClient) -> Vec<ToolDescriptor> {
                let discovery =
                    client.discover_tools_within(Duration::from_millis(300), MAX_TOOLS_SETTLE);
                tokio::time::timeout(Duration::from_secs(5), discovery)
                    .await
                    .expect("discovery ends")
                    .unwrap()
            }

            fn lists(seen: &Seen) -> usize {
                seen.methods()
                    .iter()
                    .filter(|method| *method == "tools/list")
                    .count()
            }

            #[tokio::test]
            async fn a_source_shows_the_tools_that_a_server_lists_after_it_says_its_tools_changed()
            {
                let (client, seen) = loads_more_tools();

                let tools = discover(&client).await;

                assert_eq!(names(&tools), ["read", "search"]);
                assert_eq!(lists(&seen), 2);
                client
                    .tools_call_once("search", "search", json!({}))
                    .await
                    .unwrap();
                assert_eq!(seen.starts(), 1, "the wait keeps the server running");
            }

            #[tokio::test]
            async fn a_change_that_comes_during_the_first_list_is_not_lost() {
                let (client, _) = server(sends_changes(), |n, message| match n {
                    1 => Reply::Lines(vec![changed(), listing(message, &["load_more"])]),
                    _ => Reply::Lines(vec![listing(message, &["search"])]),
                });

                assert_eq!(names(&discover(&client).await), ["search"]);
            }

            #[tokio::test]
            async fn a_wait_skips_the_other_lines_of_a_server_until_its_tools_change() {
                let (client, _) = server(sends_changes(), |n, message| match n {
                    1 => Reply::LinesThenAfter(
                        vec![listing(message, &["load_more"])],
                        Duration::from_millis(100),
                        vec![
                            "a log line that is not JSON".to_string(),
                            json!({ "jsonrpc": "2.0", "method": "notifications/message" })
                                .to_string(),
                            changed(),
                        ],
                    ),
                    _ => Reply::Lines(vec![listing(message, &["search"])]),
                });

                assert_eq!(names(&discover(&client).await), ["search"]);
            }

            #[tokio::test]
            async fn a_server_that_does_not_say_its_tools_change_is_not_made_to_wait() {
                let (client, seen) = server(json!({}), |_, message| {
                    Reply::LinesThenAfter(
                        vec![listing(message, &["load_more"])],
                        Duration::from_millis(100),
                        vec![changed()],
                    )
                });
                let discovery =
                    client.discover_tools_within(Duration::from_secs(30), MAX_TOOLS_SETTLE);

                let tools = tokio::time::timeout(Duration::from_secs(2), discovery)
                    .await
                    .expect("discovery does not wait")
                    .unwrap();

                assert_eq!(names(&tools), ["load_more"]);
                assert_eq!(lists(&seen), 1);
            }

            #[tokio::test]
            async fn the_wait_for_tools_that_keep_changing_ends_at_its_limit() {
                let (client, _) = server(sends_changes(), |_, message| {
                    Reply::LinesThenAfter(
                        vec![listing(message, &["search"])],
                        Duration::from_millis(50),
                        vec![changed()],
                    )
                });
                let discovery = client
                    .discover_tools_within(Duration::from_millis(300), Duration::from_millis(500));

                let tools = tokio::time::timeout(Duration::from_secs(2), discovery)
                    .await
                    .expect("the wait ends at its limit")
                    .unwrap();

                assert_eq!(names(&tools), ["search"]);
            }
        }
    }
}
