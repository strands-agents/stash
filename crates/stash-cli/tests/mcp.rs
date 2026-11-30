//! How `stash mcp` starts: a harness marks a server that exits at once as
//! failed.

mod binary;
mod common;

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::Stdio;

use common::{local_command, output_text, run_local, scratch_dir};

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#;

/// Run `stash mcp name` with an `initialize` on stdin: its exit code, its
/// stdout, and all of its output.
fn mcp(state: &std::path::Path, name: &str) -> io::Result<(i32, String, String)> {
    let control = state.join("control");
    let mut child = local_command(state, &[("STASH_CONTROL_ROOT", &control)])
        .args(["mcp", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // The server can exit before it reads, so a closed pipe is no error.
        let _ = writeln!(stdin, "{INITIALIZE}");
    }
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    Ok((
        output.status.code().unwrap_or(-1),
        stdout,
        output_text(&output),
    ))
}

#[test]
fn stash_mcp_of_a_mount_that_does_not_exist_exits_1_and_answers_no_initialize() -> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;

    let stopped = mcp(&state, "nosuchmount")?;
    let (code, text) = run_local(&state, &["daemon", "start"])?;
    assert_eq!(code, 0, "daemon start failed:\n{text}");
    let running = mcp(&state, "nosuchmount")?;
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    let (code, stdout, text) = stopped;
    assert_eq!(code, 1, "{text}");
    assert!(
        stdout.is_empty(),
        "no answer with the daemon stopped: {stdout}"
    );
    assert!(text.contains("the daemon is not running"), "{text}");
    let (code, stdout, text) = running;
    assert_eq!(code, 1, "{text}");
    assert!(stdout.is_empty(), "no answer for a missing mount: {stdout}");
    assert!(text.contains(r#"no mount named "nosuchmount""#), "{text}");
    Ok(())
}

#[test]
fn stash_mcp_of_a_mount_that_waits_for_bind_answers_initialize() -> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n\n[sources.team]\nkind = \"mcp\"\n\
             description = \"${{team}}\"\ncommand = \"/nonexistent/stash-test-server\"\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let (code, text) = run_local(
        &state,
        &["create", "demo", "--config", &config.to_string_lossy()],
    )?;
    assert_eq!(code, 0, "create failed:\n{text}");

    let served = mcp(&state, "demo")?;
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    let (code, stdout, text) = served;
    assert_eq!(code, 0, "{text}");
    assert!(
        stdout.contains(r#""protocolVersion""#),
        "a mount in any state serves: {stdout}"
    );
    Ok(())
}

#[test]
fn stash_mcp_answers_a_ping_while_initialize_waits_for_a_mount_that_starts() -> io::Result<()> {
    let state = scratch_dir();
    fs::create_dir_all(&state)?;
    let config = state.join("stash.toml");
    // A server that never answers its handshake keeps the mount `starting`.
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n\n[sources.slow]\nkind = \"mcp\"\n\
             description = \"slow\"\ncommand = \"sleep\"\nargs = [\"60\"]\n",
            state.join("mnt").display().to_string()
        ),
    )?;
    let (code, text) = run_local(
        &state,
        &["create", "demo", "--config", &config.to_string_lossy()],
    )?;
    assert_eq!(code, 0, "create failed:\n{text}");

    let control = state.join("control");
    let mut child = local_command(&state, &[("STASH_CONTROL_ROOT", &control)])
        .args(["mcp", "demo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    writeln!(stdin, "{INITIALIZE}")?;
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"ping"}}"#)?;
    let mut first = String::new();
    BufReader::new(child.stdout.take().expect("stdout is piped")).read_line(&mut first)?;
    let (_, status) = run_local(&state, &["status", "demo"])?;
    let _ = child.kill();
    let _ = child.wait();
    let _ = run_local(&state, &["daemon", "stop"]);
    let _ = fs::remove_dir_all(&state);

    assert!(
        status.contains("starting"),
        "the mount still starts: {status}"
    );
    assert!(
        first.contains(r#""id":2"#),
        "the ping is answered while initialize waits: {first}"
    );
    Ok(())
}
