use anstyle::AnsiColor;
use clap::builder::Styles;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

use crate::logging::LEVELS;
use crate::output::{ERROR, GOOD, LITERAL, WARN};

/// Help and usage in cargo's colors.
const HELP_STYLES: Styles = Styles::styled()
    .header(GOOD)
    .usage(GOOD)
    .literal(LITERAL)
    .placeholder(AnsiColor::Cyan.on_default())
    .error(ERROR)
    .valid(LITERAL)
    .invalid(WARN);

/// Who or what is invoking the hook — the origin of the call. For a harness
/// event (`turn-end`/`tool-end`/`session-start`) this selects the transcript parser; for
/// `ingest` it identifies the framework that submitted the batch. Extensible: new
/// integrations add a variant here and the matching translator downstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Source {
    Claude,
    Kiro,
    Codex,
    Langgraph,
    Strands,
}

impl Source {
    /// The transcript harness this source is, if it is one. `None` for
    /// integrations that submit already-structured input rather
    /// than a harness transcript — those are not valid for harness events.
    pub fn harness(self) -> Option<stash_sync::Harness> {
        match self {
            Source::Claude => Some(stash_sync::Harness::Claude),
            Source::Kiro => Some(stash_sync::Harness::Kiro),
            Source::Codex => Some(stash_sync::Harness::Codex),
            Source::Langgraph | Source::Strands => None,
        }
    }

    /// The integration this source is, if it is one.
    pub fn integration(self) -> Option<stash_daemon::control::Integration> {
        match self {
            Source::Claude | Source::Kiro | Source::Codex => None,
            Source::Langgraph => Some(stash_daemon::control::Integration::Langgraph),
            Source::Strands => Some(stash_daemon::control::Integration::Strands),
        }
    }

    /// The stable token used on the command line and in an installed hook's
    /// argument tail.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Langgraph => "langgraph",
            Source::Strands => "strands",
            Source::Claude => "claude",
            Source::Kiro => "kiro",
            Source::Codex => "codex",
        }
    }
}

#[derive(Parser)]
#[command(
    name = "stash",
    version,
    about = "Strands Stash",
    long_about = None,
    disable_help_subcommand = true,
    styles = HELP_STYLES,
)]
pub(crate) struct Cli {
    /// Log level (error, warn, info, debug, trace, or off), or a filter such as
    /// `stash=debug,warn`. `RUST_LOG` overrides it.
    #[arg(long, global = true, value_name = "LEVEL", value_parser = parse_log_level)]
    pub log_level: Option<String>,
    /// Verbose logging — shorthand for `--log-level debug`.
    #[arg(short = 'v', long, global = true)]
    verbose: bool,
    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    pub fn log_filter(&self) -> String {
        if self.verbose {
            "debug".to_string()
        } else {
            self.log_level
                .clone()
                .unwrap_or_else(|| "info".to_string())
                .to_lowercase()
        }
    }
}

/// A `--log-level`: a level, or a filter list in which each part is a level or
/// a `target=level`. `EnvFilter` reads a bare word as a target, so a word that
/// is not a level would turn off each log of Stash.
fn parse_log_level(value: &str) -> Result<String, String> {
    let level_or_target = |part: &str| {
        part.contains('=') || LEVELS.iter().any(|level| part.eq_ignore_ascii_case(level))
    };
    if value.split(',').all(level_or_target) && EnvFilter::try_new(value).is_ok() {
        return Ok(value.to_string());
    }
    Err(format!(
        "{value:?} is not a log level: use {}, or a filter such as stash=debug,warn",
        LEVELS.join(", ")
    ))
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Control the background daemon: start, stop, or report its status.
    #[command(subcommand)]
    Daemon(DaemonCommand),
    /// Build or edit a config file through an interactive wizard.
    Configure(ConfigureArgs),
    /// Create and hydrate a named mount.
    Create(CreateArgs),
    /// Give values to the template variables of a mount's config.
    Bind(BindArgs),
    /// Change the config of a mount. A running daemon stops and starts only
    /// this mount to apply it.
    Update(UpdateArgs),
    /// Unmount and delete a named mount.
    Delete(DeleteArgs),
    /// Attach a workspace's agent sessions to a named mount.
    Attach(AttachArgs),
    /// Remove Stash hooks, steering, and routing from a workspace.
    Detach(DetachArgs),
    /// List every mount that the daemon supervises.
    Ls,
    /// Report one mount's state, health, sources, and attached workspaces.
    Status(StatusArgs),
    /// Run a semantic search over the sources of a mount.
    Search(SearchArgs),
    /// List or call the tools of a mount's sources.
    #[command(subcommand)]
    Tool(ToolCommand),
    /// Serve the tools of a mount's sources as one MCP server on stdin and
    /// stdout, for a harness to start.
    Mcp(McpArgs),
    /// Queue the write-backs that a writer gave up on, so that it sends them
    /// again.
    Redrive(RedriveArgs),
    /// Remove the least recently used files of a mount down to a target size,
    /// or the files that searches, hydration, or tool calls wrote before a time.
    Compact(CompactArgs),
    /// Save a note of a mount, which later sessions read in /local/memories/.
    #[command(subcommand)]
    Note(NoteCommand),

    /// Turn the anonymous usage analytics of this data root off or on, or
    /// report whether it is on.
    #[command(subcommand)]
    UsageAnalytics(UsageAnalyticsCommand),

    /// [internal] harness/integration ingress: turn-end, tool-end, and
    /// session-start hooks, and structured `ingest` batches
    #[command(hide = true)]
    Hook(HookArgs),
}

/// The tools of a mount's sources.
#[derive(Subcommand)]
pub(crate) enum ToolCommand {
    /// List the tools of a mount's sources, each with its schema file.
    List(ToolListArgs),
    /// Call one tool of a mount's source, and write its result into the mount.
    Call(ToolCallArgs),
}

/// The notes of a mount.
#[derive(Subcommand)]
pub(crate) enum NoteCommand {
    /// Save a note, with the body on standard input. The session ID that the
    /// harness gives the agent puts the note in the folder of that session.
    /// The same topic replaces the note in its folder.
    Save(NoteSaveArgs),
}

/// The anonymous usage analytics of this data root.
#[derive(Subcommand)]
pub(crate) enum UsageAnalyticsCommand {
    /// Send no usage analytics from this data root. Starts the daemon when
    /// none runs.
    Disable,
    /// Send usage analytics from this data root again.
    Enable,
    /// Report whether usage analytics is on, and why not.
    Status,
}

/// Managed lifecycle of the background daemon.
#[derive(Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the daemon in the background.
    Start(DaemonStartArgs),
    /// Stop the daemon, tearing every mount down.
    Stop,
    /// Report the daemon's liveness and the mounts it supervises.
    Status,
    /// [internal] run the mount supervisor daemon.
    #[command(hide = true)]
    Run,
}

#[derive(Args)]
pub struct DaemonStartArgs {
    /// Stash durable data-root: the directory holding mount configuration,
    /// daemon state, logs, and synchronization queues. Overrides
    /// `STASH_DATA_ROOT` and the default `~/.stash`, and can point at
    /// persistent session storage.
    #[arg(long, value_name = "DIR")]
    pub data_root: Option<PathBuf>,
}

#[derive(Args)]
pub struct ConfigureArgs {
    /// Path of the config file to write. If the file exists its values
    /// are loaded so the wizard can edit it. After it writes the file, the
    /// wizard offers to create a mount from it.
    #[arg(long, value_name = "PATH", default_value = "stash.toml")]
    pub config: PathBuf,
}

#[derive(Args)]
pub struct CreateArgs {
    /// Name for the mount.
    pub name: String,
    /// Session identifier. Required on AgentCore Runtime, where it selects the
    /// session home. Elsewhere, it gives the value of `${sessionId}` when the
    /// config uses that variable.
    #[arg(long = "session-id", value_name = "ID")]
    pub session_id: Option<String>,
    /// TOML configuration to create the mount from.
    #[arg(long, value_name = "PATH")]
    pub config: PathBuf,
    /// After the mount is ready, attach DIR (default `.`) as `stash attach`
    /// does.
    // `None` is no `--attach`, and `Some(None)` is `--attach` with no DIR.
    #[arg(long, value_name = "DIR", num_args = 0..=1)]
    pub attach: Option<Option<PathBuf>>,
    /// With --attach and no DIR, attach every agent session, as
    /// `stash attach --global` does.
    #[arg(long, requires = "attach")]
    pub global: bool,
    /// With --attach, attach as `stash attach --no-mcp` does.
    #[arg(long, requires = "attach")]
    pub no_mcp: bool,
}

#[derive(Args)]
pub struct BindArgs {
    /// Name of the mount whose config variables to bind.
    pub name: String,
    /// One binding, for example `--set actorId=alice`. Repeat it for each
    /// variable. Until the mount starts, a new value replaces the old one;
    /// then a different value is refused.
    #[arg(long = "set", value_name = "KEY=VALUE", required = true, value_parser = parse_binding)]
    pub set: Vec<(String, String)>,
}

/// One `KEY=VALUE` of `bind --set`. The value is everything after the first
/// `=`, so it can hold a `=` or a `,`.
fn parse_binding(text: &str) -> Result<(String, String), String> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| format!("{text:?} is not KEY=VALUE"))?;
    if key.is_empty() {
        return Err(format!("{text:?} has an empty key"));
    }
    Ok((key.to_string(), value.to_string()))
}

#[derive(Args)]
pub struct UpdateArgs {
    /// Name of the mount to update.
    pub name: String,
    /// The whole new config of the mount. A source that it leaves out is
    /// removed, with its files.
    #[arg(long, value_name = "PATH")]
    pub config: PathBuf,
}

#[derive(Args)]
pub struct DeleteArgs {
    /// Name of the mount to delete.
    pub name: String,
    /// Skip the interactive confirmation. With `--remove-data`, refuses while
    /// the mount has unsent writes, unless `--force` is also given.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Also remove the data of the mount: the mount point with every file in
    /// it, also the files that Stash did not write, and the config, unsent
    /// writes, and local store. Without it, the data stays, and a `create`
    /// with the same config serves the mount again.
    #[arg(long)]
    pub remove_data: bool,
    /// With `--remove-data`, discard every unsent write of the mount, also the
    /// writes that did not drain before the delete.
    #[arg(long, requires = "remove_data")]
    pub force: bool,
}

#[derive(Args)]
pub struct SearchArgs {
    /// The mount to search, by name — the same name given to `create`.
    pub name: String,
    /// The query. Semantic search works on every source (memory, gateway, …).
    pub query: String,
    /// Path to search, inside the mount (repeatable). At least one is required.
    /// The path starts with the folder of a source under the mount point, for
    /// example `/agentcore-memory/team-memory` for the memory source
    /// `team-memory`. It is not a host path, and it is not relative to the
    /// current directory. The leading `/` is optional. To search a memory
    /// namespace, add it after that folder: the namespace `/actor/alice/*` is
    /// `--path '/agentcore-memory/team-memory/actor/alice/*'`.
    #[arg(long)]
    pub path: Vec<String>,
    /// Max results per path.
    #[arg(long, default_value_t = 10)]
    pub top_k: i32,
    /// Emit results as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct ToolListArgs {
    /// The mount, by name — the same name given to `create`.
    pub name: String,
    /// List only the tools of this source, by its name in the config.
    #[arg(long)]
    pub source: Option<String>,
}

#[derive(Args)]
pub struct ToolCallArgs {
    /// The mount, by name — the same name given to `create`.
    pub name: String,
    /// The tool, as `SOURCE/TOOL`, the address that `stash tool list` prints.
    pub tool: String,
    /// The tool's arguments, as one JSON object. The tool's schema file says
    /// what it takes.
    #[arg(long, default_value = "{}")]
    pub input: String,
    /// Read the tool's arguments from this file, or from stdin for `-`, in
    /// place of `--input`: for an input with quotes, line breaks, or code.
    #[arg(long, value_name = "PATH", conflicts_with = "input")]
    pub input_file: Option<std::path::PathBuf>,
}

#[derive(Args)]
pub struct McpArgs {
    /// The mount, by name — the same name given to `create`.
    pub name: String,
}

#[derive(Args)]
pub struct NoteSaveArgs {
    /// The mount, by name — the same name given to `create`.
    pub name: String,
    /// The note's topic: short, lowercase, named after its subject, not the
    /// project. It gives the file name of the note; an existing note keeps its
    /// topic.
    #[arg(long)]
    pub topic: String,
}

#[derive(Args)]
pub struct CompactArgs {
    /// Name of the mount to compact.
    pub name: String,
    /// The target, as a percent of `cache_max_bytes`. The default is 80.
    #[arg(long, value_parser = parse_percent, conflicts_with = "older_than")]
    pub target_percent: Option<f64>,
    /// Remove the files that searches, hydration, or tool calls wrote more
    /// than this long ago, for example `7d`, `12h`, or `30m`. Cannot be combined with
    /// `--target-percent`.
    #[arg(long, value_parser = parse_age)]
    pub older_than: Option<u64>,
}

/// The seconds in `<N>d`, `<N>h`, or `<N>m`, with `N` at least 1.
fn parse_age(value: &str) -> Result<u64, String> {
    let (count, unit) = if let Some(days) = value.strip_suffix('d') {
        (days, 86_400)
    } else if let Some(hours) = value.strip_suffix('h') {
        (hours, 3_600)
    } else if let Some(minutes) = value.strip_suffix('m') {
        (minutes, 60)
    } else {
        return Err(format!("{value:?} must end in d, h, or m, for example 7d"));
    };
    count
        .parse::<u64>()
        .ok()
        .filter(|count| *count > 0)
        .and_then(|count| count.checked_mul(unit))
        .ok_or_else(|| format!("{value:?} is not a whole number of at least 1 with d, h, or m"))
}

fn parse_percent(value: &str) -> Result<f64, String> {
    match value.parse::<f64>() {
        Ok(percent) if (0.0..=100.0).contains(&percent) => Ok(percent),
        _ => Err(format!("{value:?} is not a percent from 0 to 100")),
    }
}

#[derive(Args)]
pub struct StatusArgs {
    /// Name of the mount to inspect.
    pub name: String,
}

#[derive(Args)]
pub struct RedriveArgs {
    /// Name of the mount to redrive. Omit to redrive every mount.
    pub name: Option<String>,
}

#[derive(Args)]
pub struct AttachArgs {
    /// Name of the mount to attach.
    pub name: String,
    /// Workspace directory to configure.
    #[arg(default_value = ".", value_name = "DIR")]
    pub directory: PathBuf,
    /// Attach every agent session: install the files in the home folder of
    /// each harness.
    #[arg(long)]
    pub global: bool,
    /// Do not add `stash mcp NAME` to the MCP servers of each harness: the
    /// steering tells the agent to run `stash tool call` and `stash search`.
    #[arg(long)]
    pub no_mcp: bool,
}

#[derive(Args)]
pub struct DetachArgs {
    /// Workspace directory to detach.
    #[arg(default_value = ".", value_name = "DIR")]
    pub directory: PathBuf,
    /// Undo `attach --global`: remove its files from the home folder of each
    /// harness.
    #[arg(long)]
    pub global: bool,
}

#[derive(Args)]
pub struct HookArgs {
    /// Which event this is. Required — no default, so an installed hook command
    /// always states its event explicitly.
    #[arg(long, value_enum)]
    pub event: HookEvent,
    /// Who or what is invoking it. For `turn-end` and `tool-end` this must be
    /// a harness (claude/kiro/codex); for `ingest` it is the integration.
    /// `session-start` takes a harness or integration. An integration gets the
    /// steering and digest as plain text and warms nothing.
    #[arg(long, value_enum)]
    pub source: Source,
    /// The mount this hook acts on. Required for every event: `ingest` and
    /// `turn-end` queue write-back under this mount's scope, and `session-start`
    /// reports on this mount, and for a harness also warms it. `attach` bakes it into the installed hook
    /// command.
    #[arg(long)]
    pub name: Option<String>,
    /// Only for `--event session-start` with an integration source: the steering names
    /// `stash search` and `stash tool call`, not the tools of `stash mcp`, for
    /// an app that does not give those tools to its agent.
    #[arg(long)]
    pub no_mcp: bool,
    /// Only for `--event session-start --source langgraph`: expose the Stash
    /// workspace under this absolute path in the agent filesystem namespace.
    /// The hook returns versioned JSON instead of plain text.
    #[arg(long, value_name = "PATH")]
    pub virtual_workspace_root: Option<PathBuf>,
}

/// The events the hook client knows how to answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum HookEvent {
    /// A turn ended: persist the harness's trajectory for write-back.
    TurnEnd,
    /// A tool call ended: count the new text, and ask for a note when one is
    /// due. It persists nothing.
    ToolEnd,
    /// A session began: warm the mount from the session's directory and report
    /// what memory already holds.
    SessionStart,
    /// A structured batch on stdin: durably queue it for write-back, and
    /// print the note request when a note is due.
    Ingest,
}

#[cfg(test)]
mod hook_args_tests {
    #[test]
    fn version_flag_prints_the_crate_version() {
        use super::Cli;
        use clap::{CommandFactory, Parser};

        for flag in ["--version", "-V"] {
            let kind = Cli::try_parse_from(["stash", flag]).err().map(|e| e.kind());
            assert_eq!(kind, Some(clap::error::ErrorKind::DisplayVersion));
        }
        assert_eq!(
            Cli::command().render_version(),
            format!("stash {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn the_log_level_takes_a_level_in_any_case_or_a_target_filter_and_refuses_another_word() {
        use super::Cli;
        use clap::Parser;
        use clap::error::ErrorKind;

        let kind = |args: &[&str]| Cli::try_parse_from(args).err().map(|e| e.kind());
        for value in ["DEBUG", "off", "stash=debug,warn", "aws_config=debug"] {
            assert_eq!(
                kind(&["stash", "--log-level", value, "ls"]),
                None,
                "{value}"
            );
        }
        for args in [
            &["stash", "--log-level", "bogus", "ls"][..],
            &["stash", "ls", "--log-level", "bogus"],
            &["stash", "daemon", "start", "--log-level", "bogus"],
            &["stash", "--log-level", "debug,bogus", "ls"],
            &["stash", "--log-level", "stash=bogus", "ls"],
            &["stash", "--log-level", "stash=debug, warn", "ls"],
            &["stash", "--log-level", "", "ls"],
        ] {
            assert_eq!(kind(args), Some(ErrorKind::ValueValidation), "{args:?}");
        }
    }

    #[test]
    fn delete_takes_force_only_with_remove_data() {
        use super::Cli;
        use clap::Parser;

        assert!(Cli::try_parse_from(["stash", "delete", "memory", "--yes"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "delete", "memory", "--remove-data"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "stash",
                "delete",
                "memory",
                "-y",
                "--remove-data",
                "--force"
            ])
            .is_ok()
        );
        // Only a removal can discard a write.
        assert!(Cli::try_parse_from(["stash", "delete", "memory", "-y", "--force"]).is_err());
    }

    #[test]
    fn update_takes_a_name_and_a_config_and_no_yes() {
        use super::{Cli, Command};
        use clap::Parser;

        let parse = |args: &[&str]| Cli::try_parse_from(["stash", "update"].iter().chain(args));
        let update = parse(&["team", "--config", "new.toml"]).unwrap();
        assert!(matches!(
            update.command,
            Command::Update(args) if args.name == "team"
                && args.config == std::path::Path::new("new.toml")
        ));
        assert!(parse(&["team"]).is_err(), "update needs --config");
        assert!(
            parse(&["--config", "new.toml"]).is_err(),
            "update needs a name"
        );
        for yes in ["--yes", "-y"] {
            assert!(parse(&["team", "--config", "new.toml", yes]).is_err());
        }
    }

    #[test]
    fn customer_commands_follow_the_managed_lifecycle() {
        use super::{Cli, Command, DaemonCommand, ToolCommand};
        use clap::Parser;
        // `daemon start` accepts --data-root and captures it.
        let parsed = Cli::try_parse_from(["stash", "daemon", "start", "--data-root", "/tmp/root"])
            .expect("daemon start --data-root parses");
        match parsed.command {
            Command::Daemon(DaemonCommand::Start(args)) => {
                assert_eq!(
                    args.data_root.as_deref(),
                    Some(std::path::Path::new("/tmp/root"))
                );
            }
            _ => panic!("expected daemon start"),
        }
        // create takes no --data-root: the flag is start-only, and clients
        // address a non-default root via STASH_DATA_ROOT.
        assert!(
            Cli::try_parse_from([
                "stash",
                "create",
                "m",
                "--config",
                "c.toml",
                "--data-root",
                "/tmp/root"
            ])
            .is_err()
        );
        // create attaches with --attach [DIR]. Its --global and --no-mcp are
        // the flags of `attach`, so they need --attach.
        let create = |extra: &[&str]| {
            let args = ["stash", "create", "m", "--config", "c.toml"];
            Cli::try_parse_from(args.iter().chain(extra)).is_ok()
        };
        assert!(create(&["--attach"]));
        assert!(create(&["--attach", "./ws"]));
        assert!(create(&["--attach", "--global", "--no-mcp"]));
        assert!(create(&["--attach", "./ws", "--no-mcp"]));
        assert!(!create(&["--global"]));
        assert!(!create(&["--no-mcp"]));
        assert!(!create(&["--auto-attach"]));
        // attach and detach take each harness of the mount config, so they
        // have no --config.
        assert!(
            Cli::try_parse_from(["stash", "attach", "m", "./ws", "--config", "h.toml"]).is_err()
        );
        assert!(Cli::try_parse_from(["stash", "detach", "./ws", "--config", "h.toml"]).is_err());
        // A client command does NOT accept --data-root.
        assert!(Cli::try_parse_from(["stash", "status", "m", "--data-root", "/tmp/root"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["stash", "daemon", "start"])
                .unwrap()
                .command,
            Command::Daemon(DaemonCommand::Start(_))
        ));
        assert!(matches!(
            Cli::try_parse_from(["stash", "daemon", "stop"])
                .unwrap()
                .command,
            Command::Daemon(DaemonCommand::Stop)
        ));
        assert!(matches!(
            Cli::try_parse_from(["stash", "daemon", "status"])
                .unwrap()
                .command,
            Command::Daemon(DaemonCommand::Status)
        ));
        assert!(Cli::try_parse_from(["stash", "create", "memory", "--config", "my.toml"]).is_ok());
        assert!(
            Cli::try_parse_from(["stash", "create", "memory"]).is_err(),
            "create needs --config"
        );
        // configure writes a config file addressed by --config (default
        // stash.toml), not a mount name: the name belongs to `create
        // --config`, not to authoring a config file. A bare mount-name
        // positional is rejected — there is no positional at all.
        assert!(Cli::try_parse_from(["stash", "configure"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "configure", "--config", "my.toml"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "configure", "my.toml"]).is_err());
        // configure is interactive-only now; it has no flags beyond --config.
        assert!(Cli::try_parse_from(["stash", "configure", "--schema"]).is_err());
        assert!(Cli::try_parse_from(["stash", "configure", "--template"]).is_err());
        let bind = Cli::try_parse_from([
            "stash",
            "bind",
            "memory",
            "--set",
            "actorId=alice",
            "--set",
            "filter=a=b,c",
        ])
        .unwrap();
        assert!(matches!(
            bind.command,
            Command::Bind(args) if args.set == [
                ("actorId".to_string(), "alice".to_string()),
                ("filter".to_string(), "a=b,c".to_string()),
            ]
        ));
        assert!(Cli::try_parse_from(["stash", "bind", "memory"]).is_err());
        assert!(Cli::try_parse_from(["stash", "bind", "memory", "--set", "actorId"]).is_err());
        assert!(Cli::try_parse_from(["stash", "bind", "memory", "--set", "=alice"]).is_err());
        assert!(Cli::try_parse_from(["stash", "attach", "memory", "."]).is_ok());
        assert!(Cli::try_parse_from(["stash", "detach", "."]).is_ok());
        assert!(Cli::try_parse_from(["stash", "status", "memory"]).is_ok());
        // `search` takes the mount name as its first positional, then the query,
        // like its sibling commands — not the dropped `--config`/`--mount-point`.
        let search = Cli::try_parse_from([
            "stash",
            "search",
            "memory",
            "a query",
            "--path",
            "/agentcore-memory/memory/*",
        ])
        .unwrap();
        assert!(matches!(search.command, Command::Search(args) if args.name == "memory"));
        assert!(Cli::try_parse_from(["stash", "search", "a query"]).is_err());
        assert!(
            Cli::try_parse_from(["stash", "search", "memory", "q", "--config", "c.toml"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["stash", "search", "memory", "q", "--mount-point", "/mnt"])
                .is_err()
        );
        let tools =
            Cli::try_parse_from(["stash", "tool", "list", "team", "--source", "issues"]).unwrap();
        assert!(matches!(
            tools.command,
            Command::Tool(ToolCommand::List(args))
                if args.name == "team" && args.source.as_deref() == Some("issues")
        ));
        assert!(Cli::try_parse_from(["stash", "tool", "list", "team"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "tool", "list"]).is_err());
        assert!(Cli::try_parse_from(["stash", "tools", "team"]).is_err());
        let call = Cli::try_parse_from([
            "stash",
            "tool",
            "call",
            "team",
            "issues/search_issues",
            "--input",
            r#"{"q": "bug"}"#,
        ])
        .unwrap();
        assert!(matches!(
            call.command,
            Command::Tool(ToolCommand::Call(args))
                if args.tool == "issues/search_issues" && args.input == r#"{"q": "bug"}"#
        ));
        let bare = Cli::try_parse_from(["stash", "tool", "call", "team", "issues/x"]).unwrap();
        assert!(matches!(
            bare.command,
            Command::Tool(ToolCommand::Call(args)) if args.input == "{}"
        ));
        assert!(Cli::try_parse_from(["stash", "tool", "call", "team"]).is_err());
        assert!(Cli::try_parse_from(["stash", "call", "team", "issues/x"]).is_err());
        assert!(Cli::try_parse_from(["stash", "ls"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "redrive"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "redrive", "memory"]).is_ok());
        assert!(Cli::try_parse_from(["stash", "status"]).is_err());
    }

    #[test]
    fn compact_takes_an_optional_percent_from_0_to_100_or_an_age_but_not_both() {
        use super::{Cli, Command};
        use clap::Parser;

        let parse = |args: &[&str]| Cli::try_parse_from(["stash", "compact"].iter().chain(args));
        let percent = parse(&["team", "--target-percent", "50"]).unwrap();
        assert!(matches!(
            percent.command,
            Command::Compact(args) if args.name == "team" && args.target_percent == Some(50.0)
        ));
        let default = parse(&["team"]).unwrap();
        assert!(matches!(
            default.command,
            Command::Compact(args) if args.target_percent.is_none() && args.older_than.is_none()
        ));
        for (age, secs) in [("7d", 604_800), ("12h", 43_200), ("30m", 1_800)] {
            let older = parse(&["team", "--older-than", age]).unwrap();
            assert!(
                matches!(older.command, Command::Compact(args) if args.older_than == Some(secs)),
                "{age}"
            );
        }
        for refused in [
            &["team", "--target-percent", "101"][..],
            &["team", "--target-percent", "-1"],
            &["team", "--target-percent", "NaN"],
            &["team", "--target-bytes", "1000"],
            &["team", "--older-than", "7d", "--target-percent", "50"],
            &["team", "--older-than", "7"],
            &["team", "--older-than", "0d"],
            &["team", "--older-than", "-1d"],
            &["team", "--older-than", "1.5d"],
            &["team", "--older-than", "7w"],
            &["--target-percent", "50"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?} is refused");
        }
    }

    #[test]
    fn search_help_says_the_path_is_inside_the_mount_and_gives_an_example() {
        use super::Cli;
        use clap::CommandFactory;

        let mut cli = Cli::command();
        let help = cli
            .find_subcommand_mut("search")
            .expect("search is a subcommand")
            .render_long_help()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for expected in [
            "inside the mount",
            "not a host path",
            "--path '/agentcore-memory/team-memory/actor/alice/*'",
        ] {
            assert!(help.contains(expected), "missing {expected:?}: {help}");
        }
    }

    #[test]
    fn no_help_text_names_a_rust_value() {
        use super::Cli;
        use clap::CommandFactory;

        fn check(command: &mut clap::Command, path: &str, leaks: &mut Vec<String>) {
            let path = format!("{path}{} ", command.get_name());
            let help = command.render_long_help().to_string();
            for word in ["Some(", "`None`"] {
                if help.contains(word) {
                    leaks.push(format!("`{path}--help` shows {word:?}"));
                }
            }
            for sub in command.get_subcommands_mut() {
                check(sub, &path, leaks);
            }
        }
        let mut leaks = Vec::new();
        let mut cli = Cli::command();
        cli.build();
        check(&mut cli, "", &mut leaks);
        assert!(leaks.is_empty(), "{}", leaks.join("\n"));
    }

    #[test]
    fn status_help_names_what_status_prints_and_no_queue() {
        use super::Cli;
        use clap::CommandFactory;

        let mut cli = Cli::command();
        let help = cli
            .find_subcommand_mut("status")
            .expect("status is a subcommand")
            .render_long_help()
            .to_string();
        for expected in ["state", "health", "sources", "attached workspaces"] {
            assert!(help.contains(expected), "missing {expected:?}: {help}");
        }
        assert!(!help.contains("queue"), "status shows no queue: {help}");
    }

    #[test]
    fn create_accepts_only_the_approved_session_id_spelling() {
        use super::Cli;
        use clap::Parser;

        assert!(
            Cli::try_parse_from([
                "stash",
                "create",
                "memory",
                "--session-id",
                "runtime-session-123",
                "--config",
                "stash.toml",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "stash",
                "create",
                "memory",
                "--sessionId",
                "runtime-session-123",
                "--config",
                "stash.toml",
            ])
            .is_err()
        );
    }

    #[test]
    fn hook_parses_its_three_events_with_a_required_source() {
        use super::{Cli, Command, HookEvent, Source};
        use clap::Parser;

        let hook = |args: &[&str]| Cli::try_parse_from([&["stash", "hook"], args].concat());

        // Each event parses with its source; `--event` is required (no default).
        assert!(
            hook(&["--source", "claude"]).is_err(),
            "--event is required"
        );
        for (event, ok) in [
            (HookEvent::TurnEnd, "turn-end"),
            (HookEvent::SessionStart, "session-start"),
            (HookEvent::Ingest, "ingest"),
        ] {
            let parsed = hook(&["--event", ok, "--source", "claude"]).expect("parses");
            match parsed.command {
                Command::Hook(a) => assert_eq!(a.event, event),
                _ => panic!("expected hook"),
            }
        }

        // ingest carries a mount name and an integration source.
        for (name, source) in [
            ("langgraph", Source::Langgraph),
            ("strands", Source::Strands),
        ] {
            let parsed = hook(&["--event", "ingest", "--source", name, "--name", "team"])
                .expect("ingest parses");
            match parsed.command {
                Command::Hook(a) => {
                    assert_eq!(a.event, HookEvent::Ingest);
                    assert_eq!(a.source, source);
                    assert_eq!(a.name.as_deref(), Some("team"));
                }
                _ => panic!("expected hook"),
            }
        }

        // `--source` is required, and an unknown source is rejected by clap.
        assert!(
            hook(&["--event", "turn-end"]).is_err(),
            "--source is required"
        );
        assert!(hook(&["--event", "turn-end", "--source", "emacs"]).is_err());

        let parsed = hook(&[
            "--event",
            "session-start",
            "--source",
            "langgraph",
            "--name",
            "team",
            "--virtual-workspace-root",
            "/workspace",
        ])
        .expect("a LangGraph virtual workspace parses");
        match parsed.command {
            Command::Hook(args) => {
                assert_eq!(
                    args.virtual_workspace_root.as_deref(),
                    Some(std::path::Path::new("/workspace"))
                );
            }
            _ => panic!("expected hook"),
        }
    }

    #[test]
    fn every_harness_is_a_source_that_the_hook_accepts() {
        use super::Source;
        use clap::ValueEnum;
        // The failure this guards: each installer writes `--source <tag>` into
        // the hook command of its harness, so clap must accept the tag of each
        // harness that the engine knows.
        for harness in stash_sync::Harness::ALL {
            let source = Source::from_str(harness.as_str(), false)
                .expect("each harness tag is a value of --source");
            assert_eq!(source.harness(), Some(harness));
            assert_eq!(source.as_str(), harness.as_str());
        }
        // An integration source has no transcript harness.
        for source in [Source::Langgraph, Source::Strands] {
            assert!(source.harness().is_none());
            assert!(source.integration().is_some());
        }
    }
}

#[cfg(test)]
mod skill_command_tests {
    use super::Cli;
    use clap::CommandFactory;
    use std::path::{Path, PathBuf};

    fn skill_files(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                skill_files(&path, found);
            } else if path.file_name().is_some_and(|name| name == "SKILL.md") {
                found.push(path);
            }
        }
    }

    /// Each `stash …` command of a Markdown file: in a line of a code block,
    /// or in an inline code span, which can wrap to the next line.
    fn commands(markdown: &str) -> Vec<Vec<String>> {
        let mut fenced = false;
        let mut lines = Vec::new();
        let mut prose = String::new();
        for line in markdown.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
            } else if fenced {
                lines.push(line.to_string());
            } else {
                prose.push_str(line);
                prose.push(' ');
            }
        }
        lines.extend(prose.split('`').skip(1).step_by(2).map(str::to_string));
        lines
            .iter()
            .filter_map(|text| {
                let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
                let start = words.iter().position(|word| word == "stash")?;
                Some(words[start..].to_vec())
            })
            .filter(|words| words.len() > 1)
            .collect()
    }

    /// Why `words` (`stash` and its arguments) is not a command of the binary.
    fn fault(root: &clap::Command, words: &[String]) -> Option<String> {
        let has_long = |command: &clap::Command, name: &str| {
            command
                .get_arguments()
                .any(|arg| arg.get_long() == Some(name))
        };
        let mut command = root;
        let mut positional = false;
        for word in &words[1..] {
            if ["|", "&&", ";", ">", "<", "2>&1"].contains(&word.as_str()) {
                break;
            }
            if let Some(flag) = word.strip_prefix("--") {
                let name = flag.split('=').next().unwrap_or_default();
                let name = name.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
                if !name.is_empty() && !has_long(command, name) && !has_long(root, name) {
                    return Some(format!("`{}` has no flag --{name}", command.get_name()));
                }
            } else if word.starts_with('-') {
                continue;
            } else if let Some(sub) = command.find_subcommand(word).filter(|_| !positional) {
                command = sub;
            } else if command.has_subcommands()
                && !positional
                && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            {
                return Some(format!("`{}` has no subcommand {word}", command.get_name()));
            } else {
                positional = true;
            }
        }
        None
    }

    #[test]
    fn each_stash_command_in_the_user_skills_names_a_real_command_and_flag() {
        let mut root = Cli::command();
        root.build();
        let skills = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills");
        let mut files = Vec::new();
        skill_files(&skills, &mut files);
        assert!(!files.is_empty(), "no SKILL.md under {}", skills.display());
        let mut faults = Vec::new();
        for file in &files {
            for words in commands(&std::fs::read_to_string(file).unwrap()) {
                if let Some(why) = fault(&root, &words) {
                    faults.push(format!("{}: `{}`: {why}", file.display(), words.join(" ")));
                }
            }
        }
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    }

    #[test]
    fn the_skill_check_finds_a_wrong_subcommand_and_a_removed_flag() {
        let mut root = Cli::command();
        root.build();
        let markdown = "Run `stash attach NAME DIR --with-mcp`, then\n`stash attach\nNAME DIR`.\n\
            ```sh\nAWS_PROFILE=p stash mounts\n```\n";
        let found = commands(markdown);
        assert_eq!(found.len(), 3, "{found:?}");
        let faults: Vec<_> = found
            .iter()
            .filter_map(|words| fault(&root, words))
            .collect();
        assert_eq!(
            faults,
            [
                "`stash` has no subcommand mounts",
                "`attach` has no flag --with-mcp"
            ]
        );
    }
}
