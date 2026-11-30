use std::process::Command;

/// The `stash` binary with `DO_NOT_TRACK=1`, so that each daemon of a test
/// records usage analytics off and sends no ping.
pub fn stash_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_stash"));
    command.env("DO_NOT_TRACK", "1");
    command
}
