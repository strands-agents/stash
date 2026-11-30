//! Which mounts the daemon has. The registry is a task with an inbox: it makes
//! and removes mounts, and it is the only writer of `daemon.state`
//! ([`DaemonState`]), which records each mount and each workspace route. A
//! mount has one actor ([`mount`]) while the daemon runs. At its start, the
//! registry restores each mount that `daemon.state` records.
//!
//! The registry publishes the mounts that it has ([`Mounts`]). A read or a
//! search takes the actor of its mount from there, and does not wait for the
//! registry.
//!
//! Each turn goes to the queue actor of its mount ([`QueueHandle`]), the one
//! task that writes the queue. The registry starts it, and `delete` stops it
//! before it removes the folder, so no turn lands in the folder during the
//! removal.
//!
//! An update (`Command::Update`) stops and starts only its mount. It is one
//! request, so each other request waits for it.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use stash_backend::{NoteCopy, SessionId, WriteBack};
use stash_config::{CliOverrides, MountConfig};
use stash_sync::notes::Request;
use stash_sync::{
    Harness, IngestBatch, Queue, QueueHandle, SyncOptions, SystemClock, UnsentWrites,
};
use stash_telemetry::Recorders;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::configuration::{self, Bindings, Resolution};
use crate::control::{
    AttachedWorkspace, CaptureEvent, CreateResult, DeleteData, DeleteResult, Force, Integration,
};
use crate::home::StashHome;
use crate::mount::{self, MountCmd, MountHandle, Phase, Reply, StartSources, Writes};
use crate::state::{DaemonState, MountRecord, Routes, Scope, WorkspaceRoute, attached_in};
use crate::telemetry::{self, MountTelemetry};
use crate::usage_analytics::{Analytics, Environment, Recorded, UsageState};
use crate::usage_ping::{self, Check, Facts};
use crate::{runtime, update};
use stash_core::paths;

const INBOX_SIZE: usize = 64;

const SHUTTING_DOWN: &str = "the daemon is shutting down";

const DIFFERENT_CONFIGURATION: &str = "mount already exists with a different configuration; delete it with `--remove-data` \
     before redefining it, or change it with `stash update`";

/// name -> MountHandle
pub(crate) type Mounts = BTreeMap<String, MountHandle>;

enum RegistryRequest {
    Create {
        name: String,
        configuration: String,
        reply: Reply<CreateResult>,
    },
    Delete {
        name: String,
        data: DeleteData,
        reply: Reply<DeleteResult>,
    },
    Bind {
        name: String,
        values: Bindings,
        reply: Reply<Vec<String>>,
    },
    Queue {
        name: String,
        turn: Turn,
        reply: Reply<Queued>,
    },
    SetWorkspace {
        scope: Scope,
        route: Option<WorkspaceRoute>,
        reply: Reply<()>,
    },
    NoteSaved {
        name: String,
        session: Option<SessionId>,
        note: Option<NoteCopy>,
        reply: Reply<()>,
    },
    Update {
        name: String,
        configuration: String,
        base: String,
        reply: Reply<()>,
    },
    UsageAnalytics {
        environment: Environment,
        set: Option<Analytics>,
        reply: Reply<Recorded>,
    },
    UsageSchedule {
        step: ScheduleStep,
        reply: Reply<Option<Check>>,
    },
    /// No reply, so the request that shows the activity never waits.
    IntegrationActive {
        name: String,
        integration: Integration,
    },
}

/// What the ping task asks the registry to decide, with [`usage_ping::decide`].
pub(crate) struct ScheduleStep {
    pub(crate) now: u64,
    pub(crate) ready: bool,
    /// The `start_at` that this daemon wrote.
    pub(crate) mine: Option<u64>,
    pub(crate) quiet_until: u64,
}

/// What the queue of a mount did with a turn.
#[derive(Debug, PartialEq)]
pub(crate) struct Queued {
    /// The mount took the turn. False while its config waits for `bind`.
    pub(crate) queued: bool,
    /// The request for the agent of a capture, when a note is due.
    pub(crate) request: Option<String>,
}

/// A turn for the write-back queue of a mount.
pub(crate) enum Turn {
    /// The payload that a hook of a harness got.
    Capture {
        harness: Harness,
        payload: serde_json::Value,
        event: CaptureEvent,
    },
    Ingest(IngestBatch),
}

#[derive(Clone)]
pub(crate) struct Registry {
    inbox: mpsc::Sender<RegistryRequest>,
    mounts: watch::Receiver<Arc<Mounts>>,
    routes: watch::Receiver<Arc<Routes>>,
    usage: watch::Receiver<Recorded>,
}

impl Registry {
    /// Record a report of a command, and an ask to turn usage analytics `set`.
    pub(crate) async fn usage_analytics(
        &self,
        environment: Environment,
        set: Option<Analytics>,
    ) -> Result<Recorded, String> {
        self.ask(|reply| RegistryRequest::UsageAnalytics {
            environment,
            set,
            reply,
        })
        .await
    }

    /// Decide one check of the ping task, and write the schedule when it
    /// changes. `None` while usage analytics is off.
    pub(crate) async fn usage_schedule(&self, step: ScheduleStep) -> Result<Option<Check>, String> {
        self.ask(|reply| RegistryRequest::UsageSchedule { step, reply })
            .await
    }

    /// A full inbox drops the activity, so that no request waits for usage
    /// analytics.
    pub(crate) fn integration_active(&self, name: &str, integration: Integration) {
        let _ = self.inbox.try_send(RegistryRequest::IntegrationActive {
            name: name.to_owned(),
            integration,
        });
    }

    /// What the registry recorded last, from a snapshot, so it never waits.
    pub(crate) fn usage_recorded(&self) -> Recorded {
        *self.usage.borrow()
    }

    pub(crate) async fn create(
        &self,
        name: String,
        configuration: String,
    ) -> Result<CreateResult, String> {
        self.ask(|reply| RegistryRequest::Create {
            name,
            configuration,
            reply,
        })
        .await
    }

    pub(crate) async fn delete(
        &self,
        name: String,
        data: DeleteData,
    ) -> Result<DeleteResult, String> {
        self.ask(|reply| RegistryRequest::Delete { name, data, reply })
            .await
    }

    /// Bind `values` to the template variables of mount `name`, and answer the
    /// variables that still have no value.
    pub(crate) async fn bind(&self, name: String, values: Bindings) -> Result<Vec<String>, String> {
        self.ask(|reply| RegistryRequest::Bind {
            name,
            values,
            reply,
        })
        .await
    }

    pub(crate) async fn queue(&self, name: String, turn: Turn) -> Result<Queued, String> {
        self.ask(|reply| RegistryRequest::Queue { name, turn, reply })
            .await
    }

    /// Give the copy `note` of a note of `session` that mount `name` saved to
    /// the writers of the mount that take notes, and start the note count of
    /// `session` again.
    pub(crate) async fn note_saved(
        &self,
        name: String,
        session: Option<SessionId>,
        note: Option<NoteCopy>,
    ) -> Result<(), String> {
        self.ask(|reply| RegistryRequest::NoteSaved {
            name,
            session,
            note,
            reply,
        })
        .await
    }

    /// Update mount `name` to the config template `configuration`, which
    /// `stash update` planned from `base` ([`configuration::update_base`]).
    /// The answer comes once the mount starts from the new config.
    pub(crate) async fn update(
        &self,
        name: String,
        configuration: String,
        base: String,
    ) -> Result<(), String> {
        self.ask(|reply| RegistryRequest::Update {
            name,
            configuration,
            base,
            reply,
        })
        .await
    }

    /// Attach `scope` to the mount of `route`, or detach it when `route` is
    /// `None`.
    pub(crate) async fn set_workspace(
        &self,
        scope: Scope,
        route: Option<WorkspaceRoute>,
    ) -> Result<(), String> {
        self.ask(|reply| RegistryRequest::SetWorkspace {
            scope,
            route,
            reply,
        })
        .await
    }

    /// The workspaces attached to mount `name`, from a snapshot, so it never
    /// waits behind a `create` or a `delete`.
    pub(crate) fn attached(&self, name: &str) -> Vec<AttachedWorkspace> {
        attached_in(&self.routes.borrow(), name)
    }

    pub(crate) fn mounts(&self) -> Arc<Mounts> {
        self.mounts.borrow().clone()
    }

    /// The mounts, and a future that ends when a mount comes, goes, or
    /// changes its phase after this call.
    pub(crate) fn mounts_and_change(&self) -> (Arc<Mounts>, impl Future<Output = ()> + use<>) {
        let mut published = self.mounts.clone();
        let mounts = published.borrow_and_update().clone();
        let mut phases: Vec<_> = mounts
            .values()
            .map(|mount| {
                let mut phase = mount.watch_phase();
                // An actor that ended changes its phase no more.
                Box::pin(async move {
                    if phase.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                })
            })
            .collect();
        let changed = async move {
            let phase_changed = std::future::poll_fn(|context| {
                if phases
                    .iter_mut()
                    .any(|phase| phase.as_mut().poll(context).is_ready())
                {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            });
            tokio::select! {
                published = published.changed() => {
                    // The registry ended, and the stop ends the ping task.
                    if published.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                () = phase_changed => {}
            }
        };
        (mounts, changed)
    }

    async fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> RegistryRequest) -> Result<T, String> {
        let (reply, answer) = oneshot::channel();
        self.inbox
            .send(make(reply))
            .await
            .map_err(|_| SHUTTING_DOWN.to_string())?;
        answer.await.map_err(|_| SHUTTING_DOWN.to_string())?
    }
}

/// A mount that the registry has.
struct Entry {
    mount_handle: MountHandle,
    /// The identity of the config template ([`configuration::fingerprint`]).
    fingerprint: String,
    /// `None` while the config waits for `bind`.
    config: Option<MountConfig>,
    task: JoinHandle<()>,
}

pub(crate) struct RegistryActor {
    home: StashHome,
    /// What `daemon.state` holds. Each change is on disk before it is here.
    state: DaemonState,
    start_sources: StartSources,
    /// The recorders that the metrics layer reads, one for each mount that serves.
    recorders: Recorders,
    inbox: mpsc::Receiver<RegistryRequest>,
    // name -> Entry
    entries: BTreeMap<String, Entry>,
    /// The queue actor of each mount folder that has got a turn or a
    /// `create`, also of a folder that waits for its `create`.
    queues: BTreeMap<String, QueueHandle>,
    published: watch::Sender<Arc<Mounts>>,
    /// A copy of the routes of `state`, for `status`.
    published_routes: watch::Sender<Arc<Routes>>,
    /// The usage analytics state, which only this actor writes.
    usage: UsageState,
    published_usage: watch::Sender<Recorded>,
    stop: CancellationToken,
}

impl RegistryActor {
    pub(crate) fn new(
        home: StashHome,
        state: DaemonState,
        start_sources: StartSources,
        recorders: Recorders,
        environment: Environment,
        stop: CancellationToken,
    ) -> (Registry, RegistryActor) {
        let (sender, inbox) = mpsc::channel(INBOX_SIZE);
        let (published, mounts) = watch::channel(Arc::new(Mounts::new()));
        let (published_routes, routes) = watch::channel(Arc::new(state.routes.clone()));
        // The environment of the daemon is a report too: `DO_NOT_TRACK=1` records off.
        let usage = UsageState::load(home.clone(), environment);
        let (published_usage, usage_snapshot) = watch::channel(usage.recorded());
        let registry = Registry {
            inbox: sender,
            mounts,
            routes,
            usage: usage_snapshot,
        };
        let actor = RegistryActor {
            home,
            state,
            start_sources,
            recorders,
            inbox,
            entries: BTreeMap::new(),
            queues: BTreeMap::new(),
            published,
            published_routes,
            usage,
            published_usage,
            stop,
        };
        (registry, actor)
    }

    /// Take requests until the daemon stops. Then stop each mount, which keeps
    /// its files for the next daemon, and wait for its actor.
    pub(crate) async fn run(mut self) {
        self.restore().await;
        let stop = self.stop.clone();
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                request = self.inbox.recv() => match request {
                    Some(request) => self.handle(request).await,
                    None => break,
                },
            }
        }
        // A request still in the inbox is answered when the registry ends: its
        // reply is dropped, and the caller hears that the daemon stops.
        self.inbox.close();
        let entries = std::mem::take(&mut self.entries);
        self.publish();
        // A send fails only when the actor has already ended. The join below
        // reports how each actor ended, so it handles that case too.
        for entry in entries.values() {
            let _ = entry.mount_handle.mailbox.send(MountCmd::Stop).await;
        }
        for (name, entry) in entries {
            join(&name, entry.task).await;
        }
        for queue in std::mem::take(&mut self.queues).into_values() {
            queue.stop().await;
        }
    }

    async fn handle(&mut self, request: RegistryRequest) {
        match request {
            RegistryRequest::Create {
                name,
                configuration,
                reply,
            } => {
                let _ = reply.send(self.create(&name, &configuration).await);
            }
            RegistryRequest::Delete { name, data, reply } => {
                let _ = reply.send(self.delete(&name, data).await);
            }
            RegistryRequest::Bind {
                name,
                values,
                reply,
            } => {
                let _ = reply.send(self.bind(&name, values).await);
            }
            RegistryRequest::Queue { name, turn, reply } => self.queue(&name, turn, reply),
            RegistryRequest::NoteSaved {
                name,
                session,
                note,
                reply,
            } => self.note_saved(&name, session, note, reply),
            RegistryRequest::Update {
                name,
                configuration,
                base,
                reply,
            } => {
                let _ = reply.send(self.update(&name, &configuration, &base).await);
            }
            RegistryRequest::UsageAnalytics {
                environment,
                set,
                reply,
            } => {
                let recorded = self.usage.report(environment, set);
                self.published_usage.send_replace(self.usage.recorded());
                let _ = reply.send(recorded);
            }
            RegistryRequest::UsageSchedule { step, reply } => {
                let _ = reply.send(self.usage_schedule(step));
            }
            RegistryRequest::IntegrationActive { name, integration } => {
                self.integration_activity(&name, integration);
            }
            RegistryRequest::SetWorkspace {
                scope,
                route,
                reply,
            } => {
                if route.is_none()
                    && let Err(error) = self.close_workspace(&scope).await
                {
                    let _ = reply.send(Err(error));
                    return;
                }
                let _ = reply.send(self.set_workspace(scope, route));
            }
        }
    }

    /// Start each mount that `daemon.state` records, from its stored config,
    /// and finish each delete that an earlier daemon committed. A mount that
    /// cannot start, or whose delete cannot finish, becomes `failed`, and
    /// keeps its record.
    async fn restore(&mut self) {
        for (name, record) in self.state.mounts.clone() {
            if record.removing {
                let text = configuration::read_named(&self.home, &name);
                if let Err(error) = self.finish_delete(&name, &record.mount_point).await {
                    self.fail(&name, record.mount_point, &text, error);
                }
                continue;
            }
            // A mount that does not start is `failed`, and its reason is logged.
            let _ = self.start_stored(&name, record.mount_point).await;
        }
        self.publish();
    }

    /// Start mount `name`, which `daemon.state` records at `mount_point`,
    /// from its stored config. A mount that cannot start becomes `failed`,
    /// and the error tells why.
    async fn start_stored(&mut self, name: &str, mount_point: PathBuf) -> Result<(), String> {
        let text = configuration::read_named(&self.home, name);
        let started = match &text {
            Ok(Some(text)) => self.create(name, text).await.map(drop),
            Ok(None) => Err(format!(
                "{} is gone",
                self.home.mount_config_file(name).display()
            )),
            Err(error) => Err(error.to_string()),
        };
        let Err(error) = started else { return Ok(()) };
        self.fail(name, mount_point, &text, error.clone());
        Err(error)
    }

    /// Keep mount `name`, whose stored config is `text`, as `failed` for
    /// `error`, so `status` shows why and `delete` can forget it.
    fn fail(
        &mut self,
        name: &str,
        mount_point: PathBuf,
        text: &crate::error::Result<Option<String>>,
        error: String,
    ) {
        tracing::error!("could not restore mount {name:?}: {error}");
        let fingerprint = match text {
            Ok(Some(text)) => {
                configuration::fingerprint(&self.home, name, text).unwrap_or_default()
            }
            _ => String::new(),
        };
        let (mount_handle, task) = mount::spawn_failed(mount_point, error);
        self.entries.insert(
            name.to_owned(),
            Entry {
                mount_handle,
                fingerprint,
                config: None,
                task,
            },
        );
    }

    /// Attach `scope` to `route.mount`, or detach it when `route` is `None`.
    /// A scope is attached to one mount: an attach to another mount is refused
    /// until a `detach`. A second attach to the same mount keeps the first
    /// attach time, so the turns from then on are still sent.
    fn set_workspace(&mut self, scope: Scope, route: Option<WorkspaceRoute>) -> Result<(), String> {
        let mut next = self.state.clone();
        let route = match route {
            None => None,
            Some(mut route) => {
                if let Scope::Workspace(path) = &scope
                    && !path.is_absolute()
                {
                    return Err(format!(
                        "a workspace must be an absolute path, not {}",
                        path.display()
                    ));
                }
                if !next.mounts.contains_key(&route.mount) {
                    return Err(format!("mount {:?} does not exist", route.mount));
                }
                if let Some(existing) = next.routes.get(&scope) {
                    if existing.mount != route.mount {
                        return Err(format!(
                            "{scope} is attached to mount {:?}; detach it before you attach it to {:?}",
                            existing.mount, route.mount
                        ));
                    }
                    route.attached_at = existing.attached_at;
                }
                Some(route)
            }
        };
        match (scope, route) {
            (Scope::Global, route) => next.routes.global = route,
            (Scope::Workspace(path), Some(route)) => {
                next.routes.workspaces.insert(path, route);
            }
            (Scope::Workspace(path), None) => {
                next.routes.workspaces.remove(&path);
            }
        }
        self.commit(next)
    }

    /// Close the sessions of `scope` in the queue of the mount that it is
    /// attached to, so that mount does not read the turns that come after the
    /// detach. The route stays when the close fails, so the detach can run
    /// again.
    async fn close_workspace(&self, scope: &Scope) -> Result<(), String> {
        let Some(queue) = self
            .state
            .routes
            .get(scope)
            .and_then(|route| self.queues.get(&route.mount))
        else {
            return Ok(());
        };
        // The queue closes each session below a directory, and each one is
        // below `/`.
        let below = match scope {
            Scope::Global => PathBuf::from("/"),
            Scope::Workspace(path) => path.clone(),
        };
        queue
            .close(below)
            .await
            .map_err(|error| format!("could not stop the sessions of {scope}: {error}"))
    }

    /// Write `next` to `daemon.state`, then keep it. When the write fails, the
    /// state in memory stays the one on disk.
    fn commit(&mut self, next: DaemonState) -> Result<(), String> {
        if next != self.state {
            next.save(&self.home)?;
            self.state = next;
            self.published_routes
                .send_replace(Arc::new(self.state.routes.clone()));
        }
        Ok(())
    }

    /// Send `turn` to the queue actor of mount `name`. A folder that an
    /// earlier daemon served takes it too, so no turn is lost while its mount
    /// waits for a `create`. The registry does not wait for the write: the
    /// actor's answer goes to `reply`. A mount with no writer takes each turn
    /// too, for its read tracker. For a ready mount with extraction, a tool
    /// end of Claude Code or Codex, a turn end of Kiro, and an ingest also get
    /// the request when a note is due. Kiro drops the output of a tool-end
    /// hook.
    fn queue(&mut self, name: &str, turn: Turn, reply: Reply<Queued>) {
        let config = match self.config_of(name) {
            Ok(Some(config)) => config,
            // A mount that waits for `bind` takes no turn.
            Ok(_) => {
                let _ = reply.send(Ok(Queued {
                    queued: false,
                    request: None,
                }));
                return;
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        // Before the scope of the hook, so that a tool end of a mount that
        // asks for no note costs no file system call.
        let notes = config.extracts() && self.serves(name);
        if matches!(
            turn,
            Turn::Capture {
                event: CaptureEvent::ToolEnd,
                ..
            }
        ) && !notes
        {
            let _ = reply.send(Ok(Queued {
                queued: false,
                request: None,
            }));
            return;
        }
        let (since, cwd) = match &turn {
            Turn::Capture { payload, .. } => self.hook_scope(name, payload),
            Turn::Ingest(_) => (None, None),
        };
        // With no writer, a captured turn feeds only the mount's readers, and
        // the next scan of the queue reads its transcript again. So a failed
        // write is logged and not given to the hook, which would show it on
        // each turn. An ingest has no transcript to read again.
        let reports_failure = matches!(turn, Turn::Ingest(_))
            || config.writers(WriteBack::Trajectory).next().is_some();
        let queue = self.queue_of(name, &config);
        let written: Pin<Box<dyn Future<Output = stash_sync::Result<Option<Request>>> + Send>> =
            match turn {
                Turn::Capture {
                    harness,
                    payload,
                    event: CaptureEvent::TurnEnd,
                } => Box::pin(queue.handle_hook(
                    harness,
                    payload,
                    since,
                    cwd,
                    notes && harness == Harness::Kiro,
                )),
                Turn::Capture {
                    harness,
                    payload,
                    event: CaptureEvent::ToolEnd,
                } => Box::pin(queue.handle_tool_end(harness, payload, since)),
                Turn::Ingest(batch) => Box::pin(queue.handle_ingest(batch, notes)),
            };
        let name = name.to_owned();
        tokio::spawn(async move {
            let written = match written.await {
                Ok(request) => Ok(Queued {
                    queued: true,
                    request: request.map(|request| request.text()),
                }),
                Err(error) if !reports_failure => {
                    tracing::warn!("mount {name:?} could not capture a turn: {error}");
                    Ok(Queued {
                        queued: true,
                        request: None,
                    })
                }
                Err(error) => Err(format!("could not queue the turn: {error}")),
            };
            let _ = reply.send(written);
        });
    }

    /// Writes `state.json` in the actor, as `commit` writes `daemon.state`.
    fn usage_schedule(&mut self, step: ScheduleStep) -> Result<Option<Check>, String> {
        let decided = self.usage.schedule(|record| {
            usage_ping::decide(record, step.now, step.ready, step.mine, step.quiet_until)
        });
        let decided =
            decided.map(|check| check.map(|check| check.with_facts(|| self.usage_facts())));
        decided.transpose().map_err(|error| {
            let error = format!(
                "could not write {}: {error}",
                self.home.usage_analytics_state().display()
            );
            tracing::warn!("usage analytics: {error}");
            error
        })
    }

    /// A name that a newer CLI sends counts nothing.
    fn integration_activity(&mut self, name: &str, integration: Integration) {
        if integration == Integration::Unknown || !self.serves(name) {
            return;
        }
        if let Err(error) = self.usage.integration_activity(integration) {
            tracing::debug!(
                "usage analytics: could not record a {integration:?} activity: {error}"
            );
        }
    }

    /// What a ping counts: the harnesses of each route, and the kind of each
    /// source of each mount whose config is ready.
    fn usage_facts(&self) -> Facts {
        let kinds = self
            .entries
            .values()
            .filter_map(|entry| entry.config.as_ref())
            .flat_map(|config| config.sources.iter().map(|source| source.config.kind()))
            .collect();
        let harnesses = self
            .state
            .routes
            .iter()
            .flat_map(|(_, route)| route.harnesses.clone())
            .collect();
        Facts {
            harnesses,
            kinds,
            ..Facts::default()
        }
    }

    /// Whether mount `name` is ready. Only a ready mount takes the note that
    /// a request asks for (`note_save`).
    fn serves(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|entry| matches!(entry.mount_handle.phase(), Phase::Ready { .. }))
    }

    /// The config of mount `name`, also of a folder that an earlier daemon
    /// served and that waits for its `create`. `None` while the config waits
    /// for `bind`, or when its restore failed.
    fn config_of(&self, name: &str) -> Result<Option<MountConfig>, String> {
        match self.entries.get(name) {
            Some(entry) => Ok(entry.config.clone()),
            None => match configuration::resolve_named(&self.home, name) {
                Ok(Some(Resolution::Ready(config))) => Ok(Some(*config)),
                Ok(Some(Resolution::Pending { .. })) => Ok(None),
                Ok(None) => Err(format!(
                    "mount {name:?} does not exist; run `stash create {name}` first"
                )),
                Err(error) => Err(error.to_string()),
            },
        }
    }

    /// The attach time of the route of mount `name` that holds the `cwd` of a
    /// hook `payload`, and that `cwd`. The `cwd` is canonical, because routes
    /// are keyed by canonical path.
    fn hook_scope(
        &self,
        name: &str,
        payload: &serde_json::Value,
    ) -> (Option<f64>, Option<PathBuf>) {
        let cwd = payload
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(|cwd| canonical(Path::new(cwd)));
        let since = cwd
            .as_deref()
            .and_then(|cwd| self.state.routes.attached_since(name, cwd))
            .map(|seconds| seconds as f64);
        (since, cwd)
    }

    /// Give a saved note to the queue actor of mount `name`. With a source
    /// that takes notes, it appends `note` to the log of `session`, or with no
    /// session to the log that the ID of its store names, which no harness
    /// session has. With extraction, it starts the note count of `session`
    /// again. The registry does not wait for the write.
    fn note_saved(
        &mut self,
        name: &str,
        session: Option<SessionId>,
        note: Option<NoteCopy>,
        reply: Reply<()>,
    ) {
        let config = match self.config_of(name) {
            Ok(Some(config)) => config,
            Ok(None) => {
                let _ = reply.send(Ok(()));
                return;
            }
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let note = note.filter(|_| config.writers(WriteBack::Notes).next().is_some());
        let count = config.extracts() && session.is_some();
        if note.is_none() && !count {
            let _ = reply.send(Ok(()));
            return;
        }
        let store = note
            .as_ref()
            .map(|note| note.store.clone())
            .unwrap_or_default();
        let stream = match session.map_or_else(|| SessionId::try_from(store), Ok) {
            Ok(stream) => stream,
            Err(error) => {
                let _ = reply.send(Err(format!("the store ID names no log: {error}")));
                return;
            }
        };
        let saved = self.queue_of(name, &config).note_saved(stream, note, count);
        tokio::spawn(async move {
            let _ = reply.send(saved.await.map_err(|error| error.to_string()));
        });
    }

    /// The queue actor of mount `name`, started on first use.
    fn queue_of(&mut self, name: &str, config: &MountConfig) -> &QueueHandle {
        self.queues.entry(name.to_owned()).or_insert_with(|| {
            QueueHandle::start_actor(
                Queue::new(self.home.mount_dir(name)).with_extraction(config.extracts()),
                configuration::consumer_ids(config),
                Arc::new(SystemClock),
                SyncOptions::default(),
                self.stop.child_token(),
            )
        })
    }

    /// Update mount `name` to the config template `new`, which `stash update`
    /// planned from `base`. The actor of the mount stops, and its calls in
    /// flight get `STOP_GRACE`. Then the queue actor answers each turn that it
    /// has and ends, the files and writers change on disk, `config.toml` is
    /// saved, and the mount starts from its stored config. Only this mount
    /// stops, but each other request waits for the update.
    async fn update(&mut self, name: &str, new: &str, base: &str) -> Result<(), String> {
        // A delete that committed `removing` and could not finish keeps its
        // entry, but the mount no longer exists.
        let recorded = (self.state.mounts.get(name)).is_some_and(|record| !record.removing);
        let entry = (self.entries.get(name))
            .filter(|_| recorded)
            .ok_or_else(|| format!("mount {name:?} does not exist"))?;
        if matches!(entry.mount_handle.phase(), Phase::Starting) {
            return Err(format!(
                "mount {name:?} is starting; run `stash update` again when `stash status {name}` \
                 shows it ready"
            ));
        }
        let stored = configuration::read_named(&self.home, name)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("mount {name:?} has no config"))?;
        let bindings =
            configuration::load_bindings(&self.home, name).map_err(|error| error.to_string())?;
        let now = configuration::update_base(&self.home, name, &stored, &bindings)
            .map_err(|error| error.to_string())?;
        if now != base {
            return Err(format!(
                "the config of mount {name:?} changed since `stash update` read it; run \
                 `stash update` again"
            ));
        }
        let overrides = CliOverrides {
            mount_point: runtime::mount_point(&self.home, name)
                .map_err(|error| error.to_string())?,
        };
        let plan = stash_config::update_plan(&stored, new, &bindings, &overrides)
            .map_err(|refusal| refusal.to_string())?;

        let Some(entry) = self.entries.remove(name) else {
            return Err(format!("mount {name:?} does not exist"));
        };
        let mount_point = entry.mount_handle.mount_point.clone();
        // A status during the update shows the mount as starting.
        let (placeholder, idle) =
            mount::spawn_updating(mount_point.clone(), format!("mount {name:?} is updating"));
        self.entries.insert(
            name.to_owned(),
            Entry {
                mount_handle: placeholder,
                fingerprint: entry.fingerprint,
                config: None,
                task: idle,
            },
        );
        self.publish();
        // A send fails only when the actor has already ended.
        let _ = entry
            .mount_handle
            .mailbox
            .send(MountCmd::StopAfterGrace)
            .await;
        join(name, entry.task).await;
        if let Some(queue) = self.queues.remove(name) {
            queue.finish().await;
        }
        let applied = update::apply(
            &self.home,
            name,
            &mount_point,
            &stored,
            &bindings,
            new,
            &plan,
        )
        .await;
        if let Err(error) = &applied {
            tracing::error!("mount {name:?}: {error}");
        }
        // The stored config starts, which is the old one when the apply
        // stopped before its save. The placeholder stops only after the new
        // actor is published, so a status never reads a stopped handle.
        let placeholder = self.entries.remove(name);
        let started = self.start_stored(name, mount_point).await;
        self.publish();
        // The placeholder holds no files, so it ends at once.
        if let Some(placeholder) = placeholder {
            let _ = placeholder.mount_handle.mailbox.send(MountCmd::Stop).await;
            join(name, placeholder.task).await;
        }
        applied.and(started)
    }

    async fn create(&mut self, name: &str, text: &str) -> Result<CreateResult, String> {
        configuration::validate_name(name).map_err(|error| error.to_string())?;
        let fingerprint = configuration::fingerprint(&self.home, name, text)
            .map_err(|error| error.to_string())?;

        // Validate the existing mount with the same name must have the same configuration
        if let Some(entry) = self.entries.get(name) {
            if entry.fingerprint != fingerprint {
                return Err(DIFFERENT_CONFIGURATION.to_string());
            }
            return match entry.mount_handle.phase() {
                Phase::Pending(_) => Ok(CreateResult::PendingConfigResolution),
                Phase::Ready { .. } => Ok(CreateResult::ExistingReady),
                Phase::Starting => Ok(CreateResult::InitializationInProgress),
                Phase::Failed(reason) => Err(format!(
                    "mount {name:?} failed: {reason}; delete it, then create it again"
                )),
            };
        }

        let stored =
            configuration::read_named(&self.home, name).map_err(|error| error.to_string())?;
        // The folder of a mount that an earlier daemon ran, or that a delete
        // kept, is served again, with its files, its values, and its queue.
        let bindings = match &stored {
            Some(stored) => {
                let kept = configuration::fingerprint(&self.home, name, stored)
                    .map_err(|error| error.to_string())?;
                if kept != fingerprint {
                    return Err(format!(
                        "mount {name:?} has data from another configuration; run \
                         `stash delete {name} --remove-data` to remove it, or choose another \
                         name"
                    ));
                }
                configuration::load_bindings(&self.home, name).map_err(|error| error.to_string())?
            }
            None => Bindings::new(),
        };
        let resolution = configuration::resolve(&self.home, name, text, &bindings)
            .map_err(|error| error.to_string())?;

        // Validate the mount point is not served
        let mount_point = match &resolution {
            Resolution::Ready(config) => config.mount_point.clone(),
            Resolution::Pending { mount_point, .. } => mount_point.clone(),
        };
        if let Some(other) = self.claimant(&mount_point) {
            return Err(format!(
                "{} is already served by mount {other:?}",
                mount_point.display()
            ));
        }
        // A restore does not refuse a nested mount point that `daemon.state`
        // records, so it drops no mount that it served.
        if !self.state.mounts.contains_key(name)
            && let Some(why) = self.nested(&mount_point)
        {
            return Err(why);
        }

        let created = match stored {
            // The check above made sure that the kept config is this one.
            Some(_) => CreateResult::RecoveryStarted,
            // A delete stopped part of the way. The owner decides what the
            // folder holds.
            None if self.home.mount_dir(name).exists() => {
                return Err(format!(
                    "{} has no config; remove it to create mount {name:?}",
                    self.home.mount_dir(name).display()
                ));
            }
            None => {
                configuration::save(&self.home, name, text).map_err(|error| error.to_string())?;
                CreateResult::Created
            }
        };
        let mut next = self.state.clone();
        next.mounts.insert(
            name.to_owned(),
            MountRecord {
                mount_point,
                removing: false,
            },
        );
        self.commit(next)?;
        self.start_mount_actor(name, fingerprint, resolution);
        self.publish();
        Ok(created)
    }

    /// Bind `values` to the template variables of mount `name`, and start the
    /// mount when the last one has a value. Until the mount starts, a new value
    /// replaces the old one; then each value is fixed. The bindings are on disk
    /// before the mount starts.
    async fn bind(&mut self, name: &str, values: Bindings) -> Result<Vec<String>, String> {
        let Some(entry) = self.entries.get(name) else {
            return Err(format!(
                "mount {name:?} does not exist; run `stash create {name}` first"
            ));
        };
        let (fingerprint, pending) = (entry.fingerprint.clone(), entry.config.is_none());
        let text = configuration::read_named(&self.home, name)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("mount {name:?} has no config"))?;
        let variables = configuration::binding_variables(&self.home, name, &text)
            .map_err(|error| error.to_string())?;
        let mut bindings =
            configuration::load_bindings(&self.home, name).map_err(|error| error.to_string())?;
        let mut changed = false;
        for (variable, value) in values {
            if !variables.contains(&variable) {
                return Err(format!(
                    "the config of mount {name:?} has no variable {variable:?}"
                ));
            }
            stash_config::template::validate_value(&variable, &value)
                .map_err(|error| error.to_string())?;
            match bindings.get(&variable) {
                Some(old) if *old == value => {}
                Some(old) if !pending => {
                    return Err(format!(
                        "{variable} of mount {name:?} is bound to {old:?}; a value is fixed \
                         once the mount starts, so delete the mount and create it again to \
                         change it"
                    ));
                }
                _ => {
                    bindings.insert(variable, value);
                    changed = true;
                }
            }
        }
        let resolution = configuration::resolve(&self.home, name, &text, &bindings)
            .map_err(|error| error.to_string())?;
        let unbound = match &resolution {
            Resolution::Pending { unbound, .. } => unbound.clone(),
            Resolution::Ready(_) => Vec::new(),
        };
        if !changed {
            return Ok(unbound);
        }
        configuration::save_bindings(&self.home, name, &bindings)
            .map_err(|error| error.to_string())?;
        if pending && let Some(entry) = self.entries.remove(name) {
            // The pending actor holds no files, so it ends at once.
            let _ = entry.mount_handle.mailbox.send(MountCmd::Stop).await;
            let _ = entry.task.await;
            self.start_mount_actor(name, fingerprint, resolution);
            self.publish();
        }
        Ok(unbound)
    }

    async fn delete(&mut self, name: &str, data: DeleteData) -> Result<DeleteResult, String> {
        match data {
            DeleteData::Keep => self.forget(name).await,
            DeleteData::Remove(force) => self.remove(name, force).await,
        }
    }

    /// Stop mount `name`, forget it and its routes, and keep its data: its
    /// files in the mount point, and its folder with its config and its unsent
    /// writes. A `create` with the same config serves the mount again.
    async fn forget(&mut self, name: &str) -> Result<DeleteResult, String> {
        if !self.entries.contains_key(name) {
            return Err(format!("mount {name:?} does not exist"));
        }
        let attached = attached_in(&self.state.routes, name);
        let mut next = self.state.clone();
        next.mounts.remove(name);
        next.routes.forget(name);
        self.commit(next)?;
        self.stop_mount(name).await;
        Ok(DeleteResult::Deleted(attached))
    }

    /// Remove mount `name` and its data, also the data that a delete kept.
    /// `force` names the unsent writes that the removal may discard.
    async fn remove(&mut self, name: &str, force: Force) -> Result<DeleteResult, String> {
        let (mount_point, writers) = self.target(name)?;
        let outer = canonical(&mount_point);
        if let Some(inner) = self.entries.iter().find_map(|(other, entry)| {
            (other != name && canonical(&entry.mount_handle.mount_point).starts_with(&outer))
                .then_some(other)
        }) {
            return Err(format!(
                "mount {inner:?} is inside the mount_point of mount {name:?}, so a removal of \
                 its data would remove the files of {inner:?}; delete or move mount {inner:?} \
                 first"
            ));
        }
        let queue = Queue::new(self.home.mount_dir(name));
        let unsent = unsent_writes(queue, writers, name).await?;
        let refused = match force {
            Force::All => false,
            Force::Failed => unsent.queued > 0,
            Force::No => unsent.queued + unsent.terminal > 0,
        };
        if refused {
            return Ok(DeleteResult::Refused(unsent));
        }
        // From this commit on, a daemon that stops finishes the removal at its
        // next start.
        let mut next = self.state.clone();
        let record = MountRecord {
            mount_point: mount_point.clone(),
            removing: true,
        };
        next.mounts.insert(name.to_owned(), record);
        self.commit(next)?;
        let attached = attached_in(&self.state.routes, name);
        self.stop_mount(name).await;
        self.finish_delete(name, &mount_point).await?;
        Ok(DeleteResult::Deleted(attached))
    }

    /// The mount point and the writers of mount `name`: those of its entry, or
    /// those of the config that a delete kept. The writers are `None`, because
    /// they are not known, while the config waits for `bind` or when its
    /// restore failed.
    fn target(&self, name: &str) -> Result<(PathBuf, Option<Vec<String>>), String> {
        if let Some(entry) = self.entries.get(name) {
            let writers = entry.config.as_ref().map(configuration::writer_names);
            return Ok((entry.mount_handle.mount_point.clone(), writers));
        }
        let resolution = configuration::resolve_named(&self.home, name)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("mount {name:?} does not exist"))?;
        Ok(match resolution {
            Resolution::Ready(config) => (
                config.mount_point.clone(),
                Some(configuration::writer_names(&config)),
            ),
            Resolution::Pending { mount_point, .. } => (mount_point, None),
        })
    }

    /// Stop the actor and the queue actor of mount `name`, when it has them.
    /// Its files stay.
    async fn stop_mount(&mut self, name: &str) {
        if let Some(entry) = self.entries.remove(name) {
            self.publish();
            // A send fails only when the actor has already ended, and the join
            // reports how it ended.
            let _ = entry.mount_handle.mailbox.send(MountCmd::Stop).await;
            join(name, entry.task).await;
        }
        if let Some(queue) = self.queues.remove(name) {
            queue.stop().await;
        }
    }

    /// Remove the mount point of mount `name` with each file in it, and its
    /// folder, then forget the mount and its routes. A step that an earlier
    /// try did has nothing to remove, so the next daemon can run it again
    /// after a stop part of the way.
    async fn finish_delete(&mut self, name: &str, mount_point: &Path) -> Result<(), String> {
        let dir = stash_core::MountDir {
            root: mount_point.to_path_buf(),
            manifest: self.home.mount_projection_file(name),
        };
        let owner = name.to_owned();
        tokio::task::spawn_blocking(move || stash_core::remove(&dir, &owner))
            .await
            .map_err(|error| format!("the removal of the files failed: {error}"))??;
        remove_folder(&self.home, name).await?;
        let mut next = self.state.clone();
        next.mounts.remove(name);
        next.routes.forget(name);
        self.commit(next)
    }

    fn start_mount_actor(&mut self, name: &str, fingerprint: String, resolution: Resolution) {
        let (mount_handle, config, task) = match resolution {
            Resolution::Pending {
                mount_point,
                unbound,
            } => {
                let (mount_handle, task) = mount::spawn_pending(name, mount_point, unbound);
                (mount_handle, None, task)
            }
            Resolution::Ready(config) => {
                if let Err(error) = self.home.prepare_mount_search_log_dir(name) {
                    tracing::warn!(
                        "the search log of mount {name:?} could not be prepared in {}: {error}",
                        self.home.mount_search_log_dir(name).display()
                    );
                }
                // Each note file of the local store is the note, in `local/` of
                // the mount point, which `delete --remove-data` removes.
                let local = config
                    .mount_point
                    .join(crate::sources::local_root().to_string());
                let id_file = self.home.mount_store_id_file(name);
                let config = Box::new(crate::sources::with_local_dir(*config, &local, &id_file));
                let handle = self.queue_of(name, &config);
                let writes = Writes {
                    queue: handle.queue(),
                    appends: handle.appends(),
                };
                let (mount_handle, task) = mount::spawn_actor(
                    name.to_owned(),
                    (*config).clone(),
                    self.home.mount_projection_file(name),
                    writes,
                    self.start_sources,
                    self.stop.child_token(),
                    MountTelemetry::new(
                        self.recorders.clone(),
                        telemetry::destinations(&self.home, name, &config),
                    )
                    .with_traces(telemetry::traces(&config)),
                );
                (mount_handle, Some(*config), task)
            }
        };
        self.entries.insert(
            name.to_owned(),
            Entry {
                mount_handle,
                fingerprint,
                config,
                task,
            },
        );
    }

    fn publish(&self) {
        let mounts = self
            .entries
            .iter()
            .map(|(name, entry)| (name.clone(), entry.mount_handle.clone()))
            .collect();
        self.published.send_replace(Arc::new(mounts));
    }

    fn claimant(&self, mount_point: &Path) -> Option<&str> {
        let wanted = canonical(mount_point);
        self.entries
            .iter()
            .find(|(_, entry)| canonical(&entry.mount_handle.mount_point) == wanted)
            .map(|(name, _)| name.as_str())
    }

    /// Why a new mount cannot serve `mount_point`: the mount point of a mount
    /// is inside it or holds it, so a delete of one of the two could remove
    /// the files of the other.
    fn nested(&self, mount_point: &Path) -> Option<String> {
        let wanted = canonical(mount_point);
        self.entries.iter().find_map(|(name, entry)| {
            let theirs = canonical(&entry.mount_handle.mount_point);
            let how = if theirs == wanted {
                return None;
            } else if wanted.starts_with(&theirs) {
                "is inside"
            } else if theirs.starts_with(&wanted) {
                "contains"
            } else {
                return None;
            };
            Some(format!(
                "{} {how} the mount_point of mount {name:?}; choose a mount_point that is \
                 not inside or around the mount_point of another mount",
                mount_point.display()
            ))
        })
    }
}

/// Wait for the actor of mount `name` to end, and log a failure.
async fn join(name: &str, task: JoinHandle<()>) {
    if let Err(error) = task.await {
        tracing::error!("the actor of mount {name:?} failed: {error}");
    }
}

fn canonical(path: &Path) -> PathBuf {
    paths::canonical(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn unsent_writes(
    queue: Queue,
    writers: Option<Vec<String>>,
    name: &str,
) -> Result<UnsentWrites, String> {
    tokio::task::spawn_blocking(move || UnsentWrites::count(&queue, writers.as_deref()))
        .await
        .map_err(|error| format!("the count of the unsent writes failed: {error}"))?
        .map_err(|error| format!("could not count the unsent writes of mount {name:?}: {error}"))
}

/// Remove the folder of mount `name`. Its queue actor has stopped, so
/// no turn lands in it during the removal.
async fn remove_folder(home: &StashHome, name: &str) -> Result<(), String> {
    let (home, owned) = (home.clone(), name.to_owned());
    tokio::task::spawn_blocking(move || -> io::Result<()> {
        match std::fs::remove_dir_all(home.mount_dir(&owned)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        }
    })
    .await
    .map_err(|error| format!("the removal of the folder failed: {error}"))?
    .map_err(|error| format!("could not remove the folder of mount {name:?}: {error}"))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use tracing::Instrument;

    use crate::sources::{Sources, Started};
    use stash_backend::HydrationPlan;
    use stash_backend::testing::FakeSource;
    use stash_config::MountConfig;
    use stash_core::SourceSpec;

    use super::*;
    use crate::test_config::MEMORY_ARN;

    const TAKEN: Queued = Queued {
        queued: true,
        request: None,
    };
    const SKIPPED: Queued = Queued {
        queued: false,
        request: None,
    };

    /// The root of the one memory source that each test config declares.
    const SOURCE_ROOT: &str = "agentcore-memory/memory";

    /// Each test source, by the mount point of its mount and its name.
    static STARTED: std::sync::Mutex<BTreeMap<(PathBuf, String), Arc<FakeSource>>> =
        std::sync::Mutex::new(BTreeMap::new());

    /// What the service says when it refuses the listing of a [`Refused`]
    /// source. It is longer than the cut of the `SessionStart` digest.
    const REFUSAL: &str = "AccessDeniedException: User: \
        arn:aws:sts::123456789012:assumed-role/reader/s is not authorized to perform: \
        bedrock-agentcore:ListMemoryRecords on resource: \
        arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mymem-abcdefghij because no \
        identity-based policy allows the bedrock-agentcore:ListMemoryRecords action";

    /// A source that can search, whose listing the service refuses with
    /// [`REFUSAL`].
    struct Refused;

    #[async_trait::async_trait]
    impl stash_backend::AnySource for Refused {
        fn can(&self, capability: stash_backend::Capability) -> bool {
            use stash_backend::Capability;
            matches!(capability, Capability::List | Capability::Search)
        }

        async fn list(
            &self,
            _request: &stash_backend::ListRequest,
        ) -> stash_backend::Result<stash_backend::Page<stash_backend::BackendEntry>> {
            Err(stash_backend::BackendError::access_denied().with_code(REFUSAL))
        }
    }

    /// A source whose listing never answers.
    struct Silent;

    #[async_trait::async_trait]
    impl stash_backend::AnySource for Silent {
        fn can(&self, capability: stash_backend::Capability) -> bool {
            capability == stash_backend::Capability::List
        }

        async fn list(
            &self,
            _request: &stash_backend::ListRequest,
        ) -> stash_backend::Result<stash_backend::Page<stash_backend::BackendEntry>> {
            std::future::pending().await
        }
    }

    /// One test source for each source of the config, each holding `note.md`.
    /// A source named `down` does not start, and a source whose name starts
    /// with `refused` is [`Refused`]. A mount point with a `fail` file next to it fails its
    /// start.
    fn fake_sources(config: MountConfig) -> mount::SourcesFuture {
        Box::pin(async move {
            if config.mount_point.with_extension("fail").exists() {
                return Err("the test fails this build".to_string());
            }
            let mut sources = Sources::default();
            for entry in &config.sources {
                let kind = entry.config.kind();
                if entry.name.as_str() == "down" {
                    let reason = "the test stops it".to_string();
                    sources.record(entry.name.clone(), kind, Err(reason));
                    continue;
                }
                if entry.name.as_str().starts_with("refused") {
                    let root = crate::sources::root(kind, &entry.name);
                    let started = Started {
                        name: entry.name.clone(),
                        description: String::new(),
                        kind,
                        spec: SourceSpec::new(root, Arc::new(Refused), HydrationPlan::list_all()),
                        files: Vec::new(),
                    };
                    sources.record(entry.name.clone(), kind, Ok(started));
                    continue;
                }
                let mut source = FakeSource::at_root(crate::sources::root(kind, &entry.name))
                    .with_file("note.md", "note", b"remembered");
                if entry.config.writes(stash_backend::WriteBack::Trajectory) {
                    source = source.writable();
                    if config.mount_point.with_extension("hang").exists() {
                        source = source.hanging_ingest();
                    }
                }
                if entry.config.writes(stash_backend::WriteBack::Notes) {
                    source = source.taking_notes();
                }
                let source = Arc::new(source);
                let key = (config.mount_point.clone(), entry.name.to_string());
                STARTED.lock().unwrap().insert(key, Arc::clone(&source));
                let started = Started {
                    name: entry.name.clone(),
                    description: String::new(),
                    kind,
                    spec: SourceSpec::new(source.root(), source, HydrationPlan::list_all()),
                    files: Vec::new(),
                };
                sources.record(entry.name.clone(), kind, Ok(started));
            }
            Ok(sources)
        })
    }

    /// A start that does not end: it waits in an operation, as a hydration does
    /// while a source answers, until a stop drops it.
    fn waiting_sources(_: MountConfig) -> mount::SourcesFuture {
        Box::pin(async {
            let span = stash_backend::operation_span("search");
            async {
                WAITING.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            .instrument(span)
            .await;
            Err("never".to_string())
        })
    }

    /// Set once `waiting_sources` is inside its span.
    static WAITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// The batches that source `name` of the mount at `mount_point` received.
    fn received(mount_point: &Path, name: &str) -> usize {
        let key = (mount_point.to_path_buf(), name.to_string());
        STARTED
            .lock()
            .unwrap()
            .get(&key)
            .map_or(0, |source| source.events().len())
    }

    /// How many sends source `name` of the mount at `mount_point` started.
    fn sends_started(mount_point: &Path, name: &str) -> u32 {
        let key = (mount_point.to_path_buf(), name.to_string());
        STARTED
            .lock()
            .unwrap()
            .get(&key)
            .map_or(0, |source| source.ingest_calls())
    }

    /// The config of mount `name` on the data root under `root`, with one
    /// memory source.
    fn config_at(root: &Path, name: &str) -> String {
        format!(
            "version = 1\nmount_point = {:?}\n\n[sources.memory]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n",
            root.join(format!("mnt-{name}")).display().to_string()
        )
    }

    struct TestDaemon {
        root: PathBuf,
        home: StashHome,
        /// What the metrics layer of a test reads. `watched` installs the layer.
        recorders: Recorders,
        registry: Registry,
        stop: CancellationToken,
        task: JoinHandle<()>,
    }

    impl TestDaemon {
        /// A daemon on a new data root.
        fn new(label: &str) -> TestDaemon {
            let root =
                std::env::temp_dir().join(format!("stash-registry-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            TestDaemon::on(root)
        }

        /// A daemon on a new data root whose mounts start their sources as
        /// the daemon does, so a config with no source has only the local
        /// store.
        fn with_local_store(label: &str) -> TestDaemon {
            TestDaemon::with_sources(label, mount::start_sources)
        }

        /// A daemon on the data root under `root`.
        fn on(root: PathBuf) -> TestDaemon {
            TestDaemon::start(root)
        }

        /// A daemon on a new data root whose mounts start their sources with `sources`.
        fn with_sources(label: &str, sources: StartSources) -> TestDaemon {
            let root =
                std::env::temp_dir().join(format!("stash-registry-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            TestDaemon::start_with(root, sources)
        }

        fn start(root: PathBuf) -> TestDaemon {
            TestDaemon::start_with(root, fake_sources)
        }

        fn start_with(root: PathBuf, sources: StartSources) -> TestDaemon {
            let home = StashHome::new(root.join("home")).unwrap();
            let stop = CancellationToken::new();
            let recorders = Recorders::default();
            let (registry, actor) = RegistryActor::new(
                home.clone(),
                DaemonState::load(&home).unwrap(),
                sources,
                recorders.clone(),
                Environment::default(),
                stop.clone(),
            );
            TestDaemon {
                root,
                home,
                recorders,
                registry,
                stop,
                task: tokio::spawn(actor.run()),
            }
        }

        fn mount_point(&self, name: &str) -> PathBuf {
            self.root.join(format!("mnt-{name}"))
        }

        fn mount_phase(&self, name: &str) -> Option<Phase> {
            self.registry.mounts().get(name).map(MountHandle::phase)
        }

        /// Install the metrics layer of the daemon on this thread. Every task of
        /// the test runs on it, because the runtime of the test is current-thread.
        fn watched(&self) -> tracing::subscriber::DefaultGuard {
            stash_telemetry::testing::subscribe(&self.recorders)
        }

        fn config(&self, name: &str) -> String {
            config_at(&self.root, name)
        }

        /// The config of mount `name`, whose source writes back.
        fn writable_config(&self, name: &str) -> String {
            format!(
                "{}write.trajectory.actor = \"actor-1\"\n",
                self.config(name)
            )
        }

        /// The config of mount `name` with no source and a Claude Code harness
        /// entry, which gets note requests when `extraction`.
        fn notes_config(&self, name: &str, extraction: bool) -> String {
            let extraction = if extraction {
                "extraction = { enabled = true }\n"
            } else {
                ""
            };
            format!(
                "version = 1\nmount_point = {:?}\nharnesses = [\"claude\"]\n{extraction}",
                self.mount_point(name).display().to_string()
            )
        }

        /// Where the one record of the test source of mount `name` lands.
        fn note(&self, name: &str) -> PathBuf {
            self.mount_point(name).join(SOURCE_ROOT).join("note.md")
        }

        async fn create(&self, name: &str) -> Result<CreateResult, String> {
            self.registry.create(name.into(), self.config(name)).await
        }

        /// The phase of mount `name` once its start ends, or `None` when the
        /// daemon has no such mount.
        async fn settled(&self, name: &str) -> Option<Phase> {
            let settle = async {
                loop {
                    match self.registry.mounts().get(name).map(MountHandle::phase) {
                        Some(Phase::Starting) => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        phase => return phase,
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), settle)
                .await
                .expect("the start of the mount ends")
        }

        /// The phase of mount `name` once the restore published it and its
        /// start ended.
        async fn restored(&self, name: &str) -> Option<Phase> {
            let published = async {
                while !self.registry.mounts().contains_key(name) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), published)
                .await
                .expect("the restore publishes the mount");
            self.settled(name).await
        }

        /// Stop the daemon, and give its data root for the next one.
        async fn stop(self) -> PathBuf {
            self.stop.cancel();
            self.task.await.unwrap();
            self.root
        }
    }

    #[tokio::test]
    async fn the_change_of_the_mounts_does_not_end_while_a_ready_mount_stays_ready() {
        let daemon = TestDaemon::new("mounts-change");
        daemon.create("team").await.unwrap();
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));

        let (_, changed) = daemon.registry.mounts_and_change();
        let ended = tokio::time::timeout(Duration::from_millis(300), changed).await;

        assert!(ended.is_err(), "the change ended with no change");
        daemon.stop().await;
    }

    /// Whether the `start/1` of a new data root names Strands. A data root
    /// sends one `start/1`, so each test asks once for each daemon.
    async fn start_names_strands(daemon: &TestDaemon) -> bool {
        let step = |now, mine| ScheduleStep {
            now,
            ready: true,
            mine,
            quiet_until: 0,
        };
        let now = 1_000_000;
        // The first check of a ready data root only sets when `start/1` goes.
        let first = daemon.registry.usage_schedule(step(now, None)).await;
        let first = first.unwrap().expect("analytics is on");
        let at = first.start_at_for_test().expect("the check set start_at");
        let due = daemon.registry.usage_schedule(step(at, Some(at))).await;
        let ping = due.unwrap().expect("analytics is on").ping_for_test();
        assert_eq!(ping["event"], "start/1");
        ping["context"]["harnesses_attached"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("strands"))
    }

    async fn ready_daemon(label: &str) -> TestDaemon {
        let daemon = TestDaemon::new(label);
        daemon.create("team").await.unwrap();
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        daemon
    }

    #[tokio::test]
    async fn a_strands_status_or_ingest_on_a_ready_mount_puts_strands_in_the_ping() {
        use crate::control::{Command, server::respond};
        let status = |name: &str, integration| Command::Status {
            selector: name.into(),
            integration,
        };
        let ingest = |integration| Command::Ingest {
            name: "team".into(),
            batch: ingest_batch("from an integration"),
            integration,
        };

        let not_ready = ready_daemon("strands-not-ready").await;
        let templated = format!(
            "{}description = \"${{team}}\"\n",
            not_ready.config("waiting")
        );
        not_ready
            .registry
            .create("waiting".into(), templated)
            .await
            .unwrap();
        for name in ["missing", "waiting"] {
            respond(
                status(name, Some(Integration::Strands)),
                &not_ready.registry,
            )
            .await;
        }
        assert!(
            !start_names_strands(&not_ready).await,
            "no such mount, and a mount that waits for bind"
        );

        let untagged = ready_daemon("strands-untagged").await;
        respond(status("team", None), &untagged.registry).await;
        respond(ingest(None), &untagged.registry).await;
        respond(
            status("team", Some(Integration::Unknown)),
            &untagged.registry,
        )
        .await;
        // A request that the registry answers comes after each activity.
        let _ = untagged
            .registry
            .usage_analytics(Environment::default(), None)
            .await;
        let written = std::fs::read_to_string(untagged.home.usage_analytics_state());
        assert!(
            !written
                .unwrap_or_default()
                .contains("integrations_since_ping"),
            "an integration that this daemon does not know is not written"
        );
        assert!(
            !start_names_strands(&untagged).await,
            "a request with no integration, or one that this daemon does not know"
        );

        let started = ready_daemon("strands-start").await;
        respond(
            status("team", Some(Integration::Strands)),
            &started.registry,
        )
        .await;
        assert!(start_names_strands(&started).await, "a session start");

        let batched = ready_daemon("strands-ingest").await;
        respond(ingest(Some(Integration::Strands)), &batched.registry).await;
        assert!(start_names_strands(&batched).await, "a batch");
    }

    /// Whether the heartbeat that is due at `now` names Strands.
    async fn heartbeat_names_strands(daemon: &TestDaemon, now: u64) -> bool {
        let step = ScheduleStep {
            now,
            ready: true,
            mine: None,
            quiet_until: 0,
        };
        let due = daemon.registry.usage_schedule(step).await;
        let ping = due.unwrap().expect("analytics is on").ping_for_test();
        assert_eq!(ping["event"], "heartbeat/1");
        ping["context"]["harnesses_attached"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("strands"))
    }

    #[tokio::test]
    async fn a_strands_activity_is_named_in_the_next_ping_only() {
        let daemon = ready_daemon("strands-once").await;
        let strands = || {
            daemon
                .registry
                .integration_active("team", Integration::Strands)
        };
        let day = 26 * 60 * 60;

        strands();
        assert!(start_names_strands(&daemon).await);
        assert!(
            !heartbeat_names_strands(&daemon, 1_000_000 + day).await,
            "no activity since the last ping"
        );

        strands();
        assert!(heartbeat_names_strands(&daemon, 1_000_000 + 2 * day).await);
        assert!(
            !heartbeat_names_strands(&daemon, 1_000_000 + 3 * day).await,
            "the heartbeat that named it cleared it"
        );
    }

    #[tokio::test]
    async fn status_carries_the_version_the_source_results_and_the_attached_workspaces() {
        use crate::control::{ControlResponse, SourceState};
        let daemon = TestDaemon::new("status-sources");
        let config = format!(
            "{}\n[sources.down]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n",
            daemon.config("team")
        );
        daemon.registry.create("team".into(), config).await.unwrap();
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        daemon
            .registry
            .set_workspace(at("/w"), Some(route("team", 7)))
            .await
            .unwrap();
        daemon.create("elsewhere").await.unwrap();
        daemon
            .registry
            .set_workspace(at("/other"), Some(route("elsewhere", 7)))
            .await
            .unwrap();

        let response = crate::control::server::status(&daemon.registry, "team".into()).await;
        let ControlResponse::Status { status } = response else {
            panic!("expected a status response, got {response:?}");
        };

        assert_eq!(
            status.daemon_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        let states: Vec<(&str, &SourceState)> = status
            .sources
            .iter()
            .map(|source| (source.name.as_str(), &source.state))
            .collect();
        assert_eq!(
            states,
            [
                ("memory", &SourceState::Ok),
                (
                    "down",
                    &SourceState::Failed {
                        reason: "the test stops it".to_string()
                    }
                ),
            ]
        );
        assert_eq!(
            status.attached,
            [AttachedWorkspace {
                scope: at("/w"),
                harnesses: vec![Harness::Claude],
            }],
            "only the workspaces of this mount"
        );
        daemon.stop().await;
    }

    #[tokio::test]
    async fn a_create_writes_the_config_and_the_files_of_the_mount() {
        let daemon = TestDaemon::new("create");

        assert_eq!(daemon.create("team").await, Ok(CreateResult::Created));

        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert!(daemon.home.mount_config_file("team").is_file());
        assert!(daemon.note("team").is_file());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_create_of_a_mount_that_exists_is_an_ensure_and_another_config_is_refused() {
        let daemon = TestDaemon::new("ensure");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;

        assert_eq!(daemon.create("team").await, Ok(CreateResult::ExistingReady));
        let other = daemon.config("team").replace("mnt-team", "mnt-other");
        let refused = daemon.registry.create("team".into(), other).await;

        assert_eq!(refused, Err(DIFFERENT_CONFIGURATION.to_string()));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_refusal_of_another_config_for_a_mount_names_stash_update() {
        let daemon = TestDaemon::new("ensure-update");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let other = daemon.config("team").replace("mnt-team", "mnt-other");

        let refused = daemon.registry.create("team".into(), other).await;

        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
        let error = refused.unwrap_err();
        assert!(
            error.ends_with("or change it with `stash update`"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn two_mounts_cannot_serve_one_directory() {
        let daemon = TestDaemon::new("claim");
        daemon.create("team").await.unwrap();

        let refused = daemon
            .registry
            .create("other".into(), daemon.config("team"))
            .await
            .unwrap_err();

        assert!(
            refused.contains("already served by mount \"team\""),
            "{refused}"
        );
        assert!(!daemon.home.mount_dir("other").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_point_that_is_a_file_is_refused_before_the_mount_exists() {
        let daemon = TestDaemon::new("file-mount-point");
        let file = daemon.mount_point("team");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(&file, b"a file").unwrap();

        let refused = daemon.create("team").await.unwrap_err();

        assert!(
            refused.contains(&format!("{} exists and is not a directory", file.display())),
            "{refused}"
        );
        assert!(!daemon.home.mount_dir("team").exists(), "no config is kept");
        assert!(daemon.registry.mounts().get("team").is_none());
        assert!(DaemonState::load(&daemon.home).unwrap().mounts.is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_whose_mount_point_became_a_file_is_deleted_with_its_data() {
        let daemon = TestDaemon::new("file-later");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let root = daemon.stop().await;
        let mount_point = root.join("mnt-team");
        std::fs::remove_dir_all(&mount_point).unwrap();
        std::fs::write(&mount_point, b"a file").unwrap();
        let daemon = TestDaemon::on(root);

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::All))
            .await;

        assert_eq!(deleted, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.home.mount_dir("team").exists(), "no config is kept");
        assert!(DaemonState::load(&daemon.home).unwrap().mounts.is_empty());
        assert!(mount_point.is_file(), "the file is not Stash's");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_point_inside_or_around_another_mount_is_refused_and_a_sibling_is_not() {
        let daemon = TestDaemon::new("nested");
        let area = daemon.root.join("area").display().to_string();
        let at = |name: &str, path: &str| {
            let own = daemon.mount_point(name).display().to_string();
            daemon.config(name).replace(&own, &format!("{area}/{path}"))
        };
        daemon
            .registry
            .create("team".into(), at("team", "team"))
            .await
            .unwrap();

        let inside = daemon
            .registry
            .create("inner".into(), at("inner", "team/sub"))
            .await
            .unwrap_err();
        let around = daemon
            .registry
            .create(
                "outer".into(),
                daemon
                    .config("outer")
                    .replace(&daemon.mount_point("outer").display().to_string(), &area),
            )
            .await
            .unwrap_err();
        let sibling = daemon
            .registry
            .create("sibling".into(), at("sibling", "team2"))
            .await;

        assert!(
            inside.contains("is inside the mount_point of mount \"team\""),
            "{inside}"
        );
        assert!(
            around.contains("contains the mount_point of mount \"team\""),
            "{around}"
        );
        assert!(!daemon.home.mount_dir("inner").exists());
        assert!(!daemon.home.mount_dir("outer").exists());
        assert_eq!(
            sibling,
            Ok(CreateResult::Created),
            "a name prefix is not a folder"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A daemon that restored mount `z` at `area/z`, and mount `b` inside it at
    /// `area/z/local/scratchpad/in`, as a daemon that did not refuse a nested
    /// mount point recorded them. Gives the mount point of `b`.
    async fn restored_nested_pair(label: &str) -> (TestDaemon, PathBuf) {
        let daemon = TestDaemon::new(label);
        let area = daemon.root.join("area");
        let inner = area.join("z/local/scratchpad/in");
        let at = |name: &str, path: &Path| {
            let own = daemon.mount_point(name).display().to_string();
            daemon
                .config(name)
                .replace(&own, &path.display().to_string())
        };
        let z = at("z", &area.join("z"));
        daemon.registry.create("z".into(), z.clone()).await.unwrap();
        let b = at("b", &area.join("b"));
        daemon.registry.create("b".into(), b).await.unwrap();
        daemon.settled("z").await;
        daemon.settled("b").await;
        let nested = at("b", &inner);
        let root = daemon.stop().await;
        let home = StashHome::new(root.join("home")).unwrap();
        configuration::save(&home, "b", &nested).unwrap();
        let mut state = DaemonState::load(&home).unwrap();
        state.mounts.get_mut("b").unwrap().mount_point = inner.clone();
        state.save(&home).unwrap();
        let daemon = TestDaemon::on(root);
        // A request waits for the restore, which runs first.
        let _ = daemon.registry.create("z".into(), z).await;
        (daemon, inner)
    }

    #[tokio::test]
    async fn a_nested_pair_that_daemon_state_records_is_restored_whole() {
        let (daemon, inner) = restored_nested_pair("nested-restore").await;

        let (z, b) = (daemon.settled("z").await, daemon.settled("b").await);

        assert!(matches!(z, Some(Phase::Ready { .. })), "z is restored");
        assert!(matches!(b, Some(Phase::Ready { .. })), "b is restored");
        assert!(inner.join(SOURCE_ROOT).join("note.md").is_file());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_data_of_a_mount_that_holds_another_mount_is_not_removed() {
        let (daemon, inner) = restored_nested_pair("nested-delete").await;
        daemon.settled("z").await;
        daemon.settled("b").await;

        let refused = daemon
            .registry
            .delete("z".into(), DeleteData::Remove(Force::No))
            .await
            .unwrap_err();

        assert!(
            refused.contains("mount \"b\" is inside the mount_point of mount \"z\""),
            "{refused}"
        );
        assert!(inner.join(SOURCE_ROOT).join("note.md").is_file());
        assert!(matches!(daemon.mount_phase("b"), Some(Phase::Ready { .. })));
        assert!(matches!(daemon.mount_phase("z"), Some(Phase::Ready { .. })));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The config of mount `name`, whose source writes back as the actor
    /// `${actorId}` with the description `${team}`.
    fn templated_config(daemon: &TestDaemon, name: &str) -> String {
        format!(
            "{}description = \"${{team}}\"\nwrite.trajectory.actor = \"${{actorId}}\"\n",
            daemon.config(name)
        )
    }

    fn values(pairs: &[(&str, &str)]) -> Bindings {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn a_create_of_a_templated_config_with_a_tilde_in_its_mount_point_is_refused_at_once() {
        let daemon = TestDaemon::new("template-tilde");
        let mount_point = daemon.mount_point("team").display().to_string();
        let templated =
            templated_config(&daemon, "team").replace(&mount_point, &format!("{mount_point}/~"));

        let refused = daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap_err();

        assert!(
            refused.contains("must be an absolute path with no ~ in it"),
            "{refused}"
        );
        assert!(daemon.registry.mounts().get("team").is_none());
        // The refused create writes nothing, so the root may not exist.
        let _ = std::fs::remove_dir_all(daemon.stop().await);
    }

    #[tokio::test]
    async fn a_templated_mount_waits_for_each_value_and_the_last_bind_serves_it() {
        let daemon = TestDaemon::new("template");
        let templated = templated_config(&daemon, "team");

        let created = daemon.registry.create("team".into(), templated).await;

        assert_eq!(created, Ok(CreateResult::Created));
        let Some(Phase::Pending(unbound)) = daemon.settled("team").await else {
            panic!("the mount does not wait for its values");
        };
        assert_eq!(unbound, ["actorId", "team"]);
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();
        let refused = mount.ask(|_| async { Ok(()) }).await.unwrap_err();
        assert!(refused.contains("--set actorId=VALUE"), "{refused}");
        assert_eq!(
            daemon
                .registry
                .queue("team".into(), turn(&daemon.root))
                .await,
            Ok(SKIPPED)
        );
        assert!(!daemon.mount_point("team").exists());

        let first = daemon
            .registry
            .bind("team".into(), values(&[("team", "a")]));
        assert_eq!(first.await, Ok(vec!["actorId".to_string()]));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["actorId"]
        ));

        let last = daemon
            .registry
            .bind("team".into(), values(&[("actorId", "alice")]));
        assert_eq!(last.await, Ok(Vec::new()));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert!(daemon.note("team").is_file());
        let saved = std::fs::read(daemon.home.mount_bindings_file("team")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Bindings>(&saved).unwrap(),
            values(&[("actorId", "alice"), ("team", "a")])
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_requires_only_the_variables_declared_by_its_config() {
        let daemon = TestDaemon::new("declared-bindings");
        let templated = templated_config(&daemon, "team");
        assert!(!templated.contains("sessionId"));

        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();

        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["actorId", "team"]
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_value_is_bound_once_and_a_bind_names_only_variables_of_the_config() {
        let daemon = TestDaemon::new("bind-once");
        let templated = templated_config(&daemon, "team");
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();
        let alice = values(&[("actorId", "alice"), ("team", "a")]);
        daemon
            .registry
            .bind("team".into(), alice.clone())
            .await
            .unwrap();
        let saved = std::fs::read(daemon.home.mount_bindings_file("team")).unwrap();

        let again = daemon.registry.bind("team".into(), alice).await;
        let other = daemon
            .registry
            .bind("team".into(), values(&[("actorId", "bob")]))
            .await;
        let unknown = daemon
            .registry
            .bind("team".into(), values(&[("region", "us-east-1")]))
            .await;

        assert_eq!(again, Ok(Vec::new()));
        assert!(other.unwrap_err().contains("is bound to \"alice\""));
        assert!(unknown.unwrap_err().contains("no variable \"region\""));
        assert_eq!(
            std::fs::read(daemon.home.mount_bindings_file("team")).unwrap(),
            saved
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_bind_with_an_empty_value_writes_nothing_and_the_mount_still_waits() {
        let daemon = TestDaemon::new("bind-empty");
        let templated = templated_config(&daemon, "team");
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();

        let refused = daemon
            .registry
            .bind("team".into(), values(&[("actorId", ""), ("team", "a")]))
            .await;

        assert!(refused.unwrap_err().contains("is empty"));
        assert!(!daemon.home.mount_bindings_file("team").exists());
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["actorId", "team"]
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_value_can_be_replaced_until_the_mount_starts() {
        let daemon = TestDaemon::new("bind-replace");
        let templated = templated_config(&daemon, "team");
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();
        let bind = |pairs: &[(&str, &str)]| daemon.registry.bind("team".into(), values(pairs));

        assert_eq!(bind(&[("actorId", "alice")]).await, Ok(vec!["team".into()]));
        assert_eq!(bind(&[("actorId", "bob")]).await, Ok(vec!["team".into()]));
        let saved = std::fs::read(daemon.home.mount_bindings_file("team")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Bindings>(&saved).unwrap(),
            values(&[("actorId", "bob")])
        );
        assert_eq!(bind(&[("team", "a")]).await, Ok(Vec::new()));
        let started = bind(&[("actorId", "carol")]).await.unwrap_err();
        assert!(started.contains("is bound to \"bob\""), "{started}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_bind_whose_config_does_not_parse_writes_no_value_and_the_mount_waits() {
        let daemon = TestDaemon::new("bind-invalid");
        let templated = daemon
            .config("team")
            .replace(&format!("{MEMORY_ARN:?}"), "\"${arn}\"");
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();

        let refused = daemon
            .registry
            .bind("team".into(), values(&[("arn", "not-an-arn")]))
            .await;

        assert!(refused.is_err(), "{refused:?}");
        assert!(!daemon.home.mount_bindings_file("team").exists());
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["arn"]
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_next_daemon_restores_a_bound_template_and_takes_the_same_template_again() {
        let daemon = TestDaemon::new("bind-restart");
        let templated = templated_config(&daemon, "team");
        daemon
            .registry
            .create("team".into(), templated.clone())
            .await
            .unwrap();
        let alice = values(&[("actorId", "alice")]);
        daemon.registry.bind("team".into(), alice).await.unwrap();
        let daemon = TestDaemon::on(daemon.stop().await);
        // Comments and the spelling of a string do not change the template.
        let spelled = format!("# the same template\n{}", templated.replace('"', "'"));

        let created = daemon.registry.create("team".into(), spelled).await;

        assert_eq!(created, Ok(CreateResult::PendingConfigResolution));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["team"]
        ));
        let other = templated.replace("${team}", "${group}");
        let refused = daemon.registry.create("team".into(), other).await;
        assert_eq!(refused, Err(DIFFERENT_CONFIGURATION.to_string()));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_removes_a_mount_that_waits_for_its_values() {
        let daemon = TestDaemon::new("delete-pending");
        let templated = templated_config(&daemon, "team");
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert_eq!(deleted, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.home.mount_dir("team").exists());
        assert!(daemon.registry.mounts().is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_compact_request_with_a_percent_and_an_age_is_refused_and_one_of_them_is_not() {
        use crate::control::{CompactRequest, ControlResponse};
        let daemon = TestDaemon::new("compact-both");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let request = |target_percent, older_than_secs| CompactRequest {
            name: "team".into(),
            target_percent,
            older_than_secs,
        };
        let compact = |request| crate::control::server::compact(&daemon.registry, request);

        let both = compact(request(Some(50.0), Some(60))).await;
        let percent = compact(request(Some(50.0), None)).await;
        // An age of 0 takes each record, which no percent of this budget does.
        let age = compact(request(None, Some(0))).await;

        daemon.stop().await;
        assert!(
            matches!(&both, ControlResponse::Err { message } if message.contains("not both")),
            "{both:?}"
        );
        assert!(
            matches!(&percent, ControlResponse::Compacted { compacted } if compacted.files == 0),
            "{percent:?}"
        );
        assert!(
            matches!(&age, ControlResponse::Compacted { compacted } if compacted.files >= 1),
            "{age:?}"
        );
    }

    #[tokio::test]
    async fn a_search_goes_to_the_actor_of_its_mount_and_its_hits_are_on_disk() {
        let daemon = TestDaemon::new("search");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();

        let results = mount
            .ask(|mount| async move {
                let paths = [format!("/{SOURCE_ROOT}")];
                crate::search::run_search(
                    &mount.sources,
                    &mount.files,
                    "remembered",
                    &paths,
                    NonZeroUsize::MIN,
                    &mount.dir,
                    None,
                )
                .await
                .map_err(|failed| failed.message)
            })
            .await
            .unwrap();

        let hit = &results.results[0].hits[0];
        assert!(Path::new(&hit.path).is_file(), "{hit:?}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_digest_of_the_control_server_counts_the_files_that_the_mount_holds() {
        let daemon = TestDaemon::new("digest");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();
        mount
            .ask(|mount| async move {
                let paths = [format!("/{SOURCE_ROOT}")];
                crate::search::run_search(
                    &mount.sources,
                    &mount.files,
                    "remembered",
                    &paths,
                    NonZeroUsize::MIN,
                    &mount.dir,
                    None,
                )
                .await
                .map_err(|failed| failed.message)
            })
            .await
            .unwrap();

        let digests =
            crate::control::server::mount_maps(&daemon.registry, Some("team".into())).await;

        let source = &digests[0].sources[0];
        assert!(source.records > 0, "{source:?}");
        assert!(!source.folders.is_empty(), "{source:?}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The config of mount `name`, with one more source, also named `name`,
    /// that is [`Refused`]. Its name keeps the log lines of each test apart.
    fn refused_config(daemon: &TestDaemon, name: &str) -> String {
        format!(
            "{}\n[sources.{name}]\nkind = \"agentcore-memory\"\narn = {MEMORY_ARN:?}\nauth = {{ sigv4 = {{}} }}\n",
            daemon.config(name)
        )
    }

    #[tokio::test]
    async fn a_failed_hydration_step_is_logged_while_another_source_still_hydrates() {
        let _watched = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let spec = |name: &str, source: Arc<dyn stash_backend::AnySource>| {
            let name = stash_path::PathSegment::new(name).unwrap();
            let root = crate::sources::root("agentcore-memory", &name);
            SourceSpec::new(root, source, HydrationPlan::list_all())
        };
        let specs = [
            spec("refused-now", Arc::new(Refused)),
            spec("silent", Arc::new(Silent)),
        ];
        let limits = stash_core::Limits {
            max_bytes: 1 << 20,
            refresh_interval: None,
            expiry_interval: None,
        };

        let hydrating =
            stash_core::hydrate(&specs, Vec::new(), Vec::new(), limits, Default::default());
        let hydrated = tokio::time::timeout(Duration::from_millis(100), hydrating).await;

        assert!(hydrated.is_err(), "the silent source holds the hydration");
        assert_eq!(
            stash_telemetry::testing::lines_with("agentcore-memory/refused-now:"),
            [format!(
                "WARN agentcore-memory/refused-now: hydration listing /* failed: access denied \
                 ({REFUSAL})"
            )]
        );
    }

    #[tokio::test]
    async fn a_hydration_failure_logs_the_whole_message_of_the_service_as_plain_text() {
        let daemon = TestDaemon::new("refused-log");
        let _watched = daemon.watched();
        let config = refused_config(&daemon, "refused-log");
        daemon
            .registry
            .create("refused-log".into(), config)
            .await
            .unwrap();
        daemon.settled("refused-log").await;

        assert_eq!(
            stash_telemetry::testing::lines_with("agentcore-memory/refused-log:"),
            [format!(
                "WARN agentcore-memory/refused-log: hydration listing /* failed: access denied \
                 ({REFUSAL})"
            )]
        );
        let debug: Vec<String> = stash_telemetry::testing::lines_with(REFUSAL)
            .into_iter()
            .filter(|line| line.contains("BackendError"))
            .collect();
        assert!(debug.is_empty(), "a line in Debug form: {debug:?}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_digest_cuts_a_long_hydration_failure_to_200_characters() {
        let daemon = TestDaemon::new("refused-digest");
        let config = refused_config(&daemon, "refused-digest");
        daemon
            .registry
            .create("refused-digest".into(), config)
            .await
            .unwrap();
        daemon.settled("refused-digest").await;

        let digests =
            crate::control::server::mount_maps(&daemon.registry, Some("refused-digest".into()))
                .await;

        let refused = digests[0]
            .sources
            .iter()
            .find(|source| source.root == "agentcore-memory/refused-digest")
            .expect("the digest names a source that can search");
        let cut: String = REFUSAL.chars().take(200).collect();
        assert_eq!(
            refused.failures,
            [format!("listing /* failed: access denied ({cut}…)")]
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_removes_the_files_the_folder_and_the_mount() {
        let daemon = TestDaemon::new("delete");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert_eq!(deleted, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.note("team").exists());
        assert!(!daemon.home.mount_dir("team").exists());
        assert!(daemon.registry.mounts().is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_keeps_the_notes_and_the_scratchpad_and_a_removal_of_the_data_empties_the_mount_point()
     {
        let daemon = TestDaemon::with_local_store("notes-delete");
        let config = daemon.notes_config("team", true);
        daemon
            .registry
            .create("team".into(), config.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let note = crate::control::server::note_save(
            &daemon.registry,
            "team".into(),
            "Build steps".into(),
            "## Key facts\n- a fact".into(),
            None,
        )
        .await
        .map(|(path, _)| PathBuf::from(path))
        .unwrap();
        let written = std::fs::read_to_string(&note).ok();
        let draft = daemon.mount_point("team").join("local/scratchpad/draft.md");
        std::fs::write(&draft, "mine").unwrap();

        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let served = std::fs::read_to_string(&note).ok();
        let kept = draft.is_file();
        let removed = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert!(written.is_some());
        assert_eq!(
            served, written,
            "a delete that keeps the data keeps the note"
        );
        assert!(kept, "a delete that keeps the data keeps the scratchpad");
        assert_eq!(removed, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.mount_point("team").exists());
        assert!(!daemon.home.mount_dir("team").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_create_after_a_delete_with_another_extraction_is_refused_and_the_same_config_serves_the_kept_notes()
     {
        let daemon = TestDaemon::with_local_store("notes-extraction");
        let off = daemon.notes_config("team", false);
        let on = daemon.notes_config("team", true);
        daemon
            .registry
            .create("team".into(), on.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let note = crate::control::server::note_save(
            &daemon.registry,
            "team".into(),
            "Build steps".into(),
            "## Key facts\n- a fact".into(),
            None,
        )
        .await
        .map(|(path, _)| PathBuf::from(path))
        .unwrap();
        let written = std::fs::read_to_string(&note).ok();
        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();

        let refused = daemon.registry.create("team".into(), off).await;
        let created = daemon.registry.create("team".into(), on.clone()).await;
        let phase = daemon.settled("team").await;
        let served = std::fs::read_to_string(&note).ok();
        let stored = configuration::read_named(&daemon.home, "team").unwrap();

        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("delete team --remove-data")),
            "a change of [extraction] is refused as any change: {refused:?}"
        );
        assert_eq!(created, Ok(CreateResult::RecoveryStarted));
        assert!(
            matches!(phase, Some(Phase::Ready { .. })),
            "the mount serves"
        );
        assert!(written.is_some());
        assert_eq!(served, written, "the kept note stays");
        assert_eq!(stored, Some(on), "the kept config stays");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_create_that_changes_only_extraction_of_a_live_mount_is_refused_as_any_change() {
        let daemon = TestDaemon::with_local_store("notes-live");
        let on = daemon.notes_config("team", true);
        let off = daemon.notes_config("team", false);
        daemon.registry.create("team".into(), off).await.unwrap();
        daemon.settled("team").await;

        let extraction = daemon.registry.create("team".into(), on).await;

        assert_eq!(extraction, Err(DIFFERENT_CONFIGURATION.to_string()));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_refuses_while_a_write_is_unsent_unless_it_is_forced() {
        let daemon = TestDaemon::new("unsent");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        daemon.settled("team").await;
        // In a mount that writes back, a hook whose transcript has text that no
        // read has taken is an unsent write. It is written by hand, so no queue
        // actor reads it.
        let transcript = daemon.root.join("s-1.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let session = daemon.home.mount_dir("team").join("streams/s-1");
        std::fs::create_dir_all(&session).unwrap();
        let source = serde_json::json!({
            "harness": "claude", "stream": "s-1", "transcript": transcript,
        });
        std::fs::write(session.join("transcript.json"), source.to_string()).unwrap();

        let refused = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;
        let Ok(DeleteResult::Refused(unsent)) = refused else {
            panic!("the delete was not refused: {refused:?}");
        };
        assert_eq!(unsent.queued, 1);
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert!(daemon.note("team").is_file());

        let forced = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::All))
            .await;
        assert_eq!(forced, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.home.mount_dir("team").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Write a hook's transcript for mount `name` by hand, as an unsent write
    /// that no queue actor reads.
    fn unsent_write(daemon: &TestDaemon, name: &str) -> PathBuf {
        let transcript = daemon.root.join("s-1.jsonl");
        std::fs::write(&transcript, b"{\"type\":\"user\"}\n").unwrap();
        let session = daemon.home.mount_dir(name).join("streams/s-1");
        std::fs::create_dir_all(&session).unwrap();
        let source = serde_json::json!({
            "harness": "claude", "stream": "s-1", "transcript": transcript,
        });
        std::fs::write(session.join("transcript.json"), source.to_string()).unwrap();
        session
    }

    #[tokio::test]
    async fn a_delete_that_keeps_the_data_leaves_the_files_and_the_folder_and_a_create_serves_them_again()
     {
        let daemon = TestDaemon::new("keep");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let session = unsent_write(&daemon, "team");

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await;

        assert_eq!(
            deleted,
            Ok(DeleteResult::Deleted(Vec::new())),
            "an unsent write does not refuse a delete that keeps it"
        );
        assert!(daemon.registry.mounts().is_empty());
        assert!(DaemonState::load(&daemon.home).unwrap().mounts.is_empty());
        assert!(daemon.note("team").is_file());
        assert!(session.join("transcript.json").is_file());
        assert_eq!(
            daemon.create("team").await,
            Ok(CreateResult::RecoveryStarted)
        );
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert!(daemon.note("team").is_file());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_removal_of_kept_data_refuses_its_unsent_writes_unless_forced_and_then_removes_it() {
        let daemon = TestDaemon::new("remove-kept");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        daemon.settled("team").await;
        unsent_write(&daemon, "team");
        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();

        let refused = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;
        assert!(
            matches!(&refused, Ok(DeleteResult::Refused(unsent)) if unsent.queued == 1),
            "{refused:?}"
        );
        assert!(daemon.note("team").is_file());

        let removed = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::All))
            .await;

        assert_eq!(removed, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.mount_point("team").exists());
        assert!(!daemon.home.mount_dir("team").exists());
        assert!(DaemonState::load(&daemon.home).unwrap().mounts.is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_removal_of_a_mount_that_failed_on_the_folder_of_kept_data_finishes() {
        let daemon = TestDaemon::new("taken");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();
        // `other` names the mount point that the kept data of `team` holds.
        daemon
            .registry
            .create("other".into(), daemon.config("team"))
            .await
            .unwrap();
        assert!(matches!(
            daemon.settled("other").await,
            Some(Phase::Failed(reason)) if reason.contains("delete team --remove-data")
        ));

        let removed = daemon
            .registry
            .delete("other".into(), DeleteData::Remove(Force::No))
            .await;

        assert_eq!(removed, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(DaemonState::load(&daemon.home).unwrap().mounts.is_empty());
        assert!(daemon.note("team").is_file(), "the kept data of team stays");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_with_no_writer_deletes_while_its_session_still_writes_its_transcript() {
        let daemon = TestDaemon::new("unsent-read-only");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        daemon
            .registry
            .queue("team".into(), turn(&daemon.root))
            .await
            .unwrap();
        let transcript = daemon.root.join("s-1.jsonl");
        let mut more = std::fs::read(&transcript).unwrap();
        more.extend_from_slice(b"{\"type\":\"user\"}\n");
        std::fs::write(&transcript, more).unwrap();

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert_eq!(
            deleted,
            Ok(DeleteResult::Deleted(Vec::new())),
            "no source sends the turn, so nothing is unsent"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_with_no_writer_refuses_a_delete_while_an_old_writer_has_a_group_in_terminal() {
        let daemon = TestDaemon::new("terminal-read-only");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let terminal = daemon.home.mount_dir("team").join("writers/old/terminal");
        std::fs::create_dir_all(&terminal).unwrap();
        std::fs::write(terminal.join("s-1-0-0.json"), b"{}").unwrap();

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert!(
            matches!(deleted, Ok(DeleteResult::Refused(ref unsent)) if unsent.terminal == 1),
            "the config no longer names the writer, but its refused group is unsent: {deleted:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_failed_mount_says_why_and_a_delete_removes_it() {
        let daemon = TestDaemon::new("failed");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(daemon.mount_point("team").with_extension("fail"), b"").unwrap();
        daemon.create("team").await.unwrap();

        let Some(Phase::Failed(reason)) = daemon.settled("team").await else {
            panic!("the mount did not fail");
        };
        assert!(reason.contains("the test fails this build"), "{reason}");
        let again = daemon.create("team").await.unwrap_err();
        assert!(again.contains("delete it, then create it again"), "{again}");

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;
        assert_eq!(deleted, Ok(DeleteResult::Deleted(Vec::new())));
        assert!(!daemon.home.mount_dir("team").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_whose_config_no_longer_parses_refuses_a_delete_while_its_records_wait() {
        let daemon = TestDaemon::new("unparsed");
        let config = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), config.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let root = daemon.stop().await;
        let home = StashHome::new(root.join("home")).unwrap();
        // A stored config that this Stash does not parse.
        std::fs::write(
            home.mount_config_file("team"),
            format!("{config}\n[local]\n"),
        )
        .unwrap();
        let queue = Queue::new(home.mount_dir("team"));
        let log = queue.log_dir(&stash_backend::SessionId::try_from("s-1").unwrap());
        std::fs::create_dir_all(&log).unwrap();
        for seq in 0..3 {
            std::fs::write(log.join(format!("{seq:020}.json")), b"{}").unwrap();
        }
        let daemon = TestDaemon::on(root);

        let refused = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        let Ok(DeleteResult::Refused(unsent)) = refused else {
            panic!("the delete was not refused: {refused:?}");
        };
        assert_eq!(unsent.queued, 3);
        let Some(Phase::Failed(reason)) = daemon.settled("team").await else {
            panic!("the mount did not fail");
        };
        assert!(reason.contains("local"), "{reason}");
        assert_eq!(
            daemon
                .registry
                .delete("team".into(), DeleteData::Remove(Force::Failed))
                .await,
            Ok(DeleteResult::Refused(unsent))
        );
        assert_eq!(
            daemon
                .registry
                .delete("team".into(), DeleteData::Remove(Force::All))
                .await,
            Ok(DeleteResult::Deleted(Vec::new()))
        );
        assert!(!daemon.home.mount_dir("team").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_task_for_a_mount_that_failed_is_refused_with_the_reason() {
        let daemon = TestDaemon::new("failed-task");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(daemon.mount_point("team").with_extension("fail"), b"").unwrap();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();

        let refused = mount.ask(|_| async { Ok(()) }).await.unwrap_err();

        assert!(
            refused.contains("failed: the test fails this build"),
            "{refused}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_next_daemon_restores_each_mount_that_daemon_state_records() {
        let daemon = TestDaemon::new("restart");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let note = daemon.note("team");

        let root = daemon.stop().await;
        assert!(note.is_file(), "a stop keeps the files for the next daemon");

        let daemon = TestDaemon::on(root);
        let restored = tokio::time::timeout(Duration::from_secs(10), async {
            while !daemon.registry.mounts().contains_key("team") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(restored.is_ok(), "a start serves the mount with no create");
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert!(note.is_file());
        assert_eq!(daemon.create("team").await, Ok(CreateResult::ExistingReady));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_next_daemon_finishes_a_delete_that_passed_its_last_count() {
        let daemon = TestDaemon::new("removing");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        daemon
            .registry
            .set_workspace(at("/w"), Some(route("team", 7)))
            .await
            .unwrap();
        let root = daemon.stop().await;
        // A daemon that stopped right after it committed the delete.
        let home = StashHome::new(root.join("home")).unwrap();
        let mut state = DaemonState::load(&home).unwrap();
        state.mounts.get_mut("team").unwrap().removing = true;
        state.save(&home).unwrap();
        let daemon = TestDaemon::on(root);

        // A request waits for the restore, which runs first.
        let gone = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert!(gone.is_err_and(|error| error.contains("does not exist")));
        assert!(!daemon.mount_point("team").exists());
        assert!(!home.mount_dir("team").exists());
        let state = DaemonState::load(&home).unwrap();
        assert!(state.mounts.is_empty() && state.routes.workspaces.is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_recorded_mount_whose_config_is_gone_restores_as_failed_and_a_delete_removes_its_files()
     {
        let daemon = TestDaemon::new("gone");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let root = daemon.stop().await;
        let home = StashHome::new(root.join("home")).unwrap();
        std::fs::remove_file(home.mount_config_file("team")).unwrap();
        let daemon = TestDaemon::on(root);

        // A request waits for the restore, which runs first.
        let refused = daemon.create("team").await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Failed(reason)) if reason.contains("is gone")
        ));
        assert_eq!(
            daemon
                .registry
                .delete("team".into(), DeleteData::Remove(Force::No))
                .await,
            Ok(DeleteResult::Deleted(Vec::new()))
        );
        assert!(DaemonState::load(&home).unwrap().mounts.is_empty());
        assert!(!daemon.mount_point("team").exists());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_create_with_a_config_other_than_the_folder_holds_is_refused() {
        let daemon = TestDaemon::new("stored");
        daemon.create("team").await.unwrap();
        let root = daemon.stop().await;
        // A folder that `daemon.state` does not record is not restored.
        std::fs::remove_file(daemon_state_of(&root)).unwrap();
        let daemon = TestDaemon::on(root);

        let other = daemon.config("team").replace("mnt-team", "mnt-other");
        let refused = daemon.registry.create("team".into(), other).await;

        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("delete team --remove-data")),
            "{refused:?}"
        );
        assert!(daemon.registry.mounts().is_empty());
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    fn stored_config(home: &StashHome, name: &str) -> String {
        configuration::read_named(home, name).unwrap().unwrap()
    }

    /// The update base of the stored config of mount `name` and its
    /// bindings, as `stash update` reads it.
    fn base_of(home: &StashHome, name: &str) -> String {
        let stored = stored_config(home, name);
        let bindings = configuration::load_bindings(home, name).unwrap();
        configuration::update_base(home, name, &stored, &bindings).unwrap()
    }

    /// Update mount `name` of `daemon` to the config `new`, planned from its
    /// stored config.
    async fn update_to(daemon: &TestDaemon, name: &str, new: &str) -> Result<(), String> {
        let base = base_of(&daemon.home, name);
        (daemon.registry)
            .update(name.into(), new.into(), base)
            .await
    }

    /// Start the update of mount `name` of `daemon` to the config `new`.
    fn update_in_background(
        daemon: &TestDaemon,
        name: &str,
        new: &str,
    ) -> JoinHandle<Result<(), String>> {
        let (registry, name, new) = (daemon.registry.clone(), name.to_owned(), new.to_owned());
        let base = base_of(&daemon.home, &name);
        tokio::spawn(async move { registry.update(name, new, base).await })
    }

    /// The config of mount `name` whose source `memory` writes nothing and
    /// whose source `down`, which does not start, writes with `keys`.
    fn down_writer_config(daemon: &TestDaemon, name: &str, keys: &str) -> String {
        format!(
            "{}{}",
            daemon.config(name),
            crate::test_config::memory("down", keys)
        )
    }

    /// Write a failed group of turns of `session-1` in `terminal/` of
    /// `writer`, and give its path.
    fn failed_turns(queue: &Queue, writer: &str) -> PathBuf {
        let stream = SessionId::try_from("session-1").unwrap();
        let failed = stash_sync::consumer::TerminalGroup {
            stream: stream.clone(),
            first: 0,
            last: 0,
            records: vec![stash_sync::queue::Record::Ingest {
                appended_at: 0.0,
                batch: stash_backend::TrajectoryBatch::new(stream, Vec::new()),
            }],
            error: "refused".into(),
            failed_at: 0.0,
        };
        let terminal = queue
            .terminal_dir(writer)
            .join(format!("session-1-{:020}-{:020}.json", 0, 0));
        std::fs::create_dir_all(terminal.parent().unwrap()).unwrap();
        std::fs::write(&terminal, serde_json::to_vec(&failed).unwrap()).unwrap();
        terminal
    }

    #[tokio::test]
    async fn an_update_serves_the_new_config_and_a_kept_source_keeps_its_files() {
        let daemon = TestDaemon::new("update");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let added = format!(
            "{}{}",
            daemon.config("team"),
            crate::test_config::memory("added", "")
        );

        let updated = update_to(&daemon, "team", &added).await;

        assert_eq!(updated, Ok(()));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert_eq!(stored_config(&daemon.home, "team"), added);
        assert!(
            daemon
                .mount_point("team")
                .join("agentcore-memory/added/note.md")
                .is_file()
        );
        assert!(
            daemon.note("team").is_file(),
            "the kept source keeps its files"
        );
        assert_eq!(
            daemon.registry.create("team".into(), added).await,
            Ok(CreateResult::ExistingReady)
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_sets_aside_the_failed_writes_of_a_writer_that_goes_and_starts_an_added_writer_at_the_end_of_each_log()
     {
        let daemon = TestDaemon::new("update-writers");
        let stored = down_writer_config(&daemon, "team", "write.trajectory.actor = \"actor-1\"");
        daemon.registry.create("team".into(), stored).await.unwrap();
        daemon.settled("team").await;
        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("before")))
            .await;
        assert_eq!(queued, Ok(TAKEN));
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let stream = SessionId::try_from("session-1").unwrap();
        let down = stash_sync::ConsumerId::Writer("down".into());
        let cursor = queue.cursor_file(&stream, &down);
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(&cursor, br#"{"next":0}"#).unwrap();
        let terminal = failed_turns(&queue, "down");
        let new = format!(
            "{}{}",
            daemon.config("team"),
            crate::test_config::memory("added", "write.trajectory.actor = \"actor-2\"")
        );

        let updated = update_to(&daemon, "team", &new).await;

        let added = stash_sync::ConsumerId::Writer("added".into());
        let dequeued = queue
            .dequeued_dir("down")
            .join(terminal.file_name().unwrap());
        assert_eq!(updated, Ok(()));
        assert!(!terminal.exists() && dequeued.is_file());
        assert_eq!(
            std::fs::read_to_string(queue.cursor_file(&stream, &added)).unwrap(),
            r#"{"next":1}"#
        );
        assert_eq!(
            std::fs::read_to_string(&cursor).unwrap(),
            r#"{"next":0}"#,
            "an update changes no cursor, so a stop before its save leaves the old config whole"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_added_writer_sends_no_turn_from_before_the_update() {
        let daemon = TestDaemon::new("update-added");
        let stored = down_writer_config(&daemon, "team", "write.trajectory.actor = \"actor-1\"");
        daemon
            .registry
            .create("team".into(), stored.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("before")))
            .await;
        assert_eq!(queued, Ok(TAKEN));
        let added = format!(
            "{stored}{}",
            crate::test_config::memory("added", "write.trajectory.actor = \"actor-2\"")
        );
        assert_eq!(update_to(&daemon, "team", &added).await, Ok(()));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));

        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("after")))
            .await;

        assert_eq!(queued, Ok(TAKEN));
        let mount_point = daemon.mount_point("team");
        let sent = async {
            while received(&mount_point, "added") == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("the added writer sends the turn after the update");
        let key = (mount_point.clone(), "added".to_string());
        let events = STARTED.lock().unwrap().get(&key).unwrap().events();
        let texts: Vec<&str> = events
            .iter()
            .flat_map(|batch| &batch.turns)
            .map(|turn| turn.text.as_str())
            .collect();
        assert_eq!(texts, ["after"]);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_queued_turns_and_note_of_a_writer_that_moves_go_to_its_new_destination() {
        let daemon = TestDaemon::new("update-moves");
        let mount_point = daemon.mount_point("team");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(mount_point.with_extension("hang"), b"").unwrap();
        let alice =
            "write.trajectory.actor = \"actor-1\"\nwrite.notes.namespace = \"/notes/alice/\"";
        let writes = |keys: &str| {
            let source = crate::test_config::memory("writes", keys);
            format!("{}{source}", daemon.config("team"))
        };
        daemon
            .registry
            .create("team".into(), writes(alice))
            .await
            .unwrap();
        daemon.settled("team").await;
        let turns = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("queued")))
            .await;
        let in_flight = async {
            while sends_started(&mount_point, "writes") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), in_flight)
            .await
            .expect("the send of the turns starts and does not end");
        let note = NoteCopy {
            store: "0123456789abcdef0123456789abcdef".into(),
            name: "session-1/build".into(),
            text: "## Key facts".into(),
            saved_at: std::time::UNIX_EPOCH,
        };
        let session = SessionId::try_from("session-1").unwrap();
        let noted = daemon
            .registry
            .note_saved("team".into(), Some(session.clone()), Some(note))
            .await;
        assert_eq!((turns, noted), (Ok(TAKEN), Ok(())));
        let bob = alice.replace("alice", "bob").replace("actor-1", "actor-2");
        // The source of the new config answers.
        std::fs::remove_file(mount_point.with_extension("hang")).unwrap();

        let updated = update_to(&daemon, "team", &writes(&bob)).await;

        assert_eq!(updated, Ok(()));
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let writer = stash_sync::ConsumerId::Writer("writes".into());
        let cursor = queue.cursor_file(&session, &writer);
        let passed = async {
            while std::fs::read_to_string(&cursor).unwrap() != r#"{"next":2}"# {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), passed)
            .await
            .expect("the writer sends both records");
        let key = (mount_point.clone(), "writes".to_string());
        let source = STARTED.lock().unwrap().get(&key).cloned().unwrap();
        let texts: Vec<String> = source
            .events()
            .iter()
            .flat_map(|batch| &batch.turns)
            .map(|turn| turn.text.clone())
            .collect();
        assert_eq!(texts, ["queued"], "the turns in flight are sent again");
        assert_eq!(source.notes().len(), 1, "the queued note goes to bob");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_drops_the_bindings_that_the_new_config_does_not_use() {
        let daemon = TestDaemon::new("update-bindings");
        let templated = format!("{}description = \"${{team}}\"\n", daemon.config("team"));
        daemon
            .registry
            .create("team".into(), templated)
            .await
            .unwrap();
        daemon
            .registry
            .bind("team".into(), values(&[("team", "a")]))
            .await
            .unwrap();
        daemon.settled("team").await;
        let new = daemon.config("team");

        let updated = update_to(&daemon, "team", &new).await;

        assert_eq!(updated, Ok(()));
        assert_eq!(
            configuration::load_bindings(&daemon.home, "team").unwrap(),
            Bindings::new()
        );
        assert_eq!(stored_config(&daemon.home, "team"), new);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_planned_before_another_update_applied_is_refused_and_the_mount_keeps_serving()
     {
        let daemon = TestDaemon::new("update-stale");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let stored = daemon.config("team");
        let base = base_of(&daemon.home, "team");
        let first = described(&stored);
        update_to(&daemon, "team", &first).await.unwrap();
        let Some(Phase::Ready { since }) = daemon.settled("team").await else {
            panic!("the first update does not serve");
        };

        let second = format!("{stored}description = \"second\"\n");
        let refused = daemon.registry.update("team".into(), second, base).await;

        assert_eq!(
            refused,
            Err(
                "the config of mount \"team\" changed since `stash update` read it; run \
                 `stash update` again"
                    .into()
            )
        );
        assert_eq!(stored_config(&daemon.home, "team"), first);
        assert!(
            matches!(daemon.mount_phase("team"), Some(Phase::Ready { since: now }) if now == since),
            "a refused update does not stop the mount"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_whose_plan_is_refused_gives_the_refusal_and_the_mount_keeps_serving() {
        let daemon = TestDaemon::new("update-refused");
        daemon.create("team").await.unwrap();
        let Some(Phase::Ready { since }) = daemon.settled("team").await else {
            panic!("the mount does not serve");
        };
        let stored = daemon.config("team");

        let refused = update_to(&daemon, "team", &fixed_key_changed(&stored)).await;

        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(stored_config(&daemon.home, "team"), stored);
        assert!(matches!(
            daemon.mount_phase("team"),
            Some(Phase::Ready { since: now }) if now == since
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_that_fails_before_its_save_gives_an_error_and_the_old_config_serves_again() {
        let daemon = TestDaemon::new("update-fails");
        let stored = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), stored.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let queue = Queue::new(daemon.home.mount_dir("team"));
        // The move of the turns sets this group aside, into a folder that a
        // file holds the place of.
        failed_turns(&queue, "memory");
        std::fs::write(queue.dequeued_dir("memory"), b"").unwrap();

        let failed = update_to(&daemon, "team", &stored.replace("actor-1", "actor-2")).await;

        let error = failed.unwrap_err();
        assert!(
            error.starts_with("the update did not apply: the update of writer \"memory\" failed"),
            "{error}"
        );
        assert_eq!(stored_config(&daemon.home, "team"), stored);
        assert!(
            matches!(daemon.settled("team").await, Some(Phase::Ready { .. })),
            "the old config serves again"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_that_fails_before_its_save_keeps_the_records_file_of_the_notes() {
        let daemon = TestDaemon::new("update-records");
        let stored = format!(
            "{}{}{}",
            daemon.config("team"),
            crate::test_config::memory("notes", "write.notes.namespace = \"/notes/alice/\""),
            crate::test_config::memory("turns", "write.trajectory.actor = \"actor-1\"")
        );
        daemon
            .registry
            .create("team".into(), stored.clone())
            .await
            .unwrap();
        daemon.settled("team").await;
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let records = daemon
            .home
            .mount_dir("team")
            .join("writers/notes/records.json");
        std::fs::create_dir_all(records.parent().unwrap()).unwrap();
        std::fs::write(&records, b"{}").unwrap();
        // The move of the turns fails after the notes of `notes` moved.
        failed_turns(&queue, "turns");
        std::fs::write(queue.dequeued_dir("turns"), b"").unwrap();
        let new = stored.replace("alice", "bob").replace("actor-1", "actor-2");

        let failed = update_to(&daemon, "team", &new).await;

        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(stored_config(&daemon.home, "team"), stored);
        assert_eq!(
            std::fs::read(&records).unwrap(),
            b"{}",
            "the old config keeps the record of each note"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_writer_that_keeps_its_turns_and_starts_its_notes_keeps_its_cursor_and_sends_its_queued_turns()
     {
        let daemon = TestDaemon::new("update-starts-notes");
        let mount_point = daemon.mount_point("team");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(mount_point.with_extension("hang"), b"").unwrap();
        let turns = "write.trajectory.actor = \"actor-1\"";
        let writes = |keys: &str| {
            let source = crate::test_config::memory("writes", keys);
            format!("{}{source}", daemon.config("team"))
        };
        daemon
            .registry
            .create("team".into(), writes(turns))
            .await
            .unwrap();
        daemon.settled("team").await;
        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("queued")))
            .await;
        assert_eq!(queued, Ok(TAKEN));
        let in_flight = async {
            while sends_started(&mount_point, "writes") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), in_flight)
            .await
            .expect("the send of the turns starts and does not end");
        std::fs::remove_file(mount_point.with_extension("hang")).unwrap();
        let notes = format!("{turns}\nwrite.notes.namespace = \"/notes/alice/\"");

        let updated = update_to(&daemon, "team", &writes(&notes)).await;

        assert_eq!(updated, Ok(()));
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let session = SessionId::try_from("session-1").unwrap();
        let writer = stash_sync::ConsumerId::Writer("writes".into());
        let cursor = queue.cursor_file(&session, &writer);
        let sent = async {
            while std::fs::read_to_string(&cursor).unwrap() != r#"{"next":1}"# {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("the writer sends the queued turn");
        let key = (mount_point.clone(), "writes".to_string());
        let source = STARTED.lock().unwrap().get(&key).cloned().unwrap();
        let texts: Vec<String> = source
            .events()
            .iter()
            .flat_map(|batch| &batch.turns)
            .map(|turn| turn.text.clone())
            .collect();
        assert_eq!(texts, ["queued"]);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_whose_plan_is_empty_still_saves_its_new_text() {
        let daemon = TestDaemon::new("update-text");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let written_out = daemon.config("team").replacen(
            "\n\n[sources.memory]",
            "\nrefresh_interval_seconds = 0\n\n[sources.memory]",
            1,
        );

        let updated = update_to(&daemon, "team", &written_out).await;

        assert_eq!(updated, Ok(()));
        assert_eq!(stored_config(&daemon.home, "team"), written_out);
        daemon.settled("team").await;
        assert_eq!(
            daemon.registry.create("team".into(), written_out).await,
            Ok(CreateResult::ExistingReady)
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// `config` with a new `cache_max_bytes`, which an update refuses.
    fn fixed_key_changed(config: &str) -> String {
        config.replacen(
            "\n\n[sources",
            "\ncache_max_bytes = 20000000\n\n[sources",
            1,
        )
    }

    /// The config of mount `name` of `daemon` with a new description of its
    /// source, an update that keeps the files.
    fn described(config: &str) -> String {
        format!("{config}description = \"new\"\n")
    }

    /// Run `work` as a call in flight on mount `name` of `daemon`, and wait
    /// until the actor of the mount runs it.
    async fn call_in_flight(
        daemon: &TestDaemon,
        name: &str,
        work: impl Future<Output = u8> + Send + 'static,
    ) -> JoinHandle<Result<u8, String>> {
        let mount = daemon.registry.mounts().get(name).cloned().unwrap();
        let (running, started) = oneshot::channel();
        let call = tokio::spawn(async move {
            mount
                .ask(move |_| async move {
                    let _ = running.send(());
                    Ok(work.await)
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .expect("the actor runs the call")
            .unwrap();
        call
    }

    /// Wait until the update of mount `name` of `daemon` has replaced its
    /// actor.
    async fn update_begun(daemon: &TestDaemon, name: &str) {
        let begun = async {
            while !matches!(daemon.mount_phase(name), Some(Phase::Starting)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), begun)
            .await
            .expect("the update begins");
    }

    #[tokio::test]
    async fn an_update_restarts_only_its_mount_and_a_hook_of_another_mount_waits_for_it() {
        let daemon = TestDaemon::new("update-only");
        daemon.create("team").await.unwrap();
        daemon.create("other").await.unwrap();
        daemon.settled("team").await;
        let Some(Phase::Ready { since }) = daemon.settled("other").await else {
            panic!("the other mount does not serve");
        };
        let (release, released) = oneshot::channel::<()>();
        let call = call_in_flight(&daemon, "team", async move {
            let _ = released.await;
            7
        })
        .await;
        let new = described(&daemon.config("team"));
        let updated = update_in_background(&daemon, "team", &new);
        update_begun(&daemon, "team").await;

        let registry = daemon.registry.clone();
        let other_turn = turn(&daemon.root);
        let hook = tokio::spawn(async move { registry.queue("other".into(), other_turn).await });
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(!hook.is_finished(), "the hook waits for the update");
        assert!(!updated.is_finished(), "the update waits for its call");
        release.send(()).unwrap();
        assert_eq!(call.await.unwrap(), Ok(7));
        let updated = tokio::time::timeout(Duration::from_secs(10), updated)
            .await
            .expect("the update ends")
            .unwrap();
        assert_eq!(updated, Ok(()));
        assert_eq!(hook.await.unwrap(), Ok(TAKEN));
        assert!(hook_recorded(&daemon.home, "other"));
        assert!(
            matches!(daemon.mount_phase("other"), Some(Phase::Ready { since: now }) if now == since),
            "the actor of the other mount did not stop"
        );
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        assert_eq!(stored_config(&daemon.home, "team"), new);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_with_a_call_that_never_answers_ends_after_the_grace_and_the_call_gets_an_error_at_once()
     {
        let daemon = TestDaemon::new("update-grace");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let call = call_in_flight(&daemon, "team", std::future::pending()).await;
        let begun = std::time::Instant::now();
        let updated = update_in_background(&daemon, "team", &described(&daemon.config("team")));

        let called = tokio::time::timeout(mount::STOP_GRACE * 2, call)
            .await
            .expect("the call ends")
            .unwrap();
        let call_ended = begun.elapsed();
        let updated = tokio::time::timeout(Duration::from_secs(10), updated)
            .await
            .expect("the update ends")
            .unwrap();
        let update_ended = begun.elapsed();

        assert_eq!(called, Err("the mount did not answer".to_string()));
        assert!(
            call_ended >= mount::STOP_GRACE
                && call_ended < mount::STOP_GRACE + Duration::from_secs(2),
            "the call ended after {call_ended:?}"
        );
        assert_eq!(updated, Ok(()));
        assert!(
            update_ended < mount::STOP_GRACE + Duration::from_secs(3),
            "the update ended after {update_ended:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_disk_step_of_a_call_that_the_grace_ends_finishes_before_the_update_applies() {
        let daemon = TestDaemon::new("update-disk-step");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();
        let (running, started) = oneshot::channel();
        let step_ended = Arc::new(std::sync::Mutex::new(None));
        let ended = Arc::clone(&step_ended);
        let call = tokio::spawn(async move {
            mount
                .ask(move |mount| async move {
                    let _files = mount.files.lock().await;
                    let _ = running.send(());
                    // A disk step on a blocking thread, as `stash_core::write` runs one.
                    tokio::task::spawn_blocking(move || {
                        std::thread::sleep(mount::STOP_GRACE + Duration::from_secs(1));
                        *ended.lock().unwrap() = Some(std::time::Instant::now());
                    })
                    .await
                    .unwrap();
                    Ok(7)
                })
                .await
        });
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .expect("the actor runs the call")
            .unwrap();

        let updated = update_to(&daemon, "team", &described(&daemon.config("team"))).await;
        let update_ended = std::time::Instant::now();

        assert_eq!(updated, Ok(()));
        assert_eq!(
            call.await.unwrap(),
            Ok(7),
            "the end waited for its disk step"
        );
        let step_ended = step_ended.lock().unwrap().expect("the disk step ended");
        assert!(
            step_ended < update_ended,
            "the update applied while the disk step of the ended call ran"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_to_a_variable_with_no_value_waits_for_bind_and_the_bind_serves_the_new_config()
     {
        let daemon = TestDaemon::new("update-waits");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let new = format!(
            "{}write.trajectory.actor = \"${{actorId}}\"\n",
            daemon.config("team")
        );

        let updated = update_to(&daemon, "team", &new).await;

        assert_eq!(updated, Ok(()));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Pending(unbound)) if unbound == ["actorId"]
        ));
        assert_eq!(stored_config(&daemon.home, "team"), new);
        let bound = daemon
            .registry
            .bind("team".into(), values(&[("actorId", "alice")]))
            .await;
        assert_eq!(bound, Ok(Vec::new()));
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_call_that_answers_within_the_grace_of_an_update_gets_its_answer() {
        let daemon = TestDaemon::new("update-answer");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let call = call_in_flight(&daemon, "team", async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            7
        })
        .await;

        let updated = update_to(&daemon, "team", &described(&daemon.config("team"))).await;

        assert_eq!(call.await.unwrap(), Ok(7));
        assert_eq!(updated, Ok(()));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_still_waits_for_each_call_in_flight_of_its_mount() {
        let daemon = TestDaemon::new("delete-waits");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let longer = mount::STOP_GRACE + Duration::from_secs(1);
        let call = call_in_flight(&daemon, "team", async move {
            tokio::time::sleep(longer).await;
            7
        })
        .await;
        let begun = std::time::Instant::now();

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await;

        assert!(begun.elapsed() >= longer, "the delete waited for the call");
        assert_eq!(call.await.unwrap(), Ok(7));
        assert_eq!(deleted, Ok(DeleteResult::Deleted(Vec::new())));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_refuses_a_mount_that_is_not_recorded() {
        let daemon = TestDaemon::new("update-unknown");

        let unknown = daemon
            .registry
            .update("nobody".into(), String::new(), String::new())
            .await;

        assert_eq!(unknown, Err("mount \"nobody\" does not exist".to_string()));
        let root = daemon.stop().await;
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_status_during_an_update_never_shows_the_mount_failed() {
        let daemon = TestDaemon::new("update-phases");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let added = format!(
            "{}{}",
            daemon.config("team"),
            crate::test_config::memory("added", "")
        );

        let mut seen = Vec::new();
        for _ in 0..5 {
            let stored = daemon.config("team");
            let new = if stored == added {
                described(&added)
            } else {
                added.clone()
            };
            let updating = update_in_background(&daemon, "team", &new);
            while !updating.is_finished() {
                if let Some(Phase::Failed(reason)) = daemon.mount_phase("team") {
                    seen.push(reason);
                }
                tokio::task::yield_now().await;
            }
            assert_eq!(updating.await.unwrap(), Ok(()));
            daemon.settled("team").await;
        }

        assert_eq!(
            seen,
            Vec::<String>::new(),
            "a status read the mount as failed"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_refuses_a_mount_whose_delete_could_not_remove_its_files() {
        use std::os::unix::fs::PermissionsExt;

        let daemon = TestDaemon::new("update-removing");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let stored = daemon.config("team");
        let locked = daemon.mount_point("team").join("locked");
        let root = daemon.stop().await;
        // A delete that committed `removing`, and whose removal fails at each
        // start.
        let home = StashHome::new(root.join("home")).unwrap();
        let mut state = DaemonState::load(&home).unwrap();
        state.mounts.get_mut("team").unwrap().removing = true;
        state.save(&home).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let daemon = TestDaemon::on(root);
        daemon.settled("team").await;

        let refused = update_to(&daemon, "team", &described(&stored)).await;

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(refused, Err("mount \"team\" does not exist".to_string()));
        assert_eq!(stored_config(&home, "team"), stored);
        let state = DaemonState::load(&home).unwrap();
        assert!(
            state
                .mounts
                .get("team")
                .is_some_and(|record| record.removing),
            "the delete stays committed: {state:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_update_of_a_mount_that_is_starting_is_refused() {
        let daemon = TestDaemon::with_sources("update-starting", waiting_sources);
        daemon.create("team").await.unwrap();
        let stored = daemon.config("team");

        let refused = update_to(&daemon, "team", &described(&stored)).await;

        assert_eq!(
            refused,
            Err(
                "mount \"team\" is starting; run `stash update` again when `stash status team` \
                 shows it ready"
                    .into()
            )
        );
        assert_eq!(stored_config(&daemon.home, "team"), stored);
        assert!(matches!(daemon.mount_phase("team"), Some(Phase::Starting)));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_daemon_stop_during_an_update_waits_for_it_and_the_next_start_serves_the_new_config()
    {
        let daemon = TestDaemon::new("update-live-stop");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let new = described(&daemon.config("team"));
        let _call = call_in_flight(&daemon, "team", std::future::pending()).await;
        let updated = update_in_background(&daemon, "team", &new);
        update_begun(&daemon, "team").await;

        let root = daemon.stop().await;

        let home = StashHome::new(root.join("home")).unwrap();
        assert_eq!(updated.await.unwrap(), Ok(()));
        assert_eq!(stored_config(&home, "team"), new);
        let daemon = TestDaemon::on(root);
        assert!(matches!(
            daemon.restored("team").await,
            Some(Phase::Ready { .. })
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    fn daemon_state_of(root: &Path) -> PathBuf {
        StashHome::new(root.join("home")).unwrap().daemon_state()
    }

    fn transcript(root: &Path) -> PathBuf {
        std::fs::create_dir_all(root).unwrap();
        let path = root.join("s-1.jsonl");
        let entry = serde_json::json!({
            "type": "user",
            "uuid": "u-1",
            "promptSource": "typed",
            "message": {"content": "remember this"},
        });
        std::fs::write(&path, format!("{entry}\n")).unwrap();
        path
    }

    fn turn(root: &Path) -> Turn {
        Turn::Capture {
            harness: Harness::Claude,
            payload: serde_json::json!({
                "session_id": "s-1", "cwd": ".", "hook_event_name": "Stop",
                "transcript_path": transcript(root),
            }),
            event: CaptureEvent::TurnEnd,
        }
    }

    /// Whether the session `s-1` of mount `name` has its hook recorded.
    fn hook_recorded(home: &StashHome, name: &str) -> bool {
        Queue::new(home.mount_dir(name))
            .transcript_file(&stash_backend::SessionId::try_from("s-1").unwrap())
            .is_file()
    }

    fn at(workspace: &str) -> Scope {
        Scope::Workspace(workspace.into())
    }

    fn route(mount: &str, attached_at: u64) -> WorkspaceRoute {
        WorkspaceRoute {
            mount: mount.into(),
            harnesses: vec![Harness::Claude],
            attached_at,
        }
    }

    #[tokio::test]
    async fn a_global_attach_and_a_workspace_at_the_root_are_two_routes_of_one_mount_each() {
        let daemon = TestDaemon::new("global-route");
        daemon.create("team").await.unwrap();
        daemon.create("other").await.unwrap();
        let set =
            |scope: Scope, mount: &str| daemon.registry.set_workspace(scope, Some(route(mount, 5)));

        set(at("/"), "team").await.unwrap();
        set(Scope::Global, "other").await.unwrap();
        let refused = set(Scope::Global, "team").await.unwrap_err();

        assert_eq!(
            refused,
            "global is attached to mount \"other\"; detach it before you attach it to \"team\""
        );
        assert_eq!(daemon.registry.attached("team")[0].scope, at("/"));
        assert_eq!(daemon.registry.attached("other")[0].scope, Scope::Global);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_delete_forgets_the_mount_and_its_routes_and_names_its_workspaces() {
        let daemon = TestDaemon::new("delete-routes");
        daemon.create("team").await.unwrap();
        daemon.create("other").await.unwrap();
        let set = |workspace: &str, mount: &str| {
            daemon
                .registry
                .set_workspace(at(workspace), Some(route(mount, 5)))
        };
        set("/w", "team").await.unwrap();
        set("/x", "other").await.unwrap();
        daemon
            .registry
            .set_workspace(Scope::Global, Some(route("team", 5)))
            .await
            .unwrap();

        let deleted = daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await;

        assert_eq!(
            deleted,
            Ok(DeleteResult::Deleted(vec![
                AttachedWorkspace {
                    scope: at("/w"),
                    harnesses: vec![Harness::Claude],
                },
                AttachedWorkspace {
                    scope: Scope::Global,
                    harnesses: vec![Harness::Claude],
                },
            ]))
        );
        let state = DaemonState::load(&daemon.home).unwrap();
        assert_eq!(state.routes.global, None);
        assert!(!state.mounts.contains_key("team"));
        assert!(state.mounts.contains_key("other"));
        assert_eq!(
            state.routes.workspaces.keys().collect::<Vec<_>>(),
            [Path::new("/x")]
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_workspace_is_attached_to_one_mount_until_it_is_detached() {
        let daemon = TestDaemon::new("one-mount");
        daemon.create("team").await.unwrap();
        daemon.create("other").await.unwrap();
        let set = |mount: &str, attached_at: u64| {
            daemon
                .registry
                .set_workspace(at("/w"), Some(route(mount, attached_at)))
        };
        set("team", 5).await.unwrap();

        let refused = set("other", 6).await.unwrap_err();
        assert!(refused.contains("detach it"), "{refused}");
        set("team", 9).await.unwrap();
        assert_eq!(
            DaemonState::load(&daemon.home).unwrap().routes.workspaces[Path::new("/w")].attached_at,
            5,
            "a second attach to the same mount keeps the first attach time"
        );
        daemon.registry.set_workspace(at("/w"), None).await.unwrap();
        set("other", 6).await.unwrap();
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_carries_the_attach_time_of_the_workspace_that_holds_its_cwd() {
        let daemon = TestDaemon::new("since");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        let workspace = std::fs::canonicalize(&daemon.root).unwrap();
        daemon
            .registry
            .set_workspace(
                Scope::Workspace(workspace.clone()),
                Some(route("team", 1_700_000_000)),
            )
            .await
            .unwrap();
        let turn = Turn::Capture {
            harness: Harness::Claude,
            payload: serde_json::json!({
                "session_id": "s-1", "cwd": workspace.join("home"), "hook_event_name": "Stop",
                "transcript_path": transcript(&daemon.root),
            }),
            event: CaptureEvent::TurnEnd,
        };

        assert_eq!(daemon.registry.queue("team".into(), turn).await, Ok(TAKEN));

        let file = Queue::new(daemon.home.mount_dir("team"))
            .transcript_file(&stash_backend::SessionId::try_from("s-1").unwrap());
        let recorded: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(recorded["since"], 1_700_000_000.0);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_detach_closes_the_sessions_of_the_workspace_in_its_mount() {
        let daemon = TestDaemon::new("detach-closes");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        let workspace = std::fs::canonicalize(&daemon.root).unwrap();
        daemon
            .registry
            .set_workspace(Scope::Workspace(workspace.clone()), Some(route("team", 1)))
            .await
            .unwrap();
        let turn = Turn::Capture {
            harness: Harness::Claude,
            payload: serde_json::json!({
                "session_id": "s-1", "cwd": workspace.join("home"), "hook_event_name": "Stop",
                "transcript_path": transcript(&daemon.root),
            }),
            event: CaptureEvent::TurnEnd,
        };
        assert_eq!(daemon.registry.queue("team".into(), turn).await, Ok(TAKEN));
        let file = Queue::new(daemon.home.mount_dir("team"))
            .transcript_file(&stash_backend::SessionId::try_from("s-1").unwrap());
        let closed = || {
            let recorded: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            recorded["closed"] == true
        };
        assert!(!closed());

        daemon
            .registry
            .set_workspace(Scope::Workspace(workspace), None)
            .await
            .unwrap();

        assert!(
            closed(),
            "the mount reads no more of the session after the detach"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_is_written_into_the_queue_of_its_mount() {
        let daemon = TestDaemon::new("turn");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();

        assert_eq!(
            daemon
                .registry
                .queue("team".into(), turn(&daemon.root))
                .await,
            Ok(TAKEN)
        );

        assert!(hook_recorded(&daemon.home, "team"));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_and_an_ingest_for_a_mount_whose_sources_do_not_write_back_are_both_taken() {
        let daemon = TestDaemon::new("turn-read-only");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let cursor = daemon
            .home
            .mount_dir("team")
            .join("streams/session-1/cursors/reader_signals.json");

        let captured = daemon
            .registry
            .queue("team".into(), turn(&daemon.root))
            .await;
        let ingested = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("for the readers")))
            .await;
        let read = tokio::time::timeout(Duration::from_secs(10), async {
            while !cursor.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        assert_eq!(captured, Ok(TAKEN), "the mount's own readers read the turn");
        assert!(hook_recorded(&daemon.home, "team"));
        assert_eq!(
            ingested,
            Ok(TAKEN),
            "the mount's own readers read the batch"
        );
        assert!(
            read.is_ok(),
            "the read tracker takes the batch and saves its cursor"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_that_the_queue_cannot_write_fails_only_for_a_mount_with_a_writer() {
        let daemon = TestDaemon::new("turn-unwritable");
        daemon.create("team").await.unwrap();
        let writable = daemon.writable_config("crew");
        daemon
            .registry
            .create("crew".into(), writable)
            .await
            .unwrap();
        // A file where the streams folder goes makes each write of the queue fail.
        for name in ["team", "crew"] {
            std::fs::write(daemon.home.mount_dir(name).join("streams"), b"").unwrap();
        }

        let read_only = daemon
            .registry
            .queue("team".into(), turn(&daemon.root))
            .await;
        let writes_back = daemon
            .registry
            .queue("crew".into(), turn(&daemon.root))
            .await;

        assert_eq!(
            read_only,
            Ok(TAKEN),
            "only the readers of the mount lose the turn, so the hook does not fail"
        );
        assert!(
            writes_back.is_err(),
            "a turn that a writer must send fails the hook: {writes_back:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_engine_of_a_mount_with_no_writer_runs_the_read_tracker_over_each_turn() {
        let daemon = TestDaemon::new("turn-tracked");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let cursor = daemon
            .home
            .mount_dir("team")
            .join("streams/s-1/cursors/reader_signals.json");

        let captured = daemon
            .registry
            .queue("team".into(), turn(&daemon.root))
            .await;
        let read = tokio::time::timeout(Duration::from_secs(10), async {
            while !cursor.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        assert_eq!(captured, Ok(TAKEN));
        assert!(
            read.is_ok(),
            "the read tracker takes the turn and saves its cursor"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_for_the_folder_of_a_mount_that_waits_for_its_create_is_queued() {
        let daemon = TestDaemon::new("turn-stopped");
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        let daemon = TestDaemon::on(daemon.stop().await);

        assert_eq!(
            daemon
                .registry
                .queue("team".into(), turn(&daemon.root))
                .await,
            Ok(TAKEN)
        );

        assert!(hook_recorded(&daemon.home, "team"));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_for_a_mount_that_does_not_exist_is_refused_and_writes_nothing() {
        let daemon = TestDaemon::new("turn-missing");

        let refused = daemon
            .registry
            .queue("team".into(), turn(&daemon.root))
            .await
            .unwrap_err();

        assert!(refused.contains("does not exist"), "{refused}");
        assert!(!daemon.home.mount_dir("team").exists());
        daemon.stop().await;
    }

    /// One message for the stream `session-1`, as a Strands agent sends it.
    fn ingest_batch(content: &str) -> IngestBatch {
        use stash_backend::{Role, SessionId};
        use stash_sync::ingest::{INGEST_VERSION, IngestMessage};
        IngestBatch {
            version: INGEST_VERSION,
            session_id: SessionId::try_from("session-1").unwrap(),
            batch_id: "run-1:0-1".to_string(),
            source: Some("strands".to_string()),
            messages: vec![IngestMessage {
                id: "run-1#0".to_string(),
                role: Role::User,
                content: content.to_string(),
                timestamp: None,
            }],
        }
    }

    #[tokio::test]
    async fn an_ingest_batch_lands_in_the_log_of_its_stream() {
        let daemon = TestDaemon::new("ingest");
        // The mount does not start, so no engine takes the batch from its folder.
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(daemon.mount_point("team").with_extension("fail"), b"").unwrap();
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();

        let batch = ingest_batch("queued while the mount is down");
        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(batch))
            .await;

        assert_eq!(queued, Ok(TAKEN));
        let folder = daemon.home.mount_dir("team").join("streams/session-1/log");
        let file = std::fs::read_dir(&folder)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(
            std::fs::read_to_string(file)
                .unwrap()
                .contains("queued while the mount is down")
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_ingest_asks_once_after_enough_characters_and_only_with_extraction() {
        let daemon = TestDaemon::with_local_store("ingest-count");
        let with = daemon.notes_config("team", true);
        let without = daemon.notes_config("plain", false);
        daemon.registry.create("team".into(), with).await.unwrap();
        daemon
            .registry
            .create("plain".into(), without)
            .await
            .unwrap();
        daemon.settled("team").await;
        daemon.settled("plain").await;
        // 90,000 characters are 22,500 tokens, and a note is due at 45,000.
        let text = "a".repeat(90_000);
        let ingest = |name: &str| {
            daemon
                .registry
                .queue(name.into(), Turn::Ingest(ingest_batch(&text)))
        };

        let first = ingest("team").await;
        let second = ingest("team").await;
        let plain = ingest("plain").await;

        assert_eq!(first, Ok(TAKEN));
        assert!(
            second.as_ref().is_ok_and(|queued| queued.queued
                && queued
                    .request
                    .as_ref()
                    .is_some_and(|text| text.starts_with("Notes checkpoint: "))),
            "{second:?}"
        );
        assert_eq!(
            plain,
            Ok(TAKEN),
            "a mount without extraction asks for nothing"
        );
        assert!(
            !daemon
                .home
                .mount_dir("plain")
                .join("streams/session-1/notes.json")
                .exists(),
            "and counts nothing"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_ingest_that_the_queue_cannot_write_fails_also_on_a_mount_with_no_writer() {
        let daemon = TestDaemon::new("ingest-refused");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;

        // The hook refuses this batch before it sends it, so the queue refuses
        // it as it refuses a batch that it cannot write.
        let ingested = daemon
            .registry
            .queue(
                "team".into(),
                Turn::Ingest(ingest_batch(&"a".repeat(200_000))),
            )
            .await;

        assert!(
            ingested.is_err(),
            "an ingest has no transcript to read again, so its app must know: {ingested:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_ingest_for_a_starting_mount_counts_nothing() {
        let daemon = TestDaemon::with_sources("ingest-starting", never_started);
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();

        // Two batches of 90,000 characters are 45,000 tokens, where a ready
        // mount asks for a note.
        let text = "a".repeat(90_000);
        let mut ingested = Vec::new();
        for _ in 0..2 {
            let batch = Turn::Ingest(ingest_batch(&text));
            ingested.push(daemon.registry.queue("team".into(), batch).await);
        }

        assert_eq!(ingested, [Ok(TAKEN), Ok(TAKEN)]);
        assert!(
            !daemon
                .home
                .mount_dir("team")
                .join("streams/session-1/notes.json")
                .exists(),
            "a starting mount refuses the note that a request asks for, so it counts nothing"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_turn_goes_to_every_writer_and_a_writer_that_did_not_start_keeps_it() {
        let daemon = TestDaemon::new("writers");
        let config = format!(
            "{}{}{}",
            daemon.writable_config("team"),
            crate::test_config::memory("second", "write.trajectory.actor = \"actor-2\""),
            crate::test_config::memory("down", "write.trajectory.actor = \"actor-3\""),
        );
        daemon.registry.create("team".into(), config).await.unwrap();
        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));

        let batch = ingest_batch("to every writer");
        let queued = daemon.registry.queue("team".into(), Turn::Ingest(batch));
        assert_eq!(queued.await, Ok(TAKEN));

        let mount_point = daemon.mount_point("team");
        let sent = async {
            while received(&mount_point, "memory") + received(&mount_point, "second") < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("each writer that started gets the turn");
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let down = ["down".to_string()];
        assert_eq!(
            UnsentWrites::count(&queue, Some(&down)).unwrap().queued,
            1,
            "the turn waits for the writer that did not start"
        );
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();
        let paused = mount
            .ask(|mount| async move { Ok(mount.sync.paused()) })
            .await
            .unwrap();
        assert_eq!(
            paused.get("down").map(String::as_str),
            Some("the source did not start: the test stops it")
        );
        assert_eq!(paused.len(), 1, "{paused:?}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A Claude Code transcript of session `s-1` with one answer of `tokens`
    /// tokens of text, and the `Stop` payload that names it.
    fn session_with_tokens(root: &Path, tokens: usize) -> serde_json::Value {
        std::fs::create_dir_all(root).unwrap();
        let path = root.join("s-1.jsonl");
        let entry = serde_json::json!({
            "type": "assistant", "uuid": "a1", "isSidechain": false,
            "message": {"content": [{"type": "text", "text": "x".repeat(4 * tokens)}]},
        });
        std::fs::write(&path, format!("{entry}\n")).unwrap();
        serde_json::json!({
            "session_id": "s-1", "cwd": ".", "hook_event_name": "Stop",
            "transcript_path": path,
        })
    }

    fn capture(payload: serde_json::Value) -> Turn {
        Turn::Capture {
            harness: Harness::Claude,
            payload,
            event: CaptureEvent::TurnEnd,
        }
    }

    fn tool_end(mut payload: serde_json::Value) -> Turn {
        payload["hook_event_name"] = serde_json::json!("PostToolUse");
        Turn::Capture {
            harness: Harness::Claude,
            payload,
            event: CaptureEvent::ToolEnd,
        }
    }

    /// Whether `queued` took the turn, and holds the request for session `s-1`
    /// of mount `team`.
    fn requested(queued: &Result<Queued, String>) -> bool {
        queued.as_ref().is_ok_and(|queued| {
            queued.queued
                && queued
                    .request
                    .as_ref()
                    .is_some_and(|text| text.starts_with("Notes checkpoint: "))
        })
    }

    #[tokio::test]
    async fn a_tool_end_with_extraction_asks_once_after_enough_new_tokens() {
        let daemon = TestDaemon::with_local_store("notes-due");
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let payload = session_with_tokens(&daemon.root, 45_000);

        let first = daemon
            .registry
            .queue("team".into(), tool_end(payload.clone()));
        let first = first.await;
        let second = daemon
            .registry
            .queue("team".into(), tool_end(payload))
            .await;

        assert!(requested(&first), "{first:?}");
        assert_eq!(
            second,
            Ok(TAKEN),
            "a request waits for a note or more tokens"
        );
        let stream = daemon.home.mount_dir("team").join("streams/s-1");
        assert!(
            !stream.join("transcript.json").exists(),
            "a tool end captures no turn"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_note_saved_with_its_session_starts_the_count_again() {
        let daemon = TestDaemon::with_local_store("notes-reset");
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let payload = session_with_tokens(&daemon.root, 40_000);
        let counted = daemon
            .registry
            .queue("team".into(), tool_end(payload.clone()))
            .await;

        let saved = crate::control::server::note_save(
            &daemon.registry,
            "team".into(),
            "Build steps".into(),
            "## Key facts\n- a fact".into(),
            Some(SessionId::try_from("s-1").unwrap()),
        )
        .await;
        let more = serde_json::json!({
            "type": "assistant", "uuid": "a2", "isSidechain": false,
            "message": {"content": [{"type": "text", "text": "x".repeat(4 * 5_000)}]},
        });
        let mut transcript = std::fs::OpenOptions::new()
            .append(true)
            .open(payload["transcript_path"].as_str().unwrap())
            .unwrap();
        std::io::Write::write_all(&mut transcript, format!("{more}\n").as_bytes()).unwrap();
        let after = daemon
            .registry
            .queue("team".into(), tool_end(payload))
            .await;

        assert_eq!(counted, Ok(TAKEN));
        assert!(saved.is_ok(), "{saved:?}");
        assert_eq!(
            after,
            Ok(TAKEN),
            "the note started the count again, so 5,000 more tokens ask for nothing"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_note_is_saved_also_when_its_count_cannot_start_again() {
        let daemon = TestDaemon::with_local_store("notes-reset-fails");
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let stream = daemon.home.mount_dir("team").join("streams/s-1");
        std::fs::create_dir_all(&stream).unwrap();
        std::fs::write(stream.join("notes.json"), "{").unwrap();

        let saved = crate::control::server::note_save(
            &daemon.registry,
            "team".into(),
            "Build steps".into(),
            "## Key facts\n- a fact".into(),
            Some(SessionId::try_from("s-1").unwrap()),
        )
        .await;

        assert!(
            saved
                .as_ref()
                .is_ok_and(|(path, _)| path.ends_with("build-steps.md")),
            "the note exists, so the save succeeds: {saved:?}"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The local store of `config`, and each of its sources down, so that a
    /// writer keeps each record in the log.
    fn local_store_and_sources_down(config: MountConfig) -> mount::SourcesFuture {
        Box::pin(async move {
            let mut local = config.clone();
            local.sources.clear();
            let mut sources = crate::sources::start_all(&local).await?;
            for entry in &config.sources {
                let reason = "the test stops it".to_string();
                sources.record(entry.name.clone(), entry.config.kind(), Err(reason));
            }
            Ok(sources)
        })
    }

    #[tokio::test]
    async fn a_saved_note_goes_in_the_log_of_its_session_or_of_its_store_when_a_source_takes_notes()
    {
        let daemon = TestDaemon::with_sources("notes-log", local_store_and_sources_down);
        let takes = format!(
            "extraction = {{ enabled = true }}\n{}write.notes.namespace = \"/notes/a/\"\n",
            daemon.config("team")
        );
        daemon.registry.create("team".into(), takes).await.unwrap();
        let plain = daemon.notes_config("plain", true);
        daemon.registry.create("plain".into(), plain).await.unwrap();
        daemon.settled("team").await;
        daemon.settled("plain").await;
        let save = |mount: &str, session: Option<&str>| {
            crate::control::server::note_save(
                &daemon.registry,
                mount.into(),
                "Build steps".into(),
                "## Key facts\n- a fact".into(),
                session.map(|id| SessionId::try_from(id).unwrap()),
            )
        };

        let saved = [
            save("team", Some("s-1")).await,
            save("team", None).await,
            save("plain", Some("s-1")).await,
        ];

        let home = &daemon.home;
        let store = std::fs::read_to_string(home.mount_store_id_file("team")).unwrap();
        let notes_in = |mount: &str, stream: &str| -> Vec<String> {
            let log = home
                .mount_dir(mount)
                .join("streams")
                .join(stream)
                .join("log");
            let Ok(files) = std::fs::read_dir(log) else {
                return Vec::new();
            };
            files
                .map(|file| std::fs::read(file.unwrap().path()).unwrap())
                .map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
                .map(|record| record["note"]["name"].as_str().unwrap().to_string())
                .collect()
        };
        let (session, no_session) = (notes_in("team", "s-1"), notes_in("team", &store));
        let plain = notes_in("plain", "s-1");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
        assert!(saved.iter().all(Result::is_ok), "{saved:?}");
        assert_eq!(session, ["s-1/build-steps"]);
        assert_eq!(
            no_session,
            ["build-steps"],
            "a note with no session goes in the log of its store"
        );
        assert!(
            plain.is_empty(),
            "a mount with no source that takes notes appends no note: {plain:?}"
        );
    }

    #[tokio::test]
    async fn a_note_save_on_a_mount_without_extraction_is_refused_and_writes_nothing() {
        let daemon = TestDaemon::with_local_store("notes-reset-off");
        let config = daemon.notes_config("team", false);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;

        let saved = crate::control::server::note_save(
            &daemon.registry,
            "team".into(),
            "Build steps".into(),
            "## Key facts\n- a fact".into(),
            Some(SessionId::try_from("s-1").unwrap()),
        )
        .await;

        let memories = daemon.mount_point("team").join("local/memories");
        let (notes, count) = (
            memories.exists(),
            daemon.home.mount_dir("team").join("streams/s-1").exists(),
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            saved
                .as_ref()
                .is_err_and(|error| error.contains("`[extraction]`")),
            "{saved:?}"
        );
        assert!(!notes, "a mount without extraction has no notes folder");
        assert!(!count, "a refused save keeps no count");
    }

    #[tokio::test]
    async fn a_turn_end_of_claude_counts_and_only_its_next_tool_end_asks() {
        let daemon = TestDaemon::with_local_store("notes-turn-end");
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let payload = session_with_tokens(&daemon.root, 45_000);

        let stop = daemon
            .registry
            .queue("team".into(), capture(payload.clone()))
            .await;
        let next = daemon
            .registry
            .queue("team".into(), tool_end(payload))
            .await;

        assert_eq!(stop, Ok(TAKEN), "Claude Code gets no request at a stop");
        assert!(requested(&next), "{next:?}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A start of the sources that never ends, so the mount stays starting.
    fn never_started(_config: MountConfig) -> mount::SourcesFuture {
        Box::pin(std::future::pending())
    }

    #[tokio::test]
    async fn a_tool_end_for_a_starting_mount_asks_for_nothing() {
        let daemon = TestDaemon::with_sources("notes-starting", never_started);
        let config = daemon.notes_config("team", true);
        daemon.registry.create("team".into(), config).await.unwrap();
        let payload = session_with_tokens(&daemon.root, 45_000);

        let phase = daemon.registry.mounts().get("team").map(MountHandle::phase);
        let queued = daemon
            .registry
            .queue("team".into(), tool_end(payload))
            .await;

        assert!(matches!(phase, Some(Phase::Starting)));
        assert_eq!(
            queued,
            Ok(SKIPPED),
            "a starting mount refuses the note that a request asks for"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_capture_for_a_mount_without_extraction_asks_for_nothing_and_counts_nothing() {
        let daemon = TestDaemon::with_local_store("notes-off");
        let config = daemon.notes_config("team", false);
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        let payload = session_with_tokens(&daemon.root, 45_000);

        let queued = daemon
            .registry
            .queue("team".into(), capture(payload.clone()))
            .await;
        let counted = daemon
            .registry
            .queue("team".into(), tool_end(payload))
            .await;

        assert_eq!(queued, Ok(TAKEN));
        assert_eq!(counted, Ok(SKIPPED), "a tool end asks for nothing");
        let stream = daemon.home.mount_dir("team").join("streams/s-1");
        assert!(
            stream.join("transcript.json").is_file(),
            "the turn is captured"
        );
        assert!(
            !stream.join("notes.json").exists(),
            "a read with extraction off writes no count"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_mount_that_is_not_ready_refuses_a_note_and_names_its_state() {
        let daemon = TestDaemon::new("notes-not-ready");
        let config = templated_config(&daemon, "team");
        daemon.registry.create("team".into(), config).await.unwrap();

        let write = |name: &str| {
            crate::control::server::note_save(
                &daemon.registry,
                name.into(),
                "Build steps".into(),
                "## Key facts\n- a fact".into(),
                None,
            )
        };
        let pending = write("team").await.unwrap_err();
        let missing = write("other").await.unwrap_err();

        assert!(
            pending.contains("is pending_config_resolution"),
            "{pending}"
        );
        assert!(missing.contains("no mount named \"other\""), "{missing}");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn the_start_of_a_mount_is_routed_to_its_mount() {
        let daemon = TestDaemon::new("route-start");
        let _watch = daemon.watched();

        daemon.create("team").await.unwrap();
        daemon.settled("team").await;

        assert_eq!(daemon.recorders.unrouted(), 0);
        assert!(
            daemon.recorders.unlabelled() > 0,
            "the hydration made requests, and they found their mount"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_task_that_the_mount_runs_for_a_control_request_is_routed_to_its_mount() {
        let daemon = TestDaemon::new("route-ask");
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let before = daemon.recorders.unlabelled();
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();

        mount
            .ask(|mount| async move {
                let spec = mount.sources.first().ok_or("no source")?;
                spec.source
                    .get(&"note".into())
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
            .await
            .unwrap();

        assert_eq!(daemon.recorders.unrouted(), 0);
        assert_eq!(daemon.recorders.unlabelled(), before + 1);
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_write_back_send_is_routed_to_its_mount() {
        let daemon = TestDaemon::new("route-sync");
        let _watch = daemon.watched();
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        daemon.settled("team").await;
        let before = daemon.recorders.unlabelled();

        let batch = ingest_batch("to the writer");
        assert_eq!(
            daemon
                .registry
                .queue("team".into(), Turn::Ingest(batch))
                .await,
            Ok(TAKEN)
        );
        let mount_point = daemon.mount_point("team");
        let sent = async {
            while received(&mount_point, "memory") < 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("the writer gets the turn");

        assert_eq!(daemon.recorders.unrouted(), 0);
        assert!(
            daemon.recorders.unlabelled() > before,
            "the send is a request of the mount"
        );
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The hydration of a mount and the write-back of a turn are not operations,
    /// but their requests are counted, each with the kind and the name of its
    /// source: a real source makes a `call` span above each request.
    #[tokio::test]
    async fn the_requests_of_a_hydration_and_of_a_write_back_are_counted_with_their_source() {
        use stash_backend::stub::{StubEndpoint, StubResponse};
        // SAFETY: only this test reads this variable.
        unsafe { std::env::set_var("STASH_TEST_LABELLED_TOKEN", "ey-test") };
        let stub = StubEndpoint::serving(vec![
            StubResponse::json(
                serde_json::json!({ "memoryRecordSummaries": [] })
            );
            60
        ])
        .await;
        let daemon = TestDaemon::with_sources("labelled", mount::start_sources);
        let _watch = daemon.watched();
        let config = format!(
            "{}endpoint = \"{}/stashmem\"\nauth = {{ bearer = {{ env = \
             \"STASH_TEST_LABELLED_TOKEN\" }} }}\nwrite.trajectory.actor = \"actor-1\"\n",
            daemon.config("team").replace("auth = { sigv4 = {} }\n", ""),
            stub.base_url(),
        );
        daemon.registry.create("team".into(), config).await.unwrap();
        daemon.settled("team").await;
        daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("to the service")))
            .await
            .unwrap();
        let sent = async {
            while !stub
                .requests()
                .iter()
                .any(|request| request.path.ends_with("/events"))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), sent)
            .await
            .expect("the writer sends the turn");
        // The stub has the request, but the request counts when its answer is read.
        // A stop before that drops the request span, so wait until the writer has
        // moved past the turn.
        let queue = Queue::new(daemon.home.mount_dir("team"));
        let finished = async {
            loop {
                // A writer has a folder only after a failed send, so name it.
                let writers = ["memory".to_owned()];
                if UnsentWrites::count(&queue, Some(&writers)).unwrap().queued == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), finished)
            .await
            .expect("the writer finishes the send");

        let (home, recorders) = (daemon.home.clone(), daemon.recorders.clone());
        let root = daemon.stop().await;

        let lines = stash_telemetry::testing::read_lines(&home.mount_metrics_file("team"));
        let snapshot = stash_telemetry::testing::parse_line(lines.last().unwrap());
        for api in ["ListMemoryRecords", "CreateEvent"] {
            let counted = stash_telemetry::testing::points(&snapshot, "stash.backend.requests")
                .into_iter()
                .filter(|(attributes, _)| {
                    attributes.get("stash.source.kind").map(String::as_str)
                        == Some("agentcore-memory")
                        && attributes.get("stash.source.name").map(String::as_str) == Some("memory")
                        && attributes.get("stash.source.operation").map(String::as_str) == Some(api)
                })
                .map(|(_, count)| count)
                .sum::<u64>();
            assert!(counted >= 1, "{api} is counted with its source: {lines:?}");
        }
        assert_eq!(
            recorders.unlabelled(),
            0,
            "every request has a source label"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The start of the first mount of each name panics; a later one works.
    fn panicking_once(config: MountConfig) -> mount::SourcesFuture {
        static PANICKED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
        let first = {
            let mut seen = PANICKED.lock().unwrap();
            let first = !seen.contains(&config.mount_point);
            seen.push(config.mount_point.clone());
            first
        };
        if first {
            return Box::pin(async { panic!("the start of the source panics") });
        }
        fake_sources(config)
    }

    #[tokio::test]
    async fn an_actor_that_panics_leaves_no_recorder_and_a_create_of_the_same_name_works() {
        let daemon = TestDaemon::with_sources("panics", panicking_once);
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while daemon.recorders.holds("team")
                || !matches!(daemon.mount_phase("team"), Some(Phase::Failed(_)))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the actor ended, and its recorder is out of the map");

        // A mount whose actor ended is deleted, and then created again.
        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();
        daemon.create("team").await.unwrap();

        assert!(matches!(
            daemon.settled("team").await,
            Some(Phase::Ready { .. })
        ));
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_operation_dropped_by_a_time_limit_is_one_5xx_in_the_file_of_its_mount() {
        let daemon = TestDaemon::new("dropped");
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let mount = daemon.registry.mounts().get("team").cloned().unwrap();

        mount
            .ask(|_| async {
                let span = stash_backend::operation_span("search");
                let waiting = std::future::pending::<()>().instrument(span);
                let _ = tokio::time::timeout(Duration::from_millis(20), waiting).await;
                Ok(())
            })
            .await
            .unwrap();

        assert_eq!(daemon.recorders.dropped(), 1);
        let home = daemon.home.clone();
        let root = daemon.stop().await;
        let lines = stash_telemetry::testing::read_lines(&home.mount_metrics_file("team"));
        let snapshot = stash_telemetry::testing::parse_line(lines.last().unwrap());
        assert_eq!(
            stash_telemetry::testing::value(
                &snapshot,
                "stash.operation.requests",
                &[
                    ("stash.operation", "search"),
                    ("stash.response.class", "5xx")
                ]
            ),
            Some(1)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_search_that_the_source_refuses_ends_its_operation_with_the_kind_of_the_source() {
        let daemon = TestDaemon::new("search-kind");
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let key = (daemon.mount_point("team"), "memory".to_string());
        STARTED
            .lock()
            .unwrap()
            .get(&key)
            .expect("the source started")
            .fail_next_searches(1);

        let failed = crate::control::server::search(
            &daemon.registry,
            "team",
            "remembered".into(),
            vec![format!("/{SOURCE_ROOT}")],
            NonZeroUsize::MIN,
            None,
        )
        .await;

        assert!(failed.unwrap_err().contains("search failed"));
        let home = daemon.home.clone();
        let root = daemon.stop().await;
        let lines = stash_telemetry::testing::read_lines(&home.mount_metrics_file("team"));
        let snapshot = stash_telemetry::testing::parse_line(lines.last().unwrap());
        let class = |class: &str| {
            stash_telemetry::testing::value(
                &snapshot,
                "stash.operation.requests",
                &[
                    ("stash.operation", "search"),
                    ("stash.response.class", class),
                ],
            )
        };
        assert_eq!(
            class("5xx"),
            Some(1),
            "unavailable is a 5xx, and not a validation"
        );
        assert_eq!(class("4xx"), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_search_whose_second_path_fails_still_counts_what_the_first_path_returned() {
        let daemon = TestDaemon::new("search-partial");
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;

        let failed = crate::control::server::search(
            &daemon.registry,
            "team",
            "remembered".into(),
            vec![format!("/{SOURCE_ROOT}"), "/nowhere".into()],
            NonZeroUsize::MIN,
            None,
        )
        .await;

        assert!(failed.unwrap_err().contains("/nowhere"));
        let home = daemon.home.clone();
        let root = daemon.stop().await;
        let lines = stash_telemetry::testing::read_lines(&home.mount_metrics_file("team"));
        let snapshot = stash_telemetry::testing::parse_line(lines.last().unwrap());
        let value = |metric: &str, wanted: &[(&str, &str)]| {
            stash_telemetry::testing::value(&snapshot, metric, wanted)
        };
        assert_eq!(
            value("stash.content.retrieved", &[("stash.operation", "search")]),
            Some(b"remembered".len() as u64)
        );
        assert_eq!(
            value(
                "stash.operation.requests",
                &[
                    ("stash.operation", "search"),
                    ("stash.response.class", "4xx")
                ]
            ),
            Some(1)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_daemon_stop_with_a_send_in_flight_adds_no_error_to_the_last_snapshot() {
        let daemon = TestDaemon::new("stop-sends");
        let _watch = daemon.watched();
        let mount_point = daemon.mount_point("team");
        std::fs::create_dir_all(&daemon.root).unwrap();
        std::fs::write(mount_point.with_extension("hang"), b"").unwrap();
        let writable = daemon.writable_config("team");
        daemon
            .registry
            .create("team".into(), writable)
            .await
            .unwrap();
        daemon.settled("team").await;
        let queued = daemon
            .registry
            .queue("team".into(), Turn::Ingest(ingest_batch("never answered")));
        assert_eq!(queued.await, Ok(TAKEN));
        let started = async {
            while sends_started(&mount_point, "memory") < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), started)
            .await
            .expect("the writer starts the send");

        // The test source makes no `call` span, so a request that reaches the layer
        // while its recorder is in the map is counted as unlabelled.
        let (recorders, before) = (daemon.recorders.clone(), daemon.recorders.unlabelled());
        let root = daemon.stop().await;

        assert_eq!(
            recorders.unlabelled(),
            before,
            "the stop dropped the send after the recorder was out of the map"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn work_that_a_stop_drops_adds_no_point() {
        let daemon = TestDaemon::with_sources("stop-drops", waiting_sources);
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        assert!(matches!(daemon.mount_phase("team"), Some(Phase::Starting)));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !WAITING.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the start waits inside its span");

        let home = daemon.home.clone();
        let recorders = daemon.recorders.clone();
        let root = daemon.stop().await;

        assert_eq!(recorders.dropped(), 0, "the stop dropped the hydration");
        let lines = stash_telemetry::testing::read_lines(&home.mount_metrics_file("team"));
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("stash.operation.requests")),
            "{lines:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_plain_delete_keeps_the_metrics_file_and_a_removing_delete_takes_it_with_the_folder()
    {
        let daemon = TestDaemon::new("delete-metrics");
        let _watch = daemon.watched();
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        let file = daemon.home.mount_metrics_file("team");
        crate::control::server::search(
            &daemon.registry,
            "team",
            "remembered".into(),
            vec![format!("/{SOURCE_ROOT}")],
            NonZeroUsize::MIN,
            None,
        )
        .await
        .unwrap();
        daemon
            .registry
            .delete("team".into(), DeleteData::Keep)
            .await
            .unwrap();

        let kept = stash_telemetry::testing::read_lines(&file);
        assert!(
            !kept.is_empty(),
            "the last snapshot is written before the stop ends"
        );
        assert!(file.is_file(), "a plain delete keeps the metrics");
        assert!(!daemon.recorders.holds("team"), "no recorder is left");
        daemon.create("team").await.unwrap();
        daemon.settled("team").await;
        daemon
            .registry
            .delete("team".into(), DeleteData::Remove(Force::No))
            .await
            .unwrap();
        assert!(!daemon.home.mount_dir("team").exists());
        assert!(!daemon.recorders.holds("team"), "no recorder is left");
        let root = daemon.stop().await;
        std::fs::remove_dir_all(root).unwrap();
    }
}
