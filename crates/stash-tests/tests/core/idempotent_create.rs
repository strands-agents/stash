use std::fs;
use std::thread;

use stash_tests::mount::scratch_dir;
use stash_tests::stash_command;

fn run(state: &std::path::Path, args: &[&str]) -> (i32, String) {
    let control = state
        .parent()
        .expect("the state has a scratch parent")
        .join("control");
    let output = stash_command()
        .args(args)
        .env("STASH_DATA_ROOT", state)
        .env("STASH_CONTROL_ROOT", control)
        .output()
        .expect("run stash");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.code().expect("stash exited normally"), text)
}

fn assert_pending(text: &str) {
    assert!(text.contains("name: runtime-memory"), "{text}");
    assert!(text.contains("state: pending_config_resolution"), "{text}");
    assert!(text.contains("unresolved_config_values: 1"), "{text}");
}

#[test]
fn create_is_an_idempotent_daemon_backed_ensure() {
    let root = scratch_dir();
    let state = root.join("state");
    let mount_point = root.join("projection");
    let original = root.join("original.toml");
    let equivalent = root.join("equivalent.toml");
    let different = root.join("different.toml");
    fs::create_dir_all(&state).unwrap();

    fs::write(
        &original,
        format!(
            r#"
version = 1
mount_point = "{}"
refresh_interval_seconds = 1000

[sources.memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij"
auth = {{ sigv4 = {{}} }}
write.trajectory.actor = "${{actorId}}"
"#,
            mount_point.display()
        ),
    )
    .unwrap();
    fs::write(
        &equivalent,
        format!(
            r#"# Comments, table syntax, whitespace, and key order do not redefine the
# mount: the same decimal value and the same template resolve to the same
# fingerprint.
version = 0x1
mount_point = '{}'

refresh_interval_seconds = 1_000   # the same number, spelled differently

  [sources.memory]
  kind = "agentcore-memory"
  write.trajectory.actor = "${{actorId}}"
  arn = 'arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij'
  auth = {{ sigv4 = {{}} }}
"#,
            mount_point.display()
        ),
    )
    .unwrap();
    fs::write(
        &different,
        format!(
            r#"
version = 1
mount_point = "{}"
refresh_interval_seconds = 1000

[sources.memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-abcdefghij"
auth = {{ sigv4 = {{}} }}
write.trajectory.actor = "${{userId}}"
"#,
            mount_point.display()
        ),
    )
    .unwrap();

    let state_text = state.to_string_lossy().into_owned();
    let original_text = original.to_string_lossy().into_owned();
    let equivalent_text = equivalent.to_string_lossy().into_owned();
    let different_text = different.to_string_lossy().into_owned();

    let (code, text) = run(
        &state,
        &["create", "runtime-memory", "--config", &original_text],
    );
    assert_eq!(code, 0, "first create failed:\n{text}");
    assert_pending(&text);

    let mut callers = Vec::new();
    for _ in 0..4 {
        let state = state.clone();
        let equivalent = equivalent_text.clone();
        callers.push(thread::spawn(move || {
            run(
                &state,
                &["create", "runtime-memory", "--config", &equivalent],
            )
        }));
    }
    for caller in callers {
        let (code, text) = caller.join().expect("create caller panicked");
        assert_eq!(code, 0, "concurrent ensure failed:\n{text}");
        assert_pending(&text);
    }

    let (code, text) = run(
        &state,
        &["create", "runtime-memory", "--config", &different_text],
    );
    assert_eq!(code, 1, "a redefinition unexpectedly succeeded:\n{text}");
    assert!(
        text.contains(
            "mount already exists with a different configuration; \
             delete it with `--remove-data` before redefining it"
        ),
        "{text}"
    );

    let (code, text) = run(&state, &["daemon", "stop"]);
    assert_eq!(code, 0, "daemon stop failed:\n{text}");

    let (code, text) = run(
        std::path::Path::new(&state_text),
        &["create", "runtime-memory", "--config", &equivalent_text],
    );
    assert_eq!(code, 0, "create after daemon restart failed:\n{text}");
    assert_pending(&text);

    let (code, text) = run(&state, &["daemon", "stop"]);
    assert_eq!(code, 0, "final daemon stop failed:\n{text}");
    fs::remove_dir_all(root).unwrap();
}
