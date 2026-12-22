#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test double compiled outside cfg(test), which clippy.toml's test exemption misses"
)]
//! An in-memory [`AnySource`] for tests.
//!
//! Shared rather than per-crate so the Router's tests and each backend's tests
//! assert against the same double — notably "how many times did the Router
//! actually get?", which is how the cold-start duplicate-get path gets
//! pinned down.
//!
//! Enable from a dependent crate with:
//! ```toml
//! [dev-dependencies]
//! stash-backend = { workspace = true, features = ["testing"] }
//! ```

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use stash_path::{BackendFilePath, MountRoot, PathSegment, StashDirPath};

use crate::capability::{Capability, WriteBack, WriteItem};
use crate::error::{BackendError, Result};
use crate::events::{EventId, NoteCopy, TrajectoryBatch};
use crate::file_projection::{FileProjection, Timestamp};
use crate::mounted::{AnySource, Intervals};
use crate::render::preview;
use crate::types::{
    BackendEntry, BackendId, Content, Cursor, ListRequest, Page, Scored, SearchRequest,
};

/// One object in a [`FakeSource`]: where it appears, and its bytes.
#[derive(Clone, Debug)]
struct Object {
    /// Stored as a path because that is how fixtures are written. The entry it
    /// reports splits it back into the backend-native `(group, name)` — the fake
    /// stands in for a backend that *does* name its objects.
    path: BackendFilePath,
    bytes: Vec<u8>,
    /// What the listing reports for this object's dates. `None` stands for a
    /// service that does not date its objects, which is a distinct case from
    /// "dated at the epoch".
    created_at: Option<SystemTime>,
    updated_at: Option<SystemTime>,
    /// The `stash_key` of a note that `ingest` stored.
    key: Option<Arc<str>>,
}

impl Object {
    fn entry(&self, id: &BackendId, inline: bool) -> BackendEntry {
        let mut entry = BackendEntry::new(id.clone(), self.path.clone());
        entry.created_at = self.created_at;
        entry.updated_at = self.updated_at;
        entry.key = self.key.clone();
        if inline {
            entry.with_content(Content::new(self.bytes.as_slice()))
        } else {
            entry
        }
    }
}

/// A flat-map backend with injectable failures and call counters.
pub struct FakeSource {
    root: MountRoot,
    /// Insertion-ordered alongside `objects`, so `list` output is deterministic.
    order: Mutex<Vec<BackendId>>,
    objects: Mutex<HashMap<BackendId, Object>>,
    /// Set to fail the next N `get` calls, for exercising retry and error
    /// propagation.
    fail_gets: AtomicU32,
    /// Makes `list` fail once, for the hydration-failure path.
    fail_list: AtomicU32,
    /// Makes `search` fail with `unavailable` this many times.
    fail_searches: AtomicU32,
    /// Makes a note `ingest` fail with `throttled` this many times.
    fail_notes: AtomicU32,
    /// Makes a note `ingest` fail with `validation` this many times.
    refuse_notes: AtomicU32,
    get_calls: AtomicU32,
    list_calls: AtomicU32,
    search_calls: AtomicU32,
    ingest_calls: AtomicU32,
    /// Whether `ingest` starts and never ends, as a service that does not answer.
    hangs_on_ingest: bool,
    /// Whether this source can ingest. Off by default. This is
    /// independent of filesystem writes, which the Router does not support.
    writable: bool,
    /// Where the fake stores note copies. `None` (no notes) by default.
    takes_notes: bool,
    /// Whether `attach` warms it with the workspace's text. Off by default.
    warms_from_workspace: bool,
    intervals: Intervals,
    /// Forces `list` to page: at most this many entries per call, so a caller's
    /// drain loop is actually exercised. `None` returns everything at once.
    page_size: Option<NonZeroUsize>,
    /// Whether `list` reports each object's content inline, as a service that
    /// returns it in its listing summaries does.
    ///
    /// Off by default so the get path stays exercised: a caller that skips
    /// `get` because the listing already had the bytes is a distinct behavior,
    /// and a test should have to ask for it.
    inline_content: bool,
    /// Whether it can get a record by its id. On by default.
    gets: bool,
    /// Whether this source can search. On by default.
    searches: bool,
    /// Batches accepted through [`AnySource::ingest`], in order.
    events: Mutex<Vec<TrajectoryBatch>>,
    /// Notes accepted through [`AnySource::ingest`], in order.
    notes: Mutex<Vec<NoteCopy>>,
    /// The metadata filters the most recent `search` or `list` was asked for, so
    /// a test can assert the plumbing carried them.
    last_filters: Mutex<Vec<crate::types::MetadataFilter>>,
}

impl FakeSource {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        let root = MountRoot::from_segment(
            PathSegment::new(name).expect("fake backend name must be one valid path segment"),
        );
        Self::at_root(root)
    }

    /// Construct a test backend at an explicit root to emulate another fixed
    /// backend convention.
    pub fn at_root(root: MountRoot) -> Self {
        FakeSource {
            root,
            order: Mutex::new(Vec::new()),
            objects: Mutex::new(HashMap::new()),
            fail_gets: AtomicU32::new(0),
            fail_list: AtomicU32::new(0),
            fail_notes: AtomicU32::new(0),
            refuse_notes: AtomicU32::new(0),
            fail_searches: AtomicU32::new(0),
            get_calls: AtomicU32::new(0),
            list_calls: AtomicU32::new(0),
            search_calls: AtomicU32::new(0),
            ingest_calls: AtomicU32::new(0),
            hangs_on_ingest: false,
            writable: false,
            takes_notes: false,
            warms_from_workspace: false,
            intervals: Intervals::default(),
            page_size: None,
            inline_content: false,
            gets: true,
            searches: true,
            events: Mutex::new(Vec::new()),
            notes: Mutex::new(Vec::new()),
            last_filters: Mutex::new(Vec::new()),
        }
    }

    pub fn under(prefix: StashDirPath, id: impl Into<String>) -> Self {
        let id =
            PathSegment::new(id.into()).expect("fake backend id must be one valid path segment");
        Self::at_root(MountRoot::under(prefix, id))
    }

    /// Fetch its records again `interval` after each fetch, not at the
    /// mount's default.
    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.intervals.refresh = Some(interval);
        self
    }

    /// Take its files out of the mount `interval` after their last write or
    /// read, not at the mount's default.
    pub fn with_expiry_interval(mut self, interval: Duration) -> Self {
        self.intervals.expiry = Some(interval);
        self
    }

    /// Let the fake ingest, for sync tests.
    pub fn writable(mut self) -> Self {
        self.writable = true;
        self
    }

    /// Let the fake take notes. Each note that it keeps lists back as an object with
    /// its key, below `notes/`.
    pub fn taking_notes(mut self) -> Self {
        self.takes_notes = true;
        self
    }

    /// Makes each `ingest` start and never end.
    pub fn hanging_ingest(mut self) -> Self {
        self.hangs_on_ingest = true;
        self
    }

    /// Let `attach` warm it with the workspace's text.
    pub fn warmed_by_workspace(mut self) -> Self {
        self.warms_from_workspace = true;
        self
    }

    /// The fixture's suggested mount root.
    ///
    /// Placement belongs to `MountSpec`; this is only a convenience for tests
    /// that construct a backend and mount it at the same location.
    pub fn root(&self) -> MountRoot {
        self.root.clone()
    }

    /// Return at most `n` entries per `list` call, so a multi-page drain is
    /// observable.
    pub fn paged(mut self, n: usize) -> Self {
        self.page_size = NonZeroUsize::new(n);
        self
    }

    /// Report each object's content in the listing, as `ListMemoryRecords` does.
    pub fn with_inline_content(mut self) -> Self {
        self.inline_content = true;
        self
    }

    /// Declare no `get`, as a gateway web search does.
    pub fn without_get(mut self) -> Self {
        self.gets = false;
        self
    }

    /// Declare no `search`, as a source with only tools does.
    pub fn without_search(mut self) -> Self {
        self.searches = false;
        self
    }

    /// Batches written through [`AnySource::ingest`], in order.
    pub fn events(&self) -> Vec<TrajectoryBatch> {
        self.events.lock().unwrap().clone()
    }

    /// Notes kept through [`AnySource::ingest`], in order.
    pub fn notes(&self) -> Vec<NoteCopy> {
        self.notes.lock().unwrap().clone()
    }

    /// Add an object at `path` (relative to the mount point, so `a/b/c.md`
    /// implies directories `a` and `a/b`).
    pub fn with_file(self, path: &str, id: &str, bytes: &[u8]) -> Self {
        self.insert(path, id, bytes, None, None);
        self
    }

    /// Add an object whose listing also reports its dates, as a real service's
    /// does. Undated objects stay the default so the "backend said nothing"
    /// path keeps being exercised.
    pub fn with_dated_file(
        self,
        path: &str,
        id: &str,
        bytes: &[u8],
        created_at: SystemTime,
        updated_at: SystemTime,
    ) -> Self {
        self.insert(path, id, bytes, Some(created_at), Some(updated_at));
        self
    }

    /// Panics on a malformed path: a test fixture with a bad path is a bug in
    /// the test, not a condition to exercise.
    fn insert(
        &self,
        path: &str,
        id: &str,
        bytes: &[u8],
        created_at: Option<SystemTime>,
        updated_at: Option<SystemTime>,
    ) {
        let id: BackendId = id.into();
        self.objects.lock().unwrap().insert(
            id.clone(),
            Object {
                path: BackendFilePath::parse(path).expect("fixture path must be valid"),
                bytes: bytes.to_vec(),
                created_at,
                updated_at,
                key: None,
            },
        );
        self.order.lock().unwrap().push(id);
    }

    /// Replace the bytes of an object, as an edit at the source would.
    pub fn set_bytes(&self, id: &str, bytes: &[u8]) {
        if let Some(object) = self.objects.lock().unwrap().get_mut(id) {
            object.bytes = bytes.to_vec();
        }
    }

    /// Remove an object, as a delete at the source would.
    pub fn delete(&self, id: &str) {
        self.objects.lock().unwrap().remove(id);
        self.order.lock().unwrap().retain(|listed| &**listed != id);
    }

    /// Fail the next `n` `get` calls with a transient error.
    pub fn fail_next_gets(&self, n: u32) {
        self.fail_gets.store(n, Ordering::SeqCst);
    }

    /// Fail the next `n` `search` calls with `unavailable`.
    pub fn fail_next_searches(&self, n: u32) {
        self.fail_searches.store(n, Ordering::SeqCst);
    }

    /// Fail the next `n` note sends with a transient error.
    pub fn fail_next_notes(&self, n: u32) {
        self.fail_notes.store(n, Ordering::SeqCst);
    }

    /// Refuse the next `n` note sends with a validation error.
    pub fn refuse_next_notes(&self, n: u32) {
        self.refuse_notes.store(n, Ordering::SeqCst);
    }

    /// Fail the next `n` `list` calls with a transient error.
    pub fn fail_next_lists(&self, n: u32) {
        self.fail_list.store(n, Ordering::SeqCst);
    }

    pub fn get_calls(&self) -> u32 {
        self.get_calls.load(Ordering::SeqCst)
    }

    pub fn list_calls(&self) -> u32 {
        self.list_calls.load(Ordering::SeqCst)
    }

    pub fn search_calls(&self) -> u32 {
        self.search_calls.load(Ordering::SeqCst)
    }

    /// How many `ingest` calls started.
    pub fn ingest_calls(&self) -> u32 {
        self.ingest_calls.load(Ordering::SeqCst)
    }

    /// The metadata filters the most recent `list` or `search` carried, so a
    /// test can assert a caller pushed a `createdAt` predicate down.
    pub fn last_filters(&self) -> Vec<crate::types::MetadataFilter> {
        self.last_filters.lock().unwrap().clone()
    }

    /// Whether an object with `created_at` satisfies every predicate. The fake
    /// honors `createdAt` `DateTime` predicates (the ones hydration builds) so a
    /// filtered listing or search actually narrows; other keys pass through.
    fn passes_filters(
        created_at: Option<SystemTime>,
        filters: &[crate::types::MetadataFilter],
    ) -> bool {
        use crate::types::{FilterOp, FilterValue};
        filters.iter().all(|filter| {
            if filter.key != "x-amz-agentcore-memory-createdAt" {
                return true;
            }
            let FilterValue::DateTime(bound) = &filter.value else {
                return true;
            };
            let Some(at) = created_at else {
                return false;
            };
            let secs = at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            match filter.op {
                FilterOp::GreaterThan => secs > *bound,
                FilterOp::GreaterThanOrEquals => secs >= *bound,
                FilterOp::LessThan => secs < *bound,
                FilterOp::LessThanOrEquals => secs <= *bound,
                FilterOp::Equals => secs == *bound,
            }
        })
    }

    /// Decrement a failure counter, reporting whether this call should fail.
    ///
    /// `fetch_update` rather than load-then-store: two concurrent calls must not
    /// both read 1 and both decide to fail.
    fn should_fail(counter: &AtomicU32) -> bool {
        counter
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

/// Each `list`, `get`, `search` and `ingest` of the fake is one request, in a
/// `request` span, as a real source makes one.
#[async_trait]
impl AnySource for FakeSource {
    fn can(&self, capability: Capability) -> bool {
        match capability {
            Capability::List => true,
            Capability::Search => self.searches,
            Capability::Get => self.gets,
            Capability::Ingest => self.writable || self.takes_notes,
            Capability::Invoke => false,
        }
    }

    fn intervals(&self) -> Intervals {
        self.intervals
    }

    fn warms_from_workspace(&self) -> bool {
        self.warms_from_workspace
    }

    async fn list(&self, req: &ListRequest) -> Result<Page<BackendEntry>> {
        crate::observed_request("fake", async {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            if Self::should_fail(&self.fail_list) {
                return Err(BackendError::throttled());
            }
            *self.last_filters.lock().unwrap() = req.filters.clone();

            // The cursor is an offset into insertion order — opaque to the caller,
            // which is the contract, and trivially checkable here.
            let start: usize = match &req.cursor {
                Some(c) => c.as_str().parse().expect("fake cursors are offsets"),
                None => 0,
            };
            let cap = match (req.limit, self.page_size) {
                (Some(l), Some(p)) => l.min(p).get(),
                (Some(l), None) => l.get(),
                (None, Some(p)) => p.get(),
                (None, None) => usize::MAX,
            };

            let objects = self.objects.lock().unwrap();
            let order = self.order.lock().unwrap();
            // Only what the request's scope selects, using `NamespaceScope::contains`
            // rather than a hand-rolled prefix test so the fake and a real backend
            // agree on what a scope means. The cursor is an offset into *this*
            // filtered sequence, which is why a resumed request carries the scope.
            let selected: Vec<&BackendId> = order
                .iter()
                .filter(|id| {
                    objects.get(*id).is_some_and(|o| {
                        req.scope.contains(o.path.parent())
                            && Self::passes_filters(o.created_at, &req.filters)
                    })
                })
                .collect();
            let entries: Vec<BackendEntry> = selected
                .iter()
                .skip(start)
                .take(cap)
                // A kept note lists with its text, as a memory record does.
                .filter_map(|id| {
                    let object = objects.get(*id)?;
                    Some(object.entry(id, self.inline_content || object.key.is_some()))
                })
                .collect();

            let consumed = start + entries.len();
            let page = Page::last(entries);
            Ok(if consumed < selected.len() {
                page.with_next(Cursor::new(consumed.to_string()))
            } else {
                page
            })
        })
        .await
    }

    async fn get(&self, id: &BackendId) -> Result<Content> {
        crate::observed_request("fake", async {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            if !self.gets {
                return Err(BackendError::unsupported());
            }
            if Self::should_fail(&self.fail_gets) {
                return Err(BackendError::throttled());
            }
            let objects = self.objects.lock().unwrap();
            let object = objects.get(id).ok_or_else(BackendError::not_found)?;
            Ok(Content::new(object.bytes.as_slice()))
        })
        .await
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<Scored<BackendEntry>>> {
        crate::observed_request("fake", async {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            if Self::should_fail(&self.fail_searches) {
                return Err(BackendError::unavailable());
            }
            *self.last_filters.lock().unwrap() = request.filters.clone();
            let objects = self.objects.lock().unwrap();
            // The query is ignored: the fake returns everything in scope, in
            // insertion order, which is enough to drive the Router's cache and
            // materialization.
            Ok(self
                .order
                .lock()
                .unwrap()
                .iter()
                .filter_map(|id| objects.get(id).map(|o| (id.clone(), o)))
                .filter(|(_, o)| request.scope.contains(o.path.parent()))
                .filter(|(_, o)| Self::passes_filters(o.created_at, &request.filters))
                .take(request.limit.get())
                .enumerate()
                // Scores descend with rank, so a caller's score plumbing is
                // observable. A search hit always carries its content.
                .map(|(rank, (id, o))| {
                    let entry = o.entry(&id, false);
                    let mut entry = entry.with_content(Content::new(o.bytes.as_slice()));
                    entry.preview = Some(preview(&o.bytes));
                    Scored {
                        item: entry,
                        score: Some(1.0 - rank as f64 / 100.0),
                    }
                })
                .collect())
        })
        .await
    }

    fn writes(&self, what: WriteBack) -> bool {
        match what {
            WriteBack::Trajectory => self.writable,
            WriteBack::Notes => self.takes_notes,
        }
    }

    async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
        match item {
            WriteItem::Trajectory(batch) => self.append(batch).await,
            WriteItem::Note { note, record } => self.put(note, record).await,
        }
    }
}

impl FakeSource {
    async fn append(&self, batch: &TrajectoryBatch) -> Result<EventId> {
        crate::observed_request("fake", async {
            self.ingest_calls.fetch_add(1, Ordering::SeqCst);
            if !self.writable {
                return Err(BackendError::unsupported());
            }
            if self.hangs_on_ingest {
                std::future::pending::<()>().await;
            }
            let mut events = self.events.lock().unwrap();
            events.push(batch.clone());
            Ok(EventId::from(format!("evt-{}", events.len()).as_str()))
        })
        .await
    }

    /// With no `record`, a new object below `notes/`; else the object
    /// `record`, which must exist.
    async fn put(&self, note: &NoteCopy, record: Option<&BackendId>) -> Result<BackendId> {
        crate::observed_request("fake", async {
            if !self.takes_notes {
                return Err(BackendError::unsupported());
            }
            if Self::should_fail(&self.fail_notes) {
                return Err(BackendError::throttled());
            }
            if Self::should_fail(&self.refuse_notes) {
                return Err(BackendError::validation().with_code("the note is too long"));
            }
            let path = BackendFilePath::parse(&format!("notes/{}.md", note.name))
                .map_err(|error| BackendError::validation().with_code(error.to_string()))?;
            let object = Object {
                path,
                bytes: note.text.clone().into_bytes(),
                created_at: Some(note.saved_at),
                updated_at: None,
                key: Some(note.key().into()),
            };
            let mut notes = self.notes.lock().unwrap();
            let mut objects = self.objects.lock().unwrap();
            let id = match record {
                Some(id) => {
                    *objects.get_mut(id).ok_or_else(BackendError::not_found)? = object;
                    id.clone()
                }
                None => {
                    let id = BackendId::from(format!("note-{}", notes.len() + 1));
                    objects.insert(id.clone(), object);
                    self.order.lock().unwrap().push(id.clone());
                    id
                }
            };
            notes.push(note.clone());
            Ok(id)
        })
        .await
    }
}

/// A note that `ingest` created lists back with its key, and `newer` updates
/// that one record. Each kind that writes notes back runs it on its fake
/// transport, so that the mount that saved the note can find its own copy,
/// and a replace of the note leaves no second copy.
pub async fn assert_an_upserted_note_lists_back_with_its_key(
    source: &dyn AnySource,
    note: &NoteCopy,
    newer: &NoteCopy,
) {
    assert!(
        source.writes(WriteBack::Notes),
        "the config must write notes back"
    );
    let note_item = |note, record| WriteItem::Note { note, record };
    let id = source.ingest(note_item(note, None)).await.expect("create");
    assert_eq!(
        listed(source, &id).await.key.as_deref(),
        Some(note.key().as_str()),
        "the upserted record lists back with its key"
    );

    let updated = source
        .ingest(note_item(newer, Some(&id)))
        .await
        .expect("update");

    let listing = source.list(&ListRequest::new()).await.expect("list").items;
    let copies = listing
        .iter()
        .filter(|entry| entry.key.as_deref() == Some(note.key().as_str()))
        .count();
    assert_eq!(
        (updated, copies),
        (id.clone(), 1),
        "the update changes the one record of the note"
    );
    let text = listed(source, &id)
        .await
        .content
        .expect("listed with its text");
    assert!(
        String::from_utf8_lossy(&text.bytes).contains(&newer.text),
        "the record holds the newer text"
    );
}

/// The entry of the record `id` in the listing of `source`.
async fn listed(source: &dyn AnySource, id: &BackendId) -> BackendEntry {
    let listing = source.list(&ListRequest::new()).await.expect("list");
    listing
        .items
        .into_iter()
        .find(|entry| entry.id == *id)
        .expect("the upserted record lists back")
}

/// The fetch time of each record that [`render`] makes into a file:
/// 2026-10-14T09:30:00Z.
pub fn fetched_at() -> Timestamp {
    Timestamp(UNIX_EPOCH + Duration::from_secs(1_791_970_200))
}

/// The file that a mounted source makes of `record`, fetched at
/// [`fetched_at`], so a kind can test its records and their templates without
/// a running store.
pub fn render(record: &dyn FileProjection) -> Result<BackendEntry> {
    crate::render::entry(record, fetched_at())
}

/// A file of a `_tools_results/` folder, at `path` under the source root, as
/// [`crate::project`] makes it: a snapshot that the output shows as
/// [`crate::Presentation::Auto`].
pub fn call_file(path: &str, bytes: &[u8], role: crate::RecordRole) -> crate::RenderedRecord {
    crate::RenderedRecord {
        entry: BackendEntry::new(path, BackendFilePath::parse(path).unwrap())
            .with_content(Content::new(bytes.to_vec())),
        presentation: crate::Presentation::Auto,
        lifecycle: crate::RecordLifecycle::Snapshot,
        role,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BackendErrorKind;
    use crate::retry::RetryPolicy;
    use stash_path::NamespaceScope;

    /// A listing with no cap — the backend's natural page.
    fn all() -> ListRequest {
        ListRequest::new()
    }

    /// A listing capped at `n` entries.
    fn upto(n: usize) -> ListRequest {
        match NonZeroUsize::new(n) {
            Some(n) => ListRequest::new().with_limit(n),
            None => panic!("a zero-entry page is not expressible, by design"),
        }
    }

    #[tokio::test]
    async fn lists_what_it_was_built_with() {
        let b = FakeSource::new("memory")
            .with_file("notes.md", "mem-1", b"hello")
            .with_file("actor/alice/facts/budget.md", "mem-2", b"spend");

        let page = b.list(&all()).await.unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].path.to_string(), "notes.md");
        assert!(page.items[0].path.parent().is_root(), "a top-level object");
        assert_eq!(&*page.items[0].id, "mem-1");
        assert_eq!(
            page.items[1].path.to_string(),
            "actor/alice/facts/budget.md"
        );
        assert_eq!(page.next, None, "everything fit in one page");
    }

    #[tokio::test]
    async fn list_order_is_stable() {
        // readdir pages by offset, so two listings must not disagree on order.
        let b = FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b")
            .with_file("c.md", "mem-c", b"c");

        let ids = |p: Page<BackendEntry>| -> Vec<BackendId> {
            p.items.into_iter().map(|e| e.id).collect()
        };
        let first = ids(b.list(&all()).await.unwrap());
        let second = ids(b.list(&all()).await.unwrap());
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn get_returns_the_bytes_for_a_listed_id() {
        let b = FakeSource::new("memory").with_file("notes.md", "mem-1", b"hello");
        let page = b.list(&all()).await.unwrap();

        let content = b.get(&page.items[0].id).await.unwrap();
        assert_eq!(&*content.bytes, b"hello");
        assert_eq!(b.get_calls(), 1);
    }

    #[tokio::test]
    async fn unknown_ids_are_not_found() {
        let b = FakeSource::new("memory");
        assert_eq!(
            b.get(&"ghost".into()).await.unwrap_err(),
            BackendError::not_found()
        );
    }

    #[tokio::test]
    async fn an_empty_backend_lists_nothing_rather_than_failing() {
        let b = FakeSource::new("memory");
        let page = b.list(&all()).await.unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.next, None, "an empty listing is finished, not paused");
    }

    #[tokio::test]
    async fn a_limit_bounds_the_page_and_reports_a_continuation() {
        let b = FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b")
            .with_file("c.md", "mem-c", b"c");

        let page = b.list(&upto(2)).await.unwrap();
        assert_eq!(page.items.len(), 2);
        assert!(page.next.is_some(), "a truncated page must say so");

        let page = b.list(&all()).await.unwrap();
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.next, None, "an uncapped listing finishes");
    }

    #[tokio::test]
    async fn a_scoped_listing_returns_only_that_namespace() {
        let b = FakeSource::new("memory")
            .with_file("actor/alice/notes.md", "mem-alice", b"a")
            .with_file("actor/alice/facts/budget.md", "mem-facts", b"b")
            .with_file("strategy/plan.md", "mem-strategy", b"c");

        let ids = |page: Page<BackendEntry>| -> Vec<BackendId> {
            page.items.into_iter().map(|e| e.id).collect()
        };
        let scoped = |raw: &str| {
            ListRequest::in_scope(NamespaceScope::Subtree(
                stash_path::BackendDirPath::parse(raw).unwrap(),
            ))
        };

        assert_eq!(
            ids(b.list(&scoped("actor/alice")).await.unwrap()),
            vec!["mem-alice".into(), "mem-facts".into()],
            "a subtree covers its descendants"
        );
        assert_eq!(
            ids(b.list(&scoped("strategy")).await.unwrap()),
            vec!["mem-strategy".into()]
        );
        assert_eq!(
            ids(b.list(&all()).await.unwrap()).len(),
            3,
            "an unscoped listing is still everything"
        );
    }

    #[tokio::test]
    async fn a_scoped_listing_pages_within_its_own_scope() {
        // The cursor is an offset into the scoped sequence, so a resumed page
        // must not drift into a namespace the caller excluded.
        let b = FakeSource::new("memory")
            .with_file("actor/alice/a.md", "mem-a", b"a")
            .with_file("strategy/skip.md", "mem-skip", b"s")
            .with_file("actor/alice/b.md", "mem-b", b"b")
            .paged(1);

        let mut seen: Vec<BackendId> = Vec::new();
        let mut req = ListRequest::in_scope(NamespaceScope::Subtree(
            stash_path::BackendDirPath::parse("actor/alice").unwrap(),
        ));
        loop {
            let page = b.list(&req).await.unwrap();
            seen.extend(page.items.into_iter().map(|e| e.id));
            match page.next {
                Some(cursor) => req = req.resume_at(cursor),
                None => break,
            }
        }
        assert_eq!(seen, vec!["mem-a".into(), "mem-b".into()]);
    }

    #[tokio::test]
    async fn a_cursor_resumes_where_the_previous_page_stopped() {
        let b = FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b")
            .with_file("c.md", "mem-c", b"c");

        let mut seen: Vec<BackendId> = Vec::new();
        let mut req = ListRequest::new().with_limit(NonZeroUsize::new(2).unwrap());
        loop {
            let page = b.list(&req).await.unwrap();
            seen.extend(page.items.into_iter().map(|e| e.id));
            match page.next {
                Some(cursor) => req = req.resume_at(cursor),
                None => break,
            }
        }
        assert_eq!(seen, vec!["mem-a".into(), "mem-b".into(), "mem-c".into()]);
        assert_eq!(b.list_calls(), 2, "3 entries at 2 per page");
    }

    #[tokio::test]
    async fn paging_never_repeats_or_skips_an_entry() {
        // The property a drain loop depends on: the union of the pages is the
        // whole listing, each entry once.
        let b = FakeSource::new("memory")
            .with_file("a.md", "mem-a", b"a")
            .with_file("b.md", "mem-b", b"b")
            .with_file("c.md", "mem-c", b"c")
            .with_file("d.md", "mem-d", b"d")
            .with_file("e.md", "mem-e", b"e")
            .paged(2);

        let whole: Vec<BackendId> = {
            let unpaged = FakeSource::new("memory")
                .with_file("a.md", "mem-a", b"a")
                .with_file("b.md", "mem-b", b"b")
                .with_file("c.md", "mem-c", b"c")
                .with_file("d.md", "mem-d", b"d")
                .with_file("e.md", "mem-e", b"e");
            unpaged
                .list(&all())
                .await
                .unwrap()
                .items
                .into_iter()
                .map(|e| e.id)
                .collect()
        };

        let mut drained: Vec<BackendId> = Vec::new();
        let mut req = ListRequest::new();
        loop {
            let page = b.list(&req).await.unwrap();
            drained.extend(page.items.into_iter().map(|e| e.id));
            match page.next {
                Some(cursor) => req = req.resume_at(cursor),
                None => break,
            }
        }
        assert_eq!(drained, whole);
        assert_eq!(b.list_calls(), 3, "5 entries at 2 per page");
    }

    #[tokio::test]
    async fn only_a_writable_fake_ingests_and_it_records_what_it_accepts() {
        let batch = TrajectoryBatch::new(
            crate::events::SessionId::try_from("s-1").unwrap(),
            vec![crate::events::Turn::new(
                crate::events::Role::User,
                "hi",
                crate::events::from_epoch_secs(1.0),
                "t1",
            )],
        );

        let ro = FakeSource::new("memory");
        assert!(!ro.can(Capability::Ingest));
        assert_eq!(
            ro.ingest(WriteItem::Trajectory(&batch)).await.unwrap_err(),
            BackendError::unsupported()
        );

        let rw = FakeSource::new("memory").writable();
        assert!(rw.can(Capability::Ingest));
        assert_eq!(
            &*rw.ingest(WriteItem::Trajectory(&batch)).await.unwrap(),
            "evt-1"
        );
        assert_eq!(rw.events(), vec![batch]);
    }

    fn build_steps(text: &str) -> NoteCopy {
        NoteCopy {
            store: "s1".into(),
            name: "build-steps".into(),
            text: text.into(),
            saved_at: SystemTime::UNIX_EPOCH,
        }
    }

    #[tokio::test]
    async fn only_a_fake_that_takes_notes_upserts_and_it_updates_only_a_record_that_it_holds() {
        let (note, newer) = (build_steps("# Build steps\n"), build_steps("# Build\n"));
        let item = |note, record| WriteItem::Note { note, record };

        let reader = FakeSource::new("memory");
        assert!(!reader.writes(WriteBack::Notes));
        assert_eq!(
            reader.ingest(item(&note, None)).await.unwrap_err(),
            BackendError::unsupported()
        );

        let keeper = FakeSource::new("memory").taking_notes();
        assert_an_upserted_note_lists_back_with_its_key(&keeper, &note, &newer).await;
        let gone = keeper.ingest(item(&newer, Some(&"gone".into()))).await;
        assert_eq!(gone.unwrap_err().kind, BackendErrorKind::NotFound);
        assert_eq!(keeper.notes(), vec![note, newer]);
    }

    /// A fake whose update makes a second record.
    struct CreatesOnUpdate(FakeSource);

    #[async_trait]
    impl AnySource for CreatesOnUpdate {
        fn can(&self, capability: Capability) -> bool {
            self.0.can(capability)
        }

        async fn list(&self, request: &ListRequest) -> Result<Page<BackendEntry>> {
            self.0.list(request).await
        }

        fn writes(&self, what: WriteBack) -> bool {
            self.0.writes(what)
        }

        async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
            let WriteItem::Note { note, .. } = item else {
                return self.0.ingest(item).await;
            };
            self.0.ingest(WriteItem::Note { note, record: None }).await
        }
    }

    #[tokio::test]
    #[should_panic(expected = "the one record of the note")]
    async fn the_conformance_check_fails_an_update_that_makes_a_second_record() {
        let source = CreatesOnUpdate(FakeSource::new("memory").taking_notes());

        let (note, newer) = (build_steps("# Build steps\n"), build_steps("# Build\n"));
        assert_an_upserted_note_lists_back_with_its_key(&source, &note, &newer).await;
    }

    #[tokio::test]
    async fn injected_get_failures_drain_then_succeed() {
        let b = FakeSource::new("memory").with_file("a.md", "mem-a", b"body");
        b.fail_next_gets(2);

        let id: BackendId = "mem-a".into();
        assert!(b.get(&id).await.is_err());
        assert!(b.get(&id).await.is_err());
        assert!(b.get(&id).await.is_ok(), "only the first N must fail");
    }

    #[tokio::test]
    async fn injected_failures_are_retryable() {
        let b = FakeSource::new("memory").with_file("a.md", "mem-a", b"body");
        b.fail_next_gets(1);

        let err = b.get(&"mem-a".into()).await.unwrap_err();
        assert!(err.is_transient());
        assert_eq!(err.kind, BackendErrorKind::Throttled);
        assert!(err.code.is_none(), "the fake stands in for no real service");
    }

    #[tokio::test]
    async fn list_can_be_made_to_fail() {
        // The hydration-failure path: a mount must survive this.
        let b = FakeSource::new("memory").with_file("a.md", "mem-a", b"x");
        b.fail_next_lists(1);

        assert!(b.list(&all()).await.is_err());
        assert_eq!(
            b.list(&all()).await.unwrap().items.len(),
            1,
            "recovers after"
        );
    }

    #[tokio::test]
    async fn composes_with_the_retry_policy() {
        // The two halves of this crate, wired as a backend would wire them.
        let b = FakeSource::new("memory").with_file("a.md", "mem-a", b"body");
        b.fail_next_gets(2);

        let policy = RetryPolicy {
            base: std::time::Duration::from_millis(1),
            ..RetryPolicy::default()
        };
        let id: BackendId = "mem-a".into();
        let content = policy.run(|| b.get(&id)).await.unwrap();

        assert_eq!(&*content.bytes, b"body");
        assert_eq!(b.get_calls(), 3, "two failures then one success");
    }
}
