//! Publish completed sibling temporary files through native or guarded renames.

use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};

const PUBLICATION_PROBE: &str = ".strands-stash-publication-probe";

/// The filesystem operation used to publish a completed temporary file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationMode {
    /// Atomically rename only when the destination does not exist.
    NoReplace,
    /// Exclusively reserve the destination, then atomically rename over it.
    GuardedRename,
}

/// A failure while publishing a completed temporary file.
#[derive(Debug)]
pub enum PublicationError {
    /// Another process already created the destination.
    AlreadyExists,
    /// Another process replaced the guarded destination reservation.
    ReservationReplaced,
    /// A filesystem operation failed.
    Io(io::Error),
    /// A filesystem operation failed and its reservation could not be cleaned.
    Cleanup {
        operation: io::Error,
        action: &'static str,
        cleanup: io::Error,
    },
}

/// A failure while detecting the supported publication mode.
#[derive(Debug)]
pub enum PublicationProbeError {
    /// The probe source could not be created.
    Create(io::Error),
    /// The no-replace operation failed for a reason other than lack of support.
    Atomic(io::Error),
    /// A failed no-replace operation was followed by failed probe cleanup.
    AtomicCleanup {
        operation: io::Error,
        cleanup: io::Error,
    },
    /// A completed probe could not remove its remaining file.
    Cleanup(io::Error),
}

impl std::fmt::Display for PublicationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyExists => formatter.write_str("the destination already exists"),
            Self::ReservationReplaced => {
                formatter.write_str("the destination reservation was replaced")
            }
            Self::Io(error) => error.fmt(formatter),
            Self::Cleanup {
                operation,
                action,
                cleanup,
            } => write!(formatter, "{operation}; also could not {action}: {cleanup}"),
        }
    }
}

impl std::error::Error for PublicationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error)
            | Self::Cleanup {
                operation: error, ..
            } => Some(error),
            Self::AlreadyExists | Self::ReservationReplaced => None,
        }
    }
}

impl std::fmt::Display for PublicationProbeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create(error) | Self::Atomic(error) | Self::Cleanup(error) => {
                error.fmt(formatter)
            }
            Self::AtomicCleanup { operation, cleanup } => {
                write!(
                    formatter,
                    "{operation}; also could not remove the publication check: {cleanup}"
                )
            }
        }
    }
}

impl std::error::Error for PublicationProbeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Create(error)
            | Self::Atomic(error)
            | Self::Cleanup(error)
            | Self::AtomicCleanup {
                operation: error, ..
            } => Some(error),
        }
    }
}

/// Detect whether `root` supports atomic no-replace renames.
pub fn probe_publication_mode(root: &impl AsFd) -> Result<PublicationMode, PublicationProbeError> {
    probe_publication_mode_with(root, |source, destination| {
        rustix::fs::renameat_with(root, source, root, destination, RenameFlags::NOREPLACE)
    })
}

/// Publish `temporary` at `destination` according to `mode`.
///
/// Both names must be siblings beneath `parent`. The caller retains the
/// temporary file when publication fails.
pub fn publish_new(
    parent: &impl AsFd,
    temporary: &OsStr,
    destination: &OsStr,
    mode: PublicationMode,
) -> Result<(), PublicationError> {
    match mode {
        PublicationMode::NoReplace => rustix::fs::renameat_with(
            parent,
            temporary,
            parent,
            destination,
            RenameFlags::NOREPLACE,
        )
        .map_err(no_replace_error),
        PublicationMode::GuardedRename => {
            publish_over_exclusive_reservation(parent, temporary, destination)
        }
    }
}

fn probe_publication_mode_with(
    root: &impl AsFd,
    rename: impl FnOnce(&str, &str) -> rustix::io::Result<()>,
) -> Result<PublicationMode, PublicationProbeError> {
    static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
    let id = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
    let source = format!("{PUBLICATION_PROBE}-{}-{id}-source", std::process::id());
    let destination = format!(
        "{PUBLICATION_PROBE}-{}-{id}-destination",
        std::process::id()
    );
    let file = rustix::fs::openat(
        root,
        source.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|error| PublicationProbeError::Create(errno_error(error)))?;
    drop(file);

    let result = rename(&source, &destination);
    let (mode, cleanup_name) = match result {
        Ok(()) => (PublicationMode::NoReplace, destination.as_str()),
        Err(error) if no_replace_is_unsupported(error) => {
            (PublicationMode::GuardedRename, source.as_str())
        }
        Err(error) => {
            let operation = errno_error(error);
            return match rustix::fs::unlinkat(root, source.as_str(), AtFlags::empty()) {
                Ok(()) => Err(PublicationProbeError::Atomic(operation)),
                Err(cleanup) => Err(PublicationProbeError::AtomicCleanup {
                    operation,
                    cleanup: errno_error(cleanup),
                }),
            };
        }
    };
    rustix::fs::unlinkat(root, cleanup_name, AtFlags::empty())
        .map_err(|error| PublicationProbeError::Cleanup(errno_error(error)))?;
    Ok(mode)
}

fn no_replace_is_unsupported(error: rustix::io::Errno) -> bool {
    error == rustix::io::Errno::INVAL
        || error == rustix::io::Errno::NOSYS
        || error == rustix::io::Errno::NOTSUP
        || error == rustix::io::Errno::OPNOTSUPP
}

fn no_replace_error(error: rustix::io::Errno) -> PublicationError {
    if error == rustix::io::Errno::EXIST {
        PublicationError::AlreadyExists
    } else {
        PublicationError::Io(errno_error(error))
    }
}

fn publish_over_exclusive_reservation(
    parent: &impl AsFd,
    temporary: &OsStr,
    destination: &OsStr,
) -> Result<(), PublicationError> {
    publish_over_exclusive_reservation_with(parent, temporary, destination, || {}, || {})
}

fn publish_over_exclusive_reservation_with(
    parent: &impl AsFd,
    temporary: &OsStr,
    destination: &OsStr,
    before_check: impl FnOnce(),
    before_rename: impl FnOnce(),
) -> Result<(), PublicationError> {
    let reservation = match rustix::fs::openat(
        parent,
        destination,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(reservation) => reservation,
        Err(rustix::io::Errno::EXIST) => return Err(PublicationError::AlreadyExists),
        Err(error) => return Err(PublicationError::Io(errno_error(error))),
    };
    let opened = rustix::fs::fstat(&reservation).map_err(io_error)?;
    before_check();
    let named = match rustix::fs::statat(parent, destination, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(named) => named,
        Err(error) => {
            drop(reservation);
            return Err(cleanup_failed_reservation(
                parent,
                destination,
                &opened,
                errno_error(error),
            ));
        }
    };
    if !same_file_identity(&opened, &named) {
        return Err(PublicationError::ReservationReplaced);
    }
    drop(reservation);

    before_rename();
    // shortcut: rename can replace a path changed after this check; use atomic
    // no-replace publication when the target filesystem supports it.
    rustix::fs::renameat(parent, temporary, parent, destination).map_err(|error| {
        cleanup_failed_reservation(parent, destination, &opened, errno_error(error))
    })
}

fn same_file_identity(left: &rustix::fs::Stat, right: &rustix::fs::Stat) -> bool {
    left.st_ino == right.st_ino
        && left.st_mode == right.st_mode
        && left.st_size == right.st_size
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
}

fn cleanup_failed_reservation(
    parent: &impl AsFd,
    destination: &OsStr,
    expected: &rustix::fs::Stat,
    operation: io::Error,
) -> PublicationError {
    let named = match rustix::fs::statat(parent, destination, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(named) => named,
        Err(rustix::io::Errno::NOENT) => return PublicationError::Io(operation),
        Err(error) => {
            return PublicationError::Cleanup {
                operation,
                action: "inspect the failed publication reservation",
                cleanup: errno_error(error),
            };
        }
    };
    if !same_file_identity(expected, &named) {
        return PublicationError::Io(operation);
    }
    match rustix::fs::unlinkat(parent, destination, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => PublicationError::Io(operation),
        Err(error) => PublicationError::Cleanup {
            operation,
            action: "remove the failed publication reservation",
            cleanup: errno_error(error),
        },
    }
}

fn io_error(error: rustix::io::Errno) -> PublicationError {
    PublicationError::Io(errno_error(error))
}

fn errno_error(error: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(error.raw_os_error())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "stash-publication-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn open(&self) -> rustix::fd::OwnedFd {
            rustix::fs::open(
                &self.0,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn publication_probe_selects_native_no_replace_when_supported() {
        let directory = TempDir::new("probe-native");
        let root = directory.open();

        assert_eq!(
            probe_publication_mode(&root).unwrap(),
            PublicationMode::NoReplace
        );
        assert!(std::fs::read_dir(&directory.0).unwrap().next().is_none());
    }

    #[test]
    fn publication_probe_selects_guarded_rename_only_for_unsupported_errors() {
        for error in [
            rustix::io::Errno::INVAL,
            rustix::io::Errno::NOSYS,
            rustix::io::Errno::NOTSUP,
            rustix::io::Errno::OPNOTSUPP,
        ] {
            let directory = TempDir::new("probe-guarded");
            let root = directory.open();

            assert_eq!(
                probe_publication_mode_with(&root, |_, _| Err(error)).unwrap(),
                PublicationMode::GuardedRename
            );
            assert!(std::fs::read_dir(&directory.0).unwrap().next().is_none());
        }
    }

    #[test]
    fn publication_probe_preserves_other_errors() {
        let directory = TempDir::new("probe-error");
        let root = directory.open();

        let error = probe_publication_mode_with(&root, |_, _| Err(rustix::io::Errno::IO))
            .expect_err("an I/O failure must not enable guarded rename");

        assert!(matches!(error, PublicationProbeError::Atomic(_)));
        assert!(std::fs::read_dir(&directory.0).unwrap().next().is_none());
    }

    #[test]
    fn guarded_publication_moves_only_a_complete_temporary_file() {
        let directory = TempDir::new("guarded");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"complete").unwrap();
        let mut saw_empty_reservation = false;

        publish_over_exclusive_reservation_with(
            &parent,
            temporary,
            destination,
            || {},
            || {
                saw_empty_reservation = true;
                assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
            },
        )
        .unwrap();

        assert!(saw_empty_reservation);
        assert_eq!(std::fs::read(&path).unwrap(), b"complete");
        assert!(!directory.0.join(temporary).exists());
    }

    #[test]
    fn guarded_publication_removes_its_placeholder_after_rename_fails() {
        let directory = TempDir::new("guarded-rename-failure");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"first attempt").unwrap();

        publish_over_exclusive_reservation_with(
            &parent,
            temporary,
            destination,
            || {},
            || std::fs::remove_file(directory.0.join(temporary)).unwrap(),
        )
        .expect_err("removing the source must make rename fail");

        assert!(
            !path.exists(),
            "a failed rename must not strand its empty placeholder"
        );
        std::fs::write(directory.0.join(temporary), b"second attempt").unwrap();
        publish_over_exclusive_reservation(&parent, temporary, destination)
            .expect("the next publication can reuse the path");
        assert_eq!(std::fs::read(&path).unwrap(), b"second attempt");
    }

    #[test]
    fn guarded_publication_preserves_an_existing_destination() {
        let directory = TempDir::new("guarded-collision");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"stash").unwrap();
        std::fs::write(&path, b"customer").unwrap();

        let error = publish_new(
            &parent,
            temporary,
            destination,
            PublicationMode::GuardedRename,
        )
        .expect_err("an existing destination must stop guarded publication");

        assert!(matches!(error, PublicationError::AlreadyExists));
        assert_eq!(std::fs::read(&path).unwrap(), b"customer");
        assert_eq!(
            std::fs::read(directory.0.join(temporary)).unwrap(),
            b"stash"
        );
    }

    #[test]
    fn guarded_publication_refuses_a_placeholder_replaced_before_the_check() {
        let directory = TempDir::new("guarded-replaced-before-check");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"stash").unwrap();

        let error = publish_over_exclusive_reservation_with(
            &parent,
            temporary,
            destination,
            || {
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"customer").unwrap();
            },
            || {},
        )
        .expect_err("a replacement before validation must stop publication");

        assert!(matches!(error, PublicationError::ReservationReplaced));
        assert_eq!(std::fs::read(&path).unwrap(), b"customer");
        assert_eq!(
            std::fs::read(directory.0.join(temporary)).unwrap(),
            b"stash"
        );
    }

    #[test]
    fn failed_guarded_publication_never_removes_a_replacement() {
        let directory = TempDir::new("guarded-failed-with-replacement");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"stash").unwrap();

        publish_over_exclusive_reservation_with(
            &parent,
            temporary,
            destination,
            || {},
            || {
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"customer").unwrap();
                std::fs::remove_file(directory.0.join(temporary)).unwrap();
            },
        )
        .expect_err("removing the source must make rename fail");

        assert_eq!(std::fs::read(&path).unwrap(), b"customer");
    }

    #[test]
    fn guarded_publication_can_replace_a_path_changed_after_the_check() {
        let directory = TempDir::new("guarded-replaced-after-check");
        let parent = directory.open();
        let temporary = OsStr::new(".record.md.stash-tmp");
        let destination = OsStr::new("record.md");
        let path = directory.0.join(destination);
        std::fs::write(directory.0.join(temporary), b"stash").unwrap();

        publish_over_exclusive_reservation_with(
            &parent,
            temporary,
            destination,
            || {},
            || {
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"customer").unwrap();
            },
        )
        .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"stash");
    }
}
