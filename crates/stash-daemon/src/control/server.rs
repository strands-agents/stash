//! The server side of the control channel: [`ControlServer`] accepts
//! connections on the daemon's socket, parses each request, and dispatches it.
//! `create` and `delete` go to the registry. A search goes to the actor of its
//! mount, and never waits for the registry.

use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{
    CallResult, Command, CompactRequest, ControlRequest, ControlResponse, DeleteResult, FileCount,
    MAX_REQUEST_BYTES, MountMap, MountResponse, MountStatus, MountUsage, PROTOCOL_VERSION,
    SearchResult, SourceUsage, UsageAnalyticsRequest,
};
use crate::mount::{Mount, MountHandle, Phase};
use crate::registry::{Queued, Registry, Turn};
use crate::usage_analytics::Environment;
use crate::{hydration, notes, search, telemetry, tools, workspace};
use stash_backend::SessionId;
use stash_telemetry::Operation;

pub(crate) struct ControlServer {
    listener: UnixListener,
    registry: Registry,
}

impl ControlServer {
    pub(crate) fn new(listener: UnixListener, registry: Registry) -> Self {
        Self { listener, registry }
    }

    /// Accept control connections until shutdown, then join every admitted
    /// request before returning.
    pub(crate) async fn run(self, shutdown: CancellationToken) {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = result {
                        tracing::error!("control connection task failed: {error}");
                    }
                }
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let shutdown = shutdown.clone();
                        let registry = self.registry.clone();
                        connections.spawn(async move {
                            if let Err(e) = serve_conn(stream, &shutdown, &registry).await {
                                tracing::error!("control connection failed: {e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("control accept failed: {e}"),
                },
            }
        }
        while let Some(result) = connections.join_next().await {
            if let Err(error) = result {
                tracing::error!("control connection task failed: {error}");
            }
        }
    }
}

async fn serve_conn(
    mut stream: UnixStream,
    shutdown: &CancellationToken,
    registry: &Registry,
) -> io::Result<()> {
    let (read_half, mut write_half) = stream.split();

    let mut line = String::new();
    let mut reader = BufReader::new(read_half.take(MAX_REQUEST_BYTES));
    let read = tokio::select! {
        result = reader.read_line(&mut line) => result?,
        () = shutdown.cancelled() => return Ok(()),
    };
    if read == 0 {
        tracing::debug!("control client connected and closed without a request");
        return Ok(());
    }

    let (response, stop) = match serde_json::from_str::<ControlRequest>(&line) {
        Ok(request) => dispatch(request, registry).await,
        Err(e) => (
            ControlResponse::Err {
                message: format!("malformed request: {e}"),
            },
            false,
        ),
    };

    let mut body = match serde_json::to_vec(&response) {
        Ok(body) => body,
        Err(e) => {
            tracing::error!("could not encode control response: {e}");
            return Ok(());
        }
    };
    body.push(b'\n');
    write_half.write_all(&body).await?;
    write_half.shutdown().await?;

    // Trip shutdown only after the `Ok` is flushed: firing it earlier races
    // the daemon dropping the runtime, so the client could see a closed
    // connection instead of its response.
    if stop {
        shutdown.cancel();
    }
    Ok(())
}

async fn dispatch(request: ControlRequest, registry: &Registry) -> (ControlResponse, bool) {
    if request.version != PROTOCOL_VERSION {
        let message = format!(
            "protocol version {} is not supported (daemon speaks {PROTOCOL_VERSION}); \
             the client and daemon binaries differ",
            request.version
        );
        return (ControlResponse::Err { message }, false);
    }
    // The shutdown itself is deferred to the caller, post-flush.
    let stop = matches!(request.command, Command::Shutdown);
    (respond(request.command, registry).await, stop)
}

/// The answer to `Ping`: the protocol version, and the version of this daemon.
fn pong() -> ControlResponse {
    ControlResponse::Pong {
        version: PROTOCOL_VERSION,
        daemon_version: Some(env!("CARGO_PKG_VERSION").to_string()),
    }
}

pub(crate) async fn respond(command: Command, registry: &Registry) -> ControlResponse {
    if let Some((name, integration)) = command.integration() {
        registry.integration_active(name, integration);
    }
    match command {
        Command::Ping => pong(),
        Command::Shutdown => ControlResponse::Ok,
        Command::CreateMount {
            name,
            configuration,
        } => answer(registry.create(name, configuration).await, |result| {
            ControlResponse::Create { result }
        }),
        Command::Bind { name, values } => answer(registry.bind(name, values).await, |unbound| {
            ControlResponse::Bound { unbound }
        }),
        Command::DeleteMount { name, data } => {
            answer(registry.delete(name, data).await, |outcome| match outcome {
                DeleteResult::Deleted(attached) => ControlResponse::Deleted { attached },
                DeleteResult::Refused(unsent) => ControlResponse::DeleteRefused { unsent },
            })
        }
        Command::SetWorkspace { scope, route } => {
            answer(registry.set_workspace(scope, route).await, |()| {
                ControlResponse::Ok
            })
        }
        Command::ListMounts => list_mounts(registry),
        Command::Status { selector, .. } => status(registry, selector).await,
        Command::Search {
            name,
            query,
            paths,
            top_k,
            session,
        } => match NonZeroUsize::new(top_k) {
            None => ControlResponse::Err {
                message: "top_k must be at least 1".to_string(),
            },
            Some(top_k) => answer(
                search(registry, &name, query, paths, top_k, session).await,
                |results| ControlResponse::SearchResults { results },
            ),
        },
        Command::Capture {
            name,
            harness,
            payload,
            event,
        } => {
            let turn = Turn::Capture {
                harness,
                payload,
                event,
            };
            answer(registry.queue(name, turn).await, queued)
        }
        Command::Ingest { name, batch, .. } => {
            answer(registry.queue(name, Turn::Ingest(batch)).await, queued)
        }
        Command::NoteSave {
            name,
            topic,
            body,
            session,
        } => answer(
            note_save(registry, name, topic, body, session).await,
            |(path, replaced)| ControlResponse::NoteSaved { path, replaced },
        ),
        Command::Tools { name, source } => {
            answer(tool_list(registry, name, source).await, |listed| listed)
        }
        Command::Call {
            name,
            source,
            tool,
            input,
        } => answer(
            tool_call(registry, name, source, tool, input).await,
            |result| ControlResponse::Called { result },
        ),
        Command::HydrateWorkspace { name, workspace } => {
            answer(hydrate_workspace(registry, name, workspace), |()| {
                ControlResponse::Ok
            })
        }
        Command::Update { name, config, base } => {
            answer(registry.update(name, config, base).await, |()| {
                ControlResponse::Updated
            })
        }
        Command::Compact(request) => compact(registry, request).await,
        Command::UsageAnalytics(request) => usage_analytics(registry, request).await,
        Command::MountMap { selector } => ControlResponse::MountMaps {
            maps: mount_maps(registry, selector).await,
        },
    }
}

fn list_mounts(registry: &Registry) -> ControlResponse {
    ControlResponse::Mounts {
        mounts: registry
            .mounts()
            .iter()
            .map(|(name, mount)| response_for(name, mount))
            .collect(),
    }
}

async fn usage_analytics(registry: &Registry, request: UsageAnalyticsRequest) -> ControlResponse {
    let environment = Environment {
        do_not_track: request.do_not_track,
        ci: request.ci,
    };
    answer(
        registry.usage_analytics(environment, request.set).await,
        |recorded| ControlResponse::UsageAnalytics { recorded },
    )
}

fn queued(Queued { queued, request }: Queued) -> ControlResponse {
    ControlResponse::Queued { queued, request }
}

fn answer<T>(result: Result<T, String>, ok: impl FnOnce(T) -> ControlResponse) -> ControlResponse {
    match result {
        Ok(value) => ok(value),
        Err(message) => ControlResponse::Err { message },
    }
}

fn mount_named(registry: &Registry, name: &str) -> Result<MountHandle, String> {
    registry.mounts().get(name).cloned().ok_or_else(|| {
        format!("no mount named {name:?} is serving (use `stash ls` to list mounts)")
    })
}

/// Give `task` to the actor of mount `name`, and wait for its answer.
async fn on_mount<T, F, Fut>(registry: &Registry, name: &str, task: F) -> Result<T, String>
where
    F: FnOnce(Arc<Mount>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, String>> + Send + 'static,
    T: Send + 'static,
{
    mount_named(registry, name)?.ask(task).await
}

/// Warm mount `name` from the prose of `workspace` on a task of its own,
/// because the searches are backend calls and the caller does not use their
/// result. Only a name that names no mount is an error. A mount that is not
/// serving, a folder with no prose, or a backend that fails gives a colder
/// first turn, and `attach` does not fail. A request with no name warms
/// nothing, because `attach` and the hooks always name the mount.
fn hydrate_workspace(
    registry: &Registry,
    name: Option<String>,
    workspace: String,
) -> Result<(), String> {
    let Some(name) = name else {
        return Ok(());
    };
    let mount = mount_named(registry, &name)?;
    tokio::spawn(async move {
        let root = PathBuf::from(workspace);
        let scanned = root.clone();
        let queries =
            match tokio::task::spawn_blocking(move || workspace::queries_from(&scanned)).await {
                Ok(queries) if !queries.is_empty() => queries,
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(
                        "workspace hydration: reading {} panicked: {error}",
                        root.display()
                    );
                    return;
                }
            };
        let asked = queries.len();
        match mount
            .ask(move |mount| async move { Ok(hydration::warm(&mount, &queries).await) })
            .await
        {
            Ok(placed) => tracing::info!(
                "workspace hydration: {asked} queries from {} put {placed} records in {name:?}",
                root.display()
            ),
            Err(why) => tracing::info!("workspace hydration: not warming {name:?}: {why}"),
        }
    });
    Ok(())
}

/// The digest of mount `selector`, or of each mount. A mount that is not
/// serving has nothing warm yet. That is a true answer for a session that
/// starts, so it is an empty digest and not an error.
pub(crate) async fn mount_maps(registry: &Registry, selector: Option<String>) -> Vec<MountMap> {
    let mounts = registry.mounts();
    let named: Vec<(&String, &MountHandle)> = match &selector {
        Some(name) => mounts.get_key_value(name).into_iter().collect(),
        None => mounts.iter().collect(),
    };
    let mut digests = Vec::with_capacity(named.len());
    for (name, mount) in named {
        let hydration::Current { sources, words } = mount
            .ask(|mount| async move { Ok(hydration::current(&mount).await) })
            .await
            .unwrap_or_default();
        digests.push(MountMap {
            name: name.clone(),
            mount_point: mount.mount_point.display().to_string(),
            sources,
            words,
        });
    }
    digests
}

async fn tool_list(
    registry: &Registry,
    name: String,
    source: Option<String>,
) -> Result<ControlResponse, String> {
    on_mount(registry, &name.clone(), move |mount| async move {
        let source = source.as_deref();
        let tools = tools::list(&mount.sources, &mount.config.mount_point, &name, source)?;
        let instructions = tools::instructions(&mount.sources, source);
        Ok(ControlResponse::Tools {
            tools,
            instructions,
        })
    })
    .await
}

pub(crate) async fn tool_call(
    registry: &Registry,
    name: String,
    source: String,
    tool: String,
    input: serde_json::Value,
) -> Result<CallResult, String> {
    on_mount(registry, &name.clone(), move |mount| async move {
        telemetry::operated(Operation::ToolCall, async {
            let called = tools::call(
                &mount.sources,
                &mount.files,
                &mount.dir,
                &name,
                &source,
                &tool,
                &input,
            )
            .await?;
            telemetry::record(
                &mount.recorder,
                &mount.labels,
                Operation::ToolCall,
                &[called.content],
            );
            Ok(called.result)
        })
        .await
    })
    .await
}

pub(crate) async fn compact(registry: &Registry, request: CompactRequest) -> ControlResponse {
    let CompactRequest {
        name,
        target_percent,
        older_than_secs,
    } = request;
    let compacted = match (target_percent, older_than_secs) {
        (Some(_), Some(_)) => Err("give a target percent or an age, not both".to_string()),
        (None, Some(secs)) => {
            let older_than = Duration::from_secs(secs);
            on_mount(registry, &name, move |mount| async move {
                stash_core::prune(&mount.files, &mount.dir, older_than).await
            })
            .await
        }
        (_, None) => {
            on_mount(registry, &name, move |mount| async move {
                stash_core::compact(&mount.files, &mount.dir, target_percent).await
            })
            .await
        }
    };
    answer(compacted, |compacted| ControlResponse::Compacted {
        compacted,
    })
}

/// Save the note `topic` of `session` in mount `name`, which must be ready,
/// give it to the writers of the mount that take notes, and give the absolute
/// path of the note and whether the save replaced a file. The note count of
/// `session` starts again.
pub(crate) async fn note_save(
    registry: &Registry,
    name: String,
    topic: String,
    body: String,
    session: Option<SessionId>,
) -> Result<(String, bool), String> {
    let mount = mount_named(registry, &name)?;
    let phase = mount.phase();
    if !matches!(phase, Phase::Ready { .. }) {
        return Err(format!(
            "mount {name:?} is {}, so it takes no note; run `stash status {name}`",
            phase.state()
        ));
    }
    let saved = session.clone();
    let (path, replaced, copy) = mount
        .ask(move |mount| async move { notes::save(&mount, &topic, &body, session).await })
        .await?;
    // shortcut: a crash between the save and the append keeps the note only in
    // the mount until its next save; if such a loss shows, append the record
    // first and make the local store a consumer of the log.
    registry
        .note_saved(name, saved, copy)
        .await
        .map_err(|error| {
            format!("the note {path} is saved, but no source gets it ({error}); save it again")
        })?;
    Ok((path, replaced))
}

pub(crate) async fn search(
    registry: &Registry,
    name: &str,
    query: String,
    paths: Vec<String>,
    top_k: NonZeroUsize,
    session: Option<SessionId>,
) -> Result<Vec<SearchResult>, String> {
    on_mount(registry, name, move |mount| async move {
        telemetry::operated(Operation::Search, async {
            let answered = search::run_search(
                &mount.sources,
                &mount.files,
                &query,
                &paths,
                top_k,
                &mount.dir,
                mount.store.as_deref().zip(session.as_ref()),
            )
            .await
            .map_err(|failed| {
                telemetry::record(
                    &mount.recorder,
                    &mount.labels,
                    Operation::Search,
                    &failed.content,
                );
                telemetry::Classified {
                    kind: failed.kind,
                    message: failed.message,
                }
            })?;
            telemetry::record(
                &mount.recorder,
                &mount.labels,
                Operation::Search,
                &answered.content,
            );
            Ok(answered.results)
        })
        .await
    })
    .await
}

pub(crate) async fn status(registry: &Registry, selector: String) -> ControlResponse {
    let mount = registry.mounts().get(&selector).cloned();
    // Only a serving mount runs an engine, so a mount in another phase refuses
    // the ask and shows no paused writer.
    let paused_writers = match &mount {
        Some(mount) => mount
            .ask(|mount| async move { Ok(mount.sync.paused()) })
            .await
            .unwrap_or_default(),
        None => BTreeMap::new(),
    };
    // The same holds for the usage: only a serving mount has an index.
    let usage = match &mount {
        Some(mount) => mount
            .ask(|mount| async move {
                Ok(mount
                    .files
                    .lock()
                    .await
                    .as_ref()
                    .map(stash_core::Index::stats))
            })
            .await
            .ok()
            .flatten()
            .map(mount_usage),
        None => None,
    };
    let sources = match &mount {
        Some(mount) => mount
            .ask(|mount| async move { Ok(mount.source_states.clone()) })
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    // A snapshot: `status` must not wait behind a `delete` that drains.
    let attached = registry.attached(&selector);
    ControlResponse::Status {
        status: Box::new(MountStatus {
            mount: mount.as_ref().map(|mount| response_for(&selector, mount)),
            paused_writers,
            usage,
            daemon_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            sources,
            attached,
        }),
    }
}

fn mount_usage(stats: stash_core::Stats) -> MountUsage {
    let count = |count: stash_core::FileCount| FileCount {
        files: count.files,
        bytes: count.bytes,
    };
    MountUsage {
        sources: stats
            .sources
            .into_iter()
            .map(|source| SourceUsage {
                root: source.root.to_string(),
                count: count(source.files),
            })
            .collect(),
        stash: count(stats.stash),
        cache_bytes: stats.cache_bytes,
        cache_max_bytes: stats.cache_max_bytes,
    }
}

fn response_for(name: &str, mount: &MountHandle) -> MountResponse {
    let phase = mount.phase();
    MountResponse {
        name: name.to_owned(),
        mount_point: mount.mount_point.display().to_string(),
        running: matches!(phase, Phase::Ready { .. }),
        uptime_seconds: match &phase {
            Phase::Ready { since } => since.elapsed().as_secs_f64(),
            _ => 0.0,
        },
        state: phase.state(),
        unbound: match &phase {
            Phase::Pending(unbound) => unbound.clone(),
            _ => Vec::new(),
        },
        error: match phase {
            Phase::Failed(reason) => Some(reason),
            _ => None,
        },
    }
}
