//! The `bedrock-knowledge-bases` connector: the target's `Retrieve` tool, one
//! file for each passage, citing its source document.
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stash_backend::{
    CapabilitySet, FileName, FileProjection, Invocation, InvokeResult, Invokes, QueryTerms, Result,
    Scored, SearchRequest, Searches, SharedClients, Source, Templates, Tier, Timestamp,
    ToolDescriptor, content_id, dated_name, project, tier_of,
};

use crate::target::{McpTarget, decode, text_only};

/// The target names the knowledge base and sets the number of results, so a
/// search sends only its query.
pub struct KnowledgeBase {
    target: McpTarget,
}

impl KnowledgeBase {
    pub fn new(target: McpTarget) -> Self {
        KnowledgeBase { target }
    }
}

/// One passage of one document.
#[derive(Serialize)]
pub struct Passage {
    id: String,
    text: String,
    /// Where the document is, for example `s3://bucket/docs/overview.pdf`.
    /// Empty when the store gives no location.
    source: String,
    found_at: Timestamp,
    tier: Tier,
    /// The query terms and their IDF over all passages of the response. A
    /// template sees one passage at a time, so the kind computes them once.
    terms: QueryTerms,
}

static TEMPLATES: Templates = Templates::new(
    include_str!("../templates/knowledge-base/body.md.j2"),
    include_str!("../templates/knowledge-base/preview.j2"),
);

impl FileProjection for Passage {
    fn templates(&self) -> &'static Templates {
        &TEMPLATES
    }

    fn id(&self) -> &str {
        &self.id
    }

    /// The dated name of the last segment of the document's location:
    /// `<date>__overview-pdf.md` for `…/overview.pdf`.
    fn file_name(&self) -> Result<FileName> {
        let document = self
            .source
            .rsplit(['/', ':'])
            .find(|segment| !segment.is_empty())
            .unwrap_or("passage");
        dated_name(Some(self.found_at), document)
    }

    fn created_at(&self) -> Option<Timestamp> {
        Some(self.found_at)
    }
}

stash_backend::source_config! {
    /// The keys of a knowledge base source: a Gateway target, and no keys of its own.
    pub struct KnowledgeBaseConfig: gateway {}
}

impl Source for KnowledgeBase {
    type Config = KnowledgeBaseConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().search().invoke();

    async fn init(config: KnowledgeBaseConfig, clients: &SharedClients) -> Result<Self> {
        Ok(KnowledgeBase::new(
            McpTarget::init(&config, clients, "Retrieve").await?,
        ))
    }

    fn source_description(&self) -> Option<String> {
        Some(self.target.source_description())
    }
}

#[derive(Deserialize)]
struct Response {
    #[serde(rename = "retrievalResults")]
    results: Vec<Value>,
}

impl Searches for KnowledgeBase {
    async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
        let query = text_only(request)?;
        let arguments = json!({ "retrievalQuery": { "text": query } });
        let response: Response = decode(&self.target.search(arguments, None).await?)?;
        let passages = passages(response, query, Timestamp(SystemTime::now()));
        Ok(passages.into_iter().map(Scored::boxed).collect())
    }
}

/// Each text passage, with its score, the tier of its rank, and the terms of
/// `query`. A chunk with no text (an image, a row) has nothing to read, so it
/// is skipped.
fn passages(response: Response, query: &str, found_at: Timestamp) -> Vec<Scored<Passage>> {
    let chunks: Vec<(String, String, Option<f64>)> = response
        .results
        .iter()
        .filter_map(|result| {
            let text = result.get("content")?.get("text")?.as_str()?.to_string();
            let source = source_uri(result).unwrap_or_default();
            Some((text, source, result.get("score").and_then(Value::as_f64)))
        })
        .collect();
    let k = chunks.len();
    let corpus: Vec<&str> = chunks.iter().map(|(text, _, _)| text.as_str()).collect();
    let terms = QueryTerms::new(query, &corpus);
    chunks
        .into_iter()
        .enumerate()
        .map(|(rank, (text, source, score))| Scored {
            item: Passage {
                id: content_id("kb", &[&source, &text]),
                text,
                source,
                found_at,
                tier: tier_of(rank, k),
                terms: terms.clone(),
            },
            score,
        })
        .collect()
}

/// The document's location: the `uri` or `url` of its `location` (for each
/// data source type, `s3Location.uri`, `webLocation.url`, and others), or else
/// the `x-amz-bedrock-kb-source-uri` metadata.
fn source_uri(result: &Value) -> Option<String> {
    if let Some(location) = result.get("location").and_then(Value::as_object) {
        for value in location.values() {
            if let Some(uri) = value.get("uri").and_then(Value::as_str) {
                return Some(uri.to_string());
            }
            if let Some(url) = value.get("url").and_then(Value::as_str) {
                return Some(url.to_string());
            }
        }
    }
    result
        .get("metadata")
        .and_then(|m| m.get("x-amz-bedrock-kb-source-uri"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

impl Invokes for KnowledgeBase {
    fn tools(&self) -> Vec<ToolDescriptor> {
        self.target.tools()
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
        output, refuses_a_folder_and_a_filter, sent_arguments, target, tool_result, tools_list,
    };
    use stash_backend::stub::StubEndpoint;
    use stash_backend::testing::render;
    use stash_backend::{BackendErrorKind, NamespaceScope, truncate};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    fn passages_of(payload: Value) -> Vec<Scored<Passage>> {
        let found_at = Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000));
        passages(serde_json::from_value(payload).unwrap(), "zebra", found_at)
    }

    #[test]
    fn a_payload_without_retrieval_results_is_malformed_not_an_empty_search() {
        let payload = json!({ "content": [{ "type": "text", "text": "{\"other\": 1}" }] });
        let error = decode::<Response>(&output(payload))
            .err()
            .expect("no results array");
        assert_eq!(error.kind, BackendErrorKind::Malformed);
    }

    #[test]
    fn a_passage_becomes_a_file_named_by_its_document_citing_it_with_its_score() {
        let passages = passages_of(json!({
            "retrievalResults": [ {
                "content": { "type": "TEXT", "text": "AgentCore manages the vector store." },
                "location": { "type": "S3", "s3Location": { "uri": "s3://bucket/docs/overview.pdf" } },
                "score": 0.87
            } ]
        }));
        assert_eq!(passages[0].score, Some(0.87));
        let entry = render(&passages[0].item).unwrap();
        assert_eq!(entry.path.to_string(), "2026-10-14__overview-pdf.md");
        assert_eq!(
            String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap(),
            "AgentCore manages the vector store.\n\nSource: s3://bucket/docs/overview.pdf\n\
             Fetched: 2026-10-14T09:30:00Z\n"
        );
    }

    #[test]
    fn a_passage_previews_the_sentences_that_match_the_query_in_its_budget() {
        let filler = "Opening words fill the first sentence of the chunk here. ".repeat(4);
        let text = format!(
            "{filler}The zebra crossing is where walkers cross the road. {}",
            "Closing words fill the last sentence of the chunk here. ".repeat(4)
        );
        let chunk = json!({ "content": { "text": text } });
        let passages = passages_of(json!({ "retrievalResults": vec![chunk; 6] }));
        let preview = |rank: usize| render(&passages[rank].item).unwrap().preview.unwrap();
        assert_eq!(
            preview(0),
            text.trim(),
            "a top passage of 1,200 or fewer is whole"
        );
        assert_eq!(
            preview(5),
            "… The zebra crossing is where walkers cross the road. …",
            "rank 5 of 6 is in the middle tier, and its excerpt holds the match"
        );
    }

    #[test]
    fn the_rarest_query_term_of_the_response_picks_the_sentence() {
        // Every passage has "crossing", and only the last has "zebra". The two
        // sentences have the same length, and only one fits the low tier, so
        // the IDF over the whole response decides which one is shown.
        let zebra =
            "A zebra sentence with the very same number of words as the other one written here.";
        let crossing =
            "A crossing sentence with the very same number of words as the other one written here.";
        let filler = "Filler words fill this sentence of the passage. ".repeat(4);
        let common = json!({ "content": { "text": format!("{filler}{crossing}") } });
        let last = format!("{zebra} {filler}{crossing} {filler}");
        let mut results = vec![common; 9];
        results.push(json!({ "content": { "text": last } }));
        let found_at = Timestamp(SystemTime::UNIX_EPOCH);
        let response = serde_json::from_value(json!({ "retrievalResults": results })).unwrap();
        let passages = passages(response, "zebra crossing", found_at);
        let preview = render(&passages[9].item).unwrap().preview.unwrap();
        assert_eq!(preview, format!("{zebra} …"));
    }

    #[test]
    fn each_tier_previews_with_the_budget_that_the_docs_give() {
        // One long word is cut to exactly its budget, so each change shows.
        let text = "x".repeat(2000);
        let chunk = json!({ "content": { "text": text } });
        let passages = passages_of(json!({ "retrievalResults": vec![chunk; 10] }));
        let preview = |rank: usize| render(&passages[rank].item).unwrap().preview.unwrap();
        assert_eq!(preview(0), truncate(&text, 1200));
        assert_eq!(preview(5), truncate(&text, 150));
        assert_eq!(preview(9), truncate(&text, 100));
    }

    #[test]
    fn a_passage_body_does_not_change_with_its_rank() {
        let chunk = json!({ "content": { "text": "The zebra crossing is here." },
                            "location": { "s3Location": { "uri": "s3://b/doc.txt" } } });
        let passages = passages_of(json!({ "retrievalResults": vec![chunk; 10] }));
        let body = |rank: usize| render(&passages[rank].item).unwrap().content;
        assert_eq!(body(0), body(9));
    }

    #[test]
    fn passages_of_one_document_have_their_own_ids_in_any_order() {
        let chunk = |text: &str| {
            json!({ "content": { "text": text },
                    "location": { "s3Location": { "uri": "s3://b/doc.txt" } } })
        };
        let forward = passages_of(json!({ "retrievalResults": [chunk("one"), chunk("two")] }));
        let backward = passages_of(json!({ "retrievalResults": [chunk("two"), chunk("one")] }));
        assert_ne!(forward[0].item.id, forward[1].item.id);
        assert_eq!(
            forward[0].item.id, backward[1].item.id,
            "an id is not a position"
        );
    }

    #[test]
    fn a_chunk_with_no_text_is_skipped_and_a_passage_with_no_location_still_renders() {
        let passages = passages_of(json!({
            "retrievalResults": [
                { "content": { "type": "IMAGE" }, "location": { "s3Location": { "uri": "s3://b/i.png" } } },
                { "content": { "type": "TEXT", "text": "readable" }, "location": {} }
            ]
        }));
        assert_eq!(passages.len(), 1);
        let entry = render(&passages[0].item).unwrap();
        assert_eq!(entry.path.to_string(), "2026-10-14__passage.md");
        assert_eq!(
            String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap(),
            "readable\n\nFetched: 2026-10-14T09:30:00Z\n"
        );
    }

    #[tokio::test]
    async fn a_search_calls_retrieve_with_the_query_as_its_retrieval_text() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___Retrieve" }])),
            tool_result(json!({ "retrievalResults": [ { "content": { "text": "a passage" } } ] })),
        ])
        .await;
        let source = KnowledgeBase::new(target(&stub, "t", "Retrieve").await.unwrap());
        let request = SearchRequest::new(
            "vector store",
            NamespaceScope::All,
            NonZeroUsize::new(5).unwrap(),
        );

        assert_eq!(source.search(&request).await.unwrap().len(), 1);
        assert_eq!(
            sent_arguments(&stub),
            json!({ "retrievalQuery": { "text": "vector store" } }),
            "the target sets the number of results"
        );
    }

    #[tokio::test]
    async fn a_search_with_a_folder_or_a_filter_is_unsupported() {
        refuses_a_folder_and_a_filter(KnowledgeBase::new).await;
    }

    #[tokio::test]
    async fn the_source_hides_its_search_tool_and_shows_the_files_of_its_other_tools() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___Retrieve" },
            { "name": "t___Fetch" }
        ]))])
        .await;
        let source = KnowledgeBase::new(target(&stub, "t", "Retrieve").await.unwrap());

        let tools: Vec<String> = source.tools().into_iter().map(|tool| tool.name).collect();

        assert_eq!(tools, ["Fetch"]);
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);
        let files = stash_backend::AnySource::tools(&mounted);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].schema_file(), "_tools/Fetch.json");
    }
}
