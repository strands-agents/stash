//! `stash note save` saves one note of a mount.
//!
//! ```text
//! stash note save team --topic "Build steps" <<'EOF'
//! ## Key facts
//! - Run `make lint` before `make test-unit`.
//! EOF
//! ```

use std::io::Read;

use stash_backend_local::note::{self, MAX_BODY_CHARS};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};
use stash_sync::Harness;

use crate::NoteSaveArgs;
use crate::output::outln;

/// The most bytes of the body on standard input. Each character of the
/// longest body can take 4 bytes.
const MAX_BODY_BYTES: usize = 4 * MAX_BODY_CHARS;

pub fn save(args: NoteSaveArgs, home: &StashHome) -> i32 {
    super::exit_code("", save_inner(args, home))
}

fn save_inner(args: NoteSaveArgs, home: &StashHome) -> Result<(), String> {
    let body = read_body()?;
    let saved = save_note(args.name, args.topic, body, home)?;
    outln!("{saved}");
    Ok(())
}

/// Save the note `topic` with `body` in mount `name`, for the session that the
/// harness of the agent gives this process. Give `Saved` and the absolute path
/// of the note, or `Replaced` and the path when the save replaced a file of
/// the note. `stash mcp` saves its notes here too.
pub(crate) fn save_note(
    name: String,
    topic: String,
    body: String,
    home: &StashHome,
) -> Result<String, String> {
    let session = Harness::agent_session()?;
    // The daemon checks the note again.
    note::entry(&topic, &body).map_err(|refused| refused.to_string())?;
    // Like `stash tool call`, this asks a serving mount, so it never
    // starts a daemon.
    let client = ControlClient::new(home.control_socket());
    let (path, replaced) = client
        .note_save(name.clone(), topic, body, session)
        .map_err(|error| match error {
            ControlError::NoDaemon(_) => {
                format!("no mount {name:?} is being served: the daemon is not running")
            }
            error => error.to_string(),
        })?;
    let saved = if replaced { "Replaced" } else { "Saved" };
    Ok(format!("{saved} {path}"))
}

fn read_body() -> Result<String, String> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .map_err(|error| format!("could not read the note on standard input: {error}"))?;
    if input.len() > MAX_BODY_BYTES {
        return Err(format!(
            "the note on standard input has more than {MAX_BODY_BYTES} bytes; a note holds \
             at most {MAX_BODY_CHARS} characters"
        ));
    }
    String::from_utf8(input).map_err(|_| "the note on standard input is not UTF-8 text".into())
}
