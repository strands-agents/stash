//! `stash compact` removes the least recently used files of a mount down to a
//! target size, or the files that searches, hydration, or tool calls wrote before a
//! time.
//! `cache_max_bytes` does not change.
//!
//! ```text
//! stash compact team
//! stash compact team --target-percent 50
//! stash compact team --older-than 7d
//! ```

use stash_backend::shown::size;
use stash_daemon::control::Compacted;
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};

use super::status::{directory_consumption, field};
use crate::CompactArgs;
use crate::output::{GOOD, outln};

pub fn run(args: CompactArgs, home: &StashHome) -> i32 {
    super::exit_code("", run_inner(args, home))
}

fn run_inner(args: CompactArgs, home: &StashHome) -> Result<(), String> {
    // Like `stash note save`, this asks a serving mount, so it never starts
    // a daemon.
    let compacted = ControlClient::new(home.control_socket())
        .compact(args.name.clone(), args.target_percent, args.older_than)
        .map_err(|error| match error {
            ControlError::NoDaemon(_) => format!(
                "no mount {:?} is being served: the daemon is not running",
                args.name
            ),
            error => error.to_string(),
        })?;
    for line in summary(&args.name, compacted) {
        outln!("{line}");
    }
    Ok(())
}

/// The lines that tell what the compaction did, in the layout of `stash status`.
fn summary(name: &str, compacted: Compacted) -> [String; 3] {
    let Compacted {
        files,
        freed,
        bytes,
        max_bytes,
    } = compacted;
    let plural = if files == 1 { "" } else { "s" };
    [
        format!("{GOOD}Compacted{GOOD:#} {name:?}"),
        field(
            "removed",
            format_args!("{files} file{plural} ({})", size(freed)),
        ),
        field(
            "directory consumption",
            directory_consumption(bytes, max_bytes),
        ),
    ]
}
