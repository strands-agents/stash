//! The `SessionStart` hook warms its mount from the prose of the session's
//! folder, and tells the session what the mount holds. A `MockGateway` fronts
//! the memory, so the test needs no AWS.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::json;
use stash_tests::mock_gateway::{MockGateway, Record};
use stash_tests::mount::{Mount, md_files};
use stash_tests::{init_logging, stash_command};

const LISTED: &str = "/actor/e2e/facts/";
const SEARCH_ONLY: &str = "/actor/e2e/notes/";
const README: &str = "Notes on the payments service migration.";
const FOUND: &str = "The payments service moves to arm64 in March.";

/// The hook's exit code and its stdout, for the harness `source`.
fn session_start(mount: &Mount, source: &str) -> (i32, String) {
    let mut child = stash_command()
        .args(["hook", "--event", "session-start", "--source", source])
        .args(["--name", mount.name()])
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn stash hook");
    let payload = json!({
        "hook_event_name": "SessionStart",
        "cwd": mount.project().to_string_lossy(),
    });
    child
        .stdin
        .take()
        .expect("the hook's stdin is piped")
        .write_all(payload.to_string().as_bytes())
        .expect("write the hook payload");
    let out = child.wait_with_output().expect("wait for stash hook");
    (
        out.status.code().expect("the hook was killed by a signal"),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn a_session_start_reports_the_mount_and_warms_it_from_the_workspace_prose() {
    init_logging();
    let gateway = MockGateway::start();
    gateway.remember(vec![
        Record {
            id: "mem-listed".to_string(),
            namespace: LISTED.to_string(),
            text: "The user prefers short status updates.".to_string(),
            listed: true,
            answers: Vec::new(),
        },
        Record {
            id: "mem-payments".to_string(),
            namespace: SEARCH_ONLY.to_string(),
            text: FOUND.to_string(),
            listed: false,
            answers: vec!["payments".to_string()],
        },
    ]);
    let mut mount = Mount::builder()
        .source(
            gateway
                .memory_source("memory")
                .hydrating(LISTED)
                .hydrating_at_most(SEARCH_ONLY, 0),
        )
        .start();
    let listed = mount.namespace_dir(LISTED);
    mount.await_ready(&listed, |dir| !md_files(dir).is_empty());
    fs::write(mount.project().join("README.md"), README).expect("write the README");

    let (code, stdout) = session_start(&mount, "claude");

    assert_eq!(code, 0, "a hook never fails a session\n{stdout}");
    assert!(
        stdout.contains("additionalContext") && stdout.contains("agentcore-memory/memory/"),
        "the digest names the source of the mount\n{stdout}"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let on_disk = || {
        mount
            .files()
            .iter()
            .any(|file| fs::read_to_string(file).is_ok_and(|body| body.contains(FOUND)))
    };
    while !on_disk() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        gateway
            .retrievals()
            .iter()
            .any(|(_, query)| query.contains(README)),
        "the README is a query to the memory: {:?}",
        gateway.retrievals()
    );
    assert!(
        on_disk(),
        "the warm-up puts its hit in the mount\n{}",
        mount.tree()
    );
}

/// The Strands hook's exit code and its stdout. A Strands app has no harness
/// payload, so the hook gets no stdin.
fn strands_session_start(mount: &Mount) -> (i32, String) {
    strands_session_start_at(&mount.data_root(), mount.control_root(), mount.name())
}

fn strands_session_start_at(data_root: &Path, control_root: &Path, name: &str) -> (i32, String) {
    let out = stash_command()
        .args(["hook", "--event", "session-start", "--source", "strands"])
        .args(["--name", name])
        .env("STASH_DATA_ROOT", data_root)
        .env("STASH_CONTROL_ROOT", control_root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("run stash hook");
    (
        out.status.code().expect("the hook was killed by a signal"),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// A mount with one listed memory record, hydrated and served.
fn a_mount_with_one_memory(gateway: &MockGateway) -> Mount {
    gateway.remember(vec![Record {
        id: "mem-listed".to_string(),
        namespace: LISTED.to_string(),
        text: "The user prefers short status updates.".to_string(),
        listed: true,
        answers: Vec::new(),
    }]);
    let mut mount = Mount::builder()
        .source(gateway.memory_source("memory").hydrating(LISTED))
        .start();
    let listed = mount.namespace_dir(LISTED);
    mount.await_ready(&listed, |dir| !md_files(dir).is_empty());
    mount
}

#[test]
fn codex_gets_the_digest_as_json_and_kiro_as_text() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = a_mount_with_one_memory(&gateway);

    let (code, stdout) = session_start(&mount, "codex");
    assert_eq!(code, 0, "{stdout}");
    let out: serde_json::Value =
        serde_json::from_str(&stdout).expect("the Codex hook prints one JSON object");
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let context = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default();
    assert!(
        context.contains("agentcore-memory/memory/"),
        "the digest names the source of the mount\n{stdout}"
    );

    let (code, stdout) = session_start(&mount, "kiro");
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("agentcore-memory/memory/"),
        "the digest names the source of the mount\n{stdout}"
    );
    assert!(
        serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
        "Kiro gets plain text\n{stdout}"
    );
}

#[test]
fn a_strands_session_start_prints_the_steering_and_the_digest_as_plain_text() {
    init_logging();
    let gateway = MockGateway::start();
    let mount = a_mount_with_one_memory(&gateway);

    let (code, stdout) = strands_session_start(&mount);

    assert_eq!(code, 0, "a hook never fails a session\n{stdout}");
    assert!(
        stdout.contains("the `stash` MCP server"),
        "the steering that `attach` writes for a harness with MCP is there\n{stdout}"
    );
    let steering_end = stdout.find("<!-- END strands-stash -->");
    let digest = stdout.find("## Context mounted at");
    assert!(
        steering_end.is_some() && digest.is_some() && steering_end < digest,
        "the steering comes first, then the digest\n{stdout}"
    );
    assert!(
        stdout.contains("agentcore-memory/memory/"),
        "the digest names the source of the mount\n{stdout}"
    );
    assert!(
        !stdout.contains("hookSpecificOutput"),
        "a Strands app gets the text itself, not Claude's JSON envelope\n{stdout}"
    );
}

#[test]
fn a_strands_session_start_prints_nothing_for_a_mount_that_is_not_served() {
    init_logging();
    let gateway = MockGateway::start();
    let mut mount = Mount::builder()
        .source(gateway.memory_source("memory").hydrating(LISTED))
        .start();
    let listed = mount.namespace_dir(LISTED);
    mount.await_ready(&listed, |_| true);

    // A mount that waits for `bind` is not served.
    let pending_root = std::env::temp_dir().join(format!("stash-pending-{}", std::process::id()));
    fs::create_dir_all(&pending_root).expect("make the pending folder");
    let config = pending_root.join("pending.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\n\n[sources.m]\nkind = \"agentcore-memory\"\n\
             arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/example-memory-0123456789\"\n\
             auth = {{ sigv4 = {{}} }}\n\
             write.trajectory.actor = \"${{actorId}}\"\n",
            pending_root.join("mnt").to_string_lossy()
        ),
    )
    .expect("write the pending config");
    let created = stash_command()
        .args(["create", "pending", "--config"])
        .arg(&config)
        .env("STASH_DATA_ROOT", mount.data_root())
        .env("STASH_CONTROL_ROOT", mount.control_root())
        .output()
        .expect("run stash create");
    assert!(
        created.status.success(),
        "create a pending mount: {created:?}"
    );

    let no_daemon = std::env::temp_dir().join(format!("stash-nodaemon-{}", std::process::id()));
    for (case, (code, stdout)) in [
        (
            "an unknown mount",
            strands_session_start_at(&mount.data_root(), mount.control_root(), "nope"),
        ),
        (
            "a mount that waits for bind",
            strands_session_start_at(&mount.data_root(), mount.control_root(), "pending"),
        ),
        (
            "no daemon",
            strands_session_start_at(
                &no_daemon.join("data"),
                &no_daemon.join("control"),
                "memory",
            ),
        ),
    ] {
        assert_eq!(code, 0, "{case}: a hook never fails a session");
        assert!(
            stdout.is_empty(),
            "{case}: the store must see no session context\n{stdout}"
        );
    }
    let _ = fs::remove_dir_all(&pending_root);
    let _ = fs::remove_dir_all(&no_daemon);
}
