use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use stash_backend::BackendId;
use stash_path::{StashDirPath, StashFilePath};

use super::Words;

/// What one step does to the files on disk. A later part of the step wins:
/// a file written and then evicted is only removed.
#[derive(Debug, Default)]
pub struct Change {
    /// Directories that must exist even when they hold no file.
    pub(crate) dirs: BTreeSet<StashDirPath>,
    pub(crate) writes: BTreeMap<StashFilePath, Write>,
    pub(crate) removed_files: BTreeSet<StashFilePath>,
    pub(crate) removed_dirs: BTreeSet<StashDirPath>,
    /// The keywords of each file whose keywords changed, for the manifest.
    pub(crate) words: BTreeMap<StashFilePath, Words>,
}

impl Change {
    pub(crate) fn is_empty(&self) -> bool {
        self.dirs.is_empty()
            && self.writes.is_empty()
            && self.removed_files.is_empty()
            && self.removed_dirs.is_empty()
            && self.words.is_empty()
    }

    pub(super) fn dir(&mut self, dir: StashDirPath) {
        self.removed_dirs.remove(&dir);
        self.dirs.insert(dir);
    }

    pub(super) fn write(&mut self, path: StashFilePath, write: Write) {
        self.removed_files.remove(&path);
        for dir in path.ancestors() {
            self.removed_dirs.remove(&dir);
        }
        self.writes.insert(path, write);
    }

    pub(super) fn remove_file(&mut self, path: StashFilePath) {
        self.writes.remove(&path);
        self.words.remove(&path);
        self.removed_files.insert(path);
    }

    pub(super) fn words(&mut self, path: StashFilePath, words: Words) {
        self.words.insert(path, words);
    }

    pub(super) fn remove_dir(&mut self, dir: StashDirPath) {
        self.dirs.remove(&dir);
        self.removed_dirs.insert(dir);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Write {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) mtime: SystemTime,
    /// The SHA-256 of `bytes`.
    pub(crate) digest: [u8; 32],
    pub(crate) kind: Kind,
}

/// What a file of the mount holds, and so what a restart does with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Kind {
    /// A copy of the record `id` of the source whose root holds the file. A
    /// fetch can make it again, so the byte budget can evict it.
    Record { id: BackendId },
    /// Bytes that no fetch can make again, such as a tool call's result. No
    /// refresh replaces it, but the byte budget, its expiry interval, and a
    /// prune remove it as they remove a record.
    Snapshot,
    /// A file that the daemon makes from its own state, such as a `_sources`
    /// page. Each start makes it again.
    Virtual,
}
