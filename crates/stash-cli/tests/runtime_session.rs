mod binary;
mod common;
mod ready;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use common::{output_text, run_local, scratch_dir};

fn run(state: &Path, args: &[&str]) -> io::Result<(i32, String)> {
    run_with_runtime_dir(state, &state.join("run"), args)
}

fn run_with_runtime_dir(
    state: &Path,
    runtime_dir: &Path,
    args: &[&str],
) -> io::Result<(i32, String)> {
    let output = binary::stash_command()
        .args(args)
        .env("AWS_EXECUTION_ENV", "AWS_BedrockAgentCore_Runtime")
        .env("STASH_STORAGE_PREFIX", state.join("storage"))
        .env("STASH_DATA_ROOT", state.join("ignored-data-root"))
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env_remove("STASH_CONTROL_ROOT")
        .output()?;
    Ok((output.status.code().unwrap_or(-1), output_text(&output)))
}

/// Each config of this file has one memory source that starts with no server:
/// each fetch fails at the closed port, and the mount still serves.
fn write_runtime_config(root: &Path) -> io::Result<PathBuf> {
    let config = root.join("runtime.toml");
    fs::write(
        &config,
        r#"
version = 1

[sources.session]
kind = "agentcore-memory"
description = "${sessionId}"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij"
endpoint = "http://127.0.0.1:9/memory"
auth = { none = {} }
"#,
    )?;
    Ok(config)
}

fn write_local_config(root: &Path, configured_mount: &Path) -> io::Result<PathBuf> {
    let config = root.join("local.toml");
    fs::write(
        &config,
        format!(
            r#"
version = 1
mount_point = "{}"

[sources.session]
kind = "agentcore-memory"
description = "${{sessionId}}"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij"
endpoint = "http://127.0.0.1:9/memory"
auth = {{ none = {{}} }}
"#,
            configured_mount.display()
        ),
    )?;
    Ok(config)
}

fn run_without_storage(state: &Path, config: &str) -> io::Result<(i32, String)> {
    let output = binary::stash_command()
        .args([
            "create",
            "runtime-memory",
            "--session-id",
            "runtime-session-123",
            "--config",
            config,
        ])
        .env("AWS_EXECUTION_ENV", "AWS_BedrockAgentCore_Runtime")
        .env("XDG_RUNTIME_DIR", state.join("run"))
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("STASH_DATA_ROOT")
        .env_remove("STASH_CONTROL_ROOT")
        .output()?;
    Ok((output.status.code().unwrap_or(-1), output_text(&output)))
}

fn run_create(state: &Path, name: &str, config: &str) -> io::Result<(i32, String)> {
    run(
        state,
        &[
            "create",
            name,
            "--session-id",
            "runtime-session-123",
            "--config",
            config,
        ],
    )
}

fn runtime_locator(state: &Path) -> io::Result<PathBuf> {
    let expected = fs::canonicalize(state.join("storage"))?;
    for entry in fs::read_dir("/tmp")? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("stash-runtime-")
        {
            continue;
        }
        let locator = entry.path().join("active-home.json");
        let Ok(bytes) = fs::read(&locator) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if record
            .get("storage_prefix")
            .and_then(serde_json::Value::as_str)
            .map(Path::new)
            == Some(expected.as_path())
        {
            return Ok(locator);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Runtime locator under /tmp",
    ))
}

fn assert_runtime_layout(state: &Path, session_id: &str) -> io::Result<PathBuf> {
    let sessions = state.join("storage/sessions");
    let session = fs::read_dir(&sessions)?
        .next()
        .transpose()?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session directory"))?
        .path();
    assert_eq!(session.file_name(), Some(OsStr::new(session_id)));
    assert!(session.join(".stash/session.json").is_file());
    assert!(
        session
            .join(".stash/mounts/runtime-memory/config.toml")
            .is_file()
    );
    assert!(
        session
            .join(".stash/mounts/runtime-memory/bindings.json")
            .is_file()
    );
    assert!(session.join("mounts/runtime-memory").is_dir());
    assert!(session.join("mounts/second-memory").is_dir());
    assert!(!state.join("ignored-data-root").exists());
    let locator = runtime_locator(state)?;
    assert!(fs::canonicalize(&locator)?.starts_with(fs::canonicalize("/tmp")?));
    assert!(!state.join("run").join("active-home.json").exists());
    let control_root = locator
        .parent()
        .ok_or_else(|| io::Error::other("Runtime locator has no parent"))?;
    assert!(control_root.join("control.sock").exists());
    assert!(control_root.join("control.lock").exists());
    Ok(locator)
}

#[test]
fn create_selects_one_runtime_session_home_and_projection() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    fs::create_dir_all(state.join("storage"))?;
    fs::create_dir_all(state.join("run"))?;
    let config = write_runtime_config(&root)?;
    let config = config.to_string_lossy().into_owned();

    let (code, missing_storage_text) = run_without_storage(&state, &config)?;
    assert_eq!(code, 1);
    assert!(
        missing_storage_text.contains("STASH_STORAGE_PREFIX is required"),
        "{missing_storage_text}"
    );

    let (code, missing) = run(&state, &["create", "runtime-memory", "--config", &config])?;
    assert_eq!(
        code, 1,
        "Runtime create without a session succeeded:\n{missing}"
    );
    assert!(missing.contains("requires --session-id"), "{missing}");

    let (code, text) = run_create(&state, "runtime-memory", &config)?;
    assert_eq!(code, 0, "Runtime create failed:\n{text}");
    assert!(text.contains("Created \"runtime-memory\" at"), "{text}");
    assert!(text.contains("/mounts/runtime-memory"), "{text}");

    let (code, second) = run_create(&state, "second-memory", &config)?;
    assert_eq!(code, 0, "second Runtime create failed:\n{second}");
    assert!(second.contains("/mounts/second-memory"), "{second}");

    let alternate_runtime_dir = state.join("alternate-run");
    fs::create_dir_all(&alternate_runtime_dir)?;
    let status = ready::await_ready(
        |args| run_with_runtime_dir(&state, &alternate_runtime_dir, args),
        "runtime-memory",
    )?;
    assert!(status.contains("/mounts/runtime-memory"), "{status}");

    let locator = assert_runtime_layout(&state, "runtime-session-123")?;

    let (code, again) = run_create(&state, "runtime-memory", &config)?;
    assert_eq!(code, 0, "repeated Runtime create failed:\n{again}");
    assert!(again.contains("Exists \"runtime-memory\""), "{again}");

    let (code, text) = run(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    let control_root = locator
        .parent()
        .ok_or_else(|| io::Error::other("Runtime locator has no parent"))?;
    assert!(locator.is_file());
    assert!(!control_root.join("control.sock").exists());
    assert!(!control_root.join("control.lock").exists());

    let (code, restored) = run_create(&state, "runtime-memory", &config)?;
    assert_eq!(code, 0, "Runtime restore failed:\n{restored}");
    assert!(
        restored.contains("\"runtime-memory\"") && restored.contains("/mounts/runtime-memory"),
        "{restored}"
    );

    let status = ready::await_ready(|args| run(&state, args), "runtime-memory")?;
    assert!(status.contains("/mounts/runtime-memory"), "{status}");

    let (code, text) = run(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "restored daemon stop failed:\n{text}");
    fs::remove_dir_all(locator.parent().unwrap_or(&locator))?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn an_invalid_config_does_not_select_the_runtime_session() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    fs::create_dir_all(state.join("storage"))?;
    let invalid = root.join("invalid.toml");
    fs::write(
        &invalid,
        r#"
version = 1
refresh_interval_seconds = 9223372036854775807
"#,
    )?;
    let invalid = invalid.to_string_lossy().into_owned();

    let (code, text) = run(
        &state,
        &[
            "create",
            "runtime-memory",
            "--session-id",
            "wrong-session",
            "--config",
            &invalid,
        ],
    )?;
    assert_eq!(code, 1, "invalid Runtime create succeeded:\n{text}");
    assert!(
        text.contains("refresh_interval_seconds is too large"),
        "{text}"
    );
    assert!(
        !state
            .join("storage/sessions/wrong-session/.stash/session.json")
            .exists()
    );
    assert_eq!(
        runtime_locator(&state).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );

    let valid = write_runtime_config(&root)?;
    let valid = valid.to_string_lossy().into_owned();
    let (code, text) = run(
        &state,
        &[
            "create",
            "runtime-memory",
            "--session-id",
            "correct-session",
            "--config",
            &valid,
        ],
    )?;
    assert_eq!(code, 0, "corrected Runtime create failed:\n{text}");

    let locator = runtime_locator(&state)?;
    let (code, text) = run(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    fs::remove_dir_all(locator.parent().unwrap_or(&locator))?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn runtime_ignores_an_authored_mount_point_and_reports_the_resolved_path() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    fs::create_dir_all(state.join("storage"))?;
    let config = root.join("authored-mount.toml");
    fs::write(
        &config,
        r#"
version = 1
mount_point = "/customer/${tenant}/mount"
"#,
    )?;
    let config = config.to_string_lossy().into_owned();

    let (code, text) = run(
        &state,
        &[
            "create",
            "runtime-memory",
            "--session-id",
            "runtime-session-123",
            "--config",
            &config,
        ],
    )?;
    assert_eq!(code, 0, "Runtime create failed:\n{text}");
    assert!(
        text.contains("storage/sessions/runtime-session-123/mounts/runtime-memory"),
        "{text}"
    );
    assert!(
        text.contains("mount_point \"/customer/${tenant}/mount\" is ignored on AgentCore Runtime"),
        "{text}"
    );

    let status = ready::await_ready(|args| run(&state, args), "runtime-memory")?;
    assert!(status.contains("mount_point:"), "{status}");
    assert!(
        status.contains("storage/sessions/runtime-session-123/mounts/runtime-memory"),
        "{status}"
    );

    let replacement = root.join("replacement-authored-mount.toml");
    fs::write(
        &replacement,
        r#"
version = 1
mount_point = "/another/${region}/mount"
"#,
    )?;
    let replacement = replacement.to_string_lossy().into_owned();
    let (code, repeated) = run(
        &state,
        &[
            "create",
            "runtime-memory",
            "--session-id",
            "runtime-session-123",
            "--config",
            &replacement,
        ],
    )?;
    assert_eq!(
        code, 0,
        "ignored mount change altered the config identity:\n{repeated}"
    );
    assert!(
        repeated.contains("storage/sessions/runtime-session-123/mounts/runtime-memory"),
        "{repeated}"
    );

    let (code, bind) = run(
        &state,
        &["bind", "runtime-memory", "--set", "tenant=customer-a"],
    )?;
    assert_eq!(code, 1, "ignored mount variable was accepted:\n{bind}");
    assert!(bind.contains("has no variable \"tenant\""), "{bind}");

    let (code, text) = run(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn runtime_bind_waits_for_non_mount_variables_only() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    fs::create_dir_all(state.join("storage"))?;
    let config = root.join("mixed-variables.toml");
    fs::write(
        &config,
        r#"
version = 1
mount_point = "/customer/${tenant}/mount"

[sources.session]
kind = "agentcore-memory"
description = "${actorId}"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij"
endpoint = "http://127.0.0.1:9/memory"
auth = { none = {} }
"#,
    )?;
    let config = config.to_string_lossy().into_owned();

    let (code, pending) = run(
        &state,
        &[
            "create",
            "runtime-memory",
            "--session-id",
            "runtime-session-123",
            "--config",
            &config,
        ],
    )?;
    assert_eq!(code, 0, "Runtime create failed:\n{pending}");
    assert!(pending.contains("pending_config_resolution"), "{pending}");
    assert!(pending.contains("--set actorId=VALUE"), "{pending}");
    assert!(!pending.contains("--set tenant=VALUE"), "{pending}");

    let (code, ignored) = run(
        &state,
        &["bind", "runtime-memory", "--set", "tenant=customer-a"],
    )?;
    assert_eq!(code, 1, "ignored mount variable was accepted:\n{ignored}");
    assert!(ignored.contains("has no variable \"tenant\""), "{ignored}");

    let (code, bound) = run(
        &state,
        &["bind", "runtime-memory", "--set", "actorId=alice"],
    )?;
    assert_eq!(code, 0, "authored variable binding failed:\n{bound}");

    ready::await_ready(|args| run(&state, args), "runtime-memory")?;

    let (code, text) = run(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "daemon stop failed:\n{text}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn local_create_accepts_session_id_as_an_authored_binding() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    let configured_mount = root.join("local-projection");
    fs::create_dir_all(state.join("run"))?;
    let config = write_local_config(&root, &configured_mount)?;
    let config = config.to_string_lossy().into_owned();

    let (code, text) = run_local(
        &state,
        &[
            "create",
            "local-memory",
            "--session-id",
            "local-session-123",
            "--config",
            &config,
        ],
    )?;
    assert_eq!(code, 0, "local create failed:\n{text}");
    assert!(text.contains("Created \"local-memory\" at"), "{text}");

    let bindings = fs::read(state.join("data/mounts/local-memory/bindings.json"))?;
    let bindings: serde_json::Value = serde_json::from_slice(&bindings)?;
    assert_eq!(bindings["sessionId"], "local-session-123");

    ready::await_ready(|args| run_local(&state, args), "local-memory")?;
    assert!(configured_mount.is_dir());

    let (code, text) = run_local(&state, &["daemon", "stop"])?;
    assert_eq!(code, 0, "local daemon stop failed:\n{text}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn local_create_still_requires_an_authored_mount_point() -> io::Result<()> {
    let root = scratch_dir();
    let state = root.join("state");
    fs::create_dir_all(state.join("run"))?;
    let config = write_runtime_config(&root)?;
    let config = config.to_string_lossy().into_owned();

    let (code, text) = run_local(
        &state,
        &[
            "create",
            "local-memory",
            "--session-id",
            "local-session-123",
            "--config",
            &config,
        ],
    )?;

    assert_eq!(code, 1, "local create without a mount point succeeded");
    assert!(
        text.contains("Required field missing: mount_point"),
        "{text}"
    );
    assert!(!state.join("data").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}
