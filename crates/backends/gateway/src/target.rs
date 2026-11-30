//! One Gateway target, reached over MCP, and what each Gateway kind shares.

use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use stash_backend::{
    BackendError, GatewayKeys, McpClient, NamespaceScope, Result, SearchRequest, SharedClients,
    ToolDescriptor, ToolOutput,
};

/// A target on a Gateway: the Gateway's tools named `<target>___<tool>`, which
/// the agent calls, and the one tool that the kind calls for each search.
pub struct McpTarget {
    client: Arc<McpClient>,
    /// The tools of the target, named without the `<target>___` prefix.
    tools: Vec<ToolDescriptor>,
    name: String,
    /// The tool that each search calls, named without the prefix.
    search: &'static str,
}

impl McpTarget {
    /// The target of `config`, over the mount's shared client for its endpoint.
    pub async fn init(
        config: &impl GatewayKeys,
        clients: &SharedClients,
        search: &'static str,
    ) -> Result<Self> {
        let endpoint = config
            .endpoint()
            .map_err(|error| BackendError::validation().with_code(error))?;
        let client = clients.mcp(&endpoint, config.protocol_version()).await?;
        McpTarget::discover(client, config.target().to_string(), search).await
    }

    /// Lists the target's tools now, so that a source whose target cannot be
    /// listed, or has no tool for its search, fails to start, and does not
    /// serve an empty tree.
    pub async fn discover(
        client: Arc<McpClient>,
        name: String,
        search: &'static str,
    ) -> Result<Self> {
        let prefix = format!("{name}___");
        let tools: Vec<ToolDescriptor> = client
            .discover_tools()
            .await?
            .into_iter()
            .filter_map(|mut tool| {
                tool.name = tool.name.strip_prefix(&prefix)?.to_string();
                Some(tool)
            })
            .collect();
        if !tools.iter().any(|tool| tool.name == search) {
            return Err(BackendError::unsupported()
                .with_code(format!("the target {name} has no tool named {search}")));
        }
        Ok(McpTarget {
            client,
            tools,
            name,
            search,
        })
    }

    /// Each discovered tool, named without the target prefix, except the tool
    /// of the search: the agent reaches that tool only through a search, which
    /// saves its results as files.
    pub fn tools(&self) -> Vec<ToolDescriptor> {
        self.tools
            .iter()
            .filter(|tool| tool.name != self.search)
            .cloned()
            .collect()
    }

    /// Calls `tool`, named without the prefix, for the agent. The request
    /// gives the server the full name, and its span the short one.
    pub async fn invoke(&self, tool: &str, input: &Value) -> Result<ToolOutput> {
        let name = format!("{}___{tool}", self.name);
        self.client
            .tools_call_once(tool, &name, input.clone())
            .await
    }

    /// Calls the search tool. With a `wait`, its request waits up to `wait`.
    /// An answer that says the tool failed is an error, with the tool's text,
    /// because a search has no folder to show it in.
    pub async fn search(&self, arguments: Value, wait: Option<Duration>) -> Result<ToolOutput> {
        let name = format!("{}___{}", self.name, self.search);
        let output = self
            .client
            .tools_call(self.search, &name, arguments, wait)
            .await?;
        if output.is_error {
            return Err(BackendError::new(output.flagged_kind())
                .with_code(output.first_text().unwrap_or("the tool returned an error")));
        }
        Ok(output)
    }

    pub fn source_description(&self) -> String {
        format!("Target: {}\n", self.name)
    }
}

/// The tool's result as `T`: its structured content, or else the JSON in its
/// first text block.
pub(crate) fn decode<T: DeserializeOwned>(output: &ToolOutput) -> Result<T> {
    let decoded = match (&output.structured_content, output.first_text()) {
        (Some(structured), _) => T::deserialize(structured),
        (None, Some(text)) => serde_json::from_str(text),
        (None, None) => return Err(BackendError::malformed("the tool returned no content")),
    };
    decoded.map_err(|error| BackendError::malformed(format!("the tool's result: {error}")))
}

/// The query of `request`, for a tool that takes only text. A folder below the
/// source root or a filter is `Unsupported`, because the tool cannot apply it.
pub(crate) fn text_only(request: &SearchRequest) -> Result<&str> {
    if request.scope != NamespaceScope::All || !request.filters.is_empty() {
        return Err(BackendError::unsupported()
            .with_code("this source searches by text alone, with no folder or filter"));
    }
    Ok(&request.query)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use stash_backend::stub::{StubEndpoint, StubResponse};
    use stash_backend::{Auth, BackendErrorKind, MetadataFilter, RestClient};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    pub(crate) async fn target(
        stub: &StubEndpoint,
        name: &str,
        search: &'static str,
    ) -> Result<McpTarget> {
        let rest = RestClient::new(stub.base_url(), Auth::Anonymous, Duration::from_secs(5))?;
        let client = McpClient::http(Arc::new(rest));
        McpTarget::discover(Arc::new(client), name.to_string(), search).await
    }

    pub(crate) fn tools_list(tools: Value) -> StubResponse {
        StubResponse::json(json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": tools } }))
    }

    /// A `tools/call` result with `payload` as the JSON of its one text block.
    pub(crate) fn tool_result(payload: Value) -> StubResponse {
        StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 2,
            "result": { "content": [{ "type": "text", "text": payload.to_string() }] }
        }))
    }

    /// The `arguments` of the last `tools/call` to `stub`.
    pub(crate) fn sent_arguments(stub: &StubEndpoint) -> Value {
        let requests = stub.requests();
        let call = requests.last().unwrap().json();
        assert_eq!(call["method"], "tools/call");
        call["params"]["arguments"].clone()
    }

    /// Each search with a folder or a filter is `Unsupported`, and calls no tool.
    pub(crate) async fn refuses_a_folder_and_a_filter<S: stash_backend::Searches>(
        source: impl FnOnce(McpTarget) -> S,
    ) {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([{ "name": "t___Search" }]))]).await;
        let source = source(target(&stub, "t", "Search").await.unwrap());
        let limit = NonZeroUsize::MIN;
        let folder = SearchRequest::new(
            "q",
            NamespaceScope::Subtree(stash_backend::BackendDirPath::root()),
            limit,
        );
        let filtered = SearchRequest::new("q", NamespaceScope::All, limit).with_filters(vec![
            MetadataFilter {
                key: "k".into(),
                op: stash_backend::FilterOp::Equals,
                value: stash_backend::FilterValue::Text("v".into()),
            },
        ]);
        for refused in [folder, filtered] {
            let error = source.search(&refused).await.err().unwrap();
            assert_eq!(error.kind, BackendErrorKind::Unsupported);
        }
        assert_eq!(methods(&stub), ["tools/list"]);
    }

    fn methods(stub: &StubEndpoint) -> Vec<Value> {
        stub.calls()
            .iter()
            .map(|request| request.json()["method"].clone())
            .collect()
    }

    #[tokio::test]
    async fn each_discovered_tool_is_named_without_its_target_prefix() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([
            { "name": "t___Search" },
            { "name": "t___Fetch", "description": "Fetch things" },
            { "name": "other___Fetch" }
        ]))])
        .await;
        let target = target(&stub, "t", "Search").await.unwrap();

        let tools = target.tools();

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Fetch");
        assert_eq!(tools[0].description.as_deref(), Some("Fetch things"));
    }

    #[tokio::test]
    async fn a_target_calls_its_own_tool_by_the_exact_qualified_name() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([
                { "name": "other___Search" },
                { "name": "t-extra___Search" },
                { "name": "t__Search" },
                { "name": "t___SearchExtra" },
                { "name": "t___other___Search" },
                { "name": "t___Search" }
            ])),
            tool_result(json!({})),
        ])
        .await;
        let arguments = json!({ "query": "q", "filter": { "tags": ["a", "b"] } });
        let target = target(&stub, "t", "Search").await.unwrap();

        target.search(arguments.clone(), None).await.unwrap();

        let call = stub.calls()[1].json();
        assert_eq!(
            call["params"],
            json!({ "name": "t___Search", "arguments": arguments })
        );
    }

    #[tokio::test]
    async fn a_search_whose_tool_reports_an_unknown_failure_is_a_terminal_error_with_the_tools_text()
     {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___Search" }])),
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "isError": true, "content": [{ "type": "text", "text": "query too long" }] }
            })),
        ])
        .await;
        let target = target(&stub, "t", "Search").await.unwrap();

        let error = target.search(json!({}), None).await.unwrap_err();

        assert_eq!(error.kind, BackendErrorKind::Other);
        assert!(
            !error.is_transient(),
            "a search that the tool refused is not retried"
        );
        assert_eq!(error.code.as_deref(), Some("query too long"));
    }

    #[tokio::test]
    async fn a_target_invokes_each_of_its_tools_by_its_full_name() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([
                { "name": "t___github/search" },
                { "name": "t___Search" },
                { "name": "other___github/search" }
            ])),
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "content": [{ "type": "text", "text": "found 3" }] }
            })),
        ])
        .await;
        let target = target(&stub, "t", "Search").await.unwrap();

        let output = target
            .invoke("github/search", &json!({ "q": "bug" }))
            .await
            .unwrap();

        assert_eq!(output.content[0].text.as_deref(), Some("found 3"));
        assert_eq!(
            stub.calls()[1].json()["params"],
            json!({ "name": "t___github/search", "arguments": { "q": "bug" } })
        );
    }

    #[tokio::test]
    async fn a_request_is_named_by_its_method_or_by_its_tool_without_the_target_prefix() {
        let (spans, _guard) = stash_backend::spans::capture();
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___Search" }, { "name": "t___Other" }])),
            tool_result(json!({})),
            tool_result(json!({})),
        ])
        .await;
        let target = target(&stub, "t", "Search").await.unwrap();

        target
            .search(json!({}), Some(Duration::from_secs(5)))
            .await
            .unwrap();
        target.invoke("Other", &json!({})).await.unwrap();

        let apis: Vec<String> = spans
            .take_named("request")
            .iter()
            .filter_map(|span| span.inherited("stash.source.operation").map(str::to_owned))
            .collect();
        assert_eq!(
            apis,
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "Search",
                "Other"
            ]
        );
    }

    #[tokio::test]
    async fn a_target_without_the_tool_of_its_search_fails_to_start_and_calls_nothing() {
        for tools in [
            json!([
                { "name": "t___SearchExtra" },
                { "name": "t-other___Search" },
                { "name": "other___Search" }
            ]),
            json!([{ "name": "other___Search" }]),
        ] {
            let stub = StubEndpoint::mcp(vec![tools_list(tools.clone())]).await;

            let Err(error) = target(&stub, "t", "Search").await else {
                panic!("a target without Search started: {tools}");
            };

            assert_eq!(error.kind, BackendErrorKind::Unsupported, "{tools}");
            assert!(
                error
                    .to_string()
                    .contains("the target t has no tool named Search"),
                "the error names the target and its tool: {error}"
            );
            assert_eq!(methods(&stub), ["tools/list"], "{tools}");
        }
    }

    #[tokio::test]
    async fn a_target_lists_only_its_own_tools_once_they_are_known() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([
                {
                    "name": "t___Search",
                    "description": "Find pages.",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "query": { "type": "string", "description": "the words" } },
                        "required": ["query"]
                    }
                },
                { "name": "t___Fetch", "description": "Fetch a page." },
                { "name": "other___Fetch", "description": "unrelated" },
                { "name": "t-extra___Fetch", "description": "a similar target" }
            ])),
            tool_result(json!({})),
        ])
        .await;
        let target = target(&stub, "t", "Search").await.unwrap();

        let listed: Vec<String> = target.tools().into_iter().map(|tool| tool.name).collect();
        assert_eq!(listed, ["Fetch"]);
        assert_eq!(target.source_description(), "Target: t\n");
    }

    pub(crate) fn output(value: Value) -> ToolOutput {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_result_decodes_from_its_structured_content_before_its_text() {
        #[derive(Debug, serde::Deserialize, PartialEq)]
        struct Hits {
            hits: u32,
        }
        let both = output(json!({
            "content": [{ "type": "text", "text": "{\"hits\": 1}" }],
            "structuredContent": { "hits": 2 }
        }));
        assert_eq!(decode::<Hits>(&both).unwrap(), Hits { hits: 2 });
        let text = output(json!({ "content": [{ "type": "text", "text": "{\"hits\": 1}" }] }));
        assert_eq!(decode::<Hits>(&text).unwrap(), Hits { hits: 1 });

        for malformed in [
            json!({ "content": [] }),
            json!({ "content": [{ "type": "text", "text": "Internal error" }] }),
            json!({ "content": [{ "type": "text", "text": "{\"other\": 1}" }] }),
        ] {
            let error = decode::<Hits>(&output(malformed.clone())).unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::Malformed, "{malformed}");
        }
    }

    stash_backend::source_config! {
        struct Project: gateway {
            project: stash_backend::NonBlank,
        }
    }

    #[test]
    fn a_gateway_table_reads_the_shared_keys_and_the_connector_keys() {
        let config: Project = toml::from_str(
            r#"
gateway_url = "https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp"
target = "jira-tool"
protocol_version = "2025-03-26"
project = "PLAT"
"#,
        )
        .unwrap();
        assert_eq!(config.endpoint().unwrap().region(), Some("us-west-2"));
        assert_eq!(&**config.target(), "jira-tool");
        assert_eq!(config.protocol_version(), Some("2025-03-26"));
        assert_eq!(&*config.project, "PLAT");

        let written = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<Project>(&written).unwrap(), config);

        let missing = toml::from_str::<Project>(
            "gateway_url = \"https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp\"\n\
             target = \"jira-tool\"",
        );
        assert!(missing.unwrap_err().to_string().contains("project"));
        let bad_target = toml::from_str::<Project>(
            "gateway_url = \"https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp\"\n\
             target = \"two words\"\nproject = \"PLAT\"",
        );
        assert!(
            bad_target
                .unwrap_err()
                .to_string()
                .contains("one target name")
        );
    }

    #[test]
    fn the_headers_of_a_gateway_table_go_with_its_endpoint() {
        let config: Project = toml::from_str(
            r#"
gateway_url = "https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp"
target = "jira-tool"
project = "PLAT"
headers = { X-ID-Token = { file = "/run/id-token" } }
"#,
        )
        .unwrap();

        let endpoint = config.endpoint().unwrap();
        let names: Vec<&str> = endpoint.headers().iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["x-id-token"]);
        let written = toml::to_string(&config).unwrap();
        assert_eq!(toml::from_str::<Project>(&written).unwrap(), config);
    }
}
