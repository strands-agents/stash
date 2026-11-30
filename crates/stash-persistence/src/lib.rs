//! Filesystem persistence primitives shared by Stash components.
//!
//! This crate has no knowledge of application directories or sync records.
#![forbid(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

mod daily;
mod publication;

pub use daily::{DailyLog, DailyLogDiagnostic};
pub use publication::{
    PublicationError, PublicationMode, PublicationProbeError, probe_publication_mode, publish_new,
};

/// The mode and the time of a file that [`write_atomic_with`] writes.
#[derive(Clone, Copy, Debug)]
pub struct WriteOptions {
    pub mode: u32,
    /// The access and modification time. `None` keeps the time of the write.
    pub mtime: Option<SystemTime>,
}

/// An atomic rewrite failed, possibly after the replacement became visible.
#[derive(Debug)]
pub struct AtomicRewriteError {
    source: io::Error,
    published: bool,
}

impl AtomicRewriteError {
    /// True when the rename succeeded before the reported durability failure.
    pub fn published(&self) -> bool {
        self.published
    }

    /// Return the underlying filesystem error.
    pub fn into_inner(self) -> io::Error {
        self.source
    }
}

impl std::fmt::Display for AtomicRewriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for AtomicRewriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            mode: 0o600,
            mtime: None,
        }
    }
}

/// Atomically replace a file using a private sibling temporary file.
///
/// Creates missing parents, writes with mode 0600, and syncs both the file and
/// parent directory. An error syncing the directory may be returned after the
/// replacement is already visible.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_of(path);
    fs::create_dir_all(parent)?;
    replace(path, parent, bytes, true, WriteOptions::default())
}

/// As [`write_atomic`], but create no folder: a missing parent is an error of
/// kind `NotFound`, so a caller can refuse to bring back a folder that was
/// removed.
pub fn write_atomic_in_existing_dir(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with(path, bytes, WriteOptions::default())
}

/// As [`write_atomic_in_existing_dir`], with the mode and the time of
/// `options`. Both are on the file before it is visible at `path`.
pub fn write_atomic_with(path: &Path, bytes: &[u8], options: WriteOptions) -> io::Result<()> {
    replace(path, parent_of(path), bytes, false, options)
}

/// Atomically replace a file with bytes written by `write`.
///
/// The parent must exist. The private temporary file and the parent directory
/// are synchronized before this function returns.
pub fn rewrite_atomic_in_existing_dir(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<(), AtomicRewriteError> {
    replace_with_status(path, parent_of(path), write, |parent| {
        fs::File::open(parent)?.sync_all()
    })
}

/// Atomically replace `name` beneath an already-open directory.
///
/// The returned file is the replacement that was published. Keeping all
/// operations relative to `parent` prevents a removed directory's writer from
/// crossing into a new directory later created at the same pathname.
pub fn rewrite_atomic_at(
    parent: &impl AsFd,
    name: &OsStr,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<fs::File, AtomicRewriteError> {
    let temporary = temp_name(name);
    let descriptor = rustix::fs::openat(
        parent,
        &temporary,
        rustix::fs::OFlags::RDWR
            | rustix::fs::OFlags::APPEND
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::EXCL
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .map_err(|error| AtomicRewriteError {
        source: errno(error),
        published: false,
    })?;
    let mut file = fs::File::from(descriptor);
    let before_publish = (|| {
        write(&mut file)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        rustix::fs::renameat(parent, &temporary, parent, name).map_err(errno)
    })();
    if let Err(source) = before_publish {
        let _ = rustix::fs::unlinkat(parent, &temporary, rustix::fs::AtFlags::empty());
        return Err(AtomicRewriteError {
            source,
            published: false,
        });
    }
    rustix::fs::fsync(parent).map_err(|error| AtomicRewriteError {
        source: errno(error),
        published: true,
    })?;
    Ok(file)
}

/// Atomically replace `name` beneath an already-open directory with `bytes`.
pub fn write_atomic_at(parent: &impl AsFd, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
    rewrite_atomic_at(parent, name, |file| file.write_all(bytes))
        .map(drop)
        .map_err(AtomicRewriteError::into_inner)
}

fn replace_with_status(
    path: &Path,
    parent: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
    sync_parent: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), AtomicRewriteError> {
    let tmp = temp_sibling(path);
    let mut file = create_temp(&tmp, parent, false).map_err(|source| AtomicRewriteError {
        source,
        published: false,
    })?;
    let before_publish = (|| {
        write(&mut file)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(source) = before_publish {
        let _ = fs::remove_file(&tmp);
        return Err(AtomicRewriteError {
            source,
            published: false,
        });
    }
    sync_parent(parent).map_err(|source| AtomicRewriteError {
        source,
        published: true,
    })
}

/// The name of the target of `name`, when `name` is a temporary file of this
/// crate, which a write that a crash stopped left beside its target.
pub fn temp_sibling_target(name: &str) -> Option<&str> {
    // `.{name}.{pid}.{stamp}.{seq}.tmp`, as `temp_sibling` makes it.
    let rest = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let mut parts = rest.rsplitn(4, '.');
    let mut number = || {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    if !(number() && number() && number()) {
        return None;
    }
    parts.next().filter(|target| !target.is_empty())
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn replace(
    path: &Path,
    parent: &Path,
    bytes: &[u8],
    create_parent: bool,
    options: WriteOptions,
) -> io::Result<()> {
    replace_with(path, parent, create_parent, options, |file| {
        file.write_all(bytes)
    })
}

fn replace_with(
    path: &Path,
    parent: &Path,
    create_parent: bool,
    options: WriteOptions,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = temp_sibling(path);
    // Only clean up a temporary file that this writer successfully created.
    let mut file = create_temp(&tmp, parent, create_parent)?;

    let result = (|| {
        write(&mut file)?;
        if let Some(mtime) = options.mtime {
            file.set_times(fs::FileTimes::new().set_accessed(mtime).set_modified(mtime))?;
        }
        // The mode goes last: a read-only file takes no more changes.
        file.set_permissions(fs::Permissions::from_mode(options.mode))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub(crate) fn create_temp(path: &Path, parent: &Path, create_parent: bool) -> io::Result<fs::File> {
    let create = || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };
    match create() {
        Err(error) if create_parent && error.kind() == io::ErrorKind::NotFound => {
            // A concurrent writer may remove an empty parent directory after
            // create_dir_all. Recreate it and retry once.
            fs::create_dir_all(parent)?;
            create()
        }
        result => result,
    }
}

pub(crate) fn temp_sibling(path: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(
        ".{name}.{}.{stamp}.{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn temp_name(name: &OsStr) -> OsString {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut temporary = OsString::from(".");
    temporary.push(name);
    temporary.push(format!(
        ".{}.{stamp}.{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    temporary
}

fn errno(error: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(error.raw_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn write_creates_parents_and_lands_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let target = dir.join("nested/file.json");
        write_atomic(&target, b"hello").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file was not cleaned up");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_fd_relative_rewrite_stays_in_its_original_directory() {
        let root = std::env::temp_dir().join(format!(
            "stash-atomic-at-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let original = root.join("mount");
        fs::create_dir_all(&original).unwrap();
        let parent = fs::File::open(&original).unwrap();
        fs::write(original.join("metrics.jsonl"), b"old\n").unwrap();

        fs::remove_dir_all(&original).unwrap();
        fs::create_dir_all(&original).unwrap();
        fs::write(original.join("metrics.jsonl"), b"new\n").unwrap();

        assert!(
            rewrite_atomic_at(&parent, OsStr::new("metrics.jsonl"), |file| {
                file.write_all(b"stale\n")
            })
            .is_err()
        );
        assert_eq!(fs::read(original.join("metrics.jsonl")).unwrap(), b"new\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_write_with_options_lands_with_its_mode_and_time_and_a_read_only_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("record.md");
        let mtime = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let options = WriteOptions {
            mode: 0o444,
            mtime: Some(mtime),
        };

        write_atomic_with(&target, b"old", options).unwrap();
        write_atomic_with(&target, b"new", options).unwrap();

        let meta = fs::metadata(&target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(meta.permissions().mode() & 0o777, 0o444);
        assert_eq!(meta.modified().unwrap(), mtime);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_temporary_file_of_this_crate_is_a_temp_sibling() {
        let made = temp_sibling(Path::new("/m/notes.md"));
        let made = made.file_name().unwrap().to_str().unwrap();

        assert_eq!(temp_sibling_target(made), Some("notes.md"), "{made}");
        for name in [
            ".draft.tmp",
            "notes.tmp",
            ".notes.1.2.tmp",
            ".notes.1.x.3.tmp",
            "..1.2.3.tmp",
        ] {
            assert_eq!(temp_sibling_target(name), None, "{name}");
        }
    }

    #[test]
    fn write_overwrites_atomically() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let target = dir.join("f");
        write_atomic(&target, b"old").unwrap();
        write_atomic(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_sync_failure_reports_that_the_replacement_was_published() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("metrics.jsonl");
        fs::write(&target, b"old\n").unwrap();

        let error = replace_with_status(
            &target,
            &dir,
            |file| file.write_all(b"new\n"),
            |_| Err(io::Error::other("injected directory sync failure")),
        )
        .unwrap_err();

        assert!(error.published());
        assert_eq!(fs::read(&target).unwrap(), b"new\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_failure_reports_that_the_replacement_was_not_published() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("metrics.jsonl");
        fs::write(&target, b"old\n").unwrap();

        let error = replace_with_status(
            &target,
            &dir,
            |_| Err(io::Error::other("injected write failure")),
            |_| Ok(()),
        )
        .unwrap_err();

        assert!(!error.published());
        assert_eq!(fs::read(&target).unwrap(), b"old\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_create_recovers_when_cleanup_removed_its_parent() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let target = dir.join("queue/batch.json");
        let tmp = temp_sibling(&target);
        let parent = target.parent().unwrap();

        fs::create_dir_all(parent).unwrap();
        fs::remove_dir(parent).unwrap();
        let file = create_temp(&tmp, parent, true).expect("retry recreates the queue directory");
        drop(file);

        assert!(tmp.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_replacement_preserves_the_target_and_removes_the_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let target = dir.join("existing-directory");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), b"existing").unwrap();

        assert!(write_atomic(&target, b"replacement").is_err());
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_write_in_an_existing_dir_creates_no_missing_parent() {
        let dir = std::env::temp_dir().join(format!(
            "stash-atomic-{}-{}",
            std::process::id(),
            NEXT_TEST.fetch_add(1, Ordering::Relaxed)
        ));
        let error = write_atomic_in_existing_dir(&dir.join("f"), b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.exists());

        fs::create_dir_all(&dir).unwrap();
        write_atomic_in_existing_dir(&dir.join("f"), b"x").unwrap();
        assert_eq!(fs::read(dir.join("f")).unwrap(), b"x");
        assert_eq!(
            fs::metadata(dir.join("f")).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
