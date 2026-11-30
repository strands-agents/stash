//! What the hooks print and how they exit when the daemon asks for a note,
//! and what `stash note save` prints, against a daemon that the test plays.
//! The last test runs a real daemon, with no source.

mod binary;
mod ready;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use stash_daemon::control::{self, CaptureEvent, ControlRequest, ControlResponse};
use stash_sync::Harness;

const STOP: &str = r#"{"session_id":"s-1","cwd":".","hook_event_name":"Stop"}"#;
const TOOL_END: &str = r#"{"session_id":"s-1","cwd":".","hook_event_name":"PostToolUse",
    "transcript_path":"/w/s-1.jsonl","tool_name":"Read"}"#;
const REQUEST: &str = "Notes checkpoint: update this session's notes now if the work since the last \
                       checkpoint holds anything worth recording; otherwise go on with your work.";
const BODY: &str = "## Key facts\n- Run `make lint`.\n";

/// The variable in which the Strands integration gives `stash` the session of
/// its app. The integrations write the same name.
const STRANDS: &str = "STRANDS_SESSION_ID";

/// A new folder with a short path, because a control socket path has a length
/// limit, and the temporary folder of macOS is long.
fn scratch(tag: &str) -> io::Result<PathBuf> {
    let root = PathBuf::from(format!("/tmp/stash-notes-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("control"))?;
    Ok(root)
}

/// A daemon on the control socket under `root` that answers each request with
/// `reply`, until [`Daemon::stop`].
struct Daemon {
    _lock: File,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Vec<control::Command>>,
}

impl Daemon {
    fn start(root: &Path, reply: ControlResponse) -> io::Result<Daemon> {
        std::fs::create_dir_all(root.join("data"))?;
        let lock = File::create(root.join("data/daemon.lock"))?;
        lock.lock()?;
        let socket = root.join("control/control.sock");
        let listener = UnixListener::bind(&socket)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                if let Ok(request) = serde_json::from_str::<ControlRequest>(&line) {
                    asked.push(request.command);
                }
                let mut body = serde_json::to_vec(&reply).unwrap_or_default();
                body.push(b'\n');
                let _ = stream.write_all(&body);
            }
            asked
        });
        Ok(Daemon {
            _lock: lock,
            socket,
            stop,
            thread,
        })
    }

    /// The commands that the daemon got.
    fn stop(self) -> Vec<control::Command> {
        self.stop.store(true, Ordering::SeqCst);
        drop(UnixStream::connect(&self.socket));
        self.thread.join().unwrap_or_default()
    }
}

fn run(root: &Path, args: &[&str], stdin: &str) -> io::Result<Output> {
    run_in_session(root, args, stdin, &[])
}

/// Run `stash` with `session`, the variables that a harness gives the
/// commands of its agent. The session of the harness that runs the test is
/// removed.
fn run_in_session(
    root: &Path,
    args: &[&str],
    stdin: &str,
    session: &[(&str, &str)],
) -> io::Result<Output> {
    let mut command = binary::stash_command();
    for variable in Harness::session_variables() {
        command.env_remove(variable);
    }
    let mut child = command
        .args(args)
        .env("STASH_DATA_ROOT", root.join("data"))
        .env("STASH_CONTROL_ROOT", root.join("control"))
        .env("HOME", root.join("home"))
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("RUST_LOG")
        .envs(session.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // A command that ends before it reads stdin closes the pipe.
    let _ = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("stdin is not piped"))?
        .write_all(stdin.as_bytes());
    child.wait_with_output()
}

fn hook(root: &Path, source: &str, payload: &str) -> io::Result<Output> {
    hook_event(root, "turn-end", source, payload)
}

fn hook_event(root: &Path, event: &str, source: &str, payload: &str) -> io::Result<Output> {
    run(
        root,
        &[
            "hook", "--event", event, "--source", source, "--name", "team",
        ],
        payload,
    )
}

fn queued(request: Option<&str>) -> ControlResponse {
    ControlResponse::Queued {
        queued: true,
        request: request.map(str::to_owned),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn the_tool_end_hook_gives_a_due_request_as_additional_context_on_claude_and_codex()
-> io::Result<()> {
    let root = scratch("due")?;
    let daemon = Daemon::start(&root, queued(Some(REQUEST)))?;
    let context = format!(
        "{{\"hookSpecificOutput\":{{\"additionalContext\":\"{REQUEST}\",\
         \"hookEventName\":\"PostToolUse\"}}}}\n"
    );

    for source in ["claude", "codex"] {
        let out = hook_event(&root, "tool-end", source, TOOL_END)?;
        assert_eq!(
            out.status.code(),
            Some(0),
            "{source}: {}",
            text(&out.stderr)
        );
        assert_eq!(text(&out.stdout), context, "{source}");
    }

    let asked = daemon.stop();
    assert!(
        matches!(&asked[..], [
            control::Command::Capture { name: a, harness: h1, event: e1, .. },
            control::Command::Capture { name: b, harness: h2, event: e2, .. },
        ] if a == "team" && b == "team" && *h1 == Harness::Claude && *h2 == Harness::Codex
            && *e1 == CaptureEvent::ToolEnd && *e2 == CaptureEvent::ToolEnd),
        "{asked:?}"
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn the_turn_end_hook_of_claude_and_codex_never_blocks_the_stop() -> io::Result<()> {
    let root = scratch("no-block")?;
    let daemon = Daemon::start(&root, queued(Some(REQUEST)))?;

    let claude = hook(&root, "claude", STOP)?;
    let codex = hook(&root, "codex", STOP)?;

    daemon.stop();
    assert_eq!(claude.status.code(), Some(0), "{}", text(&claude.stderr));
    assert!(claude.stdout.is_empty(), "{}", text(&claude.stdout));
    assert_eq!(codex.status.code(), Some(0), "{}", text(&codex.stderr));
    assert_eq!(text(&codex.stdout), "{}\n");
    std::fs::remove_dir_all(root)
}

#[test]
fn a_failed_tool_end_hook_exits_0_and_logs_why() -> io::Result<()> {
    let root = scratch("tool-end-fails")?;
    let no_name = &["hook", "--event", "tool-end", "--source", "claude"];

    for (what, out, why) in [
        (
            "no daemon",
            hook_event(&root, "tool-end", "claude", TOOL_END)?,
            "the daemon is not running",
        ),
        (
            "invalid JSON",
            hook_event(&root, "tool-end", "codex", "not json")?,
            "payload is not valid JSON",
        ),
        (
            "no --name",
            run(&root, no_name, TOOL_END)?,
            "requires --name",
        ),
    ] {
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{what}: {stderr}");
        assert!(stderr.contains(why), "{what}: {stderr}");
        assert!(out.stdout.is_empty(), "{what}: {}", text(&out.stdout));
    }
    std::fs::remove_dir_all(root)
}

/// Write the config of mount `team` with `[extraction]` on, where the hooks
/// read it under the data root of `root`.
fn config_with_extraction(root: &Path) -> io::Result<()> {
    let folder = root.join("data/mounts/team");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(
        folder.join("config.toml"),
        format!(
            "version = 1\nmount_point = {:?}\n[extraction]\nenabled = true\n",
            root.join("mnt").display().to_string()
        ),
    )
}

/// The `additionalContext` of the Claude Code `SessionStart` hook of session
/// `s-1`.
fn session_start_context(root: &Path) -> io::Result<String> {
    let payload = format!(
        r#"{{"session_id":"s-1","cwd":{:?},"hook_event_name":"SessionStart"}}"#,
        root.display().to_string()
    );
    let out = hook_event(root, "session-start", "claude", &payload)?;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let printed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|error| io::Error::other(format!("{error}: {}", text(&out.stdout))))?;
    Ok(printed
        .pointer("/hookSpecificOutput/additionalContext")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// A note of session `s-1` in the mount of `root`, and the folder that holds it.
fn note_of_the_session(root: &Path) -> io::Result<PathBuf> {
    let folder = root.join("mnt/local/memories/s-1");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("build-steps.md"), BODY)?;
    Ok(folder)
}

#[test]
fn a_session_start_with_extraction_names_the_folder_of_the_notes_of_the_session() -> io::Result<()>
{
    let root = scratch("session-start")?;
    config_with_extraction(&root)?;
    let folder = note_of_the_session(&root)?;

    let context = session_start_context(&root)?;

    std::fs::remove_dir_all(&root)?;
    assert!(
        context.starts_with(&format!(
            "Your notes from this conversation are in {}/.",
            folder.display()
        )),
        "{context}"
    );
    Ok(())
}

#[test]
fn the_pointer_comes_before_the_digest_and_both_fit_the_cap() -> io::Result<()> {
    let root = scratch("session-start-cap")?;
    config_with_extraction(&root)?;
    note_of_the_session(&root)?;
    let source = control::SourceMap {
        root: "agentcore-memory/team".into(),
        records: 3,
        folders: vec![control::FolderFiles {
            path: "actor/alice/facts".into(),
            files: 3,
            words: Vec::new(),
        }],
        other_files: 0,
        failures: Vec::new(),
    };
    // Enough sources to fill the cap on their own.
    let maps = vec![control::MountMap {
        name: "team".into(),
        mount_point: root.join("mnt").display().to_string(),
        sources: vec![source; 60],
        words: Vec::new(),
    }];
    let daemon = Daemon::start(&root, ControlResponse::MountMaps { maps })?;

    let context = session_start_context(&root)?;

    daemon.stop();
    std::fs::remove_dir_all(root)?;
    let pointer = context.find("Your notes from this conversation are in ");
    let digest = context.find("## Context mounted at");
    assert_eq!(pointer, Some(0), "{context}");
    assert!(digest.is_some_and(|at| at > 0), "{context}");
    assert!(context.len() <= 4096, "{} bytes", context.len());
    Ok(())
}

#[test]
fn the_pointer_the_digest_and_the_notes_of_earlier_sessions_come_in_that_order_in_the_cap()
-> io::Result<()> {
    let root = scratch("session-start-notes")?;
    config_with_extraction(&root)?;
    note_of_the_session(&root)?;
    let earlier = root.join("mnt/local/memories/s-0");
    std::fs::create_dir_all(&earlier)?;
    std::fs::write(
        earlier.join("release.md"),
        "Release: tag first\n\n## Key facts\n- x\n",
    )?;
    let maps = vec![control::MountMap {
        name: "team".into(),
        mount_point: root.join("mnt").display().to_string(),
        sources: vec![control::SourceMap {
            root: "agentcore-memory/team".into(),
            records: 3,
            folders: Vec::new(),
            other_files: 0,
            failures: Vec::new(),
        }],
        words: Vec::new(),
    }];
    let daemon = Daemon::start(&root, ControlResponse::MountMaps { maps })?;

    let context = session_start_context(&root)?;

    daemon.stop();
    std::fs::remove_dir_all(root)?;
    let at = |text: &str| context.find(text).unwrap_or(usize::MAX);
    assert_eq!(
        at("Your notes from this conversation are in "),
        0,
        "{context}"
    );
    assert!(
        at("## Context mounted at") < at("Notes of earlier sessions, oldest first"),
        "{context}"
    );
    assert!(
        context.contains("\n- release: Release: tag first"),
        "{context}"
    );
    assert!(context.len() <= 4096, "{} bytes", context.len());
    Ok(())
}

#[test]
fn the_capture_hook_prints_the_request_for_kiro() -> io::Result<()> {
    let root = scratch("kiro")?;
    let daemon = Daemon::start(&root, queued(Some(REQUEST)))?;

    let out = hook(&root, "kiro", STOP)?;

    daemon.stop();
    assert_eq!(
        out.status.code(),
        Some(1),
        "Kiro reads exit 1 as \"keep working\""
    );
    assert_eq!(text(&out.stderr), format!("{REQUEST}\n"));
    assert!(out.stdout.is_empty(), "{}", text(&out.stdout));
    std::fs::remove_dir_all(root)
}

#[test]
fn note_save_prints_saved_or_replaced_and_the_path_of_the_note_that_the_daemon_wrote()
-> io::Result<()> {
    let path = "/mnt/team/local/memories/build-steps.md";
    for (replaced, word) in [(false, "Saved"), (true, "Replaced")] {
        let root = scratch(&format!("write-{word}"))?;
        let reply = ControlResponse::NoteSaved {
            path: path.into(),
            replaced,
        };
        let daemon = Daemon::start(&root, reply)?;

        let out = run(
            &root,
            &["note", "save", "team", "--topic", "Build steps"],
            BODY,
        )?;

        let asked = daemon.stop();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), format!("{word} {path}\n"));
        assert!(
            matches!(&asked[..], [control::Command::NoteSave { name, topic, body, session: None }]
                if name == "team" && topic == "Build steps" && body == BODY),
            "{asked:?}"
        );
        std::fs::remove_dir_all(root)?;
    }
    Ok(())
}

#[test]
fn note_save_sends_the_session_that_the_harness_gives_to_the_daemon() -> io::Result<()> {
    let root = scratch("session")?;
    let path = "/mnt/team/local/memories/build-steps.md";
    let reply = ControlResponse::NoteSaved {
        path: path.into(),
        replaced: false,
    };
    let daemon = Daemon::start(&root, reply)?;
    let save = ["note", "save", "team", "--topic", "Build steps"];
    let claude = Harness::Claude.session_variable();

    // Codex that runs inside Claude Code also has the variable of Claude Code.
    let codex = run_in_session(
        &root,
        &save,
        BODY,
        &[
            (Harness::Codex.session_variable(), "s-1"),
            (claude, "outer"),
        ],
    )?;
    let kiro = run_in_session(
        &root,
        &save,
        BODY,
        &[(Harness::Kiro.session_variable(), "k-1")],
    )?;
    let bad = run_in_session(&root, &save, BODY, &[(claude, "../x")])?;

    let asked = daemon.stop();
    assert_eq!(codex.status.code(), Some(0), "{}", text(&codex.stderr));
    assert_eq!(kiro.status.code(), Some(0), "{}", text(&kiro.stderr));
    let sessions: Vec<Option<&str>> = asked
        .iter()
        .map(|command| match command {
            control::Command::NoteSave { session, .. } => session.as_ref().map(|id| id.as_str()),
            _ => Some("not a note save"),
        })
        .collect();
    assert_eq!(
        sessions,
        [Some("s-1"), Some("k-1")],
        "the inner harness wins, and a bad ID never reaches the daemon"
    );
    assert_eq!(
        bad.status.code(),
        Some(1),
        "a session ID that is not one is refused"
    );
    assert!(
        text(&bad.stderr).contains(&format!("{claude} is not a session ID")),
        "{}",
        text(&bad.stderr)
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn note_save_sends_the_session_of_a_strands_app_before_the_session_of_its_harness() -> io::Result<()>
{
    let root = scratch("strands-session")?;
    let path = "/mnt/team/local/memories/st-1/build-steps.md";
    let reply = ControlResponse::NoteSaved {
        path: path.into(),
        replaced: false,
    };
    let daemon = Daemon::start(&root, reply)?;

    // A Strands app that a harness started also has the variable of the harness.
    let out = run_in_session(
        &root,
        &["note", "save", "team", "--topic", "Build steps"],
        BODY,
        &[
            (STRANDS, "st-1"),
            (Harness::Codex.session_variable(), "c-1"),
            (Harness::Claude.session_variable(), "outer"),
        ],
    )?;

    let asked = daemon.stop();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        matches!(&asked[..], [control::Command::NoteSave { session: Some(id), .. }]
            if id.as_str() == "st-1"),
        "the session of the Strands app wins: {asked:?}"
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn a_search_in_a_strands_app_leaves_out_the_notes_of_the_session_of_the_app() -> io::Result<()> {
    let root = scratch("strands-search")?;
    let daemon = Daemon::start(&root, ControlResponse::SearchResults { results: vec![] })?;

    let out = run_in_session(
        &root,
        &["search", "team", "build steps", "--path", "/a/*"],
        "",
        &[
            (STRANDS, "st-1"),
            (Harness::Claude.session_variable(), "outer"),
        ],
    )?;

    let asked = daemon.stop();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        matches!(&asked[..], [control::Command::Search { session: Some(id), .. }]
            if id.as_str() == "st-1"),
        "the search sends the session of the Strands app: {asked:?}"
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn note_save_refuses_a_note_that_fails_its_check_before_it_asks_the_daemon() -> io::Result<()> {
    let root = scratch("refused")?;
    let daemon = Daemon::start(
        &root,
        ControlResponse::NoteSaved {
            path: String::new(),
            replaced: false,
        },
    )?;

    let empty = run(&root, &["note", "save", "team", "--topic", "!!"], BODY)?;
    let large = run(
        &root,
        &["note", "save", "team", "--topic", "Large"],
        &"x".repeat(70_000),
    )?;

    let asked = daemon.stop();
    for (out, why) in [
        (&empty, "gives no file name"),
        (&large, "a note holds at most 16000 characters"),
    ] {
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
        assert!(out.stdout.is_empty());
    }
    assert!(asked.is_empty(), "the daemon got {asked:?}");
    std::fs::remove_dir_all(root)
}

#[test]
fn note_save_with_no_daemon_exits_1() -> io::Result<()> {
    let root = scratch("write-no-daemon")?;

    let out = run(
        &root,
        &["note", "save", "team", "--topic", "Build steps"],
        BODY,
    )?;

    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the daemon is not running"), "{stderr}");
    assert!(
        !root.join("data/daemon.lock").exists(),
        "no daemon was started"
    );
    std::fs::remove_dir_all(root)
}

#[test]
fn kiro_gets_the_request_at_the_stop_with_no_retry() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = scratch("kiro-daemon")?;
    std::fs::set_permissions(root.join("control"), std::fs::Permissions::from_mode(0o700))?;
    // The daemon reads a Kiro session at
    // `~/.kiro/sessions/<workspace hash>/<session id>/messages.jsonl`.
    let transcript = root.join("home/.kiro/sessions/7e40783e29a536e4/s-1/messages.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap_or(&root))?;
    let answer = |id: &str, chars: usize| {
        format!(
            "{}\n",
            serde_json::json!({"id": id, "payload": {"type": "assistant",
                                                     "content": "x".repeat(chars)}})
        )
    };
    std::fs::write(&transcript, answer("a1", 180_000))?;
    let config = root.join("stash.toml");
    std::fs::write(
        &config,
        format!(
            "version = 1\nmount_point = {:?}\nharnesses = [\"kiro\"]\n\
             [extraction]\nenabled = true\n",
            root.join("mnt").display().to_string()
        ),
    )?;
    let cli = |args: &[&str]| {
        run(&root, args, "").map(|out| {
            let code = out.status.code().unwrap_or(-1);
            (code, format!("{}{}", text(&out.stdout), text(&out.stderr)))
        })
    };
    let (code, started) = cli(&["daemon", "start"])?;
    assert_eq!(code, 0, "{started}");
    let config = config.display().to_string();
    let (code, created) = cli(&["create", "team", "--config", &config])?;
    assert_eq!(code, 0, "{created}");
    ready::await_ready(cli, "team")?;

    let first = hook(&root, "kiro", STOP)?;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)?
        .write_all(answer("a2", 400).as_bytes())?;
    let second = hook(&root, "kiro", STOP)?;
    let (code, stopped) = cli(&["daemon", "stop"])?;

    assert_eq!(code, 0, "{stopped}");
    assert_eq!(first.status.code(), Some(1), "{}", text(&first.stderr));
    assert!(
        text(&first.stderr).starts_with(REQUEST),
        "{}",
        text(&first.stderr)
    );
    assert_eq!(
        second.status.code(),
        Some(0),
        "the next stop is no retry: {}",
        text(&second.stderr)
    );
    std::fs::remove_dir_all(root)
}
