use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use stash_backend::testing::FakeSource;
use stash_backend::{
    AnySource, BackendEntry, BackendError, BackendErrorKind, BackendFilePath, Capability, Content,
    HydrationPlan, ListRequest, NamespaceScope, NoteCopy, Page, Scored, SearchRequest, SessionId,
    Step, WriteItem, note_key,
};
use stash_path::{
    BackendDirPath, BackendScope, MountRoot, PathSegment, StashDirPath, StashFilePath, StashScope,
};

use crate::testing::{LIMITS, Served};
use crate::*;

fn mn(s: &str) -> MountRoot {
    MountRoot::new(StashDirPath::parse(s).expect("valid test mount root"))
        .expect("non-empty test mount root")
}

fn backend_file(path: &str) -> BackendFilePath {
    BackendFilePath::parse(path).expect("valid backend file path")
}

fn scope(path: &str) -> NamespaceScope {
    NamespaceScope::Subtree(BackendDirPath::parse(path).expect("valid scope path"))
}

fn top(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("a search limit is never zero")
}

/// `fake` at its own root, listed whole when the mount starts.
fn mount(fake: Arc<FakeSource>) -> SourceSpec {
    planned(fake, HydrationPlan::list_all())
}

fn planned(fake: Arc<FakeSource>, plan: HydrationPlan) -> SourceSpec {
    SourceSpec::new(fake.root(), fake, plan)
}

fn mount_at(root: MountRoot, source: Arc<dyn AnySource>) -> SourceSpec {
    SourceSpec::new(root, source, HydrationPlan::list_all())
}

fn mount_under(fake: Arc<FakeSource>, parent: StashDirPath) -> SourceSpec {
    let root = MountRoot::under(parent, fake.root().id().clone());
    SourceSpec::new(root, fake, HydrationPlan::list_all())
}

async fn hydrated_with(
    sources: Vec<SourceSpec>,
    limits: Limits,
) -> (Served, Vec<crate::HydrationIssue>) {
    Served::reporting(sources, Vec::new(), limits).await
}

async fn hydrated(sources: Vec<SourceSpec>) -> (Served, Vec<crate::HydrationIssue>) {
    hydrated_with(sources, LIMITS).await
}

async fn served(sources: Vec<SourceSpec>) -> Served {
    Served::of(sources).await
}

fn call_result(records: Vec<stash_backend::RenderedRecord>) -> stash_backend::CallFolder {
    stash_backend::CallFolder {
        records,
        summary: String::new(),
        failure: None,
    }
}

/// Each file under `dir` on disk, relative to `served`, sorted. The ownership
/// marker is not a file of the projection.
fn files_under(served: &Served, dir: &str) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_stash_own(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                walk(root, &path, out);
            } else if let Ok(relative) = path.strip_prefix(root) {
                out.push(relative.display().to_string());
            }
        }
    }
    let root = served.path(dir);
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out.sort();
    out
}

/// The owner marker.
fn is_stash_own(name: &str) -> bool {
    name == ".strands-stash"
}

/// The visible names at the top of the projection.
fn top_names(served: &Served) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(&served.dir.root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !is_stash_own(name))
        .collect();
    names.sort();
    names
}

fn two_files() -> FakeSource {
    FakeSource::new("memory")
        .with_file("notes.md", "mem-1", b"hello world")
        .with_file("sub/deep.md", "mem-deep", b"deep bytes")
}

fn result_file(path: &str, bytes: &[u8]) -> stash_backend::RenderedRecord {
    stash_backend::testing::call_file(path, bytes, stash_backend::RecordRole::Content)
}

fn subtree(path: &str) -> StashScope {
    StashScope::Subtree(StashDirPath::parse(path).unwrap())
}

fn t(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

fn mtime(served: &Served, path: &str) -> SystemTime {
    std::fs::metadata(served.path(path))
        .unwrap()
        .modified()
        .unwrap()
}

fn refreshing(interval: Duration) -> Limits {
    Limits {
        refresh_interval: Some(interval),
        ..LIMITS
    }
}

#[tokio::test]
async fn a_plan_that_uses_a_capability_the_source_lacks_is_refused() {
    /// A source that can do `0` and nothing else.
    struct Only(Capability);

    #[async_trait]
    impl AnySource for Only {
        fn can(&self, capability: Capability) -> bool {
            capability == self.0
        }
    }

    let searches = HydrationPlan::default().with_searches(vec![SearchRequest::new(
        "q",
        NamespaceScope::All,
        NonZeroUsize::MIN,
    )]);
    let refused = [
        (
            Capability::Search,
            HydrationPlan::list_all(),
            Capability::List,
        ),
        (Capability::List, searches, Capability::Search),
        (
            Capability::List,
            HydrationPlan::default().with_invoke("graph", serde_json::json!({})),
            Capability::Invoke,
        ),
    ];
    for (has, plan, missing) in refused {
        let source = SourceSpec::new(mn("web"), Arc::new(Only(has)), plan);
        let error = hydrate(
            &[source],
            Vec::new(),
            Vec::new(),
            LIMITS,
            Restored::default(),
        )
        .await
        .err();
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains(&format!("uses `{missing}`"))),
            "{error:?}"
        );
    }

    let empty = SourceSpec::new(
        mn("web"),
        Arc::new(Only(Capability::Search)),
        HydrationPlan::default(),
    );
    assert!(
        hydrate(
            &[empty],
            Vec::new(),
            Vec::new(),
            LIMITS,
            Restored::default()
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn sources_keep_their_configuration_order_and_roots() {
    let a = Arc::new(FakeSource::new("memory"));
    let b = Arc::new(FakeSource::new("source"));
    let (projection, _) = hydrated(vec![
        mount_under(a, StashDirPath::parse("first").unwrap()),
        mount_under(b, StashDirPath::parse("second").unwrap()),
    ])
    .await;

    let roots = projection
        .mount_roots()
        .map(|root| root.to_string())
        .collect::<Vec<_>>();
    assert_eq!(roots, ["first/memory", "second/source"]);
}

#[tokio::test]
async fn duplicate_mount_roots_are_rejected() {
    let a = Arc::new(FakeSource::new("memory"));
    let b = Arc::new(FakeSource::new("memory"));
    assert!(matches!(
        hydrate(&[mount(a), mount(b)], Vec::new(), Vec::new(), LIMITS, Restored::default()).await,
        Err(error) if error.contains("duplicate mount root")
    ));
}

#[tokio::test]
async fn equal_final_segments_under_different_prefixes_are_distinct() {
    let first = Arc::new(FakeSource::at_root(mn("agentcore-memory/team")));
    let second = Arc::new(FakeSource::at_root(mn("repository/team")));

    let (projection, _) = hydrated(vec![mount(first), mount(second)]).await;
    assert_eq!(
        projection
            .mount_roots()
            .map(|root| root.to_string())
            .collect::<Vec<_>>(),
        ["agentcore-memory/team", "repository/team"]
    );
}

#[tokio::test]
async fn overlapping_mount_roots_are_rejected() {
    let parent_root = MountRoot::under(
        StashDirPath::parse("agentcore-memory").unwrap(),
        PathSegment::new("team").unwrap(),
    );
    let child_root = MountRoot::under(
        StashDirPath::parse("agentcore-memory/team").unwrap(),
        PathSegment::new("archive").unwrap(),
    );
    let parent = mount_at(
        parent_root.clone(),
        Arc::new(FakeSource::at_root(parent_root)),
    );
    let child = mount_at(
        child_root.clone(),
        Arc::new(FakeSource::at_root(child_root)),
    );

    assert!(matches!(
        hydrate(&[parent, child], Vec::new(), Vec::new(), LIMITS, Restored::default()).await,
        Err(error) if error.contains("overlapping mount roots")
    ));
}

#[tokio::test]
async fn mount_roots_that_differ_only_in_case_are_refused_with_both_roots_named() {
    for (first, second) in [
        ("agentcore-memory/Team", "agentcore-memory/team"),
        ("agentcore-memory/Team", "agentcore-memory/team/archive"),
    ] {
        let sources = [
            mount(Arc::new(FakeSource::at_root(mn(first)))),
            mount(Arc::new(FakeSource::at_root(mn(second)))),
        ];

        let refused = hydrate(
            &sources,
            Vec::new(),
            Vec::new(),
            LIMITS,
            Restored::default(),
        )
        .await
        .map(|_| ())
        .expect_err("a file system that ignores case makes them one folder");

        assert!(
            refused.contains(first) && refused.contains(second),
            "{refused}"
        );
    }
}

#[tokio::test]
async fn a_build_returns_a_hydrated_projection_with_no_issues() {
    let fake = Arc::new(FakeSource::new("memory").with_file("a.md", "mem-a", b"x"));
    let (projection, report) = hydrated(vec![mount(fake)]).await;

    assert!(report.is_empty());
    assert!(projection.route_scope(&subtree("memory")).is_some());
    assert_eq!(projection.stats().await.sources[0].files.files, 1);
}

#[tokio::test]
async fn a_build_whose_listing_fails_still_writes_an_empty_mount() {
    let fake = Arc::new(FakeSource::new("memory").with_file("a.md", "mem-a", b"x"));
    fake.fail_next_lists(1);

    let (served, report) = hydrated(vec![mount(fake)]).await;
    assert_eq!(report.len(), 1);
    assert!(matches!(report[0].step, Step::List(_)));

    let root_is_dir = served.path("memory").is_dir();
    let files = files_under(&served, "memory");
    served.stop().await;
    assert!(root_is_dir, "a degraded build still writes its mount root");
    assert!(files.is_empty());
}

#[tokio::test]
async fn a_build_writes_its_own_files_beside_the_records() {
    let fake = Arc::new(FakeSource::new("memory").with_file("a.md", "mem-a", b"x"));
    let files = vec![(StashFilePath::parse("_status").unwrap(), b"ready".to_vec())];
    let served = Served::with(vec![mount(fake)], files, LIMITS).await;

    let status = served.read("_status");
    let record = served.read("memory/a.md");
    served.stop().await;
    assert_eq!(status.as_deref(), Some(&b"ready"[..]));
    assert_eq!(record.as_deref(), Some(&b"x"[..]));
}

#[tokio::test]
async fn a_build_refuses_a_file_path_beneath_a_record() {
    let fake = Arc::new(FakeSource::new("memory").with_file("notes.md", "mem-1", b"x"));
    let files = vec![(
        StashFilePath::parse("memory/notes.md/child").unwrap(),
        b"bad".to_vec(),
    )];
    let result = hydrate(
        &[mount(fake)],
        files,
        Vec::new(),
        LIMITS,
        Restored::default(),
    )
    .await;

    assert!(matches!(result, Err(error) if error.contains("the path is taken")));
}

#[tokio::test]
async fn routing_a_scope_keeps_its_exact_or_subtree_meaning() {
    let (projection, _) = hydrated(vec![mount_under(
        Arc::new(FakeSource::new("team")),
        StashDirPath::parse("agentcore-memory").unwrap(),
    )])
    .await;

    assert_eq!(
        projection
            .route_scope(&subtree("agentcore-memory/team"))
            .unwrap(),
        (mn("agentcore-memory/team"), BackendScope::All,)
    );
    assert_eq!(
        projection
            .route_scope(&subtree("agentcore-memory/team/actor/alice"))
            .unwrap(),
        (
            mn("agentcore-memory/team"),
            BackendScope::Subtree(BackendDirPath::parse("actor/alice").unwrap()),
        )
    );
    assert_eq!(
        projection
            .route_scope(&StashScope::Exact(
                StashDirPath::parse("agentcore-memory/team/actor/alice").unwrap()
            ))
            .unwrap(),
        (
            mn("agentcore-memory/team"),
            BackendScope::Exact(BackendDirPath::parse("actor/alice").unwrap()),
        )
    );
    assert!(
        projection
            .route_scope(&subtree("team/actor/alice"))
            .is_none()
    );
    assert!(projection.route_scope(&StashScope::All).is_none());
}

#[tokio::test]
async fn a_listing_that_omits_content_is_fetched_once_and_written() {
    let fake = Arc::new(two_files());
    let served = served(vec![mount(fake.clone())]).await;

    let notes = served.read("memory/notes.md");
    served.stop().await;
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(
        fake.get_calls(),
        2,
        "one fetch for each record, at hydration"
    );
}

#[tokio::test]
async fn two_sources_with_the_same_native_id_stay_distinct() {
    let a = Arc::new(FakeSource::new("memory").with_file("f.md", "shared", b"from-memory"));
    let b = Arc::new(FakeSource::new("source").with_file("f.md", "shared", b"from-source"));
    let served = served(vec![mount(a), mount(b)]).await;

    let first = served.read("memory/f.md");
    let second = served.read("source/f.md");
    served.stop().await;
    assert_eq!(first.as_deref(), Some(&b"from-memory"[..]));
    assert_eq!(second.as_deref(), Some(&b"from-source"[..]));
}

#[tokio::test]
async fn the_date_of_a_record_does_not_reach_the_mtime_of_its_file() {
    let before = SystemTime::now() - Duration::from_secs(1);
    let fake = Arc::new(FakeSource::new("memory").with_dated_file(
        "notes.md",
        "mem-1",
        b"hello",
        t(1_000),
        t(2_000),
    ));
    let served = served(vec![mount(fake)]).await;

    let modified = mtime(&served, "memory/notes.md");
    served.stop().await;
    assert!(
        modified >= before && modified <= SystemTime::now(),
        "the file keeps the time that Stash wrote it, not {:?} or {:?}",
        t(1_000),
        t(2_000)
    );
}

#[tokio::test]
async fn an_undated_record_is_dated_when_stash_wrote_it_not_at_the_epoch() {
    let before = SystemTime::now() - Duration::from_secs(1);
    let served = served(vec![mount(Arc::new(two_files()))]).await;

    let notes = mtime(&served, "memory/notes.md");
    let deep = mtime(&served, "memory/sub/deep.md");
    served.stop().await;
    assert_ne!(notes, SystemTime::UNIX_EPOCH);
    assert!(notes >= before, "dated when Stash wrote the file");
    assert!(notes <= SystemTime::now());
    assert_eq!(notes, deep, "one hydration pass dates its files alike");
}

#[tokio::test]
async fn an_eviction_removes_every_directory_that_it_empties() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_inline_content()
            .with_file("old/actors/andy/sessions/notes.md", "mem-1", b"0123456789")
            .with_file("sub/deep.md", "mem-deep", b"9876543210"),
    );
    let limits = Limits {
        max_bytes: 10,
        ..LIMITS
    };
    let plan = HydrationPlan::default().with_listings(vec![ListRequest::in_scope(scope("old"))]);
    let served = hydrated_with(vec![planned(fake, plan)], limits).await.0;

    served
        .search("q", &subtree("memory/sub"), top(1))
        .await
        .unwrap();

    let old_dir = served.path("memory/old").exists();
    served.stop().await;
    assert!(!old_dir, "each directory that the eviction emptied is gone");
}

#[tokio::test]
async fn a_record_that_the_budget_evicts_leaves_the_disk_with_its_empty_directory() {
    // A budget for one record: the hit on `sub/deep.md` evicts `notes.md`.
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_inline_content()
            .with_file("old/notes.md", "mem-1", b"0123456789")
            .with_file("sub/deep.md", "mem-deep", b"9876543210"),
    );
    let limits = Limits {
        max_bytes: 10,
        ..LIMITS
    };
    let plan = HydrationPlan::default().with_listings(vec![ListRequest::in_scope(scope("old"))]);
    let served = hydrated_with(vec![planned(fake, plan)], limits).await.0;
    let before = files_under(&served, "memory");

    served
        .search("q", &subtree("memory/sub"), top(1))
        .await
        .unwrap();

    let after = files_under(&served, "memory");
    let old_dir = served.path("memory/old").exists();
    served.stop().await;
    assert_eq!(before, ["old/notes.md"]);
    assert_eq!(after, ["sub/deep.md"], "the budget holds one record");
    assert!(!old_dir, "the directory that the eviction emptied is gone");
}

#[tokio::test]
async fn a_compaction_removes_the_files_of_the_records_that_it_evicts_from_the_disk() {
    let fake = Arc::new(
        FakeSource::new("memory")
            .with_inline_content()
            .with_file("old/a.md", "mem-a", b"0123456789")
            .with_file("old/b.md", "mem-b", b"9876543210"),
    );
    let plan = HydrationPlan::default().with_listings(vec![ListRequest::in_scope(scope("old"))]);
    let served = hydrated_with(vec![planned(fake, plan)], LIMITS).await.0;
    let before = files_under(&served, "memory");

    let compacted = crate::compact(&served.files, &served.dir, Some(0.0))
        .await
        .map(|compacted| (compacted.files, compacted.bytes));

    let after = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(before, ["old/a.md", "old/b.md"]);
    assert_eq!(compacted, Ok((2, 0)));
    assert!(after.is_empty(), "each record leaves the disk: {after:?}");
}

#[tokio::test]
async fn a_prune_removes_the_files_of_the_records_placed_before_its_window_from_the_disk() {
    let fake = Arc::new(FakeSource::new("memory").with_inline_content().with_file(
        "old/a.md",
        "mem-a",
        b"0123456789",
    ));
    let plan = HydrationPlan::default().with_listings(vec![ListRequest::in_scope(scope("old"))]);
    let served = hydrated_with(vec![planned(fake, plan)], LIMITS).await.0;
    let before = files_under(&served, "memory");

    let week = crate::prune(&served.files, &served.dir, Duration::from_secs(604_800)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let now = crate::prune(&served.files, &served.dir, Duration::ZERO).await;

    let after = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(before, ["old/a.md"]);
    assert_eq!(
        week.map(|c| c.files),
        Ok(0),
        "the record is newer than a week"
    );
    assert_eq!(now.map(|c| c.files), Ok(1));
    assert!(after.is_empty(), "the record leaves the disk: {after:?}");
}

#[tokio::test]
async fn a_search_collision_is_written_at_the_disambiguated_path() {
    struct SearchCollision;

    impl SearchCollision {
        fn entry(id: &'static str) -> BackendEntry {
            let fallback = format!("facts/2026-05-20__same-content__{id:.8}.md");
            let mut entry =
                BackendEntry::new(id, backend_file("facts/2026-05-20__same-content.md"))
                    .with_disambiguated_path(backend_file(&fallback))
                    .with_content(Content::new(id.as_bytes()));
            entry.created_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_779_235_200));
            entry
        }
    }

    #[async_trait]
    impl AnySource for SearchCollision {
        fn can(&self, capability: Capability) -> bool {
            matches!(
                capability,
                Capability::List | Capability::Get | Capability::Search
            )
        }

        async fn list(&self, _req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
            Ok(Page::last(vec![Self::entry("mem-aaa11111")]))
        }

        async fn get(&self, id: &stash_backend::BackendId) -> stash_backend::Result<Content> {
            Ok(Content::new(id.as_bytes()))
        }

        async fn search(
            &self,
            _request: &SearchRequest,
        ) -> stash_backend::Result<Vec<Scored<BackendEntry>>> {
            Ok(vec![Scored {
                item: Self::entry("mem-bbb22222"),
                score: Some(1.0),
            }])
        }
    }

    let served = served(vec![mount_at(mn("memory"), Arc::new(SearchCollision))]).await;

    let outcome = served
        .search("same content", &subtree("memory"), top(1))
        .await
        .unwrap();
    let base = served.read("memory/facts/2026-05-20__same-content.md");
    let other = served.read("memory/facts/2026-05-20__same-content__mem-bbb2.md");
    served.stop().await;
    assert_eq!(outcome.len(), 1);
    assert_eq!(
        outcome[0].path.to_string(),
        "memory/facts/2026-05-20__same-content__mem-bbb2.md"
    );
    assert_eq!(
        base.as_deref(),
        Some(&b"mem-aaa11111"[..]),
        "the listed record keeps its path"
    );
    assert_eq!(other.as_deref(), Some(&b"mem-bbb22222"[..]));
}

/// A source whose `search` works, but whose `can` says that it cannot
/// search, so a call that reaches it is a defect.
struct Refusing {
    inner: FakeSource,
    calls: std::sync::atomic::AtomicU32,
}

#[async_trait]
impl AnySource for Refusing {
    fn can(&self, capability: Capability) -> bool {
        matches!(capability, Capability::List | Capability::Get)
    }

    async fn list(&self, req: &ListRequest) -> stash_backend::Result<Page<BackendEntry>> {
        self.inner.list(req).await
    }

    async fn get(&self, id: &stash_backend::BackendId) -> stash_backend::Result<Content> {
        self.inner.get(id).await
    }

    async fn search(
        &self,
        request: &SearchRequest,
    ) -> stash_backend::Result<Vec<Scored<BackendEntry>>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.search(request).await
    }
}

#[tokio::test]
async fn the_projection_asks_a_source_only_for_what_it_can_do() {
    let source = Arc::new(Refusing {
        inner: FakeSource::new("memory").with_file("notes.md", "mem-1", b"x"),
        calls: std::sync::atomic::AtomicU32::new(0),
    });
    let (projection, _) = hydrated(vec![mount_at(mn("memory"), source.clone())]).await;

    assert!(matches!(
        projection.search("q", &subtree("memory"), top(10)).await,
        Err(error) if error == BackendError::unsupported().to_string()
    ));
    assert_eq!(
        source.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the projection refused without a call"
    );
}

#[tokio::test]
async fn a_search_writes_each_hit_with_its_content_and_fetches_nothing() {
    let fake = Arc::new(two_files());
    let served = served(vec![planned(fake.clone(), HydrationPlan::default())]).await;

    let out = served
        .search("anything", &subtree("memory"), top(10))
        .await
        .unwrap();
    let notes = served.read("memory/notes.md");
    served.stop().await;
    assert_eq!(fake.search_calls(), 1);
    assert_eq!(out.len(), 2, "the fake returns its in-scope objects");
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(fake.get_calls(), 0, "a hit carries its content");
}

/// The keywords of each file that the index holds, by path.
async fn words_by_path(served: &Served) -> Vec<(String, Vec<String>)> {
    let files = served.files.lock().await;
    let index = files.as_ref().expect("the mount serves");
    let mut words: Vec<(String, Vec<String>)> = index
        .recent()
        .map(|recent| {
            let words = recent.words.iter().map(|word| word.to_string()).collect();
            (recent.path.to_string(), words)
        })
        .collect();
    words.sort();
    words
}

#[tokio::test]
async fn each_hit_of_a_search_holds_the_keywords_of_its_query_also_after_a_restart() {
    let fake = Arc::new(two_files());
    let served = served(vec![planned(fake.clone(), HydrationPlan::default())]).await;
    served
        .search(
            "What kafka retry does the user have?",
            &subtree("memory"),
            top(10),
        )
        .await
        .unwrap();
    let expected = vec![
        (
            "memory/notes.md".to_string(),
            vec!["kafka".to_string(), "retry".to_string()],
        ),
        (
            "memory/sub/deep.md".to_string(),
            vec!["kafka".to_string(), "retry".to_string()],
        ),
    ];
    assert_eq!(words_by_path(&served).await, expected);

    let (served, _) = served.restart(LIMITS).await;
    assert_eq!(
        words_by_path(&served).await,
        expected,
        "the manifest gives each kept file its words back"
    );
    served.stop().await;
}

#[tokio::test]
async fn a_search_hit_whose_path_holds_someone_elses_file_is_not_returned() {
    let fake = Arc::new(two_files());
    let served = served(vec![planned(fake, HydrationPlan::default())]).await;
    std::fs::create_dir_all(served.path("memory")).unwrap();
    std::fs::write(served.path("memory/notes.md"), b"mine").unwrap();

    let out = served
        .search("anything", &subtree("memory"), top(10))
        .await
        .unwrap();

    let paths: Vec<String> = out.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["memory/sub/deep.md"], "each hit is on disk");
    assert_eq!(
        served.read("memory/notes.md").as_deref(),
        Some(&b"mine"[..])
    );
    served.stop().await;
}

#[tokio::test]
async fn a_successful_search_adds_nothing_at_the_top_of_the_mount() {
    let fake =
        Arc::new(FakeSource::new("memory").with_file("actor/alice/notes.md", "mem-1", b"hello"));
    let served = served(vec![mount_under(
        fake,
        StashDirPath::parse("agentcore-memory").unwrap(),
    )])
    .await;

    let out = served
        .search(
            "deployment process",
            &subtree("agentcore-memory/memory/actor/alice"),
            top(10),
        )
        .await
        .unwrap();
    let names = top_names(&served);
    served.stop().await;
    assert_eq!(
        out[0].path.to_string(),
        "agentcore-memory/memory/actor/alice/notes.md"
    );
    assert_eq!(names, ["agentcore-memory"], "a search writes only its hits");
}

#[tokio::test]
async fn a_search_previews_and_scores_every_hit() {
    let (projection, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;

    let out = projection
        .search("anything", &subtree("memory"), top(10))
        .await
        .unwrap();

    let previews: Vec<&str> = out.iter().map(|h| h.preview.as_str()).collect();
    assert!(previews.contains(&"hello world"), "got {previews:?}");
    assert!(previews.contains(&"deep bytes"), "got {previews:?}");
    assert_eq!(
        out[0].score,
        Some(1.0),
        "the top-ranked score passes through"
    );
}

#[tokio::test]
async fn a_repeated_query_reaches_the_source_each_time() {
    let fake = Arc::new(two_files());
    let (projection, _) = hydrated(vec![mount(fake.clone())]).await;

    for _ in 0..2 {
        projection
            .search("how does deploy work", &subtree("memory"), top(10))
            .await
            .unwrap();
    }

    assert_eq!(fake.search_calls(), 2, "the repeat makes its own call");
}

#[tokio::test]
async fn a_scoped_search_only_covers_that_namespace() {
    let (projection, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;

    let out = projection
        .search("q", &subtree("memory/sub"), top(10))
        .await
        .unwrap();
    let paths: Vec<_> = out.iter().map(|h| h.path.to_string()).collect();
    assert_eq!(
        paths,
        vec!["memory/sub/deep.md"],
        "notes.md is outside the scope"
    );
}

#[tokio::test]
async fn a_search_outside_every_source_is_not_found() {
    let (projection, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;
    assert!(matches!(
        projection.search("q", &subtree("ghost"), top(10)).await,
        Err(error) if error.contains("no source holds")
    ));
}

#[tokio::test]
async fn a_repeat_search_that_finds_the_same_bytes_does_not_write_the_file_again() {
    let served = served(vec![planned(
        Arc::new(two_files()),
        HydrationPlan::default(),
    )])
    .await;

    served
        .search("anything", &subtree("memory"), top(2))
        .await
        .unwrap();
    let first = std::fs::metadata(served.path("memory/notes.md"))
        .unwrap()
        .ino();
    served
        .search("anything", &subtree("memory"), top(2))
        .await
        .unwrap();
    let second = std::fs::metadata(served.path("memory/notes.md"))
        .unwrap()
        .ino();
    served.stop().await;
    assert_eq!(
        first, second,
        "a rewrite would rename a new file into place"
    );
}

#[tokio::test(start_paused = true)]
async fn call_result_files_are_written_as_snapshots_under_their_source() {
    let fake = Arc::new(two_files());
    let (projection, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let served = projection;
    let fetched = fake.get_calls();

    let placed = served
        .write_call_result(
            &mn("memory"),
            call_result(vec![
                result_file("_tools_results/t/1/call_metadata.json", b"{}"),
                result_file("_tools_results/t/1/content/1.txt", b"found 3"),
            ]),
        )
        .await
        .unwrap();
    let written = served.read("memory/_tools_results/t/1/content/1.txt");
    tokio::time::advance(Duration::from_secs(5)).await;
    served.refresh().await;
    let after_refresh = fake.get_calls();
    served.stop().await;

    let paths: Vec<String> = placed.iter().map(ToString::to_string).collect();
    assert_eq!(
        paths,
        [
            "memory/_tools_results/t/1/call_metadata.json",
            "memory/_tools_results/t/1/content/1.txt"
        ]
    );
    assert_eq!(
        written.as_deref(),
        Some(&b"found 3"[..]),
        "on disk when the call returns"
    );
    assert_eq!(
        after_refresh,
        fetched + 2,
        "a refresh fetches the two records, and never a placed snapshot"
    );
}

fn laid_record(id: &str, path: &str, bytes: &[u8]) -> stash_backend::RenderedRecord {
    let path = stash_path::BackendFilePath::parse(path).unwrap();
    let entry = stash_backend::BackendEntry::new(id, path)
        .with_content(stash_backend::Content::new(bytes.to_vec()));
    stash_backend::RenderedRecord {
        entry,
        presentation: stash_backend::Presentation::Reference,
        lifecycle: stash_backend::RecordLifecycle::Refreshed,
        role: stash_backend::RecordRole::Content,
    }
}

#[tokio::test(start_paused = true)]
async fn a_laid_out_snapshot_is_placed_and_no_refresh_fetches_it() {
    let fake = Arc::new(two_files());
    let (served, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let mut page = laid_record("page-2", "_listings/many/_folder-2.md", b"page two");
    page.lifecycle = stash_backend::RecordLifecycle::Snapshot;
    let folder = call_result(vec![page]);

    let written = crate::write_call_result(
        &served.sources,
        &served.files,
        &served.dir,
        &mn("memory"),
        &folder,
    )
    .await
    .unwrap();
    let fetched = fake.get_calls();
    tokio::time::advance(Duration::from_secs(5)).await;
    served.refresh().await;
    let after_refresh = fake.get_calls();
    let on_disk = served.read("memory/_listings/many/_folder-2.md");
    served.stop().await;

    assert_eq!(
        written
            .placed()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["memory/_listings/many/_folder-2.md"]
    );
    assert_eq!(on_disk.as_deref(), Some(&b"page two"[..]));
    assert_eq!(
        after_refresh,
        fetched + 2,
        "a refresh fetches only the two hydrated records, and never the snapshot"
    );
}

#[tokio::test(start_paused = true)]
async fn a_laid_out_record_of_a_placed_record_takes_its_file_and_refreshes_as_a_record() {
    let fake = Arc::new(two_files());
    let (served, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let folder = call_result(vec![
        laid_record("mem-1", "elsewhere/notes.md", b"fresh"),
        laid_record("mem-new", "found/new.md", b"new record"),
    ]);

    let written = crate::write_call_result(
        &served.sources,
        &served.files,
        &served.dir,
        &mn("memory"),
        &folder,
    )
    .await
    .unwrap();
    let on_disk = served.read("memory/notes.md");
    let fetched = fake.get_calls();
    tokio::time::advance(Duration::from_secs(5)).await;
    served.refresh().await;
    let after_refresh = fake.get_calls();
    served.stop().await;

    let records: Vec<String> = written.placed().map(ToString::to_string).collect();
    assert_eq!(
        records,
        ["memory/notes.md", "memory/found/new.md"],
        "a record that the mount holds keeps its path"
    );
    assert_eq!(on_disk.as_deref(), Some(&b"fresh"[..]));
    assert_eq!(
        after_refresh,
        fetched + 3,
        "a refresh fetches the two hydrated records and the new one, as records"
    );
}

#[tokio::test]
async fn a_call_result_file_has_the_time_of_its_write_and_not_the_time_of_the_mount_start() {
    let (served, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;
    std::thread::sleep(Duration::from_millis(20));
    let before = SystemTime::now();

    served
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file("_tools_results/t/1/content/1.txt", b"x")]),
        )
        .await
        .unwrap();
    let after = SystemTime::now();
    let written = mtime(&served, "memory/_tools_results/t/1/content/1.txt");
    served.stop().await;

    assert!(
        before <= written && written <= after,
        "{written:?} is not between {before:?} and {after:?}"
    );
}

#[tokio::test]
async fn a_call_result_file_larger_than_a_quarter_of_the_cache_is_reported_and_the_others_are_placed()
 {
    let limits = Limits {
        max_bytes: 64,
        ..LIMITS
    };
    let (served, _) = hydrated_with(vec![mount(Arc::new(two_files()))], limits).await;

    let written = crate::write_call_result(
        &served.sources,
        &served.files,
        &served.dir,
        &mn("memory"),
        &call_result(vec![
            result_file("_tools_results/t/1/call_metadata.json", b"{}"),
            result_file("_tools_results/t/1/content/1.txt", &[b'x'; 16]),
            result_file("_tools_results/t/1/content/2.txt", &[b'x'; 17]),
        ]),
    )
    .await
    .unwrap();
    served.stop().await;

    let placed: Vec<String> = written.placed().map(ToString::to_string).collect();
    assert_eq!(
        placed,
        [
            "memory/_tools_results/t/1/call_metadata.json",
            "memory/_tools_results/t/1/content/1.txt"
        ],
        "a file of 16 bytes, 25% of the cache, is saved, and one of 17 bytes is not"
    );
    assert_eq!(written.outcomes[2], crate::CallOutcome::TooLarge);
    assert_eq!(written.max_file_bytes, 16);
}

#[tokio::test]
async fn a_call_result_file_too_large_to_save_takes_out_the_older_file_at_its_path() {
    let limits = Limits {
        max_bytes: 64,
        ..LIMITS
    };
    let (served, _) = hydrated_with(vec![mount(Arc::new(two_files()))], limits).await;
    let path = "_tools_results/t/1/content/1.txt";
    served
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file(path, b"older")]),
        )
        .await
        .unwrap();

    let placed = served
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file(path, &[b'x'; 17])]),
        )
        .await
        .unwrap();
    let on_disk = served.read(&format!("memory/{path}"));
    served.stop().await;

    assert!(placed.is_empty(), "{placed:?}");
    assert_eq!(
        on_disk, None,
        "no reader takes the older answer for the newer one"
    );
}

#[tokio::test]
async fn a_record_too_large_to_save_takes_out_the_older_file_of_the_record() {
    let limits = Limits {
        max_bytes: 64,
        ..LIMITS
    };
    let (served, _) = hydrated_with(vec![mount(Arc::new(two_files()))], limits).await;
    let before = served.read("memory/notes.md");

    let written = crate::write_call_result(
        &served.sources,
        &served.files,
        &served.dir,
        &mn("memory"),
        &call_result(vec![laid_record("mem-1", "notes.md", &[b'x'; 17])]),
    )
    .await
    .unwrap();
    let after = served.read("memory/notes.md");
    served.stop().await;

    assert_eq!(before.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(written.outcomes, [crate::CallOutcome::TooLarge]);
    assert_eq!(
        after, None,
        "no reader takes the older copy of the record for the newer one"
    );
}

#[tokio::test]
async fn a_restart_keeps_the_records_and_call_results_that_are_as_written_and_writes_no_record_again()
 {
    let fake = Arc::new(two_files());
    let (served, _) = hydrated(vec![mount(fake.clone())]).await;
    served
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file(
                "_tools_results/t/1/content/1.txt",
                b"found 3",
            )]),
        )
        .await
        .unwrap();
    let record = served.path("memory/notes.md");
    let before = std::fs::metadata(&record).unwrap().ino();

    let (served, _) = served.restart(LIMITS).await;

    assert_eq!(
        served
            .read("memory/_tools_results/t/1/content/1.txt")
            .as_deref(),
        Some(&b"found 3"[..]),
        "a call result survives a restart"
    );
    assert_eq!(
        std::fs::metadata(&record).unwrap().ino(),
        before,
        "a record that is as written is not written again"
    );
    let stats = served.stats().await;
    assert_eq!(
        stats.sources[0].files.files, 3,
        "both records and the result"
    );
    assert_eq!(
        stats.cache_bytes, stats.sources[0].files.bytes,
        "the records and the result count in the budget"
    );
    served.stop().await;
}

#[tokio::test]
async fn a_restart_with_kept_records_asks_the_source_nothing() {
    let fake = Arc::new(two_files());
    let (served, _) = hydrated(vec![mount(fake.clone())]).await;
    let before = (fake.list_calls(), fake.search_calls(), fake.get_calls());

    let (served, _) = served.restart(LIMITS).await;

    assert_eq!(
        (fake.list_calls(), fake.search_calls(), fake.get_calls()),
        before,
        "kept records are not fetched again"
    );
    assert_eq!(
        served.read("memory/notes.md").as_deref(),
        Some(&b"hello world"[..])
    );
    served.stop().await;
}

#[tokio::test]
async fn a_call_result_refuses_an_unknown_source() {
    let (projection, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;

    assert!(matches!(
        projection
            .write_call_result(&mn("nope"), call_result(vec![result_file("ok.txt", b"y")]))
            .await,
        Err(error) if error.contains("no source is mounted at")
    ));
}

#[tokio::test]
async fn a_call_result_skips_a_path_that_a_record_holds() {
    let (projection, _) = hydrated(vec![mount(Arc::new(two_files()))]).await;

    let placed = projection
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file("notes.md", b"replaced")]),
        )
        .await
        .unwrap();

    assert!(placed.is_empty(), "a call result never replaces a record");
}

#[tokio::test(start_paused = true)]
async fn a_record_is_fetched_again_and_rewritten_once_its_refresh_interval_ends() {
    let fake = Arc::new(two_files());
    let (projection, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let served = projection;
    let fetched = fake.get_calls();
    fake.set_bytes("mem-1", b"edited");

    served.refresh().await;
    let early = fake.get_calls();
    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;

    let notes = served.read("memory/notes.md");
    let deep = served.read("memory/sub/deep.md");
    let refetched = fake.get_calls();
    served.stop().await;
    assert_eq!(early, fetched, "nothing is due before the interval ends");
    assert_eq!(refetched, fetched + 2, "both records expired together");
    assert_eq!(notes.as_deref(), Some(&b"edited"[..]));
    assert_eq!(deep.as_deref(), Some(&b"deep bytes"[..]));
}

#[tokio::test(start_paused = true)]
async fn a_failed_refetch_keeps_the_file_and_is_tried_again_one_refresh_interval_later() {
    let fake = Arc::new(two_files());
    let (projection, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let served = projection;
    fake.set_bytes("mem-1", b"edited");
    fake.fail_next_gets(2);

    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    let kept = served.read("memory/notes.md");
    let after_failure = fake.get_calls();
    served.refresh().await;
    let not_yet = fake.get_calls();
    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    let edited = served.read("memory/notes.md");
    served.stop().await;

    assert_eq!(
        kept.as_deref(),
        Some(&b"hello world"[..]),
        "a failure keeps the old bytes"
    );
    assert_eq!(not_yet, after_failure, "the retry waits one interval");
    assert_eq!(edited.as_deref(), Some(&b"edited"[..]));
}

#[tokio::test(start_paused = true)]
async fn a_record_that_its_source_deleted_leaves_with_its_empty_folder_at_its_refresh() {
    let fake = Arc::new(two_files());
    let (served, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    fake.delete("mem-deep");

    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    let files = files_under(&served, "memory");
    let folder = served.path("memory/sub").exists();
    let stats = served.stats().await;
    served.stop().await;

    assert_eq!(
        files,
        ["notes.md"],
        "only the record that the source has stays"
    );
    assert!(!folder, "the folder that the record emptied goes with it");
    assert_eq!(stats.sources[0].files.files, 1, "the index forgets it too");
}

#[tokio::test(start_paused = true)]
async fn a_file_that_someone_removed_is_not_written_again_at_its_refresh() {
    let fake = Arc::new(two_files().with_file("other.md", "mem-2", b"other bytes"));
    let (served, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    std::fs::remove_file(served.path("memory/sub/deep.md")).unwrap();
    std::fs::remove_file(served.path("memory/other.md")).unwrap();
    fake.set_bytes("mem-deep", b"deep edited");
    fake.set_bytes("mem-1", b"edited");

    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    let files = files_under(&served, "memory");
    let folder = served.path("memory/sub").exists();
    let notes = served.read("memory/notes.md");
    let stats = served.stats().await;
    let after_refresh = fake.get_calls();
    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    let later = fake.get_calls();
    served.stop().await;

    assert_eq!(
        files,
        ["notes.md"],
        "a removed file stays removed, with or without new bytes"
    );
    assert!(!folder, "the folder that the removal emptied goes too");
    assert_eq!(notes.as_deref(), Some(&b"edited"[..]));
    assert_eq!(stats.sources[0].files.files, 1, "the index forgets it too");
    assert_eq!(
        later,
        after_refresh + 1,
        "only the kept record is fetched again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_file_that_cannot_be_checked_keeps_its_record_at_its_refresh() {
    use std::os::unix::fs::PermissionsExt;
    let fake = Arc::new(two_files());
    let (served, _) = hydrated_with(
        vec![mount(fake.clone())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let sub = served.path("memory/sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();

    tokio::time::advance(Duration::from_secs(2)).await;
    served.refresh().await;
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let stats = served.stats().await;
    let deep = served.read("memory/sub/deep.md");
    served.stop().await;

    assert_eq!(
        stats.sources[0].files.files, 2,
        "a check that fails keeps the record"
    );
    assert_eq!(deep.as_deref(), Some(&b"deep bytes"[..]));
}

#[tokio::test]
async fn a_search_writes_again_a_removed_file_that_it_finds_and_reports_its_path() {
    let fake = Arc::new(two_files().with_inline_content());
    let (served, _) = hydrated(vec![mount(fake)]).await;
    std::fs::remove_file(served.path("memory/sub/deep.md")).unwrap();

    let hits = served
        .search("q", &subtree("memory/sub"), top(1))
        .await
        .unwrap();
    let deep = served.read("memory/sub/deep.md");
    let stats = served.stats().await;
    served.stop().await;

    let paths: Vec<String> = hits.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["memory/sub/deep.md"]);
    assert_eq!(
        deep.as_deref(),
        Some(&b"deep bytes"[..]),
        "the path that the search reports is on disk"
    );
    assert_eq!(
        stats.sources[0].files.files, 2,
        "the record is counted once"
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_record_leaves_the_disk_and_a_search_brings_it_back() {
    let fake = Arc::new(
        two_files()
            .with_inline_content()
            .with_expiry_interval(Duration::from_secs(10)),
    );
    let limits = Limits {
        refresh_interval: None,
        ..LIMITS
    };
    let (served, _) = hydrated_with(vec![mount(fake)], limits).await;

    tokio::time::advance(Duration::from_secs(9)).await;
    served.refresh().await;
    let kept = served.read("memory/sub/deep.md");
    tokio::time::advance(Duration::from_secs(1)).await;
    let next = served.refresh().await;
    let expired = served.read("memory/sub/deep.md");
    let hits = served
        .search("q", &subtree("memory/sub"), top(1))
        .await
        .unwrap();
    let back = served.read("memory/sub/deep.md");
    served.stop().await;

    assert_eq!(kept.as_deref(), Some(&b"deep bytes"[..]), "not due yet");
    assert_eq!(expired, None, "the file left the disk at its expiry");
    assert!(
        next.is_some(),
        "the refresh loop keeps running for the expiry"
    );
    let paths: Vec<String> = hits.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["memory/sub/deep.md"]);
    assert_eq!(
        back.as_deref(),
        Some(&b"deep bytes"[..]),
        "a search writes the record again"
    );
}

#[tokio::test]
async fn a_restart_after_the_expiry_of_the_kept_records_lists_the_source_again() {
    let fake = Arc::new(two_files().with_inline_content());
    let limits = Limits {
        refresh_interval: None,
        expiry_interval: Some(Duration::from_secs(1)),
        ..LIMITS
    };
    let (served, _) = hydrated_with(vec![mount(fake.clone())], limits).await;
    let listed = fake.list_calls();
    // The wall clock, which `written_at` reads, does not pause.
    std::thread::sleep(Duration::from_millis(1100));

    let (served, report) = served.restart(limits).await;
    let notes = served.read("memory/notes.md");
    let files = files_under(&served, "memory");
    served.stop().await;

    assert_eq!(
        fake.list_calls(),
        listed + 1,
        "no kept record holds the source"
    );
    assert!(report.is_empty(), "{report:?}");
    assert_eq!(files.len(), 2, "{files:?}");
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
}

#[tokio::test(start_paused = true)]
async fn a_sources_own_refresh_interval_overrides_the_default() {
    let fake = Arc::new(two_files().with_refresh_interval(Duration::from_secs(1)));
    let limits = Limits {
        refresh_interval: None,
        ..LIMITS
    };
    let (projection, _) = hydrated_with(vec![mount(fake.clone())], limits).await;
    let fetched = fake.get_calls();

    tokio::time::advance(Duration::from_secs(2)).await;
    projection.refresh().await;

    assert_eq!(
        fake.get_calls(),
        fetched + 2,
        "the source's interval refreshes its records despite a default that never does"
    );
}

#[tokio::test(start_paused = true)]
async fn a_refresh_says_when_the_next_record_is_due_and_none_when_none_can_be() {
    let interval = Duration::from_secs(1);
    let fake = Arc::new(two_files());
    let (served, _) = hydrated_with(vec![mount(fake)], refreshing(interval)).await;
    let web = Arc::new(two_files().without_get());
    let (excerpts, _) = hydrated_with(vec![mount(web)], refreshing(interval)).await;

    tokio::time::advance(Duration::from_secs(2)).await;
    let refreshed_at = tokio::time::Instant::now().into_std();
    let due = served.refresh().await;
    let never = excerpts.refresh().await;
    served.stop().await;
    excerpts.stop().await;

    assert_eq!(
        due,
        Some(refreshed_at + interval),
        "each record is due again one interval later"
    );
    assert_eq!(never, None, "a source with no get has nothing to refresh");
}

#[tokio::test(start_paused = true)]
async fn a_record_of_a_source_that_cannot_get_is_never_fetched_again() {
    let fake = Arc::new(two_files().without_get());
    let (projection, _) = hydrated_with(
        vec![planned(fake.clone(), HydrationPlan::default())],
        refreshing(Duration::from_secs(1)),
    )
    .await;
    let served = projection;
    served
        .search("q", &subtree("memory"), top(1))
        .await
        .unwrap();

    tokio::time::advance(Duration::from_secs(86_400)).await;
    served.refresh().await;
    let notes = served.read("memory/notes.md");
    served.stop().await;
    assert_eq!(notes.as_deref(), Some(&b"hello world"[..]));
    assert_eq!(
        fake.get_calls(),
        0,
        "the source has no fetch to refresh it with"
    );
}

#[tokio::test]
async fn a_write_after_the_mount_stops_is_an_error_and_reaches_no_disk() {
    let served = served(vec![mount(Arc::new(two_files()))]).await;
    served.files.lock().await.take();

    let searched = served.search("q", &subtree("memory"), top(10)).await;
    let placed = served
        .write_call_result(
            &mn("memory"),
            call_result(vec![result_file("late.txt", b"late")]),
        )
        .await;
    let late = served.path("memory/late.txt").exists();
    let _ = std::fs::remove_dir_all(&served.dir.root);
    assert_eq!(searched, Err("the mount has stopped".to_string()));
    assert_eq!(placed, Err("the mount has stopped".to_string()));
    assert!(!late);
}

#[tokio::test]
async fn a_search_counts_the_bytes_that_the_source_returned() {
    let served = served(vec![mount(Arc::new(two_files()))]).await;

    let searched = crate::search(
        &served.sources,
        &served.files,
        &served.dir,
        "q",
        &subtree("memory"),
        top(10),
        None,
    )
    .await
    .unwrap();
    served.stop().await;

    assert_eq!(searched.hits.len(), 2);
    assert_eq!(searched.retrieved_bytes, 21, "hello world + deep bytes");
}

/// The kind of the error that a search of `scope` over `served` ends with.
async fn search_error_of(served: &Served, scope: &StashScope) -> SearchError {
    crate::search(
        &served.sources,
        &served.files,
        &served.dir,
        "q",
        scope,
        top(10),
        None,
    )
    .await
    .unwrap_err()
}

#[tokio::test]
async fn a_search_says_the_kind_of_each_way_to_fail() {
    let fake = Arc::new(two_files());
    let served = served(vec![mount(Arc::clone(&fake))]).await;

    let nowhere = search_error_of(&served, &subtree("nowhere")).await;
    fake.fail_next_searches(1);
    let refused = search_error_of(&served, &subtree("memory")).await;
    served.files.lock().await.take();
    let stopped = search_error_of(&served, &subtree("memory")).await;

    assert_eq!(nowhere.kind, BackendErrorKind::Validation);
    assert_eq!(
        refused.kind,
        BackendErrorKind::Unavailable,
        "the kind of the source"
    );
    assert_eq!(stopped.kind, BackendErrorKind::Other);
    assert_eq!(stopped.message, "the mount has stopped");
}

#[tokio::test]
async fn a_failed_search_does_not_end_the_span_of_its_caller() {
    use tracing::Instrument;
    let (spans, _guard) = stash_backend::spans::capture();
    let served = served(vec![mount(Arc::new(two_files()))]).await;
    let span = stash_backend::operation_span("search");

    search_error_of(&served, &subtree("nowhere"))
        .instrument(span)
        .await;

    let outcomes: Vec<_> = spans
        .take_named("operation")
        .iter()
        .map(|span| span.field("stash.outcome").map(str::to_owned))
        .collect();
    assert_eq!(outcomes, [None], "the caller decides how its span ends");
}

mod hydration;

#[tokio::test]
async fn a_virtual_file_put_while_the_mount_serves_is_outside_the_budget_and_leaves_a_file_of_someone_else()
 {
    let served = served(vec![mount(Arc::new(two_files()))]).await;
    std::fs::create_dir_all(served.path("local")).unwrap();
    std::fs::write(served.path("local/mine.md"), b"mine").unwrap();
    let path = |path: &str| StashFilePath::parse(path).unwrap();

    let mut files = served.files.lock().await;
    let index = files.as_mut().unwrap();
    let placed = put_virtual(
        index,
        &served.dir,
        &path("local/memories/a.md"),
        b"a".to_vec(),
    )
    .await;
    let refused = put_virtual(index, &served.dir, &path("local/mine.md"), b"b".to_vec()).await;
    let cache_bytes = index.stats().cache_bytes;
    drop(files);
    let written = served.read("local/memories/a.md");
    let kept = served.read("local/mine.md");
    served.stop().await;

    assert_eq!(placed, Ok(()));
    assert_eq!(written.as_deref(), Some(&b"a"[..]));
    assert_eq!(
        cache_bytes,
        b"hello world".len() + b"deep bytes".len(),
        "the budget counts only the records"
    );
    assert_eq!(
        refused,
        Err("local/mine.md holds a file that Stash did not write".to_string())
    );
    assert_eq!(kept.as_deref(), Some(&b"mine"[..]));
}

/// The note `build-steps` of the local store `store`, as a source keeps it.
fn build_steps(store: &str) -> NoteCopy {
    NoteCopy {
        store: store.into(),
        name: "build-steps".into(),
        text: "# Build steps\n\n## Key facts\n- make lint\n".into(),
        saved_at: t(1),
    }
}

/// Where the mount shows its note `build-steps`.
fn note_file() -> StashFilePath {
    StashFilePath::parse("local/memories/build-steps.md").unwrap()
}

/// A mount whose local store is `store`, with its one note, as the daemon
/// starts it: the key of the copy of the note, and its file, which the local
/// store keeps and the index does not.
async fn with_own_note(sources: Vec<SourceSpec>, store: &str) -> Served {
    let copy = build_steps(store);
    let notes = vec![(copy.key().into(), note_file())];
    Served::with_notes(sources, Vec::new(), notes, LIMITS).await
}

/// A source with one record that holds `copy`.
async fn holding(copy: &NoteCopy) -> Arc<FakeSource> {
    let fake = Arc::new(
        FakeSource::new("memory")
            .taking_notes()
            .with_file("a.md", "mem-a", b"x"),
    );
    fake.ingest(WriteItem::Note {
        note: copy,
        record: None,
    })
    .await
    .unwrap();
    fake
}

#[tokio::test]
async fn a_listed_copy_of_a_note_of_the_mount_is_not_placed() {
    let fake = holding(&build_steps("s1")).await;

    let served = with_own_note(vec![mount(fake)], "s1").await;

    let listed = files_under(&served, "memory");
    served.stop().await;
    assert_eq!(listed, ["a.md"]);
}

#[tokio::test]
async fn a_search_hit_on_a_copy_of_a_note_of_the_mount_names_the_note() {
    let fake = holding(&build_steps("s1")).await;
    let plan = planned(fake, HydrationPlan::default());
    let served = with_own_note(vec![plan], "s1").await;

    let hits = served
        .search("build steps", &subtree("memory/notes"), top(10))
        .await
        .unwrap();

    let placed = files_under(&served, "memory");
    served.stop().await;
    let paths: Vec<String> = hits.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["local/memories/build-steps.md"]);
    assert!(hits[0].preview.contains("Build steps"), "{hits:?}");
    assert!(placed.is_empty(), "{placed:?}");
}

#[tokio::test]
async fn a_copy_of_a_note_of_another_mount_is_placed_as_any_record() {
    let other = build_steps("s2");
    let fake = holding(&other).await;
    let served = with_own_note(vec![mount(fake)], "s1").await;

    let listed = files_under(&served, "memory");
    let hits = served
        .search("build steps", &subtree("memory/notes"), top(10))
        .await
        .unwrap();
    let copy = served.read("memory/notes/build-steps.md");
    served.stop().await;
    assert_eq!(listed, ["a.md", "notes/build-steps.md"]);
    let paths: Vec<String> = hits.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["memory/notes/build-steps.md"]);
    assert_eq!(copy, Some(other.text.into_bytes()));
}

#[tokio::test]
async fn a_search_of_a_session_leaves_out_its_own_notes_and_they_take_no_place_in_the_limit() {
    let fake = Arc::new(FakeSource::new("memory").taking_notes());
    let copy = |name: &str| NoteCopy {
        name: name.into(),
        ..build_steps("s1")
    };
    let (mine, other, third) = (
        copy("a-1/build-steps"),
        copy("a-2/build-steps"),
        copy("a-3/build-steps"),
    );
    // The fake returns its records in the order that they were made.
    for note in [&mine, &other, &third] {
        let item = WriteItem::Note { note, record: None };
        fake.ingest(item).await.unwrap();
    }
    // A note of the session that is not sent yet: the source holds no copy.
    let unsent = copy("a-1/deploy");
    let file = |note: &NoteCopy| format!("local/memories/{}.md", note.name);
    let notes = [&mine, &other, &third, &unsent]
        .map(|note| {
            (
                note.key().into(),
                StashFilePath::parse(&file(note)).unwrap(),
            )
        })
        .to_vec();
    let served = Served::with_notes(vec![mount(fake)], Vec::new(), notes, LIMITS).await;
    let session = SessionId::try_from("a-1").unwrap();

    let searched = crate::search(
        &served.sources,
        &served.files,
        &served.dir,
        "build steps",
        &subtree("memory/notes"),
        top(1),
        Some(("s1", &session)),
    )
    .await;
    let unnamed = (served.search("build steps", &subtree("memory/notes"), top(1))).await;

    served.stop().await;
    let paths = |hits: &[SearchResult]| -> Vec<String> {
        hits.iter().map(|hit| hit.path.to_string()).collect()
    };
    assert_eq!(paths(&searched.unwrap().hits), [file(&other)]);
    assert_eq!(
        paths(&unnamed.unwrap()),
        [file(&mine)],
        "a search with no session leaves out no note"
    );
}

#[tokio::test]
async fn the_hits_that_a_search_asks_for_in_place_of_its_own_notes_are_written_only_when_returned()
{
    let fake = FakeSource::new("memory").taking_notes();
    let fake = ["a", "b", "c"].iter().fold(fake, |fake, name| {
        fake.with_file(&format!("{name}.md"), &format!("mem-{name}"), b"x")
    });
    // Two notes of the session that are not sent yet: the source holds no
    // copy, so the search asks for two more hits and gets plain records.
    let notes = ["a-1/build-steps", "a-1/deploy"]
        .map(|name| {
            let path = StashFilePath::parse(&format!("local/memories/{name}.md")).unwrap();
            (note_key("s1", name).into(), path)
        })
        .to_vec();
    let plan = planned(Arc::new(fake), HydrationPlan::default());
    let served = Served::with_notes(vec![plan], Vec::new(), notes, LIMITS).await;
    let session = SessionId::try_from("a-1").unwrap();

    let searched = crate::search(
        &served.sources,
        &served.files,
        &served.dir,
        "q",
        &subtree("memory"),
        top(1),
        Some(("s1", &session)),
    )
    .await;

    let written = files_under(&served, "memory");
    served.stop().await;
    let paths: Vec<String> = (searched.unwrap().hits.iter())
        .map(|hit| hit.path.to_string())
        .collect();
    assert_eq!(paths, ["memory/a.md"]);
    assert_eq!(
        written,
        ["a.md"],
        "a hit that the search does not return is not written"
    );
}

#[tokio::test]
async fn a_note_saved_while_the_mount_serves_hides_its_copy_from_a_later_search() {
    let fake = Arc::new(FakeSource::new("memory").taking_notes());
    let served = served(vec![mount(fake.clone())]).await;
    let copy = build_steps("s1");

    // As `note save` does it: under the lock, the key, and then the file.
    let mut files = served.files.lock().await;
    let index = files.as_mut().unwrap();
    index.add_note(copy.key().into(), note_file());
    let text = copy.text.clone().into_bytes();
    put_virtual(index, &served.dir, &note_file(), text)
        .await
        .unwrap();
    drop(files);
    fake.ingest(WriteItem::Note {
        note: &copy,
        record: None,
    })
    .await
    .unwrap();
    let hits = served
        .search("build steps", &subtree("memory/notes"), top(10))
        .await
        .unwrap();

    let placed = files_under(&served, "memory");
    served.stop().await;
    let paths: Vec<String> = hits.iter().map(|hit| hit.path.to_string()).collect();
    assert_eq!(paths, ["local/memories/build-steps.md"]);
    assert!(placed.is_empty(), "{placed:?}");
}
