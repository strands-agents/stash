//! The actor of one mount. The registry starts it, and it runs until a `Stop`
//! comes on its mailbox. It builds the mount, writes its files, runs the sync
//! engine of its writers, and answers each command for the mount. Its files
//! stay when it ends; the registry removes them for a delete.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use stash_config::MountConfig;
use stash_core::{Index, MountDir, SourceSpec};
use stash_sync::tool_uses::{ToolUseConsumer, ToolUseHandler};
use stash_sync::{
    ConsumerId, ConsumerInput, Queue, SyncEngine, SyncOptions, SystemClock, WriterInput,
};
use stash_telemetry::{Recorder, Source};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use crate::control::{MountState, SourceMap, SourceStatus};
use crate::source_pages::{failed_pages_of, source_pages_of, tool_files_of};
use crate::sources::Sources;
use crate::telemetry::MountTelemetry;
use crate::{configuration, sources};

const MAILBOX_SIZE: usize = 64;

/// How long the stop of an update waits for the tasks in flight of its mount
/// before it ends them.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long the stop of an update waits for the local servers of its mount
/// to end, after its tasks. `Process::stop` in `stash_backend::stdio` kills a
/// server that has not ended after two `GRACEFUL_TIMEOUT` waits (4 s), so the
/// kill takes effect within this wait.
const SERVER_STOP_WAIT: Duration = Duration::from_secs(5);

pub(crate) type Reply<T> = oneshot::Sender<Result<T, String>>;

/// A task for the actor of a mount. It gets the serving mount, or the reason
/// that the actor refuses it. [`MountHandle::ask`] makes one.
pub(crate) type Task =
    Box<dyn FnOnce(Result<Arc<Mount>, String>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub(crate) enum MountCmd {
    Run(Task),
    /// End the actor.
    Stop,
    /// End the actor as `Stop` does, but end each task that still runs after
    /// [`STOP_GRACE`]. The caller of an ended task gets no answer. Then wait
    /// for the local server of each source to end.
    StopAfterGrace,
}

#[derive(Clone)]
pub(crate) enum Phase {
    /// The config waits for a value of each of these variables.
    Pending(Vec<String>),
    Starting,
    Ready {
        since: Instant,
    },
    Failed(String),
}

impl Phase {
    pub(crate) fn state(&self) -> MountState {
        match self {
            Phase::Pending(_) => MountState::PendingConfigResolution,
            Phase::Starting => MountState::Starting,
            Phase::Ready { .. } => MountState::Ready,
            Phase::Failed(_) => MountState::Failed,
        }
    }
}

#[derive(Clone)]
pub(crate) struct MountHandle {
    pub(crate) mount_point: PathBuf,
    pub(crate) mailbox: mpsc::Sender<MountCmd>,
    phase: watch::Receiver<Phase>,
}

impl MountHandle {
    pub(crate) fn phase(&self) -> Phase {
        match self.phase.has_changed() {
            Ok(_) => self.phase.borrow().clone(),
            Err(_) => Phase::Failed(crate::control::ACTOR_GONE.to_string()),
        }
    }

    /// The phase, marked as seen, so its `changed` waits for the next one.
    pub(crate) fn watch_phase(&self) -> watch::Receiver<Phase> {
        let mut phase = self.phase.clone();
        phase.mark_unchanged();
        phase
    }

    /// Run `task` on the mount, and wait for its answer. The actor runs it
    /// only while the mount serves, and refuses it in each other phase.
    pub(crate) async fn ask<T, F, Fut>(&self, task: F) -> Result<T, String>
    where
        F: FnOnce(Arc<Mount>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, String>> + Send + 'static,
        T: Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let task: Task = Box::new(move |mount| {
            Box::pin(async move {
                let answer = match mount {
                    Ok(mount) => task(mount).await,
                    Err(why) => Err(why),
                };
                let _ = reply.send(answer);
            })
        });
        let no_answer = || "the mount did not answer".to_string();
        self.mailbox
            .send(MountCmd::Run(task))
            .await
            .map_err(|_| no_answer())?;
        answer.await.map_err(|_| no_answer())?
    }
}

/// What each task gets from the actor of a serving mount.
pub(crate) struct Mount {
    pub(crate) config: MountConfig,
    pub(crate) dir: MountDir,
    /// The sources that started, in configuration order.
    pub(crate) sources: Vec<SourceSpec>,
    /// Whether each source started, in configuration order with the local store last. A
    /// source that failed to start does not retry until the mount starts again.
    pub(crate) source_states: Vec<SourceStatus>,
    /// Every file in the mount point. `None` once the mount stops, so that no
    /// late write reaches the folder.
    pub(crate) files: Arc<Mutex<Option<Index>>>,
    /// The sources that the `SessionStart` digest names, with what failed at
    /// the start. `hydration::current` adds what each one holds.
    pub(crate) hydration: Vec<SourceMap>,
    /// The consumers of the mount's queue: each writer, and the read tracker.
    pub(crate) sync: Arc<SyncEngine>,
    /// The recorder of the mount, for the content counters.
    pub(crate) recorder: Recorder,
    /// The kind and the name of each source, in the order of `sources`.
    pub(crate) labels: Vec<Source>,
    /// The ID of the local store. The key of each note copy starts with it.
    /// `None` when the local store did not start.
    pub(crate) store: Option<String>,
}

/// The write-back queue of a mount, and the signal of its appends.
pub(crate) struct Writes {
    pub(crate) queue: Queue,
    pub(crate) appends: watch::Receiver<u64>,
}

pub(crate) type SourcesFuture = Pin<Box<dyn Future<Output = Result<Sources, String>> + Send>>;

pub(crate) type StartSources = fn(MountConfig) -> SourcesFuture;

pub(crate) fn start_sources(config: MountConfig) -> SourcesFuture {
    Box::pin(async move { sources::start_all(&config).await })
}

/// Start the actor of mount `name`, whose manifest is `manifest`, whose
/// write-back queue is `queue`, and whose queue actor gives `appends`. A
/// cancel of `stop`, the daemon's own stop, reaches the sync engine at once.
pub(crate) fn spawn_actor(
    name: String,
    config: MountConfig,
    manifest: PathBuf,
    writes: Writes,
    start_sources: StartSources,
    stop: CancellationToken,
    telemetry: MountTelemetry,
) -> (MountHandle, JoinHandle<()>) {
    let (mailbox, inbox) = mpsc::channel(MAILBOX_SIZE);
    let (phase, reads) = watch::channel(Phase::Starting);
    let span = tracing::info_span!("mount", stash.mount = name.as_str());
    let mount = MountHandle {
        mount_point: config.mount_point.clone(),
        mailbox,
        phase: reads,
    };
    let actor = MountActor {
        name,
        dir: MountDir {
            root: config.mount_point.clone(),
            manifest,
        },
        config,
        queue: writes.queue,
        appends: writes.appends,
        start_sources,
        stop,
        inbox,
        phase,
        telemetry,
        recorder: Recorder::default(),
    };
    (mount, tokio::spawn(actor.run().instrument(span)))
}

/// Start the actor of mount `name`, whose config waits for a value of each
/// variable in `unbound`. It has no files, and it refuses each task until a
/// stop or a delete.
pub(crate) fn spawn_pending(
    name: &str,
    mount_point: PathBuf,
    unbound: Vec<String>,
) -> (MountHandle, JoinHandle<()>) {
    let why = configuration::pending_message(name, &unbound);
    spawn_idle(mount_point, Phase::Pending(unbound), why)
}

/// Start the actor of a mount that cannot start, for `reason`. It holds no
/// files and refuses each task, so `status` shows why and `delete` can forget
/// the mount.
pub(crate) fn spawn_failed(mount_point: PathBuf, reason: String) -> (MountHandle, JoinHandle<()>) {
    spawn_idle(mount_point, Phase::Failed(reason.clone()), reason)
}

/// Start the actor of a mount whose update stops its actor and starts it
/// again. It holds no files and refuses each task with `why`.
pub(crate) fn spawn_updating(mount_point: PathBuf, why: String) -> (MountHandle, JoinHandle<()>) {
    spawn_idle(mount_point, Phase::Starting, why)
}

/// Keep the last phase of an actor that ended normally readable while a
/// handle still holds it. A reader of the published mounts can hold the handle
/// of an actor that an update has just stopped, and it must not read that
/// actor as failed. An actor that panics or is aborted never gets here, so its
/// handles read it as failed.
fn keep_last_phase(phase: watch::Sender<Phase>) {
    tokio::spawn(async move { phase.closed().await });
}

fn spawn_idle(mount_point: PathBuf, phase: Phase, why: String) -> (MountHandle, JoinHandle<()>) {
    let (mailbox, mut inbox) = mpsc::channel(MAILBOX_SIZE);
    let (phase, reads) = watch::channel(phase);
    let mount = MountHandle {
        mount_point,
        mailbox,
        phase: reads,
    };
    let task = tokio::spawn(async move {
        while let Some(MountCmd::Run(task)) = inbox.recv().await {
            task(Err(why.clone())).await;
        }
        keep_last_phase(phase);
    });
    (mount, task)
}

struct MountActor {
    name: String,
    config: MountConfig,
    dir: MountDir,
    queue: Queue,
    appends: watch::Receiver<u64>,
    start_sources: StartSources,
    stop: CancellationToken,
    inbox: mpsc::Receiver<MountCmd>,
    phase: watch::Sender<Phase>,
    telemetry: MountTelemetry,
    /// Off until `run` starts it.
    recorder: Recorder,
}

/// Why a start ended before the mount serves.
enum MountEnd {
    Stop,
    Failed(String),
}

impl MountActor {
    async fn run(mut self) {
        self.recorder = self.telemetry.start(&self.name).await;
        let mut guard = RecorderGuard {
            telemetry: self.telemetry.clone(),
            name: self.name.clone(),
            recorder: Some(self.recorder.clone()),
        };
        self.run_mount().await;
        let recorder = std::mem::take(&mut self.recorder);
        guard.recorder = None;
        self.telemetry.stop(&self.name, recorder).await;
        let MountActor { phase, .. } = self;
        keep_last_phase(phase);
    }

    async fn run_mount(&mut self) {
        match self.start().await {
            Ok(mount) => self.serve(mount).await,
            Err(MountEnd::Failed(reason)) => {
                tracing::error!("could not serve mount {:?}: {reason}", self.name);
                self.phase.send_replace(Phase::Failed(reason.clone()));
                self.wait_for_stop(&format!("failed: {reason}")).await;
            }
            Err(MountEnd::Stop) => {}
        }
    }

    /// Start the sources of the mount, fetch what each one plans, and write
    /// the files. A stop that comes before the write ends the
    /// start, and each other command is refused. The engine is `None` when no
    /// source writes back.
    async fn start(&mut self) -> Result<Mount, MountEnd> {
        // Before the fetch that a stop cancels: no thread that no abort reaches
        // may write into the mount point after the actor ends.
        let restored = self.claim().await.map_err(MountEnd::Failed)?;
        // The read tracker's handler holds the files before the index exists,
        // and finds none until the mount serves.
        let files: Arc<Mutex<Option<Index>>> = Arc::default();
        let tracked = Arc::clone(&files);
        let fetch = async {
            let mut sources = (self.start_sources)(self.config.clone()).await?;
            let labels: Vec<Source> = sources
                .started
                .iter()
                .map(|source| Source::new(source.kind, source.name.as_str()))
                .collect();
            let reads = crate::reads::handler(
                &self.config.mount_point,
                Arc::clone(&tracked),
                self.recorder.clone(),
                labels.clone(),
            );
            let consumers = consumer_inputs(&self.config, &sources, &self.queue, reads);
            let source_states = sources.statuses;
            let (store, notes) = (sources.store.take(), std::mem::take(&mut sources.own_notes));
            let files = source_pages_of(&sources.started, &self.config.mount_point)?
                .into_iter()
                .chain(tool_files_of(&sources.started))
                .chain(failed_pages_of(&sources.failed))
                .chain(
                    sources
                        .started
                        .iter_mut()
                        .flat_map(|source| std::mem::take(&mut source.files)),
                )
                .collect();
            let specs: Vec<SourceSpec> = sources
                .started
                .into_iter()
                .map(|source| source.spec)
                .collect();
            let limits = configuration::limits(&self.config)?;
            let hydrated = stash_core::hydrate(&specs, files, notes, limits, restored)
                .await
                .map_err(|error| format!("failed to build the projection: {error}"))?;
            let writes = (consumers, store);
            Ok::<_, String>((specs, labels, source_states, hydrated, writes))
        };
        let mut fetch = std::pin::pin!(fetch);
        let (specs, labels, source_states, (mut index, change, hydration), writes) = loop {
            tokio::select! {
                fetched = &mut fetch => break fetched.map_err(MountEnd::Failed)?,
                command = self.inbox.recv() => {
                    if self.refuse(command, "is starting").await {
                        // The fetch is dropped when this returns, and what it
                        // dropped must not count as an error.
                        self.telemetry.retire(&self.name, &self.recorder);
                        return Err(MountEnd::Stop);
                    }
                }
            }
        };
        let (consumers, store) = writes;
        let sync = Arc::new(SyncEngine::new(
            self.queue.clone(),
            self.appends.clone(),
            consumers,
            Arc::new(SystemClock),
            SyncOptions::default(),
        ));
        let mount_point = self.config.mount_point.clone();
        // shortcut: a stop waits for the first write. It runs on a blocking
        // thread that no abort reaches, and the actor must not end while a
        // thread still writes into the mount point.
        stash_core::write(&mut index, &self.dir, change)
            .await
            .map_err(|reason| {
                MountEnd::Failed(format!(
                    "could not materialize the tree into {}: {reason}",
                    mount_point.display()
                ))
            })?;
        tracing::info!(
            "mount {:?}: {} bytes of sources in {}",
            self.name,
            index.stats().cache_bytes,
            mount_point.display()
        );
        *files.lock().await = Some(index);
        Ok(Mount {
            config: self.config.clone(),
            dir: self.dir.clone(),
            hydration: crate::hydration::digest(&hydration, &specs),
            sources: specs,
            source_states,
            files,
            sync,
            recorder: self.recorder.clone(),
            labels,
            store,
        })
    }

    /// Take the mount point, with what the last run left there. A source that
    /// does not start keeps its files for a later start.
    async fn claim(&self) -> Result<stash_core::Restored, String> {
        let (dir, owner) = (self.dir.clone(), self.name.clone());
        let roots = sources::roots(&self.config);
        tokio::task::spawn_blocking(move || stash_core::claim(&dir, &owner, &roots))
            .await
            .map_err(|error| format!("taking the mount directory panicked: {error}"))?
            .map_err(|error| format!("could not take the mount directory: {error}"))
    }

    /// Serve `mount` until a stop.
    async fn serve(&mut self, mount: Mount) {
        // Not a child of `stop`: the actor cancels it after the recorder is out of the
        // map, so the sends that the stop drops add no error.
        let sync_stop = CancellationToken::new();
        // An end of the actor that is not the stop below (a panic, an abort) still
        // ends the engine.
        let _stops_the_engine = sync_stop.clone().drop_guard();
        let sync_task = tokio::spawn(
            Arc::clone(&mount.sync)
                .run(sync_stop.clone())
                .in_current_span(),
        );
        let mount = Arc::new(mount);
        self.phase.send_replace(Phase::Ready {
            since: Instant::now(),
        });
        tracing::info!(
            "serving {:?} at {}",
            self.name,
            self.config.mount_point.display()
        );
        // It ends with the actor, whatever the way: a task that was spawned does not
        // end with the future that spawned it.
        let refreshing = AbortOnDropHandle::new(tokio::spawn(
            refresh_and_expire(Arc::clone(&mount)).in_current_span(),
        ));
        let mut tasks = JoinSet::new();
        let mut daemon_stopping = false;
        let grace = loop {
            tokio::select! {
                () = self.stop.cancelled(), if !daemon_stopping => {
                    // The daemon stops at once, also when the registry is busy.
                    daemon_stopping = true;
                    self.telemetry.retire(&self.name, &self.recorder);
                    sync_stop.cancel();
                }
                command = self.inbox.recv() => match command {
                    None | Some(MountCmd::Stop) => break None,
                    Some(MountCmd::StopAfterGrace) => break Some(STOP_GRACE),
                    Some(MountCmd::Run(task)) => {
                        tasks.spawn(task(Ok(Arc::clone(&mount))).in_current_span());
                    }
                },
                Some(done) = tasks.join_next() => {
                    if let Err(error) = done {
                        tracing::error!("a task of mount {:?} failed: {error}", self.name);
                    }
                }
            }
        };
        self.inbox.close();
        while let Ok(command) = self.inbox.try_recv() {
            let _ = self.refuse(Some(command), "is stopping").await;
        }
        join_tasks(&mut tasks, grace, &mount.files).await;
        // The sends that the next steps drop are not errors of the service.
        self.telemetry.retire(&self.name, &self.recorder);
        // The writers end before the registry removes the folder, so no late
        // cursor or `terminal/` write reaches it.
        sync_stop.cancel();
        if let Err(error) = sync_task.await {
            tracing::error!("the sync engine of mount {:?} failed: {error}", self.name);
        }
        // The index goes first: taking it waits for a refresh's write in
        // flight, and each later write finds no index. So the abort ends only
        // a fetch, and a fetch that hangs does not hold the stop.
        mount.files.lock().await.take();
        refreshing.abort();
        let _ = refreshing.await;
        // An update starts the mount again at once, and a new server must not
        // find the old one still holding a port or a lock.
        if grace.is_some() {
            stop_servers(&mount.sources).await;
        }
    }

    /// Refuse `command` with `why`. True when it is a stop, which ends the
    /// actor.
    async fn refuse(&self, command: Option<MountCmd>, why: &str) -> bool {
        match command {
            None | Some(MountCmd::Stop | MountCmd::StopAfterGrace) => true,
            Some(MountCmd::Run(task)) => {
                task(Err(format!("mount {:?} {why}", self.name))).await;
                false
            }
        }
    }

    /// Refuse each command until a stop.
    async fn wait_for_stop(&mut self, why: &str) {
        loop {
            let command = self.inbox.recv().await;
            if self.refuse(command, why).await {
                return;
            }
        }
    }
}

/// Wait for each task of `tasks`. With a `grace`, end each task that still
/// runs after it. An ended task stops at an await, but a disk step that runs
/// on a blocking thread goes on to its end. Each disk step holds `files`, so
/// the end waits for `files` first, and no ended task writes after it.
async fn join_tasks(
    tasks: &mut JoinSet<()>,
    grace: Option<Duration>,
    files: &Mutex<Option<Index>>,
) {
    let joined = async { while tasks.join_next().await.is_some() {} };
    let Some(grace) = grace else {
        return joined.await;
    };
    if tokio::time::timeout(grace, joined).await.is_err() {
        let _writes = files.lock().await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

/// Stop the local server of each of `sources` at once, and wait for each to
/// end, for at most [`SERVER_STOP_WAIT`]. A stop that the wait ends kills its
/// server, and does not wait for it.
async fn stop_servers(sources: &[SourceSpec]) {
    let mut stops = JoinSet::new();
    for spec in sources {
        let source = Arc::clone(&spec.source);
        stops.spawn(async move { source.stop().await }.in_current_span());
    }
    let ended = async { while stops.join_next().await.is_some() {} };
    if tokio::time::timeout(SERVER_STOP_WAIT, ended).await.is_err() {
        tracing::warn!(
            "a local server did not end within {} s of the stop of its mount",
            SERVER_STOP_WAIT.as_secs()
        );
        stops.shutdown().await;
    }
}

/// The consumers of `queue`, in the order of [`configuration::consumer_ids`]:
/// each writer with its source, or why the source did not start, and the read
/// tracker. A writer whose source did not start keeps its cursor, so it sends
/// the records when the mount starts again.
fn consumer_inputs(
    config: &MountConfig,
    sources: &Sources,
    queue: &Queue,
    reads: ToolUseHandler,
) -> Vec<ConsumerInput> {
    let options = SyncOptions::default();
    configuration::consumer_ids(config)
        .into_iter()
        .map(|id| match id {
            ConsumerId::Writer(name) => writer_input(name, sources).into_consumer(queue, &options),
            ConsumerId::ReadSignals => {
                ConsumerInput::Started(Arc::new(ToolUseConsumer::new(Arc::clone(&reads))))
            }
        })
        .collect()
}

fn writer_input(name: String, sources: &Sources) -> WriterInput {
    let source = match sources.started.iter().find(|s| s.name == name.as_str()) {
        Some(started) => Ok(Arc::clone(&started.spec.source)),
        None => Err(sources
            .failed
            .iter()
            .find(|s| s.name == name.as_str())
            .map_or_else(String::new, |s| s.reason.clone())),
    };
    WriterInput { name, source }
}

/// The recorder of a mount that the actor has not stopped yet. `Drop` cannot
/// await, so it takes the recorder out of the map and stops it on a thread of its
/// own, as well as it can.
struct RecorderGuard {
    telemetry: MountTelemetry,
    name: String,
    recorder: Option<Recorder>,
}

impl Drop for RecorderGuard {
    fn drop(&mut self) {
        let Some(recorder) = self.recorder.take() else {
            return;
        };
        self.telemetry.retire(&self.name, &recorder);
        let _ = std::thread::Builder::new()
            .name("stash-recorder-stop".to_owned())
            .spawn(move || {
                recorder.stop();
            });
    }
}

/// Remove the files of `mount` whose expiry ended, and fetch again the records
/// whose refresh is due, each time one is due. It runs until the mount stops
/// or aborts it, and ends at once when no source refreshes or expires.
async fn refresh_and_expire(mount: Arc<Mount>) {
    while let Some(due) = stash_core::refresh(&mount.sources, &mount.files, &mount.dir).await {
        tokio::time::sleep_until(due.into()).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use stash_backend::HydrationPlan;
    use stash_backend::testing::FakeSource;
    use stash_core::SourceSpec;

    use super::*;
    use crate::control::SourceState;
    use crate::sources::{Started, root};
    use crate::test_config::{config, memory};

    /// The source of each refresh test, by its mount point, which the test edits.
    static EDITED: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Arc<FakeSource>>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());

    #[tokio::test]
    async fn a_handle_still_reads_the_last_phase_after_a_stop_ends_its_actor() {
        let (mount, actor) = spawn_updating(PathBuf::from("/tmp/stash-stopped"), "why".into());

        mount.mailbox.send(MountCmd::Stop).await.unwrap();
        actor.await.unwrap();

        assert!(
            matches!(mount.phase(), Phase::Starting),
            "a handle that a reader took before the stop reads the last phase"
        );
    }

    #[tokio::test]
    async fn a_handle_reads_an_actor_that_ends_without_a_stop_as_failed() {
        let (mount, actor) = spawn_updating(PathBuf::from("/tmp/stash-aborted"), "why".into());

        // The task holds the phase only after its first poll.
        tokio::task::yield_now().await;
        actor.abort();
        let _ = actor.await;

        assert!(
            matches!(mount.phase(), Phase::Failed(reason) if reason == crate::control::ACTOR_GONE),
            "an aborted actor reads as failed"
        );
    }

    fn start_edited_source(config: MountConfig) -> SourcesFuture {
        Box::pin(async move {
            let entry = config
                .sources
                .first()
                .ok_or_else(|| "the test config has no source".to_string())?;
            let source = Arc::new(
                FakeSource::at_root(root(entry.config.kind(), &entry.name))
                    .with_file("note.md", "note", b"remembered")
                    .with_refresh_interval(Duration::from_millis(100)),
            );
            EDITED
                .lock()
                .unwrap()
                .insert(config.mount_point.clone(), Arc::clone(&source));
            let started = Started {
                name: entry.name.clone(),
                description: String::new(),
                kind: entry.config.kind(),
                spec: SourceSpec::new(source.root(), source, HydrationPlan::list_all()),
                files: Vec::new(),
            };
            let mut sources = Sources::default();
            sources.record(entry.name.clone(), entry.config.kind(), Ok(started));
            Ok(sources)
        })
    }

    fn start_one_record(config: MountConfig) -> SourcesFuture {
        Box::pin(async move {
            let entry = config
                .sources
                .first()
                .ok_or_else(|| "the test config has no source".to_string())?;
            let source = Arc::new(
                FakeSource::at_root(root(entry.config.kind(), &entry.name)).with_file(
                    "note.md",
                    "note",
                    b"remembered",
                ),
            );
            let started = Started {
                name: entry.name.clone(),
                description: String::new(),
                kind: entry.config.kind(),
                spec: SourceSpec::new(source.root(), source, HydrationPlan::list_all()),
                files: Vec::new(),
            };
            let mut sources = Sources::default();
            sources.record(entry.name.clone(), entry.config.kind(), Ok(started));
            Ok(sources)
        })
    }

    fn start_one_and_fail_one(config: MountConfig) -> SourcesFuture {
        Box::pin(async move {
            let (first, second) = match config.sources.as_slice() {
                [first, second] => (first, second),
                _ => return Err("the test config needs two sources".to_string()),
            };
            let source = Arc::new(FakeSource::at_root(root(first.config.kind(), &first.name)));
            let started = Started {
                name: first.name.clone(),
                description: String::new(),
                kind: first.config.kind(),
                spec: SourceSpec::new(source.root(), source, HydrationPlan::list_all()),
                files: Vec::new(),
            };
            let mut sources = Sources::default();
            sources.record(first.name.clone(), first.config.kind(), Ok(started));
            let reason = format!("{}: service unavailable (no such file)", second.name);
            sources.record(second.name.clone(), second.config.kind(), Err(reason));
            Ok(sources)
        })
    }

    #[tokio::test]
    async fn a_serving_mount_reports_the_start_result_of_each_source() {
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-sources-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let mut config = config("", &[memory("good", ""), memory("broken", "")]);
        config.mount_point = mount_point.clone();
        let queue = Queue::new(mount_point.with_extension("queue"));
        let (_appended, appends) = watch::channel(0);
        let (mount, actor) = spawn_actor(
            "sources".into(),
            config,
            mount_point.with_extension("projection.json"),
            Writes { queue, appends },
            start_one_and_fail_one,
            CancellationToken::new(),
            MountTelemetry::default(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(mount.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount serves");

        let states = mount
            .ask(|mount| async move { Ok(mount.source_states.clone()) })
            .await
            .unwrap();
        mount.mailbox.send(MountCmd::Stop).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), actor)
            .await
            .expect("the actor ends after the stop")
            .unwrap();
        assert!(
            matches!(mount.phase(), Phase::Ready { .. }),
            "the handle of a stopped mount reads its last phase"
        );
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));

        let summary: Vec<(&str, &SourceState)> = states
            .iter()
            .map(|status| (status.name.as_str(), &status.state))
            .collect();
        assert_eq!(
            summary,
            [
                ("good", &SourceState::Ok),
                (
                    "broken",
                    &SourceState::Failed {
                        reason: "service unavailable (no such file)".to_string()
                    }
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(mount_point.with_extension("queue"));
    }

    #[tokio::test]
    async fn a_serving_mount_counts_its_record_under_its_source_and_its_page_apart() {
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let mut config = config("", &[memory("memory", "")]);
        config.mount_point = mount_point.clone();
        let queue = Queue::new(mount_point.with_extension("queue"));
        let (_appended, appends) = watch::channel(0);
        let (mount, actor) = spawn_actor(
            "stats".into(),
            config,
            mount_point.with_extension("projection.json"),
            Writes { queue, appends },
            start_one_record,
            CancellationToken::new(),
            MountTelemetry::default(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(mount.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount serves");

        let stats = mount
            .ask(|mount| async move { Ok(mount.files.lock().await.as_ref().map(Index::stats)) })
            .await
            .unwrap()
            .expect("a serving mount has an index");
        mount.mailbox.send(MountCmd::Stop).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), actor)
            .await
            .expect("the actor ends after the stop")
            .unwrap();
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));

        assert_eq!(
            stats.sources[0].files,
            stash_core::FileCount {
                files: 1,
                bytes: b"remembered".len()
            },
            "the record counts under its source"
        );
        assert_eq!(stats.stash.files, 1, "the _sources page");
        assert_eq!(stats.cache_bytes, b"remembered".len(), "only the record");
        let _ = std::fs::remove_dir_all(mount_point.with_extension("queue"));
    }

    /// Serve a mount over the edited source, edit the record at the source, and
    /// wait until the refresh rewrites its file. False if it never does.
    async fn follow_an_edit(label: &str, telemetry: MountTelemetry) -> bool {
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let mut config = config("", &[memory("memory", "")]);
        config.mount_point = mount_point.clone();
        let note = mount_point.join("agentcore-memory/memory/note.md");
        let queue = Queue::new(mount_point.with_extension("queue"));
        let (_appended, appends) = watch::channel(0);
        let (mount, actor) = spawn_actor(
            label.into(),
            config,
            mount_point.with_extension("projection.json"),
            Writes { queue, appends },
            start_edited_source,
            CancellationToken::new(),
            telemetry,
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while std::fs::read(&note).ok().as_deref() != Some(b"remembered".as_slice()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount writes the record");

        EDITED
            .lock()
            .unwrap()
            .get(&mount_point)
            .expect("the mount started its source")
            .set_bytes("note", b"edited at the source");

        let followed = tokio::time::timeout(Duration::from_secs(10), async {
            while std::fs::read(&note).ok().as_deref() != Some(b"edited at the source".as_slice()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        mount.mailbox.send(MountCmd::Stop).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), actor)
            .await
            .expect("the actor ends after the stop")
            .unwrap();
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));
        followed.is_ok()
    }

    #[tokio::test]
    async fn a_record_whose_refresh_interval_ends_is_fetched_again_and_its_file_follows_the_source()
    {
        let followed = follow_an_edit("refresh", MountTelemetry::default()).await;
        assert!(
            followed,
            "the file of an expired record is rewritten with the source's new bytes, with no caller of refresh"
        );
    }

    #[tokio::test]
    async fn the_refresh_of_a_due_record_is_routed_to_its_mount() {
        let recorders = stash_telemetry::Recorders::default();
        let _watch = stash_telemetry::testing::subscribe(&recorders);

        let followed = follow_an_edit(
            "refresh-routed",
            MountTelemetry::new(recorders.clone(), Vec::new()),
        )
        .await;

        assert!(followed);
        assert_eq!(recorders.unrouted(), 0);
        assert!(
            recorders.unlabelled() >= 3,
            "the start and the refetch made requests that found their mount: {}",
            recorders.unlabelled()
        );
    }

    #[tokio::test]
    async fn a_daemon_stop_reaches_the_sync_engine_before_the_registry_sends_a_stop() {
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-daemon-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let mut config = config("", &[memory("memory", "write.trajectory.actor = \"a\"")]);
        config.mount_point = mount_point.clone();
        let queue = Queue::new(mount_point.with_extension("queue"));
        let (_appended, appends) = watch::channel(0);
        let daemon = CancellationToken::new();
        let (mount, actor) = spawn_actor(
            "daemon-stop".into(),
            config,
            mount_point.with_extension("projection.json"),
            Writes { queue, appends },
            start_one_record,
            daemon.clone(),
            MountTelemetry::default(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(mount.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount serves");
        // The mount and the task of the engine each hold the engine.
        let holders = || mount.ask(|mount| async move { Ok(Arc::strong_count(&mount.sync)) });
        let before = holders().await.unwrap();

        daemon.cancel();

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while holders().await.unwrap() >= before {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        mount.mailbox.send(MountCmd::Stop).await.unwrap();
        actor.await.unwrap();
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_dir_all(mount_point.with_extension("queue"));
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));
        assert!(
            ended.is_ok(),
            "the engine ended with no stop command, at the cancel of the daemon"
        );
    }

    #[tokio::test]
    async fn an_actor_that_is_aborted_still_ends_its_sync_engine() {
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-abort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let mut config = config("", &[memory("memory", "write.trajectory.actor = \"a\"")]);
        config.mount_point = mount_point.clone();
        let queue = Queue::new(mount_point.with_extension("queue"));
        let (_appended, appends) = watch::channel(0);
        let (mount, actor) = spawn_actor(
            "abort".into(),
            config,
            mount_point.with_extension("projection.json"),
            Writes { queue, appends },
            start_one_record,
            CancellationToken::new(),
            MountTelemetry::default(),
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(mount.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount serves");
        let engine = mount
            .ask(|mount| async move { Ok(Arc::downgrade(&mount.sync)) })
            .await
            .unwrap();

        actor.abort();

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while engine.strong_count() > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_dir_all(mount_point.with_extension("queue"));
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));
        assert!(ended.is_ok(), "the engine task still holds the engine");
    }

    #[tokio::test]
    async fn an_aborted_actor_leaves_no_recorder_and_the_name_can_start_again() {
        let recorders = stash_telemetry::Recorders::default();
        let mount_point =
            std::env::temp_dir().join(format!("stash-mount-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount_point);
        let spawn = || {
            let mut config = config("", &[memory("memory", "")]);
            config.mount_point = mount_point.clone();
            let queue = Queue::new(mount_point.with_extension("queue"));
            let (_appended, appends) = watch::channel(0);
            spawn_actor(
                "guard".into(),
                config,
                mount_point.with_extension("projection.json"),
                Writes { queue, appends },
                start_one_record,
                CancellationToken::new(),
                MountTelemetry::new(recorders.clone(), Vec::new()),
            )
        };
        let (mount, actor) = spawn();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(mount.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the mount serves");
        assert!(recorders.holds("guard"));

        actor.abort();

        tokio::time::timeout(Duration::from_secs(5), async {
            while recorders.holds("guard") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the guard took the recorder out of the map");
        let (again, actor) = spawn();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(again.phase(), Phase::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a new actor of the same name serves");
        again.mailbox.send(MountCmd::Stop).await.unwrap();
        actor.await.unwrap();
        let _ = std::fs::remove_dir_all(&mount_point);
        let _ = std::fs::remove_dir_all(mount_point.with_extension("queue"));
        let _ = std::fs::remove_file(mount_point.with_extension("projection.json"));
    }
}
