//! When each file of a source leaves the mount. Only this file changes
//! `Index::expiries`, and only `set_expires_at` changes `File::expires_at`, so
//! the two always agree. A write of the file by a listing, the hydration, a
//! search, or a tool call starts its clock again, and so does a read by the
//! agent. A refresh does not, or a file that refreshes more often than it
//! expires would never expire.

use std::time::Instant;

use stash_path::StashFilePath;

use super::{Change, Index};

impl Index {
    /// Remove each file whose expiry interval ended by `now`, with each
    /// directory that this leaves empty. It reads only the files that are due.
    pub(crate) fn expire(&mut self, change: &mut Change, now: Instant) {
        let mut removed = 0usize;
        while let Some((at, path)) = self.expiries.first().cloned() {
            if at > now {
                break;
            }
            tracing::debug!("expired {path}");
            self.remove(change, &path);
            removed += 1;
        }
        if removed > 0 {
            tracing::info!("expired {removed} files");
        }
    }

    /// Start the expiry clock of the file at `path` again, at `now`. A write
    /// starts it too, not only a read, because `ReadDetector` finds reads in
    /// the tool calls of the agent and can miss one.
    pub(super) fn extend_expiry(&mut self, path: &StashFilePath, now: Instant) {
        let at = self
            .files
            .get(path)
            .and_then(|file| file.origin.source())
            .and_then(|source| self.expires_at(source, now));
        self.set_expires_at(path, at);
    }

    /// When a file of `source` written or read at `now` leaves the mount.
    /// `None` when the source keeps its files.
    pub(super) fn expires_at(&self, source: usize, now: Instant) -> Option<Instant> {
        let interval = self.expiry_intervals.get(source).copied().flatten()?;
        now.checked_add(interval)
    }

    /// Set when the file at `path` leaves the mount. `None` keeps it.
    pub(super) fn set_expires_at(&mut self, path: &StashFilePath, at: Option<Instant>) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        if let Some(previous) = std::mem::replace(&mut file.expires_at, at) {
            self.expiries.remove(&(previous, path.clone()));
        }
        if let Some(at) = at {
            self.expiries.insert((at, path.clone()));
        }
    }
}
