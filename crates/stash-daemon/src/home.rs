//! Application-owned durable and process-runtime paths.
//!
//! Resolve both roots once at the process boundary and pass them to consumers.
//! Durable state and stable advisory-lock paths may live on managed/session
//! storage. The Unix socket must live on a local filesystem that supports it.
//!
//! ```text
//!   $STASH_CONTROL_ROOT                 ephemeral, mode 0700
//!     control.sock                          daemon control channel
//!     control.lock                          held for the daemon's whole life
//!     daemon.stderr                         detached-daemon diagnostic fallback
//!
//!   ~/.stash/                           durable data root
//!     daemon.lock                           held for the daemon's whole life
//!     command.lock                          held by one lifecycle command
//!     logs/daemon/<UTC-day>.log
//!     daemon.pid                            the daemon's process id, which `daemon stop` signals when the socket does not answer
//!     daemon.control                        the control root the running daemon bound
//!     daemon.state                          which mounts exist, and the workspace routes
//!     usage-analytics/state.json            usage analytics: on or off, and the schedule of the ping; the daemon writes it
//!     mounts/<name>/config.toml            the mount's own configuration
//!     mounts/<name>/streams/<id>/          the write-back log of one stream
//!     mounts/<name>/writers/<writer>/      what one writer gave up on
//! ```
//!
//! Everything a mount owns lives under its own directory, so creating one is a
//! directory appearing and deleting one is that directory going away — no other
//! subtree has to be swept to forget a mount. The layout under `streams/` and
//! `writers/` is `stash_sync::Queue`'s own.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DATA_ROOT_ENV: &str = "STASH_DATA_ROOT";
const CONTROL_ROOT_ENV: &str = "STASH_CONTROL_ROOT";
/// Fixed, and not per user, so each client on the machine finds the one daemon. A
/// multi-user host sets `STASH_CONTROL_ROOT`.
const DEFAULT_CONTROL_ROOT: &str = "/tmp/stash-control";
const DAEMON_LOCK_FILE: &str = "daemon.lock";
const DAEMON_CONTROL_FILE: &str = "daemon.control";

/// The longest that a lifecycle command waits for another one to finish.
pub const COMMAND_LOCK_WAIT: Duration = Duration::from_secs(10);
const COMMAND_LOCK_POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct StashHome {
    data_root: PathBuf,
    control_root: PathBuf,
}

impl StashHome {
    /// Use an explicit durable root and derive its process-control root.
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = normalize_absolute(root.as_ref())?;
        let control_root = match std::env::var_os(CONTROL_ROOT_ENV)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
        {
            Some(explicit) => resolve_valid_control_root(&explicit)?,
            None => match recorded_control_root(&root) {
                Some(recorded) => recorded,
                None => resolve_control_root()?,
            },
        };
        Ok(Self {
            data_root: root,
            control_root,
        })
    }

    /// Use explicit durable and process-control roots.
    ///
    /// This is primarily useful to embedders and tests. Normal CLI processes use
    /// [`new`](Self::new), which uses the fixed local control root. An explicit
    /// root is rejected when its control socket would exceed the platform
    /// Unix-socket path limit.
    pub fn with_control_root(
        root: impl AsRef<Path>,
        control_root: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let root = normalize_absolute(root.as_ref())?;
        let control_root = resolve_valid_control_root(control_root.as_ref())?;
        Ok(Self {
            data_root: root,
            control_root,
        })
    }

    /// Reject a live control socket that belongs to another data root.
    pub fn verify_control_owner(&self) -> io::Result<()> {
        reject_daemon_of_another_data_root(&self.data_root, &self.control_root)
    }

    /// The default data-root: `STASH_DATA_ROOT`, else `$HOME/.stash`, else
    /// the platform home. Equivalent to [`resolve(None)`](Self::resolve) — used
    /// by the daemon process, which takes no `--data-root` flag of its own and
    /// reads the override from the environment its spawner set.
    pub fn locate() -> io::Result<Self> {
        Self::resolve(None)
    }

    /// Resolve the Stash data-root by precedence, highest first (mirroring
    /// Docker's `--data-root` flag over `daemon.json` over its default):
    ///
    /// 1. `explicit` — a `--data-root` flag value, when the caller passed one;
    /// 2. the `STASH_DATA_ROOT` environment override;
    /// 3. `$HOME/.stash`;
    /// 4. the platform home's `.stash`.
    ///
    /// The first three are used as the root directly (not joined with
    /// `.stash`), so they can point anywhere on a platform where `~` is not
    /// usable. Both the short-lived client and the background daemon resolve the
    /// root this way, so a client can always find the daemon whose home was
    /// overridden. `$HOME` is preferred over `std::env::home_dir()`, whose
    /// results have a long history of being surprising on macOS and Windows.
    pub fn resolve(explicit: Option<PathBuf>) -> io::Result<Self> {
        if let Some(root) = explicit.filter(|p| !p.as_os_str().is_empty()) {
            return Self::new(root);
        }
        if crate::runtime::is_agentcore() {
            return crate::runtime::active_home();
        }
        if let Some(root) = std::env::var_os(DATA_ROOT_ENV)
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
        {
            return Self::new(root);
        }
        let user_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(std::env::home_dir);
        Self::under(user_home)
    }

    fn under(user_home: Option<PathBuf>) -> io::Result<Self> {
        let user_home = user_home.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not locate the user home directory",
            )
        })?;
        Self::new(user_home.join(".stash"))
    }

    pub fn root(&self) -> &Path {
        &self.data_root
    }

    /// Ephemeral process-coordination root for this durable Stash home.
    pub fn control_root(&self) -> &Path {
        &self.control_root
    }

    /// Create or validate the durable state root without changing a
    /// customer-owned directory's permissions.
    pub fn prepare_data_root(&self) -> io::Result<()> {
        prepare_data_directory(&self.data_root)
    }

    /// Create or validate the ephemeral process-control root.
    pub fn prepare_control_root(&self) -> io::Result<()> {
        prepare_private_directory(&self.control_root, "Stash control root")
    }

    /// The user home where harnesses keep global configuration.
    ///
    /// Local homes keep the historical test-friendly behavior of deriving this
    /// from the data root. A Runtime data root lives on session storage instead,
    /// so its harness configuration still belongs under the process user's real
    /// home.
    pub fn user_home(&self) -> io::Result<PathBuf> {
        let environment_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(std::env::home_dir);
        user_home_for_runtime(
            &self.data_root,
            crate::runtime::is_agentcore(),
            environment_home,
        )
    }

    pub fn mounts_dir(&self) -> PathBuf {
        self.data_root.join("mounts")
    }

    /// Everything one mount owns.
    pub fn mount_dir(&self, name: &str) -> PathBuf {
        self.mounts_dir().join(name)
    }

    /// The mount's configuration, stored as the customer authored it. A folder
    /// whose config loads is a mount.
    pub fn mount_config_file(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("config.toml")
    }

    /// Each path that the mount made in its mount point
    /// ([`stash_core::MountDir`]).
    pub fn mount_projection_file(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("projection.json")
    }

    /// The ID of the mount's local store, which the key of each copy of its
    /// notes holds.
    pub fn mount_store_id_file(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("store-id")
    }

    /// The values that `bind` gave to the template variables of the config.
    pub fn mount_bindings_file(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("bindings.json")
    }

    /// The Runtime session identity of this data root.
    pub fn runtime_session_file(&self) -> PathBuf {
        self.data_root.join("session.json")
    }

    /// The metrics of the mount: one retained OTLP JSON-line file.
    pub fn mount_metrics_file(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("metrics/metrics.jsonl")
    }

    /// Daily logs for each `stash search` of the mount. Each mount has its own
    /// log, because two mounts of one memory can use different credentials,
    /// and one must not see the queries of the other. Hydration never reads it.
    pub fn mount_search_log_dir(&self, name: &str) -> PathBuf {
        self.mount_dir(name).join("logs/search")
    }

    pub fn control_socket(&self) -> PathBuf {
        self.control_root.join("control.sock")
    }

    /// Held for the daemon's whole life, so one daemon serves each control
    /// root, also when two data roots share one `STASH_CONTROL_ROOT`.
    pub fn control_lock(&self) -> PathBuf {
        self.control_root.join("control.lock")
    }

    /// Diagnostic sink used only when a detached daemon cannot safely inherit
    /// the invoking command's stderr.
    pub fn daemon_stderr(&self) -> PathBuf {
        self.control_root.join("daemon.stderr")
    }

    /// Data-root-scoped singleton guard.
    ///
    /// The file is durable but the advisory lock is process-local and released
    /// by the kernel. Keeping the path under the data root means environments
    /// that derive different control roots still serialize on one daemon.
    pub fn daemon_lock(&self) -> PathBuf {
        self.data_root.join(DAEMON_LOCK_FILE)
    }

    /// The control root that the running daemon bound, so that a client whose
    /// environment derives another control root still finds the daemon. Only
    /// the daemon writes it, and only while it holds `daemon.lock`.
    pub fn daemon_control(&self) -> PathBuf {
        self.data_root.join(DAEMON_CONTROL_FILE)
    }

    /// Data-root-scoped lifecycle-command guard.
    ///
    /// Like [`daemon_lock`](Self::daemon_lock), the persistent file only gives
    /// every process a stable inode to lock; no live lock state is restored.
    pub fn command_lock(&self) -> PathBuf {
        self.data_root.join("command.lock")
    }

    /// Which mounts exist, and which workspace is attached to which mount.
    /// Only the daemon writes it.
    pub fn daemon_state(&self) -> PathBuf {
        self.data_root.join("daemon.state")
    }

    pub fn daemon_log_dir(&self) -> PathBuf {
        self.data_root.join("logs/daemon")
    }

    /// Create the private folders for the daemon's daily logs.
    pub fn prepare_daemon_log_dir(&self) -> io::Result<()> {
        self.prepare_data_root()?;
        prepare_durable_directory(&self.data_root.join("logs"), "Stash logs folder")?;
        let directory = self.daemon_log_dir();
        prepare_durable_directory(&directory, "Stash daemon log folder")
    }

    /// Create the private daily search-log folder of an existing mount.
    pub fn prepare_mount_search_log_dir(&self, name: &str) -> io::Result<()> {
        let mount = self.mount_dir(name);
        require_mount_directory(&mount)?;
        prepare_durable_directory(&mount.join("logs"), "mount logs folder")?;
        let search_logs = self.mount_search_log_dir(name);
        prepare_durable_directory(&search_logs, "mount search log folder")
    }

    pub fn usage_analytics_dir(&self) -> PathBuf {
        self.data_root.join("usage-analytics")
    }

    /// Only the daemon writes it.
    pub fn usage_analytics_state(&self) -> PathBuf {
        self.usage_analytics_dir().join("state.json")
    }

    /// Create the folder of [`usage_analytics_state`](Self::usage_analytics_state),
    /// mode 0700.
    pub(crate) fn prepare_usage_analytics_dir(&self) -> io::Result<()> {
        self.prepare_data_root()?;
        prepare_durable_directory(&self.usage_analytics_dir(), "Stash usage analytics folder")
    }

    /// The running daemon's process id, so a person can find a hung daemon.
    /// Information only: liveness is [`daemon_lock`](Self::daemon_lock).
    pub fn daemon_pid(&self) -> PathBuf {
        self.data_root.join("daemon.pid")
    }
}

fn require_mount_directory(mount: &Path) -> io::Result<()> {
    if mount.is_dir() {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("mount data folder {} does not exist", mount.display()),
    ))
}

/// Who owns each root: one daemon for each data root and for each control
/// root, one lifecycle command at a time, and the cleanup of the control root
/// once nobody uses it.
impl StashHome {
    /// Take `daemon.lock`: one daemon for each data root. `None` when another
    /// daemon holds it.
    pub fn take_daemon_lock(&self) -> io::Result<Option<File>> {
        take_lock(&self.daemon_lock())
    }

    /// Take `control.lock`: one daemon for each control root, also when two
    /// data roots share one `STASH_CONTROL_ROOT`. `None` when another daemon
    /// holds it.
    pub fn take_control_lock(&self) -> io::Result<Option<File>> {
        take_lock(&self.control_lock())
    }

    /// Take `command.lock` for a lifecycle command, which changes configuration
    /// or integrations. It waits up to [`COMMAND_LOCK_WAIT`] while another
    /// command holds it, so commands that start together, such as an `attach`
    /// for each of many workspaces, run one after another.
    pub fn take_command_lock(&self) -> io::Result<File> {
        self.take_command_lock_within(COMMAND_LOCK_WAIT)
    }

    fn take_command_lock_within(&self, wait: Duration) -> io::Result<File> {
        self.prepare_data_root()?;
        self.prepare_control_root()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.command_lock())?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) if started.elapsed() < wait => {
                    std::thread::sleep(COMMAND_LOCK_POLL);
                }
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "another stash lifecycle command is running: {error}"
                    )));
                }
            }
        }
    }

    /// Record this process's id in `daemon.pid`, for a person who must find a
    /// hung daemon, and for `daemon stop` when the socket does not answer.
    /// Liveness is `daemon.lock`, so a failure only logs.
    pub fn record_pid(&self) {
        let pid = std::process::id().to_string();
        if let Err(error) = stash_persistence::write_atomic(&self.daemon_pid(), pid.as_bytes()) {
            tracing::warn!(
                "could not record the daemon pid in {}: {error}",
                self.daemon_pid().display()
            );
        }
    }

    /// Record this daemon's control root in `daemon.control`. A failure only
    /// logs: a client then derives the control root from its own environment.
    pub(crate) fn record_control_root(&self) {
        let root = self.control_root.as_os_str().as_bytes();
        if let Err(error) = stash_persistence::write_atomic(&self.daemon_control(), root) {
            tracing::warn!(
                "could not record the control root in {}: {error}",
                self.daemon_control().display()
            );
        }
    }

    /// Hold a shared BSD lock on the control root for as long as the file is
    /// open. A systemd-tmpfiles that checks BSD locks does not age a locked
    /// directory, so it leaves the control root of a running daemon alone.
    /// An older systemd-tmpfiles (systemd 219) ignores the lock and can remove the
    /// root of a daemon that is idle for 10 days; macOS also cleans its temp
    /// folders. Then the daemon is unreachable until `daemon stop` signals it.
    pub(crate) fn lock_control_root_directory(&self) -> io::Result<File> {
        let directory = File::open(&self.control_root)?;
        match directory.try_lock_shared() {
            Ok(()) => Ok(directory),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another process holds an exclusive lock on the control root",
            )),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Remove `daemon.control` before the daemon releases `daemon.lock`.
    pub(crate) fn forget_control_root(&self) {
        match std::fs::remove_file(self.daemon_control()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                "could not remove {}: {error}",
                self.daemon_control().display()
            ),
        }
    }

    /// True while a daemon holds `daemon.lock`.
    pub fn daemon_is_running(&self) -> io::Result<bool> {
        lock_is_held(&self.daemon_lock())
    }

    /// Remove the control root when neither a daemon nor a lifecycle command
    /// uses it. False when it stays.
    ///
    /// Both data-root locks remain held while the known socket and directory
    /// are removed, so no concurrent start can recreate them during cleanup.
    /// Unknown entries cause cleanup to be skipped: an explicit
    /// `STASH_CONTROL_ROOT` must never make Stash sweep a directory it
    /// does not exclusively own.
    pub fn cleanup_control_root(&self) -> io::Result<bool> {
        cleanup_control_root(self, false)
    }

    /// [`Self::cleanup_control_root`] for the daemon, which holds
    /// `daemon.lock` and `control.lock` itself.
    pub(crate) fn cleanup_control_root_as_daemon(&self) -> io::Result<bool> {
        cleanup_control_root(self, true)
    }
}

/// Create the data root privately when possible, or accept an existing
/// storage-provider-managed directory.
///
/// Managed filesystems may report provider-owned UID/GID and mode metadata even
/// when the customer process can create and update files through the mount.
/// Subsequent file operations are the authoritative writability check. The
/// process-local control root still receives strict ownership and mode checks.
fn prepare_data_directory(path: &Path) -> io::Result<()> {
    prepare_durable_directory(path, "Stash data root")
}

/// Create a directory below the accepted durable data root.
///
/// Managed filesystems can report provider-owned UID, GID, and mode metadata
/// even while the process can use the directory. Descendants inherit the data
/// root's trust boundary, so their actual file operations determine access.
/// Process-local control directories use [`prepare_private_directory`] instead.
fn prepare_durable_directory(path: &Path, description: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)?;
            if metadata.file_type().is_dir() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{description} {} is not a directory", path.display()),
                ))
            }
        }
        Err(error) => Err(error),
    }
}

/// Create one Stash-owned directory with private permissions, or validate
/// an existing directory without silently changing customer configuration.
pub(crate) fn prepare_private_directory(path: &Path, description: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(path) {
        Ok(()) => {
            // The umask may have removed owner bits; Stash needs rwx while
            // still forbidding group and other access.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = std::fs::symlink_metadata(path)?;
            if !metadata.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{description} {} is not a directory", path.display()),
                ));
            }

            // SAFETY: geteuid(2) takes no arguments, cannot fail, and touches no memory.
            let current_uid = unsafe { libc::geteuid() };
            if metadata.uid() != current_uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{description} {} is owned by uid {}, expected uid {current_uid}",
                        path.display(),
                        metadata.uid()
                    ),
                ));
            }

            let mode = metadata.mode() & 0o777;
            if mode != 0o700 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{description} {} has mode {mode:#05o}; expected 0o700. \
                         Change this directory to mode 0700 (for example, run \
                         `chmod 700 -- {}`); Stash will not change permissions \
                         on an existing directory",
                        path.display(),
                        path.display()
                    ),
                ));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Produce one stable absolute spelling for a path without requiring the final
/// path to exist yet.
///
/// Canonicalize the longest existing ancestor so symlinks are handled using
/// filesystem semantics, then normalize the not-yet-created suffix. Stash
/// creates that suffix itself, so the result remains stable before and after
/// the data root is created.
pub(crate) fn normalize_absolute(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.clone();
    let mut suffix = Vec::<OsString>::new();

    loop {
        match std::fs::canonicalize(&ancestor) {
            Ok(mut normalized) => {
                for component in suffix.iter().rev() {
                    if component == OsStr::new(".") {
                        continue;
                    }
                    if component == OsStr::new("..") {
                        normalized.pop();
                    } else {
                        normalized.push(component);
                    }
                }
                return Ok(normalized);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                let component = ancestor.components().next_back().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("could not normalize path {}", absolute.display()),
                    )
                })?;
                suffix.push(component.as_os_str().to_os_string());
                if !ancestor.pop() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("could not normalize path {}", absolute.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn resolve_control_root() -> io::Result<PathBuf> {
    let root = PathBuf::from(DEFAULT_CONTROL_ROOT);
    validate_control_root(&root)?;
    Ok(root)
}

fn resolve_valid_control_root(root: &Path) -> io::Result<PathBuf> {
    if root == Path::new(DEFAULT_CONTROL_ROOT) {
        validate_control_root(root)?;
        return Ok(root.to_path_buf());
    }
    let root = normalize_absolute(root)?;
    validate_control_root(&root)?;
    Ok(root)
}

fn validate_control_root(root: &Path) -> io::Result<()> {
    let socket = root.join("control.sock");
    if unix_socket_path_fits(&socket, unix_socket_path_capacity()) {
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Stash control socket {} is too long for this platform; \
             choose a shorter control root with {CONTROL_ROOT_ENV}",
            socket.display()
        ),
    ))
}

fn reject_daemon_of_another_data_root(data_root: &Path, control_root: &Path) -> io::Result<()> {
    let socket = control_root.join("control.sock");
    if UnixStream::connect(&socket).is_err() || lock_is_held(&data_root.join(DAEMON_LOCK_FILE))? {
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "the control socket {} is already used by a Stash daemon for another data root; \
             use the running daemon and add another mount",
            socket.display()
        ),
    ))
}

fn unix_socket_path_capacity() -> usize {
    size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path)
}

fn unix_socket_path_fits(path: &Path, capacity: usize) -> bool {
    // A filesystem socket address also needs its terminating NUL byte.
    path.as_os_str().as_bytes().len() < capacity
}

/// The control root in `daemon.control`, while the data-root daemon lock is held.
///
/// A record that a daemon left when it died is ignored. A record that cannot be
/// read or is not valid is ignored with a warning.
fn recorded_control_root(data_root: &Path) -> Option<PathBuf> {
    let record = data_root.join(DAEMON_CONTROL_FILE);
    let warn = |error: &dyn std::fmt::Display| {
        tracing::warn!("ignoring {}: {error}", record.display());
    };
    let bytes = match std::fs::read(&record) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn(&error);
            return None;
        }
    };
    let root = parse_recorded_control_root(&bytes)
        .inspect_err(|error| warn(error))
        .ok()?;
    lock_is_held(&data_root.join(DAEMON_LOCK_FILE))
        .inspect_err(|error| warn(error))
        .ok()?
        .then_some(root)
}

/// The control root in the bytes of `daemon.control`: an absolute path whose
/// `control.sock` fits a Unix socket address.
fn parse_recorded_control_root(bytes: &[u8]) -> io::Result<PathBuf> {
    let root = Path::new(OsStr::from_bytes(bytes));
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the recorded control root is not an absolute path",
        ));
    }
    resolve_valid_control_root(root)
}

/// True while another open file description holds the lock at `path`. It
/// never creates the file.
fn lock_is_held(path: &Path) -> io::Result<bool> {
    let lock = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(!try_exclusive(&lock)?)
}

/// Take the lock file at `path` exclusive, or `None` when another process
/// holds it.
fn take_lock(path: &Path) -> io::Result<Option<File>> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => {
            // Opening and flocking are separate operations. Refuse a lock file
            // replaced between them rather than serving through an unlinked
            // inode.
            let descriptor = lock.metadata()?;
            let named = std::fs::metadata(path)?;
            if descriptor.dev() != named.dev() || descriptor.ino() != named.ino() {
                return Err(io::Error::other(format!(
                    "lock {} was replaced during startup",
                    path.display()
                )));
            }
            Ok(Some(lock))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn cleanup_control_root(home: &StashHome, daemon_lock_held: bool) -> io::Result<bool> {
    let root = home.control_root();
    let metadata = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_dir() {
        return Ok(false);
    }

    // Do not even open our lock files in a directory that already contains
    // anything we do not own.
    match inspect_control_root(root)? {
        ControlRootContents::Missing => return Ok(true),
        ControlRootContents::Foreign => return Ok(false),
        ControlRootContents::OwnedOnly => {}
    }

    let command_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.command_lock());
    let command_lock = match command_lock {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !try_exclusive(&command_lock)? {
        return Ok(false);
    }

    let daemon_lock_guard = if daemon_lock_held {
        None
    } else {
        let daemon_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.daemon_lock());
        let daemon_lock = match daemon_lock {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !try_exclusive(&daemon_lock)? {
            return Ok(false);
        }
        Some(daemon_lock)
    };
    // The daemon of another data root that shares this control root holds its
    // control lock, and its socket stays.
    let control_lock_guard = if daemon_lock_held {
        None
    } else {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.control_lock())
        {
            Ok(lock) if try_exclusive(&lock)? => Some(lock),
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        }
    };

    // Recheck after taking both locks so a concurrent lifecycle operation
    // cannot make the preflight stale.
    match inspect_control_root(root)? {
        ControlRootContents::Missing => return Ok(true),
        ControlRootContents::Foreign => return Ok(false),
        ControlRootContents::OwnedOnly => {}
    }

    for name in REMOVABLE_CONTROL_ENTRIES {
        match std::fs::remove_file(root.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if has_retained_control_entries(root)? {
        drop(control_lock_guard);
        drop(daemon_lock_guard);
        drop(command_lock);
        return Ok(false);
    }
    let removed = remove_control_root(root)?;
    drop(control_lock_guard);
    drop(daemon_lock_guard);
    drop(command_lock);
    Ok(removed)
}

/// Remove the now-empty control root.
///
/// The lifecycle locks prevent another Stash process from repopulating the
/// directory, but they cannot prevent an unrelated same-user process from
/// creating a foreign entry after the final inspection. `ENOTEMPTY` therefore
/// means cleanup lost that race, not that daemon shutdown failed. Preserve the
/// directory and its new content; every other error remains actionable.
fn remove_control_root(root: &Path) -> io::Result<bool> {
    match std::fs::remove_dir(root) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
            tracing::warn!(
                "left Stash control directory {} because new content appeared during cleanup",
                root.display()
            );
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

const REMOVABLE_CONTROL_ENTRIES: [&str; 3] = ["control.sock", "control.lock", "daemon.stderr"];
const RETAINED_CONTROL_ENTRIES: [&str; 2] = ["active-home.json", "active-home.lock"];

#[derive(Debug, PartialEq, Eq)]
enum ControlRootContents {
    Missing,
    OwnedOnly,
    Foreign,
}

fn inspect_control_root(root: &Path) -> io::Result<ControlRootContents> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ControlRootContents::Missing);
        }
        Err(error) => return Err(error),
    };
    for entry in entries {
        let name = entry?.file_name();
        if !REMOVABLE_CONTROL_ENTRIES
            .iter()
            .chain(RETAINED_CONTROL_ENTRIES.iter())
            .any(|owned| name == std::ffi::OsStr::new(owned))
        {
            return Ok(ControlRootContents::Foreign);
        }
    }
    Ok(ControlRootContents::OwnedOnly)
}

fn has_retained_control_entries(root: &Path) -> io::Result<bool> {
    for name in RETAINED_CONTROL_ENTRIES {
        match std::fs::symlink_metadata(root.join(name)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn try_exclusive(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn user_home_for_runtime(
    data_root: &Path,
    runtime: bool,
    environment_home: Option<PathBuf>,
) -> io::Result<PathBuf> {
    if runtime {
        return environment_home.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "could not locate the user home directory for Runtime harness configuration",
            )
        });
    }
    Ok(data_root.parent().unwrap_or(data_root).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

    // A home is normalized through the filesystem, so a test asserting on an
    // exact layout has to name a path the platform cannot respell: `/tmp` is a
    // symlink to `/private/tmp` on macOS, and `/users` resolves to `/Users` on a
    // case-insensitive volume. The paths below (`/mnt/...`, `/run/...`) stand for
    // session and local-runtime storage and exist on neither developer platform,
    // so what goes in is what comes out.

    fn test_path(label: &str) -> PathBuf {
        let id = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
        Path::new("/tmp").join(format!("stash-home-{label}-{}-{id}", std::process::id()))
    }

    #[test]
    fn the_home_is_the_dotfile_directory_under_the_user_home() {
        let home = StashHome::under(Some("/mnt/home/alice".into())).unwrap();
        assert_eq!(home.root(), Path::new("/mnt/home/alice/.stash"));
        assert_eq!(
            user_home_for_runtime(home.root(), false, Some("/ignored".into())).unwrap(),
            Path::new("/mnt/home/alice")
        );
    }

    #[test]
    fn a_runtime_data_root_uses_the_process_users_home_for_global_harnesses() {
        assert_eq!(
            user_home_for_runtime(
                Path::new("/mnt/shared/sessions/key/.stash"),
                true,
                Some("/home/runtime".into())
            )
            .unwrap(),
            Path::new("/home/runtime")
        );
    }

    #[test]
    fn missing_user_home_returns_an_actionable_error() {
        let error = StashHome::under(None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_relative_explicit_root_becomes_absolute() {
        let home = StashHome::new("state").unwrap();
        assert_eq!(home.root(), std::env::current_dir().unwrap().join("state"));
    }

    #[test]
    fn equivalent_data_root_spellings_share_a_control_root() {
        let base =
            std::env::temp_dir().join(format!("stash-home-normalization-{}", std::process::id()));
        let direct = StashHome::new(base.join("state")).unwrap();
        let dotted = StashHome::new(base.join(".").join("state")).unwrap();
        let parented = StashHome::new(base.join("unused").join("..").join("state")).unwrap();
        let trailing = StashHome::new(format!("{}/", base.join("state").display())).unwrap();

        assert_eq!(direct.root(), dotted.root());
        assert_eq!(direct.root(), parented.root());
        assert_eq!(direct.root(), trailing.root());
        assert_eq!(direct.control_root(), dotted.control_root());
        assert_eq!(direct.control_root(), parented.control_root());
        assert_eq!(direct.control_root(), trailing.control_root());
    }

    #[test]
    fn socket_is_local_while_cross_environment_locks_use_the_data_root() {
        let home = StashHome::with_control_root("/mnt/session/.stash", "/run/stash").unwrap();
        assert_eq!(home.control_socket(), Path::new("/run/stash/control.sock"));
        assert_eq!(
            home.daemon_lock(),
            Path::new("/mnt/session/.stash/daemon.lock")
        );
        assert_eq!(
            home.command_lock(),
            Path::new("/mnt/session/.stash/command.lock")
        );
        assert_eq!(
            home.daemon_log_dir(),
            Path::new("/mnt/session/.stash/logs/daemon")
        );
    }

    #[test]
    fn preparing_output_folders_leaves_previous_development_files_untouched() {
        let root = test_path("output-layout");
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        home.prepare_data_root().unwrap();
        std::fs::write(home.root().join("daemon.log.1"), b"daemon-old\n").unwrap();
        std::fs::write(home.root().join("daemon.log"), b"daemon\n").unwrap();
        home.prepare_daemon_log_dir().unwrap();

        let mount = home.mount_dir("team");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::set_permissions(&mount, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(mount.join("search.log.1"), b"search-old\n").unwrap();
        std::fs::write(mount.join("search.log"), b"search\n").unwrap();
        std::fs::write(mount.join("metrics.jsonl.1"), b"metrics-old\n").unwrap();
        std::fs::write(mount.join("metrics.jsonl"), b"metrics\n").unwrap();

        home.prepare_mount_search_log_dir("team").unwrap();
        std::fs::create_dir_all(mount.join("metrics")).unwrap();

        assert_eq!(
            std::fs::read(home.root().join("daemon.log.1")).unwrap(),
            b"daemon-old\n"
        );
        assert_eq!(
            std::fs::read(home.root().join("daemon.log")).unwrap(),
            b"daemon\n"
        );
        assert_eq!(
            std::fs::read(mount.join("search.log.1")).unwrap(),
            b"search-old\n"
        );
        assert_eq!(
            std::fs::read(mount.join("search.log")).unwrap(),
            b"search\n"
        );
        assert_eq!(
            std::fs::read(mount.join("metrics.jsonl.1")).unwrap(),
            b"metrics-old\n"
        );
        assert_eq!(
            std::fs::read(mount.join("metrics.jsonl")).unwrap(),
            b"metrics\n"
        );
        assert!(home.daemon_log_dir().is_dir());
        assert!(home.mount_search_log_dir("team").is_dir());
        assert!(home.mount_metrics_file("team").parent().unwrap().is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_lifecycle_command_waits_for_the_one_that_holds_the_lock_and_then_runs() {
        let root = test_path("command-lock-wait");
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        let held = home.take_command_lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });

        let started = Instant::now();
        let second = home.take_command_lock_within(Duration::from_secs(5));

        release.join().unwrap();
        assert!(second.is_ok(), "{:?}", second.err());
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "it waited for the holder"
        );
        drop(second);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_lifecycle_command_fails_when_the_lock_stays_held_past_its_wait() {
        let root = test_path("command-lock-timeout");
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        let _held = home.take_command_lock().unwrap();

        let started = Instant::now();
        let error = home
            .take_command_lock_within(Duration::from_millis(200))
            .unwrap_err();

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the wait has a bound"
        );
        assert!(
            error
                .to_string()
                .contains("another stash lifecycle command is running"),
            "{error}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_local_data_root_gets_the_same_control_root() {
        let first = StashHome::new("/mnt/session-one/.stash").unwrap();
        let second = StashHome::new("/mnt/session-two/.stash").unwrap();
        assert_eq!(first.control_root(), second.control_root());
        assert_eq!(
            first.control_socket(),
            Path::new("/tmp/stash-control/control.sock")
        );
    }

    #[test]
    fn the_default_control_socket_is_the_same_on_every_local_machine() {
        let first = resolve_control_root().unwrap();
        let second = resolve_control_root().unwrap();

        assert_eq!(first, second);
        assert_eq!(
            first.join("control.sock"),
            Path::new("/tmp/stash-control/control.sock")
        );
    }

    #[test]
    fn the_default_control_root_fits_a_unix_socket_address() {
        let root = Path::new(DEFAULT_CONTROL_ROOT);
        assert!(unix_socket_path_fits(
            &root.join("control.sock"),
            unix_socket_path_capacity()
        ));
    }

    #[test]
    fn the_derived_control_root_is_fixed_under_tmp() {
        let root = resolve_control_root().unwrap();

        assert_eq!(root, Path::new(DEFAULT_CONTROL_ROOT));
    }

    #[test]
    fn the_default_control_root_keeps_its_spelling_across_processes() {
        let root = resolve_valid_control_root(Path::new(DEFAULT_CONTROL_ROOT)).unwrap();

        assert_eq!(root, Path::new(DEFAULT_CONTROL_ROOT));
    }

    #[test]
    fn a_control_socket_of_another_data_root_is_rejected() {
        let first = owned_home();
        first.prepare_control_root().unwrap();
        let listener = UnixListener::bind(first.control_socket()).unwrap();

        let other = StashHome::with_control_root(
            first.root().with_extension("other"),
            first.control_root(),
        )
        .unwrap();
        let error = other.verify_control_owner().unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(error.to_string().contains("another data root"), "{error}");
        drop(listener);
        std::fs::remove_dir_all(first.control_root()).unwrap();
    }

    #[test]
    fn an_explicit_control_root_rejects_an_oversized_socket_path() {
        let root = Path::new("/tmp").join("x".repeat(unix_socket_path_capacity()));

        let error = StashHome::with_control_root("/mnt/session/.stash", root).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("control.sock"));
        assert!(error.to_string().contains("too long"));
        assert!(error.to_string().contains(CONTROL_ROOT_ENV));
    }

    #[test]
    fn the_resolved_control_socket_always_fits_a_unix_socket_address() {
        let home = StashHome::new(test_path("socket-capacity")).unwrap();
        let socket = home.control_socket();

        assert!(unix_socket_path_fits(&socket, unix_socket_path_capacity()));
    }

    #[test]
    fn preparing_a_new_private_directory_sets_mode_0700() {
        let path = test_path("private-create");
        prepare_private_directory(&path, "test directory").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn preparing_an_existing_provider_managed_data_root_accepts_reported_mode() {
        let path = test_path("provider-data-root");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = StashHome::with_control_root(&path, test_path("provider-control")).unwrap();

        home.prepare_data_root().unwrap();

        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn existing_durable_output_folders_inherit_the_data_root_policy() {
        let root = test_path("provider-output-folders");
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        home.prepare_data_root().unwrap();
        let mount = home.mount_dir("team");
        let directories = [
            home.root().join("logs"),
            home.daemon_log_dir(),
            mount.clone(),
            mount.join("logs"),
            home.mount_search_log_dir("team"),
            mount.join("metrics"),
            home.usage_analytics_dir(),
        ];
        for directory in &directories {
            std::fs::create_dir_all(directory).unwrap();
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        home.prepare_daemon_log_dir().unwrap();
        home.prepare_mount_search_log_dir("team").unwrap();
        std::fs::create_dir_all(mount.join("metrics")).unwrap();
        home.prepare_usage_analytics_dir().unwrap();

        for directory in directories {
            assert_eq!(
                std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o755,
                "existing provider metadata is not rewritten"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_durable_output_folder_does_not_follow_a_symlink() {
        use std::os::unix::fs::symlink;

        let root = test_path("provider-output-symlink");
        let home = StashHome::with_control_root(root.join("data"), root.join("control")).unwrap();
        home.prepare_data_root().unwrap();
        let target = root.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, home.root().join("logs")).unwrap();

        let error = home.prepare_daemon_log_dir().unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("is not a directory"), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preparing_an_existing_directory_does_not_rewrite_its_mode() {
        let path = test_path("private-existing");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let error = prepare_private_directory(&path, "test directory").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("expected 0o700"));
        assert!(error.to_string().contains("chmod 700"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn everything_a_mount_owns_sits_under_its_own_directory() {
        let home = StashHome::new("/tmp/stash").unwrap();
        let mount = home.mount_dir("team-memory");
        assert!(home.mount_config_file("team-memory").starts_with(&mount));
        assert!(home.mount_bindings_file("team-memory").starts_with(&mount));
    }

    static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

    fn owned_home() -> StashHome {
        let id = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
        let control_root =
            Path::new("/tmp").join(format!("stash-runtime-cleanup-{}-{id}", std::process::id()));
        StashHome::with_control_root(control_root.with_extension("data"), control_root).unwrap()
    }

    #[test]
    fn cleanup_removes_an_idle_owned_control_root() {
        let home = owned_home();
        let parent = home.control_root().parent().unwrap().to_path_buf();
        let retired_prefix = format!(
            ".{}.cleanup-",
            home.control_root().file_name().unwrap().to_string_lossy()
        );
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        File::create(home.command_lock()).unwrap();
        File::create(home.daemon_lock()).unwrap();
        File::create(home.control_socket()).unwrap();

        assert!(home.cleanup_control_root().unwrap());
        assert!(!home.control_root().exists());
        assert!(
            std::fs::read_dir(parent)
                .unwrap()
                .filter_map(Result::ok)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&retired_prefix))
        );
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn cleanup_preserves_a_control_root_with_unknown_files() {
        let home = owned_home();
        std::fs::create_dir_all(home.control_root()).unwrap();
        File::create(home.control_root().join("customer-data")).unwrap();

        assert!(!home.cleanup_control_root().unwrap());
        let entries: Vec<_> = std::fs::read_dir(home.control_root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("customer-data")]);
        std::fs::remove_dir_all(home.control_root()).unwrap();
    }

    #[test]
    fn cleanup_removes_runtime_controls_but_retains_session_discovery() {
        let home = owned_home();
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        File::create(home.command_lock()).unwrap();
        File::create(home.daemon_lock()).unwrap();
        File::create(home.control_socket()).unwrap();
        File::create(home.control_lock()).unwrap();
        File::create(home.control_root().join("active-home.json")).unwrap();
        File::create(home.control_root().join("active-home.lock")).unwrap();

        assert!(!home.cleanup_control_root().unwrap());
        assert!(!home.control_socket().exists());
        assert!(!home.control_lock().exists());
        assert!(home.control_root().join("active-home.json").is_file());
        assert!(home.control_root().join("active-home.lock").is_file());

        std::fs::remove_dir_all(home.control_root()).unwrap();
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn final_remove_preserves_content_created_after_inspection() {
        let home = owned_home();
        std::fs::create_dir_all(home.control_root()).unwrap();
        let foreign = home.control_root().join("arrived-during-cleanup");
        File::create(&foreign).unwrap();

        assert!(
            !remove_control_root(home.control_root()).unwrap(),
            "ENOTEMPTY is a benign lost cleanup race"
        );
        assert!(foreign.is_file(), "foreign content must remain untouched");
        std::fs::remove_dir_all(home.control_root()).unwrap();
    }

    #[test]
    fn cleanup_preserves_a_control_root_while_the_daemon_lock_is_held() {
        let home = owned_home();
        std::fs::create_dir_all(home.root()).unwrap();
        std::fs::create_dir_all(home.control_root()).unwrap();
        File::create(home.command_lock()).unwrap();
        let daemon_lock = File::create(home.daemon_lock()).unwrap();
        daemon_lock.try_lock().unwrap();

        assert!(!home.cleanup_control_root().unwrap());
        assert!(home.control_root().exists());
        drop(daemon_lock);
        std::fs::remove_dir_all(home.control_root()).unwrap();
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    #[test]
    fn a_missing_control_root_is_already_clean() {
        let home = owned_home();
        assert_eq!(
            inspect_control_root(home.control_root()).unwrap(),
            ControlRootContents::Missing
        );
        assert!(home.cleanup_control_root().unwrap());
    }

    #[test]
    fn divergent_control_roots_share_one_data_root_daemon_lock() {
        let first = owned_home();
        let second = StashHome::with_control_root(
            first.root(),
            first.control_root().with_extension("other-control"),
        )
        .unwrap();
        std::fs::create_dir_all(first.root()).unwrap();

        let held = first
            .take_daemon_lock()
            .unwrap()
            .expect("first daemon takes the data-root guard");
        assert!(
            second.take_daemon_lock().unwrap().is_none(),
            "a second control root must not admit another daemon"
        );

        let command = File::create(first.command_lock()).unwrap();
        command.try_lock().unwrap();
        let competing_command = OpenOptions::new()
            .read(true)
            .write(true)
            .open(second.command_lock())
            .unwrap();
        assert!(
            matches!(
                competing_command.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ),
            "lifecycle commands must also serialize across control roots"
        );

        drop(held);
        drop(command);
        std::fs::remove_dir_all(first.root()).unwrap();
    }

    /// A second data root whose control root is the one of `first`.
    fn sharing_the_control_root_of(first: &StashHome) -> StashHome {
        StashHome::with_control_root(
            first.root().with_extension("other-data"),
            first.control_root(),
        )
        .unwrap()
    }

    #[test]
    fn two_data_roots_on_one_control_root_cannot_both_take_its_lock() {
        let first = owned_home();
        let second = sharing_the_control_root_of(&first);
        std::fs::create_dir_all(first.control_root()).unwrap();

        let held = first
            .take_control_lock()
            .unwrap()
            .expect("the first daemon takes the control lock");

        assert!(
            second.take_control_lock().unwrap().is_none(),
            "a daemon of a second data root must not serve the same control root"
        );
        drop(held);
        std::fs::remove_dir_all(first.control_root()).unwrap();
    }

    #[test]
    fn cleanup_preserves_a_control_root_whose_lock_the_daemon_of_another_data_root_holds() {
        let first = owned_home();
        let second = sharing_the_control_root_of(&first);
        for home in [&first, &second] {
            std::fs::create_dir_all(home.root()).unwrap();
            File::create(home.command_lock()).unwrap();
            File::create(home.daemon_lock()).unwrap();
        }
        std::fs::create_dir_all(first.control_root()).unwrap();
        let held = first.take_control_lock().unwrap().unwrap();
        File::create(first.control_socket()).unwrap();

        assert!(!second.cleanup_control_root().unwrap());
        assert!(
            first.control_socket().exists(),
            "the socket of the first daemon stays"
        );

        drop(held);
        assert!(second.cleanup_control_root().unwrap());
        assert!(!first.control_root().exists());
        std::fs::remove_dir_all(first.root()).unwrap();
        std::fs::remove_dir_all(second.root()).unwrap();
    }

    #[test]
    fn the_daemon_records_its_pid_once_at_the_data_root() {
        let home = owned_home();
        home.prepare_data_root().unwrap();

        home.record_pid();

        assert_eq!(home.daemon_pid(), home.root().join("daemon.pid"));
        assert_eq!(
            std::fs::read_to_string(home.daemon_pid()).unwrap(),
            std::process::id().to_string()
        );
        std::fs::remove_dir_all(home.root()).unwrap();
    }

    /// A daemon home whose control root is not the one that `StashHome::new`
    /// derives for its data root.
    fn daemon_with_recorded_root() -> StashHome {
        let daemon = owned_home();
        daemon.prepare_data_root().unwrap();
        assert_ne!(
            StashHome::new(daemon.root()).unwrap().control_root(),
            daemon.control_root()
        );
        daemon.record_control_root();
        daemon
    }

    #[test]
    fn a_client_uses_the_recorded_control_root_while_its_socket_answers() {
        let daemon = daemon_with_recorded_root();
        let lock = daemon.take_daemon_lock().unwrap().unwrap();
        daemon.prepare_control_root().unwrap();
        let listener = UnixListener::bind(daemon.control_socket()).unwrap();

        let client = StashHome::new(daemon.root()).unwrap();

        assert_eq!(client.control_root(), daemon.control_root());
        drop((listener, lock));
        std::fs::remove_dir_all(daemon.control_root()).unwrap();
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }

    #[test]
    fn a_record_whose_socket_answers_for_another_data_root_is_ignored() {
        let daemon = daemon_with_recorded_root();
        daemon.prepare_control_root().unwrap();
        let listener = UnixListener::bind(daemon.control_socket()).unwrap();

        let client = StashHome::new(daemon.root()).unwrap();

        assert_ne!(client.control_root(), daemon.control_root());
        assert!(!client.daemon_is_running().unwrap());
        drop(listener);
        std::fs::remove_dir_all(daemon.control_root()).unwrap();
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }

    #[test]
    fn a_client_keeps_the_recorded_control_root_while_the_daemon_lock_is_held() {
        let daemon = daemon_with_recorded_root();
        let lock = daemon.take_daemon_lock().unwrap().unwrap();

        let client = StashHome::new(daemon.root()).unwrap();

        assert_eq!(client.control_root(), daemon.control_root());
        assert!(client.daemon_is_running().unwrap());
        drop(lock);
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }

    #[test]
    fn the_control_root_lock_keeps_an_exclusive_lock_out() {
        let home = owned_home();
        home.prepare_control_root().unwrap();

        let held = home.lock_control_root_directory().unwrap();

        let other = File::open(home.control_root()).unwrap();
        assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(other.try_lock().is_ok());
        std::fs::remove_dir_all(home.control_root()).unwrap();
    }

    #[test]
    fn a_record_that_a_daemon_left_when_it_died_is_ignored() {
        let daemon = daemon_with_recorded_root();

        let client = StashHome::new(daemon.root()).unwrap();

        assert_ne!(client.control_root(), daemon.control_root());
        assert!(!client.daemon_is_running().unwrap());
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }

    #[test]
    fn a_recorded_control_root_must_be_absolute_and_fit_a_socket_address() {
        let relative = parse_recorded_control_root(b"r").unwrap_err();
        assert_eq!(relative.kind(), io::ErrorKind::InvalidData, "{relative}");

        let long = format!("/tmp/{}", "x".repeat(200));
        let too_long = parse_recorded_control_root(long.as_bytes()).unwrap_err();
        assert_eq!(too_long.kind(), io::ErrorKind::InvalidInput, "{too_long}");

        assert_eq!(
            parse_recorded_control_root(b"/mnt/run/stash").unwrap(),
            Path::new("/mnt/run/stash")
        );
    }

    #[test]
    fn a_client_derives_the_control_root_when_the_record_is_not_valid() {
        let daemon = daemon_with_recorded_root();
        std::fs::write(daemon.daemon_control(), format!("/tmp/{}", "x".repeat(200))).unwrap();
        let lock = daemon.take_daemon_lock().unwrap().unwrap();

        let client = StashHome::new(daemon.root()).unwrap();

        assert_eq!(client.control_root(), resolve_control_root().unwrap());
        drop(lock);
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }

    #[test]
    fn the_daemon_forgets_its_control_root_record() {
        let daemon = daemon_with_recorded_root();
        assert_eq!(
            std::fs::read(daemon.daemon_control()).unwrap(),
            daemon.control_root().as_os_str().as_bytes()
        );

        daemon.forget_control_root();
        daemon.forget_control_root();

        assert!(!daemon.daemon_control().exists());
        std::fs::remove_dir_all(daemon.root()).unwrap();
    }
}
