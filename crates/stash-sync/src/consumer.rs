//! The consumers of a mount's queue. Each one reads each stream's log from
//! its own cursor, in groups, and never waits for another.
//!
//! A pass takes one group from each stream in turn, so a stream with many
//! records does not delay the others. A group that fails for a reason that is
//! not about the group makes only its own stream wait, then goes again. A
//! writer keeps a group that it refuses, or that keeps failing past the cap, in
//! its `terminal/`; `redrive` gives it back through `redrive/`. Any other
//! consumer passes that group over.
//! [`crate::writer::SourceWriter`] is the consumer that writes back to a source.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use stash_backend::{BackendError, BackendErrorKind, Grouping, SessionId};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backoff::BackoffPolicy;
use crate::clock::WallClock;
use crate::folder::try_queued_files;
use crate::queue::{ConsumerId, Cursor, Queue, Record};

/// A group holds at most this many records, so a consumer that is far behind
/// takes them in steps and each stream still gets its turn.
pub(crate) const MAX_GROUP_RECORDS: usize = 64;

/// What a consumer does with the records of a queue. The engine
/// ([`crate::SyncEngine`]) gives it each group from its own cursor, and moves
/// the cursor past the group only when [`Consumer::handle`] succeeds.
#[async_trait]
pub trait Consumer: Send + Sync + 'static {
    /// Its cursor in each stream.
    fn id(&self) -> &ConsumerId;
    /// How the engine cuts the records into groups.
    fn grouping(&self) -> Grouping;
    /// Handle one group of one stream. An error of kind `Validation` or
    /// `Malformed` refuses the group at once: a writer keeps it in `terminal/`,
    /// and any other consumer passes it over. Each other error makes the stream
    /// try the group again later.
    async fn handle(&self, records: &[Record]) -> Result<(), BackendError>;
}

/// One consumer of a mount's queue, or why it did not start.
pub enum ConsumerInput {
    Started(Arc<dyn Consumer>),
    /// The consumer `id` did not start, because of `reason`.
    Down {
        id: ConsumerId,
        reason: String,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ConsumerOptions {
    pub(crate) backoff: BackoffPolicy,
    pub(crate) scan_interval: Duration,
}

/// Why each paused consumer waits, by its label. Each task changes its own
/// entry, and `status` reads them all ([`crate::SyncEngine::paused`]).
pub(crate) type Paused = Arc<Mutex<BTreeMap<String, String>>>;

/// A group of one stream in a writer's `terminal/` or `redrive/`, or in the
/// `dequeued/` where an update puts the writes that no writer sends.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalGroup {
    pub stream: SessionId,
    pub first: u64,
    pub last: u64,
    pub records: Vec<Record>,
    /// Why the last send failed, as the error prints it.
    pub error: String,
    pub failed_at: f64,
}

/// The records from `first` to `last` of one stream.
struct Group {
    first: u64,
    last: u64,
    records: Vec<Record>,
}

struct Retry {
    /// The sends that failed in a row.
    attempts: u32,
    /// The next send is not before this.
    at: Instant,
    /// Why the last send failed, for `status`.
    error: String,
}

pub(crate) struct ConsumerTask {
    queue: Queue,
    consumer: Arc<dyn Consumer>,
    /// The consumer's name in logs, in `status`, and in `writers/`.
    label: String,
    grouping: Grouping,
    wall: Arc<dyn WallClock>,
    options: ConsumerOptions,
    paused: Paused,
    /// Kept only in memory: a new daemon tries each group again at once.
    retries: HashMap<SessionId, Retry>,
    /// When the next retry is due, from the last pass.
    next_due: Option<Instant>,
}

impl ConsumerTask {
    pub(crate) fn new(
        queue: Queue,
        consumer: Arc<dyn Consumer>,
        wall: Arc<dyn WallClock>,
        options: ConsumerOptions,
        paused: Paused,
    ) -> Self {
        ConsumerTask {
            queue,
            label: consumer.id().label(),
            grouping: consumer.grouping(),
            consumer,
            wall,
            options,
            paused,
            retries: HashMap::new(),
            next_due: None,
        }
    }

    pub(crate) async fn run(mut self, mut appends: watch::Receiver<u64>, stop: CancellationToken) {
        let mut actor_runs = true;
        while !stop.is_cancelled() {
            if self.send_one_group_per_stream(&stop).await {
                continue;
            }
            let scan = self.options.scan_interval;
            let wait = self.next_due.map_or(scan, |due| {
                due.saturating_duration_since(Instant::now()).min(scan)
            });
            tokio::select! {
                () = stop.cancelled() => break,
                changed = appends.changed(), if actor_runs => actor_runs = changed.is_ok(),
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// The oldest redriven group, and one group from each stream. Returns
    /// whether any group is done: sent, or in `terminal/`, with its cursor or its
    /// `redrive/` file updated.
    async fn send_one_group_per_stream(&mut self, stop: &CancellationToken) -> bool {
        let started = Instant::now();

        // Redrive one group
        let mut moved = self.redrive_one(stop).await;
        let queue = self.queue.clone();

        // List all the streams
        let streams = run_blocking(move || Ok(queue.streams()))
            .await
            .unwrap_or_default();
        for stream in streams {
            if stop.is_cancelled() {
                break;
            }
            if self.is_waiting(&stream) {
                continue;
            }
            let (queue, consumer) = (self.queue.clone(), self.consumer.id().clone());
            let (grouping, now) = (self.grouping.clone(), self.wall.unix_secs());
            let id = stream.clone();
            let group = match run_blocking(move || {
                next_group(&queue, &id, &consumer, &grouping, now)
            })
            .await
            {
                Ok(Some(group)) => group,
                Ok(None) => continue,
                Err(error) => {
                    tracing::error!(
                        "sync: {} could not read stream {stream}: {error}",
                        self.label
                    );
                    continue;
                }
            };
            // A group whose send a stop ends keeps its range in the cursor, so
            // the next engine sends the same group again.
            let Some(sent) = self.send_records(&group.records, stop).await else {
                break;
            };
            moved |= self.apply_send_result(stream, group, sent).await;
        }

        // A retry that was due when this pass started, and still has that time,
        // sent nothing in it: its stream could not be read. A past time here
        // would wake the writer at once, again and again.
        self.next_due = self
            .retries
            .values()
            .map(|retry| retry.at)
            .filter(|at| *at > started)
            .min();
        let mut paused = self.paused.lock().unwrap_or_else(PoisonError::into_inner);
        if self.retries.is_empty() {
            paused.remove(&self.label);
        } else {
            let errors: BTreeSet<&str> = self
                .retries
                .values()
                .map(|retry| retry.error.as_str())
                .collect();
            let why = format!(
                "{} waiting to send again: {}",
                self.retries.len(),
                errors.into_iter().collect::<Vec<_>>().join("; ")
            );
            paused.insert(self.label.clone(), why);
        }
        moved
    }

    /// Give `records` to the consumer. `None` when `stop` ends it first.
    async fn send_records(
        &self,
        records: &[Record],
        stop: &CancellationToken,
    ) -> Option<Result<(), BackendError>> {
        tokio::select! {
            () = stop.cancelled() => None,
            handled = self.consumer.handle(records) => Some(handled),
        }
    }

    async fn apply_send_result(
        &mut self,
        stream: SessionId,
        group: Group,
        sent: Result<(), BackendError>,
    ) -> bool {
        let Some(terminal) = self.classify_send_result(&stream, sent) else {
            return false;
        };
        let (queue, label, consumer, failed_at, id) = (
            self.queue.clone(),
            self.label.clone(),
            self.consumer.id().clone(),
            self.wall.unix_secs(),
            stream.clone(),
        );
        let finished = run_blocking(move || {
            // Only a writer keeps what it gave up on: its `terminal/` holds
            // write-back that `delete` counts and `redrive` sends again. Any
            // other consumer passes the group over.
            if let Some(error) = terminal
                && matches!(consumer, ConsumerId::Writer(_))
            {
                let terminal = TerminalGroup {
                    stream: id.clone(),
                    first: group.first,
                    last: group.last,
                    records: group.records,
                    error,
                    failed_at,
                };
                write_terminal(&queue, &queue.terminal_dir(&label), &terminal)?;
            }
            let cursor = Cursor {
                next: group.last + 1,
                sending: None,
            };
            queue.save_cursor(&id, &consumer, cursor)
        })
        .await;
        match finished {
            Ok(()) => {
                self.retries.remove(&stream);
                true
            }
            Err(error) => {
                // The range stays in `cursor.sending`; the wait keeps the group
                // from going again at once.
                tracing::error!("sync: {} could not save a sent group: {error}", self.label);
                self.retry_later(&stream, error.to_string());
                false
            }
        }
    }

    /// `Some(None)` when the group is sent, `Some(Some(error))` when it goes
    /// to `terminal/`, and `None` when its stream retries later.
    fn classify_send_result(
        &mut self,
        stream: &SessionId,
        sent: Result<(), BackendError>,
    ) -> Option<Option<String>> {
        let error = match sent {
            Ok(()) => return Some(None),
            Err(error) => error,
        };
        // The store refuses the group itself, so no later send of it can succeed.
        if matches!(
            error.kind,
            BackendErrorKind::Validation | BackendErrorKind::Malformed
        ) {
            tracing::error!(
                "sync: {} refused a group ({error}); it is in terminal/",
                self.label
            );
            return Some(Some(error.to_string()));
        }
        let attempts = self
            .retries
            .get(stream)
            .map_or(1, |retry| retry.attempts.saturating_add(1));
        if attempts >= self.options.backoff.max_attempts {
            tracing::error!(
                "sync: {} failed {attempts} times ({error}); the group is in terminal/",
                self.label
            );
            return Some(Some(error.to_string()));
        }
        tracing::warn!(
            "sync: {} failed ({error}); it sends the group again later",
            self.label
        );
        self.retry_later(stream, error.to_string());
        None
    }

    /// Make `stream` wait longer before its next send, and keep `error` for
    /// `status`.
    fn retry_later(&mut self, stream: &SessionId, error: String) {
        let now = Instant::now();
        let retry = self.retries.entry(stream.clone()).or_insert(Retry {
            attempts: 0,
            at: now,
            error: String::new(),
        });
        retry.attempts = retry.attempts.saturating_add(1);
        retry.at = now + self.options.backoff.delay_after(retry.attempts);
        retry.error = error;
    }

    /// Send the oldest group in `redrive/` once. The user asked for it, so it
    /// goes even while its stream waits, and any failure puts it back in
    /// `terminal/` with the new error. Returns whether its file left `redrive/`.
    async fn redrive_one(&mut self, stop: &CancellationToken) -> bool {
        let (queue, label) = (self.queue.clone(), self.label.clone());
        let next = run_blocking(move || oldest_redrive(&queue, &label)).await;
        let Some((path, mut terminal)) = next.unwrap_or_else(|error| {
            tracing::error!("sync: {} could not read redrive/: {error}", self.label);
            None
        }) else {
            return false;
        };
        let Some(sent) = self.send_records(&terminal.records, stop).await else {
            return false;
        };
        if let Err(error) = &sent {
            tracing::error!(
                "sync: {} could not send a redriven group ({error}); it is back in terminal/",
                self.label
            );
        }
        let (queue, label, failed_at) = (
            self.queue.clone(),
            self.label.clone(),
            self.wall.unix_secs(),
        );
        let finished = run_blocking(move || {
            if let Err(error) = sent {
                terminal.error = error.to_string();
                terminal.failed_at = failed_at;
                write_terminal(&queue, &queue.terminal_dir(&label), &terminal)?;
            }
            remove_if_present(&path)
        })
        .await;
        finished
            .inspect_err(|error| {
                tracing::error!(
                    "sync: {} could not move a redriven group: {error}",
                    self.label
                );
            })
            .is_ok()
    }

    fn is_waiting(&self, stream: &SessionId) -> bool {
        self.retries
            .get(stream)
            .is_some_and(|retry| retry.at > Instant::now())
    }
}

fn next_group(
    queue: &Queue,
    stream: &SessionId,
    consumer: &ConsumerId,
    grouping: &Grouping,
    now: f64,
) -> io::Result<Option<Group>> {
    let mut cursor = queue.read_cursor(stream, consumer)?;
    let (first, last) = match cursor.sending {
        Some(range) => range,
        None => {
            let records = queue.read_records(stream, cursor.next, MAX_GROUP_RECORDS)?;
            let Some((first, head)) = records.first() else {
                return Ok(None);
            };
            let range = match head {
                Record::Ingest { .. } | Record::Note { .. } => (*first, *first),
                Record::Turns { .. } => {
                    let turns: Vec<&(u64, Record)> = records
                        .iter()
                        .take_while(|(_, record)| matches!(record, Record::Turns { .. }))
                        .collect();
                    let Some((last, newest)) = turns
                        .last()
                        .map(|(seq, record)| (*seq, record.appended_at()))
                    else {
                        return Ok(None);
                    };
                    // A held group goes at a later pass: an append or the
                    // scan starts one.
                    let held_until = newest + grouping.idle.as_secs_f64();
                    if turns.len() < grouping.min_records && now < held_until {
                        return Ok(None);
                    }
                    (*first, last)
                }
            };
            cursor.sending = Some(range);
            queue.save_cursor(stream, consumer, cursor)?;
            range
        }
    };

    let len = usize::try_from(last - first + 1).unwrap_or(usize::MAX);
    let records: Vec<Record> = queue
        .read_records(stream, first, len)?
        .into_iter()
        .filter(|(seq, _)| *seq <= last)
        .map(|(_, record)| record)
        .collect();
    Ok(Some(Group {
        first,
        last,
        records,
    }))
}

/// Write `terminal` into `dir`, as `<stream>-<first>-<last>.json`.
pub(crate) fn write_terminal(
    queue: &Queue,
    dir: &Path,
    terminal: &TerminalGroup,
) -> io::Result<()> {
    let name = format!(
        "{}-{:020}-{:020}.json",
        terminal.stream, terminal.first, terminal.last
    );
    let bytes = serde_json::to_vec_pretty(terminal).map_err(io::Error::other)?;
    queue.write(&dir.join(name), &bytes)
}

/// The oldest group in the `redrive/` of `writer`. A file that does not parse
/// goes back to `terminal/` as it is, so it does not stop the ones after it.
fn oldest_redrive(queue: &Queue, writer: &str) -> io::Result<Option<(PathBuf, TerminalGroup)>> {
    for path in try_queued_files(&queue.redrive_dir(writer))? {
        match std::fs::read(&path).map(|bytes| serde_json::from_slice::<TerminalGroup>(&bytes)) {
            Ok(Ok(terminal)) => return Ok(Some((path, terminal))),
            Ok(Err(error)) => {
                tracing::error!(
                    "sync: {} does not parse ({error}); it goes back to terminal/",
                    path.display()
                );
                let Some(name) = path.file_name() else {
                    continue;
                };
                queue.create_dir(&queue.terminal_dir(writer))?;
                std::fs::rename(&path, queue.terminal_dir(writer).join(name))?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Run a step that reads or writes files on a blocking thread.
pub(crate) async fn run_blocking<T, F>(step: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> io::Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(step)
        .await
        .map_err(io::Error::other)?
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RedriveResult {
    pub moved: usize,
    pub failed: usize,
}

impl RedriveResult {
    pub fn add(&mut self, other: Self) {
        self.moved += other.moved;
        self.failed += other.failed;
    }
}

/// Give each group in each writer's `terminal/` back to that writer, through its
/// `redrive/`. Only that writer sends it again.
pub fn redrive(queue: &Queue) -> RedriveResult {
    let mut report = RedriveResult::default();
    let writers = queue.try_writers().unwrap_or_else(|error| {
        tracing::error!("redrive: could not list the writers: {error}");
        report.failed += 1;
        Vec::new()
    });
    for writer in writers {
        let files = try_queued_files(&queue.terminal_dir(&writer)).unwrap_or_else(|error| {
            tracing::error!("redrive: could not read the terminal/ of {writer}: {error}");
            report.failed += 1;
            Vec::new()
        });
        for path in files {
            let moved = path.file_name().map_or_else(
                || Err(io::Error::other("a terminal group has no file name")),
                |name| {
                    queue
                        .create_dir(&queue.redrive_dir(&writer))
                        .and_then(|()| {
                            std::fs::rename(&path, queue.redrive_dir(&writer).join(name))
                        })
                },
            );
            match moved {
                Ok(()) => report.moved += 1,
                Err(error) => {
                    tracing::error!("redrive: could not move {}: {error}", path.display());
                    report.failed += 1;
                }
            }
        }
    }
    report
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use crate::queue::UnsentWrites;
    use crate::writer::SourceWriter;
    use async_trait::async_trait;
    use stash_backend::testing::FakeSource;
    use stash_backend::{
        AnySource, Capability, EventId, NoteCopy, Result as BackendResult, Role, TrajectoryBatch,
        Turn, WriteBack, WriteItem, from_epoch_secs,
    };

    /// A writer's source: it records each batch it takes.
    #[derive(Default)]
    pub(crate) struct FakeSink {
        events: Mutex<Vec<TrajectoryBatch>>,
        grouping: Grouping,
        /// If set, `ingest` fails with this error.
        fail_with: Mutex<Option<BackendError>>,
        /// If set, `ingest` fails one time only.
        fails_once: bool,
        /// If set, `ingest` fails only for this stream.
        fails_for: Option<String>,
        /// If set, `ingest` never returns.
        hangs: bool,
    }

    impl FakeSink {
        pub(crate) fn failing(error: BackendError) -> Self {
            FakeSink {
                fail_with: Mutex::new(Some(error)),
                ..FakeSink::default()
            }
        }

        fn failing_once(error: BackendError) -> Self {
            FakeSink {
                fails_once: true,
                ..FakeSink::failing(error)
            }
        }

        fn failing_for(stream: &str, error: BackendError) -> Self {
            FakeSink {
                fails_for: Some(stream.to_string()),
                ..FakeSink::failing(error)
            }
        }

        pub(crate) fn grouping_by(self, grouping: Grouping) -> Self {
            FakeSink { grouping, ..self }
        }

        pub(crate) fn hanging() -> Self {
            FakeSink {
                hangs: true,
                ..FakeSink::default()
            }
        }

        fn recover(&self) {
            *self.fail_with.lock().unwrap() = None;
        }

        pub(crate) fn events(&self) -> Vec<TrajectoryBatch> {
            self.events.lock().unwrap().clone()
        }

        /// The text of each turn of each event, event by event.
        fn texts(&self) -> Vec<Vec<String>> {
            self.events()
                .iter()
                .map(|event| event.turns.iter().map(|turn| turn.text.clone()).collect())
                .collect()
        }
    }

    #[async_trait]
    impl AnySource for FakeSink {
        fn can(&self, capability: Capability) -> bool {
            capability == Capability::Ingest
        }

        fn writes(&self, what: WriteBack) -> bool {
            what == WriteBack::Trajectory
        }

        fn grouping(&self) -> Grouping {
            self.grouping.clone()
        }

        /// Each send is one request, in a `request` span, as a real source makes one.
        async fn ingest(&self, item: WriteItem<'_>) -> BackendResult<EventId> {
            let WriteItem::Trajectory(batch) = item else {
                return Err(BackendError::unsupported());
            };
            stash_backend::observed_request("fake", async {
                if self.hangs {
                    std::future::pending::<()>().await;
                }
                let applies = self
                    .fails_for
                    .as_deref()
                    .is_none_or(|stream| stream == batch.session.as_str());
                let fail = if !applies {
                    None
                } else if self.fails_once {
                    self.fail_with.lock().unwrap().take()
                } else {
                    self.fail_with.lock().unwrap().clone()
                };
                if let Some(error) = fail {
                    return Err(error);
                }
                let mut events = self.events.lock().unwrap();
                events.push(batch.clone());
                Ok(EventId::from(format!("evt-{}", events.len()).as_str()))
            })
            .await
        }
    }

    /// A mount folder under a new data root.
    pub(crate) fn scratch() -> Queue {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "acm-writer-{}-{}/mounts/team",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Queue::new(root)
    }

    pub(crate) fn cleanup(queue: &Queue) {
        let _ = std::fs::remove_dir_all(queue.root().parent().unwrap().parent().unwrap());
    }

    pub(crate) fn writer(name: &str) -> String {
        name.to_string()
    }

    fn stream(name: &str) -> SessionId {
        SessionId::try_from(name).unwrap()
    }

    const NOW: f64 = 1_000.0;

    /// A writer `memory` over `queue`, with no wait between sends, that gives
    /// a failing group `max_attempts` sends, at the wall time `now`.
    fn writer_over(
        queue: &Queue,
        source: Arc<FakeSink>,
        max_attempts: u32,
        now: f64,
    ) -> ConsumerTask {
        writer_called("memory", queue, source, max_attempts, now)
    }

    /// [`writer_over`], for the writer `name`.
    fn writer_called(
        name: &str,
        queue: &Queue,
        source: Arc<FakeSink>,
        max_attempts: u32,
        now: f64,
    ) -> ConsumerTask {
        let writer = sending_to(name, queue, source, Duration::from_millis(200));
        task_over(queue, writer, max_attempts, now)
    }

    /// `consumer` over `queue`, with no wait between attempts, that gives a
    /// failing group `max_attempts` attempts, at the wall time `now`.
    fn task_over(
        queue: &Queue,
        consumer: Arc<dyn Consumer>,
        max_attempts: u32,
        now: f64,
    ) -> ConsumerTask {
        let options = ConsumerOptions {
            backoff: BackoffPolicy {
                base: Duration::ZERO,
                max_delay: Duration::ZERO,
                max_attempts,
            },
            scan_interval: Duration::from_millis(10),
        };
        let wall = FixedClock {
            nanos: (now * 1e9) as u128,
        };
        ConsumerTask::new(
            queue.clone(),
            consumer,
            Arc::new(wall),
            options,
            Paused::default(),
        )
    }

    /// `source` as the writer `name`.
    fn sending_to(
        name: &str,
        queue: &Queue,
        source: Arc<dyn AnySource>,
        send_time_limit: Duration,
    ) -> Arc<dyn Consumer> {
        let id = ConsumerId::Writer(writer(name));
        Arc::new(SourceWriter::new(id, queue, source, send_time_limit))
    }

    fn turn_record(appended_at: f64, batch: TrajectoryBatch) -> Record {
        Record::Turns {
            appended_at,
            read_to: 0,
            batch,
        }
    }

    fn ingest_record(appended_at: f64, batch: TrajectoryBatch) -> Record {
        Record::Ingest { appended_at, batch }
    }

    /// Append one record, made by `record`, with one turn for each of `texts`.
    fn append(
        queue: &Queue,
        name: &str,
        record: fn(f64, TrajectoryBatch) -> Record,
        texts: &[&str],
        at: f64,
    ) {
        let turns = texts
            .iter()
            .map(|text| {
                Turn::new(
                    Role::User,
                    *text,
                    from_epoch_secs(at),
                    format!("{name}-{text}"),
                )
            })
            .collect();
        let batch = TrajectoryBatch::new(SessionId::try_from(name).unwrap(), turns);
        queue.append(&stream(name), &record(at, batch)).unwrap();
    }

    fn cursor(queue: &Queue, name: &str) -> Cursor {
        queue
            .read_cursor(&stream(name), &ConsumerId::Writer(writer("memory")))
            .unwrap()
    }

    const NO_LIMIT: u32 = u32::MAX;

    #[tokio::test]
    async fn three_turn_records_of_a_stream_go_out_as_one_event() {
        let queue = scratch();
        for text in ["a", "b", "c"] {
            append(&queue, "s1", turn_record, &[text], NOW);
        }
        let source = Arc::new(FakeSink::default());

        assert!(
            writer_over(&queue, source.clone(), NO_LIMIT, NOW)
                .send_one_group_per_stream(&CancellationToken::new())
                .await
        );

        assert_eq!(source.texts(), [["a", "b", "c"]]);
        assert_eq!(cursor(&queue, "s1").next, 3);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn fewer_turn_records_wait_until_the_newest_is_thirty_seconds_old() {
        let queue = scratch();
        append(&queue, "s1", turn_record, &["a"], NOW);
        append(&queue, "s1", turn_record, &["b"], NOW);
        let source = Arc::new(FakeSink::default());

        assert!(
            !writer_over(&queue, source.clone(), NO_LIMIT, NOW + 29.0)
                .send_one_group_per_stream(&CancellationToken::new())
                .await
        );
        assert!(source.events().is_empty());

        assert!(
            writer_over(&queue, source.clone(), NO_LIMIT, NOW + 30.0)
                .send_one_group_per_stream(&CancellationToken::new())
                .await
        );
        assert_eq!(source.texts(), [["a", "b"]]);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_group_is_cut_into_calls_before_each_passes_fifty_kilobytes() {
        let queue = scratch();
        let text = "x".repeat(30 * 1024);
        for _ in 0..3 {
            append(&queue, "s1", turn_record, &[&text], NOW);
        }
        let source = Arc::new(FakeSink::default());

        writer_over(&queue, source.clone(), NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(
            source.events().len(),
            3,
            "two 30 KB turns do not fit in one call"
        );
        assert_eq!(cursor(&queue, "s1").next, 3);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn an_ingest_record_goes_out_alone_and_at_once() {
        let queue = scratch();
        append(&queue, "r1", ingest_record, &["one"], NOW);
        append(&queue, "r1", ingest_record, &["two"], NOW);
        let source = Arc::new(FakeSink::default());
        let mut writer = writer_over(&queue, source.clone(), NO_LIMIT, NOW);

        writer
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        assert_eq!(source.texts(), [["one"]]);
        writer
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        assert_eq!(source.texts(), [["one"], ["two"]]);
        cleanup(&queue);
    }

    /// The note `name` of the store `s1` with `text`, saved at `saved` seconds.
    fn note(name: &str, text: &str, saved: u64) -> NoteCopy {
        NoteCopy {
            store: "s1".into(),
            name: name.into(),
            text: text.into(),
            saved_at: std::time::UNIX_EPOCH + Duration::from_secs(saved),
        }
    }

    /// The writer `name` over `queue`, which sends to `source`.
    fn writer_to(name: &str, queue: &Queue, source: Arc<dyn AnySource>) -> ConsumerTask {
        let writer = sending_to(name, queue, source, Duration::from_millis(200));
        task_over(queue, writer, NO_LIMIT, NOW)
    }

    /// The text of each record that `source` lists.
    async fn listed(source: &FakeSource) -> Vec<String> {
        let listed = source.list(&Default::default()).await.unwrap();
        let mut texts = Vec::new();
        for entry in listed.items {
            let content = source.get(&entry.id).await.unwrap();
            texts.push(String::from_utf8(content.bytes.to_vec()).unwrap());
        }
        texts
    }

    #[tokio::test]
    async fn a_note_is_one_record_that_a_newer_text_updates_after_the_trim_of_its_stream() {
        let queue = scratch();
        let source = Arc::new(FakeSource::new("memory").taking_notes());
        let mut memory = writer_to("memory", &queue, source.clone());
        let stop = CancellationToken::new();
        queue
            .append_note(&stream("s1"), note("s1/build", "one", 10), NOW)
            .unwrap();
        memory.send_one_group_per_stream(&stop).await;

        std::fs::remove_dir_all(queue.stream_dir(&stream("s1"))).unwrap();
        queue
            .append_note(&stream("s1"), note("s1/build", "two", 20), NOW)
            .unwrap();
        memory.send_one_group_per_stream(&stop).await;

        let texts = listed(&source).await;
        cleanup(&queue);
        assert_eq!(source.notes().len(), 2, "each text is sent");
        assert_eq!(texts, ["two"], "the newer text updates the one record");
    }

    #[tokio::test]
    async fn an_update_of_a_record_that_is_gone_creates_the_record_once() {
        let queue = scratch();
        let records = queue.records_file("memory");
        let gone = r#"{"build": {"record": "gone", "saved_at": {"secs_since_epoch": 1, "nanos_since_epoch": 0}}}"#;
        queue.write(&records, gone.as_bytes()).unwrap();
        let source = Arc::new(FakeSource::new("memory").taking_notes());
        let mut memory = writer_to("memory", &queue, source.clone());
        queue
            .append_note(&stream("s1"), note("build", "text", 10), NOW)
            .unwrap();

        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        let texts = listed(&source).await;
        let kept = std::fs::read_to_string(&records).unwrap();
        cleanup(&queue);
        assert_eq!(texts, ["text"]);
        assert!(
            !kept.contains("gone"),
            "the new record replaces the gone one: {kept}"
        );
    }

    #[tokio::test]
    async fn each_writer_sends_only_what_its_source_writes_back_and_passes_over_the_rest() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["hello"], NOW);
        queue
            .append_note(&stream("s1"), note("build", "a note", 10), NOW)
            .unwrap();
        let turns = Arc::new(FakeSink::default());
        let notes = Arc::new(FakeSource::new("notes").taking_notes());
        let mut turn_writer = writer_called("turns", &queue, turns.clone(), NO_LIMIT, NOW);
        let mut note_writer = writer_to("notes", &queue, notes.clone());
        let stop = CancellationToken::new();

        for _ in 0..2 {
            turn_writer.send_one_group_per_stream(&stop).await;
            note_writer.send_one_group_per_stream(&stop).await;
        }

        let unsent = UnsentWrites::count(&queue, Some(&[writer("turns"), writer("notes")]));
        cleanup(&queue);
        assert_eq!(turns.texts(), [["hello"]]);
        assert_eq!(notes.notes(), [note("build", "a note", 10)]);
        assert_eq!(
            unsent.unwrap(),
            UnsentWrites::default(),
            "each writer passed the other kind over, and none went to terminal/"
        );
    }

    #[tokio::test]
    async fn a_redrive_of_an_older_text_of_a_note_does_not_replace_the_newer_text() {
        let queue = scratch();
        let source = Arc::new(FakeSource::new("memory").taking_notes());
        source.refuse_next_notes(1);
        let mut memory = writer_to("memory", &queue, source.clone());
        let stop = CancellationToken::new();
        queue
            .append_note(&stream("s1"), note("build", "old", 10), NOW)
            .unwrap();
        memory.send_one_group_per_stream(&stop).await;
        queue
            .append_note(&stream("s1"), note("build", "new", 20), NOW)
            .unwrap();
        memory.send_one_group_per_stream(&stop).await;

        let redriven = redrive(&queue);
        memory.send_one_group_per_stream(&stop).await;

        let texts = listed(&source).await;
        let unsent = UnsentWrites::count(&queue, Some(&[writer("memory")]));
        cleanup(&queue);
        assert_eq!(redriven.moved, 1, "the refused old text was in terminal/");
        assert_eq!(texts, ["new"]);
        assert_eq!(
            source.notes(),
            [note("build", "new", 20)],
            "the old text is not sent"
        );
        assert_eq!(unsent.unwrap(), UnsentWrites::default());
    }

    #[tokio::test]
    async fn a_stream_with_many_records_gets_one_group_per_pass_like_any_other() {
        let queue = scratch();
        for text in ["1", "2", "3", "4", "5"] {
            append(&queue, "a-busy", ingest_record, &[text], NOW);
        }
        append(&queue, "b-quiet", ingest_record, &["quiet"], NOW);
        let source = Arc::new(FakeSink::default());

        writer_over(&queue, source.clone(), NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["1"], ["quiet"]]);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_failing_group_holds_only_its_own_stream_and_keeps_its_range() {
        let queue = scratch();
        append(&queue, "bad", ingest_record, &["stuck"], NOW);
        append(&queue, "good", ingest_record, &["sent"], NOW);
        let source = Arc::new(FakeSink::failing_for("bad", BackendError::throttled()));
        let mut writer = writer_over(&queue, source.clone(), NO_LIMIT, NOW);

        writer
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["sent"]]);
        assert_eq!(
            cursor(&queue, "bad"),
            Cursor {
                next: 0,
                sending: Some((0, 0))
            }
        );
        assert!(
            !writer.paused.lock().unwrap().is_empty(),
            "status names the wait"
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_group_sent_again_after_a_failure_covers_the_same_records() {
        let queue = scratch();
        for text in ["a", "b", "c"] {
            append(&queue, "s1", turn_record, &[text], NOW);
        }
        let source = Arc::new(FakeSink::failing_once(BackendError::unavailable()));
        let mut writer = writer_over(&queue, source.clone(), NO_LIMIT, NOW);
        writer
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        append(&queue, "s1", turn_record, &["d"], NOW);

        writer
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(
            source.texts(),
            [["a", "b", "c"]],
            "d waits for the next group"
        );
        assert_eq!(cursor(&queue, "s1").next, 3);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_group_that_fails_its_last_attempt_goes_to_terminal_and_the_stream_goes_on() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["lost"], NOW);
        append(&queue, "s1", ingest_record, &["next"], NOW);
        let source = Arc::new(FakeSink::failing(BackendError::unavailable()));
        let mut memory = writer_over(&queue, source.clone(), 2, NOW);
        let terminal = || try_queued_files(&queue.terminal_dir(&writer("memory"))).unwrap();
        let stop = CancellationToken::new();

        memory.send_one_group_per_stream(&stop).await;
        assert!(terminal().is_empty(), "the first failure retries");
        memory.send_one_group_per_stream(&stop).await;
        assert_eq!(
            terminal().len(),
            1,
            "the second failure is the last attempt"
        );
        source.recover();
        memory.send_one_group_per_stream(&stop).await;

        assert_eq!(source.texts(), [["next"]]);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_refused_group_goes_to_terminal_at_once_and_the_stream_goes_on() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["refused"], NOW);
        append(&queue, "s1", ingest_record, &["next"], NOW);
        let source = Arc::new(FakeSink::failing_once(BackendError::validation()));
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);

        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["next"]]);
        let terminal = try_queued_files(&queue.terminal_dir(&writer("memory"))).unwrap();
        let group: TerminalGroup =
            serde_json::from_slice(&std::fs::read(&terminal[0]).unwrap()).unwrap();
        assert_eq!((group.first, group.last), (0, 0));
        assert_eq!(group.error, BackendError::validation().to_string());
        assert_eq!(group.records[0].batch().unwrap().turns[0].text, "refused");
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_redriven_group_is_sent_again_and_leaves_terminal() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["again"], NOW);
        let source = Arc::new(FakeSink::failing(BackendError::validation()));
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);
        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        source.recover();

        assert_eq!(
            redrive(&queue),
            RedriveResult {
                moved: 1,
                failed: 0
            }
        );
        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["again"]]);
        assert_eq!(
            UnsentWrites::count(&queue, Some(&[writer("memory")])).unwrap(),
            UnsentWrites::default()
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_redriven_group_gets_one_send_and_goes_back_to_terminal_when_it_fails() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["again"], NOW);
        let refusing = Arc::new(FakeSink::failing(BackendError::validation()));
        writer_over(&queue, refusing, NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        redrive(&queue);
        append(&queue, "s2", ingest_record, &["other"], NOW);
        let source = Arc::new(FakeSink::failing_for("s1", BackendError::unavailable()));
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);

        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["other"]]);
        assert!(memory.retries.is_empty(), "no stream waits for a redrive");
        assert!(
            try_queued_files(&queue.redrive_dir("memory"))
                .unwrap()
                .is_empty()
        );
        let terminal = try_queued_files(&queue.terminal_dir("memory")).unwrap();
        let [file] = terminal.as_slice() else {
            panic!("one group in terminal/: {terminal:?}");
        };
        let group: TerminalGroup = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(
            group.error,
            BackendError::unavailable().to_string(),
            "it keeps the new error"
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn status_names_each_distinct_error_of_the_waiting_streams_once() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["one"], NOW);
        append(&queue, "s2", ingest_record, &["two"], NOW);
        let source = Arc::new(FakeSink::failing(BackendError::unavailable()));
        let mut memory = writer_over(&queue, source, NO_LIMIT, NOW);

        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        let why = memory.paused.lock().unwrap().get("memory").cloned();
        assert_eq!(
            why,
            Some(format!(
                "2 waiting to send again: {}",
                BackendError::unavailable()
            ))
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_redriven_group_is_sent_even_while_its_stream_waits() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["again"], NOW);
        let refusing = Arc::new(FakeSink::failing(BackendError::validation()));
        writer_over(&queue, refusing, NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        redrive(&queue);
        let source = Arc::new(FakeSink::default());
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);
        let waits = Retry {
            attempts: 1,
            at: Instant::now() + Duration::from_secs(60 * 60),
            error: "down".to_string(),
        };
        memory.retries.insert(stream("s1"), waits);

        memory
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["again"]]);
        assert_eq!(
            memory
                .retries
                .get(&stream("s1"))
                .map(|retry| retry.attempts),
            Some(1),
            "the redrive leaves the stream's own wait alone"
        );
        cleanup(&queue);
    }

    /// A consumer that is not a writer: it keeps the records that it gets.
    struct Recording {
        id: ConsumerId,
        got: Mutex<Vec<Record>>,
        /// If set, it refuses each group, as a store refuses a bad one.
        refuses: bool,
    }

    impl Recording {
        fn tracker(refuses: bool) -> Arc<Self> {
            Arc::new(Recording {
                id: ConsumerId::ReadSignals,
                got: Mutex::new(Vec::new()),
                refuses,
            })
        }
    }

    #[async_trait]
    impl Consumer for Recording {
        fn id(&self) -> &ConsumerId {
            &self.id
        }

        fn grouping(&self) -> Grouping {
            Grouping {
                min_records: 1,
                ..Grouping::default()
            }
        }

        async fn handle(&self, records: &[Record]) -> Result<(), BackendError> {
            if self.refuses {
                return Err(BackendError::validation());
            }
            self.got.lock().unwrap().extend_from_slice(records);
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_trim_keeps_each_record_until_the_read_tracker_takes_it() {
        let queue = scratch();
        append(&queue, "s1", turn_record, &["read"], NOW);
        append(&queue, "s1", turn_record, &["more"], NOW);
        let sent = Cursor {
            next: 2,
            sending: None,
        };
        let memory = ConsumerId::Writer(writer("memory"));
        queue.save_cursor(&stream("s1"), &memory, sent).unwrap();
        let reads = Recording::tracker(false);
        let consumers = [memory, ConsumerId::ReadSignals];
        let mut tracker = task_over(&queue, reads.clone(), NO_LIMIT, NOW);

        queue.trim_sent_records(&consumers, Duration::from_secs(3600), NOW);
        let before = queue.read_records(&stream("s1"), 0, 10).unwrap().len();
        tracker
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        let read = queue
            .read_cursor(&stream("s1"), &ConsumerId::ReadSignals)
            .unwrap();
        let written = cursor(&queue, "s1");
        queue.trim_sent_records(&consumers, Duration::from_secs(3600), NOW);
        let after = queue.read_records(&stream("s1"), 0, 10).unwrap().len();
        cleanup(&queue);

        assert_eq!(
            before, 2,
            "the writer has sent both, but the tracker has not read them"
        );
        assert_eq!(reads.got.lock().unwrap().len(), 2, "it gets each record");
        assert_eq!(read.next, 2);
        assert_eq!(written.next, 2, "the tracker moves only its own cursor");
        assert_eq!(
            after, 1,
            "a passed record goes; the newest stays for its seq"
        );
    }

    #[tokio::test]
    async fn a_consumer_that_is_not_a_writer_passes_a_refused_group_over_and_takes_no_writer_group()
    {
        let queue = scratch();
        append(&queue, "s1", turn_record, &["bad"], NOW);
        let redriven = queue.redrive_dir(&writer("memory")).join("s0-0-0.json");
        std::fs::create_dir_all(redriven.parent().unwrap()).unwrap();
        std::fs::write(&redriven, b"{}").unwrap();
        let mut tracker = task_over(&queue, Recording::tracker(true), NO_LIMIT, NOW);

        tracker
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        let read = queue
            .read_cursor(&stream("s1"), &ConsumerId::ReadSignals)
            .unwrap();
        let writers = std::fs::read_dir(queue.root().join("writers"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        let kept = redriven.is_file();
        cleanup(&queue);

        assert_eq!(read.next, 1, "a refused group is passed over");
        assert_eq!(
            writers,
            ["memory"],
            "it makes no folder of its own in writers/"
        );
        assert!(kept, "it takes no group from a writer's redrive/");
    }

    #[tokio::test]
    async fn each_writer_sends_every_record_from_its_own_cursor() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["both"], NOW);
        let first = Arc::new(FakeSink::default());
        let second = Arc::new(FakeSink::default());
        let mut other = writer_called("other", &queue, second.clone(), NO_LIMIT, NOW);

        writer_over(&queue, first.clone(), NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;
        other
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(first.texts(), [["both"]]);
        assert_eq!(second.texts(), [["both"]]);
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_record_that_does_not_parse_is_passed_over() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["first"], NOW);
        append(&queue, "s1", ingest_record, &["second"], NOW);
        std::fs::write(queue.record_file(&stream("s1"), 0), b"not json").unwrap();
        let source = Arc::new(FakeSink::default());

        writer_over(&queue, source.clone(), NO_LIMIT, NOW)
            .send_one_group_per_stream(&CancellationToken::new())
            .await;

        assert_eq!(source.texts(), [["second"]]);
        assert_eq!(cursor(&queue, "s1").next, 2);
        cleanup(&queue);
    }

    /// The writer `memory` on the real clock, which waits only for an append,
    /// the end of a wait, or `scan`.
    fn running(
        queue: &Queue,
        source: Arc<FakeSink>,
        backoff: Duration,
        scan: Duration,
    ) -> (CancellationToken, tokio::task::JoinHandle<()>) {
        let options = ConsumerOptions {
            backoff: BackoffPolicy {
                base: backoff,
                max_delay: backoff,
                max_attempts: NO_LIMIT,
            },
            scan_interval: scan,
        };
        let task = ConsumerTask::new(
            queue.clone(),
            sending_to("memory", queue, source, Duration::from_secs(5)),
            Arc::new(crate::clock::SystemClock),
            options,
            Paused::default(),
        );
        let stop = CancellationToken::new();
        (
            stop.clone(),
            tokio::spawn(task.run(watch::channel(0).1, stop)),
        )
    }

    async fn until_sent(source: &FakeSink, what: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while source.events().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    #[tokio::test]
    async fn a_held_group_goes_out_at_the_first_scan_after_its_hold_ends_with_no_other_wake() {
        let queue = scratch();
        let now = crate::clock::WallClock::unix_secs(&crate::clock::SystemClock);
        append(&queue, "s1", turn_record, &["alone"], now);
        let source = Arc::new(FakeSink::default().grouping_by(Grouping {
            idle: Duration::from_millis(200),
            ..Grouping::default()
        }));

        let (stop, task) = running(
            &queue,
            source.clone(),
            Duration::ZERO,
            Duration::from_millis(300),
        );

        until_sent(&source, "the scan after the hold sends the group").await;
        stop.cancel();
        task.await.unwrap();
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_failing_stream_is_sent_again_when_its_wait_ends_with_no_other_wake() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["again"], NOW);
        let source = Arc::new(FakeSink::failing_once(BackendError::unavailable()));

        let (stop, task) = running(
            &queue,
            source.clone(),
            Duration::from_millis(200),
            Duration::from_secs(60 * 60),
        );

        until_sent(&source, "the wait ends long before the hour").await;
        stop.cancel();
        task.await.unwrap();
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_retry_whose_stream_cannot_be_read_does_not_wake_the_writer_at_once() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["again"], NOW);
        let source = Arc::new(FakeSink::failing(BackendError::unavailable()));
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);
        let stop = CancellationToken::new();
        memory.send_one_group_per_stream(&stop).await;
        assert!(memory.retries.contains_key(&stream("s1")));
        std::fs::write(
            queue.cursor_file(&stream("s1"), &ConsumerId::Writer(writer("memory"))),
            b"not json",
        )
        .unwrap();

        memory.send_one_group_per_stream(&stop).await;

        assert!(
            memory.next_due.is_none_or(|due| due > Instant::now()),
            "a pass that sent nothing must not ask for the next pass at once"
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_writer_started_at_the_end_of_each_log_sends_nothing_from_before_it() {
        let queue = scratch();
        append(&queue, "s1", ingest_record, &["before"], NOW);
        crate::start_writer_at(&queue, "memory", &queue.log_ends().unwrap()).unwrap();
        append(&queue, "s1", ingest_record, &["after"], NOW);
        let source = Arc::new(FakeSink::default());
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);
        let stop = CancellationToken::new();

        for _ in 0..2 {
            memory.send_one_group_per_stream(&stop).await;
        }

        cleanup(&queue);
        assert_eq!(source.texts(), [["after"]]);
    }

    #[tokio::test]
    async fn nothing_sends_a_dequeued_group_also_after_a_redrive_and_after_a_writer_of_the_same_name_comes_back()
     {
        let queue = scratch();
        let stop = CancellationToken::new();
        append(&queue, "s1", ingest_record, &["refused"], NOW);
        let refusing = Arc::new(FakeSink::failing(BackendError::validation()));
        writer_over(&queue, refusing, NO_LIMIT, NOW)
            .send_one_group_per_stream(&stop)
            .await;
        append(&queue, "s1", ingest_record, &["queued"], NOW);
        // An update takes the writer away.
        crate::dequeue_failed(&queue, "memory", &[WriteBack::Trajectory]).unwrap();
        // A later update adds a writer with the same name.
        crate::start_writer_at(&queue, "memory", &queue.log_ends().unwrap()).unwrap();
        append(&queue, "s1", ingest_record, &["after"], NOW);
        let redriven = redrive(&queue);
        let source = Arc::new(FakeSink::default());
        let mut memory = writer_over(&queue, source.clone(), NO_LIMIT, NOW);

        for _ in 0..3 {
            memory.send_one_group_per_stream(&stop).await;
        }

        let dequeued = try_queued_files(&queue.dequeued_dir("memory")).unwrap();
        let unsent = UnsentWrites::count(&queue, Some(&[writer("memory")]));
        cleanup(&queue);
        assert_eq!(redriven.moved, 0);
        assert_eq!(source.texts(), [["after"]]);
        assert_eq!(dequeued.len(), 1, "{dequeued:?}");
        assert_eq!(unsent.unwrap(), UnsentWrites::default());
    }

    #[tokio::test]
    async fn a_note_saved_again_after_its_notes_are_dequeued_gets_a_new_record_and_the_old_one_stays()
     {
        let queue = scratch();
        let source = Arc::new(FakeSource::new("memory").taking_notes());
        let stop = CancellationToken::new();
        queue
            .append_note(&stream("s1"), note("s1/build", "one", 10), NOW)
            .unwrap();
        writer_to("memory", &queue, source.clone())
            .send_one_group_per_stream(&stop)
            .await;
        crate::dequeue_failed(&queue, "memory", &[WriteBack::Notes]).unwrap();
        crate::dequeue_records(&queue, "memory").unwrap();
        queue
            .append_note(&stream("s1"), note("s1/build", "two", 20), NOW)
            .unwrap();

        writer_to("memory", &queue, source.clone())
            .send_one_group_per_stream(&stop)
            .await;

        let texts = listed(&source).await;
        cleanup(&queue);
        assert_eq!(
            texts,
            ["one", "two"],
            "the old destination keeps its copy, and the new one gets its own"
        );
    }
}
