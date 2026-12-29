//! The exit code of a hook that fails, for each harness.

mod binary;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

const PAYLOAD: &[u8] = br#"{"session_id":"s-1","cwd":".","hook_event_name":"Stop"}"#;

/// One way that a hook fails when no daemon runs.
struct Failure {
    what: &'static str,
    name: Option<&'static str>,
    stdin: &'static [u8],
    control_root_too_long: bool,
    why: &'static str,
}

const INVALID_JSON: Failure = Failure {
    what: "invalid JSON",
    name: Some("team"),
    stdin: b"not json",
    control_root_too_long: false,
    why: "payload is not valid JSON",
};

const FAILURES: [Failure; 5] = [
    Failure {
        what: "no daemon",
        name: Some("team"),
        stdin: PAYLOAD,
        control_root_too_long: false,
        why: "the daemon is not running",
    },
    Failure {
        what: "unreadable stdin",
        name: Some("team"),
        stdin: b"\xff\xfe",
        control_root_too_long: false,
        why: "could not read payload from stdin",
    },
    INVALID_JSON,
    Failure {
        what: "no --name",
        name: None,
        stdin: PAYLOAD,
        control_root_too_long: false,
        why: "requires --name",
    },
    Failure {
        what: "a data root that does not resolve",
        name: Some("team"),
        // The hook exits before it reads stdin, so a write could fail with EPIPE.
        stdin: b"",
        control_root_too_long: true,
        why: "could not resolve the Stash data-root",
    },
];

/// A folder under `/tmp`: the temporary folder of macOS is so long that the
/// control socket under it does not fit a socket address.
fn scratch(tag: &str) -> io::Result<PathBuf> {
    let root = Path::new("/tmp").join(format!("stash-hook-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

fn fire(root: &Path, event: &str, source: &str, failure: &Failure) -> io::Result<Output> {
    let mut args = vec!["hook", "--event", event, "--source", source];
    if let Some(name) = failure.name {
        args.extend(["--name", name]);
    }
    let control_root = if failure.control_root_too_long {
        root.join("c".repeat(120))
    } else {
        root.join("control")
    };
    let mut child = binary::stash_command()
        .args(&args)
        .env("STASH_DATA_ROOT", root.join("data"))
        .env("STASH_CONTROL_ROOT", control_root)
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("RUST_LOG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("the hook's stdin is not piped"))?
        .write_all(failure.stdin)?;
    child.wait_with_output()
}

#[test]
fn a_failed_capture_hook_for_kiro_exits_0_and_logs_why() -> io::Result<()> {
    let root = scratch("kiro")?;
    for failure in &FAILURES {
        let out = fire(&root, "turn-end", "kiro", failure)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}: Kiro reads exit 1 as a request for one more turn:\n{stderr}",
            failure.what
        );
        assert!(
            stderr.contains(failure.why),
            "{}: the log must tell why the turn was not captured:\n{stderr}",
            failure.what
        );
        assert!(
            out.stdout.is_empty(),
            "{}: Kiro reads JSON on stdout as a decision:\n{}",
            failure.what,
            String::from_utf8_lossy(&out.stdout)
        );
    }
    std::fs::remove_dir_all(root)
}

#[test]
fn a_failed_capture_hook_for_claude_code_still_exits_1() -> io::Result<()> {
    let root = scratch("claude")?;
    for source in ["claude", "codex"] {
        for failure in &FAILURES {
            let out = fire(&root, "turn-end", source, failure)?;
            assert_eq!(
                out.status.code(),
                Some(1),
                "{source}, {}:\n{}",
                failure.what,
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    std::fs::remove_dir_all(root)
}

#[test]
fn no_mcp_is_refused_on_each_hook_but_a_strands_session_start() -> io::Result<()> {
    let root = scratch("no-mcp")?;
    let no_mcp = |event: &str, source: &str| {
        binary::stash_command()
            .args(["hook", "--event", event, "--source", source])
            .args(["--name", "team", "--no-mcp"])
            .env("STASH_DATA_ROOT", root.join("data"))
            .env("STASH_CONTROL_ROOT", root.join("control"))
            .env_remove("AWS_EXECUTION_ENV")
            .env_remove("STASH_STORAGE_PREFIX")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .output()
    };
    for (event, source) in [
        ("session-start", "claude"),
        ("session-start", "langgraph"),
        ("turn-end", "codex"),
        ("ingest", "strands"),
    ] {
        let out = no_mcp(event, source)?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{event}, {source}:\n{stderr}");
        assert!(
            stderr.contains("--no-mcp is only for"),
            "{event}, {source}: the log names the flag:\n{stderr}"
        );
    }
    // With no daemon, a Strands session start prints nothing and exits 0.
    let out = no_mcp("session-start", "strands")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("--no-mcp is only for"), "{stderr}");
    std::fs::remove_dir_all(root)
}

#[test]
fn a_failed_session_start_hook_for_kiro_still_exits_1() -> io::Result<()> {
    let root = scratch("kiro-session-start")?;
    let out = fire(&root, "session-start", "kiro", &INVALID_JSON)?;
    assert_eq!(
        out.status.code(),
        Some(1),
        "only the capture hook exits 0 on Kiro:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_dir_all(root)
}
