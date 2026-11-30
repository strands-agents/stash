//! `usage-analytics disable | enable | status`. Only the daemon writes
//! `usage-analytics/state.json`: each command asks it over the control socket.

use stash_daemon::home::StashHome;
use stash_daemon::usage_analytics::{self, Analytics, Environment, Off, Recorded};
use stash_daemon::{ControlClient, ControlError};

use crate::bootstrap;
use crate::output::{self, note, outln};

const NOTICE: &str = "Stash sends anonymous usage analytics, a ping five minutes after the first \
     mount is ready, then one a day: version, OS, runtime, which agent harnesses are attached, \
     and the number of sources of each kind. No names, paths, or content. To opt out, run \
     `stash usage-analytics disable`.";

pub fn disable(home: &StashHome) -> i32 {
    let was = analytics_of(home);
    super::exit_code(
        "usage-analytics disable: ",
        turn(home, Analytics::Off).map(|_| match was {
            Analytics::Off => output::status("Unchanged", "usage analytics, already off"),
            Analytics::On => output::status("Disabled", "usage analytics"),
        }),
    )
}

pub fn enable(home: &StashHome) -> i32 {
    let result = match Environment::of_process().off() {
        Some(why) => Err(format!(
            "usage analytics is still off: {} is set in this shell. Unset it, then run \
             `stash usage-analytics enable` again.",
            variable(why)
        )),
        None => {
            let was = analytics_of(home);
            turn(home, Analytics::On).map(|recorded| match was {
                Analytics::On => output::status("Unchanged", "usage analytics, already on"),
                Analytics::Off => {
                    output::status("Enabled", "usage analytics");
                    if recorded.analytics == Analytics::On {
                        note(NOTICE);
                    }
                }
            })
        }
    };
    super::exit_code("usage-analytics enable: ", result)
}

/// Whether `state.json` records usage analytics on. With no file, it is on.
fn analytics_of(home: &StashHome) -> Analytics {
    usage_analytics::recorded(home).map_or(Analytics::On, |(recorded, _)| recorded.analytics)
}

/// Ask the daemon, which this starts when none runs, to turn usage analytics
/// `set`.
fn turn(home: &StashHome, set: Analytics) -> Result<Recorded, String> {
    let client = ControlClient::new(home.control_socket());
    bootstrap::start_and_wait(&client, home)?;
    client
        .usage_analytics(Environment::of_process(), Some(set))
        .map_err(|error| not_saved(&error))
}

fn not_saved(error: &ControlError) -> String {
    format!("could not update usage analytics: {error}. Fix it and run the command again.")
}

/// Show what `state.json` records. With no file, the default is on, unless
/// this shell turns it off.
pub fn status(home: &StashHome) -> i32 {
    match (
        usage_analytics::recorded(home),
        Environment::of_process().off(),
    ) {
        (None, Some(why)) => outln!(
            "usage analytics: off ({} is set; a daemon records it when it starts)",
            variable(why)
        ),
        (recorded, _) => {
            let (recorded, next_send_at) = recorded.unzip();
            report(recorded);
            if recorded.is_none_or(|recorded| recorded.analytics == Analytics::On) {
                outln!("{}", next_ping(next_send_at.flatten()));
            }
        }
    }
    0
}

/// A `next_send_at` that is not a time shows as the first ping.
fn next_ping(next_send_at: Option<u64>) -> String {
    let utc = next_send_at
        .and_then(|at| time::OffsetDateTime::from_unix_timestamp(i64::try_from(at).ok()?).ok());
    match utc {
        Some(utc) => format!(
            "next ping: {:04}-{:02}-{:02} {:02}:{:02} UTC",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute()
        ),
        None => "next ping: five minutes after a mount is ready".to_owned(),
    }
}

/// Whether usage analytics is on, as `state.json` records it: `on`, or `off`
/// and why. With no file, the default is on.
pub(crate) fn summary(home: &StashHome) -> &'static str {
    state(usage_analytics::recorded(home).and_then(|(recorded, _)| recorded.reason))
}

fn report(recorded: Option<Recorded>) {
    outln!(
        "usage analytics: {}",
        state(recorded.and_then(|r| r.reason))
    );
}

fn state(off: Option<Off>) -> &'static str {
    match off {
        None => "on",
        Some(Off::Disabled) => "off (disabled)",
        Some(Off::DoNotTrack) => "off (DO_NOT_TRACK was set)",
        Some(Off::Ci) => "off (CI was set)",
        Some(Off::Unreadable) => "off (state.json does not parse)",
        Some(Off::Newer) => "off (state.json is from a newer Stash)",
    }
}

fn variable(why: Off) -> &'static str {
    match why {
        Off::Ci => "CI",
        _ => "DO_NOT_TRACK",
    }
}

/// Report this shell to the daemon. When the command `started` the daemon and
/// usage analytics is on, tell the person at the terminal about the usage
/// ping, on stderr. A command against a running daemon does not repeat it.
pub(crate) fn notice(client: &ControlClient, started: bool) {
    match client.usage_analytics(Environment::of_process(), None) {
        Ok(recorded) if started && recorded.analytics == Analytics::On => note(NOTICE),
        Ok(_) => {}
        Err(error) => tracing::error!("{}", not_saved(&error)),
    }
}
