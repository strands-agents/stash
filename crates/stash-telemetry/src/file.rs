use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::metrics::v1::metric;
use stash_persistence::{rewrite_atomic_at, write_atomic_at};

const RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const COMPACTION_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const COMPACTION_RETRY: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug)]
struct RetentionPolicy {
    retention: Duration,
    compaction_interval: Duration,
    retry_interval: Duration,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        RetentionPolicy {
            retention: RETENTION,
            compaction_interval: COMPACTION_INTERVAL,
            retry_interval: COMPACTION_RETRY,
        }
    }
}

#[derive(Debug)]
struct State {
    file: File,
    next_compaction: SystemTime,
    reopen_required: bool,
}

/// One canonical OTLP JSON-line file with a fourteen-day retention window.
#[derive(Debug)]
pub(crate) struct MetricsFile {
    path: PathBuf,
    directory: File,
    name: OsString,
    policy: RetentionPolicy,
    state: Mutex<State>,
}

/// Open the metrics file. Retention work begins after the next append, so
/// opening observability never delays mount readiness.
pub(crate) fn open(path: &Path) -> io::Result<MetricsFile> {
    MetricsFile::open_at(path, SystemTime::now())
}

/// Prepare the immediate output directory, then open the metrics file.
pub(crate) fn open_with_parent(path: &Path) -> io::Result<MetricsFile> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    prepare_parent(parent)?;
    open(path)
}

/// Append one complete OTLP JSON record and synchronize it.
pub(crate) fn append(file: &MetricsFile, line: &[u8]) -> io::Result<()> {
    file.append_at(line, SystemTime::now())
}

impl MetricsFile {
    fn open_at(path: &Path, now: SystemTime) -> io::Result<Self> {
        Self::open_at_with_policy(path, now, RetentionPolicy::default())
    }

    fn open_at_with_policy(
        path: &Path,
        now: SystemTime,
        policy: RetentionPolicy,
    ) -> io::Result<Self> {
        if policy.retention.is_zero()
            || policy.compaction_interval.is_zero()
            || policy.retry_interval.is_zero()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "metrics retention intervals must be greater than zero",
            ));
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = open_directory(parent)?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "metrics path has no name"))?
            .to_os_string();
        let file = open_active_at(&directory, &name)?;
        let next_compaction =
            next_compaction_at(&directory, &name, now, policy.compaction_interval);
        Ok(MetricsFile {
            path: path.to_path_buf(),
            directory,
            name,
            policy,
            state: Mutex::new(State {
                file,
                next_compaction,
                reopen_required: false,
            }),
        })
    }

    fn append_at(&self, line: &[u8], now: SystemTime) -> io::Result<()> {
        if line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a metrics file accepts only complete lines",
            ));
        }
        let mut state = self.lock()?;
        self.reopen_if_required(&mut state)?;
        end_line(&state.file)?;
        (&state.file).write_all(line)?;
        state.file.sync_data()?;
        self.compact_if_due(&mut state, now);
        Ok(())
    }

    fn compact_if_due(&self, state: &mut State, now: SystemTime) {
        self.compact_if_due_with(state, now, || {});
    }

    fn compact_if_due_with(
        &self,
        state: &mut State,
        now: SystemTime,
        before_compact: impl FnOnce(),
    ) {
        if now < state.next_compaction {
            return;
        }
        match self.is_canonical(state) {
            Ok(true) => {}
            Ok(false) => {
                // This writer belongs to a removed mount generation. It may
                // finish appending to its unlinked descriptor, but it must not
                // rewrite a new mount's file at the same pathname.
                state.next_compaction = now
                    .checked_add(self.policy.compaction_interval)
                    .unwrap_or(now);
                return;
            }
            Err(error) => {
                state.next_compaction = now.checked_add(self.policy.retry_interval).unwrap_or(now);
                tracing::warn!(
                    "could not inspect metrics file {} before compaction: {error}",
                    self.path.display()
                );
                return;
            }
        }
        before_compact();
        match self.compact(state, now) {
            Ok(()) => {
                state.next_compaction = now
                    .checked_add(self.policy.compaction_interval)
                    .unwrap_or(now);
            }
            Err(error) => {
                state.next_compaction = now.checked_add(self.policy.retry_interval).unwrap_or(now);
                tracing::warn!(
                    "could not compact metrics file {}: {error}",
                    self.path.display()
                );
            }
        }
    }

    fn compact(&self, state: &mut State, now: SystemTime) -> io::Result<()> {
        self.reopen_if_required(state)?;
        end_line(&state.file)?;
        let cutoff = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(self.policy.retention)
            .as_nanos();
        let rewrite = rewrite_atomic_at(&self.directory, &self.name, |replacement| {
            let mut source = state.file.try_clone()?;
            source.seek(SeekFrom::Start(0))?;
            let mut reader = BufReader::new(source);
            let mut line = Vec::new();
            loop {
                line.clear();
                let read = reader.read_until(b'\n', &mut line)?;
                if read == 0 {
                    break;
                }
                if retain(&line, cutoff) {
                    replacement.write_all(&line)?;
                }
            }
            Ok(())
        });
        let rewrite = rewrite.map_err(|error| {
            let published = error.published();
            (error.into_inner(), published)
        });
        self.finish_rewrite(state, rewrite)?;
        let compacted_at = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        write_atomic_at(
            &self.directory,
            &compaction_marker(&self.name),
            compacted_at.as_bytes(),
        )
    }

    fn finish_rewrite(
        &self,
        state: &mut State,
        rewrite: Result<File, (io::Error, bool)>,
    ) -> io::Result<()> {
        match rewrite {
            Ok(file) => {
                state.file = file;
                state.reopen_required = false;
                Ok(())
            }
            Err((error, true)) => {
                state.reopen_required = true;
                self.reopen_if_required(state)?;
                Err(error)
            }
            Err((error, false)) => Err(error),
        }
    }

    fn reopen_if_required(&self, state: &mut State) -> io::Result<()> {
        if !state.reopen_required {
            return Ok(());
        }
        state.file = open_active_at(&self.directory, &self.name)?;
        state.reopen_required = false;
        Ok(())
    }

    fn is_canonical(&self, state: &State) -> io::Result<bool> {
        let open = rustix::fs::fstat(&state.file).map_err(errno)?;
        let named = match rustix::fs::statat(
            &self.directory,
            &self.name,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(named) => named,
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(error) => return Err(errno(error)),
        };
        Ok((named.st_mode & libc::S_IFMT) == libc::S_IFREG
            && open.st_dev == named.st_dev
            && open.st_ino == named.st_ino)
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("the metrics file lock is poisoned"))
    }
}

fn compaction_marker(name: &OsStr) -> OsString {
    let mut marker = name.to_os_string();
    marker.push(".compacted");
    marker
}

fn next_compaction_at(
    directory: &impl AsFd,
    name: &OsStr,
    now: SystemTime,
    interval: Duration,
) -> SystemTime {
    let Ok(mut marker) = rustix::fs::openat(
        directory,
        compaction_marker(name),
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map(File::from) else {
        return now;
    };
    let mut text = String::new();
    if marker.read_to_string(&mut text).is_err() {
        return now;
    }
    let Ok(seconds) = text.trim().parse::<u64>() else {
        return now;
    };
    let last = UNIX_EPOCH
        .checked_add(Duration::from_secs(seconds))
        .unwrap_or(now);
    if last > now {
        return now.checked_add(interval).unwrap_or(now);
    }
    last.checked_add(interval).unwrap_or(now)
}

fn prepare_parent(parent: &Path) -> io::Result<()> {
    match fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not a directory", parent.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let container = parent
        .parent()
        .filter(|container| !container.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !fs::metadata(container)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a directory", container.display()),
        ));
    }
    fs::DirBuilder::new().mode(0o700).create(parent)?;
    Ok(())
}

fn retain(line: &[u8], cutoff: u128) -> bool {
    let Ok(request) = serde_json::from_slice::<ExportMetricsServiceRequest>(line) else {
        return true;
    };
    let mut saw_timestamp = false;
    let mut recent = false;
    let mut observe = |timestamp: u64| {
        if timestamp == 0 {
            return;
        }
        saw_timestamp = true;
        recent |= u128::from(timestamp) >= cutoff;
    };
    for metric in request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
    {
        match &metric.data {
            Some(metric::Data::Gauge(gauge)) => gauge
                .data_points
                .iter()
                .for_each(|point| observe(point.time_unix_nano)),
            Some(metric::Data::Sum(sum)) => sum
                .data_points
                .iter()
                .for_each(|point| observe(point.time_unix_nano)),
            Some(metric::Data::Histogram(histogram)) => histogram
                .data_points
                .iter()
                .for_each(|point| observe(point.time_unix_nano)),
            Some(metric::Data::ExponentialHistogram(histogram)) => histogram
                .data_points
                .iter()
                .for_each(|point| observe(point.time_unix_nano)),
            Some(metric::Data::Summary(summary)) => summary
                .data_points
                .iter()
                .for_each(|point| observe(point.time_unix_nano)),
            None => {}
        }
    }
    !saw_timestamp || recent
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn open_active_at(directory: &impl AsFd, name: &OsStr) -> io::Result<File> {
    let descriptor = rustix::fs::openat(
        directory,
        name,
        rustix::fs::OFlags::RDWR
            | rustix::fs::OFlags::APPEND
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .map_err(errno)?;
    let file = File::from(descriptor);
    file.set_permissions(Permissions::from_mode(0o600))?;
    end_line(&file)?;
    Ok(file)
}

fn errno(error: rustix::io::Errno) -> io::Error {
    io::Error::from_raw_os_error(error.raw_os_error())
}

fn end_line(file: &File) -> io::Result<()> {
    let length = file.metadata()?.len();
    if length > 0 {
        let mut last = [0u8; 1];
        file.read_exact_at(&mut last, length - 1)?;
        if last != *b"\n" {
            (&*file).write_all(b"\n")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
