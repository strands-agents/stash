//! When each record is fetched again. Only this file changes
//! `Index::refreshes`, and only `set_refresh_at` changes `File::refresh_at`,
//! so the two always agree.

use std::time::Instant;

use stash_path::StashFilePath;

use super::{Index, Key};

impl Index {
    /// Take up to `max` records whose refresh interval ended by `now`,
    /// earliest first. Each one is due again one interval after `now`, so a
    /// refetch that fails is tried again later. It reads only the records that
    /// are due.
    pub(crate) fn take_due_refreshes(&mut self, now: Instant, max: usize) -> Vec<Key> {
        let mut due = Vec::new();
        while due.len() < max {
            let Some((at, path)) = self.refreshes.first().cloned() else {
                break;
            };
            if at > now {
                break;
            }
            let key = self
                .files
                .get(&path)
                .and_then(|file| file.origin.key())
                .cloned();
            match key {
                Some(key) => {
                    let next = self.refresh_at(key.source, now);
                    self.set_refresh_at(&path, next);
                    due.push(key);
                }
                None => {
                    self.refreshes.remove(&(at, path));
                }
            }
        }
        due
    }

    /// When a record of `source` fetched at `now` is fetched again. `None`
    /// when the source does not refresh.
    pub(super) fn refresh_at(&self, source: usize, now: Instant) -> Option<Instant> {
        let interval = self.refresh_intervals.get(source).copied().flatten()?;
        now.checked_add(interval)
    }

    /// Set when the record at `path` is fetched again. `None` never fetches it.
    pub(super) fn set_refresh_at(&mut self, path: &StashFilePath, at: Option<Instant>) {
        let Some(file) = self.files.get_mut(path) else {
            return;
        };
        if let Some(previous) = std::mem::replace(&mut file.refresh_at, at) {
            self.refreshes.remove(&(previous, path.clone()));
        }
        if let Some(at) = at {
            self.refreshes.insert((at, path.clone()));
        }
    }
}
