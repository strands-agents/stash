use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use stash_backend::testing::{FakeSource, call_file, render};
use stash_backend::{
    AnySource, BackendEntry, BackendError, BackendErrorKind, BackendId, CallFailure, CallFolder,
    Capability, Content, Cursor, HydrationPlan, ListRequest, MemoryEntry, NamespaceScope, Page,
    RecordRole, Scored, SearchRequest, Step, ToolEntry,
};
use stash_path::{BackendDirPath, StashDirPath};

use super::{
    backend_file, files_under, hydrated, hydrated_with, mn, mount, mount_at, mount_under, planned,
    scope, served, top, top_names,
};
use crate::SourceSpec;
use crate::testing::LIMITS;

/// A hydration target over `path`'s subtree, taking at most `cap` records.
fn target(path: &str, cap: Option<usize>) -> ListRequest {
    ListRequest {
        limit: cap.map(|n| NonZeroUsize::new(n).unwrap()),
        ..ListRequest::in_scope(scope(path))
    }
}

#[tokio::test]
async fn a_prefix_groups_sources_and_keeps_configured_empty_directories() {
    let fake = Arc::new(FakeSource::new("memory"));
    let served = served(vec![SourceSpec {
        hydration_plan: HydrationPlan::list_all().with_directories(vec![
            BackendDirPath::parse("actor/alice/facts").unwrap(),
            BackendDirPath::parse("team/runbooks").unwrap(),
        ]),
        ..mount_under(fake, StashDirPath::parse("agentcore-memory").unwrap())
    }])
    .await;

    let names = top_names(&served);
    let facts = served
        .path("agentcore-memory/memory/actor/alice/facts")
        .is_dir();
    let runbooks = served
        .path("agentcore-memory/memory/team/runbooks")
        .is_dir();
    let root = served.mount_roots().next().unwrap().to_string();
    served.stop().await;
    assert_eq!(names, ["agentcore-memory"]);
    assert!(facts, "a configured directory exists with no record in it");
    assert!(runbooks);
    assert_eq!(root, "agentcore-memory/memory");
}

#[tokio::test]
async fn a_list_failure_is_reported_and_the_mount_still_serves() {
    let fake = Arc::new(FakeSource::new("memory").with_file("a.md", "mem-a", b"x"));
    fake.fail_next_lists(1);
    let (projection, failures) = hydrated(vec![mount(fake)]).await;
    assert_eq!(failures.len(), 1, "the list failure is reported");

    let served = projection;
    let root = served.path("memory").is_dir();
    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(root, "the mount still exists");
    assert!(files.is_empty(), "just empty");
}

#[tokio::test]
async fn hydration_lists_only_the_configured_namespaces() {
    // A memory that holds more than the operator asked for must not spill the
    // rest into the mount.
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/notes.md", "mem-alice", b"a")
            .with_file("strategy/plan.md", "mem-strategy", b"s")
            .with_file("actor/bob/secret.md", "mem-bob", b"b"),
    );
    let (projection, report) = hydrated(vec![planned(
        fake.clone(),
        HydrationPlan::default()
            .with_listings(vec![target("actor/alice", None), target("strategy", None)]),
    )])
    .await;
    assert!(report.is_empty());

    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(
        files,
        ["actor/alice/notes.md", "strategy/plan.md"],
        "bob's namespace was never configured"
    );
    assert_eq!(fake.list_calls(), 2, "one listing per namespace");
}

#[tokio::test]
async fn a_planned_listing_sends_its_filters_to_the_source() {
    let fake = Arc::new(FakeSource::new("memory").with_file("actor/alice/1.md", "mem-1", b"a"));
    let window = stash_backend::MetadataFilter {
        key: "k".into(),
        op: stash_backend::FilterOp::Equals,
        value: stash_backend::FilterValue::Text("v".into()),
    };
    let listing = target("actor/alice", None).with_filters(vec![window.clone()]);
    let (_, report) = hydrated(vec![planned(
        fake.clone(),
        HydrationPlan::default().with_listings(vec![listing]),
    )])
    .await;
    assert!(report.is_empty());

    assert_eq!(fake.last_filters(), [window]);
}

#[tokio::test]
async fn a_namespace_cap_bounds_what_it_contributes() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/1.md", "mem-1", b"a")
            .with_file("actor/alice/2.md", "mem-2", b"b")
            .with_file("actor/alice/3.md", "mem-3", b"c")
            .paged(1),
    );
    let served = served(vec![planned(
        fake.clone(),
        HydrationPlan::default().with_listings(vec![target("actor/alice", Some(2))]),
    )])
    .await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(
        files,
        ["actor/alice/1.md", "actor/alice/2.md"],
        "the cap counts records across the namespace, not per page"
    );
    assert_eq!(
        fake.list_calls(),
        2,
        "and the drain stops asking once it is met"
    );
}

#[tokio::test]
async fn overlapping_namespaces_contribute_each_record_once() {
    // `/a/*` and `/a/b/*` both select the deeper records. The outer scope
    // alone covers them, so the inner one must change neither the paths nor
    // their count.
    let fixture = || {
        Arc::new(
            FakeSource::new("memory")
                .with_file("actor/alice/notes.md", "mem-1", b"a")
                .with_file("actor/alice/facts/budget.md", "mem-2", b"b"),
        )
    };
    let written = async |targets: Vec<ListRequest>| {
        let (projection, report) = hydrated(vec![planned(
            fixture(),
            HydrationPlan::default().with_listings(targets),
        )])
        .await;
        assert!(report.is_empty());
        let paths = projection.stats().await.sources[0].files.files;
        let served = projection;
        let files = files_under(&served, "memory");
        served.stop().await;
        (files, paths)
    };

    let (outer_files, outer_paths) = written(vec![target("actor/alice", None)]).await;
    let (both_files, both_paths) = written(vec![
        target("actor/alice", None),
        target("actor/alice/facts", None),
    ])
    .await;

    assert_eq!(
        outer_files,
        ["actor/alice/facts/budget.md", "actor/alice/notes.md"]
    );
    assert_eq!(both_files, outer_files);
    assert_eq!(both_paths, outer_paths, "no record was placed twice");
}

#[tokio::test]
async fn one_failing_namespace_does_not_cost_the_others() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/notes.md", "mem-alice", b"a")
            .with_file("strategy/plan.md", "mem-strategy", b"s"),
    );
    // The first namespace fails to list. The second still lands.
    fake.fail_next_lists(1);
    let (projection, failures) = hydrated(vec![planned(
        fake,
        HydrationPlan::default()
            .with_listings(vec![target("actor/alice", None), target("strategy", None)]),
    )])
    .await;

    assert_eq!(failures.len(), 1, "the failing namespace is reported");
    assert_eq!(failures[0].mount, mn("memory"));
    assert!(matches!(failures[0].step, Step::List(_)));
    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(
        files,
        ["strategy/plan.md"],
        "a partial tree beats an empty one"
    );
}

#[tokio::test]
async fn hydration_combines_listed_records_with_configured_search_hits() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/listed.md", "mem-listed", b"listed")
            .with_file("actor/alice/searched.md", "mem-searched", b"searched"),
    );
    let query = SearchRequest::new("deployment context", scope("actor/alice"), top(2));
    let (projection, report) = hydrated(vec![planned(
        fake.clone(),
        HydrationPlan::default()
            .with_listings(vec![target("actor/alice", Some(1))])
            .with_searches(vec![query]),
    )])
    .await;

    assert!(report.is_empty());
    assert_eq!(fake.list_calls(), 1, "the namespace is still listed");
    assert_eq!(fake.search_calls(), 1, "the configured query also runs");
    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(
        files,
        ["actor/alice/listed.md", "actor/alice/searched.md"],
        "search supplements the capped listing"
    );
}

#[tokio::test]
async fn an_explicitly_empty_list_plan_can_hydrate_from_search_only() {
    let fake = Arc::new(FakeSource::new("memory").with_file(
        "actor/alice/searched.md",
        "mem-searched",
        b"searched",
    ));
    let (projection, report) = hydrated(vec![planned(
        fake.clone(),
        HydrationPlan::default().with_searches(vec![SearchRequest::new(
            "deployment context",
            scope("actor/alice"),
            top(1),
        )]),
    )])
    .await;

    assert!(report.is_empty());
    assert_eq!(
        fake.list_calls(),
        0,
        "an explicit empty plan must not widen into a blind listing"
    );
    assert_eq!(fake.search_calls(), 1);
    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(files, ["actor/alice/searched.md"]);
}

#[tokio::test]
async fn a_failing_hydration_search_keeps_the_listed_tree() {
    struct FailingSearch(FakeSource);

    #[async_trait]
    impl AnySource for FailingSearch {
        fn can(&self, capability: Capability) -> bool {
            self.0.can(capability)
        }

        async fn list(&self, req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            self.0.list(req).await
        }

        async fn get(&self, id: &BackendId) -> stash_backend::Result<Content> {
            self.0.get(id).await
        }

        async fn search(
            &self,
            _request: &SearchRequest,
        ) -> stash_backend::Result<Vec<Scored<BackendEntry>>> {
            Err(BackendError::throttled())
        }
    }

    let backend = Arc::new(FailingSearch(FakeSource::new("memory").with_file(
        "listed.md",
        "mem-listed",
        b"listed",
    )));
    let (projection, failures) = hydrated(vec![SourceSpec::new(
        mn("memory"),
        backend,
        HydrationPlan::list_all().with_searches(vec![SearchRequest::new(
            "deployment context",
            NamespaceScope::All,
            top(2),
        )]),
    )])
    .await;

    assert_eq!(failures.len(), 1, "the search failure is reported");
    assert_eq!(failures[0].mount, mn("memory"));
    assert!(matches!(failures[0].step, Step::Search(_)));
    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(
        files,
        ["listed.md"],
        "a search failure does not discard successfully listed records"
    );
}

#[tokio::test]
async fn hydration_drains_every_page_of_a_paged_listing() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b")
            .with_file("c.md", "mem-c", b"c")
            .with_file("d.md", "mem-d", b"d")
            .with_file("e.md", "mem-e", b"e")
            .paged(2),
    );
    let served = served(vec![mount(fake.clone())]).await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(files, ["a.md", "b.md", "c.md", "d.md", "e.md"]);
    assert_eq!(fake.list_calls(), 3, "5 entries at 2 per page");
}

#[tokio::test]
async fn a_source_whose_cursor_never_advances_does_not_hang_the_mount() {
    // `list_all_pages` owns the drain loop, so it must notice a source that
    // reissues a cursor, or it spins forever.
    struct StuckCursor;

    #[async_trait]
    impl AnySource for StuckCursor {
        fn can(&self, capability: Capability) -> bool {
            matches!(capability, Capability::List | Capability::Get)
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            // Always the same token, never `None`.
            Ok(Page::last(Vec::new()).with_next(Cursor::new("stuck")))
        }

        async fn get(&self, _id: &BackendId) -> stash_backend::Result<Content> {
            Err(BackendError::not_found())
        }
    }

    // The listing ends, and the report names the error.
    let (projection, failures) =
        hydrated(vec![mount_at(mn("memory"), Arc::new(StuckCursor))]).await;
    assert_eq!(failures.len(), 1, "the stuck listing is reported");
    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(files.is_empty());
}

#[tokio::test]
async fn content_that_came_with_the_listing_is_not_fetched_again() {
    let fake = Arc::new(FakeSource::new("memory").with_inline_content().with_file(
        "notes.md",
        "mem-1",
        b"hello world",
    ));
    let served = served(vec![mount(fake.clone())]).await;

    let notes = served.read("memory/notes.md");
    served.stop().await;
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(fake.get_calls(), 0, "the listing already had the bytes");
}

#[tokio::test]
async fn a_listing_that_omits_content_still_fetches() {
    // `content: None` means that the listing left the content out, so the
    // projection fetches it.
    let fake = Arc::new(FakeSource::new("memory").with_file("notes.md", "mem-1", b"hello world"));
    let served = served(vec![mount(fake.clone())]).await;

    let notes = served.read("memory/notes.md");
    served.stop().await;
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(fake.get_calls(), 1);
}

#[tokio::test]
async fn a_record_listed_with_no_content_is_skipped_and_its_source_is_not_asked_to_get_it() {
    // Lists without content, as the fake does, but declares no `Get`.
    struct ListOnly {
        inner: FakeSource,
        gets: std::sync::atomic::AtomicU32,
    }

    #[async_trait]
    impl AnySource for ListOnly {
        fn can(&self, capability: Capability) -> bool {
            capability == Capability::List
        }

        async fn list(&self, request: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            self.inner.list(request).await
        }

        async fn get(&self, id: &BackendId) -> stash_backend::Result<Content> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(id).await
        }
    }

    let inner = FakeSource::new("memory").with_file("notes.md", "mem-1", b"hello world");
    let root = inner.root();
    let source = Arc::new(ListOnly {
        inner,
        gets: std::sync::atomic::AtomicU32::new(0),
    });
    let served = served(vec![SourceSpec::new(
        root,
        source.clone(),
        HydrationPlan::list_all(),
    )])
    .await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(
        files.is_empty(),
        "a record with no bytes has no file: {files:?}"
    );
    assert_eq!(
        source.gets.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a source that cannot get is not asked to"
    );
}

#[tokio::test]
async fn a_listed_record_whose_fetch_fails_is_skipped_and_the_rest_serve() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b"),
    );
    fake.fail_next_gets(1);
    let served = served(vec![mount(fake)]).await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(files, ["b.md"], "the record with no bytes has no file");
}

#[tokio::test]
async fn the_bytes_of_each_record_count_in_the_status() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_inline_content()
            .with_file("notes.md", "mem-1", b"hello world")
            .with_file("sub/deep.md", "mem-deep", b"deep bytes"),
    );
    let (projection, _) = hydrated(vec![mount(fake)]).await;

    assert_eq!(
        projection.stats().await.cache_bytes,
        b"hello world".len() + b"deep bytes".len()
    );
}

#[tokio::test]
async fn a_record_larger_than_the_budget_is_not_written() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_inline_content()
            .with_file("notes.md", "mem-1", b"body"),
    );
    let limits = crate::Limits {
        max_bytes: 0,
        ..LIMITS
    };
    let (projection, _) = hydrated_with(vec![mount(fake)], limits).await;
    assert_eq!(projection.stats().await.cache_bytes, 0);

    let served = projection;
    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(files.is_empty(), "{files:?}");
}

#[tokio::test]
async fn a_source_file_path_makes_its_directories() {
    struct PathSource;

    #[async_trait]
    impl AnySource for PathSource {
        fn can(&self, capability: Capability) -> bool {
            matches!(capability, Capability::List | Capability::Get)
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            Ok(Page::last(vec![BackendEntry::new(
                "mem-abc",
                backend_file("actor/alice/record.md"),
            )]))
        }

        async fn get(&self, _id: &BackendId) -> stash_backend::Result<Content> {
            Ok(Content::new(&b"body"[..]))
        }
    }

    let served = served(vec![mount_at(mn("memory"), Arc::new(PathSource))]).await;

    let record = served.read("memory/actor/alice/record.md");
    served.stop().await;
    assert_eq!(record.as_deref(), Some(&b"body"[..]));
}

#[tokio::test]
async fn colliding_names_keep_both_records_and_the_oldest_takes_the_path() {
    struct CollidingRecords;

    #[async_trait]
    impl AnySource for CollidingRecords {
        fn can(&self, capability: Capability) -> bool {
            matches!(capability, Capability::List | Capability::Get)
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            let entry = |id: &'static str| {
                let fallback = format!("facts/2026-05-20__same-content__{id:.8}.md");
                let mut entry =
                    BackendEntry::new(id, backend_file("facts/2026-05-20__same-content.md"))
                        .with_disambiguated_path(backend_file(&fallback))
                        .with_content(Content::new(id.as_bytes()));
                entry.created_at =
                    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_779_235_200));
                entry
            };
            // Listed newest id first: the order of a listing does not decide.
            Ok(Page::last(vec![
                entry("mem-bbb22222"),
                entry("mem-aaa11111"),
            ]))
        }

        async fn get(&self, id: &BackendId) -> stash_backend::Result<Content> {
            Ok(Content::new(id.as_bytes()))
        }
    }

    let served = served(vec![mount_at(mn("memory"), Arc::new(CollidingRecords))]).await;

    let base = served.read("memory/facts/2026-05-20__same-content.md");
    let other = served.read("memory/facts/2026-05-20__same-content__mem-bbb2.md");
    served.stop().await;
    assert_eq!(base.as_deref(), Some(&b"mem-aaa11111"[..]));
    assert_eq!(other.as_deref(), Some(&b"mem-bbb22222"[..]));
}

#[tokio::test]
async fn three_records_with_one_title_each_get_a_file() {
    struct OneTitle;

    #[async_trait]
    impl AnySource for OneTitle {
        fn can(&self, capability: Capability) -> bool {
            matches!(capability, Capability::List)
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            // Each two of these ids start with the same eight characters.
            let records = ["record-1", "record-10", "record-100"].map(|id| MemoryEntry {
                id: id.to_owned(),
                text: "Deploys freeze on Fridays".to_owned(),
                ..MemoryEntry::default()
            });
            records
                .iter()
                .map(|record| render(record))
                .collect::<stash_backend::Result<_>>()
                .map(Page::last)
        }
    }

    let (served, report) = hydrated(vec![mount_at(mn("memory"), Arc::new(OneTitle))]).await;
    let files = files_under(&served, "memory");
    served.stop().await;

    assert_eq!(files.len(), 3, "{files:?}");
    assert!(report.is_empty(), "{report:?}");
}

#[tokio::test]
async fn source_ids_are_not_read_as_path_names() {
    struct OpaqueIds;

    #[async_trait]
    impl AnySource for OpaqueIds {
        fn can(&self, capability: Capability) -> bool {
            matches!(capability, Capability::List | Capability::Get)
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            Ok(Page::last(vec![
                BackendEntry::new("bad/id", backend_file("bad.md")),
                BackendEntry::new("good", backend_file("good.md")),
            ]))
        }

        async fn get(&self, _id: &BackendId) -> stash_backend::Result<Content> {
            Ok(Content::new(&b"body"[..]))
        }
    }

    let served = served(vec![mount_at(mn("memory"), Arc::new(OpaqueIds))]).await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(files, ["bad.md", "good.md"]);
}

/// A source with one tool, `graph`. The folder of each call is named by the
/// time of the call, as `tool_result::project` names it.
struct Tooled {
    tools: Vec<ToolEntry>,
    calls: std::sync::atomic::AtomicU32,
    /// What each call gives: a folder with `is_error`, or no answer at all.
    outcome: Outcome,
}

#[derive(Clone, Copy)]
enum Outcome {
    Answered {
        is_error: bool,
    },
    NoAnswer,
    /// A folder in the kind's own layout, outside `_tools_results/`.
    LaidOut,
}

impl Tooled {
    fn new(read_only: bool) -> Self {
        Tooled::giving(read_only, Outcome::Answered { is_error: false })
    }

    fn giving(read_only: bool, outcome: Outcome) -> Self {
        Tooled {
            tools: vec![ToolEntry {
                name: "graph".to_string(),
                description: None,
                arguments: String::new(),
                stem: "graph".to_string(),
                schema: Vec::new(),
                read_only,
            }],
            calls: std::sync::atomic::AtomicU32::new(0),
            outcome,
        }
    }

    fn calls(&self) -> u32 {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl AnySource for Tooled {
    fn can(&self, capability: Capability) -> bool {
        capability == Capability::Invoke
    }

    fn tools(&self) -> &[ToolEntry] {
        &self.tools
    }

    async fn invoke(
        &self,
        _tool: &str,
        _input: &serde_json::Value,
        _at: SystemTime,
    ) -> stash_backend::Result<CallFolder> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let is_error = match self.outcome {
            Outcome::Answered { is_error } => is_error,
            Outcome::NoAnswer => return Err(BackendError::unavailable()),
            Outcome::LaidOut => return Ok(laid_out()),
        };
        let dir = format!("_tools_results/graph/2026110{call}T000000000Z-abcd1234");
        Ok(CallFolder {
            records: vec![call_file(
                &format!("{dir}/content/1.txt"),
                b"nodes",
                RecordRole::Content,
            )],
            summary: "nodes".to_string(),
            failure: is_error.then_some(CallFailure::Flagged(BackendErrorKind::Other)),
        })
    }
}

/// A graph laid out as an overview and one file for each node.
fn laid_out() -> CallFolder {
    let file = |path: &str| call_file(path, path.as_bytes(), RecordRole::Content);
    CallFolder {
        records: vec![
            file("graph/_graph.md"),
            file("graph/nodes/glueTable/claims.md"),
        ],
        summary: "2 nodes".to_string(),
        failure: None,
    }
}

fn calling_graph(source: Arc<Tooled>) -> SourceSpec {
    SourceSpec::new(
        mn("web"),
        source,
        HydrationPlan::default().with_invoke("graph", serde_json::json!({ "max": 200 })),
    )
}

#[tokio::test]
async fn a_planned_tool_call_writes_one_call_folder_at_each_start() {
    let source = Arc::new(Tooled::new(true));

    let mut runs = Vec::new();
    for _ in 0..2 {
        let (served, report) = hydrated(vec![calling_graph(source.clone())]).await;
        runs.push((files_under(&served, "web"), report.is_empty()));
        served.stop().await;
    }

    assert_eq!(source.calls(), 2, "each start calls the tool once");
    let folders = [
        "_tools_results/graph/20261100T000000000Z-abcd1234/content/1.txt",
        "_tools_results/graph/20261101T000000000Z-abcd1234/content/1.txt",
    ];
    for ((files, clean), folder) in runs.into_iter().zip(folders) {
        assert_eq!(files, [folder], "a start keeps no folder of the last start");
        assert!(clean);
    }
}

#[tokio::test]
async fn a_planned_call_of_a_tool_that_is_not_read_only_is_reported_and_not_made() {
    let source = Arc::new(Tooled::new(false));

    let (served, report) = hydrated(vec![calling_graph(source.clone())]).await;
    let files = files_under(&served, "web");
    served.stop().await;

    assert_eq!(source.calls(), 0);
    assert!(files.is_empty(), "{files:?}");
    let tools: Vec<_> = report
        .iter()
        .map(|issue| match &issue.step {
            Step::Invoke { tool, .. } => tool.as_str(),
            other => panic!("not a tool call: {other:?}"),
        })
        .collect();
    assert_eq!(tools, ["graph"]);
}

#[tokio::test]
async fn a_planned_call_that_fails_is_reported_and_keeps_its_folder_when_it_has_one() {
    let failures = [
        (Outcome::Answered { is_error: true }, 1),
        (Outcome::NoAnswer, 0),
    ];
    for (outcome, files_kept) in failures {
        let source = Arc::new(Tooled::giving(true, outcome));

        let (served, report) = hydrated(vec![calling_graph(source.clone())]).await;
        let files = files_under(&served, "web");
        served.stop().await;

        assert_eq!(files.len(), files_kept, "{files:?}");
        let tools: Vec<_> = report
            .iter()
            .map(|issue| match &issue.step {
                Step::Invoke { tool, .. } => tool.as_str(),
                other => panic!("not a tool call: {other:?}"),
            })
            .collect();
        assert_eq!(tools, ["graph"]);
    }
}

#[tokio::test]
async fn a_tool_result_in_the_kinds_own_layout_is_placed_where_the_kind_puts_it() {
    let source = Arc::new(Tooled::giving(true, Outcome::LaidOut));
    let (served, report) = hydrated(vec![calling_graph(source)]).await;
    let planned = files_under(&served, "web");

    let mut again = laid_out();
    again.records[1] = call_file(
        "graph/nodes/glueTable/claims.md",
        b"newer",
        RecordRole::Content,
    );
    again.records.push(call_file(
        "graph/nodes/glueTable/payments.md",
        b"payments",
        RecordRole::Content,
    ));
    let placed = served.write_call_result(&mn("web"), again).await.unwrap();
    let called = files_under(&served, "web");
    let node = served.read("web/graph/nodes/glueTable/claims.md");
    served.stop().await;

    assert!(report.is_empty());
    assert_eq!(
        planned,
        ["graph/_graph.md", "graph/nodes/glueTable/claims.md"]
    );
    assert_eq!(
        placed.len(),
        3,
        "a call again replaces its own files: {placed:?}"
    );
    assert_eq!(
        called,
        [
            "graph/_graph.md",
            "graph/nodes/glueTable/claims.md",
            "graph/nodes/glueTable/payments.md"
        ]
    );
    assert_eq!(
        node.as_deref(),
        Some(&b"newer"[..]),
        "the newer result is the one that the agent reads"
    );
}

/// A source whose listing and search return records that want the same path,
/// and whose search also returns a hit with no content. It counts each `get`.
#[derive(Default)]
struct ListedAndSearched {
    gets: std::sync::atomic::AtomicU32,
}

impl ListedAndSearched {
    const DAY: Duration = Duration::from_secs(86_400);

    fn record(id: &str, bytes: Option<&str>, days: u32) -> BackendEntry {
        let mut entry = BackendEntry::new(id, backend_file("facts/same.md"))
            .with_disambiguated_path(backend_file(&format!("facts/same__{id}.md")));
        entry.content = bytes.map(|bytes| Content::new(bytes.as_bytes()));
        entry.created_at = Some(SystemTime::UNIX_EPOCH + Self::DAY * days);
        entry
    }

    fn plan() -> HydrationPlan {
        HydrationPlan::list_all().with_searches(vec![SearchRequest::new(
            "anything",
            NamespaceScope::All,
            top(5),
        )])
    }
}

#[async_trait]
impl AnySource for ListedAndSearched {
    fn can(&self, capability: Capability) -> bool {
        matches!(
            capability,
            Capability::List | Capability::Search | Capability::Get
        )
    }

    async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
        Ok(Page::last(vec![Self::record("mem-new", Some("listed"), 2)]))
    }

    async fn get(&self, id: &BackendId) -> stash_backend::Result<Content> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Content::new(id.as_bytes()))
    }

    async fn search(
        &self,
        _request: &SearchRequest,
    ) -> stash_backend::Result<Vec<Scored<BackendEntry>>> {
        let bare = BackendEntry::new("mem-bare", backend_file("facts/bare.md"));
        Ok([Self::record("mem-old", Some("searched"), 1), bare]
            .into_iter()
            .map(|item| Scored { item, score: None })
            .collect())
    }
}

#[tokio::test]
async fn the_oldest_record_takes_a_path_that_a_listing_and_a_search_both_want() {
    let source = Arc::new(ListedAndSearched::default());
    let (served, report) = hydrated(vec![SourceSpec::new(
        mn("memory"),
        source,
        ListedAndSearched::plan(),
    )])
    .await;

    let same = served.read("memory/facts/same.md");
    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(report.is_empty(), "{report:?}");
    assert_eq!(
        same.as_deref(),
        Some(&b"searched"[..]),
        "the older search hit takes the path, though the listing ran first"
    );
    assert!(
        files.contains(&"facts/same__mem-new.md".to_string()),
        "{files:?}"
    );
}

#[tokio::test]
async fn a_search_hit_with_no_content_is_skipped_and_not_fetched() {
    let source = Arc::new(ListedAndSearched::default());
    let (served, _) = hydrated(vec![SourceSpec::new(
        mn("memory"),
        source.clone(),
        ListedAndSearched::plan(),
    )])
    .await;

    let files = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(source.gets.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!files.contains(&"facts/bare.md".to_string()), "{files:?}");
}

#[tokio::test]
async fn a_record_that_a_hydration_search_found_holds_its_keywords_and_a_listed_one_none() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/searched.md", "mem-searched", b"searched")
            .with_file("listed.md", "mem-listed", b"listed"),
    );
    let (projection, _) = hydrated(vec![planned(
        fake,
        HydrationPlan::list_all().with_searches(vec![SearchRequest::new(
            "What health conditions does the user have?",
            scope("actor/alice"),
            top(1),
        )]),
    )])
    .await;

    let words: Vec<(String, Vec<String>)> = {
        let files = projection.files.lock().await;
        let index = files.as_ref().unwrap();
        let mut words: Vec<_> = index
            .recent()
            .map(|recent| {
                let words = recent.words.iter().map(|w| w.to_string()).collect();
                (recent.path.to_string(), words)
            })
            .collect();
        words.sort();
        words
    };
    projection.stop().await;
    assert_eq!(
        words,
        [
            (
                "memory/actor/alice/searched.md".to_string(),
                vec!["health".to_string(), "conditions".to_string()]
            ),
            ("memory/listed.md".to_string(), Vec::new()),
        ]
    );
}

#[tokio::test]
async fn a_record_that_two_hydration_searches_found_holds_the_words_of_both() {
    let fake = Arc::new(FakeSource::new("memory").with_file(
        "actor/alice/searched.md",
        "mem-searched",
        b"searched",
    ));
    let (projection, _) = hydrated(vec![planned(
        fake,
        HydrationPlan::default().with_searches(vec![
            SearchRequest::new("strong preferences", scope("actor/alice"), top(1)),
            SearchRequest::new("health allergies", scope("actor/alice"), top(1)),
        ]),
    )])
    .await;

    let words: Vec<String> = {
        let files = projection.files.lock().await;
        let index = files.as_ref().unwrap();
        index
            .recent()
            .flat_map(|recent| {
                recent
                    .words
                    .iter()
                    .map(|w| w.to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    projection.stop().await;
    assert_eq!(words, ["health", "allergies", "strong", "preferences"]);
}

#[tokio::test]
async fn a_record_that_a_later_hydration_search_found_counts_as_used_later() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_file("actor/alice/a.md", "mem-a", b"a")
            .with_file("actor/bob/b.md", "mem-b", b"b"),
    );
    // The default searches run first; a source's own prefetch runs after them.
    let (projection, _) = hydrated(vec![planned(
        fake,
        HydrationPlan::default().with_searches(vec![
            SearchRequest::new("strong preferences", scope("actor/bob"), top(1)),
            SearchRequest::new("build dashboard", scope("actor/alice"), top(1)),
        ]),
    )])
    .await;

    let order: Vec<String> = {
        let files = projection.files.lock().await;
        let index = files.as_ref().unwrap();
        index
            .recent()
            .map(|recent| recent.path.to_string())
            .collect()
    };
    projection.stop().await;
    assert_eq!(order, ["memory/actor/alice/a.md", "memory/actor/bob/b.md"]);
}
