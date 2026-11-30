//! A restart: the files that the last run of the mount wrote, and that are
//! still as it wrote them, go back into the index with no fetch and no write.

use std::time::{Duration, Instant, SystemTime};

use stash_path::{MountRoot, StashFilePath};

use super::{Change, File, Index, Key, Kind, Origin, Words};

/// The files that [`crate::claim`] found as the last run of the mount wrote
/// them. [`crate::hydrate`] takes them back.
#[derive(Debug, Default)]
pub struct Restored {
    pub(crate) files: Vec<RestoredFile>,
}

#[derive(Debug)]
pub(crate) struct RestoredFile {
    pub(crate) path: StashFilePath,
    pub(crate) kind: Kind,
    pub(crate) digest: [u8; 32],
    pub(crate) len: usize,
    pub(crate) mtime: SystemTime,
    /// When Stash wrote the file, which starts its refresh and expiry clocks.
    pub(crate) written_at: SystemTime,
    pub(crate) words: Words,
}

impl Restored {
    /// How many records of the source at `root` the last run kept that are
    /// still in their `expiry` at `wall`. A record whose expiry ended leaves at
    /// the first refresh pass, so it does not count as kept.
    pub(crate) fn records_under(
        &self,
        root: &MountRoot,
        expiry: Option<Duration>,
        wall: SystemTime,
    ) -> usize {
        self.files
            .iter()
            .filter(|file| matches!(file.kind, Kind::Record { .. }))
            .filter(|file| root.strip_dir(file.path.parent()).is_some())
            .filter(|file| {
                expiry.is_none_or(|expiry| {
                    file.written_at
                        .checked_add(expiry)
                        .is_none_or(|ends| ends > wall)
                })
            })
            .count()
    }
}

impl Index {
    /// Take back each record and snapshot of `restored`. Each one keeps the
    /// rest of its refresh and expiry intervals at `wall`, the clock time of
    /// `now`, because a restart keeps no read history. A file under the
    /// root of no source of the index stays on disk and out of the index, so
    /// that a source that did not start gets its files back at a later start.
    /// Then the budget evicts the records that do not fit.
    pub(crate) fn restore(
        &mut self,
        change: &mut Change,
        restored: Restored,
        now: Instant,
        wall: SystemTime,
    ) {
        let mut files = restored.files;
        // Oldest first: a restart keeps no read history, so the budget evicts
        // by write time until the agent reads again.
        files.sort_by_key(|file| file.written_at);
        for file in files {
            let Some(source) = self.source_of(&file.path) else {
                continue;
            };
            let origin = match file.kind {
                Kind::Record { id } => Origin::Record {
                    key: Key { source, id },
                },
                Kind::Snapshot => Origin::Snapshot { source },
                Kind::Virtual => continue,
            };
            let taken = origin.key().is_some_and(|key| self.keys.contains_key(key));
            if taken || !self.is_free(&file.path) {
                continue;
            }
            // As a write refuses it, so does a restore: a file larger than the
            // whole budget would empty the mount and still not fit.
            if origin.budgeted() && file.len > self.max_bytes {
                change.remove_file(file.path);
                continue;
            }
            self.count_in(&file.path);
            if let Some(key) = origin.key() {
                self.keys.insert(key.clone(), file.path.clone());
            }
            if origin.budgeted() {
                self.bytes += file.len;
            }
            let is_record = origin.key().is_some();
            let budgeted = origin.budgeted();
            let age = wall.duration_since(file.written_at).unwrap_or_default();
            self.files.insert(
                file.path.clone(),
                File {
                    origin,
                    len: file.len,
                    hash: file.digest,
                    mtime: file.mtime,
                    used: None,
                    refresh_at: None,
                    expires_at: None,
                    words: file.words,
                    placed_at: if budgeted { now.checked_sub(age) } else { None },
                },
            );
            let left = |interval: Option<std::time::Duration>| {
                interval.and_then(|interval| now.checked_add(interval.saturating_sub(age)))
            };
            if budgeted {
                self.set_used(&file.path);
            }
            if is_record {
                let refresh_at = left(self.refresh_intervals.get(source).copied().flatten());
                self.set_refresh_at(&file.path, refresh_at);
            }
            let expires_at = left(self.expiry_intervals.get(source).copied().flatten());
            self.set_expires_at(&file.path, expires_at);
        }
        self.evict(change, None);
    }

    /// The source whose root holds `path`.
    fn source_of(&self, path: &StashFilePath) -> Option<usize> {
        self.roots
            .iter()
            .position(|root| root.strip_dir(path.parent()).is_some())
    }
}
