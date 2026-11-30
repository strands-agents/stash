//! Stash process entry point; argument parsing and command dispatch stay in the CLI.
mod args;
mod bootstrap;
mod commands;
mod harness;
mod logging;
mod output;
#[cfg(test)]
mod test_config;

use std::io::IsTerminal;

pub(crate) use args::{
    AttachArgs, BindArgs, CompactArgs, ConfigureArgs, CreateArgs, DeleteArgs, DetachArgs, HookArgs,
    HookEvent, McpArgs, NoteSaveArgs, RedriveArgs, SearchArgs, Source, StatusArgs, ToolCallArgs,
    ToolListArgs, UpdateArgs,
};
use args::{Cli, Command, DaemonCommand, NoteCommand, ToolCommand, UsageAnalyticsCommand};
use clap::Parser;
use commands::{
    attach, bind, call, compact, configure, create, daemon, delete, hook, list, mcp, notes,
    redrive, search, status, tools, update, usage_analytics,
};

fn main() -> std::process::ExitCode {
    // Parse by hand rather than `Cli::parse()`: clap's default exits the process
    // with code 2 on any parse failure, and some harnesses treat a hook's exit 2
    // as "abort the turn". A malformed hook invocation exits 1, not 2.
    // Help and version are a successful request for output, so they stay 0.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            let code = match error.kind() {
                clap::error::ErrorKind::DisplayHelp
                | clap::error::ErrorKind::DisplayVersion
                | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => 0,
                _ => 1,
            };
            return std::process::ExitCode::from(code);
        }
    };
    let recorders = stash_telemetry::Recorders::default();
    let serves = matches!(cli.command, Command::Daemon(DaemonCommand::Run));
    let foreground_daemon = serves && std::io::stderr().is_terminal();
    let mut logging = logging::init(&cli.log_filter(), serves.then_some(&recorders));
    let session = runtime_session(&cli.command);
    // Only `daemon start` carries a `--data-root`: it is the command whose job
    // is to bring the daemon up at a chosen root. When present it wins over the
    // environment, and the daemon this process spawns is handed the resolved
    // root explicitly (`bootstrap::spawn_daemon`), so the two agree on it.
    // Every other command — including `create`, a client action against a
    // daemon that already owns a root — finds it from STASH_DATA_ROOT or
    // the default.
    let data_root = match &cli.command {
        Command::Daemon(DaemonCommand::Start(args)) => args.data_root.clone(),
        _ => None,
    };
    let home = session
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|session| {
            session
                .as_ref()
                .map(|session| Ok::<_, String>(session.home().clone()))
                .unwrap_or_else(|| {
                    stash_daemon::home::StashHome::resolve(data_root)
                        .map_err(|error| error.to_string())
                })
        })
        .and_then(|home| {
            home.verify_control_owner()
                .map_err(|error| error.to_string())?;
            Ok(home)
        });
    if serves
        && !foreground_daemon
        && let Ok(home) = &home
    {
        logging.redirect_daemon_output(home);
    }
    let session = match session {
        Ok(session) => session,
        Err(error) => {
            tracing::error!("could not resolve the AgentCore Runtime session: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let home = match home {
        Ok(home) => home,
        Err(error) => {
            tracing::error!("could not resolve the Stash data-root: {error}");
            let code = match &cli.command {
                Command::Hook(args) => hook::failure_code(args),
                _ => 1,
            };
            return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    };
    let code = match cli.command {
        Command::Daemon(DaemonCommand::Start(_)) => daemon::start(&home),
        Command::Daemon(DaemonCommand::Stop) => daemon::stop(&home),
        Command::Daemon(DaemonCommand::Status) => daemon::status(&home),
        // This is the secret command we call to spawn the daemon in the background
        Command::Daemon(DaemonCommand::Run) => stash_daemon::run(home, recorders),
        Command::Configure(args) => configure::run(args, &home),
        Command::Create(args) => create::run(args, &home, session.as_ref()),
        Command::Bind(args) => bind::run(args, &home),
        Command::Update(args) => update::run(args, &home),
        Command::Delete(args) => delete::run(args, &home),
        Command::Attach(args) => attach::attach(args, &home),
        Command::Detach(args) => attach::detach(args, &home),
        Command::Ls => list::run(&home),
        Command::Status(args) => status::run(args, &home),
        Command::Search(args) => search::run(args, &home),
        Command::Tool(ToolCommand::List(args)) => tools::run(args, &home),
        Command::Tool(ToolCommand::Call(args)) => call::run(args, &home),
        Command::Mcp(args) => mcp::run(args, &home),
        Command::Redrive(args) => redrive::run(args, &home),
        Command::Hook(args) => hook::run(args, std::io::stdin(), &home),
        Command::Compact(args) => compact::run(args, &home),
        Command::Note(NoteCommand::Save(args)) => notes::save(args, &home),
        Command::UsageAnalytics(UsageAnalyticsCommand::Disable) => usage_analytics::disable(&home),
        Command::UsageAnalytics(UsageAnalyticsCommand::Enable) => usage_analytics::enable(&home),
        Command::UsageAnalytics(UsageAnalyticsCommand::Status) => usage_analytics::status(&home),
    };
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

fn runtime_session(
    command: &Command,
) -> Result<Option<stash_daemon::runtime::SessionPlan>, String> {
    let runtime = stash_daemon::runtime::is_agentcore();
    validate_runtime_command(command, runtime)?;
    if !runtime {
        return Ok(None);
    }
    let Some(session_id) = runtime_session_id(command, runtime)? else {
        return Ok(None);
    };
    stash_daemon::runtime::SessionPlan::from_environment(session_id)
        .map(Some)
        .map_err(|error| error.to_string())
}

fn validate_runtime_command(command: &Command, runtime: bool) -> Result<(), String> {
    if runtime
        && matches!(
            command,
            Command::Daemon(DaemonCommand::Start(args)) if args.data_root.is_some()
        )
    {
        return Err(
            "`daemon start --data-root` is not supported on AgentCore Runtime; \
             start the session with `stash create NAME --session-id ID --config PATH`"
                .to_string(),
        );
    }
    Ok(())
}

fn runtime_session_id(command: &Command, runtime: bool) -> Result<Option<&str>, String> {
    let session_id = match command {
        Command::Create(args) => args.session_id.as_deref(),
        _ => None,
    };
    if !runtime {
        return Ok(session_id);
    }
    match command {
        Command::Create(_) => session_id
            .map(Some)
            .ok_or_else(|| "create requires --session-id on AgentCore Runtime".to_string()),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod runtime_session_tests {
    use super::*;

    fn command(args: &[&str]) -> Command {
        Cli::try_parse_from(args).unwrap().command
    }

    #[test]
    fn runtime_create_requires_one_session_id_and_local_create_accepts_it() {
        let missing = command(&["stash", "create", "memory", "--config", "stash.toml"]);
        assert!(runtime_session_id(&missing, true).is_err());

        let supplied = command(&[
            "stash",
            "create",
            "memory",
            "--session-id",
            "session-123",
            "--config",
            "stash.toml",
        ]);
        assert_eq!(
            runtime_session_id(&supplied, true).unwrap(),
            Some("session-123")
        );
        assert_eq!(
            runtime_session_id(&supplied, false).unwrap(),
            Some("session-123")
        );
    }

    #[test]
    fn local_commands_without_a_session_id_keep_the_existing_resolution() {
        let create = command(&["stash", "create", "memory", "--config", "stash.toml"]);
        let status = command(&["stash", "status", "memory"]);

        assert_eq!(runtime_session_id(&create, false).unwrap(), None);
        assert_eq!(runtime_session_id(&status, false).unwrap(), None);
    }

    #[test]
    fn runtime_rejects_an_explicit_daemon_data_root() {
        let command = command(&["stash", "daemon", "start", "--data-root", "/tmp/stash"]);

        let error = validate_runtime_command(&command, true).unwrap_err();

        assert!(error.contains("not supported on AgentCore Runtime"));
    }
}
