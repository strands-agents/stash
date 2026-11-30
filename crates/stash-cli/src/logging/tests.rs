use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::{debug, error, info, info_span, warn};
use tracing_subscriber::layer::SubscriberExt;

use super::*;

/// The bytes that a layer wrote.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl io::Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }
}

fn logged(
    layer: impl FnOnce(Buffer) -> Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync>,
    body: impl FnOnce(),
) -> String {
    let buffer = Buffer::default();
    let subscriber = tracing_subscriber::registry().with(layer(buffer.clone()));
    tracing::subscriber::with_default(subscriber, body);
    buffer.text()
}

#[test]
fn a_terminal_prints_an_info_line_bare_and_marks_a_warning_and_an_error() {
    let text = logged(
        |buffer| terminal(move || buffer.clone()).boxed(),
        || {
            info!("serving");
            warn!("careful");
            error!("broke");
        },
    );

    assert_eq!(
        text,
        format!("serving\n{WARN}warning{WARN:#}: careful\n{ERROR}error{ERROR:#}: broke\n")
    );
}

#[test]
fn a_terminal_dims_a_debug_line_with_its_level_and_target() {
    let text = logged(
        |buffer| terminal(move || buffer.clone()).boxed(),
        || debug!("detail"),
    );

    assert_eq!(
        text,
        format!("{DIM}DEBUG stash::logging::tests: detail{DIM:#}\n")
    );
}

#[test]
fn a_file_log_has_the_time_the_level_the_target_and_the_spans_and_no_style_code() {
    let text = logged(
        |buffer| file(move || buffer.clone()).boxed(),
        || {
            let mount = info_span!("mount", stash.mount = "team");
            mount.in_scope(|| warn!("careful"));
        },
    );

    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(
        text.starts_with(|c: char| c.is_ascii_digit()),
        "the time: {text:?}"
    );
    assert!(
        text.contains("WARN")
            && text.contains("mount{stash.mount=\"team\"}")
            && text.contains("stash::logging::tests: careful"),
        "{text:?}"
    );
}

#[test]
fn daemon_log_warnings_restart_after_a_successful_write() {
    let mut failed = false;
    let mut warnings = Vec::new();

    note_log_write(Err(io::Error::other("first")), &mut failed, &mut warnings);
    note_log_write(
        Err(io::Error::other("same period")),
        &mut failed,
        &mut warnings,
    );
    note_log_write(Ok(()), &mut failed, &mut warnings);
    note_log_write(Err(io::Error::other("second")), &mut failed, &mut warnings);

    assert_eq!(
        String::from_utf8(warnings).unwrap(),
        "warning: could not write daemon log: first\n\
         warning: could not write daemon log: second\n"
    );
}

#[test]
fn a_terminal_that_wants_no_colour_gets_the_text_without_the_styles() {
    let path = std::env::temp_dir().join(format!("stash-no-colour-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let subscriber = tracing_subscriber::registry().with(terminal(move || {
        styled(file.try_clone().unwrap(), anstream::ColorChoice::Never)
    }));

    tracing::subscriber::with_default(subscriber, || {
        warn!("careful");
        error!("broke");
    });

    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(text, "warning: careful\nerror: broke\n");
}

#[test]
fn a_rust_log_that_is_empty_is_unset_and_one_that_does_not_parse_falls_back() {
    use tracing::level_filters::LevelFilter;
    assert_eq!(
        env_filter("warn", Some(String::new())).max_level_hint(),
        Some(LevelFilter::WARN)
    );
    assert_eq!(
        env_filter("warn", Some("debug".into())).max_level_hint(),
        Some(LevelFilter::DEBUG)
    );
    assert_eq!(
        env_filter("warn", Some("=[".into())).max_level_hint(),
        Some(LevelFilter::WARN)
    );
}

/// What the file layer writes for `body` under the filter that `flag` and
/// `rust_log` give.
fn filtered(flag: &str, rust_log: Option<&str>, body: impl FnOnce()) -> String {
    logged(
        |buffer| {
            file(move || buffer.clone())
                .with_filter(log_filter(flag, rust_log.map(str::to_owned)))
                .boxed()
        },
        body,
    )
}

/// The same for the terminal layer.
fn filtered_terminal(flag: &str, body: impl FnOnce()) -> String {
    logged(
        |buffer| {
            terminal(move || buffer.clone())
                .with_filter(log_filter(flag, None))
                .boxed()
        },
        body,
    )
}

const LIBRARY: &str = "aws_config::meta::region";
const CREDENTIALS: &str = "aws_config::profile::credentials";

fn events() {
    use tracing::{debug as d, info as i, warn as w};
    i!(target: "stash_daemon::mount", "ours info");
    d!(target: "stash_daemon::mount", "ours debug");
    i!(target: "stash_backend_agentcore_memory::ops", "backend info");
    i!(target: "stash::commands::create", "binary info");
    i!(target: LIBRARY, "library info");
    d!(target: LIBRARY, "library debug");
    w!(target: LIBRARY, "library warn");
    error!(target: LIBRARY, "library error");
}

#[test]
fn by_default_a_library_logs_its_warnings_and_stash_logs_info() {
    let text = filtered("info", None, events);

    for shown in [
        "ours info",
        "backend info",
        "binary info",
        "library warn",
        "library error",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    for hidden in ["ours debug", "library info", "library debug"] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
}

#[test]
fn verbose_shows_the_debug_of_stash_and_not_the_info_of_a_library() {
    let text = filtered("debug", None, events);

    assert!(text.contains("ours debug"), "{text}");
    assert!(
        !text.contains("library info") && !text.contains("library debug"),
        "{text}"
    );
}

#[test]
fn an_error_level_shows_only_errors_of_every_target() {
    let text = filtered("error", None, events);

    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("library error"), "{text}");
    assert!(!text.contains("ours info"), "{text}");
}

#[test]
fn rust_log_shows_a_library_when_it_asks_and_replaces_the_default() {
    let text = filtered("info", Some("aws_config=debug"), events);

    assert!(
        text.contains("library debug") && text.contains("library info"),
        "{text}"
    );
    assert!(
        !text.contains("ours info"),
        "RUST_LOG replaces the default: {text}"
    );
}

#[test]
fn the_credentials_line_of_the_sdk_is_not_in_the_default_log_on_a_terminal_or_in_a_file() {
    let line = || {
        tracing::info!(
            target: CREDENTIALS,
            creds = "Credentials { provider_name: \"CredentialProcess\", access_key_id: \"ASIA\" }",
            "loaded base credentials"
        );
    };

    assert!(!filtered("info", None, line).contains("credentials"));
    assert!(!filtered("debug", None, line).contains("credentials"));
    assert!(!filtered_terminal("info", line).contains("credentials"));
}

#[test]
fn no_filter_shows_an_access_key_id_that_the_aws_sdk_logs_and_none_is_raised_by_the_cap() {
    let lines = || {
        tracing::info!(target: CREDENTIALS, creds = "ASIAKEYID", "loaded base credentials");
        tracing::trace!(
            target: "aws_smithy_runtime::client::orchestrator::auth",
            identity = "ASIAKEYID",
            "resolved identity"
        );
        tracing::debug!(
            target: "aws_smithy_runtime::client::orchestrator::endpoints",
            endpoint_params = "ASIAKEYID",
            "resolving endpoint"
        );
        tracing::trace!(
            target: "aws_smithy_runtime::client::orchestrator",
            runtime_components = "ASIAKEYID"
        );
        tracing::trace!(target: "aws_sigv4::http_request::sign", params = "ASIAKEYID", "signing");
    };
    let filters = [
        ("trace", None),
        (
            "info,aws_config=trace,aws_smithy_runtime=trace,aws_sigv4=trace",
            None,
        ),
        ("info", Some("debug")),
        ("info", Some("trace")),
        (
            "info",
            Some("aws_config=trace,aws_smithy_runtime=trace,aws_sigv4=trace"),
        ),
    ];

    for (flag, rust_log) in filters {
        let text = filtered(flag, rust_log, lines);
        assert!(!text.contains("ASIAKEYID"), "{flag} {rust_log:?}: {text}");
    }
    let warned = filtered(
        "info",
        Some("error"),
        || warn!(target: CREDENTIALS, "careful"),
    );
    assert_eq!(warned, "", "a cap lowers a level and never raises one");
}

#[test]
fn a_flag_that_is_a_directive_list_is_used_as_given() {
    let text = filtered("info,aws_config=debug", None, events);

    assert!(
        text.contains("library debug") && text.contains("ours info"),
        "{text}"
    );
}

#[test]
fn a_terminal_that_wants_colour_keeps_the_styles() {
    let path = std::env::temp_dir().join(format!("stash-colour-{}", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let subscriber = tracing_subscriber::registry().with(terminal(move || {
        styled(file.try_clone().unwrap(), anstream::ColorChoice::Always)
    }));

    tracing::subscriber::with_default(subscriber, || warn!("careful"));

    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(text, format!("{WARN}warning{WARN:#}: careful\n"));
}

#[test]
fn the_daemon_drain_writes_complete_lines_to_the_daily_file() {
    let root = std::env::temp_dir().join(format!("stash-log-rollover-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    home.prepare_daemon_log_dir().unwrap();
    let fallback = std::fs::File::create(root.join("fallback.log")).unwrap();
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let drain = std::thread::spawn({
        let home = home.clone();
        move || {
            drain_output(
                reader,
                home,
                fallback,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        }
    });

    writer.write_all(b"one\ntwo\nthree\n").unwrap();
    drop(writer);
    drain.join().unwrap();

    assert_eq!(
        std::fs::read_to_string(DailyLog::current_path(&home.daemon_log_dir())).unwrap(),
        "one\ntwo\nthree\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_daemon_drain_keeps_the_start_of_a_line_across_a_timeout() {
    let root = std::env::temp_dir().join(format!("stash-log-split-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    home.prepare_daemon_log_dir().unwrap();
    let fallback = std::fs::File::create(root.join("fallback.log")).unwrap();
    let (mut writer, reader) = UnixStream::pair().unwrap();
    reader.set_read_timeout(Some(DRAIN_POLL)).unwrap();
    let drain = std::thread::spawn({
        let home = home.clone();
        move || {
            drain_output(
                reader,
                home,
                fallback,
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        }
    });

    writer.write_all(b"the start ").unwrap();
    writer.flush().unwrap();
    std::thread::sleep(DRAIN_POLL * 3);
    writer.write_all(b"and the end\n").unwrap();
    drop(writer);
    drain.join().unwrap();

    assert_eq!(
        std::fs::read_to_string(DailyLog::current_path(&home.daemon_log_dir())).unwrap(),
        "the start and the end\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_line_reaches_fallback_stderr_while_the_daemon_log_is_broken() {
    let root = std::env::temp_dir().join(format!("stash-log-fallback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    std::fs::create_dir_all(home.root()).unwrap();
    std::fs::write(home.root().join("logs"), b"blocks the log directory").unwrap();
    let fallback_path = root.join("fallback.log");
    let fallback = std::fs::File::create(&fallback_path).unwrap();
    let (mut writer, reader) = UnixStream::pair().unwrap();
    reader.set_read_timeout(Some(DRAIN_POLL)).unwrap();
    let drain = std::thread::spawn(move || {
        drain_output(
            reader,
            home,
            fallback,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    });

    writer.write_all(b"startup failed with detail\n").unwrap();
    drop(writer);
    drain.join().unwrap();

    let fallback = std::fs::read_to_string(&fallback_path).unwrap();
    assert!(
        fallback.starts_with("startup failed with detail\n"),
        "{fallback:?}"
    );
    assert!(
        fallback.contains("warning: could not write daemon log:"),
        "{fallback:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn daemon_logging_recovers_after_its_directory_becomes_available() {
    let root = std::env::temp_dir().join(format!("stash-log-recovery-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    std::fs::create_dir_all(home.root()).unwrap();
    std::fs::write(home.root().join("logs"), b"blocked").unwrap();
    let mut log = None;
    let mut retry_at = None;
    let now = std::time::Instant::now();

    assert!(write_daemon_log(&home, &mut log, b"before\n", &mut retry_at, now).is_err());
    std::fs::remove_file(home.root().join("logs")).unwrap();
    assert!(write_daemon_log(&home, &mut log, b"too soon\n", &mut retry_at, now).is_err());
    assert!(
        !home.daemon_log_dir().exists(),
        "a suppressed retry does not repeat output setup"
    );
    write_daemon_log(
        &home,
        &mut log,
        b"after\n",
        &mut retry_at,
        now + DAEMON_LOG_RETRY,
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(DailyLog::current_path(&home.daemon_log_dir())).unwrap(),
        "after\n"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn stopping_the_drain_does_not_wait_for_an_inherited_writer() {
    let root = std::env::temp_dir().join(format!("stash-log-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    home.prepare_daemon_log_dir().unwrap();
    let fallback = std::fs::File::create(root.join("fallback.log")).unwrap();
    let (reader, mut writer) = UnixStream::pair().unwrap();
    reader.set_read_timeout(Some(DRAIN_POLL)).unwrap();
    let inherited = writer.try_clone().unwrap();
    let stopping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drain = std::thread::spawn({
        let stopping = stopping.clone();
        move || drain_output(reader, home, fallback, stopping)
    });

    writer.write_all(b"queued before stop\n").unwrap();
    drop(writer);
    stopping.store(true, std::sync::atomic::Ordering::Release);
    drain.join().unwrap();

    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    assert_eq!(
        std::fs::read_to_string(DailyLog::current_path(&home.daemon_log_dir())).unwrap(),
        "queued before stop\n",
        "shutdown drains records already queued without waiting for inherited descriptors"
    );
    drop(inherited);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn daemon_output_routes_raw_stderr_to_the_active_generation() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "logging::tests::raw_stderr_after_rotation_reaches_the_active_generation",
            "--nocapture",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_stopped_drain_restores_process_output() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "logging::tests::output_after_the_drain_stops_reaches_original_stderr",
            "--nocapture",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("after drain stopped"),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[expect(
    unsafe_code,
    reason = "fcntl reads the close-on-exec flag of a descriptor owned by the test"
)]
fn saved_output_descriptors_close_on_exec() {
    let duplicate = duplicate(libc::STDERR_FILENO).unwrap();
    // SAFETY: `duplicate` is an open descriptor and F_GETFD changes no memory.
    let flags = unsafe { libc::fcntl(duplicate.as_raw_fd(), libc::F_GETFD) };

    assert_ne!(flags, -1);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
}

#[test]
fn a_rejected_second_logging_initialization_opens_no_daemon_output() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "logging::tests::a_second_logging_initialization_leaves_output_unchanged",
            "--nocapture",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "runs only as the child of the logging initialization test"]
fn a_second_logging_initialization_leaves_output_unchanged() {
    // Keep the explicit control roots below macOS's Unix socket path limit.
    let root = std::path::Path::new("/tmp").join(format!("stash-log-init-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let first = StashHome::with_control_root(root.join("d1"), root.join("c1")).unwrap();
    let second = StashHome::with_control_root(root.join("d2"), root.join("c2")).unwrap();
    first.prepare_daemon_log_dir().unwrap();
    second.prepare_daemon_log_dir().unwrap();
    let recorders = Recorders::default();

    let mut first_guard = init("info", Some(&recorders));
    first_guard.redirect_daemon_output(&first);
    let mut second_guard = init("info", Some(&recorders));
    second_guard.redirect_daemon_output(&second);
    tracing::info!("one subscriber");
    drop(second_guard);
    drop(first_guard);

    assert!(DailyLog::current_path(&first.daemon_log_dir()).is_file());
    assert!(!DailyLog::current_path(&second.daemon_log_dir()).exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "runs only as the child of the raw stderr rollover test"]
fn raw_stderr_after_rotation_reaches_the_active_generation() {
    let root = std::env::temp_dir().join(format!("stash-log-stderr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    home.prepare_daemon_log_dir().unwrap();

    let output = DaemonOutput::start(home.clone()).unwrap();
    writeln!(io::stderr(), "raw stderr after rollover").unwrap();
    drop(output);

    let active = std::fs::read_to_string(DailyLog::current_path(&home.daemon_log_dir())).unwrap();
    assert!(active.contains("raw stderr after rollover"), "{active}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "runs only as the child of the stopped drain test"]
fn output_after_the_drain_stops_reaches_original_stderr() {
    let root = std::env::temp_dir().join(format!("stash-log-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
    home.prepare_daemon_log_dir().unwrap();

    let mut output = DaemonOutput::start(home).unwrap();
    output.stopping.store(true, Ordering::Release);
    output.drain.take().unwrap().join().unwrap();
    writeln!(io::stderr(), "after drain stopped").unwrap();
    drop(output);

    std::fs::remove_dir_all(root).unwrap();
}
