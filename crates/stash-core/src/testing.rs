#![expect(
    clippy::expect_used,
    reason = "test helpers compiled outside cfg(test), which clippy.toml's test exemption misses"
)]
//! A mount for tests: hydrated from test sources, and written into a new
//! folder that is removed after the test.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use stash_backend::CallFolder;
use stash_path::{BackendScope, MountRoot, StashFilePath, StashScope};
use tokio::sync::Mutex;

use crate::{
    HydrationIssue, Index, Limits, MountDir, SearchResult, SourceSpec, Stats, claim, hydrate,
    remove, route, write,
};

/// The limits of a test mount: a cache of 100 MiB, and a refresh after 300 s.
pub const LIMITS: Limits = Limits {
    max_bytes: 100 * 1024 * 1024,
    refresh_interval: Some(Duration::from_secs(300)),
    expiry_interval: None,
};

const OWNER: &str = "test-owner";

/// An index that holds a file at each of `paths`.
pub fn index_of(paths: &[&str]) -> Index {
    let mut index = Index::new(&[], LIMITS);
    let mut change = crate::Change::default();
    for path in paths {
        let path = StashFilePath::parse(path).expect("a file path");
        assert!(index.put_virtual(
            &mut change,
            &path,
            std::sync::Arc::from(&b"x"[..]),
            std::time::SystemTime::UNIX_EPOCH
        ));
    }
    index
}

/// The state of one mount, as the daemon holds it, written into a new
/// folder, which is removed when this is dropped.
pub struct Served {
    pub sources: Vec<SourceSpec>,
    pub files: Mutex<Option<Index>>,
    pub dir: MountDir,
}

impl Served {
    /// `sources` hydrated and written, with no virtual file.
    pub async fn of(sources: Vec<SourceSpec>) -> Served {
        Served::with(sources, Vec::new(), LIMITS).await
    }

    /// `sources` hydrated and written, with `files` and `limits`.
    pub async fn with(
        sources: Vec<SourceSpec>,
        files: Vec<(StashFilePath, Vec<u8>)>,
        limits: Limits,
    ) -> Served {
        Served::with_notes(sources, files, Vec::new(), limits).await
    }

    /// [`Served::with`], for a mount whose own notes are `notes`.
    pub async fn with_notes(
        sources: Vec<SourceSpec>,
        files: Vec<(StashFilePath, Vec<u8>)>,
        notes: Vec<(Arc<str>, StashFilePath)>,
        limits: Limits,
    ) -> Served {
        let (served, _) = Served::fresh(sources, files, notes, limits).await;
        served
    }

    /// [`Served::with`], and each hydration step that failed.
    pub async fn reporting(
        sources: Vec<SourceSpec>,
        files: Vec<(StashFilePath, Vec<u8>)>,
        limits: Limits,
    ) -> (Served, Vec<HydrationIssue>) {
        Served::fresh(sources, files, Vec::new(), limits).await
    }

    async fn fresh(
        sources: Vec<SourceSpec>,
        files: Vec<(StashFilePath, Vec<u8>)>,
        notes: Vec<(Arc<str>, StashFilePath)>,
        limits: Limits,
    ) -> (Served, Vec<HydrationIssue>) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "stash-projection-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let dir = MountDir {
            manifest: dir.with_extension("projection.json"),
            root: dir,
        };
        let _ = std::fs::remove_dir_all(&dir.root);
        Served::start(sources, files, notes, limits, dir).await
    }

    /// Stop the writes, and start again on the same folder with `limits`, as
    /// the next daemon does.
    pub async fn restart(mut self, limits: Limits) -> (Served, Vec<HydrationIssue>) {
        self.files.lock().await.take();
        let sources = std::mem::take(&mut self.sources);
        // The folder goes to the next run, so the drop of `self` removes none.
        let dir = std::mem::replace(
            &mut self.dir,
            MountDir {
                root: PathBuf::new(),
                manifest: PathBuf::new(),
            },
        );
        Served::start(sources, Vec::new(), Vec::new(), limits, dir).await
    }

    async fn start(
        sources: Vec<SourceSpec>,
        files: Vec<(StashFilePath, Vec<u8>)>,
        notes: Vec<(Arc<str>, StashFilePath)>,
        limits: Limits,
        dir: MountDir,
    ) -> (Served, Vec<HydrationIssue>) {
        let roots: Vec<MountRoot> = sources.iter().map(|spec| spec.root.clone()).collect();
        let restored = claim(&dir, OWNER, &roots).expect("the test folder is taken");
        let (mut index, change, report) = hydrate(&sources, files, notes, limits, restored)
            .await
            .expect("the test sources are valid");
        write(&mut index, &dir, change)
            .await
            .expect("the first write");
        let served = Served {
            sources,
            files: Mutex::new(Some(index)),
            dir,
        };
        (served, report)
    }

    pub async fn search(
        &self,
        query: &str,
        scope: &StashScope,
        limit: NonZeroUsize,
    ) -> Result<Vec<SearchResult>, String> {
        crate::search(
            &self.sources,
            &self.files,
            &self.dir,
            query,
            scope,
            limit,
            None,
        )
        .await
        .map(|searched| searched.hits)
        .map_err(|error| error.message)
    }

    /// The next time a record is due, as [`crate::refresh`] gives it.
    pub async fn refresh(&self) -> Option<Instant> {
        crate::refresh(&self.sources, &self.files, &self.dir).await
    }

    pub async fn write_call_result(
        &self,
        root: &MountRoot,
        folder: CallFolder,
    ) -> Result<Vec<StashFilePath>, String> {
        crate::write_call_result(&self.sources, &self.files, &self.dir, root, &folder)
            .await
            .map(|written| written.placed().cloned().collect())
    }

    /// The root of the source that holds `scope`, and the scope inside it.
    pub fn route_scope(&self, scope: &StashScope) -> Option<(MountRoot, BackendScope)> {
        let (source, routed) = route(&self.sources, scope)?;
        Some((self.sources.get(source)?.root.clone(), routed))
    }

    pub fn mount_roots(&self) -> impl Iterator<Item = MountRoot> + '_ {
        self.sources.iter().map(|spec| spec.root.clone())
    }

    /// What the mount holds, as `status` shows it.
    pub async fn stats(&self) -> Stats {
        self.files
            .lock()
            .await
            .as_ref()
            .map(Index::stats)
            .expect("the test mount has not stopped")
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.dir.root.join(path)
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(path)).ok()
    }

    /// Stop the writes, and remove the folder.
    pub async fn stop(self) {
        self.files.lock().await.take();
        remove(&self.dir, OWNER).expect("the cleanup of the test folder");
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        if self.dir.root.as_os_str().is_empty() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.dir.root);
        let _ = std::fs::remove_file(&self.dir.manifest);
    }
}
