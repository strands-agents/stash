//! The `SessionStart` digest of a mount, and the warm-up of a serving mount
//! from the prose of an attached workspace.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use stash_backend::{Capability, RESULTS_FOLDER};
use stash_core::{HydrationIssue, Index, SourceSpec};
use stash_path::StashScope;

use crate::control::{FolderFiles, SourceMap};
use crate::mount::Mount;
use crate::workspace::WorkspaceQuery;

/// The most hits of one workspace query in one source.
const WORKSPACE_QUERY_RESULTS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(9);

/// How many folders of a source the digest names, most files first. The
/// session reads the digest before it asks anything, so the rest is a count.
const FOLDERS_NAMED: usize = 8;

/// The deepest folder that the digest names, in segments under the source
/// root. A deeper file counts in its folder at this depth, so that one session
/// does not take a line of its own.
const FOLDER_DEPTH: usize = 3;

/// The depth for tool results, `_tools_results/<tool>/`, so that each tool
/// takes one line and each call does not.
const RESULTS_DEPTH: usize = 2;

/// How many of the records with keywords that the agent used last give the
/// keywords of the digest. The digest says what the mount is about now, not all it holds.
const RECENT_FILES: usize = 100;

/// The most keywords on the line of the mount.
const MOUNT_WORDS: usize = 15;

/// The most keywords on the line of one folder.
const FOLDER_WORDS: usize = 5;

/// The sources that can search, each with what did not load at start. The
/// digest tells the agent to search each source that it names, so it names no
/// other source. [`current`] adds what each one holds.
pub(crate) fn digest(issues: &[HydrationIssue], sources: &[SourceSpec]) -> Vec<SourceMap> {
    let mut digest: Vec<SourceMap> = sources
        .iter()
        .filter(|spec| spec.source.can(Capability::Search))
        .map(|spec| SourceMap {
            root: spec.root.to_string(),
            records: 0,
            folders: Vec::new(),
            other_files: 0,
            failures: Vec::new(),
        })
        .collect();
    for issue in issues {
        let root = issue.mount.to_string();
        let Some(source) = digest.iter_mut().find(|source| source.root == root) else {
            continue;
        };
        // The daemon log has the whole error. The session reads this text
        // before it asks anything, so the error is clipped.
        source
            .failures
            .push(format!("{} failed: {}", issue.step, issue.error.clipped()));
    }
    digest
}

/// The digest of `mount` as its files are now: for each source, how many files
/// it holds and in which folders, and the keywords of the files that the agent
/// used last, for the mount and for each named folder. It reads the `Index`,
/// because a list of the queries that hydration answered goes stale as the
/// mount serves.
pub(crate) async fn current(mount: &Mount) -> Current {
    let mut digest = mount.hydration.clone();
    let files = mount.files.lock().await;
    let Some(index) = files.as_ref() else {
        return Current {
            sources: digest,
            words: Vec::new(),
        };
    };
    for source in &mut digest {
        if let Some(position) = position_of(&mount.sources, &source.root) {
            map(index, position, source);
        }
    }
    let words = words(index, &mount.sources, &mut digest);
    Current {
        sources: digest,
        words,
    }
}

/// What [`current`] gives for one mount.
#[derive(Debug, Default)]
pub(crate) struct Current {
    pub(crate) sources: Vec<SourceMap>,
    pub(crate) words: Vec<String>,
}

fn position_of(sources: &[SourceSpec], root: &str) -> Option<usize> {
    sources
        .iter()
        .position(|spec| spec.root.to_string() == root)
}

/// The folder of the digest that holds `path`, under the source root `prefix`
/// (`agentcore-memory/team/`): its parent, cut at [`FOLDER_DEPTH`], or at
/// [`RESULTS_DEPTH`] for a tool result.
fn folder_of(prefix: &str, path: &str) -> String {
    let relative = path.strip_prefix(prefix).unwrap_or(path);
    let parent = relative.rsplit_once('/').map_or("", |(parent, _)| parent);
    let depth = if parent.split('/').next() == Some(RESULTS_FOLDER) {
        RESULTS_DEPTH
    } else {
        FOLDER_DEPTH
    };
    parent.split('/').take(depth).collect::<Vec<_>>().join("/")
}

/// Fill `source` with the files that `index` holds for the source at
/// `position`, grouped by folder.
fn map(index: &Index, position: usize, source: &mut SourceMap) {
    let prefix = format!("{}/", source.root);
    let mut folders: HashMap<String, usize> = HashMap::new();
    for path in index.records_of(position) {
        *folders
            .entry(folder_of(&prefix, &path.to_string()))
            .or_default() += 1;
    }
    let mut folders: Vec<FolderFiles> = folders
        .into_iter()
        .map(|(path, files)| FolderFiles {
            path,
            files,
            words: Vec::new(),
        })
        .collect();
    folders.sort_by(|a, b| b.files.cmp(&a.files).then_with(|| a.path.cmp(&b.path)));
    source.records = folders.iter().map(|folder| folder.files).sum();
    source.other_files = folders
        .iter()
        .skip(FOLDERS_NAMED)
        .map(|folder| folder.files)
        .sum();
    folders.truncate(FOLDERS_NAMED);
    source.folders = folders;
}

/// The keywords of the `RECENT_FILES` records that the agent used last, the
/// latest first: for the mount, and for each named folder of `digest` the ones
/// that at most half of the folders hold, so that a folder line names what
/// sets it apart.
fn words(index: &Index, sources: &[SourceSpec], digest: &mut [SourceMap]) -> Vec<String> {
    let mut mount = Tally::default();
    let mut folders: HashMap<(usize, String), Tally> = HashMap::new();
    // A listed record has no words, so it does not take one of the places.
    let searched = index
        .recent()
        .filter(|file| !file.words.is_empty())
        .take(RECENT_FILES);
    for file in searched {
        let Some(spec) = sources.get(file.source) else {
            continue;
        };
        let folder = folder_of(&format!("{}/", spec.root), &file.path.to_string());
        let tally = folders.entry((file.source, folder)).or_default();
        for word in file.words {
            mount.add(word);
            tally.add(word);
        }
    }
    let held: Vec<&Tally> = folders.values().filter(|tally| !tally.is_empty()).collect();
    let spread = |word: &str| held.iter().filter(|tally| tally.holds(word)).count();
    for source in digest.iter_mut() {
        let Some(position) = position_of(sources, &source.root) else {
            continue;
        };
        for folder in &mut source.folders {
            if let Some(tally) = folders.get(&(position, folder.path.clone())) {
                // One folder has nothing to be set apart from.
                folder.words = tally.top(FOLDER_WORDS, |word| {
                    held.len() < 2 || spread(word) * 2 <= held.len()
                });
            }
        }
    }
    mount.top(MOUNT_WORDS, |_| true)
}

/// Words in the order that they were first seen, each once. The records come
/// used last first, so the words of the latest search come first.
#[derive(Default)]
struct Tally {
    words: Vec<Arc<str>>,
}

impl Tally {
    fn add(&mut self, word: &Arc<str>) {
        if !self.words.contains(word) {
            self.words.push(word.clone());
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    fn holds(&self, word: &str) -> bool {
        self.words.iter().any(|known| &**known == word)
    }

    /// The first `limit` words that `keep` lets through.
    fn top(&self, limit: usize, keep: impl Fn(&str) -> bool) -> Vec<String> {
        self.words
            .iter()
            .filter(|word| keep(word))
            .take(limit)
            .map(|word| word.to_string())
            .collect()
    }
}

/// Search the whole of each source that warms from a workspace with each of
/// `queries`. Each hit is on disk before `search` returns, so the next digest
/// counts it. `stash_core::search` logs each search that fails.
/// Returns how many hits the searches placed.
// shortcut: the warm-up from a workspace is not an operation, so only its backend
// requests are counted; make it a `hydrate` operation when it needs figures of its own.
pub(crate) async fn warm(mount: &Mount, queries: &[WorkspaceQuery]) -> usize {
    let mut placed = 0;
    for spec in mount
        .sources
        .iter()
        .filter(|spec| spec.source.warms_from_workspace())
    {
        let scope = StashScope::Subtree(spec.root.path().clone());
        for query in queries {
            let hits = stash_core::search(
                &mount.sources,
                &mount.files,
                &mount.dir,
                &query.text,
                &scope,
                WORKSPACE_QUERY_RESULTS,
                None,
            )
            .await;
            placed += hits.map_or(0, |hits| hits.hits.len());
        }
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    use stash_backend::HydrationPlan;
    use stash_backend::testing::FakeSource;
    use stash_core::testing::Served;
    use stash_path::StashDirPath;
    use stash_telemetry::Recorder;

    use crate::test_config::{config, memory};

    fn fake(kind: &str, name: &str) -> Arc<FakeSource> {
        let fake = FakeSource::under(StashDirPath::parse(kind).unwrap(), name).with_file(
            "notes.md",
            "mem-1",
            b"hello world",
        );
        Arc::new(if kind == "agentcore-memory" {
            fake.warmed_by_workspace()
        } else {
            fake
        })
    }

    fn query(text: &str) -> WorkspaceQuery {
        WorkspaceQuery {
            file: PathBuf::from("/workspace/README.md"),
            text: text.to_string(),
        }
    }

    /// `fakes` served, as the actor of a mount holds them, with the digest of
    /// their hydration.
    async fn mount(fakes: &[&Arc<FakeSource>]) -> (Mount, Served) {
        mount_with(fakes, HydrationPlan::list_all, stash_core::testing::LIMITS).await
    }

    /// [`mount`], with `plan` for each source and a budget of `limits`.
    async fn mount_with(
        fakes: &[&Arc<FakeSource>],
        plan: fn() -> HydrationPlan,
        limits: stash_core::Limits,
    ) -> (Mount, Served) {
        let specs = || -> Vec<SourceSpec> {
            fakes
                .iter()
                .map(|fake| SourceSpec::new(fake.root(), Arc::clone(*fake) as _, plan()))
                .collect()
        };
        let (served, report) = Served::reporting(specs(), Vec::new(), limits).await;
        let mut cfg = config("", &[memory("memory", "")]);
        cfg.mount_point = served.dir.root.clone();
        let mount = Mount {
            config: cfg,
            dir: served.dir.clone(),
            hydration: digest(&report, &served.sources),
            sources: specs(),
            source_states: Vec::new(),
            files: Arc::new(tokio::sync::Mutex::new(served.files.lock().await.take())),
            sync: Arc::new(stash_sync::SyncEngine::new(
                stash_sync::Queue::new(served.dir.root.with_extension("queue")),
                tokio::sync::watch::channel(0).1,
                Vec::new(),
                Arc::new(stash_sync::SystemClock),
                stash_sync::SyncOptions::default(),
            )),
            recorder: Recorder::default(),
            labels: Vec::new(),
            store: None,
        };
        (mount, served)
    }

    fn folder(path: &str, files: usize) -> FolderFiles {
        FolderFiles {
            path: path.to_string(),
            files,
            words: Vec::new(),
        }
    }

    #[tokio::test]
    async fn the_digest_names_each_source_that_searches_with_what_it_holds() {
        let one = fake("agentcore-memory", "one");
        let (mount, _served) = mount(&[&one]).await;

        let digest = current(&mount).await.sources;

        assert_eq!(digest.len(), 1);
        assert_eq!(digest[0].root, "agentcore-memory/one");
        assert_eq!(digest[0].records, 1);
        assert_eq!(digest[0].folders, [folder("", 1)]);
        assert!(digest[0].failures.is_empty());
    }

    #[tokio::test]
    async fn the_digest_does_not_name_a_source_that_cannot_search() {
        let searches = fake("agentcore-memory", "one");
        let lists = Arc::new(
            FakeSource::under(StashDirPath::parse("plugin").unwrap(), "two").without_search(),
        );
        let (mount, _served) = mount(&[&searches, &lists]).await;

        let digest = current(&mount).await.sources;

        let roots: Vec<&str> = digest.iter().map(|source| source.root.as_str()).collect();
        assert_eq!(roots, ["agentcore-memory/one"]);
    }

    #[tokio::test]
    async fn a_file_that_a_search_placed_after_the_start_is_in_the_next_digest() {
        let one = fake("agentcore-memory", "one");
        let (mount, _served) =
            mount_with(&[&one], HydrationPlan::default, stash_core::testing::LIMITS).await;
        assert_eq!(
            current(&mount).await.sources[0].records,
            0,
            "the plan loads nothing"
        );

        warm(&mount, &[query("hello")]).await;

        assert_eq!(current(&mount).await.sources[0].records, 1);
    }

    #[tokio::test]
    async fn the_digest_does_not_count_a_file_that_the_budget_left_out() {
        let fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one")
            .with_file("a/x.md", "mem-a", &[b'x'; 600])
            .with_file("b/y.md", "mem-b", &[b'y'; 600]);
        let one = Arc::new(fake);
        let limits = stash_core::Limits {
            max_bytes: 1000,
            ..stash_core::testing::LIMITS
        };
        let (mount, _served) = mount_with(&[&one], HydrationPlan::list_all, limits).await;

        let digest = current(&mount).await.sources;

        assert_eq!(digest[0].records, 1, "{:?}", digest[0].folders);
        assert_eq!(digest[0].folders.len(), 1);
    }

    #[tokio::test]
    async fn a_deep_file_counts_in_its_folder_at_the_named_depth() {
        let fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one")
            .with_file("s/1/2/3/4/deep.md", "mem-deep", b"d");
        let (mount, _served) = mount(&[&Arc::new(fake)]).await;

        assert_eq!(
            current(&mount).await.sources[0].folders,
            [folder("s/1/2", 1)]
        );
    }

    #[tokio::test]
    async fn the_results_of_one_tool_count_in_one_folder() {
        let fake = FakeSource::under(StashDirPath::parse("gateway").unwrap(), "graph")
            .with_file(
                "_tools_results/search/20261105T000000000Z-aaaaaaaa/content/1.json",
                "call-a",
                b"a",
            )
            .with_file(
                "_tools_results/search/20261105T000000001Z-bbbbbbbb/content/1.json",
                "call-b",
                b"b",
            );
        let (mount, _served) = mount(&[&Arc::new(fake)]).await;

        assert_eq!(
            current(&mount).await.sources[0].folders,
            [folder("_tools_results/search", 2)]
        );
    }

    #[tokio::test]
    async fn the_folders_past_the_named_ones_are_counted() {
        let mut fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one");
        for n in 0..FOLDERS_NAMED + 2 {
            fake = fake.with_file(&format!("f{n}/note.md"), &format!("mem-{n}"), b"n");
        }
        let (mount, _served) = mount(&[&Arc::new(fake)]).await;

        let digest = current(&mount).await.sources;

        assert_eq!(digest[0].records, FOLDERS_NAMED + 2);
        assert_eq!(digest[0].folders.len(), FOLDERS_NAMED);
        assert_eq!(digest[0].other_files, 2);
    }

    /// Search `subtree` of the mount with `query`, as `stash search` does.
    async fn search(mount: &Mount, query: &str, subtree: &str) {
        stash_core::search(
            &mount.sources,
            &mount.files,
            &mount.dir,
            query,
            &StashScope::Subtree(StashDirPath::parse(subtree).unwrap()),
            NonZeroUsize::new(10).unwrap(),
            None,
        )
        .await
        .expect("the fake searches");
    }

    #[tokio::test]
    async fn the_digest_names_the_words_of_the_files_used_last_and_what_sets_a_folder_apart() {
        let fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one")
            .with_file("u1/s/a.md", "mem-a", b"a")
            .with_file("u2/s/b.md", "mem-b", b"b")
            .with_file("u3/s/c.md", "mem-c", b"c");
        let (mount, _served) = mount_with(
            &[&Arc::new(fake)],
            HydrationPlan::default,
            stash_core::testing::LIMITS,
        )
        .await;

        search(
            &mount,
            "What health allergies does the user have?",
            "agentcore-memory/one",
        )
        .await;
        search(&mount, "kafka retry", "agentcore-memory/one/u1").await;
        let digest = current(&mount).await;

        assert_eq!(
            digest.words,
            ["kafka", "retry", "health", "allergies"],
            "the words of the latest search come first, though fewer files hold them"
        );
        let words_of = |path: &str| -> Vec<String> {
            digest.sources[0]
                .folders
                .iter()
                .find(|folder| folder.path == path)
                .map(|folder| folder.words.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            words_of("u1/s"),
            ["kafka", "retry"],
            "a word that every folder holds does not set one apart"
        );
        assert!(words_of("u2/s").is_empty());
    }

    #[tokio::test]
    async fn a_search_hit_placed_before_many_listed_records_still_gives_the_digest_its_words() {
        // Hydration places records oldest first, so the listed records are
        // used after the one record that the search found.
        let mut fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one")
            .with_file("facts/asthma.md", "mem-000", b"asthma");
        for n in 1..=RECENT_FILES + 20 {
            fake = fake.with_file(&format!("chats/{n}.md"), &format!("mem-{n:03}"), b"chat");
        }
        fn plan() -> HydrationPlan {
            HydrationPlan::list_all().with_searches(vec![stash_backend::SearchRequest::new(
                "What health conditions does the user have?",
                stash_backend::NamespaceScope::Subtree(
                    stash_backend::BackendDirPath::parse("facts").unwrap(),
                ),
                NonZeroUsize::new(1).unwrap(),
            )])
        }
        let (mount, _served) =
            mount_with(&[&Arc::new(fake)], plan, stash_core::testing::LIMITS).await;

        let digest = current(&mount).await;

        assert_eq!(digest.words, ["health", "conditions"], "{digest:?}");
    }

    #[tokio::test]
    async fn a_lone_folder_with_words_names_them() {
        let fake = FakeSource::under(StashDirPath::parse("agentcore-memory").unwrap(), "one")
            .with_file("facts/a.md", "mem-a", b"a");
        let (mount, _served) = mount_with(
            &[&Arc::new(fake)],
            HydrationPlan::default,
            stash_core::testing::LIMITS,
        )
        .await;

        search(&mount, "internal build dashboard", "agentcore-memory/one").await;
        let digest = current(&mount).await;

        assert_eq!(
            digest.sources[0].folders[0].words,
            ["internal", "build", "dashboard"],
            "one folder has nothing to be set apart from"
        );
    }

    #[tokio::test]
    async fn a_mount_whose_files_no_search_placed_has_no_words() {
        let one = fake("agentcore-memory", "one");
        let (mount, _served) = mount(&[&one]).await;

        let digest = current(&mount).await;

        assert!(digest.words.is_empty());
        assert!(digest.sources[0].folders.iter().all(|f| f.words.is_empty()));
    }

    #[tokio::test]
    async fn a_warm_up_asks_each_memory_source_each_query() {
        let one = fake("agentcore-memory", "one");
        let two = fake("agentcore-memory", "two");
        let web = fake("gateway", "web-search");
        let (mount, _served) = mount(&[&one, &two, &web]).await;

        let placed = warm(&mount, &[query("a project"), query("a plan")]).await;
        warm(&mount, &[query("a project")]).await;

        assert_eq!(one.search_calls(), 3, "two queries, then one again");
        assert_eq!(two.search_calls(), 3, "the second source is warmed too");
        assert_eq!(
            web.search_calls(),
            0,
            "workspace text never goes to a gateway"
        );
        assert!(placed > 0, "the fake has a file to find");
    }

    #[tokio::test]
    async fn no_queries_reach_no_backend() {
        let one = fake("agentcore-memory", "one");
        let (mount, _served) = mount(&[&one]).await;

        assert_eq!(warm(&mount, &[]).await, 0);
        assert_eq!(one.search_calls(), 0);
    }
}
