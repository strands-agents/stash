use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

const RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const PRUNE_RETRY: Duration = Duration::from_secs(60 * 60);

/// A private daily log that retains fourteen UTC-day files. Each caller only
/// warns when a write fails, so a full or read-only folder never stops a
/// daemon start, a mount start, or a search.
#[derive(Debug)]
pub struct DailyLog {
    directory: PathBuf,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    file: File,
    current: PathBuf,
    prune_due: bool,
    prune_retry_at: Option<SystemTime>,
    prune_failed: bool,
    diagnostic: Option<DailyLogDiagnostic>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DailyLogDiagnostic {
    RetentionFailed(String),
    RetentionRecovered,
}

impl DailyLog {
    /// Open the daily log in an existing private directory.
    pub fn open(directory: &Path) -> io::Result<Self> {
        Self::open_at(directory, SystemTime::now(), RETENTION)
    }

    fn open_at(directory: &Path, now: SystemTime, retention: Duration) -> io::Result<Self> {
        if retention.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "log retention must be greater than zero",
            ));
        }
        verify_directory(directory)?;
        let current = current_path_at(directory, now);
        let file = open_log(&current)?;
        let log = Self {
            directory: directory.to_path_buf(),
            state: Mutex::new(State {
                file,
                current,
                prune_due: true,
                prune_retry_at: None,
                prune_failed: false,
                diagnostic: None,
            }),
        };
        {
            let mut state = log.lock()?;
            log.prune_if_due(&mut state, now, retention);
        }
        Ok(log)
    }

    /// Append one complete log record.
    pub fn append(&self, line: &[u8]) -> io::Result<()> {
        self.append_at(line, SystemTime::now(), RETENTION)
    }

    fn append_at(&self, line: &[u8], now: SystemTime, retention: Duration) -> io::Result<()> {
        if line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a daily log accepts only complete lines",
            ));
        }
        let mut state = self.lock()?;
        let current = current_path_at(&self.directory, now);
        if current != state.current {
            // Do not advance the active path until opening it succeeds. A
            // transient rollover failure is retried by the next append.
            verify_directory(&self.directory)?;
            let file = open_log(&current)?;
            state.file = file;
            state.current = current;
            state.prune_due = true;
            state.prune_retry_at = None;
        }
        state.file.write_all(line)?;
        state.file.flush()?;
        self.prune_if_due(&mut state, now, retention);
        Ok(())
    }

    /// The file that receives records during the current UTC day.
    pub fn current_path(directory: &Path) -> PathBuf {
        Self::path_for_time(directory, SystemTime::now())
    }

    /// The daily filename that contains records written at `at`.
    pub fn path_for_time(directory: &Path, at: SystemTime) -> PathBuf {
        current_path_at(directory, at)
    }

    /// Take the next best-effort retention diagnostic, if its state changed.
    ///
    /// The caller chooses a sink. In particular, the daemon's socket-drain
    /// thread must not log through the socket that it is responsible for
    /// draining.
    pub fn take_diagnostic(&self) -> io::Result<Option<DailyLogDiagnostic>> {
        Ok(self.lock()?.diagnostic.take())
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("the daily log lock is poisoned"))
    }

    fn prune_if_due(&self, state: &mut State, now: SystemTime, retention: Duration) {
        if !state.prune_due || state.prune_retry_at.is_some_and(|retry| now < retry) {
            return;
        }
        match prune(&self.directory, &state.current, retention) {
            Ok(()) => {
                if state.prune_failed {
                    state.diagnostic = Some(DailyLogDiagnostic::RetentionRecovered);
                }
                state.prune_due = false;
                state.prune_retry_at = None;
                state.prune_failed = false;
            }
            Err(error) => {
                state.prune_retry_at = now.checked_add(PRUNE_RETRY);
                if state.prune_failed {
                    return;
                }
                state.prune_failed = true;
                state.diagnostic = Some(DailyLogDiagnostic::RetentionFailed(error.to_string()));
            }
        }
    }
}

fn current_path_at(directory: &Path, now: SystemTime) -> PathBuf {
    let at = OffsetDateTime::from(now);
    directory.join(format!(
        "{:04}-{:02}-{:02}.log",
        at.year(),
        u8::from(at.month()),
        at.day()
    ))
}

fn verify_directory(directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", directory.display()),
        ));
    }
    Ok(())
}

fn open_log(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn prune(directory: &Path, current: &Path, retention: Duration) -> io::Result<()> {
    let current_day = timestamp(
        current
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref(),
    );
    let retained_days = retention.as_secs().div_ceil(24 * 60 * 60).max(1);
    let oldest_retained = current_day.map(|day| {
        day - time::Duration::days(
            i64::try_from(retained_days.saturating_sub(1)).unwrap_or(i64::MAX),
        )
    });
    let mut first_error = None;
    for entry in fs::read_dir(directory)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        if entry.path() == current {
            continue;
        }
        let Some(at) = timestamp(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if oldest_retained.is_some_and(|oldest| at < oldest)
            && let Err(error) = remove_expired(&entry.path())
        {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn remove_expired(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn timestamp(name: &str) -> Option<OffsetDateTime> {
    let stamp = name.strip_suffix(".log")?;
    let mut parts = stamp.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    let day = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let date = Date::from_calendar_date(year, month, day).ok()?;
    Some(PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::UNIX_EPOCH;

    fn scratch(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("stash-daily-log-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn the_current_file_uses_the_utc_date() {
        let root = Path::new("/logs");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        assert_eq!(
            current_path_at(root, now),
            Path::new("/logs/2023-11-14.log")
        );
    }

    #[test]
    fn one_open_writer_rolls_at_the_utc_day_boundary() {
        let root = scratch("rollover");
        let first = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let second = first + Duration::from_secs(24 * 60 * 60);
        let log = DailyLog::open_at(&root, first, RETENTION).unwrap();

        log.append_at(b"first\n", first, RETENTION).unwrap();
        log.append_at(b"second\n", second, RETENTION).unwrap();

        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, first)).unwrap(),
            b"first\n"
        );
        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, second)).unwrap(),
            b"second\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_rollover_is_retried_without_following_a_symlink() {
        let root = scratch("retry");
        let first = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let second = first + Duration::from_secs(24 * 60 * 60);
        let log = DailyLog::open_at(&root, first, RETENTION).unwrap();
        log.append_at(b"first\n", first, RETENTION).unwrap();
        let target = root.join("outside");
        fs::write(&target, b"customer\n").unwrap();
        let second_path = DailyLog::path_for_time(&root, second);
        symlink(&target, &second_path).unwrap();

        assert!(log.append_at(b"blocked\n", second, RETENTION).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"customer\n");
        fs::remove_file(&second_path).unwrap();
        log.append_at(b"retried\n", second, RETENTION).unwrap();

        assert_eq!(fs::read(&second_path).unwrap(), b"retried\n");
        assert_eq!(fs::read(&target).unwrap(), b"customer\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opening_the_log_removes_daily_files_older_than_fourteen_days() {
        let root = scratch("retention");
        let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
        for age in [1, 13, 14, 15] {
            let at = now - Duration::from_secs(age * 24 * 60 * 60);
            fs::write(DailyLog::path_for_time(&root, at), b"old\n").unwrap();
        }

        let log = DailyLog::open_at(&root, now, RETENTION).unwrap();
        log.append_at(b"current\n", now, RETENTION).unwrap();

        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
        assert_eq!(
            fs::metadata(DailyLog::path_for_time(&root, now))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opening_the_log_preserves_a_future_dated_file() {
        let root = scratch("future-retention");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let future = now + Duration::from_secs(24 * 60 * 60);
        fs::write(DailyLog::path_for_time(&root, future), b"future\n").unwrap();

        let log = DailyLog::open_at(&root, now, RETENTION).unwrap();
        log.append_at(b"current\n", now, RETENTION).unwrap();

        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, future)).unwrap(),
            b"future\n"
        );
        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, now)).unwrap(),
            b"current\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_retention_failure_does_not_disable_the_current_log_and_is_retried() {
        let root = scratch("retention-retry");
        let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
        let expired = DailyLog::path_for_time(&root, now - Duration::from_secs(15 * 24 * 60 * 60));
        fs::create_dir(&expired).unwrap();

        let log = DailyLog::open_at(&root, now, RETENTION).unwrap();
        log.append_at(b"first\n", now, RETENTION).unwrap();
        assert!(expired.is_dir());
        assert!(matches!(
            log.take_diagnostic().unwrap(),
            Some(DailyLogDiagnostic::RetentionFailed(_))
        ));

        fs::remove_dir(&expired).unwrap();
        fs::write(&expired, b"expired\n").unwrap();
        log.append_at(b"second\n", now, RETENTION).unwrap();
        assert!(
            expired.exists(),
            "a failed retention scan is not repeated for every record"
        );
        log.append_at(b"third\n", now + PRUNE_RETRY, RETENTION)
            .unwrap();

        assert!(!expired.exists());
        assert_eq!(
            log.take_diagnostic().unwrap(),
            Some(DailyLogDiagnostic::RetentionRecovered)
        );
        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, now)).unwrap(),
            b"first\nsecond\nthird\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn one_expired_entry_that_cannot_be_removed_does_not_block_the_others() {
        let root = scratch("retention-continue");
        let now = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
        let blocked = DailyLog::path_for_time(&root, now - Duration::from_secs(16 * 24 * 60 * 60));
        let removable =
            DailyLog::path_for_time(&root, now - Duration::from_secs(15 * 24 * 60 * 60));
        fs::create_dir(&blocked).unwrap();
        fs::write(&removable, b"expired\n").unwrap();

        assert!(prune(&root, &DailyLog::path_for_time(&root, now), RETENTION).is_err());
        assert!(blocked.is_dir());
        assert!(!removable.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deleting_an_expired_file_that_is_already_gone_succeeds() {
        let root = scratch("retention-missing");
        let missing = root.join("missing.log");

        assert!(remove_expired(&missing).is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_active_symlink_is_refused() {
        let root = scratch("symlink");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let target = root.join("outside");
        fs::write(&target, b"customer\n").unwrap();
        symlink(&target, DailyLog::path_for_time(&root, now)).unwrap();

        assert!(DailyLog::open_at(&root, now, RETENTION).is_err());
        assert_eq!(fs::read(target).unwrap(), b"customer\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_existing_directory_inherits_the_data_root_policy() {
        let root = scratch("existing-policy");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o750)).unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let log = DailyLog::open_at(&root, now, RETENTION).unwrap();
        log.append_at(b"record\n", now, RETENTION).unwrap();

        assert_eq!(
            fs::read(DailyLog::path_for_time(&root, now)).unwrap(),
            b"record\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_incomplete_record_is_refused() {
        let root = scratch("line");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let log = DailyLog::open_at(&root, now, RETENTION).unwrap();

        assert_eq!(
            log.append_at(b"incomplete", now, RETENTION)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        fs::remove_dir_all(root).unwrap();
    }
}
