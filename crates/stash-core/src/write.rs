//! The writes of a mount after its start. The caller owns the state: the
//! sources, and the [`Index`] of every file under a lock that orders the
//! writes. `None` in the lock is a mount that stopped, and it takes no write.
//! Each function returns after its files are on disk.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use stash_backend::{BackendErrorKind, CallFolder, RecordLifecycle};
use stash_path::{MountRoot, StashFilePath};
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;

use crate::disk::{self, MountDir};
use crate::index::{Change, Compacted, Index, Key, Placed};
use crate::sources::{SourceSpec, refetch};

/// The most due records that one pass of [`refresh`] fetches before it
/// writes them.
const REFRESH_BATCH: usize = 16;

/// Why a write to a mount that stopped fails.
pub(crate) const STOPPED: &str = "the mount has stopped";

/// The largest file of a tool result that the mount saves is
/// `cache_max_bytes / CALL_FILES_PER_CACHE` (25%), so that one file cannot
/// fill most of the mount.
const CALL_FILES_PER_CACHE: usize = 4;

/// Write `change` into `dir`. `index` forgets each file of `change` that is
/// not on disk after it, so that it holds no file that is not on disk: one
/// whose write failed, and one whose path holds what someone else made.
pub async fn write(index: &mut Index, dir: &MountDir, change: Change) -> Result<(), String> {
    if change.is_empty() {
        return Ok(());
    }
    let dir = dir.clone();
    let applied = spawn_blocking(move || disk::apply(&dir, &change))
        .await
        .map_err(|error| format!("a write panicked: {error}"))?;
    index.forget(&applied.missing);
    match applied.error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// What [`write_call_result`] wrote.
#[derive(Debug)]
pub struct CallWritten {
    /// What the mount did with each record of the call, in the order of
    /// `CallFolder::records`.
    pub outcomes: Vec<CallOutcome>,
    /// The largest file that the mount saves, 25% of `cache_max_bytes`.
    pub max_file_bytes: usize,
}

/// What the mount did with one record of a tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallOutcome {
    /// Its file is on disk, at this mount path.
    Placed(StashFilePath),
    /// It is larger than `max_file_bytes`, so the mount keeps none of it.
    TooLarge,
    /// The mount did not place it for another reason, which the log names:
    /// its path is taken, or it has no content.
    NotPlaced,
}

impl CallWritten {
    /// The mount path of each file on disk.
    pub fn placed(&self) -> impl Iterator<Item = &StashFilePath> {
        self.outcomes.iter().filter_map(|outcome| match outcome {
            CallOutcome::Placed(path) => Some(path),
            _ => None,
        })
    }
}

/// Write a tool call's result under the source at `root`: each snapshot
/// record as a file that no fetch can reproduce, and each other record as a
/// record, which keeps the path of a record already placed and refreshes as
/// any other. Paths are relative to `root`. A file with a bad or taken path is
/// skipped with a warning.
pub async fn write_call_result(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    root: &MountRoot,
    folder: &CallFolder,
) -> Result<CallWritten, String> {
    let source = sources
        .iter()
        .position(|spec| spec.root == *root)
        .ok_or_else(|| format!("no source is mounted at {root}"))?;
    let mut files = files.lock().await;
    let Some(index) = files.as_mut() else {
        return Err(STOPPED.to_string());
    };
    let mut change = Change::default();
    let (now, wall) = (now(), SystemTime::now());
    let max_file_bytes = index.max_bytes() / CALL_FILES_PER_CACHE;
    let mut outcomes = Vec::new();
    for record in &folder.records {
        let entry = &record.entry;
        let bytes = entry
            .content
            .as_ref()
            .map_or(0, |content| content.bytes.len());
        let outcome = match (&entry.content, record.lifecycle) {
            (Some(_), RecordLifecycle::Snapshot) if bytes > max_file_bytes => {
                index.refuse_snapshot(&mut change, source, &entry.path)
            }
            (Some(content), RecordLifecycle::Snapshot) => index.insert_snapshot(
                &mut change,
                source,
                &entry.path,
                std::sync::Arc::clone(&content.bytes),
                now,
                wall,
            ),
            _ if bytes > max_file_bytes => index.refuse_record(&mut change, source, &entry.id),
            _ => index.insert(&mut change, source, entry.clone(), now, wall),
        };
        let path = &entry.path;
        outcomes.push(match outcome {
            Placed::At(placed_at) => CallOutcome::Placed(placed_at),
            Placed::TooLarge => {
                tracing::warn!(
                    "{root}: not placing {path:?}: it is larger than {max_file_bytes} bytes, \
                     {}% of cache_max_bytes",
                    100 / CALL_FILES_PER_CACHE
                );
                CallOutcome::TooLarge
            }
            Placed::Taken => {
                tracing::warn!("{root}: not placing {path:?}: the path is taken");
                CallOutcome::NotPlaced
            }
            other => {
                tracing::warn!("{root}: not placing {path:?}: {other:?}");
                CallOutcome::NotPlaced
            }
        });
    }
    write(index, dir, change).await?;
    // A file whose path held what someone else made is not on disk.
    for outcome in &mut outcomes {
        if matches!(outcome, CallOutcome::Placed(path) if !index.holds(path)) {
            *outcome = CallOutcome::NotPlaced;
        }
    }
    Ok(CallWritten {
        outcomes,
        max_file_bytes,
    })
}

/// Evict the least recently used files of the mount until they fill at
/// most `target_percent` of the budget ([`Index::compact`]), and remove their
/// files from `dir`.
pub async fn compact(
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    target_percent: Option<f64>,
) -> Result<Compacted, String> {
    remove_with(files, dir, |index, change| {
        index.compact(change, target_percent)
    })
    .await
}

/// Remove each file of a source that was last placed more than
/// `older_than` ago ([`Index::prune`]), and remove its file from `dir`.
pub async fn prune(
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    older_than: Duration,
) -> Result<Compacted, String> {
    let cutoff = now().checked_sub(older_than);
    remove_with(files, dir, |index, change| Ok(index.prune(change, cutoff))).await
}

/// Let `remove` take files out of the index, and remove their files from
/// `dir`.
async fn remove_with(
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    remove: impl FnOnce(&mut Index, &mut Change) -> Result<Compacted, String>,
) -> Result<Compacted, String> {
    let mut files = files.lock().await;
    let Some(index) = files.as_mut() else {
        return Err(STOPPED.to_string());
    };
    let mut change = Change::default();
    let removed = remove(index, &mut change)?;
    write(index, dir, change).await?;
    Ok(removed)
}

/// Place `bytes` at `path` as a virtual file, as a start places the
/// `_sources` pages, and write it into `dir`. The caller holds the `files`
/// lock of `index`. A path that holds a file that someone else made or changed
/// is an error.
pub async fn put_virtual(
    index: &mut Index,
    dir: &MountDir,
    path: &StashFilePath,
    bytes: Vec<u8>,
) -> Result<(), String> {
    let mut change = Change::default();
    if !index.put_virtual(&mut change, path, bytes.into(), SystemTime::now()) {
        return Err(format!("{path} is taken"));
    }
    write(index, dir, change).await?;
    if !index.holds(path) {
        return Err(format!("{path} holds a file that Stash did not write"));
    }
    Ok(())
}

/// Remove each file whose expiry interval ended. Then fetch again each record
/// whose refresh interval ended, write what changed, and remove each record
/// that its source no longer has or whose file someone removed. Any other
/// failure keeps the file, and the record is fetched again one refresh
/// interval later. Returns when to call this again, or `None` when the mount
/// has stopped or no source refreshes or expires.
pub async fn refresh(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
) -> Option<Instant> {
    loop {
        let now = now();
        let due = {
            let mut files = files.lock().await;
            let index = files.as_mut()?;
            let mut expired = Change::default();
            index.expire(&mut expired, now);
            if let Err(error) = write(index, dir, expired).await {
                tracing::warn!("expired files not removed: {error}");
            }
            let due = index.take_due_refreshes(now, REFRESH_BATCH);
            if due.is_empty() {
                return index.next_due(now);
            }
            due
        };
        let mut fetched = Vec::with_capacity(due.len());
        for key in due {
            let bytes = refetch(sources, &key).await;
            fetched.push((key, bytes));
        }
        let mut files = files.lock().await;
        let index = files.as_mut()?;
        let mut change = Change::default();
        let wall = SystemTime::now();
        let keys = fetched.iter().map(|(key, _)| key.clone());
        forget_removed(index, &mut change, &dir.root, keys).await;
        for (key, bytes) in fetched {
            match bytes {
                Ok(bytes) => match index.refreshed(&mut change, &key, bytes, now, wall) {
                    Some(Placed::At(_)) | None => {}
                    Some(placed) => {
                        tracing::warn!("refreshed record {:?} not placed: {placed:?}", key.id)
                    }
                },
                Err(error) if error.kind == BackendErrorKind::NotFound => {
                    index.remove_record(&mut change, &key);
                }
                Err(_) => {}
            }
        }
        if let Err(error) = write(index, dir, change).await {
            tracing::warn!("refreshed files not written ({error}); they leave the projection");
        }
    }
}

/// Take out of `index` each of `keys` whose file someone removed from the
/// mount, for example with `rm`. Then a refresh does not write the file
/// again, and a search that finds the record writes it as a new file. A
/// check that fails keeps the record.
pub(crate) async fn forget_removed(
    index: &mut Index,
    change: &mut Change,
    mount_point: &Path,
    keys: impl IntoIterator<Item = Key>,
) {
    let files: Vec<(Key, PathBuf)> = keys
        .into_iter()
        .filter_map(|key| {
            let file = mount_point.join(index.path_of(&key)?.to_string());
            Some((key, file))
        })
        .collect();
    let checked = spawn_blocking(move || {
        files
            .into_iter()
            .filter(|(_, file)| matches!(std::fs::exists(file), Ok(false)))
            .map(|(key, _)| key)
            .collect::<Vec<_>>()
    })
    .await;
    let removed = checked.unwrap_or_else(|error| {
        tracing::warn!("could not check for removed files ({error}); keeping every record");
        Vec::new()
    });
    for key in &removed {
        index.remove_record(change, key);
    }
}

/// Tokio's clock, so that a test with a paused clock drives the refresh and
/// the expiry.
pub fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}
