//! The write-back of one mount, as two kinds of task.
//!
//! A `QueueActor` is the one task that writes the mount's logs: it records
//! hooks, appends ingests and notes, reads transcripts, counts the text of each session
//! for the note requests, and trims, one step after another. After each step that appends, it wakes the
//! writers through [`QueueHandle::appends`]. Its [`QueueHandle`] sends it each request. It lives as long as the mount's folder can get turns, also while
//! the mount does not serve. A [`SyncEngine`] runs one task for each writer
//! whose source started, while the mount serves.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use stash_backend::{NoteCopy, SessionId};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::clock::WallClock;
use crate::consumer::{ConsumerInput, ConsumerTask, Paused};
use crate::error::{Result, SyncError};
use crate::harness::Harness;
use crate::ingest::IngestBatch;
use crate::notes::Request;
use crate::options::SyncOptions;
use crate::queue::{ConsumerId, Queue};

enum QueueRequest {
    Hook {
        harness: Harness,
        payload: Value,
        since: Option<f64>,
        cwd: Option<PathBuf>,
        notes: bool,
        reply: oneshot::Sender<Result<Option<Request>>>,
    },
    ToolEnd {
        harness: Harness,
        payload: Value,
        since: Option<f64>,
        reply: oneshot::Sender<Result<Option<Request>>>,
    },
    Close {
        workspace: PathBuf,
        reply: oneshot::Sender<Result<()>>,
    },
    Ingest {
        batch: IngestBatch,
        count: bool,
        reply: oneshot::Sender<Result<Option<Request>>>,
    },
    NoteSaved {
        stream: SessionId,
        note: Option<NoteCopy>,
        count: bool,
        reply: oneshot::Sender<Result<()>>,
    },
}

pub struct QueueHandle {
    queue: Queue,
    appends: watch::Receiver<u64>,
    inbox: mpsc::UnboundedSender<QueueRequest>,
    stop: CancellationToken,
    task: JoinHandle<()>,
}

impl QueueHandle {
    /// Start the queue actor of `queue`. Its trim waits for each of
    /// `consumers`.
    pub fn start_actor(
        queue: Queue,
        consumers: Vec<ConsumerId>,
        wall: Arc<dyn WallClock>,
        options: SyncOptions,
        stop: CancellationToken,
    ) -> Self {
        let (inbox, requests) = mpsc::unbounded_channel();
        let (appended, appends) = watch::channel(0);
        let actor = QueueActor {
            queue: queue.clone(),
            appended,
            requests,
            consumers,
            wall,
            options,
            stop: stop.clone(),
        };
        let task = tokio::spawn(actor.run());
        QueueHandle {
            queue,
            appends,
            inbox,
            stop,
            task,
        }
    }

    pub fn queue(&self) -> Queue {
        self.queue.clone()
    }

    /// Changes after each append of the actor. A receiver taken before a pass
    /// over the logs misses no append that the pass did not find.
    pub fn appends(&self) -> watch::Receiver<u64> {
        self.appends.clone()
    }

    /// Record a turn-end hook, and read its transcript. `cwd` is the canonical
    /// directory of the session, which [`close`](Self::close) compares with a
    /// workspace. With `notes`, the same step applies the due rule to the
    /// session, and gives the request for its agent. A request counts, so
    /// set `notes` only when the agent can get it.
    pub fn handle_hook(
        &self,
        harness: Harness,
        payload: Value,
        since: Option<f64>,
        cwd: Option<PathBuf>,
        notes: bool,
    ) -> impl Future<Output = Result<Option<Request>>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let request = QueueRequest::Hook {
            harness,
            payload,
            since,
            cwd,
            notes,
            reply,
        };
        self.ask(request, answer)
    }

    /// Count the new text of the session of a tool-end hook, and give the
    /// request for its agent when a note is due. It captures no turn.
    pub fn handle_tool_end(
        &self,
        harness: Harness,
        payload: Value,
        since: Option<f64>,
    ) -> impl Future<Output = Result<Option<Request>>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let request = QueueRequest::ToolEnd {
            harness,
            payload,
            since,
            reply,
        };
        self.ask(request, answer)
    }

    /// Stop reading the sessions that run inside `workspace`, which is
    /// detached from this mount, after one last read of each.
    pub fn close(&self, workspace: PathBuf) -> impl Future<Output = Result<()>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        self.ask(QueueRequest::Close { workspace, reply }, answer)
    }

    /// Append `batch` to the log of its session, for the writers and the read
    /// tracker of the mount. With `count`, also add its text to the note count
    /// of the session, and give the request when a note is due. A request
    /// counts, so count only when the agent can get it.
    pub fn handle_ingest(
        &self,
        batch: IngestBatch,
        count: bool,
    ) -> impl Future<Output = Result<Option<Request>>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        self.ask(
            QueueRequest::Ingest {
                batch,
                count,
                reply,
            },
            answer,
        )
    }

    /// The daemon saved a note of `stream`. Append `note` to its log, for the
    /// writers of the sources that take notes, and with `count`, start its
    /// note count again. Only a failed append is an error.
    pub fn note_saved(
        &self,
        stream: SessionId,
        note: Option<NoteCopy>,
        count: bool,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let (reply, answer) = oneshot::channel();
        let saved = QueueRequest::NoteSaved {
            stream,
            note,
            count,
            reply,
        };
        self.ask(saved, answer)
    }

    pub async fn stop(self) {
        self.stop.cancel();
        join(self.task, &self.queue).await;
    }

    /// Answer each request that the actor already has, then end it.
    pub async fn finish(self) {
        let QueueHandle {
            queue, inbox, task, ..
        } = self;
        // The actor ends when its inbox is empty and has no sender.
        drop(inbox);
        join(task, &queue).await;
    }

    fn ask<T: Send + 'static>(
        &self,
        request: QueueRequest,
        answer: oneshot::Receiver<Result<T>>,
    ) -> impl Future<Output = Result<T>> + Send + 'static {
        let sent = self.inbox.send(request).is_ok();
        async move {
            let stopped = || SyncError::Config("the queue of the mount has stopped".into());
            if !sent {
                return Err(stopped());
            }
            answer.await.map_err(|_| stopped())?
        }
    }
}

async fn join(task: JoinHandle<()>, queue: &Queue) {
    if let Err(error) = task.await {
        tracing::error!(
            "sync: the queue actor of {} failed: {error}",
            queue.root().display()
        );
    }
}

struct QueueActor {
    queue: Queue,
    /// Counts the appends, so a writer that was busy during one still sees it
    /// when it next waits.
    appended: watch::Sender<u64>,
    requests: mpsc::UnboundedReceiver<QueueRequest>,
    /// Each reader of the logs that the trim waits for.
    consumers: Vec<ConsumerId>,
    wall: Arc<dyn WallClock>,
    options: SyncOptions,
    stop: CancellationToken,
}

impl QueueActor {
    async fn run(mut self) {
        let mut trimmed: Option<Instant> = None;
        loop {
            // Scan all streams and trim already written logs
            let trim = trimmed.is_none_or(|at| at.elapsed() >= self.options.trim_interval);
            if trim {
                trimmed = Some(Instant::now());
            }
            let (queue, wall, consumers) = (
                self.queue.clone(),
                Arc::clone(&self.wall),
                self.consumers.clone(),
            );
            let idle = self.options.idle_stream;
            let scanned = tokio::task::spawn_blocking(move || {
                let now = wall.unix_secs();
                let appended = queue.read_hooks(now);
                if trim {
                    queue.trim_sent_records(&consumers, idle, now);
                }
                appended
            });
            match scanned.await {
                Ok(appended) => self.wake_writers_if(appended),
                Err(error) => tracing::error!(
                    "sync: a scan of the queue of {} failed: {error}",
                    self.queue.root().display()
                ),
            }
            let scan = tokio::time::sleep(self.options.scan_interval);
            tokio::pin!(scan);

            // Handle request until
            // 1. The cancellation token is canceled
            // 2. The scan timer fires
            loop {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => return,
                    () = &mut scan => break,
                    request = self.requests.recv() => {
                        let Some(request) = request else { return };
                        let (queue, wall) = (self.queue.clone(), Arc::clone(&self.wall));
                        let taken = tokio::task::spawn_blocking(move || handle_request(&queue, &*wall, request));
                        match taken.await {
                            Ok(appended) => self.wake_writers_if(appended),
                            Err(error) => tracing::error!(
                                "sync: a request to the queue of {} failed: {error}",
                                self.queue.root().display()
                            ),
                        }
                    }
                }
            }
        }
    }
}

impl QueueActor {
    fn wake_writers_if(&self, appended: bool) {
        if appended {
            self.appended
                .send_modify(|count| *count = count.wrapping_add(1));
        }
    }
}

/// Answer `request`, and return whether it appended.
fn handle_request(queue: &Queue, wall: &dyn WallClock, request: QueueRequest) -> bool {
    handle_request_before_hook_read(queue, wall, request, || {})
}

fn handle_request_before_hook_read(
    queue: &Queue,
    wall: &dyn WallClock,
    request: QueueRequest,
    before_hook_read: impl FnOnce(),
) -> bool {
    match request {
        QueueRequest::Hook {
            harness,
            payload,
            since,
            cwd,
            notes,
            reply,
        } => {
            let now = wall.unix_secs();
            let mut appended = false;
            let recorded = queue.record_hook(harness, &payload, since, cwd);
            let captured = recorded.and_then(|stream| {
                let Some(stream) = stream else {
                    return Ok(None);
                };
                before_hook_read();
                appended = queue.capture_transcript(&stream, now)?;
                if !notes {
                    return Ok(None);
                }
                // The turn is captured. A lost request costs only one note
                // that a later turn end can ask for.
                Ok(queue.take_request(&stream, now).unwrap_or_else(|error| {
                    tracing::error!("sync: could not check the notes of stream {stream}: {error}");
                    None
                }))
            });
            let _ = reply.send(captured);
            appended
        }
        QueueRequest::ToolEnd {
            harness,
            payload,
            since,
            reply,
        } => {
            let _ = reply.send(queue.tool_end(harness, &payload, since, wall.unix_secs()));
            false
        }
        QueueRequest::Close { workspace, reply } => {
            let closed = queue.close_streams(&workspace, wall.unix_secs());
            let appended = closed.as_ref().is_ok_and(|appended| *appended);
            let _ = reply.send(closed.map(drop));
            appended
        }
        QueueRequest::Ingest {
            batch,
            count,
            reply,
        } => {
            let now = wall.unix_secs();
            let stream = batch.session_id.clone();
            let chars = if count { batch.chars() } else { 0 };
            let appended = queue.append_ingest(batch, now);
            let done = appended.is_ok();
            // The batch is in the log, so a count that fails costs only a
            // request that comes late, and the app must not send it again.
            let _ = reply.send(appended.map(|_| {
                if !count {
                    return None;
                }
                queue
                    .note_count(&stream, chars, now)
                    .unwrap_or_else(|error| {
                        tracing::warn!("sync: the note count of {stream} failed: {error}");
                        None
                    })
            }));
            done
        }
        QueueRequest::NoteSaved {
            stream,
            note,
            count,
            reply,
        } => {
            let now = wall.unix_secs();
            let appended = note.map(|note| queue.append_note(&stream, note, now));
            // The note is saved, so a reset that fails costs only one request
            // too many.
            if count && let Err(error) = queue.note_saved(&stream, now) {
                tracing::warn!("sync: the note count of {stream} did not start again: {error}");
            }
            let done = matches!(appended, Some(Ok(())));
            let _ = reply.send(appended.transpose().map(drop));
            done
        }
    }
}

/// The consumers of one mount's queue while the mount serves.
pub struct SyncEngine {
    queue: Queue,
    appends: watch::Receiver<u64>,
    consumers: Vec<ConsumerInput>,
    paused: Paused,
    wall: Arc<dyn WallClock>,
    options: SyncOptions,
}

impl SyncEngine {
    /// `appends` comes from the queue actor of `queue` ([`QueueHandle::appends`]).
    pub fn new(
        queue: Queue,
        appends: watch::Receiver<u64>,
        consumers: Vec<ConsumerInput>,
        wall: Arc<dyn WallClock>,
        options: SyncOptions,
    ) -> Self {
        let paused = consumers
            .iter()
            .filter_map(|input| match input {
                ConsumerInput::Down { id, reason } => {
                    Some((id.label(), format!("the source did not start: {reason}")))
                }
                ConsumerInput::Started(_) => None,
            })
            .collect();
        SyncEngine {
            queue,
            appends,
            consumers,
            paused: Arc::new(std::sync::Mutex::new(paused)),
            wall,
            options,
        }
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Each paused consumer, and why it waits.
    pub fn paused(&self) -> BTreeMap<String, String> {
        let paused = self
            .paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        paused.clone()
    }

    /// Run each consumer until `stop` is canceled. What a consumer has not
    /// handled stays on disk for the next engine.
    pub async fn run(self: Arc<Self>, stop: CancellationToken) {
        let mut tasks = JoinSet::new();
        for input in &self.consumers {
            let ConsumerInput::Started(consumer) = input else {
                continue;
            };
            let task = ConsumerTask::new(
                self.queue.clone(),
                Arc::clone(consumer),
                Arc::clone(&self.wall),
                self.options.consumer(),
                Arc::clone(&self.paused),
            );
            tasks.spawn(
                task.run(self.appends.clone(), stop.clone())
                    .in_current_span(),
            );
        }
        while let Some(ended) = tasks.join_next().await {
            if let Err(error) = ended {
                tracing::error!(
                    "sync: a consumer of {} failed: {error}",
                    self.queue.root().display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc as std_mpsc;
    use std::time::Duration;

    use super::*;
    use crate::clock::SystemClock;
    use crate::consumer::tests::{FakeSink, cleanup, scratch, writer};
    use crate::queue::UnsentWrites;
    use crate::writer::WriterInput;
    use serde_json::json;
    use stash_backend::{Grouping, Role, SessionId};

    fn started(queue: &Queue, name: &str, source: Arc<FakeSink>) -> ConsumerInput {
        let input = WriterInput {
            name: writer(name),
            source: Ok(source),
        };
        input.into_consumer(queue, &SyncOptions::default())
    }

    fn quick() -> SyncOptions {
        SyncOptions {
            scan_interval: Duration::from_millis(10),
            ..SyncOptions::default()
        }
    }

    /// `sink`, taking each turn record at once.
    fn eager(sink: FakeSink) -> FakeSink {
        sink.grouping_by(Grouping {
            min_records: 1,
            ..Grouping::default()
        })
    }

    /// A transcript with one prompt, and the Stop payload that names it.
    fn transcript(queue: &Queue) -> Value {
        let path = queue.root().join("s1.jsonl");
        let line = json!({"type": "user", "uuid": "u1", "promptSource": "typed",
                          "message": {"content": "hello"}});
        std::fs::write(&path, format!("{line}\n")).unwrap();
        json!({"hook_event_name": "Stop", "session_id": "s1",
               "transcript_path": path.to_string_lossy()})
    }

    /// One turn record in the log of `s1`, as the queue actor appends it.
    fn queue_turn(queue: &Queue) {
        queue
            .record_hook(Harness::Claude, &transcript(queue), None, None)
            .unwrap();
        queue.read_hooks(SystemClock.unix_secs());
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    #[tokio::test]
    async fn a_writer_that_does_not_answer_does_not_delay_another_writer_and_a_stop_ends_its_send()
    {
        let queue = scratch();
        let working = Arc::new(eager(FakeSink::default()));
        let writers = vec![
            started(&queue, "hung", Arc::new(eager(FakeSink::hanging()))),
            started(&queue, "working", working.clone()),
        ];
        let engine = Arc::new(SyncEngine::new(
            queue.clone(),
            watch::channel(0).1,
            writers,
            Arc::new(SystemClock),
            quick(),
        ));
        queue_turn(&queue);
        let stop = CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&engine).run(stop.clone()));

        until(
            "the working writer gets the turn while the other one hangs",
            || !working.events().is_empty(),
        )
        .await;

        stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("a stop ends a send that does not answer")
            .unwrap();
        let unsent =
            UnsentWrites::count(&queue, Some(&[writer("hung"), writer("working")])).unwrap();
        assert_eq!(unsent.queued, 1, "the hung writer still has its record");
        cleanup(&queue);
    }

    #[tokio::test]
    async fn the_send_of_a_writer_belongs_to_the_mount_that_ran_the_engine() {
        let (spans, _guard) = stash_backend::spans::capture();
        let queue = scratch();
        let working = Arc::new(eager(FakeSink::default()));
        let engine = Arc::new(SyncEngine::new(
            queue.clone(),
            watch::channel(0).1,
            vec![started(&queue, "working", working.clone())],
            Arc::new(SystemClock),
            quick(),
        ));
        queue_turn(&queue);
        let stop = CancellationToken::new();
        let mount = tracing::info_span!("mount", stash.mount = "team");
        let running = tokio::spawn(Arc::clone(&engine).run(stop.clone()).instrument(mount));

        until("the writer sends the turn", || !working.events().is_empty()).await;
        stop.cancel();
        running.await.unwrap();

        let sends = spans.take_named("request");
        assert!(!sends.is_empty());
        assert!(
            sends
                .iter()
                .all(|send| send.inherited("stash.mount") == Some("team")),
            "a writer task keeps the span of the mount: {sends:?}"
        );
        cleanup(&queue);
    }

    #[tokio::test]
    async fn the_queue_actor_reads_a_hook_at_once_and_its_append_wakes_the_writer() {
        let queue = scratch();
        let working = Arc::new(eager(FakeSink::default()));
        let options = SyncOptions {
            scan_interval: Duration::from_secs(60 * 60),
            ..quick()
        };
        let stop = CancellationToken::new();
        let handle = QueueHandle::start_actor(
            queue.clone(),
            vec![ConsumerId::Writer(writer("working"))],
            Arc::new(SystemClock),
            options.clone(),
            stop.clone(),
        );
        let engine = Arc::new(SyncEngine::new(
            handle.queue(),
            handle.appends(),
            vec![started(&queue, "working", working.clone())],
            Arc::new(SystemClock),
            options,
        ));
        let running = tokio::spawn(Arc::clone(&engine).run(stop.clone()));
        // The first read and the first pass find nothing, and both then wait.
        tokio::time::sleep(Duration::from_millis(100)).await;

        handle
            .handle_hook(Harness::Claude, transcript(&queue), None, None, false)
            .await
            .unwrap();
        let stream = SessionId::try_from("s1").unwrap();
        assert_eq!(
            crate::queue::tests::texts(&queue, &stream),
            [["hello"]],
            "a successful hook is already durable when it returns"
        );

        until(
            "the hook and the append wake the queue actor and the writer before any timer",
            || !working.events().is_empty(),
        )
        .await;
        stop.cancel();
        running.await.unwrap();
        handle.stop().await;
        cleanup(&queue);
    }

    #[test]
    fn a_hook_is_not_acknowledged_before_its_transcript_is_durably_captured() {
        let queue = scratch();
        let payload = transcript(&queue);
        let transcript = PathBuf::from(payload["transcript_path"].as_str().unwrap());
        let (reply, mut answer) = oneshot::channel();
        let request = QueueRequest::Hook {
            harness: Harness::Claude,
            payload,
            since: None,
            cwd: None,
            notes: false,
            reply,
        };
        let (at_read, reading) = std_mpsc::channel();
        let (resume, resumed) = std_mpsc::channel();
        let worker_queue = queue.clone();
        let worker = std::thread::spawn(move || {
            handle_request_before_hook_read(&worker_queue, &SystemClock, request, || {
                at_read.send(()).unwrap();
                resumed.recv().unwrap();
            })
        });

        reading.recv().unwrap();
        let acknowledged_before_read = answer.try_recv();
        std::fs::remove_file(transcript).unwrap();
        resume.send(()).unwrap();

        assert!(
            matches!(
                acknowledged_before_read,
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "the hook reported success before its transcript entered the durable log"
        );
        let result = answer.blocking_recv().expect("the queue actor replies");
        assert!(
            result.is_err(),
            "losing the transcript before capture must fail the hook"
        );
        assert!(queue.streams().iter().all(|stream| {
            queue
                .read_records(stream, 0, usize::MAX)
                .unwrap()
                .is_empty()
        }));
        worker.join().unwrap();
        cleanup(&queue);
    }

    #[tokio::test]
    async fn an_ingest_is_on_disk_when_the_queue_actor_answers_and_a_stopped_one_refuses() {
        let queue = scratch();
        let handle = QueueHandle::start_actor(
            queue.clone(),
            vec![ConsumerId::Writer(writer("memory"))],
            Arc::new(SystemClock),
            quick(),
            CancellationToken::new(),
        );
        handle.handle_ingest(batch("kept"), false).await.unwrap();
        let unsent = UnsentWrites::count(&queue, Some(&[writer("memory")])).unwrap();
        assert_eq!(unsent.queued, 1);

        let late = queue_after_stop(handle, batch("late")).await;
        assert!(late.is_err(), "a request after the stop gets an error");
        assert_eq!(
            UnsentWrites::count(&queue, Some(&[writer("memory")]))
                .unwrap()
                .queued,
            1
        );
        cleanup(&queue);
    }

    /// One message of `content` for the stream `session-1`.
    fn batch(content: &str) -> IngestBatch {
        IngestBatch {
            version: crate::ingest::INGEST_VERSION,
            session_id: SessionId::try_from("session-1").unwrap(),
            batch_id: format!("run-1:{content}"),
            source: None,
            messages: vec![crate::ingest::IngestMessage {
                id: format!("run-1#{content}"),
                role: Role::User,
                content: content.to_string(),
                timestamp: None,
            }],
        }
    }

    #[tokio::test]
    async fn a_count_that_fails_asks_for_nothing_and_keeps_the_ingest() {
        // The app sends a batch again when the hook fails, so a failed count
        // after the append would put the batch in the log twice.
        let queue = scratch();
        let handle = start(&queue, vec![ConsumerId::Writer(writer("memory"))]);
        let stream = SessionId::try_from("session-1").unwrap();
        std::fs::create_dir_all(queue.stream_dir(&stream)).unwrap();
        std::fs::write(queue.notes_file(&stream), b"not json").unwrap();

        let asked = handle.handle_ingest(batch("kept"), true).await;

        assert_eq!(asked.unwrap(), None);
        assert_eq!(crate::queue::tests::texts(&queue, &stream), [["kept"]]);
        handle.stop().await;
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_queue_actor_that_finishes_answers_each_request_that_it_has() {
        let queue = scratch();
        let handle = QueueHandle::start_actor(
            queue.clone(),
            vec![ConsumerId::Writer(writer("memory"))],
            Arc::new(SystemClock),
            quick(),
            CancellationToken::new(),
        );
        let sent: Vec<_> = ["a", "b", "c"]
            .map(|content| handle.handle_ingest(batch(content), false))
            .into();

        tokio::time::timeout(Duration::from_secs(10), handle.finish())
            .await
            .expect("the actor ends once it has answered");

        for answer in sent {
            answer.await.unwrap();
        }
        let unsent = UnsentWrites::count(&queue, Some(&[writer("memory")])).unwrap();
        assert_eq!(unsent.queued, 3);
        cleanup(&queue);
    }

    /// Send `batch` to the actor of `handle`, and stop it before it can take
    /// the request.
    async fn queue_after_stop(handle: QueueHandle, batch: IngestBatch) -> Result<()> {
        handle.stop.cancel();
        let late = handle.handle_ingest(batch, false);
        handle.stop().await;
        late.await.map(drop)
    }

    /// [`transcript`], with an answer of `tokens` tokens of text.
    fn transcript_at(queue: &Queue, tokens: usize) -> Value {
        let payload = transcript(queue);
        append_entry(&payload, answer("a1", 4 * tokens));
        payload
    }

    fn answer(uuid: &str, chars: usize) -> Value {
        json!({"type": "assistant", "uuid": uuid,
               "message": {"content": [{"type": "text", "text": "x".repeat(chars)}]}})
    }

    fn append_entry(payload: &Value, entry: Value) {
        let path = payload["transcript_path"].as_str().unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, format!("{entry}\n").as_bytes()).unwrap();
    }

    /// The queue actor of `queue`, for a mount with extraction.
    fn start(queue: &Queue, consumers: Vec<ConsumerId>) -> QueueHandle {
        QueueHandle::start_actor(
            queue.clone().with_extraction(true),
            consumers,
            Arc::new(SystemClock),
            quick(),
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn a_mount_with_notes_and_no_writer_counts_and_its_read_tracker_gets_the_turns() {
        let queue = scratch();
        let handle = start(&queue, vec![ConsumerId::ReadSignals]);
        let payload = transcript_at(&queue, 45_000);

        let due = handle
            .handle_hook(Harness::Claude, payload, None, None, true)
            .await
            .unwrap();

        assert!(due.is_some(), "the read counted the turn");
        let stream = SessionId::try_from("s1").unwrap();
        assert_eq!(
            crate::queue::tests::texts(&queue, &stream),
            [["hello".to_string(), "x".repeat(180_000)]]
        );
        assert!(queue.notes_file(&stream).is_file());
        handle.stop().await;
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_stop_after_a_request_gets_no_retry() {
        let queue = scratch();
        let handle = start(&queue, vec![ConsumerId::Writer(writer("memory"))]);
        let payload = transcript_at(&queue, 45_000);
        let hook = |payload: Value| handle.handle_hook(Harness::Claude, payload, None, None, true);
        assert!(hook(payload.clone()).await.unwrap().is_some());

        append_entry(&payload, answer("a2", 400));
        let after = hook(payload).await.unwrap();

        assert_eq!(after, None, "a stop that saved no note is not asked again");
        handle.stop().await;
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_due_check_that_fails_asks_for_nothing_and_does_not_fail_the_capture() {
        let queue = scratch();
        let handle = start(&queue, vec![ConsumerId::Writer(writer("memory"))]);
        let payload = transcript_at(&queue, 45_000);
        let stream = SessionId::try_from("s1").unwrap();
        std::fs::create_dir_all(queue.stream_dir(&stream)).unwrap();
        std::fs::write(queue.notes_file(&stream), br#"{"tokens": -1}"#).unwrap();

        let asked = handle
            .handle_hook(Harness::Claude, payload, None, None, true)
            .await;

        assert_eq!(asked.unwrap(), None);
        assert_eq!(
            crate::queue::tests::texts(&queue, &stream),
            [["hello".to_string(), "x".repeat(180_000)]]
        );
        handle.stop().await;
        cleanup(&queue);
    }

    #[tokio::test]
    async fn the_tool_end_hook_captures_no_turn() {
        let queue = scratch();
        let handle = start(&queue, vec![ConsumerId::Writer(writer("memory"))]);
        let mut payload = transcript_at(&queue, 45_000);
        payload["hook_event_name"] = json!("PostToolUse");

        let due = handle
            .handle_tool_end(Harness::Claude, payload, None)
            .await
            .unwrap();

        let stream = SessionId::try_from("s1").unwrap();
        assert!(due.is_some(), "the hook counted the text");
        assert!(
            !queue.transcript_file(&stream).exists(),
            "no scan reads the session before its turn ends"
        );
        assert!(crate::queue::tests::texts(&queue, &stream).is_empty());
        handle.stop().await;
        cleanup(&queue);
    }

    #[tokio::test]
    async fn a_writer_whose_source_did_not_start_keeps_its_records_for_the_next_start() {
        let queue = scratch();
        let working = Arc::new(eager(FakeSink::default()));
        let engine = Arc::new(SyncEngine::new(
            queue.clone(),
            watch::channel(0).1,
            vec![
                WriterInput {
                    name: writer("down"),
                    source: Err("no credentials".to_string()),
                }
                .into_consumer(&queue, &quick()),
                started(&queue, "working", working.clone()),
            ],
            Arc::new(SystemClock),
            quick(),
        ));
        assert_eq!(
            engine.paused().get("down").map(String::as_str),
            Some("the source did not start: no credentials")
        );
        queue_turn(&queue);
        let stop = CancellationToken::new();
        let running = tokio::spawn(Arc::clone(&engine).run(stop.clone()));
        until("the working writer sends", || !working.events().is_empty()).await;
        stop.cancel();
        running.await.unwrap();

        let up = Arc::new(eager(FakeSink::default()));
        let next = Arc::new(SyncEngine::new(
            queue.clone(),
            watch::channel(0).1,
            vec![
                started(&queue, "down", up.clone()),
                started(&queue, "working", working.clone()),
            ],
            Arc::new(SystemClock),
            quick(),
        ));
        let stop = CancellationToken::new();
        let running = tokio::spawn(next.run(stop.clone()));
        until(
            "the next start sends the record to the writer that was down",
            || !up.events().is_empty(),
        )
        .await;
        stop.cancel();
        running.await.unwrap();
        assert_eq!(
            working.events().len(),
            1,
            "no second send to the working writer"
        );
        cleanup(&queue);
    }
}
