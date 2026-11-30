use std::time::Duration;

use crate::backoff::BackoffPolicy;
use crate::consumer::ConsumerOptions;

/// How the engine of one mount reads, sends, and trims. Each writer's
/// source says how it groups ([`AnySource::grouping`](stash_backend::AnySource::grouping)).
#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub backoff: BackoffPolicy,
    /// How long a session that every consumer has passed stays before it goes.
    pub idle_stream: Duration,
    /// How often the engine reads every transcript and each consumer looks at
    /// every log, when nothing wakes them, for example after a `redrive` from
    /// the CLI.
    pub scan_interval: Duration,
    /// How long one send may take.
    pub send_time_limit: Duration,
    /// How often the engine trims the logs.
    pub trim_interval: Duration,
}

impl Default for SyncOptions {
    fn default() -> Self {
        SyncOptions {
            backoff: BackoffPolicy::default(),
            idle_stream: Duration::from_secs(7 * 24 * 60 * 60),
            scan_interval: Duration::from_secs(30),
            send_time_limit: Duration::from_secs(30),
            trim_interval: Duration::from_secs(60),
        }
    }
}

impl SyncOptions {
    pub(crate) fn consumer(&self) -> ConsumerOptions {
        ConsumerOptions {
            backoff: self.backoff,
            scan_interval: self.scan_interval,
        }
    }
}
