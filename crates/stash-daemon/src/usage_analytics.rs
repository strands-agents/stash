//! Whether this data root sends usage analytics. The registry actor owns
//! [`UsageState`] and is the only writer of `usage-analytics/state.json`, as it
//! is of `daemon.state`. A command reports its `DO_NOT_TRACK` and `CI`, and
//! asks to turn usage analytics off or on, through the control socket. Off
//! wins, and a variable that a command reported stays reported until `enable`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;

use serde::{Deserialize, Serialize};

use crate::control::Integration;
use crate::home::StashHome;

const VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Analytics {
    On,
    Off,
}

/// Why usage analytics is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Off {
    Disabled,
    DoNotTrack,
    Ci,
    /// `state.json` does not parse.
    Unreadable,
    /// A newer Stash wrote `state.json`.
    Newer,
}

/// What the daemon recorded: the answer to a `UsageAnalytics` request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    pub analytics: Analytics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Off>,
}

impl Recorded {
    const ON: Recorded = Recorded {
        analytics: Analytics::On,
        reason: None,
    };

    fn off(reason: Off) -> Self {
        Recorded {
            analytics: Analytics::Off,
            reason: Some(reason),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Environment {
    pub do_not_track: bool,
    pub ci: bool,
}

impl Environment {
    pub fn of_process() -> Self {
        Environment {
            do_not_track: is_set(std::env::var_os("DO_NOT_TRACK").as_deref()),
            ci: is_set(std::env::var_os("CI").as_deref()),
        }
    }

    pub fn off(self) -> Option<Off> {
        if self.do_not_track {
            Some(Off::DoNotTrack)
        } else {
            self.ci.then_some(Off::Ci)
        }
    }
}

/// Empty, `0`, and `false` (in any case) mean not set, so `CI=false` is the
/// same as no `CI`.
fn is_set(value: Option<&OsStr>) -> bool {
    let Some(value) = value.and_then(OsStr::to_str) else {
        return value.is_some_and(|value| !value.is_empty());
    };
    !(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
}

/// `state.json`. A key that this version does not know is ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    v: u8,
    pub(crate) analytics: Analytics,
    /// Only `disabled`, `do_not_track`, or `ci`, and only while off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<Off>,
    /// Unix seconds when `start/1` may go. Each daemon sets its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) start_at: Option<u64>,
    /// Unix seconds. `None` means that `start/1` is next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_send_at: Option<u64>,
    /// Each integration that was active since the last ping.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) integrations_since_ping: BTreeSet<Integration>,
}

impl Default for Record {
    /// The record that a missing file means.
    fn default() -> Self {
        Record {
            v: VERSION,
            analytics: Analytics::On,
            reason: None,
            start_at: None,
            next_send_at: None,
            integrations_since_ping: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Stored {
    Missing,
    Unreadable(String),
    /// Its version, which is newer than [`VERSION`].
    Newer(u8),
    Record(Record),
}

/// A write replaces the file whole, so a read needs no lock.
pub(crate) fn read(home: &StashHome) -> Stored {
    let path = home.usage_analytics_state();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Stored::Missing,
        Err(error) => return Stored::Unreadable(format!("{}: {error}", path.display())),
    };
    match serde_json::from_slice::<Record>(&bytes) {
        Ok(record) if record.v <= VERSION => Stored::Record(record),
        Ok(record) => Stored::Newer(record.v),
        Err(error) => Stored::Unreadable(format!("{} does not parse: {error}", path.display())),
    }
}

/// What `state.json` records, as `status` shows it, and the Unix seconds of
/// the next ping while it is on. `None` when there is no file.
pub fn recorded(home: &StashHome) -> Option<(Recorded, Option<u64>)> {
    match read(home) {
        Stored::Missing => None,
        Stored::Record(record) if record.analytics == Analytics::On => {
            Some((Recorded::ON, record.next_send_at))
        }
        stored => Some((recorded_of(&stored), None)),
    }
}

fn recorded_of(stored: &Stored) -> Recorded {
    match stored {
        Stored::Missing => Recorded::ON,
        Stored::Unreadable(_) => Recorded::off(Off::Unreadable),
        Stored::Newer(_) => Recorded::off(Off::Newer),
        Stored::Record(record) => match record.analytics {
            Analytics::On => Recorded::ON,
            Analytics::Off => Recorded::off(record.reason.unwrap_or(Off::Disabled)),
        },
    }
}

/// The record after a report of `environment` and an ask to turn usage
/// analytics `set`. A variable that is set wins; `set` of `On` turns it on only
/// when neither is set.
fn reported(record: &Record, environment: Environment, set: Option<Analytics>) -> Record {
    let off = environment
        .off()
        .or((set == Some(Analytics::Off)).then_some(Off::Disabled));
    let mut next = record.clone();
    match (off, set) {
        (Some(reason), _) => {
            next.analytics = Analytics::Off;
            next.reason = Some(reason);
            // An activity from before the opt-out must not reach a ping after
            // an `enable`.
            next.integrations_since_ping.clear();
        }
        (None, Some(Analytics::On)) => {
            next.analytics = Analytics::On;
            next.reason = None;
        }
        (None, _) => {}
    }
    next
}

fn write(home: &StashHome, record: &Record) -> io::Result<()> {
    home.prepare_usage_analytics_dir()?;
    let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
    stash_persistence::write_atomic(&home.usage_analytics_state(), &bytes)
}

/// The state that the registry actor owns, the one writer of `state.json`.
/// Each change is written before it is kept.
pub(crate) struct UsageState {
    home: StashHome,
    stored: Stored,
}

impl UsageState {
    /// Read `state.json`, and record the environment of the daemon.
    pub(crate) fn load(home: StashHome, environment: Environment) -> Self {
        let mut usage = UsageState {
            stored: read(&home),
            home,
        };
        if let Stored::Unreadable(why) = &usage.stored {
            tracing::warn!("usage analytics is off: {why}");
        }
        if let Err(error) = usage.report(environment, None) {
            tracing::warn!("usage analytics: could not record the environment: {error}");
        }
        usage
    }

    /// Record a report of `environment`, and an ask to turn usage analytics
    /// `set`. A file that does not parse is written again when `set` asks; a
    /// file of a newer Stash is not.
    pub(crate) fn report(
        &mut self,
        environment: Environment,
        set: Option<Analytics>,
    ) -> Result<Recorded, String> {
        let record = match &self.stored {
            Stored::Newer(v) if set.is_some() => {
                return Err(format!(
                    "{} has version {v}, which a newer Stash wrote; upgrade Stash",
                    self.home.usage_analytics_state().display()
                ));
            }
            Stored::Newer(_) => return Ok(self.recorded()),
            Stored::Unreadable(_) if set.is_none() => return Ok(self.recorded()),
            Stored::Unreadable(_) | Stored::Missing => Record::default(),
            Stored::Record(record) => record.clone(),
        };
        let next = reported(&record, environment, set);
        let changed = match &self.stored {
            Stored::Record(old) => *old != next,
            Stored::Missing => next != Record::default(),
            Stored::Unreadable(_) => true,
            Stored::Newer(_) => false,
        };
        if changed {
            write(&self.home, &next).map_err(|error| {
                format!(
                    "could not write {}: {error}",
                    self.home.usage_analytics_state().display()
                )
            })?;
            self.stored = Stored::Record(next);
        }
        Ok(self.recorded())
    }

    pub(crate) fn recorded(&self) -> Recorded {
        recorded_of(&self.stored)
    }

    /// The first activity of `integration` after a ping writes it. Each later
    /// one before the next ping writes nothing.
    pub(crate) fn integration_activity(&mut self, integration: Integration) -> io::Result<()> {
        self.schedule(|record| {
            let next = (!record.integrations_since_ping.contains(&integration)).then(|| {
                let mut next = record.clone();
                next.integrations_since_ping.insert(integration);
                next
            });
            (next, ())
        })
        .unwrap_or(Ok(()))
    }

    /// Run `change` on the record while usage analytics is on, and write the
    /// record that it answers, if it answers one. `None` while it is off.
    pub(crate) fn schedule<T>(
        &mut self,
        change: impl FnOnce(&Record) -> (Option<Record>, T),
    ) -> Option<io::Result<T>> {
        let record = match &self.stored {
            Stored::Missing => Record::default(),
            Stored::Record(record) if record.analytics == Analytics::On => record.clone(),
            Stored::Record(_) | Stored::Unreadable(_) | Stored::Newer(_) => return None,
        };
        let (next, answer) = change(&record);
        if let Some(next) = next {
            if let Err(error) = write(&self.home, &next) {
                return Some(Err(error));
            }
            self.stored = Stored::Record(next);
        }
        Some(Ok(answer))
    }
}

#[cfg(test)]
mod tests;
