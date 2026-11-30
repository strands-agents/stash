//! A hook that cannot do its work: it logs why, and exits with the code that
//! its harness reads as a failure, or 0 where a failure would cost the user a
//! turn. No harness runs, and nothing here reaches AWS.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::json;
use stash_tests::mount::scratch_dir;
use stash_tests::{Output, init_logging, stash_command};

/// `stash hook` with `args` and `input` on stdin, in the data root below `root`.
fn hook(root: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = stash_command()
        .arg("hook")
        .args(args)
        .env("STASH_DATA_ROOT", root.join("state"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn stash hook");
    // The hook may exit before it reads all of a large input.
    let _ = child.stdin.take().expect("piped stdin").write_all(input);
    let out = child.wait_with_output().expect("wait for stash hook");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Output {
        code: out.status.code().expect("the hook exited"),
        text,
    }
}

/// A batch of the ingest hook of a Strands app, with one message.
fn batch() -> Vec<u8> {
    json!({
        "version": stash_sync::ingest::INGEST_VERSION,
        "session_id": "s-1",
        "batch_id": "run-1:1",
        "source": "strands",
        "messages": [{ "id": "run-1#1", "role": "USER", "content": "Deploy it." }],
    })
    .to_string()
    .into_bytes()
}

/// One hook that cannot do its work: what it is, its arguments, its stdin,
/// the exit code that its harness gets, and the reason that it logs.
type Case<'a> = (&'a str, &'a [&'a str], &'a [u8], i32, &'a str);

#[test]
fn a_hook_with_arguments_that_do_not_fit_exits_with_its_harness_failure_and_says_why() {
    init_logging();
    let root = scratch_dir();
    let stop = br#"{"hook_event_name":"Stop","session_id":"s-1"}"#;
    let batch = batch();
    let cases: [Case; 5] = [
        (
            "--no-mcp on a Stop hook of Claude Code",
            &[
                "--event", "turn-end", "--source", "claude", "--name", "m", "--no-mcp",
            ],
            stop,
            1,
            "--no-mcp is only for --event session-start --source strands",
        ),
        (
            "--no-mcp on a tool-end hook, which captures nothing",
            &[
                "--event", "tool-end", "--source", "claude", "--name", "m", "--no-mcp",
            ],
            b"{}",
            0,
            "--no-mcp is only for --event session-start --source strands",
        ),
        (
            "a turn-end hook of Strands, which is not a harness",
            &["--event", "turn-end", "--source", "strands", "--name", "m"],
            stop,
            1,
            "--source strands is not a harness",
        ),
        (
            "an ingest hook with no mount",
            &["--event", "ingest", "--source", "strands"],
            &batch,
            1,
            "requires --name <mount>",
        ),
        (
            "an ingest hook of a payload that is not a batch",
            &["--event", "ingest", "--source", "strands", "--name", "m"],
            br#"{"version": 1}"#,
            1,
            "ingest payload is not a valid batch",
        ),
    ];
    let mut wrong = Vec::new();
    for (what, args, input, code, reason) in cases {
        let out = hook(&root, args, input);
        if out.code != code || !out.text.contains(reason) {
            wrong.push(format!(
                "{what}: exit {}, not {code}, or without {reason:?}\n{}",
                out.code, out.text
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[test]
fn an_ingest_hook_of_a_batch_over_the_limit_exits_1_and_names_the_limit() {
    init_logging();
    let root = scratch_dir();
    let large = vec![b' '; 8 * 1024 * 1024 + 1];
    let out = hook(
        &root,
        &["--event", "ingest", "--source", "strands", "--name", "m"],
        &large,
    );
    assert_eq!(out.code, 1, "{}", out.text);
    assert!(
        out.text
            .contains("ingest input exceeds the 8388608-byte limit"),
        "{}",
        out.text
    );
}

#[test]
fn an_ingest_hook_of_a_mount_whose_values_are_not_bound_exits_1_and_says_to_bind() {
    init_logging();
    let root = scratch_dir();
    // A template value with no binding: the mount waits for `bind`, and makes
    // no backend, so it needs no AWS.
    let config: PathBuf = root.join("config.toml");
    fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n\n\
             [sources.memory]\nkind = \"agentcore-memory\"\n\
             arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij\"\n\
             auth = {{ sigv4 = {{}} }}\n\
             write.trajectory.actor = \"${{actorId}}\"\n",
            root.join("mnt").display().to_string()
        ),
    )
    .unwrap();
    let create = stash_command()
        .args(["create", "pending", "--config"])
        .arg(&config)
        .env("STASH_DATA_ROOT", root.join("state"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .output()
        .expect("run stash create");
    assert!(create.status.success(), "{create:?}");

    let out = hook(
        &root,
        &[
            "--event", "ingest", "--source", "strands", "--name", "pending",
        ],
        &batch(),
    );
    stash_command()
        .args(["daemon", "stop"])
        .env("STASH_DATA_ROOT", root.join("state"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .output()
        .expect("stop the daemon");

    assert_eq!(out.code, 1, "{}", out.text);
    assert!(
        out.text
            .contains("the mount takes no batch until `bind` gives each of its values"),
        "{}",
        out.text
    );
}
