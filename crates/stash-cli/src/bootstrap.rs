//! Process bootstrap and completion waits. A listening socket alone does not
//! mean initialization or shutdown has completed.
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use stash_daemon::ControlClient;
use stash_daemon::home::StashHome;

use crate::output::status;

pub const DAEMON_STARTUP_PROBE_GRACE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DaemonProbe {
    Live,
    Stopped,
    Unreachable,
}

/// Require a daemon that is already running, without starting one.
///
/// For commands that only make sense against a live daemon and have nothing
/// useful to do without it. Starting one on their behalf would be a surprise:
/// bringing the daemon up also brings up every configured mount.
pub fn require_daemon(client: &ControlClient, home: &StashHome) -> Result<(), String> {
    match probe_daemon(client, home, DAEMON_STARTUP_PROBE_GRACE)? {
        DaemonProbe::Live => Ok(()),
        DaemonProbe::Stopped => {
            Err("the daemon is not running; start it with `stash daemon start`".to_string())
        }
        DaemonProbe::Unreachable => Err(unreachable_daemon_message(home)),
    }
}

pub fn start_and_wait(client: &ControlClient, home: &StashHome) -> Result<bool, String> {
    match probe_daemon(client, home, DAEMON_STARTUP_PROBE_GRACE)? {
        DaemonProbe::Live => return Ok(true),
        DaemonProbe::Unreachable => return Err(unreachable_daemon_message(home)),
        DaemonProbe::Stopped => {}
    }
    let already_running = false;
    let log_end = LogEnd::of(home);
    let mut child = Some(spawn_daemon(home)?);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if client.is_live() {
            return Ok(already_running);
        }
        if let Some(child) = &mut child
            && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
        {
            return Err(format!(
                "daemon exited during startup ({status}). {}",
                log_tail(home, &log_end)
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "daemon did not become ready within 30s; inspect {}",
                home.daemon_log_dir().display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn unreachable_daemon_message(home: &StashHome) -> String {
    format!(
        "a Stash daemon is already running for data root {}, but its control \
         socket is not reachable at {}. The daemon may still be starting or restoring \
         its mounts; retry the command. If this persists, run `stash daemon stop`, \
         which stops it by its process id, and start it again",
        home.root().display(),
        home.control_socket().display()
    )
}

/// Send SIGTERM to the process in `daemon.pid` of `home`, whose control socket
/// does not answer, and return its process id. The daemon writes the file right
/// after it takes `daemon.lock`, and a process whose name is not the name of
/// this binary gets no signal, in case the daemon could not write the file.
#[expect(unsafe_code, reason = "kill(2); see the SAFETY comment")]
pub fn terminate_unreachable_daemon(home: &StashHome) -> Result<i32, String> {
    let path = home.daemon_pid();
    let pid = std::fs::read_to_string(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 1)
        .ok_or_else(|| format!("{} does not hold a process id", path.display()))?;
    let expected = daemon_process_name();
    match process_name(pid) {
        Some(name) if name == expected => {}
        Some(name) => {
            return Err(format!(
                "process {pid} in {} is {name:?}, not a Stash daemon; stop the daemon by hand",
                path.display()
            ));
        }
        None => {
            return Err(format!(
                "process {pid} in {} is not running; stop the daemon by hand",
                path.display()
            ));
        }
    }
    // SAFETY: kill(2) takes two integers and touches no memory.
    if unsafe { libc::kill(pid, libc::SIGTERM) } == -1 {
        return Err(format!(
            "could not send SIGTERM to process {pid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(pid)
}

/// The name that the system shows for a daemon of this binary: the file name
/// of the executable, which Linux cuts to 15 bytes.
fn daemon_process_name() -> String {
    let name = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "stash".to_string());
    if cfg!(target_os = "linux") {
        let (head, _) = name.split_at(name.floor_char_boundary(15));
        return head.to_string();
    }
    name
}

#[cfg(target_os = "linux")]
fn process_name(pid: i32) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_string())
}

#[cfg(not(target_os = "linux"))]
fn process_name(pid: i32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let command = String::from_utf8_lossy(&output.stdout);
    let name = std::path::Path::new(command.trim()).file_name()?;
    Some(name.to_string_lossy().into_owned())
}

/// Distinguish a stopped daemon from one whose data-root lock is held but whose
/// control socket has not answered yet.
///
/// The short grace period covers the normal interval between taking the
/// process lock and starting the control server. A daemon that remains
/// unreachable is not called misconfigured outright: it may be restoring
/// mounts, hung, or using a differently derived control root.
pub fn probe_daemon(
    client: &ControlClient,
    home: &StashHome,
    grace: Duration,
) -> Result<DaemonProbe, String> {
    let deadline = Instant::now() + grace;
    loop {
        if client.is_live() {
            return Ok(DaemonProbe::Live);
        }
        if !is_running(home)? {
            return Ok(DaemonProbe::Stopped);
        }
        if Instant::now() >= deadline {
            return Ok(DaemonProbe::Unreachable);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn is_running(home: &StashHome) -> Result<bool, String> {
    home.daemon_is_running().map_err(|error| error.to_string())
}

#[expect(unsafe_code, reason = "`pre_exec` is unsafe; see the SAFETY comment")]
fn spawn_daemon(home: &StashHome) -> Result<Child, String> {
    home.prepare_data_root()
        .map_err(|error| format!("could not prepare the Stash data root: {error}"))?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    status(
        "Starting",
        format_args!("daemon, logs under {}", home.daemon_log_dir().display()),
    );
    let mut command = Command::new(exe);
    command
        .arg("daemon")
        .arg("run")
        .env("STASH_DATA_ROOT", home.root())
        .env("STASH_CONTROL_ROOT", home.control_root())
        .current_dir(home.root())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(daemon_stderr(home));
    // Start a new session in the child, so the daemon outlives this command,
    // misses Ctrl-C, and has no controlling terminal to be hung up on. A new
    // process group alone leaves it in this session with the same controlling
    // terminal, so closing the terminal (SIGHUP) would take the daemon with it.
    // `setsid` also makes a fresh process group, so none is set separately.
    //
    // SAFETY: setsid is async-signal-safe, the only kind of call allowed between
    // fork and exec. It fails only if the caller is already a process-group
    // leader, which a freshly forked child is not.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
        .spawn()
        .map_err(|e| format!("could not start daemon: {e}"))
}

/// Keep detached-daemon failures visible without retaining a captured stderr
/// pipe owned by the short-lived command that started it.
///
/// AgentCore Runtime commands are commonly invoked with `capture_output`, so
/// the daemon opens the Runtime container's stderr through PID 1 instead of
/// inheriting that subprocess pipe. Other detached launches use a private,
/// fresh diagnostic file in the process-control root. Keeping detached stderr
/// non-terminal also makes the daemon choose the timestamped file log format.
/// Failure to obtain an independent sink must not prevent daemon startup.
fn daemon_stderr(home: &StashHome) -> Stdio {
    if stash_daemon::runtime::is_agentcore() {
        match OpenOptions::new().append(true).open("/proc/1/fd/2") {
            Ok(stderr) => return Stdio::from(stderr),
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "warning: could not preserve Runtime daemon stderr: {error}"
                );
            }
        }
    }
    let diagnostic = home.prepare_control_root().and_then(|()| {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(home.daemon_stderr())?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(file)
    });
    match diagnostic {
        Ok(stderr) => return Stdio::from(stderr),
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "warning: could not preserve detached daemon stderr: {error}"
            );
        }
    }
    Stdio::null()
}

/// The daemon keeps this lock through mount teardown, sync drain, and process
/// shutdown. Socket disappearance by itself would acknowledge too early.
pub fn wait_stopped(home: &StashHome) -> Result<(), String> {
    let lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.daemon_lock())
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(error) => return Err(error.to_string()),
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "daemon has not stopped after 40s; inspect {}",
                home.daemon_log_dir().display()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The end of the daily daemon log before a start, so that a failed start
/// shows only the lines that it wrote.
struct LogEnd {
    path: PathBuf,
    len: u64,
}

impl LogEnd {
    fn of(home: &StashHome) -> Self {
        let path = stash_persistence::DailyLog::current_path(&home.daemon_log_dir());
        let len = std::fs::metadata(&path).map_or(0, |meta| meta.len());
        LogEnd { path, len }
    }
}

/// What the daemon wrote after `end`: its stderr file, which each start
/// truncates, then the lines of the daily log.
fn log_tail(home: &StashHome, end: &LogEnd) -> String {
    let path = stash_persistence::DailyLog::current_path(&home.daemon_log_dir());
    let stderr = read_tail(&home.daemon_stderr(), 0).unwrap_or_default();
    let mut daily = read_tail(&end.path, end.len).unwrap_or_default();
    // The start passed midnight (UTC), so its later lines are in a new file.
    if path != end.path {
        daily.push_str(&read_tail(&path, 0).unwrap_or_default());
    }
    match (stderr.is_empty(), daily.is_empty()) {
        (false, false) => format!("{stderr}\n{daily}"),
        (false, true) => stderr,
        (true, false) => daily,
        (true, true) => format!("See {} for details.", path.display()),
    }
}

/// The last 4 KiB of `path` after byte `from`. A file shorter than `from` was
/// replaced, so all of it is read.
fn read_tail(path: &Path, from: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let from = if len < from { 0 } else { from };
    let start = len.saturating_sub(4096).max(from);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use stash_daemon::control::{ControlRequest, ControlResponse, PROTOCOL_VERSION};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn stopping_waits_for_the_process_lock_even_after_the_socket_is_gone() {
        let root = std::path::Path::new("/tmp").join(format!("stash-stop-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.root()).unwrap();
        let lock = File::create(home.daemon_lock()).unwrap();
        lock.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || send.send(wait_stopped(&home)).unwrap());
        assert!(receive.recv_timeout(Duration::from_millis(50)).is_err());
        drop(lock);
        receive
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        waiter.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stop_by_pid_never_signals_a_process_with_another_name() {
        let root =
            std::path::Path::new("/tmp").join(format!("stash-stop-pid-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.root()).unwrap();
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(home.daemon_pid(), other.id().to_string()).unwrap();

        let error = terminate_unreachable_daemon(&home).unwrap_err();

        assert!(error.contains("not a Stash daemon"), "{error}");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            other.try_wait().unwrap().is_none(),
            "the process got a signal"
        );
        other.kill().unwrap();
        other.wait().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn probe_waits_through_the_normal_startup_window() {
        let root = std::path::Path::new("/tmp")
            .join(format!("stash-probe-startup-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        let lock = File::create(home.daemon_lock()).unwrap();
        lock.lock().unwrap();
        let socket = home.control_socket();
        let server = std::thread::spawn({
            let socket = socket.clone();
            move || {
                std::thread::sleep(Duration::from_millis(50));
                let listener = UnixListener::bind(&socket).unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                let mut body = String::new();
                BufReader::new(&stream).read_line(&mut body).unwrap();
                let _: ControlRequest = serde_json::from_str(&body).unwrap();
                stream
                    .write_all(
                        &serde_json::to_vec(&ControlResponse::Pong {
                            version: PROTOCOL_VERSION,
                            daemon_version: None,
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });
        let client =
            ControlClient::new(socket.clone()).with_request_timeout(Duration::from_secs(1));

        assert_eq!(
            probe_daemon(&client, &home, DAEMON_STARTUP_PROBE_GRACE).unwrap(),
            DaemonProbe::Live
        );

        server.join().unwrap();
        drop(lock);
        std::fs::remove_file(socket).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn daemon_log_preparation_creates_a_missing_data_root() {
        let root = std::path::Path::new("/tmp")
            .join(format!("stash-log-bootstrap-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        assert!(!home.root().exists());

        home.prepare_daemon_log_dir().unwrap();

        assert!(home.root().is_dir());
        assert!(home.daemon_log_dir().is_dir());
        assert!(!stash_persistence::DailyLog::current_path(&home.daemon_log_dir()).exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_diagnostics_precede_an_existing_daily_log() {
        let root =
            std::path::Path::new("/tmp").join(format!("stash-log-tail-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        home.prepare_daemon_log_dir().unwrap();
        home.prepare_control_root().unwrap();
        let end = LogEnd::of(&home);
        std::fs::write(home.daemon_stderr(), "current failure\n").unwrap();
        std::fs::write(
            stash_persistence::DailyLog::current_path(&home.daemon_log_dir()),
            "earlier output\n",
        )
        .unwrap();

        let diagnostic = log_tail(&home, &end);

        assert!(
            diagnostic.starts_with("current failure\n"),
            "{diagnostic:?}"
        );
        assert!(diagnostic.contains("earlier output"), "{diagnostic:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_start_shows_only_the_log_lines_that_it_wrote() {
        let root =
            std::path::Path::new("/tmp").join(format!("stash-log-start-{}", std::process::id()));
        let home = StashHome::with_control_root(root.join("data"), root.join("run")).unwrap();
        home.prepare_daemon_log_dir().unwrap();
        let log = stash_persistence::DailyLog::current_path(&home.daemon_log_dir());
        std::fs::write(&log, "WARN source bad did not start (an earlier run)\n").unwrap();

        let end = LogEnd::of(&home);
        let mut file = OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"ERROR daemon.state does not parse\n")
            .unwrap();

        assert_eq!(log_tail(&home, &end), "ERROR daemon.state does not parse\n");
        std::fs::remove_dir_all(root).unwrap();
    }
}
