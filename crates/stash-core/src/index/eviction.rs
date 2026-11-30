//! The byte budget: which file of a source leaves first when the files do not
//! fit. A file of a source is a record or a snapshot.
//! Only this file changes `Index::eviction`, and only `set_used` and
//! `clear_used` change `File::used`, so the two always agree. A file is used
//! when it is placed and when the agent reads it.

use std::time::Instant;

use serde::{Deserialize, Serialize};
use stash_path::StashFilePath;

use super::{Change, Index};

/// The share of the budget, in percent, that the files fill after an eviction.
pub(super) const DEFAULT_TARGET_EVICTION_PERCENT: f64 = 80.0;

/// `percent` of `max_bytes`, rounded to the nearest byte.
pub(super) fn target_eviction_bytes(max_bytes: usize, percent: f64) -> usize {
    // f64 is exact up to 2^53 bytes, and `as usize` saturates.
    (max_bytes as f64 * percent / 100.0).round() as usize
}

/// What [`Index::compact`] removed, and what the files fill after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compacted {
    pub files: usize,
    pub freed: usize,
    pub bytes: usize,
    pub max_bytes: usize,
}

impl Index {
    /// Remove the least recently used files until they fill at most
    /// `target_percent` of the budget, or `target_eviction_bytes` when it is
    /// `None`. A percent outside 0 to 100 is an error.
    pub fn compact(
        &mut self,
        change: &mut Change,
        target_percent: Option<f64>,
    ) -> Result<Compacted, String> {
        let limit = match target_percent {
            None => self.target_eviction_bytes,
            Some(percent) if (0.0..=100.0).contains(&percent) => {
                target_eviction_bytes(self.max_bytes, percent)
            }
            Some(percent) => {
                return Err(format!("the percent must be from 0 to 100, got {percent}"));
            }
        };
        Ok(self.evict_to(change, limit, None))
    }

    /// Remove each file of a source that was last placed before `cutoff`. A
    /// restored file older than the clock can show is before each cutoff. `None`, a
    /// cutoff older than the clock can show, removes nothing.
    pub fn prune(&mut self, change: &mut Change, cutoff: Option<Instant>) -> Compacted {
        let old: Vec<(StashFilePath, usize)> = self
            .files
            .iter()
            .filter(|(_, file)| file.origin.budgeted() && file.placed_at < cutoff)
            .map(|(path, file)| (path.clone(), file.len))
            .collect();
        for (path, _) in &old {
            self.remove(change, path);
        }
        Compacted {
            files: old.len(),
            freed: old.iter().map(|(_, len)| len).sum(),
            bytes: self.bytes,
            max_bytes: self.max_bytes,
        }
    }

    /// Make the file at `path` the most recently used.
    pub(crate) fn set_used(&mut self, path: &StashFilePath) {
        let next = self.next;
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        if let Some(previous) = file.used.replace(next) {
            self.eviction.remove(&(previous, path.clone()));
        }
        self.eviction.insert((next, path.clone()));
        self.next += 1;
    }

    /// Take the file at `path` out of the eviction order.
    pub(super) fn clear_used(&mut self, path: &StashFilePath) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        if let Some(used) = file.used.take() {
            self.eviction.remove(&(used, path.clone()));
        }
    }

    /// Over the budget, remove the least recently used files other than
    /// `keep` until they fill at most `target_eviction_bytes` and `keep` fits.
    pub(super) fn evict(&mut self, change: &mut Change, keep: Option<&StashFilePath>) {
        if self.bytes <= self.max_bytes {
            return;
        }
        let kept = keep
            .and_then(|path| self.files.get(path))
            .map_or(0, |file| file.len);
        let limit = (self.target_eviction_bytes + kept).min(self.max_bytes);
        self.evict_to(change, limit, keep);
    }

    /// Remove the least recently used files other than `keep` until the
    /// files fill at most `limit`. Each removal reads only the front of the
    /// order.
    fn evict_to(
        &mut self,
        change: &mut Change,
        limit: usize,
        keep: Option<&StashFilePath>,
    ) -> Compacted {
        let mut removed = 0usize;
        let mut freed = 0usize;
        while self.bytes > limit {
            let Some(oldest) = self
                .eviction
                .iter()
                .map(|(_, path)| path)
                .find(|path| Some(*path) != keep)
                .cloned()
            else {
                break;
            };
            freed += self.files.get(&oldest).map_or(0, |file| file.len);
            tracing::debug!("evicted {oldest}");
            self.remove(change, &oldest);
            removed += 1;
        }
        if removed > 0 {
            tracing::info!(
                "evicted {removed} files ({freed} bytes); the projection holds {} of {} bytes",
                self.bytes,
                self.max_bytes,
            );
        }
        Compacted {
            files: removed,
            freed,
            bytes: self.bytes,
            max_bytes: self.max_bytes,
        }
    }
}
