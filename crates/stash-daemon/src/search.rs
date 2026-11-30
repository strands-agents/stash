//! The `Search` command's dispatch: parse each `--path` into a scope, resolve
//! it against the sources of a mount, and shape the hits into wire
//! [`SearchResult`]s with absolute paths, so `cat` on a hit works. Each hit is
//! written before the search returns, so the file exists when the client
//! reads the reply.

use std::num::NonZeroUsize;
use std::path::Path;

use stash_backend::{BackendErrorKind, Capability, SessionId, shown};
use stash_path::{BackendScope, MountRoot, PathError, StashDirPath, StashScope};

use crate::control::{Hit, SearchResult};
use crate::telemetry::{Classified, Content};
use stash_core::{Index, MountDir, SourceSpec};
use tokio::sync::Mutex;

/// What `run_search` answers: one [`SearchResult`] for each request, and what each
/// source returned and showed, for the content counters.
#[derive(Debug)]
pub(crate) struct Answered {
    pub(crate) results: Vec<SearchResult>,
    pub(crate) content: Vec<Content>,
}

/// A search that failed on one path, and what the paths before it returned. The
/// bytes that the failing path itself retrieved are not counted, and no path
/// surfaced any.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) message: String,
    pub(crate) kind: BackendErrorKind,
    pub(crate) content: Vec<Content>,
}

/// Search every `--path` against `sources`, and write each hit into `files`
/// and `dir`, one [`SearchResult`] for each request. A path that fails ends the
/// search, and `Failed` keeps what the paths before it returned. No path
/// returns a note of `own_session` ([`stash_core::search`]).
pub(crate) async fn run_search(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    query: &str,
    paths: &[String],
    top_k: NonZeroUsize,
    dir: &MountDir,
    own_session: Option<(&str, &SessionId)>,
) -> Result<Answered, Failed> {
    let mut results = Vec::with_capacity(paths.len());
    // Each source that searched, with the index of its result.
    let mut taken: Vec<(usize, Content)> = Vec::new();
    // Each request once: `/a/b/` and `a/b` are one request, and so are the
    // root of a source and the root with `*`.
    let mut searched: Vec<(usize, BackendScope)> = Vec::new();
    for raw in paths {
        let routed = parse_search_path(raw)
            .ok()
            .and_then(|scope| stash_core::route(sources, &scope));
        if let Some(routed) = routed {
            if searched.contains(&routed) {
                continue;
            }
            searched.push(routed);
        }
        match search_path(sources, files, query, raw, top_k, dir, own_session).await {
            Ok((result, content)) => {
                taken.extend(content.map(|content| (results.len(), content)));
                results.push(result);
            }
            Err(Classified { kind, message }) => {
                let content = taken.into_iter().map(|(_, content)| content).collect();
                return Err(Failed {
                    message,
                    kind,
                    content,
                });
            }
        }
    }
    let shown = listed_bytes(&results);
    let content = taken
        .into_iter()
        .map(|(at, content)| Content {
            surfaced_bytes: shown.get(at).copied().unwrap_or_default(),
            ..content
        })
        .collect();
    Ok(Answered { results, content })
}

/// The bytes of preview text that the `stash search` listing shows for each
/// of `results`, within the budget that it shares over every `--path`.
fn listed_bytes(results: &[SearchResult]) -> Vec<u64> {
    let mut shown = shown::budget_previews(
        results
            .iter()
            .flat_map(|result| &result.hits)
            .map(|hit| hit.preview.as_str()),
    )
    .into_iter();
    results
        .iter()
        .map(|result| {
            shown
                .by_ref()
                .take(result.hits.len())
                .map(|preview| preview.text().len() as u64)
                .sum()
        })
        .collect()
}

/// One `--path`: its result, and what the source returned and showed when it
/// searched. A path that fails before it reaches a source is logged here;
/// `stash_core::search` logs each later failure.
async fn search_path(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    query: &str,
    raw: &str,
    top_k: NonZeroUsize,
    dir: &MountDir,
    own_session: Option<(&str, &SessionId)>,
) -> Result<(SearchResult, Option<Content>), Classified> {
    let mount_point = &dir.root;
    let not_sent = |error: &Classified| tracing::warn!("search failed: {}", error.message);
    let visible_scope = parse_search_path(raw)
        .map_err(|e| {
            Classified::from(format!(
                "bad path {raw:?}: {e}. Give a path inside the mount that starts with \
                 a mount root, for example /agentcore-memory/<source>/..."
            ))
        })
        .inspect_err(not_sent)?;
    let (index, source) = stash_core::route(sources, &visible_scope)
        .and_then(|(index, _)| Some((index, sources.get(index)?)))
        .ok_or_else(|| {
            Classified::from(unknown_path(
                raw,
                sources.iter().map(|source| source.root.clone()),
            ))
        })
        .inspect_err(not_sent)?;
    let mount = source.root.to_string();
    if !source.source.can(Capability::Search) {
        let result = SearchResult {
            raw_path: raw.to_owned(),
            hits: Vec::new(),
            note: Some(no_search(&source.root, mount_point)),
            mount,
        };
        return Ok((result, None));
    }
    let searched = stash_core::search(
        sources,
        files,
        dir,
        query,
        &visible_scope,
        top_k,
        own_session,
    )
    .await
    .map_err(|e| Classified {
        kind: e.kind,
        message: format!("search failed for {raw:?}: {e}"),
    })?;
    // `run_search` counts what the listing shows, over every path.
    let content = Content {
        source: index,
        retrieved_bytes: searched.retrieved_bytes,
        surfaced_bytes: 0,
    };
    let result = SearchResult {
        raw_path: raw.to_owned(),
        mount,
        hits: searched
            .hits
            .into_iter()
            .map(|hit| Hit {
                path: absolute(mount_point, &hit.path.to_string()),
                preview: hit.preview,
                score: hit.score,
            })
            .collect(),
        note: None,
    };
    Ok((result, Some(content)))
}

/// Parse a raw search path as a complete VFS scope. A trailing `*`/`/*` makes
/// the scope recursive.
fn parse_search_path(raw: &str) -> Result<StashScope, PathError> {
    let trimmed = raw.trim_matches('/');
    let (core, recursive) = match trimmed
        .strip_suffix("/*")
        .or_else(|| trimmed.strip_suffix('*'))
    {
        Some(rest) => (rest.trim_end_matches('/'), true),
        None => (trimmed, false),
    };
    if core.is_empty() {
        return Err(PathError::EmptyFilePath);
    }

    let path = StashDirPath::parse(core)?;
    Ok(if recursive {
        StashScope::Subtree(path)
    } else {
        StashScope::Exact(path)
    })
}

fn unknown_path(raw: &str, available: impl IntoIterator<Item = MountRoot>) -> String {
    let roots = available
        .into_iter()
        .map(|root| root.to_string())
        .collect::<Vec<_>>();
    if roots.is_empty() {
        return format!(
            "path {raw:?} cannot be routed because this filesystem serves no mounts \
             (check the config's sources)"
        );
    }

    let available = roots
        .iter()
        .map(|root| format!("/{root}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "path {raw:?} is outside every configured mount root. Available: {available}. \
         Search paths must start with a complete mount root"
    )
}

/// Join a rendered VFS path onto the host mount point.
fn absolute(mount_point: &Path, rendered: &str) -> String {
    mount_point
        .join(rendered.trim_start_matches('/'))
        .to_string_lossy()
        .into_owned()
}

/// The note for a source with no search: its files are on the mount, so the
/// agent reads them there.
fn no_search(mount: &MountRoot, mount_point: &Path) -> String {
    format!(
        "{mount} has no search. Browse its files locally: ls, cat, or grep {}",
        absolute(mount_point, &format!("{mount}/"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use stash_path::PathSegment;

    fn parse(raw: &str) -> StashScope {
        parse_search_path(raw).expect("valid search path")
    }

    #[test]
    fn a_mount_root_is_an_exact_vfs_scope() {
        assert_eq!(
            parse("/agentcore-memory/memory"),
            StashScope::Exact(StashDirPath::parse("agentcore-memory/memory").unwrap())
        );
    }

    #[test]
    fn a_leading_slash_is_ignored() {
        assert_eq!(
            parse("/agentcore-memory/memory"),
            parse("agentcore-memory/memory")
        );
    }

    #[test]
    fn a_complete_recursive_path_stays_in_vfs_coordinates() {
        assert_eq!(
            parse("/agentcore-memory/team/actor/alice/*"),
            StashScope::Subtree(StashDirPath::parse("agentcore-memory/team/actor/alice").unwrap())
        );
    }

    #[test]
    fn a_path_without_a_star_is_exact() {
        assert_eq!(
            parse("agentcore-memory/memory/actor/alice"),
            StashScope::Exact(StashDirPath::parse("agentcore-memory/memory/actor/alice").unwrap())
        );
    }

    #[test]
    fn a_trailing_star_makes_the_scope_recursive() {
        for raw in [
            "agentcore-memory/memory/actor/alice/*",
            "agentcore-memory/memory/actor/alice*",
        ] {
            assert_eq!(
                parse(raw),
                StashScope::Subtree(
                    StashDirPath::parse("agentcore-memory/memory/actor/alice").unwrap()
                ),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_star_at_the_mount_root_is_a_recursive_vfs_scope() {
        assert_eq!(
            parse("agentcore-memory/memory/*"),
            StashScope::Subtree(StashDirPath::parse("agentcore-memory/memory").unwrap())
        );
    }

    #[test]
    fn a_missing_path_is_an_error() {
        assert_eq!(parse_search_path(""), Err(PathError::EmptyFilePath));
        assert_eq!(parse_search_path("/"), Err(PathError::EmptyFilePath));
        assert_eq!(parse_search_path("/*"), Err(PathError::EmptyFilePath));
    }

    #[test]
    fn a_malformed_path_is_an_error() {
        assert!(matches!(
            parse_search_path("agentcore-memory/memory/a/../b"),
            Err(PathError::DotName(_))
        ));
    }

    #[test]
    fn an_unroutable_path_lists_the_complete_mount_root() {
        let roots = [MountRoot::under(
            StashDirPath::parse("agentcore-memory").unwrap(),
            PathSegment::new("team-memory").unwrap(),
        )];
        let msg = unknown_path("/team-memory/*", roots);
        assert!(msg.contains("/agentcore-memory/team-memory"), "{msg}");
    }

    #[test]
    fn an_unroutable_path_lists_every_mount_without_guessing() {
        let roots = [
            MountRoot::from_segment(PathSegment::new("memory").unwrap()),
            MountRoot::from_segment(PathSegment::new("source").unwrap()),
        ];
        let msg = unknown_path("/ghost", roots);
        assert!(msg.contains("memory"), "{msg}");
        assert!(msg.contains("source"), "{msg}");
        assert!(!msg.contains("try --path"), "must not guess: {msg}");
    }

    #[test]
    fn an_unroutable_path_with_no_mounts_points_at_the_config() {
        let msg = unknown_path("/x", []);
        assert!(msg.contains("no mounts"), "{msg}");
        assert!(msg.contains("config"), "{msg}");
    }

    #[test]
    fn an_absolute_path_is_joined_without_doubling_slashes() {
        assert_eq!(
            absolute(Path::new("/mnt/x"), "memory/a.md"),
            "/mnt/x/memory/a.md"
        );
        assert_eq!(
            absolute(Path::new("/mnt/x/"), "/memory/a.md"),
            "/mnt/x/memory/a.md"
        );
    }

    use stash_backend::testing::FakeSource;
    use stash_core::SourceSpec;
    use stash_core::testing::Served;

    /// A mount directory for a search that writes no file.
    fn not_written() -> MountDir {
        MountDir {
            root: "/tmp/m".into(),
            manifest: "/tmp/m.projection.json".into(),
        }
    }

    fn fake() -> Arc<FakeSource> {
        Arc::new(
            FakeSource::under(
                StashDirPath::parse("agentcore-memory").expect("valid source root"),
                "memory",
            )
            .with_file("notes.md", "mem-1", b"hello world")
            .with_file("sub/deep.md", "mem-deep", b"deep bytes"),
        )
    }

    /// `fake`, listed whole, written into a new folder.
    async fn served(fake: &Arc<FakeSource>) -> Served {
        Served::of(vec![SourceSpec::new(
            fake.root(),
            fake.clone(),
            stash_backend::HydrationPlan::list_all(),
        )])
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeat_search_reaches_the_backend_again_and_gives_absolute_paths() {
        let fake = fake();
        let served = served(&fake).await;
        let paths = ["agentcore-memory/memory".to_string()];
        let top_k = NonZeroUsize::new(10).unwrap();

        let first = run_search(
            &served.sources,
            &served.files,
            "q",
            &paths,
            top_k,
            &served.dir,
            None,
        )
        .await
        .expect("search");

        assert!(
            !first.results[0].hits.is_empty(),
            "the fake has files to find"
        );
        // Every hit must be absolute, or `cat` on it would fail.
        let under = served.dir.root.join("agentcore-memory/memory");
        for hit in &first.results[0].hits {
            assert!(
                hit.path.starts_with(under.to_str().expect("a UTF-8 path")),
                "not an absolute mount path: {}",
                hit.path
            );
        }
        run_search(
            &served.sources,
            &served.files,
            "q",
            &paths,
            top_k,
            &served.dir,
            None,
        )
        .await
        .expect("search");
        assert_eq!(fake.search_calls(), 2, "two searches, two backend calls");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_spelling_of_one_path_is_searched_once_and_answered_once() {
        let fake = fake();
        let served = served(&fake).await;
        let paths = [
            "/agentcore-memory/memory",
            "agentcore-memory/memory",
            "/agentcore-memory/memory/",
            "/agentcore-memory/memory/*",
            "/agentcore-memory/memory/sub",
            "agentcore-memory/memory/sub/",
            "/agentcore-memory/memory/sub/*",
            "agentcore-memory/memory/sub/*",
        ]
        .map(String::from);

        let answered = run_search(
            &served.sources,
            &served.files,
            "q",
            &paths,
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect("search");

        let answered: Vec<&str> = (answered.results.iter())
            .map(|result| result.raw_path.as_str())
            .collect();
        assert_eq!(
            answered,
            [
                "/agentcore-memory/memory",
                "/agentcore-memory/memory/sub",
                "/agentcore-memory/memory/sub/*"
            ],
            "the first spelling of each request, in the order given; the root \
             of a source is one request with or without `*`"
        );
        assert_eq!(fake.search_calls(), 3, "one backend call for each request");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_writes_its_hits_before_it_returns() {
        let fake = fake();
        let served = served(&fake).await;
        let paths = ["agentcore-memory/memory".to_string()];

        let results = run_search(
            &served.sources,
            &served.files,
            "q",
            &paths,
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect("search");

        assert!(
            !results.results[0].hits.is_empty(),
            "the fake has files to find"
        );
        assert!(
            results.results[0]
                .hits
                .iter()
                .all(|hit| Path::new(&hit.path).is_file()),
            "{:?}",
            results.results[0].hits
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_path_is_reported_without_reaching_the_backend() {
        let fake = fake();
        let served = served(&fake).await;

        // `..` is rejected, so a traversal cannot reach the backend.
        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["agentcore-memory/memory/a/../b".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect_err("a bad path fails")
        .message;

        assert!(error.contains("bad path"), "{error}");
        assert_eq!(fake.search_calls(), 0, "the backend was not asked");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relative_path_names_its_bad_part_and_the_expected_form() {
        let fake = fake();
        let served = served(&fake).await;

        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["./a".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect_err("a relative path fails")
        .message;

        assert!(error.contains(r#"name ".""#), "names the bad part: {error}");
        assert!(
            error.contains("/agentcore-memory/<source>/"),
            "gives the expected form: {error}"
        );
        assert!(!error.contains("DotName("), "no Debug form: {error}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_outside_every_mount_lists_the_complete_roots() {
        let fake = fake();
        let served = served(&fake).await;

        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["ghost/actor/alice".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect_err("an unroutable path fails")
        .message;

        assert!(
            error.contains("outside every configured mount root"),
            "{error}"
        );
        assert!(
            error.contains("/agentcore-memory/memory"),
            "names the complete available root: {error}"
        );
    }

    /// A source with tools and no search, as an `mcp` source is.
    struct NoSearch;

    #[async_trait::async_trait]
    impl stash_backend::AnySource for NoSearch {
        fn can(&self, capability: Capability) -> bool {
            capability == Capability::Invoke
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_with_no_search_gets_a_note_and_the_other_paths_still_search() {
        let fake = fake();
        let tools = MountRoot::under(
            StashDirPath::parse("mcp").unwrap(),
            PathSegment::new("deepwiki").unwrap(),
        );
        let served = Served::of(vec![
            SourceSpec::new(
                fake.root(),
                fake.clone(),
                stash_backend::HydrationPlan::list_all(),
            ),
            SourceSpec::new(
                tools,
                Arc::new(NoSearch),
                stash_backend::HydrationPlan::default(),
            ),
        ])
        .await;
        let paths = [
            "/mcp/deepwiki/*".to_string(),
            "agentcore-memory/memory".to_string(),
        ];

        let searched = run_search(
            &served.sources,
            &served.files,
            "q",
            &paths,
            NonZeroUsize::new(10).unwrap(),
            &not_written(),
            None,
        )
        .await
        .expect("a source with no search is not an error");

        let note = &searched.results[0];
        assert!(note.hits.is_empty());
        assert_eq!(
            note.note.as_deref(),
            Some(
                "mcp/deepwiki has no search. Browse its files locally: ls, cat, or grep /tmp/m/mcp/deepwiki/"
            )
        );
        assert!(
            !searched.results[1].hits.is_empty(),
            "the other path searched"
        );
        assert_eq!(searched.results[1].note, None);
        assert_eq!(fake.search_calls(), 1);
    }

    /// A source whose search fails with the backend's own error.
    struct FailingSearch(stash_backend::BackendError);

    #[async_trait::async_trait]
    impl stash_backend::AnySource for FailingSearch {
        fn can(&self, capability: Capability) -> bool {
            capability == Capability::Search
        }

        async fn search(
            &self,
            _request: &stash_backend::SearchRequest,
        ) -> stash_backend::Result<Vec<stash_backend::Scored<stash_backend::BackendEntry>>>
        {
            Err(self.0.clone())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_fails_names_the_path_and_the_backends_words() {
        let root = MountRoot::under(
            StashDirPath::parse("gateway/aws-context").unwrap(),
            PathSegment::new("graph").unwrap(),
        );
        let served = Served::of(vec![SourceSpec::new(
            root,
            Arc::new(FailingSearch(
                stash_backend::BackendError::validation()
                    .with_code("Missing required field(s): 'searchType'"),
            )),
            stash_backend::HydrationPlan::default(),
        )])
        .await;

        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["/gateway/aws-context/graph/*".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &not_written(),
            None,
        )
        .await
        .expect_err("the backend failed")
        .message;

        assert_eq!(
            error,
            "search failed for \"/gateway/aws-context/graph/*\": invalid request \
             (internal) (Missing required field(s): 'searchType')"
        );
    }

    fn listed(previews: &[&str]) -> SearchResult {
        SearchResult {
            raw_path: "/agentcore-memory/memory/*".into(),
            mount: "agentcore-memory/memory".into(),
            hits: previews
                .iter()
                .map(|preview| Hit {
                    path: "/m/agentcore-memory/memory/a.md".into(),
                    preview: (*preview).into(),
                    score: None,
                })
                .collect(),
            note: None,
        }
    }

    #[test]
    fn a_search_surfaces_the_previews_that_the_listing_shows_within_its_budget_over_every_path() {
        let big = "b".repeat(shown::LISTING_BUDGET_CHARS - 10);
        let results = [
            listed(&[&big, "tiny"]),
            listed(&["# Second\nbody"]),
            listed(&[]),
        ];

        assert_eq!(
            listed_bytes(&results),
            [big.len() as u64 + 4, "# Second".len() as u64, 0],
            "the first path fits the budget, and the next path shows its first line"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_fails_on_a_later_path_surfaces_nothing_for_the_paths_before_it() {
        let fake = fake();
        let graph = MountRoot::under(
            StashDirPath::parse("gateway/aws-context").unwrap(),
            PathSegment::new("graph").unwrap(),
        );
        let served = Served::of(vec![
            SourceSpec::new(
                fake.root(),
                fake.clone(),
                stash_backend::HydrationPlan::list_all(),
            ),
            SourceSpec::new(
                graph,
                Arc::new(FailingSearch(stash_backend::BackendError::validation())),
                stash_backend::HydrationPlan::default(),
            ),
        ])
        .await;

        let failed = run_search(
            &served.sources,
            &served.files,
            "q",
            &[
                "agentcore-memory/memory".to_string(),
                "/gateway/aws-context/graph/*".to_string(),
            ],
            NonZeroUsize::new(10).unwrap(),
            &not_written(),
            None,
        )
        .await
        .expect_err("the second path failed");

        assert_eq!(failed.content.len(), 1, "{:?}", failed.content);
        assert!(failed.content[0].retrieved_bytes > 0);
        assert_eq!(
            failed.content[0].surfaced_bytes, 0,
            "the CLI prints no hit of a failed search"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_call_logs_its_source_scope_top_k_hits_bytes_and_time() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let fake = Arc::new(
            FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "logged")
                .with_file("notes.md", "mem-1", b"hello world")
                .with_file("sub/deep.md", "mem-deep", b"deep bytes"),
        );
        let served = served(&fake).await;

        run_search(
            &served.sources,
            &served.files,
            "q",
            &["/agentcore-memory/logged/sub/*".to_string()],
            NonZeroUsize::new(7).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect("search");

        let lines = stash_telemetry::testing::lines_with("agentcore-memory/logged:");
        let [line] = lines.as_slice() else {
            panic!("one line for one call: {lines:?}");
        };
        let prefix =
            "INFO agentcore-memory/logged: search /sub/* (top_k 7): 1 hit(s), 10 bytes in ";
        let took = line
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(" ms"));
        assert!(took.is_some_and(|ms| ms.parse::<u128>().is_ok()), "{line}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_search_logs_the_whole_message_once_and_returns_it_cut() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let message = format!(
            "AccessDeniedException: User: arn:aws:sts::123456789012:assumed-role/reader/s is \
             not authorized to perform: bedrock-agentcore:RetrieveMemoryRecords on resource: \
             {} because no identity-based policy allows the action",
            crate::test_config::MEMORY_ARN
        );
        assert!(
            message.chars().count() > 200,
            "the message is longer than 200 characters"
        );
        let root = MountRoot::under(
            StashDirPath::parse("agentcore-memory").unwrap(),
            PathSegment::new("refused").unwrap(),
        );
        let served = Served::of(vec![SourceSpec::new(
            root,
            Arc::new(FailingSearch(
                stash_backend::BackendError::access_denied().with_code(&message),
            )),
            stash_backend::HydrationPlan::default(),
        )])
        .await;

        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["/agentcore-memory/refused/*".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &not_written(),
            None,
        )
        .await
        .expect_err("the source refused")
        .message;

        let cut: String = message.chars().take(200).collect();
        assert_eq!(
            error,
            format!("search failed for \"/agentcore-memory/refused/*\": access denied ({cut}…)")
        );
        let lines = stash_telemetry::testing::lines_with(&message);
        let [line] = lines.as_slice() else {
            panic!("one line for one failure: {lines:?}");
        };
        let prefix = "WARN agentcore-memory/refused: search /* (top_k 10) failed in ";
        let suffix = format!(" ms: access denied ({message})");
        let took = line
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(&suffix));
        assert!(took.is_some_and(|ms| ms.parse::<u128>().is_ok()), "{line}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_that_fails_before_it_reaches_a_source_logs_one_warning() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let fake = fake();
        let served = served(&fake).await;

        for raw in ["agentcore-memory/memory/a/../unlogged", "/ghost/unlogged"] {
            let error = run_search(
                &served.sources,
                &served.files,
                "q",
                &[raw.to_string()],
                NonZeroUsize::new(10).unwrap(),
                &served.dir,
                None,
            )
            .await
            .expect_err("the path fails")
            .message;

            assert_eq!(
                stash_telemetry::testing::lines_with(raw),
                [format!("WARN search failed: {error}")]
            );
        }
        assert_eq!(fake.search_calls(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_search_whose_hits_cannot_be_written_logs_one_warning() {
        let _watch = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let fake = Arc::new(
            FakeSource::under(
                StashDirPath::parse("agentcore-memory").unwrap(),
                "unwritable",
            )
            .with_file("notes.md", "mem-1", b"hello world"),
        );
        let served = Served::of(vec![SourceSpec::new(
            fake.root(),
            fake.clone(),
            stash_backend::HydrationPlan::default(),
        )])
        .await;
        // A manifest that does not parse stops each write into the mount.
        std::fs::write(&served.dir.manifest, b"not json").unwrap();

        let error = run_search(
            &served.sources,
            &served.files,
            "q",
            &["/agentcore-memory/unwritable/*".to_string()],
            NonZeroUsize::new(10).unwrap(),
            &served.dir,
            None,
        )
        .await
        .expect_err("the hit cannot be written")
        .message;
        let warnings: Vec<String> =
            stash_telemetry::testing::lines_with("agentcore-memory/unwritable:")
                .into_iter()
                .filter(|line| line.starts_with("WARN"))
                .collect();
        assert_eq!(
            warnings,
            [format!(
                "WARN agentcore-memory/unwritable: the hits of a search were not written: {}",
                error
                    .strip_prefix("search failed for \"/agentcore-memory/unwritable/*\": ")
                    .unwrap()
            )]
        );
    }
}
