//! One mount's write-back folder: its layout, and how files in it are written.
//!
//! The root is the mount folder, `mounts/<name>/`. The application supplies it;
//! this module never discovers it from the environment. Only `create` makes the
//! mount folder. Every write here goes through [`Queue::write`], which
//! makes only the folders beneath it. So a write that comes after `delete`
//! removed the mount fails with `NotFound`, and leaves no folder that a later
//! `create` of the same name could read as its own.
//!
//! ```text
//!   <root>/streams/<stream>/transcript.json           which harness, where its transcript is, and where the next read starts
//!   <root>/streams/<stream>/notes.json                the count that tells when a note is due
//!   <root>/streams/<stream>/log/<seq>.json            the stream's records, oldest first
//!   <root>/streams/<stream>/cursors/writer_<w>.json   how far each writer has sent
//!   <root>/streams/<stream>/cursors/reader_signals.json how far the read tracker has read
//!   <root>/writers/<writer>/terminal/<stream>-<first>-<last>.json     groups the writer gave up on
//!   <root>/writers/<writer>/redrive/<stream>-<first>-<last>.json  groups `redrive` gave back
//!   <root>/writers/<writer>/dequeued/<stream>-<first>-<last>.json failed groups an update took off the queue; nothing sends them; `.N` before `.json` when the name is taken
//!   <root>/writers/<writer>/dequeued/records.json     the records file of the notes that an update dequeued; nothing reads it; `records.N.json` when the name is taken
//!   <root>/writers/<writer>/records.json              the record of each note in the source
//!   <root>/removing/<stream>/                          a stream the trim takes away
//! ```

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use stash_backend::SessionId;

use crate::queue::{ConsumerId, Queue};

impl Queue {
    #[cfg(test)]
    pub(crate) fn mount_is_gone(&self) -> bool {
        !self.root().exists()
    }

    /// Make `dir` and each missing folder between it and the mount folder, one
    /// level at a time.
    pub fn create_dir(&self, dir: &Path) -> io::Result<()> {
        let relative = dir.strip_prefix(self.root()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not under {}", dir.display(), self.root().display()),
            )
        })?;
        if !self.root().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("the mount folder {} is gone", self.root().display()),
            ));
        }
        let mut path = self.root().to_path_buf();
        for component in relative.components() {
            let parent = path.clone();
            path.push(component);
            match fs::create_dir(&path) {
                Ok(()) => sync_dir(&parent)?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Write `bytes` to `path` atomically and durably, with mode 0600. Only the
    /// folders beneath the mount folder are made ([`Queue::create_dir`]).
    pub fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent", path.display()),
            )
        })?;
        self.create_dir(parent)?;
        stash_persistence::write_atomic_in_existing_dir(path, bytes)
    }

    pub fn streams_dir(&self) -> PathBuf {
        self.root().join("streams")
    }

    /// Where the trim moves a stream before it deletes it.
    pub(crate) fn removing_dir(&self) -> PathBuf {
        self.root().join("removing")
    }

    pub fn stream_dir(&self, stream: &SessionId) -> PathBuf {
        self.streams_dir().join(stream.as_str())
    }

    pub fn transcript_file(&self, stream: &SessionId) -> PathBuf {
        self.stream_dir(stream).join("transcript.json")
    }

    pub(crate) fn notes_file(&self, stream: &SessionId) -> PathBuf {
        self.stream_dir(stream).join("notes.json")
    }

    pub fn log_dir(&self, stream: &SessionId) -> PathBuf {
        self.stream_dir(stream).join("log")
    }

    pub(crate) fn record_file(&self, stream: &SessionId, seq: u64) -> PathBuf {
        self.log_dir(stream).join(format!("{seq:020}.json"))
    }

    pub fn cursor_file(&self, stream: &SessionId, consumer: &ConsumerId) -> PathBuf {
        self.stream_dir(stream)
            .join("cursors")
            .join(format!("{}.json", consumer.cursor_name()))
    }

    pub fn writer_dir(&self, writer: &str) -> PathBuf {
        self.root().join("writers").join(writer)
    }

    pub fn terminal_dir(&self, writer: &str) -> PathBuf {
        self.writer_dir(writer).join("terminal")
    }

    pub fn redrive_dir(&self, writer: &str) -> PathBuf {
        self.writer_dir(writer).join("redrive")
    }

    pub fn dequeued_dir(&self, writer: &str) -> PathBuf {
        self.writer_dir(writer).join("dequeued")
    }

    pub(crate) fn records_file(&self, writer: &str) -> PathBuf {
        self.writer_dir(writer).join("records.json")
    }

    pub fn streams(&self) -> Vec<SessionId> {
        self.try_streams().unwrap_or_else(|error| {
            tracing::warn!(
                "sync: could not list {}: {error}",
                self.streams_dir().display()
            );
            Vec::new()
        })
    }

    /// [`Self::streams`], with the error of a folder that cannot be read. A
    /// folder that does not exist has no streams.
    pub fn try_streams(&self) -> io::Result<Vec<SessionId>> {
        let mut out: Vec<SessionId> = subdirectories(&self.streams_dir())?
            .into_iter()
            .filter_map(|name| match SessionId::try_from(name) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    tracing::warn!("sync: ignoring stream folder with {error}");
                    None
                }
            })
            .collect();
        out.sort();
        Ok(out)
    }

    /// The writer folders under `writers/`, sorted. A writer that is no longer
    /// configured still appears, so `status` and `redrive` reach its files.
    pub fn try_writers(&self) -> io::Result<Vec<String>> {
        let mut out: Vec<String> = subdirectories(&self.root().join("writers"))?;
        out.sort();
        Ok(out)
    }
}

/// Whether `entry` is a committed file and not the temporary file of an atomic
/// write, which starts with `.` or ends with `.tmp`.
fn is_committed(entry: &fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    !name.starts_with('.') && !name.ends_with(".tmp")
}

/// The entries of `dir`. A folder that does not exist is empty; each other
/// error is the caller's, because a count that did not run is not zero.
pub(crate) fn read_entries(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

fn subdirectories(dir: &Path) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in read_entries(dir)? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        match entry.file_name().into_string() {
            Ok(name) => out.push(name),
            Err(_) => tracing::warn!("sync: ignoring a folder with a non-UTF-8 name"),
        }
    }
    Ok(out)
}

/// The committed files in `dir`, sorted by name. Temporary files of an atomic
/// write are skipped. A folder that cannot be read is an error.
pub fn try_queued_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = read_entries(dir)?
        .into_iter()
        .filter(is_committed)
        .map(|entry| entry.path())
        .collect();
    out.sort();
    Ok(out)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    fs::File::open(dir)?.sync_all()
}

/// The mount folder of a mount that `delete` removed: the `mounts/` folder
/// exists, and the mount folder does not.
#[cfg(test)]
pub(crate) fn deleted_mount(label: &str) -> Queue {
    use crate::clock::{SystemClock, WallClock};
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let mounts = std::env::temp_dir().join(format!(
        "acm-deleted-{label}-{}-{}",
        SystemClock.unix_nanos(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&mounts).unwrap_or_else(|error| panic!("{error}"));
    Queue::new(mounts.join("team"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(value: &str) -> SessionId {
        SessionId::try_from(value).unwrap()
    }

    fn memory() -> String {
        "memory".to_string()
    }

    #[test]
    fn layout_is_stable() {
        let p = Queue::new("/data/mounts/team");
        let base = Path::new("/data/mounts/team");
        let s1 = base.join("streams/s1");
        assert_eq!(p.stream_dir(&stream("s1")), s1);
        assert_eq!(p.transcript_file(&stream("s1")), s1.join("transcript.json"));
        assert_eq!(p.notes_file(&stream("s1")), s1.join("notes.json"));
        assert_eq!(p.log_dir(&stream("s1")), s1.join("log"));
        assert_eq!(
            p.record_file(&stream("s1"), 7),
            s1.join("log/00000000000000000007.json")
        );
        assert_eq!(
            p.cursor_file(&stream("s1"), &ConsumerId::Writer(memory())),
            s1.join("cursors/writer_memory.json")
        );
        assert_eq!(
            p.cursor_file(&stream("s1"), &ConsumerId::ReadSignals),
            s1.join("cursors/reader_signals.json")
        );
        assert_eq!(
            p.terminal_dir(&memory()),
            base.join("writers/memory/terminal")
        );
        assert_eq!(
            p.redrive_dir(&memory()),
            base.join("writers/memory/redrive")
        );
        assert_eq!(
            p.dequeued_dir(&memory()),
            base.join("writers/memory/dequeued")
        );
    }

    #[test]
    fn streams_and_writers_list_only_valid_folders() {
        let p = Queue::new(std::env::temp_dir().join(format!("acm-store-{}", scratch_stamp())));
        fs::create_dir_all(p.log_dir(&stream("s2"))).unwrap();
        fs::create_dir_all(p.log_dir(&stream("s1"))).unwrap();
        fs::create_dir_all(p.streams_dir().join("not a stream")).unwrap();
        fs::create_dir_all(p.terminal_dir(&memory())).unwrap();
        fs::write(p.streams_dir().join("stray.json"), b"{}").unwrap();

        assert_eq!(p.streams(), [stream("s1"), stream("s2")]);
        assert_eq!(p.try_writers().unwrap(), [memory()]);
        let _ = fs::remove_dir_all(p.root());
    }

    fn scratch_stamp() -> String {
        use crate::clock::{SystemClock, WallClock};
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let uniq = N.fetch_add(1, Ordering::Relaxed);
        format!("{}-{uniq}", SystemClock.unix_nanos())
    }

    #[test]
    fn a_write_makes_the_folders_beneath_the_mount_folder_but_never_the_mount_folder() {
        let queue = deleted_mount("store");
        let file = queue.transcript_file(&stream("s1"));
        let error = queue.write(&file, b"{}").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(queue.mount_is_gone());

        fs::create_dir(queue.root()).unwrap();
        queue.write(&file, b"{}").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{}");
        let _ = fs::remove_dir_all(queue.root().parent().unwrap());
    }
}
