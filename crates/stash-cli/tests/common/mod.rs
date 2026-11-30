use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static SCRATCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Under `/tmp`, not the temp directory: `run_local` puts the control root in
/// it, and the temp directory of macOS is so long that `control.sock` does not
/// fit a socket address.
pub fn scratch_dir() -> PathBuf {
    Path::new("/tmp").join(format!(
        "stash-runtime-cli-{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        SCRATCH_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

pub fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn run_local(state: &Path, args: &[&str]) -> io::Result<(i32, String)> {
    let control = state.join("control");
    run_local_with(state, &[("STASH_CONTROL_ROOT", &control)], args)
}

/// `run_local`, with each of `env` set as well.
pub fn run_local_with(
    state: &Path,
    env: &[(&str, &Path)],
    args: &[&str],
) -> io::Result<(i32, String)> {
    let output = local_command(state, env).args(args).output()?;
    Ok((output.status.code().unwrap_or(-1), output_text(&output)))
}

/// The command that `run_local_with` runs, with no arguments.
pub fn local_command(state: &Path, env: &[(&str, &Path)]) -> Command {
    let mut command = crate::binary::stash_command();
    command
        .env("STASH_DATA_ROOT", state.join("data"))
        .env_remove("AWS_EXECUTION_ENV")
        .env_remove("STASH_STORAGE_PREFIX")
        .env_remove("STASH_CONTROL_ROOT")
        .env_remove("XDG_RUNTIME_DIR");
    for (key, value) in env {
        command.env(key, value);
    }
    command
}
