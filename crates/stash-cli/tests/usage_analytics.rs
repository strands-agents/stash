//! No daemon here sends a ping: each `create` makes a mount that waits for
//! `bind`, so no mount becomes ready, and a daemon sends nothing in its first
//! five minutes.

mod binary;
mod common;
mod scratch;

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use common::{output_text, scratch_dir};
use scratch::Removed;

const NOTICE: &str = "Stash sends anonymous usage analytics";

/// Unlike `common::run_local`, this removes `CI` and `DO_NOT_TRACK`.
fn run(state: &Path, env: &[(&str, &str)], args: &[&str]) -> io::Result<(i32, String)> {
    let mut command = binary::stash_command();
    command
        .env_remove("DO_NOT_TRACK")
        .args(args)
        .env("STASH_DATA_ROOT", state.join("data"))
        .env("STASH_CONTROL_ROOT", state.join("control"))
        .env_remove("CI")
        .env_remove("DO_NOT_TRACK")
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("XDG_RUNTIME_DIR");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output()?;
    Ok((output.status.code().unwrap_or(-1), output_text(&output)))
}

fn state_after(state: &Path, env: &[(&str, &str)], verb: &str) -> io::Result<String> {
    let (code, text) = run(state, env, &["usage-analytics", verb])?;
    assert_eq!(code, 0, "{verb}: {text}");
    Ok(text)
}

fn state_json(state: &Path) -> std::path::PathBuf {
    state
        .join("data")
        .join("usage-analytics")
        .join("state.json")
}

fn stop_daemon(state: &Path) -> io::Result<()> {
    let (code, text) = common::run_local(state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    Ok(())
}

#[test]
fn disable_with_no_daemon_starts_one_that_records_off_and_enable_turns_it_on() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let text = state_after(&state, &[], "disable")?;
    assert!(text.contains("Disabled usage analytics"), "{text}");
    assert!(state.join("data").join("daemon.lock").exists(), "{text}");
    let recorded = fs::read_to_string(state_json(&state))?;
    let text = state_after(&state, &[], "status")?;
    assert!(text.contains("usage analytics: off (disabled)"), "{text}");
    let text = state_after(&state, &[], "enable")?;
    assert!(text.contains("Enabled usage analytics"), "{text}");
    stop_daemon(&state)?;

    assert!(recorded.contains(r#""reason":"disabled""#), "{recorded}");
    assert!(!recorded.contains("next_send_at"), "{recorded}");
    Ok(())
}

#[test]
fn enable_in_a_shell_with_do_not_track_or_ci_exits_1_and_changes_nothing() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());
    state_after(&state, &[], "disable")?;
    let before = fs::read_to_string(state_json(&state))?;

    for (variable, value) in [("DO_NOT_TRACK", "1"), ("CI", "true")] {
        let (code, text) = run(&state, &[(variable, value)], &["usage-analytics", "enable"])?;
        assert_eq!(code, 1, "{text}");
        let says = format!(
            "usage analytics is still off: {variable} is set in this shell. Unset it, then run \
             `stash usage-analytics enable` again."
        );
        assert!(text.contains(&says), "{text}");
    }
    let after = fs::read_to_string(state_json(&state))?;
    stop_daemon(&state)?;

    assert_eq!(before, after);
    Ok(())
}

#[test]
fn status_shows_the_variable_that_the_daemon_recorded_also_after_it_is_unset() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let (code, text) = run(&state, &[("DO_NOT_TRACK", "1")], &["daemon", "start"])?;
    assert_eq!(code, 0, "{text}");
    assert!(!text.contains(NOTICE), "{text}");
    let unset = state_after(&state, &[], "status")?;
    stop_daemon(&state)?;

    assert!(
        unset.contains("usage analytics: off (DO_NOT_TRACK was set)"),
        "{unset}"
    );
    Ok(())
}

#[test]
fn status_names_a_file_that_does_not_parse_and_a_file_of_a_newer_stash() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());
    fs::create_dir_all(state.join("data").join("usage-analytics"))?;

    fs::write(state_json(&state), "{")?;
    let text = state_after(&state, &[], "status")?;
    assert!(
        text.contains("usage analytics: off (state.json does not parse)"),
        "{text}"
    );

    fs::write(state_json(&state), r#"{"v":2,"analytics":"on"}"#)?;
    let text = state_after(&state, &[], "status")?;
    assert!(
        text.contains("usage analytics: off (state.json is from a newer Stash)"),
        "{text}"
    );
    let (code, text) = run(&state, &[], &["usage-analytics", "disable"])?;
    stop_daemon(&state)?;

    assert_eq!(code, 1, "{text}");
    assert!(text.contains("upgrade Stash"), "{text}");
    assert_eq!(
        fs::read_to_string(state_json(&state))?,
        r#"{"v":2,"analytics":"on"}"#
    );
    Ok(())
}

/// The output of `create` for a mount that waits for `bind`.
fn create_text(state: &Path) -> io::Result<String> {
    fs::create_dir_all(state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n\n[sources.team]\nkind = \"mcp\"\n\
             description = \"${{team}}\"\ncommand = \"/nonexistent/stash-test-server\"\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let config = config.display().to_string();
    let (code, text) = run(state, &[], &["create", "demo", "--config", &config])?;
    assert_eq!(code, 0, "create failed:\n{text}");
    Ok(text)
}

#[test]
fn create_prints_the_notice_only_while_usage_analytics_is_on() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let on = create_text(&state)?;
    state_after(&state, &[], "disable")?;
    let off = create_text(&state)?;
    let (stopped, stop) = common::run_local(&state, &["daemon", "stop"])?;

    assert_eq!(stopped, 0, "daemon stop failed:\n{stop}");
    assert!(on.contains(NOTICE), "{on}");
    assert!(on.contains("stash usage-analytics disable"), "{on}");
    assert!(!off.contains(NOTICE), "{off}");
    Ok(())
}

#[test]
fn daemon_start_prints_the_notice_only_while_usage_analytics_is_on() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let (code, on) = run(&state, &[], &["daemon", "start"])?;
    state_after(&state, &[], "disable")?;
    let (again, off) = run(&state, &[], &["daemon", "start"])?;
    let (stopped, stop) = common::run_local(&state, &["daemon", "stop"])?;

    assert_eq!((code, again, stopped), (0, 0, 0), "{on}{off}{stop}");
    assert!(on.contains(NOTICE), "{on}");
    assert!(on.contains("which agent harnesses are attached"), "{on}");
    assert!(!off.contains(NOTICE), "{off}");
    Ok(())
}

#[test]
fn the_binary_that_the_other_tests_run_has_usage_analytics_off() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let control = state.join("control");
    fs::create_dir_all(&state)?;
    fs::DirBuilder::new().mode(0o700).create(&control)?;
    let output = binary::stash_command()
        .args(["usage-analytics", "status"])
        .env("STASH_DATA_ROOT", state.join("data"))
        .env("STASH_CONTROL_ROOT", &control)
        .output()?;

    let text = output_text(&output);
    assert!(text.contains("usage analytics: off"), "{text}");
    Ok(())
}

#[test]
fn a_change_that_cannot_be_saved_is_not_made_and_the_command_says_so() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());
    state_after(&state, &[], "disable")?;
    state_after(&state, &[], "enable")?;
    let folder = state.join("data").join("usage-analytics");
    let before = fs::read_to_string(state_json(&state))?;
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o500))?;

    let disabled = run(&state, &[], &["usage-analytics", "disable"])?;
    let reported = run(&state, &[("DO_NOT_TRACK", "1")], &["daemon", "start"])?;
    let status = state_after(&state, &[], "status");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
    stop_daemon(&state)?;

    let says = "could not update usage analytics:";
    assert_eq!(disabled.0, 1, "{}", disabled.1);
    assert!(disabled.1.contains(says), "{}", disabled.1);
    assert!(
        disabled.1.contains("Fix it and run the command again."),
        "{}",
        disabled.1
    );
    assert_eq!(reported.0, 0, "{}", reported.1);
    assert!(reported.1.contains(says), "{}", reported.1);
    assert!(status?.contains("usage analytics: on"));
    assert_eq!(fs::read_to_string(state_json(&state))?, before);
    Ok(())
}

#[test]
fn status_shows_the_next_ping_from_the_state_file() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());
    fs::create_dir_all(state.join("data").join("usage-analytics"))?;
    let schedule = r#"{"v":1,"analytics":"on","next_send_at":1800000000}"#;
    fs::write(state_json(&state), schedule)?;

    let text = state_after(&state, &[], "status")?;

    assert!(text.contains("next ping: 2027-01-15 08:00 UTC"), "{text}");
    Ok(())
}

#[test]
fn status_sends_nothing_to_a_running_daemon() -> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());
    // The daemon writes only in a private folder.
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state.join("data").join("usage-analytics"))?;
    let on = r#"{"v":1,"analytics":"on"}"#;
    fs::write(state_json(&state), on)?;
    let (code, text) = run(&state, &[], &["daemon", "start"])?;
    assert_eq!(code, 0, "{text}");

    let (code, text) = run(
        &state,
        &[("DO_NOT_TRACK", "1")],
        &["usage-analytics", "status"],
    )?;
    let after = fs::read_to_string(state_json(&state))?;
    stop_daemon(&state)?;

    assert_eq!(code, 0, "{text}");
    assert_eq!(after, on);
    Ok(())
}

#[test]
fn the_notice_prints_when_a_command_starts_the_daemon_and_after_an_enable_from_off()
-> io::Result<()> {
    let state = scratch_dir();
    let _removed = Removed(state.clone());

    let first = create_text(&state)?;
    let second = create_text(&state)?;
    let disabled = state_after(&state, &[], "disable")?;
    let again = state_after(&state, &[], "disable")?;
    let enabled = state_after(&state, &[], "enable")?;
    let on_again = state_after(&state, &[], "enable")?;
    let running = create_text(&state)?;
    stop_daemon(&state)?;
    let restarted = create_text(&state)?;
    stop_daemon(&state)?;

    assert!(
        first.contains(NOTICE),
        "the create that starts the daemon: {first}"
    );
    assert!(
        !second.contains(NOTICE),
        "a create against a running daemon: {second}"
    );
    assert!(disabled.contains("Disabled usage analytics"), "{disabled}");
    assert!(
        again.contains("Unchanged usage analytics, already off"),
        "{again}"
    );
    assert!(enabled.contains("Enabled usage analytics"), "{enabled}");
    assert!(
        enabled.contains(NOTICE),
        "an enable from off shows it: {enabled}"
    );
    assert!(
        on_again.contains("Unchanged usage analytics, already on") && !on_again.contains(NOTICE),
        "{on_again}"
    );
    assert!(!running.contains(NOTICE), "{running}");
    assert!(
        restarted.contains(NOTICE),
        "a create that starts the daemon again: {restarted}"
    );
    Ok(())
}
