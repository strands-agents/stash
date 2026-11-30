//! How each source of a mount starts, from the list of kinds in
//! `stash-config`.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use stash_backend::{
    AnySource, Intervals, MountRoot, Mounted, PathSegment, SharedClients, Source, StashDirPath,
    StashFilePath,
};
use stash_backend_local::LocalStore;
use stash_config::{LOCAL, LocalConfig, MountConfig, SourceEntry, VisitSource};
use stash_core::SourceSpec;

use crate::configuration::{self, Bindings, Resolution};
use crate::control::{SourceState, SourceStatus};
use crate::home::StashHome;

/// Starts a source of any kind: [`stash_config::AnySourceConfig::visit`]
/// gives it the source's config with the type of its kind.
struct Start<'a> {
    clients: &'a SharedClients,
    intervals: Intervals,
    warms_from_workspace: bool,
    /// The kind and the name that the `call` spans of the source carry.
    kind: &'static str,
    name: &'a PathSegment,
}

type Starting<'a> =
    Pin<Box<dyn Future<Output = stash_backend::Result<Arc<dyn AnySource>>> + Send + 'a>>;

impl<'a> VisitSource for Start<'a> {
    type Output = Starting<'a>;

    fn visit<S: Source>(self, config: S::Config) -> Starting<'a> {
        Box::pin(async move {
            let source = Mounted::<S>::init(config, self.clients, self.intervals)
                .await?
                .warming_from_workspace(self.warms_from_workspace)
                .labelled(self.kind, self.name.as_str());
            Ok(Arc::new(source) as Arc<dyn AnySource>)
        })
    }
}

/// A source that started, and what its `_sources` file shows.
pub(crate) struct Started {
    pub(crate) name: PathSegment,
    pub(crate) description: String,
    pub(crate) kind: &'static str,
    pub(crate) spec: SourceSpec,
    /// The files that the mount writes again at each start, beside the records
    /// of the source: the notes of the local store.
    pub(crate) files: Vec<(StashFilePath, Vec<u8>)>,
}

/// A source of a mount that did not start, and why. The mount serves the others.
#[derive(Clone, Debug)]
pub(crate) struct FailedSource {
    pub(crate) name: PathSegment,
    pub(crate) kind: &'static str,
    pub(crate) reason: String,
}

/// The sources of `cfg`: each that started, each that did not, and the result
/// of each in the order of the config, with the local store last.
#[derive(Default)]
pub(crate) struct Sources {
    pub(crate) started: Vec<Started>,
    pub(crate) failed: Vec<FailedSource>,
    pub(crate) statuses: Vec<SourceStatus>,
    /// The ID of the local store, which the key of each note copy holds.
    /// `None` when the local store did not start.
    pub(crate) store: Option<String>,
    /// The file of each note of the local store, by the key of its copy.
    pub(crate) own_notes: Vec<(Arc<str>, StashFilePath)>,
}

impl Sources {
    pub(crate) fn record(
        &mut self,
        name: PathSegment,
        kind: &'static str,
        result: Result<Started, String>,
    ) {
        let state = match result {
            Ok(source) => {
                self.started.push(source);
                SourceState::Ok
            }
            Err(reason) => {
                // The start error names its source, because the `no source
                // started` message joins several. The status line names it too.
                let shown = reason.strip_prefix(&format!("{name}: ")).unwrap_or(&reason);
                tracing::warn!("source {name} did not start: {shown}");
                let state = SourceState::Failed {
                    reason: shown.to_string(),
                };
                self.failed.push(FailedSource {
                    name: name.clone(),
                    kind,
                    reason,
                });
                state
            }
        };
        self.statuses.push(SourceStatus {
            name: name.to_string(),
            kind: kind.to_string(),
            state,
        });
    }
}

/// The root of each source of `cfg`, whether it starts or not, and of the
/// local store.
pub(crate) fn roots(cfg: &MountConfig) -> Vec<MountRoot> {
    cfg.sources
        .iter()
        .map(|entry| root(entry.config.kind(), &entry.name))
        .chain([local_root()])
        .collect()
}

/// Each source of `cfg` that starts, and then the local store, which each
/// mount has. The sources start at the same time, and are recorded in the
/// order of the config. A source that does not start is recorded, and the
/// others still serve. The mount fails when a source failed and no source of
/// `cfg` started: the local store alone does not serve a mount whose sources
/// are down.
pub(crate) async fn start_all(cfg: &MountConfig) -> Result<Sources, String> {
    let clients = SharedClients::default();
    let mut sources = Sources::default();
    let results = join_all(cfg.sources.iter().map(|entry| start(entry, &clients))).await;
    for (entry, result) in cfg.sources.iter().zip(results) {
        sources.record(entry.name.clone(), entry.config.kind(), result);
    }
    let result = start_local(&cfg.local, &clients)
        .await
        .map(|(started, store, own_notes)| {
            sources.store = Some(store);
            sources.own_notes = own_notes;
            started
        });
    sources.record(local_name(), LOCAL, result);
    let serves = sources.started.iter().any(|source| source.kind != LOCAL);
    if !serves && !sources.failed.is_empty() {
        let reasons: Vec<&str> = sources.failed.iter().map(|s| s.reason.as_str()).collect();
        return Err(format!("no source started: {}", reasons.join("; ")));
    }
    Ok(sources)
}

/// `cfg` with `local_dir` as the folder of its local store, `local/` in the
/// mount point, `id_file` as the file of the store's ID in the data root, and
/// its `[extraction]`. The daemon chooses both paths; the source does not find
/// paths for itself.
pub fn with_local_dir(mut cfg: MountConfig, local_dir: &Path, id_file: &Path) -> MountConfig {
    cfg.local.dir = Some(local_dir.to_path_buf());
    cfg.local.id_file = Some(id_file.to_path_buf());
    cfg.local.extraction = cfg.extracts();
    cfg
}

/// Starts one source at its [`root`], and plans what its mount loads.
async fn start(entry: &SourceEntry, clients: &SharedClients) -> Result<Started, String> {
    let name = &entry.name;
    let intervals = Intervals {
        refresh: entry
            .config
            .refresh_interval_seconds()
            .map(Duration::from_secs),
        expiry: entry
            .config
            .expiry_interval_seconds()
            .map(Duration::from_secs),
    };
    let root = root(entry.config.kind(), name);
    let start = Start {
        clients,
        intervals,
        warms_from_workspace: entry.config.warms_from_workspace(),
        kind: entry.config.kind(),
        name,
    };
    let source = entry
        .config
        .clone()
        .visit(start)
        .await
        .map_err(|error| format!("{name}: {error}"))?;
    let plan = source.hydration_plan();
    Ok(Started {
        name: name.clone(),
        description: entry.config.description().to_string(),
        kind: entry.config.kind(),
        spec: SourceSpec::new(root, source, plan),
        files: Vec::new(),
    })
}

/// Starts the local store at `local/`, with its ID, and the file of each of
/// its notes by the key of its copy. Its note files are in the mount point
/// already, so the mount draws none of them.
// shortcut: no workspace warming, because the store cannot search; add it
// when it gets search (the `shortcut:` on
// `LocalStore::CAPABILITIES`).
async fn start_local(
    config: &LocalConfig,
    clients: &SharedClients,
) -> Result<(Started, String, Vec<(Arc<str>, StashFilePath)>), String> {
    let name = local_name();
    let store = LocalStore::init(config.clone(), clients)
        .await
        .map_err(|error| format!("{name}: {error}"))?;
    let id = store.store_id().to_string();
    let own_notes = crate::notes::by_key(&id, store.names());
    let root = local_root();
    let source = Mounted::new(store, Intervals::default(), &[]).labelled(LOCAL, name.as_str());
    let plan = source.hydration_plan();
    let started = Started {
        description: String::new(),
        kind: LOCAL,
        spec: SourceSpec::new(root, Arc::new(source), plan),
        files: Vec::new(),
        name,
    };
    Ok((started, id, own_notes))
}

/// Where the local store shows below the mount point: `local/`.
pub(crate) fn local_root() -> MountRoot {
    MountRoot::from_segment(local_name())
}

#[expect(
    clippy::expect_used,
    reason = "`LOCAL` is a literal, and \
              `the_local_store_shows_at_local_and_fetches_nothing` starts it"
)]
fn local_name() -> PathSegment {
    PathSegment::new(LOCAL).expect("`local` is a folder name")
}

/// The root of each source of `names` in the stored config `stored` of mount
/// `name` with `bindings`. A config that does not resolve gives the root of
/// each source as written: a template keeps the files of the config that
/// served before an update made it wait for `bind`, and so does a config that
/// this Stash does not read.
pub fn roots_of<'a>(
    home: &StashHome,
    name: &str,
    stored: &str,
    bindings: &Bindings,
    names: impl IntoIterator<Item = &'a String>,
) -> Vec<(&'a str, MountRoot)> {
    let config = match configuration::resolve(home, name, stored, bindings) {
        Ok(Resolution::Ready(config)) => Some(config),
        _ => None,
    };
    let root = |source: &str| {
        let entry = config
            .iter()
            .flat_map(|config| &config.sources)
            .find(|entry| entry.name.as_str() == source);
        match entry {
            Some(entry) => Some(root(entry.config.kind(), &entry.name)),
            None => root_as_written(stored, source),
        }
    };
    names
        .into_iter()
        .filter_map(|source| Some((source.as_str(), root(source)?)))
        .collect()
}

/// The root of the source `name` of the config `text` as written, which can
/// be a template ([`stash_config::kind_of`]). `None` when the config has no
/// such source, or its kind is a variable.
fn root_as_written(text: &str, name: &str) -> Option<MountRoot> {
    let folder = kind_folder(&stash_config::kind_of(text, name)?)?;
    Some(MountRoot::under(folder, PathSegment::new(name).ok()?))
}

/// The folder of `kind`: a folder for each part of its path. `None` for a
/// kind that is no folder name.
fn kind_folder(kind: &str) -> Option<StashDirPath> {
    StashDirPath::parse(&kind.replace('.', "/")).ok()
}

/// Where a source shows below the mount point: a folder for each part of its
/// kind, then its name. `[sources.web]` with `kind = "gateway.web-search"`
/// shows at `gateway/web-search/web/`.
#[expect(
    clippy::expect_used,
    reason = "each kind path is a literal of `sources!`, and \
              `each_kind_shows_below_a_folder_for_each_part_of_its_path` reads each one"
)]
pub fn root(kind: &str, name: &PathSegment) -> MountRoot {
    let folder = kind_folder(kind).expect("each part of a kind path is a folder name");
    MountRoot::under(folder, name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_config::{config, memory};
    use serde_json::json;
    use stash_backend::stub::{StubEndpoint, StubResponse};
    use stash_backend::{Capability, ListRequest, NamespaceScope, SearchRequest};
    use stash_backend_agentcore_memory::PROFILE_QUERIES;
    use stash_config::AnySourceConfig;
    use stash_core::testing::Served;
    use std::num::NonZeroUsize;

    /// The token of each Gateway in this module.
    const TOKEN: &str = "STASH_TEST_SOURCES_TOKEN";

    fn set_token() {
        // SAFETY: every test in this module sets the same value, so no reader observes a change.
        unsafe { std::env::set_var(TOKEN, "ey-test") };
    }

    /// Static AWS keys for the default credential chain, so the SDK signs with
    /// no account.
    fn set_aws_keys() {
        // SAFETY: `std::env` holds its lock for each read and write, and no other
        // test in this binary resolves SDK credentials, so none reads a half-set pair.
        unsafe {
            std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDTEST");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret-test");
        }
    }

    async fn start(cfg: &MountConfig) -> Vec<Started> {
        start_all(cfg).await.expect("each source starts").started
    }

    /// Keys that reach a memory through the target `stashmem` of the
    /// Gateway at `url`, with `env` holding the bearer token.
    fn through_gateway(url: &str, env: &str) -> String {
        format!(
            "endpoint = \"{url}/stashmem\"\n\
             auth = {{ bearer = {{ env = {env:?} }} }}\n"
        )
    }

    #[tokio::test]
    async fn each_source_is_listed_in_the_order_it_starts_with_its_start_result() {
        let dir = std::env::temp_dir().join(format!("stash-sources-order-{}", std::process::id()));
        let broken = "[sources.broken]\nkind = \"mcp\"\ncommand = \"/nonexistent/mcp-server\"\n";
        let cfg = with_local_dir(
            config(
                "",
                &[memory("gamma", ""), broken.to_string(), memory("alpha", "")],
            ),
            &dir,
            &dir.with_extension("id"),
        );

        let sources = start_all(&cfg).await.expect("some source starts");

        let summary: Vec<(&str, &str)> = sources
            .statuses
            .iter()
            .map(|status| (status.name.as_str(), status.kind.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("gamma", "agentcore-memory"),
                ("broken", "mcp"),
                ("alpha", "agentcore-memory"),
                ("local", "local"),
            ],
            "in file order, and the local store last"
        );
        let states: Vec<bool> = sources
            .statuses
            .iter()
            .map(|status| status.state == SourceState::Ok)
            .collect();
        assert_eq!(states, [true, false, true, true]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sources_start_at_the_same_time_and_keep_the_order_of_the_config() {
        set_token();
        // The first source answers last, so the order of the answers is not
        // the order of the config.
        let mut servers = Vec::new();
        for delay in [1500, 1000] {
            let initialized =
                StubResponse::mcp_initialized(None).with_delay(Duration::from_millis(delay));
            let tools = json!({ "jsonrpc": "2.0", "id": 1, "result": { "tools": [] } });
            servers.push(
                StubEndpoint::serving(vec![
                    initialized,
                    StubResponse::accepted(),
                    StubResponse::json(tools),
                ])
                .await,
            );
        }
        let entries: Vec<String> = ["slow", "fast"]
            .iter()
            .zip(&servers)
            .map(|(name, server)| {
                format!(
                    "[sources.{name}]\nkind = \"mcp\"\nurl = \"{}/mcp\"\n\
                     auth = {{ bearer = {{ env = \"{TOKEN}\" }} }}\n",
                    server.base_url()
                )
            })
            .collect();
        let dir = std::env::temp_dir().join(format!("stash-sources-once-{}", std::process::id()));
        let cfg = with_local_dir(config("", &entries), &dir, &dir.with_extension("id"));

        let started = std::time::Instant::now();
        let sources = start_all(&cfg).await.expect("each source starts");
        let took = started.elapsed();

        let _ = std::fs::remove_dir_all(dir);
        assert!(
            took < Duration::from_millis(2500),
            "the starts took {took:?}: one after the other, not at the same time"
        );
        let names: Vec<&str> = sources.started.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["slow", "fast", "local"]);
        let statuses: Vec<&str> = sources.statuses.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(statuses, ["slow", "fast", "local"]);
    }

    #[test]
    fn a_source_that_did_not_start_logs_its_whole_reason() {
        let _watched = stash_telemetry::testing::subscribe(&stash_telemetry::Recorders::default());
        let long = "x".repeat(5000);
        let mut sources = Sources::default();

        sources.record(
            PathSegment::new("unstarted").unwrap(),
            "mcp",
            Err(format!("unstarted: {long}")),
        );

        assert_eq!(
            stash_telemetry::testing::lines_with("source unstarted did not start"),
            [format!("WARN source unstarted did not start: {long}")]
        );
    }

    #[tokio::test]
    async fn a_failed_source_reason_does_not_repeat_the_source_name() {
        let name = |name: &str| PathSegment::new(name).unwrap();
        let mut sources = Sources::default();

        sources.record(
            name("broken"),
            "mcp",
            Err("broken: service unavailable (no such file)".to_string()),
        );
        sources.record(
            name("other"),
            "mcp",
            Err("credentials for broken: missing".to_string()),
        );

        let reasons: Vec<&SourceState> = sources.statuses.iter().map(|s| &s.state).collect();
        assert_eq!(
            reasons,
            [
                &SourceState::Failed {
                    reason: "service unavailable (no such file)".to_string()
                },
                &SourceState::Failed {
                    reason: "credentials for broken: missing".to_string()
                },
            ]
        );
        assert_eq!(
            sources.failed[0].reason, "broken: service unavailable (no such file)",
            "the start error keeps the name for the `no source started` message"
        );
    }

    #[tokio::test]
    async fn a_writer_starts_with_its_description_intervals_planned_searches_and_workspace_warming()
    {
        let cfg = config(
            "",
            &[memory(
                "memory",
                "description = \"Team notes\"\nwrite.trajectory.actor = \"alice\"\n\
                 refresh_interval_seconds = 23\nexpiry_interval_seconds = 29\n\
                 prefetch = [{ from = \"/*\", query = \"deployment context\", limit = 3 }]",
            )],
        );
        let started = start(&cfg).await;
        let memory = &started[0];

        assert_eq!(memory.kind, "agentcore-memory");
        assert_eq!(memory.description, "Team notes");
        assert_eq!(memory.spec.root.to_string(), "agentcore-memory/memory");
        let searches = &memory.spec.hydration_plan.searches();
        assert_eq!(searches.len(), PROFILE_QUERIES.len() + 1);
        let configured = searches.last().unwrap();
        assert_eq!(
            (configured.query.as_str(), configured.limit.get()),
            ("deployment context", 3)
        );
        assert!(memory.spec.source.can(Capability::Ingest));
        assert_eq!(
            memory.spec.source.intervals(),
            Intervals {
                refresh: Some(Duration::from_secs(23)),
                expiry: Some(Duration::from_secs(29)),
            }
        );
        assert!(
            memory.spec.source.warms_from_workspace(),
            "attach warms a memory with the workspace's text"
        );
    }

    #[tokio::test]
    async fn the_local_store_shows_at_local_and_fetches_nothing() {
        let dir = std::env::temp_dir().join(format!("stash-sources-local-{}", std::process::id()));
        let started = start(&with_local_dir(
            config("", &[]),
            &dir,
            &dir.with_extension("id"),
        ))
        .await;

        let [local] = started.as_slice() else {
            panic!("a config with no sources starts the local store");
        };
        assert_eq!(local.spec.root.to_string(), "local");
        assert_eq!((local.name.as_str(), local.kind), ("local", "local"));
        for capability in [
            Capability::List,
            Capability::Get,
            Capability::Search,
            Capability::Ingest,
        ] {
            assert!(!local.spec.source.can(capability), "{capability:?}");
        }
        assert!(!local.spec.source.warms_from_workspace());
    }

    #[tokio::test]
    async fn a_mount_whose_sources_all_fail_does_not_start_on_its_local_store_alone() {
        let broken = "[sources.broken]\nkind = \"mcp\"\ncommand = \"/nonexistent/mcp-server\"\n";

        let dir = std::env::temp_dir().join(format!("stash-sources-failed-{}", std::process::id()));
        let cfg = with_local_dir(
            config("", &[broken.to_string()]),
            &dir,
            &dir.with_extension("id"),
        );

        let refused = start_all(&cfg).await.err();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(dir.with_extension("id"));

        let reason = refused.expect("the local store alone does not serve the mount");
        assert!(
            reason.starts_with("no source started: broken: "),
            "{reason}"
        );
    }

    #[tokio::test]
    async fn a_search_under_local_names_the_whole_local_folder() {
        let dir = std::env::temp_dir().join(format!("stash-sources-search-{}", std::process::id()));
        let specs = start(&with_local_dir(
            config("", &[]),
            &dir,
            &dir.with_extension("id"),
        ))
        .await
        .into_iter()
        .map(|source| source.spec)
        .collect();
        let served = Served::of(specs).await;

        let results = crate::search::run_search(
            &served.sources,
            &served.files,
            "build",
            &["/local/*".to_string()],
            NonZeroUsize::new(5).unwrap(),
            &served.dir,
            None,
        )
        .await;

        let folder = served.path("local/");
        served.stop().await;
        let results = results.expect("a search under /local/ is no error").results;
        let note = results[0].note.clone().unwrap_or_default();
        assert!(results[0].hits.is_empty());
        assert!(
            note.ends_with(&format!("grep {}", folder.display())),
            "{note}"
        );
    }

    #[test]
    fn a_folder_that_is_not_utf8_is_given_to_the_store_as_it_is() {
        use std::os::unix::ffi::OsStrExt;
        let local_dir = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/not-utf8-\xff"));
        let cfg = with_local_dir(config("", &[]), local_dir, local_dir);
        assert_eq!(cfg.local.dir.as_deref(), Some(local_dir));
    }

    #[tokio::test]
    async fn a_memory_without_a_write_table_cannot_ingest() {
        let cfg = config("", &[memory("memory", "")]);
        let started = start(&cfg).await;
        assert!(!started[0].spec.source.can(Capability::Ingest));
    }

    #[tokio::test]
    async fn a_memory_over_a_gateway_lists_over_rest_with_the_configured_token() {
        set_token();
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "memoryRecordSummaries": [{
                "memoryRecordId": "record-1",
                "content": {"text": "a remembered fact"},
                "namespaces": ["/actor/alice"],
                "createdAt": 1_700_000_000,
            }],
        }))])
        .await;
        let cfg = config(
            "",
            &[memory(
                "gw-memory",
                &format!(
                    "write.trajectory.actor = \"alice\"\n{}",
                    through_gateway(stub.base_url(), TOKEN)
                ),
            )],
        );
        let started = start(&cfg).await;
        let source = &started[0].spec.source;
        assert!(source.can(Capability::Search));
        assert!(source.can(Capability::Ingest));
        assert!(
            stub.requests().is_empty(),
            "a source calls nothing to start"
        );

        let page = source.list(&ListRequest::new()).await.unwrap();
        assert_eq!(
            page.items[0].path.to_string(),
            "actor/alice/2023-11-14__a-remembered-fact.md"
        );
        let request = &stub.requests()[0];
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("POST", "/stashmem/memories/mymem-abcdefghij/memoryRecords")
        );
        assert_eq!(request.header("authorization"), Some("Bearer ey-test"));
    }

    #[tokio::test]
    async fn a_sigv4_memory_with_an_endpoint_calls_it_through_the_sdk_signed_for_its_region() {
        set_aws_keys();
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({
            "memoryRecordSummaries": [],
        }))])
        .await;
        let cfg = config(
            "",
            &[memory(
                "sdk-memory",
                &format!(
                    "endpoint = \"{}/stashmem\"\nregion = \"eu-west-1\"\n",
                    stub.base_url()
                ),
            )],
        );
        let started = start(&cfg).await;
        started[0]
            .spec
            .source
            .list(&ListRequest::new())
            .await
            .unwrap();

        let request = &stub.requests()[0];
        assert_eq!(
            request.path,
            "/stashmem/memories/mymem-abcdefghij/memoryRecords"
        );
        assert!(
            request.header("amz-sdk-invocation-id").is_some(),
            "the AWS SDK sends the call, not the HTTP client"
        );
        let authorization = request.header("authorization").unwrap_or_default();
        assert!(
            authorization.contains("/eu-west-1/bedrock-agentcore/aws4_request"),
            "{authorization}"
        );
    }

    #[tokio::test]
    async fn an_unset_bearer_variable_fails_the_call_not_the_start() {
        let stub = StubEndpoint::serving(vec![StubResponse::json(json!({}))]).await;
        let cfg = config(
            "",
            &[memory(
                "gw-memory",
                &through_gateway(stub.base_url(), "STASH_TEST_TOKEN_NEVER_EXPORTED"),
            )],
        );
        let started = start(&cfg).await;
        let error = started[0]
            .spec
            .source
            .list(&ListRequest::new())
            .await
            .unwrap_err();
        assert!(
            error
                .code
                .as_deref()
                .unwrap_or_default()
                .contains("STASH_TEST_TOKEN_NEVER_EXPORTED"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_web_search_source_searches_over_mcp_and_cites_its_pages() {
        set_token();
        let results = json!({ "results": [
            { "text": "Rust 1.98.0 shipped.", "url": "https://rust-lang.org/r", "title": "Releases" }
        ] });
        let stub = StubEndpoint::mcp(vec![
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": { "tools": [ { "name": "web-search-tool___WebSearch" } ] }
            })),
            StubResponse::json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": { "content": [ { "type": "text", "text": results.to_string() } ] }
            })),
        ])
        .await;
        let cfg = config(
            "",
            &[format!(
                "[sources.web]\nkind = \"gateway.web-search\"\n\
                 gateway_url = \"{}/mcp\"\nregion = \"us-east-1\"\n\
                 target = \"web-search-tool\"\nrefresh_interval_seconds = 23\n\
                 auth = {{ bearer = {{ env = \"{TOKEN}\" }} }}\n",
                stub.base_url()
            )],
        );
        let started = start(&cfg).await;
        let web = &started[0];
        assert_eq!(web.kind, "gateway.web-search");
        assert_eq!(web.spec.root.to_string(), "gateway/web-search/web");
        assert!(web.spec.source.can(Capability::Search));
        assert_eq!(
            web.spec.source.intervals().refresh,
            Some(Duration::from_secs(23))
        );
        assert!(
            !web.spec.source.warms_from_workspace(),
            "the workspace's text never goes to a web search"
        );
        let plan = &web.spec.hydration_plan;
        assert!(
            plan.listings().is_empty() && plan.searches().is_empty(),
            "a web search loads nothing until the agent searches"
        );

        let request = SearchRequest::new(
            "latest rust release",
            NamespaceScope::All,
            NonZeroUsize::new(5).unwrap(),
        );
        let hits = web.spec.source.search(&request).await.unwrap();
        assert!(
            !web.spec.source.can(Capability::Get),
            "a web result is an excerpt, so core never fetches it again"
        );
        let body = hits[0].item.content.as_ref().unwrap().bytes.to_vec();
        assert!(
            String::from_utf8(body)
                .unwrap()
                .contains("Source: https://rust-lang.org/r")
        );
        let call = stub.calls()[1].json();
        assert_eq!(call["params"]["arguments"]["query"], "latest rust release");
        assert_eq!(
            stub.calls()[1].header("authorization"),
            Some("Bearer ey-test")
        );
    }

    #[tokio::test]
    async fn an_mcp_server_source_starts_with_its_tools_as_files_and_nothing_to_search() {
        set_token();
        let stub = StubEndpoint::mcp(vec![StubResponse::json(json!({
            "jsonrpc": "2.0", "id": 0,
            "result": { "tools": [ { "name": "search_issues" } ] }
        }))])
        .await;
        let cfg = config(
            "",
            &[format!(
                "[sources.issues]\nkind = \"mcp\"\nurl = \"{}/mcp\"\n\
                 auth = {{ bearer = {{ env = \"{TOKEN}\" }} }}\n",
                stub.base_url()
            )],
        );

        let started = start(&cfg).await;

        let issues = &started[0];
        assert_eq!(issues.kind, "mcp");
        assert_eq!(issues.spec.root.to_string(), "mcp/issues");
        let source = &issues.spec.source;
        for capability in [
            Capability::List,
            Capability::Get,
            Capability::Search,
            Capability::Ingest,
        ] {
            assert!(!source.can(capability), "{capability}");
        }
        assert!(!source.warms_from_workspace());
        let files: Vec<String> = source
            .tools()
            .iter()
            .map(|tool| tool.schema_file())
            .collect();
        assert_eq!(files, ["_tools/search_issues.json"]);
        for request in stub.requests() {
            assert_eq!(request.header("authorization"), Some("Bearer ey-test"));
        }
    }

    #[test]
    fn each_kind_shows_below_a_folder_for_each_part_of_its_path() {
        let name = PathSegment::new("team").unwrap();
        for kind in AnySourceConfig::KINDS {
            let shown = root(kind, &name).to_string();
            assert_eq!(shown, format!("{}/team", kind.replace('.', "/")));
        }
        assert_eq!(
            root("gateway.web-search", &name).to_string(),
            "gateway/web-search/team"
        );
    }
}
