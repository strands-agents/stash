pub(crate) mod attach;
pub(crate) mod bind;
pub(crate) mod call;
pub(crate) mod compact;
pub(crate) mod configure;
pub(crate) mod create;
pub(crate) mod daemon;
pub(crate) mod delete;
pub(crate) mod hook;
pub(crate) mod list;
pub(crate) mod mcp;
pub(crate) mod notes;
pub(crate) mod redrive;
pub(crate) mod search;
pub(crate) mod status;
pub(crate) mod tools;
pub(crate) mod update;
pub(crate) mod usage_analytics;

/// The exit code of a command: 0, or 1 when it fails, after `prefix` and the error are logged.
fn exit_code(prefix: &str, result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => {
            tracing::error!("{prefix}{error}");
            1
        }
    }
}

/// The config of mount `name`, or an error when no mount has that name.
fn mount_config(
    home: &stash_daemon::home::StashHome,
    name: &str,
) -> Result<stash_config::MountConfig, String> {
    stash_daemon::configuration::load_named(home, name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("mount {name:?} does not exist"))
}

/// The path of this `stash` binary, which each hook and MCP server that
/// `attach` writes runs.
fn stash_binary() -> Result<String, String> {
    std::env::current_exe()
        .map_err(|e| e.to_string())?
        .into_os_string()
        .into_string()
        .map_err(|_| "stash executable path is not valid UTF-8".to_string())
}
