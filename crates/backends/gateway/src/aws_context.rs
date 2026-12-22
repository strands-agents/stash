//! The `aws-context` connector: the target's `AgenticRetrieve` tool. Each search
//! is one file, `<date>/<query>.md`: the answer, the summary of each item of the
//! retrieved context, the citations, and what the search sent.
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stash_backend::{
    BackendDirPath, BackendError, CapabilitySet, FileName, FileProjection, Invocation,
    InvokeResult, Invokes, NonBlank, Result, Scored, SearchRequest, Searches, SharedClients,
    Source, TemplateEnvironment, Templates, Timestamp, ToolDescriptor, content_id, day_folder_name,
    project,
};

use crate::target::{McpTarget, decode, text_only};

/// The wait for the answer of `AgenticRetrieve`. The service stops its own
/// search at 100 s, and can take about 20 s more to set up and to send the
/// answer.
const RETRIEVE_WAIT: Duration = Duration::from_secs(120);

pub struct AwsContext {
    target: McpTarget,
    context_graph_id: NonBlank,
}

impl AwsContext {
    fn new(target: McpTarget, context_graph_id: NonBlank) -> Self {
        AwsContext {
            target,
            context_graph_id,
        }
    }
}

stash_backend::source_config! {
    /// The keys of an aws-context source: a Gateway target, and the graph.
    pub struct AwsContextConfig: gateway {
        /// The knowledge graph to search.
        #[schemars(title = "Context graph ID")]
        pub context_graph_id: NonBlank,
    }
}

/// The parts of the response that the file shows. The service sends `null`
/// for a field with no value. The file leaves out `score`, because the
/// service sends 0 for each item.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    answer: Option<String>,
    citations: Option<Value>,
    partial: Option<bool>,
    retrieved_context: Option<Vec<Context>>,
}

/// One item of the retrieved context: a passage, or a node of the graph.
#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "camelCase"))]
struct Context {
    node_id: Option<String>,
    edge_id: Option<String>,
    summary: Option<String>,
    entity_type: Option<String>,
    properties: Option<Value>,
}

/// Whether `item` is a chunk of a knowledge-base document, and not a node or
/// an edge of the graph, or a SQL result. A chunk is a `NODE` with no
/// `properties.nodeType`, and its `nodeId` is a URI, such as `s3://…`.
// shortcut: no field of the response marks a chunk, so these are heuristic
// rules on the entity type and the shape of the id; use one
// `properties.nodeType` check when the service sets a type on chunks.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the next change reads it to pick the chunks")
)]
fn is_kb_chunk(item: &Context) -> bool {
    let typed = item
        .properties
        .as_ref()
        .and_then(|properties| properties.get("nodeType"))
        .is_some_and(|node_type| !node_type.is_null());
    item.entity_type.as_deref() == Some("NODE")
        && !typed
        && item.node_id.as_deref().is_some_and(|id| id.contains("://"))
}

/// The tool that a search calls.
const TOOL: &str = "AgenticRetrieve";

/// The argument that names the agent context, in a search and in each other
/// tool of the target that takes one.
const AGENT_CONTEXT_ID: &str = "agentContextId";

/// What a search sent, and how long the service took to answer.
struct Call<'a> {
    query: &'a str,
    arguments: &'a Value,
    took: Duration,
}

/// One search: the question, its answer, its context, and its citations.
#[derive(Serialize)]
pub struct Answer {
    id: String,
    query: String,
    tool: &'static str,
    /// The arguments of the call as the search sent them, indented.
    request: String,
    /// The time that the service took, in seconds, to one decimal place.
    seconds: String,
    answer: String,
    partial: Option<bool>,
    context: Vec<Context>,
    /// The citations as they came, indented.
    citations: String,
    #[serde(skip)]
    folder: BackendDirPath,
    #[serde(skip)]
    name: FileName,
    found_at: Timestamp,
}

static TEMPLATES: Templates = Templates::new(
    include_str!("../templates/aws-context/body.md.j2"),
    include_str!("../templates/aws-context/preview.j2"),
)
.with_filters(add_filters);

fn add_filters(env: &mut TemplateEnvironment<'static>) {
    env.add_filter("fence", fence);
}

/// `text` in a code fence. A passage is Markdown with its own headings and
/// `---` lines, which would read as parts of the file outside a fence. The
/// fence is longer than each run of backticks in `text`, so `text` cannot
/// close it.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{}\n{fence}", text.trim_end())
}

impl FileProjection for Answer {
    fn templates(&self) -> &'static Templates {
        &TEMPLATES
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn file_name(&self) -> Result<FileName> {
        Ok(self.name.clone())
    }

    fn dir(&self) -> &BackendDirPath {
        &self.folder
    }

    fn created_at(&self) -> Option<Timestamp> {
        Some(self.found_at)
    }
}

impl Source for AwsContext {
    type Config = AwsContextConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().search().invoke();

    async fn init(config: AwsContextConfig, clients: &SharedClients) -> Result<Self> {
        let target = McpTarget::init(&config, clients, TOOL).await?;
        Ok(AwsContext::new(target, config.context_graph_id))
    }

    fn source_description(&self) -> Option<String> {
        // The agent sees only a search, and not the `AgenticRetrieve` tool, so
        // the page says how to write a search and what one search can do. A
        // search sends the agent context id itself; each other tool that takes
        // one gets it from the page.
        let id_tools: Vec<String> = Invokes::tools(self)
            .into_iter()
            .filter(|tool| {
                tool.input_schema
                    .get("properties")
                    .and_then(|keys| keys.get(AGENT_CONTEXT_ID))
                    .is_some()
            })
            .map(|tool| tool.name)
            .collect();
        let context = stash_prompts::context! {
            agent_context_id => self.context_graph_id.as_str(),
            id_tools,
        };
        let guidance = stash_prompts::render(stash_prompts::AWS_CONTEXT_SOURCE, context)
            .inspect_err(|error| tracing::error!("the aws-context page did not render: {error}"))
            .unwrap_or_default();
        // `render` drops the template's last line end; the page keeps it.
        Some(format!(
            "{}\n{guidance}\n",
            self.target.source_description()
        ))
    }
}

/// The search does not send `retrievalConfiguration.maxIterations`, the one
/// limit that `AgenticRetrieve` takes, so the service's own limit
/// applies, and the response is not cut to `request.limit`: the service
/// bounds the context, and its order is not by relevance.
impl Searches for AwsContext {
    async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
        let query = text_only(request)?;
        // shortcut: the tool takes the id of a context graph as `agentContextId`
        // only until the graph is migrated; then `context_graph_id` must hold
        // an agent context id.
        let arguments = json!({
            AGENT_CONTEXT_ID: self.context_graph_id.as_str(),
            "messages": [{ "role": "USER", "content": query }],
        });
        let started = Instant::now();
        let output = self
            .target
            .search(arguments.clone(), Some(RETRIEVE_WAIT))
            .await?;
        let call = Call {
            query,
            arguments: &arguments,
            took: started.elapsed(),
        };
        let answer = answer(&call, decode(&output)?, Timestamp(SystemTime::now()))?;
        Ok(vec![Scored::boxed(Scored {
            item: answer,
            score: None,
        })])
    }
}

/// The file of one response. The same query on the same day has the same
/// file, which a new response replaces. A response with no answer and no
/// context is malformed, because to show it as empty would hide a failure of
/// the service.
fn answer(call: &Call<'_>, payload: Value, found_at: Timestamp) -> Result<Answer> {
    let malformed = |error| BackendError::malformed(format!("aws context result: {error}"));
    let response = Response::deserialize(payload).map_err(malformed)?;
    let answer = response.answer.unwrap_or_default();
    let context = response.retrieved_context.unwrap_or_default();
    if answer.trim().is_empty() && context.is_empty() {
        return Err(BackendError::malformed(
            "aws context result has no answer and no context",
        ));
    }
    let citations = serde_json::to_string_pretty(&response.citations).map_err(malformed)?;
    let request = serde_json::to_string_pretty(call.arguments).map_err(malformed)?;
    let query = call.query;
    let (folder, name) = day_folder_name(found_at, query, "md")?;
    Ok(Answer {
        id: content_id("ctx", &[&folder.to_string(), query]),
        query: query.to_string(),
        tool: TOOL,
        request,
        seconds: format!("{:.1}", call.took.as_secs_f64()),
        answer,
        partial: response.partial,
        context,
        citations,
        folder,
        name,
        found_at,
    })
}

/// The tools of the target besides the search that the agent can call. The
/// connector has more, but their calls are not supported through the Gateway
/// yet, so the mount shows only these.
const SHOWN_TOOLS: [&str; 2] = ["SearchAgentContext", "TraverseAgentContext"];

impl Invokes for AwsContext {
    fn tools(&self) -> Vec<ToolDescriptor> {
        self.target
            .tools()
            .into_iter()
            .filter(|tool| SHOWN_TOOLS.contains(&tool.name.as_str()))
            .collect()
    }

    async fn invoke(&self, call: &Invocation<'_>) -> Result<InvokeResult> {
        Ok(project(
            call,
            &self.target.invoke(call.tool, call.input).await,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::target::tests::{
        refuses_a_folder_and_a_filter, sent_arguments, target, tool_result, tools_list,
    };
    use stash_backend::stub::StubEndpoint;
    use stash_backend::testing::render;
    use stash_backend::{BackendEntry, BackendErrorKind, NamespaceScope};
    use std::num::NonZeroUsize;

    fn found_at() -> Timestamp {
        Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000))
    }

    /// The shape of a live response, with the `null`s that the service sends.
    fn response(answer: &str) -> Value {
        json!({
            "answer": answer,
            "citations": [
                { "startIndex": 0, "endIndex": 10,
                  "references": [{ "nodeId": "glueTable:claims", "edgeId": null }] }
            ],
            "partial": false,
            "retrievedContext": [
                { "nodeId": "glueTable:claims", "edgeId": null, "entityType": "NODE",
                  "properties": null, "score": 0.0,
                  "summary": "--- [AWS::GLUE::TABLE] (id=glueTable:claims) depth=1 ---\nOne row per claim." }
            ]
        })
    }

    /// The answer to `query`, for a call that sent the graph and the query,
    /// and took 35.349 s.
    fn answer_to(query: &str, payload: Value) -> Result<Answer> {
        let arguments = json!({
            "agentContextId": "graph-123",
            "messages": [{ "role": "USER", "content": query }]
        });
        let call = Call {
            query,
            arguments: &arguments,
            took: Duration::from_millis(35_349),
        };
        answer(&call, payload, found_at())
    }

    fn file_of(payload: Value) -> BackendEntry {
        let answer = answer_to("Which table holds report dates?", payload).unwrap();
        render(&answer).unwrap()
    }

    fn body_of(entry: &BackendEntry) -> String {
        String::from_utf8(entry.content.as_ref().unwrap().bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_search_asks_agentic_retrieve_with_the_query_as_one_user_message() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([
                { "name": "t___SearchContextGraph" },
                { "name": "t___AgenticRetrieve" }
            ])),
            tool_result(response("The claims table.")),
        ])
        .await;
        let graph = NonBlank::try_from("graph-123".to_string()).unwrap();
        let source = AwsContext::new(target(&stub, "t", TOOL).await.unwrap(), graph);
        let request = SearchRequest::new("sales tables", NamespaceScope::All, NonZeroUsize::MIN);

        let hits = source.search(&request).await.unwrap();

        assert_eq!(hits.len(), 1, "one file for the search");
        let call = stub.requests().last().unwrap().json();
        assert_eq!(call["params"]["name"], "t___AgenticRetrieve");
        assert_eq!(
            sent_arguments(&stub),
            json!({
                "agentContextId": "graph-123",
                "messages": [{ "role": "USER", "content": "sales tables" }]
            })
        );
        let sent = serde_json::to_string_pretty(&sent_arguments(&stub)).unwrap();
        let body = body_of(&render(hits[0].item.as_ref()).unwrap());
        assert!(
            body.contains(&format!("# Request\n\n```json\n{sent}\n```\n")),
            "the file shows the arguments as sent: {body}"
        );
    }

    #[tokio::test]
    async fn a_search_waits_for_an_answer_that_comes_after_the_clients_timeout() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___AgenticRetrieve" }])),
            tool_result(response("The claims table.")).with_delay(Duration::from_millis(1500)),
        ])
        .await;
        let rest = stash_backend::RestClient::new(
            stub.base_url(),
            stash_backend::Auth::Anonymous,
            Duration::from_secs(1),
        )
        .unwrap();
        let client = stash_backend::McpClient::http(std::sync::Arc::new(rest));
        let graph = NonBlank::try_from("graph-123".to_string()).unwrap();
        let source = AwsContext::new(
            McpTarget::discover(std::sync::Arc::new(client), "t".to_string(), TOOL)
                .await
                .unwrap(),
            graph,
        );
        let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::MIN);

        let hits = source.search(&request).await.unwrap();

        assert_eq!(hits.len(), 1);
        let body = body_of(&render(hits[0].item.as_ref()).unwrap());
        let (_, seconds) = body.split_once("\nseconds: ").unwrap();
        let seconds: f64 = seconds.lines().next().unwrap().parse().unwrap();
        assert!(seconds >= 1.5, "the footer times the call: {seconds}");
    }

    #[test]
    fn the_file_is_the_answer_the_context_the_citations_and_the_request_as_sent() {
        let entry = file_of(response("The claims table."));
        assert_eq!(
            entry.path.to_string(),
            "2026-10-14/which-table-holds-report-dates.md"
        );
        let citations = serde_json::to_string_pretty(&response("")["citations"]).unwrap();
        let request = "{\n  \"agentContextId\": \"graph-123\",\n  \"messages\": [\n    {\n      \
                       \"content\": \"Which table holds report dates?\",\n      \
                       \"role\": \"USER\"\n    }\n  ]\n}";
        assert_eq!(
            body_of(&entry),
            format!(
                "# Agentic answer\n\nThe claims table.\n\n\
                 # Retrieved Context\n\n\
                 ## glueTable:claims\n\n\
                 ```\n--- [AWS::GLUE::TABLE] (id=glueTable:claims) depth=1 ---\nOne row per claim.\n```\n\n\
                 # Citation\n\n```json\n{citations}\n```\n\n\
                 # Request\n\n```json\n{request}\n```\n\n\
                 ---\n\
                 tool: AgenticRetrieve\n\
                 partial: false\n\
                 seconds: 35.3\n\
                 fetched: 2026-10-14T09:30:00Z\n"
            )
        );
    }

    #[test]
    fn the_file_leaves_out_the_score_and_heads_an_item_with_its_node_or_edge_id() {
        let entry = file_of(json!({
            "answer": "Four categories.",
            "retrievedContext": [
                { "nodeId": null, "score": 0.0, "summary": "prodcat count\nInsulin 73" },
                { "nodeId": null, "edgeId": "e1", "entityType": "EDGE", "summary": "joins" }
            ]
        }));
        let body = body_of(&entry);
        assert!(!body.contains("score"), "{body}");
        assert!(
            body.contains("# Retrieved Context\n\n```\nprodcat count\nInsulin 73\n```\n"),
            "{body}"
        );
        assert!(body.contains("\n## e1\n\n```\njoins\n```\n"), "{body}");
        assert!(
            !body.contains("partial:"),
            "the service sent no partial: {body}"
        );
    }

    #[test]
    fn a_passage_stays_inside_its_fence_with_its_headings_and_backticks() {
        let passage = "---\ntitle: Police report\n---\n# REPORT\n\n```sql\nselect 1\n```";
        let entry = file_of(json!({
            "answer": "Yes.",
            "retrievedContext": [{ "nodeId": "s3://kb/report.md", "summary": passage }]
        }));
        let body = body_of(&entry);
        assert!(
            body.contains(&format!("## s3://kb/report.md\n\n````\n{passage}\n````\n")),
            "{body}"
        );
    }

    #[test]
    fn the_same_query_on_the_same_day_is_one_file_that_a_new_answer_replaces() {
        let first = file_of(response("The claims table."));
        let second = file_of(response("The claims_history table."));
        assert_eq!((&first.id, &first.path), (&second.id, &second.path));
        assert_ne!(body_of(&first), body_of(&second));
    }

    #[test]
    fn the_preview_is_the_answer_then_where_its_context_and_citations_are() {
        let entry = file_of(response("The claims table.\n\n- It has report_date."));
        assert_eq!(
            entry.preview.as_deref(),
            Some(
                "The claims table.\n\n- It has report_date.\n\n\
                 The file holds the retrieved context and the citations of this answer. \
                 If the answer leaves out a figure, read the file before you search again."
            )
        );
    }

    #[test]
    fn a_long_answer_is_whole_in_the_preview() {
        let long = format!("{} tail", "word ".repeat(1_000));
        let entry = file_of(response(&format!("\n {long}\n")));
        let preview = entry.preview.unwrap();
        let (answer, _) = preview.split_once("\n\n").unwrap();
        assert_eq!(answer, long);
    }

    #[test]
    fn null_fields_are_read_as_empty() {
        let entry = file_of(json!({
            "answer": "Yes.", "citations": null, "partial": null, "retrievedContext": null
        }));
        assert!(entry.preview.unwrap().starts_with("Yes.\n\n"));

        let no_answer = file_of(json!({ "answer": null, "retrievedContext": [{ "nodeId": "n" }] }));
        assert_eq!(
            no_answer.preview.as_deref(),
            Some("The service gave no answer. The file holds the context that it found.")
        );
    }

    #[test]
    fn a_result_with_no_answer_and_no_context_is_malformed() {
        for payload in [
            json!({ "answer": " ", "retrievedContext": [] }),
            json!({ "answer": null, "retrievedContext": null }),
            json!("an answer that is not an object"),
        ] {
            let error = answer_to("q", payload.clone()).err().unwrap();
            assert_eq!(error.kind, BackendErrorKind::Malformed, "{payload}");
        }
    }

    /// Whether the item `fields` is a chunk, read as the service sends it.
    fn is_chunk(fields: Value) -> bool {
        is_kb_chunk(&serde_json::from_value(fields).unwrap())
    }

    #[test]
    fn a_node_with_a_uri_id_and_no_node_type_is_a_kb_chunk() {
        for id in [
            "s3://kb/2023%20Q2%20AAPL.pdf",
            "https://example.com/guide.html",
        ] {
            for properties in [Value::Null, json!({}), json!({ "nodeType": null })] {
                let item = json!({
                    "nodeId": id, "edgeId": null, "entityType": "NODE",
                    "properties": properties, "score": 0.0, "summary": "Net sales rose 8%."
                });
                assert!(is_chunk(item.clone()), "{item}");
            }
        }
    }

    #[test]
    fn an_item_that_is_not_a_node_is_not_a_kb_chunk() {
        for entity_type in [json!("EDGE"), json!("UNKNOWN_TO_SDK_VERSION"), Value::Null] {
            let item = json!({ "nodeId": "s3://kb/a.md", "entityType": entity_type });
            assert!(!is_chunk(item.clone()), "{item}");
        }
    }

    #[test]
    fn a_node_with_a_node_type_is_a_graph_entity_and_not_a_kb_chunk() {
        let item = json!({
            "nodeId": "s3://kb/a.md", "entityType": "NODE",
            "properties": { "nodeType": { "stringValue": "AWS::CONTEXT::COLUMN" } }
        });
        assert!(!is_chunk(item));
    }

    #[test]
    fn a_node_whose_id_is_not_a_uri_is_not_a_kb_chunk() {
        for id in [
            json!("arn:aws:glue:us-east-1:123456789012:table/sales/orders"),
            json!("snowflakeTable:SALES.ORDERS"),
            json!("glueTable:claims"),
            Value::Null,
        ] {
            let item = json!({ "nodeId": id, "entityType": "NODE", "summary": "(3 rows)" });
            assert!(!is_chunk(item.clone()), "{item}");
        }
    }

    #[tokio::test]
    async fn a_search_with_a_folder_or_a_filter_is_unsupported() {
        let graph = NonBlank::try_from("graph-123".to_string()).unwrap();
        refuses_a_folder_and_a_filter(|target| AwsContext::new(target, graph)).await;
    }

    #[tokio::test]
    async fn the_source_hides_its_search_tool_and_shows_the_files_of_its_other_tools() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___AgenticRetrieve" },
            { "name": "t___SearchAgentContext" }
        ]))])
        .await;
        let source = AwsContext::new(
            target(&stub, "t", TOOL).await.unwrap(),
            NonBlank::try_from("g".to_string()).unwrap(),
        );

        let tools: Vec<String> = source.tools().into_iter().map(|tool| tool.name).collect();

        assert_eq!(tools, ["SearchAgentContext"]);
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);
        let files = stash_backend::AnySource::tools(&mounted);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].schema_file(), "_tools/SearchAgentContext.json");
    }

    #[tokio::test]
    async fn the_mount_shows_only_search_and_traverse_and_refuses_each_other_tool() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___AgenticRetrieve" },
            { "name": "t___SearchAgentContext" },
            { "name": "t___TraverseAgentContext" },
            { "name": "t___ExecuteSql" },
            { "name": "t___ListChangeSets" },
            { "name": "t___PutTrace" }
        ]))])
        .await;
        let source = AwsContext::new(
            target(&stub, "t", TOOL).await.unwrap(),
            NonBlank::try_from("g".to_string()).unwrap(),
        );
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);

        let call = stash_backend::AnySource::invoke(
            &mounted,
            "ExecuteSql",
            &serde_json::json!({}),
            SystemTime::UNIX_EPOCH,
        )
        .await;

        let files: Vec<String> = stash_backend::AnySource::tools(&mounted)
            .iter()
            .map(|tool| tool.schema_file())
            .collect();
        assert_eq!(
            files,
            [
                "_tools/SearchAgentContext.json",
                "_tools/TraverseAgentContext.json"
            ]
        );
        assert_eq!(
            call.err().map(|error| error.kind),
            Some(BackendErrorKind::Unsupported),
            "a tool that the mount does not show is not called"
        );
    }

    #[tokio::test]
    async fn the_page_names_the_agent_context_id_for_each_other_tool_that_takes_it() {
        let schema =
            |keys: serde_json::Value| serde_json::json!({ "type": "object", "properties": keys });
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___AgenticRetrieve", "inputSchema": schema(serde_json::json!({ "agentContextId": {} })) },
            { "name": "t___SearchAgentContext", "inputSchema": schema(serde_json::json!({ "agentContextId": {}, "query": {} })) },
            { "name": "t___TraverseAgentContext", "inputSchema": schema(serde_json::json!({ "agentContextId": {}, "nodeId": {} })) },
            { "name": "t___Fetch", "inputSchema": schema(serde_json::json!({ "url": {} })) }
        ]))])
        .await;
        let source = AwsContext::new(
            target(&stub, "t", TOOL).await.unwrap(),
            NonBlank::try_from("cg-0123".to_string()).unwrap(),
        );

        let page = source.source_description().unwrap();

        assert!(
            page.ends_with(
                "Run a SQL query and give its results: put the SQL in the question, and ask the \
                 source to run it.\n\nIts agent context id is `cg-0123`. Pass it as \
                 `agentContextId` in each call of `SearchAgentContext`, `TraverseAgentContext`.\n"
            ),
            "the id follows the rules, for the tools that take it and not the search: {page}"
        );
    }

    #[tokio::test]
    async fn the_page_says_how_to_write_a_search_and_what_one_search_can_do() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___AgenticRetrieve" }
        ]))])
        .await;
        let source = AwsContext::new(
            target(&stub, "t", TOOL).await.unwrap(),
            NonBlank::try_from("g".to_string()).unwrap(),
        );

        let page = source.source_description().unwrap();

        assert!(
            !page.contains("agent context id"),
            "a target with only the search tool names no id: {page}"
        );
        assert!(
            page.starts_with("Target: t\n\nWrite each search as one complete question"),
            "the guidance is a paragraph of its own: {page}"
        );
        for text in [
            "not as keywords",
            "pass it word for word, and add nothing",
            "When you must produce something yourself, such as a SQL query",
            "Do not shorten the question",
            "the tables and columns that relate to your question",
            "Write a SQL query for your question",
            "Run a SQL query and give its results",
        ] {
            assert!(page.contains(text), "{text:?} in:\n{page}");
        }
    }
}
