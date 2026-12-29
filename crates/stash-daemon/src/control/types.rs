//! The wire types both sides of the control socket speak.

use serde::{Deserialize, Serialize};
use stash_backend::SessionId;
use stash_sync::Harness;

pub use crate::state::{Scope, WorkspaceRoute};
pub use crate::usage_analytics::{Analytics, Recorded};
pub use stash_core::Compacted;
pub use stash_sync::{IngestBatch, UnsentWrites};

/// Wire-format version. Bumped on any incompatible change to the types below.
pub const PROTOCOL_VERSION: u32 = 2;

/// The error of a mount whose actor no longer exists, as when it panicked or was aborted.
pub const ACTOR_GONE: &str = "the actor of the mount no longer exists";

/// Cap on a single control request line, to bound what a connection can buffer.
/// An `Ingest` batch is the largest request: up to 8 MiB of escaped JSON.
pub const MAX_REQUEST_BYTES: u64 = 9 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ControlRequest {
    pub version: u32,
    pub command: Command,
}

/// An agent framework that reads a mount without `attach`. The `--source` of
/// its hooks names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Integration {
    Langgraph,
    Strands,
    /// A name that a newer CLI sends. Its request is still answered, and counts
    /// nothing.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Command {
    /// Admit a mount under `name`, built from a validated TOML configuration.
    ///
    /// The configuration travels as text rather than as a path: the daemon's cwd
    /// is not the client's, and the daemon persists the same bytes the client
    /// validated — not whatever that path holds by the time the daemon reads it.
    CreateMount { name: String, configuration: String },
    /// Stop and forget the mount named `name`. `data` says whether its files
    /// and its folder stay, or go with the unsent writes that it may discard.
    DeleteMount { name: String, data: DeleteData },
    /// Attach `scope` to the mount that `route` names, or detach it when
    /// `route` is `None`.
    SetWorkspace {
        scope: Scope,
        route: Option<WorkspaceRoute>,
    },
    /// Give the template variables of mount `name` these values. The mount
    /// starts when the last variable has a value.
    Bind {
        name: String,
        values: std::collections::BTreeMap<String, String>,
    },
    /// Warm a serving mount from the prose in `workspace`'s root, so an agent
    /// working there does not start cold on the subject of every question it is
    /// about to ask.
    ///
    /// `name` selects the mount; `None` warms every serving mount, which is what
    /// a caller who knows a directory but not a mount asks for. The directory
    /// travels rather than the queries it yields: the daemon owns the derivation,
    /// so the rules stay in one place however the workspace was learned.
    ///
    /// Answered as soon as the request is understood, not once the warming is
    /// done — the searches are backend round-trips, and no caller should wait on
    /// them to find out whether its own work succeeded.
    HydrateWorkspace {
        name: Option<String>,
        workspace: String,
    },
    /// Every mount this daemon supervises.
    ListMounts,
    /// One mount in detail, selected by name.
    Status {
        selector: String,
        /// The integration that sends the request. A daemon that predates the
        /// field ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integration: Option<Integration>,
    },
    /// Search one mount's live router. `name` selects the supervised mount (like
    /// every other command); `paths` scope the search within it. No hit is a
    /// note that the mount saved in `session`.
    Search {
        name: String,
        query: String,
        paths: Vec<String>,
        top_k: usize,
        #[serde(default)]
        session: Option<SessionId>,
    },
    /// The tools of one serving mount's sources, or of the source named
    /// `source`. The daemon answers from the tool lists that each source took at
    /// its start, so it calls no server.
    Tools {
        name: String,
        source: Option<String>,
    },
    /// Call `tool` of the source named `source` in one serving mount, one
    /// time, with `input`, and write its result into the mount.
    Call {
        name: String,
        source: String,
        tool: String,
        input: serde_json::Value,
    },
    /// What hydration has put in a mount's tree, for a session about to start.
    /// `None` asks about every mount, for a caller that knows a directory rather
    /// than a name.
    MountMap { selector: Option<String> },
    /// Queue one turn of a harness session for the write-back of mount
    /// `name`. The turn is on disk when the daemon answers. A
    /// [`CaptureEvent::ToolEnd`] queues nothing, and only counts.
    Capture {
        name: String,
        harness: Harness,
        payload: serde_json::Value,
        #[serde(default)]
        event: CaptureEvent,
    },
    /// Queue a structured batch for the write-back of mount `name`. The batch
    /// is on disk when the daemon answers.
    Ingest {
        name: String,
        batch: IngestBatch,
        /// The integration that sends the batch. A daemon that predates the
        /// field ignores it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integration: Option<Integration>,
    },
    /// Check the note `topic` with `body`, and save it in the local store of
    /// the serving mount `name`, for `session`. The save replaces the note of
    /// the same topic in the folder of `session`, or at the top of the store
    /// with no `session`. The note is in the mount when the daemon answers.
    NoteSave {
        name: String,
        topic: String,
        body: String,
        #[serde(default)]
        session: Option<SessionId>,
    },
    /// Update mount `name` to the config template `config`. `base` is the
    /// update base of the stored config and its bindings that `stash update`
    /// planned from; another base refuses. The daemon stops only this mount,
    /// changes its files and writers, saves `config.toml`, and starts the
    /// mount from it. The answer comes once the mount starts.
    Update {
        name: String,
        config: String,
        base: String,
    },
    /// Remove records of one mount, as [`CompactRequest`] says.
    Compact(CompactRequest),
    /// Record what [`UsageAnalyticsRequest`] reports and asks.
    UsageAnalytics(UsageAnalyticsRequest),
    /// Liveness probe — used by the client to detect a running daemon.
    Ping,
    /// Ask the daemon to stop (after tearing every mount down).
    Shutdown,
}

impl Command {
    /// The mount and the integration of a request that an integration sent.
    /// Usage analytics counts it.
    pub fn integration(&self) -> Option<(&str, Integration)> {
        match self {
            Command::Status {
                selector,
                integration: Some(integration),
            } => Some((selector, *integration)),
            Command::Ingest {
                name,
                integration: Some(integration),
                ..
            } => Some((name, *integration)),
            _ => None,
        }
    }
}

/// Evict the least recently used records of mount `name` until they fill at
/// most `target_percent` of its budget, or its eviction target when it is
/// `None`. With `older_than_secs`, remove instead each record that was last
/// placed (not refreshed) more than that many seconds ago; the two are
/// exclusive. The budget of the mount does not change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactRequest {
    pub name: String,
    #[serde(default)]
    pub target_percent: Option<f64>,
    #[serde(default)]
    pub older_than_secs: Option<u64>,
}

/// The `DO_NOT_TRACK` and `CI` of a command, and, when `set` asks, usage
/// analytics turned off or on. The daemon records the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAnalyticsRequest {
    pub do_not_track: bool,
    pub ci: bool,
    #[serde(default)]
    pub set: Option<Analytics>,
}

/// The hook of a harness that sends a `Capture`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureEvent {
    /// A turn ended: capture it.
    #[default]
    TurnEnd,
    /// A tool call ended: count the new text of the session for the note
    /// requests.
    ToolEnd,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ControlResponse {
    Create {
        result: CreateResult,
    },
    Mounts {
        mounts: Vec<MountResponse>,
    },
    Status {
        // Boxed: `MountStatus` is much larger than the other variants, and
        // keeping it inline would bloat every `ControlResponse` value.
        status: Box<MountStatus>,
    },
    /// Results for a `Search`, one `SearchResult` per requested `--path`.
    SearchResults {
        results: Vec<SearchResult>,
    },
    MountMaps {
        maps: Vec<MountMap>,
    },
    Tools {
        tools: Vec<ToolInfo>,
        /// What the server of a source says about how to use it, by the name
        /// of the source. A source whose server says nothing is not here.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        instructions: std::collections::BTreeMap<String, String>,
    },
    /// The result of a `Call`, written into the mount before this reply.
    Called {
        result: CallResult,
    },
    Pong {
        version: u32,
        /// The version of the daemon that answers.
        #[serde(default)]
        daemon_version: Option<String>,
    },
    /// `DeleteMount` removed the mount. `attached` names the workspaces that
    /// were attached to it: their routes are gone, and the caller removes their
    /// hooks.
    Deleted {
        attached: Vec<AttachedWorkspace>,
    },
    /// The answer to `Bind`: the variables that still have no value.
    Bound {
        unbound: Vec<String>,
    },
    /// `DeleteMount` changed nothing, because the mount has unsent writes that
    /// the request may not discard.
    DeleteRefused {
        unsent: UnsentWrites,
    },
    /// The answer to `Capture` and `Ingest`. `queued` is false when the mount
    /// took nothing: it waits for `bind`. `request` is the request for the
    /// agent of a `Capture` or an `Ingest` when a note is due.
    Queued {
        queued: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<String>,
    },
    /// The answer to `NoteSave`: the absolute filesystem path of the note, and
    /// whether the save replaced a file of the note.
    NoteSaved {
        path: String,
        replaced: bool,
    },
    /// The answer to `UsageAnalytics`: what the daemon recorded.
    UsageAnalytics {
        recorded: Recorded,
    },
    /// The answer to `Compact`.
    Compacted {
        compacted: Compacted,
    },
    /// The answer to `Update`: the mount starts from its new config.
    Updated,
    /// A command with no payload succeeded (e.g. `Shutdown`).
    Ok,
    Err {
        message: String,
    },
}

/// What a `DeleteMount` does with the data of the mount: its files in the
/// mount point, and its folder in the data root with its config, its unsent
/// writes, and its local store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteData {
    /// Keep it, so that a `create` with the same config serves the mount
    /// again. No write is discarded, so nothing refuses the delete.
    Keep,
    /// Remove it. `Force` names the unsent writes that the delete may discard.
    Remove(Force),
}

/// The unsent writes that a `DeleteMount` may discard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Force {
    /// None. Refuse while a write is unsent.
    #[default]
    No,
    /// The writes that failed: each sink's `terminal/`, and the `rejected/`
    /// input. A queued write still refuses the delete.
    Failed,
    /// Every unsent write.
    All,
}

/// What a `DeleteMount` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteResult {
    /// The mount is gone. These workspaces were attached to it.
    Deleted(Vec<AttachedWorkspace>),
    /// Nothing changed, because of these unsent writes.
    Refused(UnsentWrites),
}

/// One workspace that was attached to a mount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedWorkspace {
    pub scope: Scope,
    pub harnesses: Vec<Harness>,
}

/// The result of ensuring that a named mount exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CreateResult {
    /// This request durably configured and admitted a new mount.
    Created,
    /// No mount was created by this request; the same mount already exists and
    /// is serving.
    ExistingReady,
    /// The same mount already exists and is initializing; this request joins it.
    InitializationInProgress,
    /// The same mount had failed; this request moved it back to `starting` and
    /// launched recovery. Its subsequent status is `ready` or `failed`.
    RecoveryStarted,
    /// The same mount already exists, and its config waits for `bind`.
    PendingConfigResolution,
}

/// One mount's externally visible state.
// No `Eq`: `uptime_seconds` is an `f64`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MountResponse {
    pub name: String,
    pub mount_point: String,
    pub running: bool,
    /// Seconds serving — not a `Duration`, to keep the wire format language-neutral.
    pub uptime_seconds: f64,
    pub state: MountState,
    /// The template variables that wait for `bind`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbound: Vec<String>,
    /// Why the mount failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The phase of a mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountState {
    /// The config waits for a value of each variable in `MountResponse::unbound`.
    PendingConfigResolution,
    Starting,
    Ready,
    /// `MountResponse::error` says why.
    Failed,
}

impl MountState {
    pub fn as_str(self) -> &'static str {
        match self {
            MountState::PendingConfigResolution => "pending_config_resolution",
            MountState::Starting => "starting",
            MountState::Ready => "ready",
            MountState::Failed => "failed",
        }
    }
}

impl std::fmt::Display for MountState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One mount in detail: the daemon's view of it, and what only the daemon
/// knows of its write-back. The CLI counts the queue on disk itself.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MountStatus {
    /// `None` when the daemon supervises no mount by that name.
    pub mount: Option<MountResponse>,
    /// Each writer of a serving mount that has streams waiting to send again,
    /// or whose source did not start, and why.
    #[serde(default)]
    pub paused_writers: std::collections::BTreeMap<String, String>,
    /// `None` unless the mount is serving.
    pub usage: Option<MountUsage>,
    /// The version of the daemon that answers. The client cannot assume that it
    /// matches its own version.
    #[serde(default)]
    pub daemon_version: Option<String>,
    /// Whether each source of the mount started, in configuration order with
    /// the local store last. Empty unless the mount is serving.
    #[serde(default)]
    pub sources: Vec<SourceStatus>,
    /// The attaches whose write-back is routed to this mount.
    #[serde(default)]
    pub attached: Vec<AttachedWorkspace>,
}

/// The start result of one source of a mount.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStatus {
    pub name: String,
    pub kind: String,
    pub state: SourceState,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Ok,
    Failed { reason: String },
}

/// What a serving mount holds: the files and bytes of each source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountUsage {
    /// Each source, in configuration order.
    pub sources: Vec<SourceUsage>,
    /// The files that Stash writes to describe the mount, such as the
    /// `_sources` pages. The cache does not count them.
    pub stash: FileCount,
    /// The bytes of the sources' files.
    pub cache_bytes: usize,
    /// `cache_max_bytes`.
    pub cache_max_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceUsage {
    /// The source's folder in the mount, such as `agentcore-memory/team`.
    pub root: String,
    #[serde(flatten)]
    pub count: FileCount,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCount {
    pub files: usize,
    pub bytes: usize,
}

/// What a mount's hydration left in its tree, as a session starting in an
/// attached workspace needs to hear it.
///
/// Counts and names only: what the agent does with them — prose for a harness,
/// a line for a human — belongs to whoever asked, not to the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountMap {
    pub name: String,
    pub mount_point: String,
    /// One per source the mount serves, in mount order.
    pub sources: Vec<SourceMap>,
    /// The keywords of the files that the agent used last, most first: what
    /// the mount is about now.
    #[serde(default)]
    pub words: Vec<String>,
}

/// One source's share of a [`MountMap`]: a map of what it holds now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMap {
    /// The source's mount root under the mount point, e.g. `agentcore-memory/team`.
    pub root: String,
    /// The files that the source holds in the tree.
    pub records: usize,
    /// The folders that hold the most of the source's files, most first.
    pub folders: Vec<FolderFiles>,
    /// The files in folders that `folders` leaves out.
    pub other_files: usize,
    /// What did not load at the mount's start, one line each, so a thin tree is
    /// not mistaken for an empty source.
    pub failures: Vec<String>,
}

/// A folder of a source, as a path under the source root, and its file count.
/// The path is empty for the files at the source root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderFiles {
    pub path: String,
    pub files: usize,
    /// The keywords that set the folder's recent files apart from the other
    /// folders of the mount, most first.
    #[serde(default)]
    pub words: Vec<String>,
}

/// A tool call's result, as the mount holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallResult {
    /// Absolute filesystem path of the call's folder.
    pub dir: String,
    /// Absolute filesystem path of each file in it, `call_metadata.json` first.
    pub files: Vec<String>,
    /// What `stash tool call` prints (`shown::call_output`), with the folder
    /// lines when the agent needs them. The daemon counts it as
    /// `stash.content.surfaced`.
    #[serde(default)]
    pub shown: String,
    /// The tool ran and reported a failure (its answer's `isError`). A result
    /// that the daemon could not write keeps the tool's own value, because
    /// that is not a failure of the tool. A daemon that does not send it
    /// gives `false`.
    #[serde(default)]
    pub is_error: bool,
}

impl CallResult {
    /// This result, when its files could not be written: the tool ran, so the
    /// reply still says so, as a failure that names why.
    pub fn unwritten(self, why: &str) -> Self {
        let summary = format!("error: the result was not written: {why}");
        CallResult {
            shown: stash_backend::shown::call_output(&self.dir, &[], &summary, true),
            ..self
        }
    }
}

/// One tool of a mount's source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// The source's name, so `<source>/<tool>` names the tool in the mount.
    pub source: String,
    pub tool: String,
    pub description: Option<String>,
    /// Absolute filesystem path of the file that holds the tool's schema.
    pub schema_file: String,
}

/// The daemon's result for one `--path`, serialized directly into the response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResult {
    pub raw_path: String,
    pub mount: String,
    pub hits: Vec<Hit>,
    /// Set instead of hits for a source that has no search, to tell where its
    /// files are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hit {
    /// Absolute filesystem path, mount point included — so `cat` on it works.
    pub path: String,
    pub preview: String,
    pub score: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_without_an_integration_leaves_out_the_key() {
        let json = r#"{"Status":{"selector":"team"}}"#;
        let ask = Command::Status {
            selector: "team".to_string(),
            integration: None,
        };
        assert_eq!(serde_json::to_string(&ask).unwrap(), json);
        assert!(matches!(
            serde_json::from_str::<Command>(json).unwrap(),
            Command::Status {
                integration: None,
                ..
            }
        ));

        let langgraph = r#"{"Status":{"selector":"team","integration":"langgraph"}}"#;
        assert!(matches!(
            serde_json::from_str::<Command>(langgraph).unwrap(),
            Command::Status {
                integration: Some(Integration::Langgraph),
                ..
            }
        ));

        let newer = r#"{"Status":{"selector":"team","integration":"future"}}"#;
        assert!(matches!(
            serde_json::from_str::<Command>(newer).unwrap(),
            Command::Status {
                integration: Some(Integration::Unknown),
                ..
            }
        ));

        let strands = r#"{"Status":{"selector":"team","integration":"strands"}}"#;
        assert!(matches!(
            serde_json::from_str::<Command>(strands).unwrap(),
            Command::Status {
                integration: Some(Integration::Strands),
                ..
            }
        ));
    }

    #[test]
    fn a_status_or_an_ingest_names_its_integration_and_a_request_without_it_names_none() {
        let request = |json: &str| serde_json::from_str::<Command>(json).unwrap();
        let batch = r#"{"version":1,"session_id":"s-1","batch_id":"b-1","messages":[{"id":"m","role":"USER","content":"hi"}]}"#;

        assert_eq!(
            request(r#"{"Status":{"selector":"team","integration":"langgraph"}}"#).integration(),
            Some(("team", Integration::Langgraph))
        );
        assert_eq!(
            request(r#"{"Status":{"selector":"team","integration":"strands"}}"#).integration(),
            Some(("team", Integration::Strands))
        );
        assert_eq!(
            request(&format!(
                r#"{{"Ingest":{{"name":"team","batch":{batch},"integration":"strands"}}}}"#
            ))
            .integration(),
            Some(("team", Integration::Strands))
        );
        assert_eq!(
            request(r#"{"Status":{"selector":"team"}}"#).integration(),
            None
        );
        assert_eq!(
            request(&format!(
                r#"{{"Ingest":{{"name":"team","batch":{batch}}}}}"#
            ))
            .integration(),
            None
        );
    }

    #[test]
    fn a_pong_with_no_daemon_version_parses() {
        let pong: ControlResponse = serde_json::from_str(r#"{"Pong":{"version":1}}"#).unwrap();
        assert!(
            matches!(
                pong,
                ControlResponse::Pong {
                    version: 1,
                    daemon_version: None
                }
            ),
            "{pong:?}"
        );
    }

    #[test]
    fn a_status_without_the_optional_fields_decodes() {
        let json = r#"{"mount":null,"paused_writers":{},"usage":null}"#;

        let decoded: MountStatus = serde_json::from_str(json).unwrap();

        assert_eq!(decoded.daemon_version, None);
        assert!(decoded.sources.is_empty());
    }

    #[test]
    fn a_capture_answer_without_a_request_leaves_out_the_key() {
        let line = serde_json::to_string(&ControlResponse::Queued {
            queued: true,
            request: None,
        })
        .unwrap();
        assert_eq!(line, r#"{"Queued":{"queued":true}}"#);

        let without: ControlResponse =
            serde_json::from_str(r#"{"Queued":{"queued":false}}"#).unwrap();
        assert!(matches!(
            without,
            ControlResponse::Queued {
                queued: false,
                request: None
            }
        ));
    }

    #[test]
    fn the_source_start_results_round_trip() {
        let status = MountStatus {
            daemon_version: Some("0.1.0".into()),
            sources: vec![
                SourceStatus {
                    name: "team".into(),
                    kind: "agentcore-memory".into(),
                    state: SourceState::Ok,
                },
                SourceStatus {
                    name: "org".into(),
                    kind: "mcp".into(),
                    state: SourceState::Failed {
                        reason: "no credentials".into(),
                    },
                },
            ],
            ..MountStatus::default()
        };

        let back: MountStatus =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();

        assert_eq!(back.sources, status.sources);
        assert_eq!(back.daemon_version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn a_usage_analytics_request_and_its_answer_have_a_fixed_json_shape() {
        let request = Command::UsageAnalytics(UsageAnalyticsRequest {
            do_not_track: true,
            ci: false,
            set: Some(Analytics::Off),
        });
        let answer = ControlResponse::UsageAnalytics {
            recorded: Recorded {
                analytics: Analytics::Off,
                reason: Some(crate::usage_analytics::Off::DoNotTrack),
            },
        };

        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"UsageAnalytics":{"do_not_track":true,"ci":false,"set":"off"}}"#
        );
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"UsageAnalytics":{"recorded":{"analytics":"off","reason":"do_not_track"}}}"#
        );
        let report: Command =
            serde_json::from_str(r#"{"UsageAnalytics":{"do_not_track":false,"ci":true}}"#).unwrap();
        assert!(
            matches!(
                report,
                Command::UsageAnalytics(UsageAnalyticsRequest { set: None, .. })
            ),
            "{report:?}"
        );
    }

    #[test]
    fn a_compact_request_and_its_answer_have_a_fixed_json_shape() {
        let percent = Command::Compact(CompactRequest {
            name: "team".into(),
            target_percent: Some(50.0),
            older_than_secs: None,
        });
        let older = Command::Compact(CompactRequest {
            name: "team".into(),
            target_percent: None,
            older_than_secs: Some(604_800),
        });
        let answer = ControlResponse::Compacted {
            compacted: Compacted {
                files: 2,
                freed: 20,
                bytes: 80,
                max_bytes: 100,
            },
        };

        assert_eq!(
            serde_json::to_string(&percent).unwrap(),
            r#"{"Compact":{"name":"team","target_percent":50.0,"older_than_secs":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&older).unwrap(),
            r#"{"Compact":{"name":"team","target_percent":null,"older_than_secs":604800}}"#
        );
        let default: Command = serde_json::from_str(r#"{"Compact":{"name":"team"}}"#).unwrap();
        assert!(
            matches!(
                &default,
                Command::Compact(CompactRequest {
                    target_percent: None,
                    older_than_secs: None,
                    ..
                })
            ),
            "{default:?}"
        );
        assert_eq!(
            serde_json::to_string(&answer).unwrap(),
            r#"{"Compacted":{"compacted":{"files":2,"freed":20,"bytes":80,"max_bytes":100}}}"#
        );
    }

    #[test]
    fn a_request_round_trips_through_json() {
        let req = ControlRequest {
            version: PROTOCOL_VERSION,
            command: Command::Search {
                name: "team-memory".into(),
                query: "a query".into(),
                paths: vec!["/memory/*".into()],
                top_k: 5,
                session: Some(SessionId::try_from("s-1").unwrap()),
            },
        };
        let line = serde_json::to_string(&req).unwrap();
        assert!(!line.contains('\n'), "a request must fit one NDJSON line");
        let back: ControlRequest = serde_json::from_str(&line).unwrap();
        match back.command {
            Command::Search {
                name,
                query,
                paths,
                top_k,
                session,
            } => {
                assert_eq!(name, "team-memory");
                assert_eq!(query, "a query");
                assert_eq!(paths, ["/memory/*"]);
                assert_eq!(top_k, 5);
                assert_eq!(session.as_ref().map(SessionId::as_str), Some("s-1"));
            }
            other => panic!("wrong command: {other:?}"),
        }
    }

    #[test]
    fn a_capture_with_no_event_is_a_turn_end_and_a_note_save_with_no_session_has_none() {
        let capture = r#"{"Capture":{"name":"team","harness":"claude","payload":{}}}"#;
        let save = r#"{"NoteSave":{"name":"team","topic":"t","body":"b"}}"#;

        let capture: Command = serde_json::from_str(capture).unwrap();
        let save: Command = serde_json::from_str(save).unwrap();

        assert!(
            matches!(
                capture,
                Command::Capture {
                    event: CaptureEvent::TurnEnd,
                    ..
                }
            ),
            "{capture:?}"
        );
        assert!(
            matches!(save, Command::NoteSave { session: None, .. }),
            "{save:?}"
        );
    }

    #[test]
    fn a_tools_request_and_its_answer_round_trip_through_json() {
        let request = ControlRequest {
            version: PROTOCOL_VERSION,
            command: Command::Tools {
                name: "team".into(),
                source: Some("issues".into()),
            },
        };
        let line = serde_json::to_string(&request).unwrap();
        let back: ControlRequest = serde_json::from_str(&line).unwrap();
        let Command::Tools { name, source } = back.command else {
            panic!("wrong command")
        };
        assert_eq!((name.as_str(), source.as_deref()), ("team", Some("issues")));

        let tool = ToolInfo {
            source: "issues".into(),
            tool: "search_issues".into(),
            description: Some("Find issues.".into()),
            schema_file: "/tmp/stash/mcp/issues/_tools/search_issues.json".into(),
        };
        let said = std::collections::BTreeMap::from([(
            "issues".to_string(),
            "Search before you open an issue.".to_string(),
        )]);
        let answer = ControlResponse::Tools {
            tools: vec![tool.clone()],
            instructions: said.clone(),
        };
        let line = serde_json::to_string(&answer).unwrap();
        assert!(line.contains(r#""schema_file":"#), "{line}");
        let ControlResponse::Tools {
            tools,
            instructions,
        } = serde_json::from_str(&line).unwrap()
        else {
            panic!("wrong response")
        };
        assert_eq!(tools, [tool]);
        assert_eq!(instructions, said);
    }

    #[test]
    fn a_tools_answer_with_no_instructions_leaves_out_the_key() {
        let answer = ControlResponse::Tools {
            tools: Vec::new(),
            instructions: std::collections::BTreeMap::new(),
        };
        let line = serde_json::to_string(&answer).unwrap();
        assert!(!line.contains("instructions"), "{line}");
        let ControlResponse::Tools { instructions, .. } = serde_json::from_str(&line).unwrap()
        else {
            panic!("wrong response")
        };
        assert!(instructions.is_empty());
    }

    #[test]
    fn a_call_request_and_its_answer_round_trip_through_json() {
        let request = ControlRequest {
            version: PROTOCOL_VERSION,
            command: Command::Call {
                name: "team".into(),
                source: "issues".into(),
                tool: "search_issues".into(),
                input: serde_json::json!({ "q": "bug", "limit": 2 }),
            },
        };
        let line = serde_json::to_string(&request).unwrap();
        let back: ControlRequest = serde_json::from_str(&line).unwrap();
        let Command::Call {
            name,
            source,
            tool,
            input,
        } = back.command
        else {
            panic!("wrong command")
        };
        assert_eq!(
            (name.as_str(), source.as_str(), tool.as_str()),
            ("team", "issues", "search_issues")
        );
        assert_eq!(input, serde_json::json!({ "q": "bug", "limit": 2 }));

        let result = CallResult {
            dir: "/tmp/ctx/mcp/issues/_tools_results/search_issues/1".into(),
            files: vec![
                "/tmp/ctx/mcp/issues/_tools_results/search_issues/1/call_metadata.json".into(),
            ],
            shown: "found 3\n".into(),
            is_error: true,
        };
        let line = serde_json::to_string(&ControlResponse::Called {
            result: result.clone(),
        })
        .unwrap();
        let ControlResponse::Called { result: back } = serde_json::from_str(&line).unwrap() else {
            panic!("wrong response")
        };
        assert_eq!(back, result);
    }

    #[test]
    fn a_call_result_with_no_error_flag_reads_as_no_failure() {
        let json = r#"{"dir":"/tmp/d","files":["/tmp/d/call_metadata.json"]}"#;

        let result: CallResult = serde_json::from_str(json).unwrap();

        assert!(!result.is_error);
        assert_eq!(result.shown, "");
    }

    #[test]
    fn create_carries_the_config_without_changing_its_format() {
        // The daemon persists these bytes verbatim, so a round trip that
        // reflowed or re-quoted them would rewrite the customer's file.
        let request = ControlRequest {
            version: PROTOCOL_VERSION,
            command: Command::CreateMount {
                name: "team-memory".into(),
                configuration: "# The mount.\nversion = 1\nmount_point = '/tmp/memory'\n".into(),
            },
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        let decoded: ControlRequest = serde_json::from_slice(&encoded).unwrap();
        let Command::CreateMount {
            name,
            configuration,
        } = decoded.command
        else {
            panic!("wrong lifecycle command")
        };
        assert_eq!(name, "team-memory");
        assert_eq!(
            configuration,
            "# The mount.\nversion = 1\nmount_point = '/tmp/memory'\n"
        );
    }

    #[test]
    fn responses_are_distinguishable_after_a_round_trip() {
        for resp in [
            ControlResponse::Create {
                result: CreateResult::ExistingReady,
            },
            ControlResponse::Mounts { mounts: Vec::new() },
            ControlResponse::Ok,
            ControlResponse::Err {
                message: "boom".into(),
            },
        ] {
            let line = serde_json::to_string(&resp).unwrap();
            let back: ControlResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(
                std::mem::discriminant(&resp),
                std::mem::discriminant(&back),
                "variant survives the round trip"
            );
        }
    }
}
