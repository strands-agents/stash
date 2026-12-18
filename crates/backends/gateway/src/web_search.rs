//! The `web-search` connector: the target's `WebSearch` tool, and the pages that
//! its results cite, fetched as markdown.
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::json;
use stash_backend::{
    BackendDirPath, CapabilitySet, FileName, FileProjection, Invocation, InvokeResult, Invokes,
    QueryTerms, Result, Scored, SearchRequest, Searches, SharedClients, Source, Templates, Tier,
    Timestamp, ToolDescriptor, content_id, project, tier_of, url_folder_name,
};
use url::Url;

use crate::page_fetcher::PageFetcher;
use crate::target::{McpTarget, decode, text_only};

/// `WebSearch` takes at most 25 results.
const MAX_RESULTS: usize = 25;

pub struct WebSearch {
    target: McpTarget,
    /// `None` when the config turns off `fetch_pages`.
    fetcher: Option<PageFetcher>,
}

impl WebSearch {
    fn new(target: McpTarget, fetcher: Option<PageFetcher>) -> Self {
        WebSearch { target, fetcher }
    }
}

/// One page that a search cited. Its file is the page as markdown when it
/// could be fetched, and else each passage that the search found in it. The
/// preview is of the passages.
#[derive(Serialize)]
pub struct WebResult {
    id: String,
    /// The folder of the page's host.
    #[serde(skip)]
    dir: BackendDirPath,
    /// A slug of the page's path.
    #[serde(skip)]
    name: FileName,
    url: String,
    title: Option<String>,
    passages: Vec<String>,
    published_date: Option<String>,
    page: Option<String>,
    found_at: Timestamp,
    tier: Tier,
    /// The query terms and their IDF over the texts of all results of the
    /// response. A template sees one result at a time, so the kind computes
    /// them once.
    terms: QueryTerms,
}

static TEMPLATES: Templates = Templates::new(
    include_str!("../templates/web-search/body.md.j2"),
    include_str!("../templates/web-search/preview.j2"),
);

impl FileProjection for WebResult {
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
        &self.dir
    }

    fn created_at(&self) -> Option<Timestamp> {
        Some(self.found_at)
    }
}

stash_backend::source_config! {
    /// The keys of a web search source: a Gateway target, and whether to fetch
    /// the pages that its results cite.
    pub struct WebSearchConfig: gateway {
        /// Fetch each page that a result cites, and write the page as markdown
        /// as the result's file. With `false`, or when the fetch fails, a file holds
        /// the passages that the search found.
        #[serde(default = "yes", skip_serializing_if = "is_yes")]
        #[schemars(title = "Fetch pages", extend("default" = true, "x-advanced" = true))]
        pub fetch_pages: bool,
    }
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

impl Source for WebSearch {
    type Config = WebSearchConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().search().invoke();

    async fn init(config: WebSearchConfig, clients: &SharedClients) -> Result<Self> {
        let fetcher = fetcher_of(&config);
        Ok(WebSearch::new(
            McpTarget::init(&config, clients, "WebSearch").await?,
            fetcher,
        ))
    }

    fn source_description(&self) -> Option<String> {
        // The agent sees only a search, and not the `WebSearch` tool, so the
        // page says what a search prints and what the file of each hit holds.
        let context = stash_prompts::context! {
            fetch_pages => self.fetcher.is_some(),
            max_results => MAX_RESULTS,
        };
        let guidance = stash_prompts::render(stash_prompts::WEB_SEARCH_SOURCE, context)
            .inspect_err(|error| tracing::error!("the web-search page did not render: {error}"))
            .unwrap_or_default();
        Some(format!("{}\n{guidance}", self.target.source_description()))
    }
}

/// The page fetcher of a source with `config`, or `None` when its
/// `fetch_pages` is off. A fetcher that cannot be built leaves the source
/// with its passages, and the source still starts.
fn fetcher_of(config: &WebSearchConfig) -> Option<PageFetcher> {
    if !config.fetch_pages {
        return None;
    }
    PageFetcher::new()
        .inspect_err(|error| tracing::warn!("web pages will not be fetched: {error}"))
        .ok()
}

#[derive(Deserialize)]
struct Response {
    results: Vec<Item>,
}

/// A field can be absent or null.
#[derive(Deserialize)]
struct Item {
    url: Option<String>,
    title: Option<String>,
    text: Option<String>,
    #[serde(rename = "publishedDate")]
    published_date: Option<String>,
}

impl Searches for WebSearch {
    async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
        let query = text_only(request)?;
        let limit = request.limit.get().min(MAX_RESULTS);
        let arguments = json!({ "query": query, "maxResults": limit });
        let response: Response = decode(&self.target.search(arguments, None).await?)?;
        let mut results = results(response, query, Timestamp(SystemTime::now()));
        if let Some(fetcher) = &self.fetcher {
            let urls = results.iter().map(|result| result.url.clone()).collect();
            for (result, page) in results.iter_mut().zip(fetcher.fetch_all(urls).await) {
                result.page = page;
            }
        }
        Ok(results
            .into_iter()
            .map(Scored::from)
            .map(Scored::boxed)
            .collect())
    }
}

/// One page that the search cited, with each of its passages.
struct Cited {
    url: String,
    dir: BackendDirPath,
    name: FileName,
    title: Option<String>,
    passages: Vec<String>,
    published_date: Option<String>,
}

/// One result for each page with a URL that names a host, in the order that
/// the search first cited it, with the tier of its rank and the terms of
/// `query`. A page that the search cites twice holds both passages, so the id
/// is of the URL alone.
fn results(response: Response, query: &str, found_at: Timestamp) -> Vec<WebResult> {
    let mut cited: Vec<Cited> = Vec::new();
    for item in response.results {
        let Some(url) = item.url.filter(|url| !url.is_empty()) else {
            continue;
        };
        let Some((dir, name)) = Url::parse(&url)
            .ok()
            .and_then(|parsed| url_folder_name(&parsed).ok())
        else {
            continue;
        };
        let passage = item.text.filter(|text| !text.is_empty());
        if let Some(page) = cited.iter_mut().find(|page| page.url == url) {
            page.passages.extend(passage);
            page.title = page.title.take().or(item.title);
            page.published_date = page.published_date.take().or(item.published_date);
            continue;
        }
        cited.push(Cited {
            url,
            dir,
            name,
            title: item.title,
            passages: passage.into_iter().collect(),
            published_date: item.published_date,
        });
    }
    let k = cited.len();
    let texts: Vec<String> = cited.iter().map(|page| page.passages.join(" ")).collect();
    let corpus: Vec<&str> = texts.iter().map(String::as_str).collect();
    let terms = QueryTerms::new(query, &corpus);
    cited
        .into_iter()
        .enumerate()
        .map(|(rank, page)| WebResult {
            id: content_id("web", &[&page.url]),
            dir: page.dir,
            name: page.name,
            url: page.url,
            title: page.title,
            passages: page.passages,
            published_date: page.published_date,
            page: None,
            found_at,
            tier: tier_of(rank, k),
            terms: terms.clone(),
        })
        .collect()
}

impl Invokes for WebSearch {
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
    use serde_json::Value;
    use stash_backend::stub::{StubEndpoint, StubResponse};
    use stash_backend::testing::render;
    use stash_backend::{BackendErrorKind, NamespaceScope, truncate};
    use std::num::NonZeroUsize;
    use std::time::Duration;

    fn found_at() -> Timestamp {
        Timestamp(SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000))
    }

    fn results_of(payload: Value) -> Vec<WebResult> {
        let response: Response = serde_json::from_value(payload).unwrap();
        results(response, "rust", found_at())
    }

    fn body_of(file: &dyn FileProjection) -> String {
        String::from_utf8(render(file).unwrap().content.unwrap().bytes.to_vec()).unwrap()
    }

    #[test]
    fn a_payload_without_results_is_malformed_not_an_empty_search() {
        let payload = json!({ "content": [{ "type": "text", "text": "{\"id\": \"abc\"}" }] });
        let error = decode::<Response>(&output(payload))
            .err()
            .expect("no results array");
        assert_eq!(error.kind, BackendErrorKind::Malformed);
    }

    #[test]
    fn a_result_becomes_a_file_named_by_its_url_with_its_source_and_publication_date() {
        let results = results_of(json!({
            "id": "abc",
            "results": [
                { "text": "Rust 1.98.0 shipped.", "url": "https://rust-lang.org/r",
                  "title": "Releases", "publishedDate": "2026-08-20" }
            ]
        }));
        let entry = render(&results[0]).unwrap();
        assert_eq!(entry.path.to_string(), "rust-lang.org/r.md");
        assert_eq!(
            String::from_utf8(entry.content.unwrap().bytes.to_vec()).unwrap(),
            "Source: https://rust-lang.org/r\nPublished: 2026-08-20\nFetched: 2026-10-14T09:30:00Z\n\nReleases\n\nRust 1.98.0 shipped.\n"
        );
        assert_eq!(
            entry.preview.as_deref(),
            Some("Releases\nRust 1.98.0 shipped.")
        );
    }

    /// `n` copies of `hit`, each on its own page, so that each is its own
    /// result.
    fn on_their_own_pages(hit: &Value, n: usize) -> Vec<Value> {
        (0..n)
            .map(|page| {
                let mut hit = hit.clone();
                hit["url"] = json!(format!("https://x/{page}"));
                hit
            })
            .collect()
    }

    fn preview_of(results: &[WebResult], rank: usize) -> String {
        render(&results[rank]).unwrap().preview.unwrap()
    }

    #[test]
    fn a_result_previews_its_title_then_the_sentences_that_match_the_query() {
        let filler = "Opening words fill the first sentence of the passage here. ".repeat(4);
        let text = format!(
            "{filler}Rust 1.98.0 shipped with a new borrow checker. {}",
            "Closing words fill the last sentence of the passage here. ".repeat(4)
        );
        let hit = json!({ "text": text, "title": "Releases" });
        let results = results_of(json!({ "results": on_their_own_pages(&hit, 6) }));
        assert_eq!(
            preview_of(&results, 0),
            format!("Releases\n{}", text.trim()),
            "a top result of 1,200 or fewer is whole"
        );
        assert_eq!(
            preview_of(&results, 5),
            "Releases\n… Rust 1.98.0 shipped with a new borrow checker. …",
            "rank 5 of 6 is in the middle tier, and its excerpt holds the match"
        );
    }

    #[test]
    fn a_result_with_no_title_previews_its_url_first() {
        let results =
            results_of(json!({ "results": [ { "text": "Rust.", "url": "https://x/1" } ] }));
        assert_eq!(preview_of(&results, 0), "https://x/1\nRust.");
        assert_eq!(
            body_of(&results[0]),
            "Source: https://x/1\nFetched: 2026-10-14T09:30:00Z\n\nhttps://x/1\n\nRust.\n",
            "the file of the passages starts with the first line of its preview"
        );
    }

    #[test]
    fn the_rarest_query_term_of_all_hits_picks_the_sentence() {
        // Every hit has "crossing", and only the last has "zebra". The two
        // sentences have the same length, and only one fits the low tier, so
        // the IDF over all hits decides which one is shown.
        let zebra =
            "A zebra sentence with the very same number of words as the other one written here.";
        let crossing =
            "A crossing sentence with the very same number of words as the other one written here.";
        let filler = "Filler words fill this sentence of the passage. ".repeat(4);
        let common = json!({ "text": format!("{filler}{crossing}"), "title": "T" });
        let last = format!("{zebra} {filler}{crossing} {filler}");
        let mut hits = on_their_own_pages(&common, 9);
        hits.push(json!({ "text": last, "url": "https://x/z", "title": "T" }));
        let response = serde_json::from_value(json!({ "results": hits })).unwrap();
        let results = results(response, "zebra crossing", found_at());
        assert_eq!(preview_of(&results, 9), format!("T\n{zebra} …"));
    }

    #[test]
    fn each_tier_previews_with_the_budget_of_a_knowledge_base_passage() {
        // One long word is cut to exactly its budget, so each change shows.
        // The three results with no URL are not counted in K: with K = 13,
        // rank 7 would be in the middle tier.
        let text = "x".repeat(2000);
        let hit = json!({ "text": text, "title": "T" });
        let no_url = json!({ "text": text, "url": "", "title": "T" });
        let mut hits = on_their_own_pages(&hit, 10);
        hits.extend(vec![no_url; 3]);
        let results = results_of(json!({ "results": hits }));
        assert_eq!(
            preview_of(&results, 0),
            format!("T\n{}", truncate(&text, 1200))
        );
        assert_eq!(
            preview_of(&results, 5),
            format!("T\n{}", truncate(&text, 150))
        );
        assert_eq!(
            preview_of(&results, 7),
            format!("T\n{}", truncate(&text, 100))
        );
        assert_eq!(
            preview_of(&results, 9),
            format!("T\n{}", truncate(&text, 100))
        );
    }

    #[test]
    fn a_title_with_line_breaks_is_one_preview_line() {
        let results = results_of(json!({ "results": [
            { "text": "Rust.", "url": "https://x/1", "title": "Release\nnotes  for\tRust" }
        ] }));
        assert_eq!(preview_of(&results, 0), "Release notes for Rust\nRust.");
    }

    #[test]
    fn a_result_body_does_not_change_with_its_rank() {
        let hit = json!({ "text": "Rust shipped.", "title": "T" });
        let first = on_their_own_pages(&hit, 10);
        let last: Vec<Value> = first.iter().rev().cloned().collect();
        let first = results_of(json!({ "results": first }));
        let last = results_of(json!({ "results": last }));
        assert_eq!(first[0].url, last[9].url);
        let body = |result: &WebResult| render(result).unwrap().content;
        assert_eq!(body(&first[0]), body(&last[9]));
    }

    #[test]
    fn two_passages_from_one_page_make_one_file_that_holds_both() {
        let url = "https://en.wikipedia.org/wiki/Rust_(programming_language)";
        let results = results_of(json!({
            "results": [
                { "text": "General-purpose programming language.", "url": url, "title": "Rust" },
                { "text": "Memory safety without a garbage collector.", "url": url, "title": "wikipedia.org" },
                { "text": "Another page.", "url": "https://x/2" }
            ]
        }));
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url, url);
        assert_eq!(
            body_of(&results[0]),
            format!(
                "Source: {url}\nFetched: 2026-10-14T09:30:00Z\n\nRust\n\nGeneral-purpose programming language.\n\n\
                 Memory safety without a garbage collector.\n"
            )
        );
    }

    #[test]
    fn two_urls_that_differ_only_in_their_query_are_two_records_with_one_name() {
        let results = results_of(json!({ "results": [
            { "text": "one", "url": "https://x/p?id=1" },
            { "text": "two", "url": "https://x/p?id=2" }
        ] }));

        assert_eq!(results.len(), 2);
        assert_ne!(results[0].id, results[1].id);
        // The index gives the second the id fragment of a collision.
        assert_eq!(
            render(&results[0]).unwrap().path,
            render(&results[1]).unwrap().path
        );
    }

    #[test]
    fn the_same_page_gets_the_same_id_in_each_search_and_release() {
        let one = |text: &str| {
            results_of(json!({ "results": [ { "text": text, "url": "https://x/1" } ] }))
        };
        assert_eq!(one("ok")[0].id, one("another passage")[0].id);
        assert_eq!(one("ok")[0].id, "777947991a2ee74f");
    }

    #[test]
    fn a_source_fetches_pages_unless_its_config_turns_fetch_pages_off() {
        let keys = "gateway_url = \"https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp\"\n\
                    target = \"web\"\n";
        let default: WebSearchConfig = toml::from_str(keys).unwrap();
        assert!(fetcher_of(&default).is_some());
        assert!(!toml::to_string(&default).unwrap().contains("fetch_pages"));

        let off: WebSearchConfig = toml::from_str(&format!("{keys}fetch_pages = false")).unwrap();
        assert!(fetcher_of(&off).is_none());
        assert_eq!(
            toml::from_str::<WebSearchConfig>(&toml::to_string(&off).unwrap()).unwrap(),
            off
        );
    }

    #[tokio::test]
    async fn the_page_says_what_a_search_prints_and_what_the_file_of_a_hit_holds() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([{ "name": "t___WebSearch" }]))]).await;
        let fetching = WebSearch::new(web_target(&stub).await, Some(PageFetcher::new().unwrap()));

        let page = fetching.source_description().unwrap();

        assert!(
            page.starts_with("Target: t\n\nA search prints each hit as its title and an excerpt"),
            "the guidance is a paragraph of its own: {page}"
        );
        for text in [
            "the parts of the search's passages that match your query best",
            "A higher-ranked hit shows a longer excerpt",
            "at <host>/<path>.md under the path of this source",
            "The file starts with the URL of the page and, when the search gives one, its publication date.",
            "The file holds the whole page as markdown, so it can hold much more than the excerpt.",
            "When the page cannot be fetched, the file holds only the passages that the search found.\nRead a file only",
            "Read a file only when the excerpt does not hold the answer",
            "One search gives at most 25 hits.",
        ] {
            assert!(page.contains(text), "{text:?} in:\n{page}");
        }
    }

    #[tokio::test]
    async fn without_fetch_pages_the_page_says_a_file_holds_only_the_passages() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([{ "name": "t___WebSearch" }]))]).await;
        let passages_only = WebSearch::new(web_target(&stub).await, None);

        let page = passages_only.source_description().unwrap();

        assert!(
            page.contains(
                "The file holds the passages that the search found, not the whole page. \
                 The excerpt shows only part of them.\nRead a file only"
            ),
            "{page}"
        );
        assert!(!page.contains("whole page as markdown"), "{page}");
    }

    async fn web_target(stub: &StubEndpoint) -> McpTarget {
        target(stub, "t", "WebSearch").await.unwrap()
    }

    /// A Gateway whose search cites `urls`, each with one passage.
    async fn gateway_citing(urls: &[&str]) -> StubEndpoint {
        let results: Vec<Value> = urls
            .iter()
            .map(|url| json!({ "text": "the passage", "url": url, "title": "Page" }))
            .collect();
        StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___WebSearch" }])),
            tool_result(json!({ "results": results })),
        ])
        .await
    }

    async fn search_bodies(source: &WebSearch) -> Vec<String> {
        let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(5).unwrap());
        let found = source.search(&request).await.unwrap();
        found.iter().map(|hit| body_of(hit.item.as_ref())).collect()
    }

    #[tokio::test]
    async fn a_search_writes_each_cited_page_as_markdown() {
        let page = StubEndpoint::serving(vec![StubResponse {
            content_type: "text/html".into(),
            ..StubResponse::status(200, "<nav>Menu</nav><h2>Notes</h2><p>The whole page.</p>")
        }])
        .await;
        let url = format!("{}/notes", page.base_url().to_owned());
        let gateway = gateway_citing(&[&url, &url]).await;
        let source = WebSearch::new(web_target(&gateway).await, Some(PageFetcher::over_http()));

        let bodies = search_bodies(&source).await;

        assert_eq!(
            bodies,
            [format!(
                "Source: {url}\nFetched: 2026-10-14T09:30:00Z\n\n## Notes\n\nThe whole page."
            )]
        );
        assert_eq!(page.requests().len(), 1, "one page is fetched one time");
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_fetched_leaves_its_passage_in_the_file() {
        let page = StubEndpoint::serving(vec![StubResponse::status(500, "")]).await;
        let url = page.base_url().to_owned();
        let gateway = gateway_citing(&[&url]).await;
        let source = WebSearch::new(web_target(&gateway).await, Some(PageFetcher::over_http()));

        let bodies = search_bodies(&source).await;

        assert_eq!(
            bodies,
            [format!(
                "Source: {url}\nFetched: 2026-10-14T09:30:00Z\n\nPage\n\nthe passage\n"
            )]
        );
    }

    #[test]
    fn a_result_without_a_url_with_a_host_is_dropped() {
        let results = results_of(json!({
            "results": [
                { "text": "no url here" },
                { "text": "null url", "url": null },
                { "text": "not a url", "url": "rust releases" },
                { "text": "no host", "url": "mailto:team@example.com" },
                { "text": null, "url": "https://x/1" }
            ]
        }));
        assert_eq!(results.len(), 1);
        let entry = render(&results[0]).unwrap();
        assert_eq!(entry.path.to_string(), "x/1.md");
    }

    #[tokio::test]
    async fn a_search_calls_web_search_with_the_query_and_at_most_25_results() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___WebSearch" }])),
            tool_result(json!({ "results": [ { "text": "ok", "url": "https://x/1" } ] })),
        ])
        .await;
        let source = WebSearch::new(web_target(&stub).await, None);
        let request = SearchRequest::new(
            "latest rust",
            NamespaceScope::All,
            NonZeroUsize::new(100).unwrap(),
        );

        assert_eq!(source.search(&request).await.unwrap().len(), 1);
        assert_eq!(
            sent_arguments(&stub),
            json!({ "query": "latest rust", "maxResults": 25 })
        );
    }

    #[tokio::test]
    async fn a_search_whose_tool_reports_an_unavailable_target_is_retried_and_succeeds() {
        let unavailable = "Server error: API request failed with status: 503 - {}";
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "t___WebSearch" }])),
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "isError": true, "content": [{ "type": "text", "text": unavailable }] }
            })),
            tool_result(json!({ "results": [ { "text": "ok", "url": "https://x/1" } ] })),
        ])
        .await;
        let source = WebSearch::new(web_target(&stub).await, None);
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);
        let request = SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::new(5).unwrap());

        let found = stash_backend::AnySource::search(&mounted, &request).await;

        assert_eq!(found.unwrap().len(), 1);
        let calls = stub
            .requests()
            .iter()
            .filter(|r| r.json()["method"] == "tools/call")
            .count();
        assert_eq!(calls, 2, "the 503 is transient, so the search ran again");
    }

    #[tokio::test]
    async fn a_search_with_a_folder_or_a_filter_is_unsupported() {
        refuses_a_folder_and_a_filter(|target| WebSearch::new(target, None)).await;
    }

    #[tokio::test]
    async fn the_source_hides_its_search_tool_and_shows_the_files_of_its_other_tools() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___WebSearch" },
            { "name": "t___Fetch" }
        ]))])
        .await;
        let source = WebSearch::new(web_target(&stub).await, None);

        let tools: Vec<String> = source.tools().into_iter().map(|tool| tool.name).collect();

        assert_eq!(tools, ["Fetch"]);
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);
        let files = stash_backend::AnySource::tools(&mounted);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].schema_file(), "_tools/Fetch.json");
    }

    #[tokio::test]
    async fn a_direct_call_of_the_search_tool_is_refused_and_calls_nothing() {
        let stub = StubEndpoint::mcp(vec![tools_list(serde_json::json!([
            { "name": "t___WebSearch" }
        ]))])
        .await;
        let source = WebSearch::new(web_target(&stub).await, None);
        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);

        let error = stash_backend::AnySource::invoke(
            &mounted,
            "WebSearch",
            &serde_json::json!({ "query": "rust" }),
            SystemTime::UNIX_EPOCH,
        )
        .await
        .expect_err("the search tool is not callable");

        assert_eq!(error.kind, BackendErrorKind::Unsupported);
        let methods: Vec<Value> = stub
            .calls()
            .iter()
            .map(|call| call.json()["method"].clone())
            .collect();
        assert_eq!(methods, ["tools/list"]);
    }
}
