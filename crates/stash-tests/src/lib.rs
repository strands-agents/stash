use std::path::PathBuf;
use std::process::Command;

pub mod agent;
pub mod fixture;
pub mod mock_gateway;
pub mod mount;

pub mod events;
pub mod infra;
pub mod provision;
pub mod runtime;
pub mod search;
pub mod sync;

/// `RUST_LOG`, or the default of the binary: Stash at `info` and the libraries
/// at `warn`, so that the SDKs do not write credential details to the log of a
/// test run.
pub fn filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,stash=info"))
}

pub fn init_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_test_writer()
        .without_time()
        .try_init();
}

pub fn test_memory_arn() -> Option<String> {
    let arn = std::env::var("STASH_TEST_MEMORY_ARN")
        .ok()
        .filter(|arn| !arn.is_empty());
    if arn.is_none() {
        skip_unless_ci("STASH_TEST_MEMORY_ARN");
    }
    arn
}

pub fn skip_unless_ci(variable: &str) {
    assert!(
        std::env::var("CI").is_err(),
        "{variable} is not set; in CI that is a provisioning failure, not a reason to skip"
    );
    tracing::info!("skipping: {variable} is not set");
}

pub fn test_gateway_url() -> Option<String> {
    std::env::var("STASH_TEST_GATEWAY_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

pub fn memory_id(arn: &str) -> &str {
    arn.rsplit_once('/').expect("an arn with a resource id").1
}

pub fn marker() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the unix epoch")
        .as_nanos();
    format!("krivex{nanos}")
}

pub fn stash_bin() -> PathBuf {
    let test_bin = std::env::current_exe().expect("path of the running test binary");
    let profile_dir = test_bin
        .parent()
        .and_then(|deps| deps.parent())
        .expect("test binary lives at <target>/<profile>/deps/<name>-<hash>");

    let bin = profile_dir.join("stash");
    assert!(
        bin.is_file(),
        "no stash binary at {}; run `make build` first",
        bin.display()
    );
    bin
}

/// The `stash` binary with `DO_NOT_TRACK=1`, so that each daemon of a test
/// records usage analytics off and sends no ping. It has no
/// `CLAUDE_CONFIG_DIR`, so a global attach writes in the test home and not in
/// the Claude config of the user.
/// Each test that runs the binary starts it here.
pub fn stash_command() -> Command {
    let mut command = Command::new(stash_bin());
    command
        .env("DO_NOT_TRACK", "1")
        .env_remove("CLAUDE_CONFIG_DIR");
    command
}

pub struct Output {
    pub code: i32,
    pub text: String,
}

pub fn stash(args: &[&str]) -> Output {
    let out = stash_command()
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("could not execute stash: {e}"));

    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));

    Output {
        code: out
            .status
            .code()
            .unwrap_or_else(|| panic!("stash {args:?} was killed by a signal")),
        text,
    }
}
