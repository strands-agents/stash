//! The usage ping. `docs/user/commands.md` (`stash usage-analytics`) gives
//! its fields and its cadence.

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use stash_sync::Harness;
use tokio_util::sync::CancellationToken;

use crate::control::Integration;
use crate::mount::Phase;
use crate::registry::Registry;
use crate::registry::ScheduleStep;
use crate::usage_analytics::Record;

const ENDPOINT: &str = "https://telemetry.strandsagents.com/stash/ping";

const VERSION: u8 = 1;
const DAY: u64 = 24 * 60 * 60;
const JITTER: i64 = 60 * 60;
/// A user who reads the notice has this long to run `disable`: the daemon sends
/// no ping in its first `FIRST_PING_DELAY`, and `start/1` goes this long after
/// the first check with a ready mount.
const FIRST_PING_DELAY: u64 = 5 * 60;
/// A `next_send_at` further ahead than this came from a wrong clock.
const MAX_AHEAD: u64 = DAY + 60 * 60;
/// The monotonic clock stops while the host sleeps, so the loop reads the
/// wall clock at least this often.
const MAX_SLEEP: Duration = Duration::from_secs(60 * 60);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_SOURCES: u16 = 1000;

/// The schema refuses a `start/1` that has `data`.
#[derive(Debug, Serialize)]
#[serde(tag = "event")]
enum Event {
    #[serde(rename = "start/1")]
    Start,
    #[serde(rename = "heartbeat/1")]
    Heartbeat { data: Heartbeat },
}

impl Event {
    fn name(&self) -> &'static str {
        match self {
            Event::Start => "start/1",
            Event::Heartbeat { .. } => "heartbeat/1",
        }
    }
}

/// This version sends no operation counts. The schema needs the list, so it is
/// always empty.
#[derive(Debug, Default, Serialize)]
struct Heartbeat {
    operations: [(); 0],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Os {
    Linux,
    Macos,
    Other,
}

impl Os {
    fn of(name: &str) -> Self {
        match name {
            "linux" => Os::Linux,
            "macos" => Os::Macos,
            _ => Os::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
enum Runtime {
    #[serde(rename = "agentcore-runtime")]
    AgentcoreRuntime,
    #[serde(rename = "other")]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
enum AttachedHarness {
    Claude,
    Codex,
    Kiro,
    /// Not attached: a LangGraph agent was active since the last ping.
    Langgraph,
    /// Not attached: a Strands agent was active since the last ping.
    Strands,
}

impl AttachedHarness {
    fn of_integration(integration: Integration) -> Option<Self> {
        match integration {
            Integration::Langgraph => Some(AttachedHarness::Langgraph),
            Integration::Strands => Some(AttachedHarness::Strands),
            Integration::Unknown => None,
        }
    }
}

impl From<Harness> for AttachedHarness {
    fn from(harness: Harness) -> Self {
        match harness {
            Harness::Claude => AttachedHarness::Claude,
            Harness::Codex => AttachedHarness::Codex,
            Harness::Kiro => AttachedHarness::Kiro,
        }
    }
}

/// The server schema lists these kinds. A kind of `sources!` that is missing
/// here fails `each_kind_of_the_config_has_its_own_source_kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
enum SourceKind {
    #[serde(rename = "agentcore-memory")]
    AgentcoreMemory,
    #[serde(rename = "mcp")]
    Mcp,
    #[serde(rename = "plugin")]
    Plugin,
    #[serde(rename = "s3")]
    S3,
    #[serde(rename = "gateway.web-search")]
    WebSearch,
    #[serde(rename = "gateway.bedrock-knowledge-bases")]
    KnowledgeBase,
    #[serde(rename = "gateway.aws-context")]
    AwsContext,
    #[serde(rename = "other")]
    Other,
}

impl SourceKind {
    fn of(kind: &str) -> Self {
        match kind {
            "agentcore-memory" => SourceKind::AgentcoreMemory,
            "mcp" => SourceKind::Mcp,
            "plugin" => SourceKind::Plugin,
            "s3" => SourceKind::S3,
            "gateway.web-search" => SourceKind::WebSearch,
            "gateway.bedrock-knowledge-bases" => SourceKind::KnowledgeBase,
            "gateway.aws-context" => SourceKind::AwsContext,
            _ => SourceKind::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Release(u32, u32, u32);

impl Release {
    fn of(version: &str) -> Option<Self> {
        let core = version.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(str::parse::<u32>);
        let release = Release(
            parts.next()?.ok()?,
            parts.next()?.ok()?,
            parts.next()?.ok()?,
        );
        parts.next().is_none().then_some(release)
    }
}

impl Serialize for Release {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Release(major, minor, patch) = self;
        serializer.collect_str(&format_args!("{major}.{minor}.{patch}"))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Facts {
    pub(crate) harnesses: Vec<Harness>,
    pub(crate) kinds: Vec<&'static str>,
    /// [`decide`] takes them from the record of a due ping.
    pub(crate) integrations: BTreeSet<Integration>,
}

#[derive(Debug, PartialEq, Serialize)]
struct SourceRow {
    kind: SourceKind,
    count: u16,
}

#[derive(Debug, Serialize)]
struct Context {
    version: Release,
    os: Os,
    runtime: Runtime,
    harnesses_attached: BTreeSet<AttachedHarness>,
    sources: Vec<SourceRow>,
}

impl Context {
    fn new(version: Release, runtime: Runtime, facts: Facts) -> Self {
        let mut sources: Vec<SourceRow> = Vec::new();
        for kind in facts.kinds.into_iter().map(SourceKind::of) {
            match sources.iter_mut().find(|row| row.kind == kind) {
                Some(row) => row.count = (row.count + 1).min(MAX_SOURCES),
                None => sources.push(SourceRow { kind, count: 1 }),
            }
        }
        sources.sort_by_key(|row| row.kind);
        Context {
            version,
            os: Os::of(std::env::consts::OS),
            runtime,
            harnesses_attached: facts
                .harnesses
                .into_iter()
                .map(Into::into)
                .chain(
                    facts
                        .integrations
                        .into_iter()
                        .filter_map(AttachedHarness::of_integration),
                )
                .collect(),
            sources,
        }
    }
}

#[derive(Debug, Serialize)]
struct Ping {
    v: u8,
    #[serde(flatten)]
    event: Event,
    context: Context,
}

impl Ping {
    fn new(event: Event, context: Context) -> Self {
        Ping {
            v: VERSION,
            event,
            context,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Check {
    wait: Duration,
    event: Option<Event>,
    /// The `start_at` that this daemon wrote, if any.
    start_at: Option<u64>,
    facts: Facts,
}

impl Check {
    #[cfg(test)]
    pub(crate) fn start_at_for_test(&self) -> Option<u64> {
        self.start_at
    }

    #[cfg(test)]
    pub(crate) fn ping_for_test(self) -> serde_json::Value {
        let context = Context::new(Release(0, 0, 0), Runtime::Other, self.facts);
        serde_json::to_value(Ping::new(self.event.expect("a ping is due"), context)).unwrap()
    }

    /// Take the facts of a due ping from `facts`.
    pub(crate) fn with_facts(mut self, facts: impl FnOnce() -> Facts) -> Self {
        if self.event.is_some() {
            self.facts = Facts {
                integrations: std::mem::take(&mut self.facts.integrations),
                ..facts()
            };
        }
        self
    }
}

/// The next record and the decision of a check at `now`, for a record that is
/// on. `mine` is the `start_at` that this daemon wrote. No ping goes before
/// `quiet_until`.
pub(crate) fn decide(
    record: &Record,
    now: u64,
    ready: bool,
    mine: Option<u64>,
    quiet_until: u64,
) -> (Option<Record>, Check) {
    let check = |wait, event, start_at| Check {
        wait,
        event,
        start_at,
        facts: Facts::default(),
    };
    let mut record = record.clone();
    let Some(next) = record.next_send_at else {
        if !ready {
            return (None, check(MAX_SLEEP, None, mine));
        }
        // Each daemon starts its own window, so the notice that it printed comes
        // five minutes before `start/1`, also after a long stop.
        let start_at = match record.start_at {
            Some(at) if Some(at) == mine && at <= now + FIRST_PING_DELAY => at,
            _ => {
                let at = now + FIRST_PING_DELAY;
                record.start_at = Some(at);
                return (Some(record), check(until(at, now), None, Some(at)));
            }
        };
        if now < start_at.max(quiet_until) {
            let wait = until(start_at.max(quiet_until), now);
            return (None, check(wait, None, mine));
        }
        let next = next_day(now);
        record.next_send_at = Some(next);
        record.start_at = None;
        let mut due = check(until(next, now), Some(Event::Start), None);
        due.facts.integrations = std::mem::take(&mut record.integrations_since_ping);
        return (Some(record), due);
    };
    if next > now + MAX_AHEAD {
        let next = next_day(now);
        record.next_send_at = Some(next);
        return (Some(record), check(until(next, now), None, mine));
    }
    if now < next.max(quiet_until) {
        return (None, check(until(next.max(quiet_until), now), None, mine));
    }
    let next = next_day(now);
    record.next_send_at = Some(next);
    let heartbeat = Event::Heartbeat {
        data: Heartbeat::default(),
    };
    let mut due = check(until(next, now), Some(heartbeat), mine);
    due.facts.integrations = std::mem::take(&mut record.integrations_since_ping);
    (Some(record), due)
}

struct Pinger {
    registry: Registry,
    endpoint: reqwest::Url,
    client: reqwest::Client,
    version: Release,
    runtime: Runtime,
    start_at: Option<u64>,
    /// The daemon sends no ping in its first `FIRST_PING_DELAY`, so a `disable`
    /// that starts a daemon comes first.
    quiet_until: u64,
}

impl Pinger {
    fn new(
        registry: Registry,
        endpoint: &str,
        runtime: Runtime,
        started: u64,
    ) -> Result<Self, String> {
        let endpoint = reqwest::Url::parse(endpoint)
            .map_err(|error| format!("the endpoint is not a URL: {error}"))?;
        // A proxy of the environment would see each ping.
        let client = reqwest::Client::builder()
            .timeout(SEND_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| "the HTTP client could not be built".to_owned())?;
        let version = Release::of(env!("CARGO_PKG_VERSION"))
            .ok_or_else(|| "the version of Stash is not x.y.z".to_owned())?;
        Ok(Pinger {
            registry,
            endpoint,
            client,
            version,
            runtime,
            start_at: None,
            quiet_until: started + FIRST_PING_DELAY,
        })
    }

    /// Answer how long to wait before the next check.
    async fn tick(&mut self, now: u64, ready: bool) -> Duration {
        let step = ScheduleStep {
            now,
            ready,
            mine: self.start_at,
            quiet_until: self.quiet_until,
        };
        let Check {
            wait,
            event: due,
            start_at,
            facts,
        } = match self.registry.usage_schedule(step).await {
            Ok(Some(check)) => check,
            Ok(None) => return MAX_SLEEP,
            Err(error) => {
                tracing::debug!("usage analytics: no check: {error}");
                return MAX_SLEEP;
            }
        };
        self.start_at = start_at;
        let Some(event) = due else {
            return wait;
        };
        // A `disable` can come after the check: look again, last.
        match self.registry.usage_recorded().reason {
            None => self.send(event, facts).await,
            Some(why) => tracing::debug!("usage analytics turned off ({why:?}); no ping"),
        }
        wait
    }

    /// One try: a failure only logs.
    async fn send(&self, event: Event, facts: Facts) {
        let ping = Ping::new(event, Context::new(self.version, self.runtime, facts));
        let body = match serde_json::to_vec(&ping) {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!("usage analytics: the ping does not encode: {error}");
                return;
            }
        };
        let answer = self
            .client
            .post(self.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await;
        match answer {
            Ok(answer) if answer.status().is_success() => {
                tracing::info!("usage analytics: sent {}", ping.event.name());
            }
            Ok(answer) => tracing::warn!(
                "usage analytics: {} answered {}",
                ping.event.name(),
                answer.status()
            ),
            Err(error) => {
                tracing::warn!("usage analytics: {} not sent: {error}", ping.event.name())
            }
        }
    }
}

fn next_day(now: u64) -> u64 {
    now.saturating_add_signed(DAY as i64 + fastrand::i64(-JITTER..=JITTER))
}

fn until(next: u64, now: u64) -> Duration {
    Duration::from_secs(next.saturating_sub(now)).min(MAX_SLEEP)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

pub(crate) async fn run(registry: Registry, stop: CancellationToken) {
    let runtime = if crate::runtime::is_agentcore() {
        Runtime::AgentcoreRuntime
    } else {
        Runtime::Other
    };
    match Pinger::new(registry.clone(), ENDPOINT, runtime, unix_now()) {
        Ok(pinger) => serve(pinger, &registry, &stop, unix_now).await,
        Err(error) => tracing::warn!("usage analytics: {error}"),
    }
}

/// Check at once, then when a wait ends or a mount changes.
async fn serve(
    mut pinger: Pinger,
    registry: &Registry,
    stop: &CancellationToken,
    clock: fn() -> u64,
) {
    loop {
        let (mounts, changed) = registry.mounts_and_change();
        let ready = mounts
            .values()
            .any(|mount| matches!(mount.phase(), Phase::Ready { .. }));
        // A stop waits for the check, at most `SEND_TIMEOUT`, so a due ping is
        // not written as sent and then dropped.
        let wait = pinger.tick(clock(), ready).await;
        tokio::select! {
            () = stop.cancelled() => break,
            () = tokio::time::sleep(wait) => {}
            () = changed => {}
        }
    }
}

#[cfg(test)]
mod tests;
