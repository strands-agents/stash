//! Create a named mount from the TOML configuration at `--config <path>`.

use stash_daemon::{
    ControlClient,
    configuration::{self, validate_name},
    control::{CreateResult, MountResponse, MountState},
    home::StashHome,
    runtime::SessionPlan,
};
use std::collections::{BTreeMap, BTreeSet};

use crate::output::{field, outln, state_style, status};
use crate::{CreateArgs, bootstrap};

pub fn run(args: CreateArgs, home: &StashHome, session: Option<&SessionPlan>) -> i32 {
    super::exit_code("create: ", run_inner(args, home, session))
}

fn run_inner(
    args: CreateArgs,
    home: &StashHome,
    session: Option<&SessionPlan>,
) -> Result<(), String> {
    if args.global && matches!(args.attach, Some(Some(_))) {
        return Err("`--attach --global` attaches every agent session, so it takes no DIR".into());
    }
    validate_name(&args.name).map_err(|error| error.to_string())?;
    let text = configuration::read_config(&args.config).map_err(|error| error.to_string())?;
    let variables = match session {
        Some(session) => session.prepare_create(&args.name, &text),
        None => configuration::check_create(home, &text),
    }
    .map_err(|error| error.to_string())?;
    let client = ControlClient::new(home.control_socket());
    let already_running = bootstrap::start_and_wait(&client, home)?;
    let create_result = client
        .create_mount(args.name.clone(), text)
        .map_err(|error| error.to_string())?;
    if let Some(values) = session_binding(&variables, args.session_id.as_deref()) {
        client
            .bind(args.name.clone(), values)
            .map_err(|error| error.to_string())?;
    }

    // `create` returns once the daemon has the mount: `stash status` shows when it serves.
    let mount = client
        .status(args.name.clone())
        .map_err(|error| error.to_string())?
        .mount
        .ok_or_else(|| format!("daemon did not admit mount {:?}", args.name))?;
    report(&args, home, create_result, &mount);
    super::usage_analytics::notice(&client, !already_running);
    Ok(())
}

/// Print what the daemon has for the mount, and attach it when asked.
fn report(args: &CreateArgs, home: &StashHome, result: CreateResult, mount: &MountResponse) {
    let style = state_style(mount.state);
    if mount.state == MountState::PendingConfigResolution {
        field("name", &mount.name);
        field("state", format_args!("{style}{}{style:#}", mount.state));
        field("unresolved_config_values", mount.unbound.len());
        outln!(
            "{}",
            configuration::pending_message(&mount.name, &mount.unbound)
        );
        if args.attach.is_some() {
            tracing::warn!(
                "create: mount {:?} waits for its config values, so it is not attached; \
                 run `stash attach {}` after `stash bind`",
                args.name,
                args.name
            );
        }
        return;
    }
    status(
        verb(result),
        format!(
            "{:?} at {}, {style}{}{style:#}",
            mount.name, mount.mount_point, mount.state
        ),
    );
    if mount.state == MountState::Failed {
        tracing::warn!(
            "create: mount {:?} failed: {}; it is not attached",
            args.name,
            mount.error.as_deref().unwrap_or("no reason given")
        );
        return;
    }
    // One-step attach: only when asked. The mount is already valuable on
    // its own, so a failed attach warns but does not fail the create.
    if let Some(directory) = &args.attach {
        let attach = crate::AttachArgs {
            name: args.name.clone(),
            directory: directory.clone().unwrap_or_else(|| ".".into()),
            global: args.global,
            no_mcp: args.no_mcp,
        };
        if crate::commands::attach::attach(attach, home) != 0 {
            tracing::warn!(
                "create: the attach of mount {:?} did not complete; \
                 run `stash attach {}` to retry",
                args.name,
                args.name
            );
        }
    }
}

fn session_binding(
    variables: &BTreeSet<String>,
    session_id: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    let session_id = session_id?;
    variables
        .contains(stash_daemon::runtime::SESSION_ID)
        .then(|| {
            [(
                stash_daemon::runtime::SESSION_ID.to_string(),
                session_id.to_string(),
            )]
            .into_iter()
            .collect()
        })
}

fn verb(result: CreateResult) -> &'static str {
    match result {
        CreateResult::Created => "Created",
        CreateResult::RecoveryStarted => "Restored",
        CreateResult::ExistingReady
        | CreateResult::InitializationInProgress
        | CreateResult::PendingConfigResolution => "Exists",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_attach_with_a_dir_is_refused_before_the_config_is_read() {
        let root = std::env::temp_dir().join(format!("stash-create-global-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let home = StashHome::new(root.join("data")).unwrap();
        let args = CreateArgs {
            name: "m".into(),
            session_id: None,
            config: root.join("missing.toml"),
            attach: Some(Some("./ws".into())),
            global: true,
            no_mcp: false,
        };

        let error = run_inner(args, &home, None).unwrap_err();

        assert!(error.contains("takes no DIR"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_runtime_session_binds_only_an_authored_session_id_variable() {
        assert!(session_binding(&BTreeSet::new(), Some("session-123")).is_none());
        assert_eq!(
            session_binding(
                &BTreeSet::from([stash_daemon::runtime::SESSION_ID.to_string()]),
                Some("session-123")
            ),
            Some(BTreeMap::from([(
                stash_daemon::runtime::SESSION_ID.to_string(),
                "session-123".to_string()
            )]))
        );
    }
}
