//! [`Index`]: what a projection holds, bounded by the byte budget and the
//! expiry intervals, and when each record is fetched again. It does no IO.
//! Each step returns a [`Change`] for the disk.

mod change;
mod dirs;
mod eviction;
mod expiry;
mod refresh;
mod restore;
mod words;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};
use stash_backend::{
    BackendEntry, BackendFilePath, BackendId, Capability, SessionId, is_session_note,
};
use stash_path::{MountRoot, StashDirPath, StashFilePath};

pub use change::Change;
pub(crate) use change::{Kind, Write};
use dirs::DirState;
pub use eviction::Compacted;
pub use restore::Restored;
pub(crate) use restore::RestoredFile;
pub(crate) use words::merged;
pub use words::{RecentFile, Words};

use crate::sources::SourceSpec;

/// Every file in one mount: which record each one holds, what fits the byte
/// budget, when each record is fetched again, and when each file leaves. It
/// does no IO.
pub struct Index {
    /// The root of each source, by its index.
    roots: Vec<MountRoot>,
    /// The refresh interval of each source, by its index. `None` never
    /// fetches its records again.
    refresh_intervals: Vec<Option<Duration>>,
    /// The expiry interval of each source, by its index. `None` keeps its
    /// files.
    expiry_intervals: Vec<Option<Duration>>,
    max_bytes: usize,
    /// What records fill after an eviction. The margin below `max_bytes`
    /// lets the next records fit with no eviction.
    target_eviction_bytes: usize,
    files: HashMap<StashFilePath, File>,
    /// Where each record is, so that a record keeps its path.
    keys: HashMap<Key, StashFilePath>,
    /// The file of each note of the mount, by the key of its copy.
    notes: HashMap<Arc<str>, StashFilePath>,
    /// Each directory other than the root that holds a file or that stays.
    dirs: HashMap<StashDirPath, DirState>,
    /// The path of each file in lowercase, because a disk that ignores case
    /// holds one file for two paths that differ only by case.
    folded: HashSet<String>,
    /// The records that are fetched again, earliest first.
    refreshes: BTreeSet<(Instant, StashFilePath)>,
    /// The records and snapshots that leave the mount, earliest first.
    expiries: BTreeSet<(Instant, StashFilePath)>,
    /// The records and snapshots, least recently used first.
    eviction: BTreeSet<(u64, StashFilePath)>,
    next: u64,
    /// The bytes of every record and snapshot, which `max_bytes` bounds.
    bytes: usize,
}

impl Index {
    pub(crate) fn new(sources: &[SourceSpec], limits: Limits) -> Self {
        Index {
            roots: sources.iter().map(|spec| spec.root.clone()).collect(),
            // A source that cannot get a record has no fetch to refresh it
            // with, and a zero interval turns the refresh off.
            refresh_intervals: sources
                .iter()
                .map(|spec| {
                    let source = &spec.source;
                    let interval = source.intervals().refresh.or(limits.refresh_interval);
                    interval.filter(|interval| source.can(Capability::Get) && !interval.is_zero())
                })
                .collect(),
            expiry_intervals: sources
                .iter()
                .map(|spec| expiry_interval(spec, limits))
                .collect(),
            max_bytes: limits.max_bytes,
            target_eviction_bytes: eviction::target_eviction_bytes(
                limits.max_bytes,
                eviction::DEFAULT_TARGET_EVICTION_PERCENT,
            ),
            files: HashMap::new(),
            keys: HashMap::new(),
            notes: HashMap::new(),
            dirs: HashMap::new(),
            folded: HashSet::new(),
            refreshes: BTreeSet::new(),
            expiries: BTreeSet::new(),
            eviction: BTreeSet::new(),
            next: 0,
            bytes: 0,
        }
    }

    /// Counts the files on each call. `status` asks rarely, so the counts are
    /// not worth keeping in step with each change.
    pub fn stats(&self) -> Stats {
        let mut sources: Vec<SourceStats> = self
            .roots
            .iter()
            .map(|root| SourceStats {
                root: root.clone(),
                files: FileCount::default(),
            })
            .collect();
        let mut stash = FileCount::default();
        for file in self.files.values() {
            let count = match file.origin.source() {
                Some(source) => sources.get_mut(source).map(|source| &mut source.files),
                None => Some(&mut stash),
            };
            if let Some(count) = count {
                count.files += 1;
                count.bytes += file.len;
            }
        }
        Stats {
            sources,
            stash,
            cache_bytes: self.bytes,
            cache_max_bytes: self.max_bytes,
        }
    }

    /// `cache_max_bytes`: the most bytes that the files of the sources fill.
    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Whether a file of the index is at `path`.
    pub fn holds(&self, path: &StashFilePath) -> bool {
        self.files.contains_key(path)
    }

    /// The path of each file, in no order.
    pub fn file_paths(&self) -> impl Iterator<Item = &StashFilePath> {
        self.files.keys()
    }

    /// Count a read of the agent at `now`: the file at `path` becomes the
    /// most recently used, and its expiry clock starts again. `None` for a
    /// file that no source holds, such as a `_sources` page.
    pub fn read(&mut self, path: &StashFilePath, now: Instant) -> Option<SourceRead> {
        let file = self.files.get(path)?;
        let read = SourceRead {
            source: file.origin.source()?,
            bytes: file.len,
        };
        if file.used.is_some() {
            self.set_used(path);
        }
        self.extend_expiry(path, now);
        Some(read)
    }

    /// When the next refresh or expiry is due: the earliest one, or one
    /// shortest interval after `now` when that is sooner, because a file
    /// written after `now` is due no sooner than that. `None` when no source
    /// refreshes or expires.
    pub(crate) fn next_due(&self, now: Instant) -> Option<Instant> {
        let shortest = self
            .refresh_intervals
            .iter()
            .chain(&self.expiry_intervals)
            .flatten()
            .min()?;
        let written_later = now.checked_add(*shortest)?;
        let first = [self.refreshes.first(), self.expiries.first()]
            .into_iter()
            .flatten()
            .map(|(at, _)| *at)
            .min();
        Some(first.map_or(written_later, |at| at.min(written_later)))
    }

    /// The path of each record and snapshot of `source`, in no order. A
    /// virtual file is not a record.
    pub fn records_of(&self, source: usize) -> impl Iterator<Item = &StashFilePath> {
        self.files
            .iter()
            .filter(move |(_, file)| file.origin.source() == Some(source))
            .map(|(path, _)| path)
    }

    /// Every path that the index holds.
    #[cfg(test)]
    pub(crate) fn paths(&self) -> (Vec<StashFilePath>, Vec<StashDirPath>) {
        (
            self.files.keys().cloned().collect(),
            self.dirs.keys().cloned().collect(),
        )
    }

    /// Place `entry`, a record of `source`, under its root, as a fetch at
    /// `now` returned it: its refresh and expiry clocks start at `now`, and
    /// its mtime is the wall time `wall` that Stash writes it. A
    /// record that is already placed keeps its path. An entry with no content,
    /// or a copy of a note of the mount, places nothing.
    pub(crate) fn insert(
        &mut self,
        change: &mut Change,
        source: usize,
        entry: BackendEntry,
        now: Instant,
        wall: SystemTime,
    ) -> Placed {
        if let Some(note) = entry.key.as_deref().and_then(|key| self.notes.get(key)) {
            return Placed::Note(note.clone());
        }
        let Some(root) = self.roots.get(source).cloned() else {
            return Placed::Taken;
        };
        let Some(content) = entry.content else {
            return Placed::NoContent;
        };
        let key = Key {
            source,
            id: entry.id,
        };
        let bytes = content.bytes;
        let known = self.keys.get(&key).cloned();
        let path = match known {
            Some(path) => path,
            None => {
                let candidates = std::iter::once(entry.path).chain(entry.disambiguated_path);
                match self.free_path(&root, candidates) {
                    Some(path) => path,
                    None => return Placed::Taken,
                }
            }
        };
        let placed = self.place_record(change, path, key, bytes, wall, now);
        if let Placed::At(path) = &placed {
            self.extend_expiry(path, now);
        }
        placed
    }

    /// Place `bytes` at `path` under the root of `source`, written at `now`
    /// and at the wall time `wall`, its mtime, as bytes that no fetch makes
    /// again, such as a tool call's result. The budget counts it and can evict
    /// it, as a record, but it is never fetched. A snapshot larger than the
    /// whole budget leaves the index.
    pub(crate) fn insert_snapshot(
        &mut self,
        change: &mut Change,
        source: usize,
        path: &BackendFilePath,
        bytes: Arc<[u8]>,
        now: Instant,
        wall: SystemTime,
    ) -> Placed {
        if bytes.len() > self.max_bytes {
            return self.refuse_snapshot(change, source, path);
        }
        let Some(path) = self.snapshot_path(source, path) else {
            return Placed::Taken;
        };
        self.put(change, &path, Origin::Snapshot { source }, bytes, wall);
        if let Some(file) = self.files.get_mut(&path) {
            file.placed_at = Some(now);
        }
        self.set_used(&path);
        self.extend_expiry(&path, now);
        self.evict(change, Some(&path));
        Placed::At(path)
    }

    /// Place no snapshot of `source` at `path`, because it is too large. The
    /// older snapshot of `source` at `path` leaves the index, so that no
    /// reader takes it for the newer one.
    pub(crate) fn refuse_snapshot(
        &mut self,
        change: &mut Change,
        source: usize,
        path: &BackendFilePath,
    ) -> Placed {
        let Some(path) = self.snapshot_path(source, path) else {
            return Placed::Taken;
        };
        self.remove(change, &path);
        Placed::TooLarge
    }

    /// Place no newer copy of the record `id` of `source`, because it is too
    /// large. The older copy of the record leaves the index, so that no reader
    /// takes it for the newer one, as [`refuse_snapshot`](Self::refuse_snapshot)
    /// does for a snapshot.
    pub(crate) fn refuse_record(
        &mut self,
        change: &mut Change,
        source: usize,
        id: &BackendId,
    ) -> Placed {
        self.remove_record(
            change,
            &Key {
                source,
                id: id.clone(),
            },
        );
        Placed::TooLarge
    }

    /// The mount path of a snapshot of `source` at `path`, when the path is
    /// free or holds an older snapshot of `source`.
    fn snapshot_path(&self, source: usize, path: &BackendFilePath) -> Option<StashFilePath> {
        let path = self.roots.get(source)?.join_file(path);
        // A kind's own layout gives a tool's result the same path at each call,
        // so the newer result of the same source takes the place of the older one.
        let own = self.files.get(&path).is_some_and(
            |file| matches!(file.origin, Origin::Snapshot { source: holder } if holder == source),
        );
        (own || self.is_free(&path)).then_some(path)
    }

    /// Know the note at `path` by the key of its copy, so that no copy of it
    /// is placed.
    pub fn add_note(&mut self, key: Arc<str>, path: StashFilePath) {
        self.notes.insert(key, path);
    }

    /// How many notes that [`Index::add_note`] knows the local store `store`
    /// saved in `session`.
    pub(crate) fn session_notes(&self, store: &str, session: &SessionId) -> usize {
        (self.notes.keys())
            .filter(|key| is_session_note(key, store, session))
            .count()
    }

    /// Whether `path` is the file of a note that [`Index::add_note`] knows.
    pub(crate) fn is_note(&self, path: &StashFilePath) -> bool {
        self.notes.values().any(|note| note == path)
    }

    /// Take out the record `key`, with each directory that this leaves empty.
    pub(crate) fn remove_record(&mut self, change: &mut Change, key: &Key) {
        if let Some(path) = self.keys.get(key).cloned() {
            self.remove(change, &path);
        }
    }

    /// Where the record `key` is placed.
    pub(crate) fn path_of(&self, key: &Key) -> Option<&StashFilePath> {
        self.keys.get(key)
    }

    /// Place a virtual file at `path`, or replace one placed before, with the
    /// wall time `wall` that Stash writes it as its mtime. False
    /// when a record or a directory holds the path.
    pub(crate) fn put_virtual(
        &mut self,
        change: &mut Change,
        path: &StashFilePath,
        bytes: Arc<[u8]>,
        wall: SystemTime,
    ) -> bool {
        let placeable = match self.files.get(path) {
            Some(file) => matches!(file.origin, Origin::Virtual),
            None => self.is_free(path),
        };
        if !placeable {
            return false;
        }
        self.keep(path.parent());
        self.put(change, path, Origin::Virtual, bytes, wall);
        true
    }

    /// Replace the bytes of the record `key` with what a refetch returned, at
    /// its path. A refetch that changes the bytes writes the file, so its
    /// mtime becomes the wall time `wall`, and a refetch that does not leaves
    /// the mtime of the last write ([`Self::put`]). Its age, its place in the
    /// eviction order, and its expiry clock stay, because a refresh is not a
    /// use. `None` when the record left the index while it was fetched.
    pub(crate) fn refreshed(
        &mut self,
        change: &mut Change,
        key: &Key,
        bytes: Arc<[u8]>,
        now: Instant,
        wall: SystemTime,
    ) -> Option<Placed> {
        let path = self.keys.get(key).cloned()?;
        Some(self.replace_record(change, path, key.clone(), bytes, wall, now))
    }

    /// Drop each file of `paths`, because the disk did not get it. The index
    /// never holds a file that is not on disk.
    pub(crate) fn forget<'a>(&mut self, paths: impl IntoIterator<Item = &'a StashFilePath>) {
        for path in paths {
            self.drop_file(path);
        }
    }

    /// The first of `candidates` under `root` that nothing holds, as a path in
    /// the mount.
    fn free_path(
        &self,
        root: &MountRoot,
        candidates: impl IntoIterator<Item = BackendFilePath>,
    ) -> Option<StashFilePath> {
        candidates
            .into_iter()
            .map(|path| root.join_file(&path))
            .find(|path| self.is_free(path))
    }

    /// Put the record `key` at `path` as [`Self::replace_record`] does, with
    /// its age starting at `now`, and make it the most recently used.
    fn place_record(
        &mut self,
        change: &mut Change,
        path: StashFilePath,
        key: Key,
        bytes: Arc<[u8]>,
        mtime: SystemTime,
        now: Instant,
    ) -> Placed {
        let placed = self.replace_record(change, path, key, bytes, mtime, now);
        if let Placed::At(path) = &placed {
            if let Some(file) = self.files.get_mut(path) {
                file.placed_at = Some(now);
            }
            self.set_used(path);
        }
        placed
    }

    /// Put the record `key` at `path`, to be fetched again one refresh
    /// interval of its source after `now`. A record that `path` held keeps its
    /// age and its place in the eviction order. A record larger than the whole
    /// budget leaves the index instead.
    fn replace_record(
        &mut self,
        change: &mut Change,
        path: StashFilePath,
        key: Key,
        bytes: Arc<[u8]>,
        mtime: SystemTime,
        now: Instant,
    ) -> Placed {
        if bytes.len() > self.max_bytes {
            self.remove(change, &path);
            return Placed::TooLarge;
        }
        let refresh_at = self.refresh_at(key.source, now);
        self.put(change, &path, Origin::Record { key }, bytes, mtime);
        self.set_refresh_at(&path, refresh_at);
        self.evict(change, Some(&path));
        Placed::At(path)
    }

    /// Record `bytes` at `path`, and write them when they changed. `mtime` is
    /// the wall time of this write, so a file whose bytes do not change keeps
    /// the mtime of the write that put them there, and is not written again. A
    /// file that `path` held before keeps its place in the eviction, refresh,
    /// and expiry orders until the caller sets them.
    fn put(
        &mut self,
        change: &mut Change,
        path: &StashFilePath,
        origin: Origin,
        bytes: Arc<[u8]>,
        mtime: SystemTime,
    ) {
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        let previous = self.files.remove(path);
        match &previous {
            Some(previous) if previous.origin.budgeted() => self.bytes -= previous.len,
            Some(_) => {}
            None => self.count_in(path),
        }
        if let Some(key) = origin.key() {
            self.keys.insert(key.clone(), path.clone());
        }
        if origin.budgeted() {
            self.bytes += bytes.len();
        }
        let unchanged = previous
            .as_ref()
            .is_some_and(|previous| previous.hash == hash);
        // No write, so the index keeps the mtime that the file on disk has.
        let mtime = match &previous {
            Some(previous) if unchanged => previous.mtime,
            _ => mtime,
        };
        let (used, refresh_at, expires_at, words, placed_at) = previous
            .map(|previous| {
                (
                    previous.used,
                    previous.refresh_at,
                    previous.expires_at,
                    previous.words,
                    previous.placed_at,
                )
            })
            .unwrap_or_default();
        let kind = origin.kind();
        self.files.insert(
            path.clone(),
            File {
                origin,
                len: bytes.len(),
                hash,
                mtime,
                used,
                refresh_at,
                expires_at,
                words,
                placed_at,
            },
        );
        if !unchanged {
            let write = Write {
                bytes,
                mtime,
                digest: hash,
                kind,
            };
            change.write(path.clone(), write);
        }
    }

    /// Take the file at `path` out, with each directory that it leaves empty.
    fn remove(&mut self, change: &mut Change, path: &StashFilePath) {
        if !self.files.contains_key(path) {
            return;
        }
        for dir in self.drop_file(path) {
            change.remove_dir(dir);
        }
        change.remove_file(path.clone());
    }

    /// Take the file at `path` out of the index, with no disk change. Returns
    /// the directories that this leaves empty and that do not stay, deepest
    /// first.
    fn drop_file(&mut self, path: &StashFilePath) -> Vec<StashDirPath> {
        self.set_refresh_at(path, None);
        self.set_expires_at(path, None);
        self.clear_used(path);
        let Some(file) = self.files.remove(path) else {
            return Vec::new();
        };
        if let Some(key) = file.origin.key() {
            self.keys.remove(key);
        }
        if file.origin.budgeted() {
            self.bytes -= file.len;
        }
        self.count_out(path)
    }
}

#[derive(Clone, Debug)]
struct File {
    origin: Origin,
    len: usize,
    hash: [u8; 32],
    mtime: SystemTime,
    /// Its entry in `Index::eviction`. `None` for a virtual file.
    used: Option<u64>,
    /// Its entry in `Index::refreshes`. `None` if it is never fetched again.
    refresh_at: Option<Instant>,
    /// Its entry in `Index::expiries`. `None` if it stays.
    expires_at: Option<Instant>,
    /// The keywords of the searches that placed it, newest first.
    words: Words,
    /// When it was last placed: by a start, a search, or a tool call, but not
    /// by a refresh. `None` for a virtual file, and for a restored file older
    /// than the clock can show.
    placed_at: Option<Instant>,
}

/// A read of a file that a source holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceRead {
    /// The index of the source in the mount.
    pub source: usize,
    pub bytes: usize,
}

/// Where a file's bytes come from.
#[derive(Clone, Debug)]
enum Origin {
    /// A source's record. The budget counts it, and it can be evicted.
    Record { key: Key },
    /// Bytes under the root of `source` that no fetch makes again, such as a
    /// tool call's result. The budget counts it, and it can be evicted, but
    /// it is never fetched.
    Snapshot { source: usize },
    /// A file that Stash makes, such as a `_sources` page. The budget does
    /// not count it, and it is never evicted or fetched.
    Virtual,
}

impl Origin {
    fn key(&self) -> Option<&Key> {
        match self {
            Origin::Record { key } => Some(key),
            Origin::Snapshot { .. } | Origin::Virtual => None,
        }
    }

    /// A file of a source: the budget counts it, and it can be evicted.
    fn budgeted(&self) -> bool {
        self.source().is_some()
    }

    /// The source whose root holds the file.
    fn source(&self) -> Option<usize> {
        match self {
            Origin::Record { key } => Some(key.source),
            Origin::Snapshot { source } => Some(*source),
            Origin::Virtual => None,
        }
    }

    fn kind(&self) -> Kind {
        match self {
            Origin::Record { key } => Kind::Record { id: key.id.clone() },
            Origin::Snapshot { .. } => Kind::Snapshot,
            Origin::Virtual => Kind::Virtual,
        }
    }
}

/// One record of one source.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) source: usize,
    pub(crate) id: BackendId,
}

/// What a projection holds, for `status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stats {
    /// The files of each source, in configuration order. A tool call's
    /// result counts under its source.
    pub sources: Vec<SourceStats>,
    /// The files that Stash writes to describe the mount, such as the
    /// `_sources` pages. The cache does not count them.
    pub stash: FileCount,
    /// The bytes of the sources' files, which `cache_max_bytes` bounds.
    pub cache_bytes: usize,
    pub cache_max_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceStats {
    pub root: MountRoot,
    pub files: FileCount,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileCount {
    pub files: usize,
    pub bytes: usize,
}

/// The budget and the default intervals of a projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_bytes: usize,
    /// The refresh interval of a source that sets none.
    pub refresh_interval: Option<Duration>,
    /// The expiry interval of a source that sets none.
    pub expiry_interval: Option<Duration>,
}

/// The expiry interval of `spec`: its own, or the default of `limits`. Zero
/// turns the expiry off, as it turns the refresh off, so a source can keep its
/// files under a top-level expiry.
pub(crate) fn expiry_interval(spec: &SourceSpec, limits: Limits) -> Option<Duration> {
    let interval = spec.source.intervals().expiry.or(limits.expiry_interval);
    interval.filter(|interval| !interval.is_zero())
}

/// What [`Index::insert`] did with a record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Placed {
    At(StashFilePath),
    /// The path and its alternative are taken by something else.
    Taken,
    /// The record is larger than the whole budget.
    TooLarge,
    NoContent,
    /// A copy of a note of the mount, whose file is at this path.
    Note(StashFilePath),
}

/// `dir` and each of its ancestors, shallowest first, without the root.
pub(crate) fn ancestors(dir: &StashDirPath) -> impl DoubleEndedIterator<Item = StashDirPath> + '_ {
    (1..=dir.depth()).map(|depth| StashDirPath::from_names(dir.names().iter().take(depth).cloned()))
}

#[cfg(test)]
mod tests;
