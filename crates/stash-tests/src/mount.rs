use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::agent::Harness;
use crate::provision::GATEWAY_PROTOCOL_VERSION;
use crate::{Output, fixture, mock_gateway, stash_command};

const BEARER_VARIABLE: &str = "STASH_TEST_GATEWAY_TOKEN";

static MOUNTS: AtomicUsize = AtomicUsize::new(0);

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_TIMEOUT: Duration = Duration::from_secs(90);

pub const SOURCE: &str = "memory";

/// The folder that each memory source shows below, the path of its kind.
pub const MEMORY: &str = "agentcore-memory";

const MISSING_MEMORY_ID: &str = "stash_absent-0000000000";

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .expect("the process exit had neither a code nor a signal")
}

pub fn read_daily_logs(directory: &Path) -> std::io::Result<String> {
    let mut paths: Vec<_> = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "log"))
        .collect();
    paths.sort();
    let mut text = String::new();
    for path in paths {
        text.push_str(&fs::read_to_string(path)?);
    }
    Ok(text)
}

pub struct Source {
    name: &'static str,
    arn: String,
    namespaces: Vec<String>,
    prefetch: Vec<String>,
    writable: bool,
    actor: Option<String>,
    /// The namespace that keeps a copy of each new note.
    notes: Option<String>,
    refresh_interval_seconds: Option<u64>,
    expiry_interval_seconds: Option<u64>,
    gateway: Option<(String, String)>,
    connector: Option<String>,
    /// The URL of an `mcp` source, which has no ARN and no target.
    mcp: Option<String>,
    /// The program and arguments of a local `mcp` source.
    stdio: Option<(String, Vec<String>)>,
    /// The `env` of a local `mcp` source: each variable, and its value as
    /// TOML.
    env: Vec<(String, String)>,
    bearer: bool,
    /// A file that holds the bearer token, which Stash reads on each request.
    bearer_file: Option<PathBuf>,
    signed: bool,
    /// More `key = value` lines of a `gateway.<connector>` source.
    keys: String,
    /// The keys of a `plugin` source, as TOML lines.
    plugin: Option<String>,
}

impl Source {
    pub fn new(name: &'static str, arn: &str) -> Source {
        Source {
            name,
            arn: arn.to_string(),
            namespaces: Vec::new(),
            prefetch: Vec::new(),
            writable: false,
            actor: None,
            notes: None,
            refresh_interval_seconds: None,
            expiry_interval_seconds: None,
            gateway: None,
            connector: None,
            mcp: None,
            stdio: None,
            env: Vec::new(),
            bearer: false,
            bearer_file: None,
            signed: false,
            keys: String::new(),
            plugin: None,
        }
    }

    /// An `mcp` source on the server at `url`, which mounts at `mcp/<name>/`.
    /// It signs nothing, unless `bearer` or `signed`.
    pub fn mcp(name: &'static str, url: &str) -> Source {
        Source {
            mcp: Some(url.to_string()),
            ..Source::new(name, "")
        }
    }

    /// An `mcp` source on a local server that Stash runs as `program`
    /// with `args`, which mounts at `mcp/<name>/`.
    pub fn mcp_command(name: &'static str, program: &str, args: &[&str]) -> Source {
        Source {
            stdio: Some((
                program.to_string(),
                args.iter().map(|arg| arg.to_string()).collect(),
            )),
            ..Source::new(name, "")
        }
    }

    /// A `plugin` source with `keys`, TOML lines such as `plugin = "notes"`,
    /// which mounts at `plugin/<name>/`.
    pub fn plugin(name: &'static str, keys: &str) -> Source {
        Source {
            plugin: Some(keys.to_string()),
            ..Source::new(name, "")
        }
    }

    /// Give the server of a local `mcp` source the variable `name`, whose
    /// value is `value` as TOML, for example `{ from_env = "TOKEN" }`.
    pub fn env(mut self, name: &str, value: &str) -> Source {
        debug_assert!(self.stdio.is_some(), "only a local mcp source has an env");
        self.env.push((name.to_string(), value.to_string()));
        self
    }

    /// Sign each request with SigV4 and the default credential chain, as a
    /// real gateway expects. For an `mcp` source.
    pub fn signed(mut self) -> Source {
        self.signed = true;
        self
    }

    /// A `gateway.<connector>` source, which mounts at `gateway/<connector>/<name>/`. Its
    /// tools come from the gateway at mount time, so it has no memory ARN.
    pub fn gateway(name: &'static str, connector: &str, gateway_url: &str, target: &str) -> Source {
        Source {
            connector: Some(connector.to_string()),
            ..Source::new(name, "").through(gateway_url, target)
        }
    }

    /// Add the string `key = value` to a `gateway.<connector>` source, for a key of its kind.
    pub fn key(mut self, key: &str, value: &str) -> Source {
        debug_assert!(
            self.connector.is_some(),
            "only a gateway.<connector> source renders its keys"
        );
        self.keys.push_str(&format!("{key} = {value:?}\n"));
        self
    }

    pub fn broken(name: &'static str, arn: &str) -> Source {
        let (prefix, _) = arn.rsplit_once('/').expect("an arn with a resource id");
        Source::new(name, &format!("{prefix}/{MISSING_MEMORY_ID}"))
    }

    pub fn hydrating(mut self, namespace: &str) -> Source {
        let scope = format!("{namespace}*");
        self.namespaces.push(format!("  {scope:?},\n"));
        self.prefetch.push(format!("  {{ from = {scope:?} }},\n"));
        self
    }

    /// Warm `namespace` at mount time with a semantic `query`, as a configured
    /// prefetch query does. The namespace must already be in the source, for
    /// example through `hydrating`.
    pub fn prefetching(mut self, namespace: &str, query: &str) -> Source {
        let scope = format!("{namespace}*");
        self.prefetch
            .push(format!("  {{ from = {scope:?}, query = {query:?} }},\n"));
        self
    }

    pub fn hydrating_at_most(mut self, namespace: &str, records: usize) -> Source {
        let scope = format!("{namespace}*");
        self.namespaces.push(format!("  {scope:?},\n"));
        if records > 0 {
            self.prefetch
                .push(format!("  {{ from = {scope:?}, limit = {records} }},\n"));
        }
        self
    }

    pub fn writable(mut self) -> Source {
        self.writable = true;
        self
    }

    /// Set the write-back actor, rendered as the source's `actor`.
    pub fn with_actor(mut self, actor: &str) -> Source {
        self.actor = Some(actor.to_string());
        self
    }

    /// Send a copy of each new note to `namespace`, rendered as `write.notes`.
    pub fn taking_notes(mut self, namespace: &str) -> Source {
        self.notes = Some(namespace.to_string());
        self
    }

    pub fn refresh_interval(mut self, seconds: u64) -> Source {
        self.refresh_interval_seconds = Some(seconds);
        self
    }

    /// Remove each file of the source from the mount `seconds` after its last
    /// write or read, rendered as `expiry_interval_seconds`.
    pub fn expiry_interval(mut self, seconds: u64) -> Source {
        self.expiry_interval_seconds = Some(seconds);
        self
    }

    /// Reach the gateway with the bearer token that every mount's daemon holds,
    /// as a `MockGateway` expects, instead of SigV4. For a gateway source, and
    /// for a memory source that goes `through` a gateway.
    pub fn bearer(mut self) -> Source {
        self.bearer = true;
        self
    }

    /// Send the bearer token that `file` holds, as `auth = { bearer = { file } }`.
    pub fn bearer_file(mut self, file: &Path) -> Source {
        self.bearer_file = Some(file.to_path_buf());
        self
    }

    pub fn through(mut self, endpoint: &str, target: &str) -> Source {
        self.gateway = Some((endpoint.to_string(), target.to_string()));
        self
    }

    fn auth(&self) -> String {
        if let Some(file) = &self.bearer_file {
            format!(
                "auth = {{ bearer = {{ file = {:?} }} }}\n",
                file.display().to_string()
            )
        } else if self.bearer {
            format!("auth = {{ bearer = {{ env = {BEARER_VARIABLE:?} }} }}\n")
        } else if self.signed {
            "auth = { sigv4 = {} }\n".to_string()
        } else {
            String::new()
        }
    }

    /// The `auth` of a memory or Gateway source: [`Self::auth`], or SigV4 with
    /// the default chain, as a real Gateway and the Memory API expect.
    fn signed_auth(&self) -> String {
        match self.auth() {
            auth if auth.is_empty() => "auth = { sigv4 = {} }\n".to_string(),
            auth => auth,
        }
    }

    /// The source's table, `[sources.<name>]` with its `kind`.
    fn render(&self) -> String {
        if let Some(keys) = &self.plugin {
            return format!("\n[sources.{}]\nkind = \"plugin\"\n{keys}\n", self.name);
        }
        if let Some((program, args)) = &self.stdio {
            let env = if self.env.is_empty() {
                String::new()
            } else {
                let pairs: Vec<String> = self
                    .env
                    .iter()
                    .map(|(name, value)| format!("{name} = {value}"))
                    .collect();
                format!("env = {{ {} }}\n", pairs.join(", "))
            };
            return format!(
                "\n[sources.{}]\nkind = \"mcp\"\ncommand = {program:?}\nargs = {args:?}\n{env}",
                self.name,
            );
        }
        if let Some(url) = &self.mcp {
            return format!(
                "\n[sources.{}]\nkind = \"mcp\"\nurl = {url:?}\n{}",
                self.name,
                self.auth(),
            );
        }
        if let (Some(connector), Some((gateway_url, target))) = (&self.connector, &self.gateway) {
            return format!(
                "\n[sources.{}]\n\
                 kind = \"gateway.{connector}\"\n\
                 gateway_url = {gateway_url:?}\n\
                 target = {target:?}\n\
                 protocol_version = {GATEWAY_PROTOCOL_VERSION:?}\n\
                 {}{}",
                self.name,
                self.keys,
                self.signed_auth(),
            );
        }
        let refresh_interval = match self.refresh_interval_seconds {
            None => String::new(),
            Some(seconds) => format!("refresh_interval_seconds = {seconds}\n"),
        };
        let expiry_interval = match self.expiry_interval_seconds {
            None => String::new(),
            Some(seconds) => format!("expiry_interval_seconds = {seconds}\n"),
        };
        // Omit the key entirely when there are no namespaces: an empty
        // `namespaces = []` is a validation error, while an absent key defaults to
        // the whole memory (`/*`). A source built without `.hydrating(...)` —
        // `broken()`, a bare `new()` — means "expose everything", not "expose
        // nothing", so it must not render an empty array.
        let namespaces = if self.namespaces.is_empty() {
            String::new()
        } else {
            format!("namespaces = [\n{}]\n", self.namespaces.concat())
        };
        let prefetch = if self.prefetch.is_empty() {
            String::new()
        } else {
            format!("prefetch = [\n{}]\n", self.prefetch.concat())
        };
        let trajectory = self
            .actor
            .iter()
            .map(|actor| format!("write.trajectory.actor = {actor:?}\n"));
        let notes = self
            .notes
            .iter()
            .map(|notes| format!("write.notes.namespace = {notes:?}\n"));
        let write: String = trajectory.chain(notes).collect();
        let gateway = match &self.gateway {
            None => "auth = { sigv4 = {} }\n".to_string(),
            Some((gateway_url, target)) => format!(
                "endpoint = \"{}/{target}\"\n{}",
                gateway_url.trim_end_matches('/'),
                self.signed_auth()
            ),
        };
        format!(
            "\n[sources.{}]\nkind = \"agentcore-memory\"\n\
             arn = {:?}\n\
             {write}\
             {refresh_interval}\
             {expiry_interval}\
             {namespaces}\
             {prefetch}\
             {gateway}",
            self.name, self.arn,
        )
    }
}

/// A new directory that no earlier run used.
///
/// A process id comes back after a reboot or a wrap, so a name made only from
/// the process id and a counter can collide with an earlier run. The start time
/// makes every data and control root new.
pub fn scratch_dir() -> PathBuf {
    static RUN: LazyLock<String> = LazyLock::new(|| {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after 1970");
        format!("{}-{:x}", std::process::id(), started.as_nanos())
    });
    let seq = MOUNTS.fetch_add(1, Ordering::Relaxed);
    let root = Path::new("/tmp").join(format!("stash-e2e-{}-{seq}", *RUN));
    fs::create_dir(&root).expect("create a new scratch dir");
    root
}

pub struct Mount {
    child: Child,
    name: String,
    root: PathBuf,
    mount_point: PathBuf,
    config: PathBuf,
    log: PathBuf,
    project: PathBuf,
    settings: PathBuf,
    state: PathBuf,
    control: PathBuf,
    /// The value of `STASH_TEST_GATEWAY_TOKEN` in this mount's daemon.
    bearer_token: String,
    /// The `HOME` of this mount's daemon, when a test gives it one.
    home: Option<PathBuf>,
    /// The harness that `attach` installs for.
    harness: Harness,
}

fn reader(arn: &str) -> Source {
    Source::new(SOURCE, arn).hydrating(fixture::ACTOR)
}

pub struct MountBuilder {
    sources: Vec<Source>,
    harness: Harness,
    actor: Option<String>,
    cache_max_bytes: Option<usize>,
    extraction: bool,
    at: Option<PathBuf>,
    state: Option<PathBuf>,
    control: Option<PathBuf>,
    bearer_token: Option<String>,
    home: Option<PathBuf>,
    /// The `harnesses` of the config, when a test names them.
    harnesses: Option<Vec<String>>,
    /// The keys of the `[telemetry.export]` table, as TOML lines.
    telemetry: Option<String>,
}

impl MountBuilder {
    pub fn source(mut self, source: Source) -> MountBuilder {
        self.sources.push(source);
        self
    }

    /// The harness that `attach` installs for: Claude Code unless a test names
    /// another one.
    pub fn harness(mut self, harness: Harness) -> MountBuilder {
        self.harness = harness;
        self
    }

    /// Set the write-back actor for this mount, as the `actor` of its writable
    /// source.
    pub fn actor(mut self, actor: &str) -> MountBuilder {
        self.actor = Some(actor.to_string());
        self
    }

    pub fn cache_max_bytes(mut self, bytes: usize) -> MountBuilder {
        self.cache_max_bytes = Some(bytes);
        self
    }

    /// Turn the note requests on for the mount, so that the capture hook asks
    /// for a note when one is due.
    pub fn extraction(mut self) -> MountBuilder {
        self.extraction = true;
        self
    }

    pub fn at(mut self, mount_point: &Path) -> MountBuilder {
        self.at = Some(mount_point.to_path_buf());
        self
    }

    /// Create this mount in the data root of `other`, so one daemon serves
    /// both mounts and a workspace can move from one to the other.
    pub fn beside(mut self, other: &Mount) -> MountBuilder {
        self.state = Some(other.state.clone());
        self.control = Some(other.control.clone());
        self
    }

    /// Give the daemon `token` as the bearer token that a `Source::bearer`
    /// source sends, instead of the token of `MockGateway`. For a real server
    /// that checks it.
    pub fn bearer_token(mut self, token: &str) -> MountBuilder {
        self.bearer_token = Some(token.to_string());
        self
    }

    /// Name `harnesses` in the config instead of the harness of
    /// [`Self::harness`], for a harness that runs no agent in the tests, such
    /// as `kiro`.
    pub fn harnesses(mut self, harnesses: &[&str]) -> MountBuilder {
        self.harnesses = Some(harnesses.iter().map(|name| name.to_string()).collect());
        self
    }

    /// Send the telemetry of the mount to a collector: `keys` are the lines
    /// of its `[telemetry.export]` table, such as `endpoint = "…"`.
    pub fn telemetry(mut self, keys: &str) -> MountBuilder {
        self.telemetry = Some(keys.to_string());
        self
    }

    /// Start the daemon with `home` as its `HOME`, where a harness such as
    /// Kiro keeps its sessions.
    pub fn home(mut self, home: &Path) -> MountBuilder {
        self.home = Some(home.to_path_buf());
        self
    }

    pub fn start(mut self) -> Mount {
        if let Some(actor) = self.actor.take() {
            for source in &mut self.sources {
                if source.writable {
                    source.actor = Some(actor.clone());
                }
            }
        }
        let context = self.render_top();
        Mount::spawn(&self, &context)
    }

    /// The top-level keys that the builder sets: the harness, the extraction,
    /// and the cache.
    fn render_top(&self) -> String {
        let extraction = if self.extraction {
            "extraction = { enabled = true }\n"
        } else {
            ""
        };
        let cache = match self.cache_max_bytes {
            None => String::new(),
            Some(bytes) => format!("cache_max_bytes = {bytes}\n"),
        };
        let harnesses = match &self.harnesses {
            Some(names) => format!("{names:?}"),
            None => format!("[{:?}]", self.harness.name()),
        };
        // A table goes after the top-level keys, and the source tables after it.
        let telemetry = match &self.telemetry {
            None => String::new(),
            Some(keys) => format!("\n[telemetry.export]\n{keys}\n"),
        };
        format!("harnesses = {harnesses}\n{extraction}{cache}{telemetry}")
    }
}

fn spawn_child(
    name: &str,
    config: &Path,
    state: &Path,
    control: &Path,
    log: &Path,
    bearer_token: &str,
    home: Option<&Path>,
) -> Child {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("open mount log");

    let mut command = stash_command();
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command
        .args(["create", name, "--config"])
        .arg(config)
        // The daemon resolves its home from STASH_DATA_ROOT, and uses it as the
        // root directly, so point it at the per-mount scratch root to keep the
        // test isolated from ~/.stash.
        .env("STASH_DATA_ROOT", state.join("agentcore-memory"))
        // The daemon inherits this, and a `Source::bearer` source reads it.
        .env(BEARER_VARIABLE, bearer_token)
        .env("STASH_CONTROL_ROOT", control)
        .stdout(Stdio::from(out.try_clone().expect("clone log handle")))
        .stderr(Stdio::from(out))
        .spawn()
        .expect("spawn stash create")
}

fn start_daemon(state: &Path, control: &Path, log: &Path, bearer_token: &str, home: Option<&Path>) {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("open mount log");

    let mut command = stash_command();
    if let Some(home) = home {
        command.env("HOME", home);
    }
    let status = command
        .args(["daemon", "start"])
        .env("STASH_DATA_ROOT", state.join("agentcore-memory"))
        .env(BEARER_VARIABLE, bearer_token)
        .env("STASH_CONTROL_ROOT", control)
        .stdout(Stdio::from(out.try_clone().expect("clone log handle")))
        .stderr(Stdio::from(out))
        .status()
        .expect("run stash daemon start");
    assert!(status.success(), "stash daemon start exited with {status}");
}

impl Mount {
    pub fn builder() -> MountBuilder {
        MountBuilder {
            sources: Vec::new(),
            harness: Harness::Claude,
            actor: None,
            cache_max_bytes: None,
            extraction: false,
            at: None,
            state: None,
            control: None,
            bearer_token: None,
            home: None,
            harnesses: None,
            telemetry: None,
        }
    }

    pub fn start(arn: &str) -> Mount {
        Mount::builder().source(reader(arn)).start()
    }

    pub fn start_at(arn: &str, mount_point: &Path) -> Mount {
        Mount::builder().source(reader(arn)).at(mount_point).start()
    }

    /// Writes the config of `builder`, with the top-level keys `context`, and
    /// starts `stash create` on it.
    fn spawn(builder: &MountBuilder, context: &str) -> Mount {
        let sources = &builder.sources;
        let at = builder.at.as_deref();
        let state = builder.state.as_deref();
        let control = builder.control.as_deref();
        let bearer_token = builder
            .bearer_token
            .as_deref()
            .unwrap_or(mock_gateway::TOKEN);
        let home = builder.home.as_deref();
        let harness = builder.harness;
        let root = scratch_dir();
        let project = root.join("project");
        let config = root.join("config.toml");
        let state = state.map_or_else(|| root.join("state"), Path::to_path_buf);
        let control = control.map_or_else(|| root.join("control"), Path::to_path_buf);
        let settings = project.join(".claude/settings.local.json");
        let log = root.join("mount.log");

        let mount_point = match at {
            Some(path) => path.to_path_buf(),
            None => {
                let path = root.join("mnt");
                fs::create_dir_all(&path).expect("create mount point");
                path
            }
        };

        fs::create_dir_all(&project).expect("create project dir");
        fs::create_dir_all(&state).expect("create state dir");

        fs::write(
            &config,
            // The top-level keys come before the source tables, because a key
            // after them would belong to the last source.
            format!(
                "version = 1\n\
                 mount_point = {:?}\n\
                 {}\
                 {}",
                mount_point.to_string_lossy(),
                context,
                sources.iter().map(Source::render).collect::<String>(),
            ),
        )
        .expect("write config");

        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("stash-e2e")
            .to_string();
        let child = spawn_child(&name, &config, &state, &control, &log, bearer_token, home);

        Mount {
            child,
            name,
            root,
            mount_point,
            config,
            log,
            project,
            settings,
            state,
            control,
            bearer_token: bearer_token.to_string(),
            home: home.map(Path::to_path_buf),
            harness,
        }
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    /// `STASH_DATA_ROOT` of every process of this mount.
    pub fn data_root(&self) -> PathBuf {
        self.state.join("agentcore-memory")
    }

    /// `mounts/<name>/` under the data root: the config, the lock, and the
    /// sync queue of this mount.
    pub fn mount_dir(&self) -> PathBuf {
        self.data_root().join("mounts").join(&self.name)
    }

    pub fn control_root(&self) -> &Path {
        &self.control
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn config(&self) -> &Path {
        &self.config
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    pub fn settings(&self) -> &Path {
        &self.settings
    }

    /// Run `stash attach` on the project of this mount, with `extra` arguments,
    /// and check that it installed the harness: its steering names the mount
    /// point, and its hook file exists. Returns the steering.
    pub fn attach(&self, extra: &[&str]) -> String {
        let project = self.project.to_string_lossy().into_owned();
        let mut args = vec!["attach", self.name.as_str(), project.as_str()];
        args.extend_from_slice(extra);
        let out = self.cli_bare(&args);
        assert_eq!(out.code, 0, "stash attach failed:\n{}", out.text);

        let path = self.project.join(self.harness.steering_file());
        let steering = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}\n{}", path.display(), out.text));
        let mount_point = self.mount_point.display().to_string();
        assert!(
            steering.contains(&mount_point),
            "the steering in {} should name {mount_point}, got:\n{steering}",
            path.display()
        );
        let hooks = self.project.join(self.harness.hook_file());
        assert!(
            hooks.is_file(),
            "attach should have written the hooks to {}\n{}",
            hooks.display(),
            out.text
        );
        steering
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn source_dir(&self) -> PathBuf {
        self.source_dir_in(SOURCE)
    }

    /// Where the memory source named `source` mounts.
    pub fn source_dir_in(&self, source: &str) -> PathBuf {
        self.mount_point.join(MEMORY).join(source)
    }

    /// Where the `gateway.<connector>` source named `name` mounts.
    pub fn gateway_dir(&self, connector: &str, name: &str) -> PathBuf {
        self.mount_point.join("gateway").join(connector).join(name)
    }

    pub fn namespace_dir(&self, namespace: &str) -> PathBuf {
        self.namespace_dir_in(SOURCE, namespace)
    }

    pub fn namespace_dir_in(&self, source: &str, namespace: &str) -> PathBuf {
        self.source_dir_in(source).join(namespace.trim_matches('/'))
    }

    /// Everything the mount logged, from both processes.
    ///
    /// `stash mount` only logs the handoff; the mount is built, hydrated and
    /// served in the daemon, which logs to its own file under the state root. A
    /// test (or a failure message) that reads only the client's output sees
    /// almost nothing, so both are concatenated here.
    pub fn log(&self) -> String {
        let client = fs::read_to_string(&self.log).unwrap_or_default();
        match read_daily_logs(&self.daemon_log_dir()) {
            Ok(daemon) if !daemon.is_empty() => {
                // The client's last line may not be terminated, and this string
                // is what failure messages print.
                let break_ = if client.ends_with('\n') { "" } else { "\n" };
                format!("{client}{break_}--- daemon log ---\n{daemon}")
            }
            _ => client,
        }
    }

    /// The daemon's daily logs under the per-mount data-root.
    fn daemon_log_dir(&self) -> PathBuf {
        self.state.join("agentcore-memory").join("logs/daemon")
    }

    pub fn await_path(&mut self, what: &Path, ready: impl Fn(&Path) -> bool) {
        let deadline = Instant::now() + READY_TIMEOUT;

        while !ready(what) {
            // `stash mount` hands the mount off to the daemon and exits 0 —
            // the export runs there, in another process, so a clean exit means
            // the request was accepted, not that serving stopped. Only a failing
            // exit is fatal to the wait.
            if let Ok(Some(status)) = self.child.try_wait()
                && !status.success()
            {
                panic!(
                    "stash mount exited with {status} before {} was ready\n--- mount log ---\n{}",
                    what.display(),
                    self.log()
                );
            }
            assert!(
                Instant::now() < deadline,
                "{} was not ready after {}s\n--- mount log ---\n{}",
                what.display(),
                READY_TIMEOUT.as_secs(),
                self.log()
            );
            sleep(Duration::from_millis(500));
        }
    }

    pub fn await_ready(&mut self, what: &Path, ready: impl Fn(&Path) -> bool) {
        self.await_path(what, ready);
        self.await_state("ready");
    }

    pub fn files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        walk(&self.mount_point, &mut found);
        found.sort();
        found
    }

    pub fn wait_for_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + EXIT_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the mount") {
                return Some(exit_code(status));
            }
            if Instant::now() >= deadline {
                return None;
            }
            sleep(Duration::from_millis(200));
        }
    }

    pub fn unmount(&mut self) -> Output {
        let out = self.cli_bare(&["delete", &self.name, "--yes", "--remove-data"]);
        assert!(
            self.wait_for_exit().is_some(),
            "the mount did not exit after `stash delete`\n--- delete ---\n{}\n--- mount log ---\n{}",
            out.text,
            self.log()
        );
        out
    }

    pub fn status(&self) -> Output {
        self.cli_bare(&["status", &self.name])
    }

    pub fn cli(&self, args: &[&str]) -> Output {
        self.run_cli(args, true)
    }

    /// The CLI without `--config`, for the subcommands that take no arguments
    /// (`stop`, `ls`) and would reject it.
    pub fn cli_bare(&self, args: &[&str]) -> Output {
        self.run_cli(args, false)
    }

    /// Runs `stash tool call NAME SOURCE/TOOL --input-file FILE` with `input` in
    /// FILE, asserts that it exits 0, and returns what it printed, the folder of
    /// the result (the line of the output that ends in `/`, or else the newest
    /// call folder of the mount), and that folder's
    /// `call_metadata.json`. A file, not `--input`, because Linux refuses one
    /// argument over 128 KiB, and a test can send a larger input.
    pub fn tool_call(
        &self,
        source: &str,
        tool: &str,
        input: &serde_json::Value,
    ) -> (Output, PathBuf, serde_json::Value) {
        let dir = scratch_dir();
        fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        let file = dir.join("input.json");
        fs::write(&file, input.to_string())
            .unwrap_or_else(|e| panic!("write {}: {e}", file.display()));
        let out = self.cli_bare(&[
            "tool",
            "call",
            &self.name,
            &format!("{source}/{tool}"),
            "--input-file",
            &file.to_string_lossy(),
        ]);
        assert_eq!(out.code, 0, "{source}/{tool}: {}", out.text);
        // The folder line, when it prints, is the first line.
        let folder = out
            .text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("  "))
            .and_then(|line| line.strip_suffix('/'))
            .map(PathBuf::from)
            .or_else(|| self.newest_call_folder())
            .unwrap_or_else(|| panic!("no result folder in:\n{}", out.text));
        let meta = fs::read(folder.join("call_metadata.json"))
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
            .unwrap_or_else(|e| panic!("read {}/call_metadata.json: {e}", folder.display()));
        (out, folder, meta)
    }

    /// The folder of the newest tool call in the mount point: the folder of a
    /// `call_metadata.json`, with the latest time stamp in its name. A whole
    /// answer prints no folder, so a test finds it here.
    pub fn newest_call_folder(&self) -> Option<PathBuf> {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path
                    .file_name()
                    .is_some_and(|name| name == "call_metadata.json")
                {
                    found.extend(path.parent().map(Path::to_path_buf));
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.mount_point, &mut found);
        found
            .into_iter()
            .max_by_key(|dir| dir.file_name().map(|name| name.to_os_string()))
    }

    /// The CLI with `input` on its stdin, until it exits. Stdout and stderr
    /// stay apart, for a command whose stdout is a protocol (`mcp`). A command
    /// that does not exit within [`EXIT_TIMEOUT`] fails the test, so a server
    /// that ignores the end of its stdin cannot hang the suite. With `session`,
    /// the CLI runs as a command of the agent of that harness session.
    pub fn cli_with_input(
        &self,
        args: &[&str],
        input: &[u8],
        session: Option<(stash_sync::Harness, &str)>,
    ) -> std::process::Output {
        use std::io::Write;
        let mut command = stash_command();
        // A note must not get the session of a harness that runs the suite.
        for variable in stash_sync::Harness::session_variables() {
            command.env_remove(variable);
        }
        if let Some((harness, id)) = session {
            command.env(harness.session_variable(), id);
        }
        let mut child = command
            .args(args)
            .env("STASH_DATA_ROOT", self.state.join("agentcore-memory"))
            .env("STASH_CONTROL_ROOT", &self.control)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("could not execute stash {args:?}: {e}"));
        let mut stdin = child.stdin.take().expect("a piped stdin");
        stdin.write_all(input).expect("write stdin");
        drop(stdin);
        let pid = child.id();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(child.wait_with_output());
        });
        match received.recv_timeout(EXIT_TIMEOUT) {
            Ok(out) => out.unwrap_or_else(|e| panic!("stash {args:?} did not end: {e}")),
            Err(_) => {
                let _ = Command::new("kill").arg(pid.to_string()).status();
                panic!(
                    "stash {args:?} did not exit within {EXIT_TIMEOUT:?} after its stdin closed"
                );
            }
        }
    }

    /// [`cli_bare`](Self::cli_bare) with `env` set too, such as a `PATH` that
    /// holds a fake program.
    pub fn cli_bare_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.run_cli_env(args, false, env)
    }

    fn run_cli(&self, args: &[&str], with_config: bool) -> Output {
        self.run_cli_env(args, with_config, &[])
    }

    fn run_cli_env(&self, args: &[&str], with_config: bool, env: &[(&str, &str)]) -> Output {
        let mut command = stash_command();
        command.args(args);
        command.envs(env.iter().copied());
        if with_config {
            command.arg("--config").arg(&self.config);
        }
        let out = command
            .env("STASH_DATA_ROOT", self.state.join("agentcore-memory"))
            .env("STASH_CONTROL_ROOT", &self.control)
            .output()
            .unwrap_or_else(|e| panic!("could not execute stash {args:?}: {e}"));

        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));

        Output {
            code: out
                .status
                .code()
                .unwrap_or_else(|| panic!("stash {args:?} was killed by a signal")),
            text,
        }
    }

    pub fn restart(&mut self) {
        self.stop_daemon();
        self.child = spawn_child(
            &self.name,
            &self.config,
            &self.state,
            &self.control,
            &self.log,
            &self.bearer_token,
            self.home.as_deref(),
        );
    }

    /// Stop the daemon, and fail if it does not stop. The config of the mount
    /// stays on disk, so [`Mount::create_again`] can bring the mount back.
    pub fn stop_daemon(&mut self) {
        assert!(
            self.terminate(),
            "the daemon did not stop\n--- mount log ---\n{}",
            self.log()
        );
    }

    /// Run `create <name>` with the config that the first `create` stored, which
    /// starts the daemon and serves the mount again.
    pub fn create_again(&mut self) {
        let out = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .expect("open mount log");
        self.child = stash_command()
            .args(["create", &self.name, "--config"])
            .arg(
                self.data_root()
                    .join("mounts")
                    .join(&self.name)
                    .join("config.toml"),
            )
            .env("STASH_DATA_ROOT", self.data_root())
            .env("STASH_CONTROL_ROOT", &self.control)
            .stdout(Stdio::from(out.try_clone().expect("clone log handle")))
            .stderr(Stdio::from(out))
            .spawn()
            .expect("spawn stash create");
    }

    /// The CLI without `--config`, killed and failed when it runs longer than
    /// `limit`. Also returns how long it ran.
    pub fn cli_within(&self, args: &[&str], limit: Duration) -> (Output, Duration) {
        let started = Instant::now();
        let mut child = stash_command()
            .args(args)
            .env("STASH_DATA_ROOT", self.data_root())
            .env("STASH_CONTROL_ROOT", &self.control)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("could not execute stash {args:?}: {e}"));
        loop {
            if child
                .try_wait()
                .unwrap_or_else(|e| panic!("poll stash {args:?}: {e}"))
                .is_some()
            {
                break;
            }
            if started.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "stash {args:?} did not finish within {}s\n--- mount log ---\n{}",
                    limit.as_secs(),
                    self.log()
                );
            }
            sleep(Duration::from_millis(100));
        }
        let elapsed = started.elapsed();
        let out = child
            .wait_with_output()
            .unwrap_or_else(|e| panic!("read the output of stash {args:?}: {e}"));
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        let code = out
            .status
            .code()
            .unwrap_or_else(|| panic!("stash {args:?} was killed by a signal"));
        (Output { code, text }, elapsed)
    }

    /// Kill the detached daemon without giving it a chance to drain mounts or
    /// clear durable state.
    pub fn crash_daemon(&mut self) {
        let create_code = self
            .wait_for_exit()
            .expect("create should finish before the daemon is crashed");
        assert_eq!(
            create_code,
            0,
            "create failed before the daemon crash\n--- mount log ---\n{}",
            self.log()
        );

        let pid_path = self.data_root().join("daemon.pid");
        let pid = fs::read_to_string(&pid_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", pid_path.display()));
        let pid = pid.trim();
        let status = Command::new("kill")
            .args(["-KILL", pid])
            .status()
            .unwrap_or_else(|error| panic!("execute kill for daemon {pid}: {error}"));
        assert!(status.success(), "kill daemon {pid} exited with {status}");
        self.await_daemon_stopped();
    }

    /// Start only the daemon after a crash. The mount must return through
    /// automatic startup restoration; no `create` is allowed to repair it.
    pub fn restart_after_crash(&mut self) {
        start_daemon(
            &self.state,
            &self.control,
            &self.log,
            &self.bearer_token,
            self.home.as_deref(),
        );
    }

    /// Start only the daemon after a cooperative stop, proving that its durable
    /// catalog restores the suspended mount without another `create`.
    pub fn restart_daemon(&mut self) {
        start_daemon(
            &self.state,
            &self.control,
            &self.log,
            &self.bearer_token,
            self.home.as_deref(),
        );
    }

    pub fn await_state(&self, expected: &str) {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let status = self.status();
            if status.code == 0
                && status
                    .text
                    .lines()
                    .any(|line| line.trim() == format!("state: {expected}"))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} did not reach state {expected:?} after {}s\n--- status ---\n{}\n--- mount log ---\n{}",
                self.name,
                READY_TIMEOUT.as_secs(),
                status.text,
                self.log()
            );
            sleep(Duration::from_millis(200));
        }
    }

    fn await_daemon_stopped(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        let lock_path = self.state.join("agentcore-memory/daemon.lock");
        loop {
            let stopped = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .is_ok_and(|lock| lock.try_lock().is_ok());
            if stopped {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "daemon still held {} after {}s",
                lock_path.display(),
                READY_TIMEOUT.as_secs()
            );
            sleep(Duration::from_millis(100));
        }
    }

    /// Stop the daemon that `create` started, and return whether it stopped.
    /// `create` starts the daemon in its own session, so the daemon outlives the
    /// `create` process. `create` is killed first, so that it cannot start a
    /// daemon after `daemon stop` looks for one.
    fn terminate(&mut self) -> bool {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let stop = stash_command()
            .args(["daemon", "stop"])
            .env("STASH_DATA_ROOT", self.state.join("agentcore-memory"))
            .env("STASH_CONTROL_ROOT", &self.control)
            .output();
        match stop {
            Ok(out) if out.status.success() => true,
            Ok(out) => {
                tracing::error!(
                    "`stash daemon stop` failed for {}; the daemon can still run, see {}\n{}{}",
                    self.name,
                    self.daemon_log_dir().display(),
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                false
            }
            Err(error) => {
                tracing::error!(
                    "could not run `stash daemon stop` for {}: {error}",
                    self.name
                );
                false
            }
        }
    }

    pub fn tree(&self) -> String {
        self.files()
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // `terminate` logs a failure. A panic in `drop` would abort the test run.
        let _ = self.terminate();
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn md_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
        .collect();
    found.sort();
    found
}

pub(crate) fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::{Source, exit_code};

    #[test]
    fn a_zero_record_namespace_does_not_render_an_empty_prefetch_array() {
        let rendered = Source::new("memory", "arn:test")
            .hydrating_at_most("/facts/", 0)
            .render();

        assert!(rendered.contains("namespaces = ["), "{rendered}");
        assert!(!rendered.contains("prefetch"), "{rendered}");
    }

    #[test]
    fn a_signaled_fixture_child_has_a_reportable_exit_code() {
        let status = ExitStatus::from_raw(libc::SIGTERM);

        assert_eq!(exit_code(status), 128 + libc::SIGTERM);
    }
}
