use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use stash_daemon::home::StashHome;
use stash_persistence::{DailyLog, DailyLogDiagnostic};
use stash_telemetry::{Recorders, metrics_layer, traces_layer};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::{FilterExt, LevelFilter, Targets};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{
    self as subscriber_fmt, FmtContext, FormatEvent, FormatFields, MakeWriter,
};
use tracing_subscriber::layer::{Filter, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::output::{DIM, ERROR, WARN};

const DAEMON_LOG_RETRY: Duration = Duration::from_secs(60);
const DRAIN_POLL: Duration = Duration::from_millis(50);
const DRAIN_SHUTDOWN_GRACE: Duration = Duration::from_millis(250);

/// Install the one subscriber of the process at `filter` (e.g. `info`, `debug`).
///
/// `RUST_LOG`, if set and not empty, is the filter and `filter` is not used, so
/// the level flags are a default and not a hard cap. By default the libraries log at
/// `warn`. Each filter is under the cap of [`no_key_ids`]. Only `tracing` events reach the subscriber: a dependency that logs
/// through the `log` crate is not shown (`reqwest` does, at `debug` and `trace`).
/// `recorders` adds the metrics and the traces layers, for the process of the
/// daemon. Safe to call
/// more than once; a second init is ignored.
pub(crate) fn init(filter: &str, recorders: Option<&Recorders>) -> LoggingGuard {
    let filter = log_filter(filter, std::env::var("RUST_LOG").ok());
    let log = if io::stderr().is_terminal() {
        let choice = anstream::AutoStream::choice(&io::stderr());
        terminal(move || styled(io::stderr(), choice)).boxed()
    } else {
        file(io::stderr).boxed()
    };
    let installed = tracing_subscriber::registry()
        .with(log.with_filter(filter))
        .with(recorders.map(metrics_layer))
        .with(recorders.map(traces_layer))
        .try_init()
        .is_ok();
    LoggingGuard {
        installed,
        output: None,
    }
}

pub(crate) struct LoggingGuard {
    installed: bool,
    output: Option<DaemonOutput>,
}

impl LoggingGuard {
    pub(crate) fn redirect_daemon_output(&mut self, home: &StashHome) {
        if self.installed && self.output.is_none() {
            self.output = daemon_output(home);
        }
    }
}

fn daemon_output(home: &StashHome) -> Option<DaemonOutput> {
    match DaemonOutput::start(home.clone()) {
        Ok(output) => Some(output),
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "warning: could not open daemon log in {}: {error}",
                home.daemon_log_dir().display()
            );
            None
        }
    }
}

struct DaemonOutput {
    stdout: OwnedFd,
    stderr: OwnedFd,
    stopping: Arc<AtomicBool>,
    drain: Option<JoinHandle<()>>,
}

struct RestoreOutput {
    stdout: OwnedFd,
    stderr: OwnedFd,
}

impl Drop for RestoreOutput {
    fn drop(&mut self) {
        let _ = redirect(self.stdout.as_raw_fd(), libc::STDOUT_FILENO);
        let _ = redirect(self.stderr.as_raw_fd(), libc::STDERR_FILENO);
    }
}

impl DaemonOutput {
    fn start(home: StashHome) -> io::Result<Self> {
        let stdout = duplicate(libc::STDOUT_FILENO)?;
        let stderr = duplicate(libc::STDERR_FILENO)?;
        let fallback = File::from(stderr.try_clone()?);
        let restore = RestoreOutput {
            stdout: stdout.try_clone()?,
            stderr: stderr.try_clone()?,
        };
        let (reader, writer) = UnixStream::pair()?;
        reader.set_read_timeout(Some(DRAIN_POLL))?;
        let stopping = Arc::new(AtomicBool::new(false));

        redirect(writer.as_raw_fd(), libc::STDOUT_FILENO)?;
        if let Err(error) = redirect(writer.as_raw_fd(), libc::STDERR_FILENO) {
            let _ = redirect(stdout.as_raw_fd(), libc::STDOUT_FILENO);
            return Err(error);
        }
        drop(writer);

        let drain = match thread::Builder::new().name("stash-log".into()).spawn({
            let stopping = stopping.clone();
            move || {
                let _restore = restore;
                drain_output(reader, home, fallback, stopping);
            }
        }) {
            Ok(drain) => drain,
            Err(error) => {
                let _ = redirect(stdout.as_raw_fd(), libc::STDOUT_FILENO);
                let _ = redirect(stderr.as_raw_fd(), libc::STDERR_FILENO);
                return Err(error);
            }
        };
        Ok(DaemonOutput {
            stdout,
            stderr,
            stopping,
            drain: Some(drain),
        })
    }
}

impl Drop for DaemonOutput {
    fn drop(&mut self) {
        let _ = redirect(self.stdout.as_raw_fd(), libc::STDOUT_FILENO);
        let _ = redirect(self.stderr.as_raw_fd(), libc::STDERR_FILENO);
        self.stopping.store(true, Ordering::Release);
        if let Some(drain) = self.drain.take() {
            let _ = drain.join();
        }
    }
}

fn drain_output(
    reader: UnixStream,
    home: StashHome,
    mut fallback: File,
    stopping: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(reader);
    let mut log = None;
    let mut retry_at = None;
    let mut shutdown_deadline = None;
    let mut line = Vec::new();
    let mut failed = false;
    loop {
        if stopping.load(Ordering::Acquire) {
            let deadline =
                shutdown_deadline.get_or_insert_with(|| Instant::now() + DRAIN_SHUTDOWN_GRACE);
            if Instant::now() >= *deadline {
                write_drained_line(
                    &home,
                    &mut log,
                    &mut line,
                    &mut retry_at,
                    &mut failed,
                    &mut fallback,
                );
                break;
            }
        }
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => {
                write_drained_line(
                    &home,
                    &mut log,
                    &mut line,
                    &mut retry_at,
                    &mut failed,
                    &mut fallback,
                );
                break;
            }
            Ok(_) => {
                write_drained_line(
                    &home,
                    &mut log,
                    &mut line,
                    &mut retry_at,
                    &mut failed,
                    &mut fallback,
                );
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if stopping.load(Ordering::Acquire) {
                    write_drained_line(
                        &home,
                        &mut log,
                        &mut line,
                        &mut retry_at,
                        &mut failed,
                        &mut fallback,
                    );
                    break;
                }
                continue;
            }
            Err(error) => {
                write_drained_line(
                    &home,
                    &mut log,
                    &mut line,
                    &mut retry_at,
                    &mut failed,
                    &mut fallback,
                );
                let _ = writeln!(fallback, "warning: could not read daemon output: {error}");
                break;
            }
        }
    }
}

fn write_drained_line(
    home: &StashHome,
    log: &mut Option<DailyLog>,
    line: &mut Vec<u8>,
    retry_at: &mut Option<Instant>,
    failed: &mut bool,
    fallback: &mut impl Write,
) {
    if line.is_empty() {
        return;
    }
    if line.last() != Some(&b'\n') {
        line.push(b'\n');
    }
    let written = write_daemon_log(home, log, line, retry_at, Instant::now());
    if written.is_err() {
        let _ = fallback.write_all(line);
    }
    note_log_write(written, failed, fallback);
    note_daily_log(log, fallback);
    line.clear();
}

fn write_daemon_log(
    home: &StashHome,
    log: &mut Option<DailyLog>,
    line: &[u8],
    retry_at: &mut Option<Instant>,
    now: Instant,
) -> io::Result<()> {
    if log.is_none() {
        if retry_at.is_some_and(|retry| now < retry) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the daemon log retry is not due",
            ));
        }
        let opened = home
            .prepare_daemon_log_dir()
            .and_then(|()| DailyLog::open(&home.daemon_log_dir()));
        match opened {
            Ok(opened) => {
                *log = Some(opened);
                *retry_at = None;
            }
            Err(error) => {
                *retry_at = now.checked_add(DAEMON_LOG_RETRY);
                return Err(error);
            }
        }
    }
    let result = log
        .as_ref()
        .ok_or_else(|| io::Error::other("the daemon log is not open"))?
        .append(line);
    if result.is_err() {
        *log = None;
        *retry_at = now.checked_add(DAEMON_LOG_RETRY);
    }
    result
}

fn note_daily_log(log: &Option<DailyLog>, fallback: &mut impl Write) {
    let Some(log) = log else {
        return;
    };
    match log.take_diagnostic() {
        Ok(Some(DailyLogDiagnostic::RetentionFailed(error))) => {
            let _ = writeln!(fallback, "warning: could not prune daemon logs: {error}");
        }
        Ok(Some(DailyLogDiagnostic::RetentionRecovered)) => {
            let _ = writeln!(fallback, "daemon log retention works again");
        }
        Ok(None) => {}
        Err(error) => {
            let _ = writeln!(
                fallback,
                "warning: could not inspect daemon log retention: {error}"
            );
        }
    }
}

fn note_log_write(result: io::Result<()>, failed: &mut bool, fallback: &mut impl Write) {
    match result {
        Ok(()) => *failed = false,
        Err(error) if !*failed => {
            *failed = true;
            let _ = writeln!(fallback, "warning: could not write daemon log: {error}");
        }
        Err(_) => {}
    }
}

#[expect(
    unsafe_code,
    reason = "fcntl returns a new close-on-exec owned file descriptor"
)]
fn duplicate(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fcntl reads no Rust memory and returns a distinct descriptor.
    let duplicated = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicated == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `duplicated` is a fresh descriptor owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicated) })
}

#[expect(
    unsafe_code,
    reason = "dup2(2) is required to route process stdout and stderr"
)]
fn redirect(from: RawFd, to: RawFd) -> io::Result<()> {
    // SAFETY: both values are file descriptors; dup2 touches no Rust memory.
    if unsafe { libc::dup2(from, to) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn log_filter<S>(flag: &str, rust_log: Option<String>) -> impl Filter<S> + use<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    env_filter(flag, rust_log).and(no_key_ids())
}

/// The AWS SDK logs the access key ID: `aws_config` when it loads the
/// credentials of a profile, at `info`; the orchestrator of `aws_smithy_runtime`
/// with the identity of a request, at `debug` and `trace`; and `aws_sigv4` when
/// it signs a request, at `trace`. The cap holds also for a filter that names
/// these targets, and it only lowers a level.
fn no_key_ids() -> Targets {
    Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_target("aws_config::profile::credentials", LevelFilter::WARN)
        .with_target(
            "aws_smithy_runtime::client::orchestrator",
            LevelFilter::INFO,
        )
        .with_target("aws_sigv4", LevelFilter::DEBUG)
}

/// The filter of `RUST_LOG` (`rust_log`) when it is set and not empty, else the
/// default filter of the level flag. A `RUST_LOG` that does not parse gets one
/// warning, and the default filter.
fn env_filter(flag: &str, rust_log: Option<String>) -> EnvFilter {
    let Some(spec) = rust_log.filter(|spec| !spec.trim().is_empty()) else {
        return default_filter(flag);
    };
    EnvFilter::try_new(&spec).unwrap_or_else(|error| {
        let _ = writeln!(
            io::stderr(),
            "warning: RUST_LOG {spec:?} is not valid ({error}); using the level {flag}"
        );
        default_filter(flag)
    })
}

/// The plain levels of the level flags.
pub(crate) const LEVELS: [&str; 6] = ["error", "warn", "info", "debug", "trace", "off"];

/// The filter of a level `flag`: the targets of Stash (every target that
/// starts with `stash`) log at the level, and the libraries log at `warn`,
/// or at the level when that is stricter. The SDKs log credential details at
/// `info`. A flag that is not a plain level is a directive list, and stays as
/// given.
fn default_filter(flag: &str) -> EnvFilter {
    let level = flag.trim().to_ascii_lowercase();
    if !LEVELS.contains(&level.as_str()) {
        return EnvFilter::new(flag);
    }
    let libraries = if matches!(level.as_str(), "error" | "off") {
        level.as_str()
    } else {
        "warn"
    };
    EnvFilter::new(format!("{libraries},stash={level}"))
}

/// `raw` with the styles kept or stripped as `choice` says. `choice` comes from
/// `anstream`, which reads `NO_COLOR` and the other colour rules, as for stdout.
fn styled<W: anstream::stream::RawStream>(
    raw: W,
    choice: anstream::ColorChoice,
) -> anstream::AutoStream<W> {
    anstream::AutoStream::new(raw, choice)
}

/// A log that a file or a harness keeps: the time, the level, the target, and the
/// spans around the event. It never holds a style code.
fn file<S, W>(writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + 'static,
{
    subscriber_fmt::layer().with_ansi(false).with_writer(writer)
}

/// A person at a terminal reads messages, as cargo prints them.
fn terminal<S, W>(writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'w> MakeWriter<'w> + 'static,
{
    subscriber_fmt::layer()
        .event_format(Terminal)
        .with_writer(writer)
}

struct Terminal;

impl<S, N> FormatEvent<S, N> for Terminal
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'w> FormatFields<'w> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let metadata = event.metadata();
        let level = *metadata.level();
        match level {
            Level::ERROR => write!(writer, "{ERROR}error{ERROR:#}: ")?,
            Level::WARN => write!(writer, "{WARN}warning{WARN:#}: ")?,
            Level::INFO => {}
            _ => write!(writer, "{DIM}{level} {}: ", metadata.target())?,
        }
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        if !matches!(level, Level::ERROR | Level::WARN | Level::INFO) {
            write!(writer, "{DIM:#}")?;
        }
        writeln!(writer)
    }
}

#[cfg(test)]
mod tests;
