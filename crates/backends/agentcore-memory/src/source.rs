//! AgentCore Memory as a [`Source`]: one transport, and its config.

use std::collections::HashSet;
use std::sync::Arc;

use stash_backend::{
    BackendError, BackendId, CapabilitySet, Endpoint, EndpointAuth, EventId, FileProjection, Gets,
    HydrationPlan, Ingests, ListRequest, Lists, MemoryEntry, NamespaceScope, NoteCopy, Page,
    QueryTerms, Result, Scored, SearchRequest, Searches, SharedClients, Source, TrajectoryBatch,
    WriteBack, WriteItem, at_epoch_secs, tier_of,
};

use crate::config::{DIRECT_NEEDS_SIGV4, MemoryConfig};
use crate::model::MemoryRecord;
use crate::ops::MemoryOps;
use crate::ops::http::HttpMemoryOps;
use crate::ops::sdk::SdkMemoryOps;

/// The runtime of a memory source.
pub struct AgentCoreMemory {
    ops: Arc<dyn MemoryOps>,
    config: MemoryConfig,
}

impl AgentCoreMemory {
    pub fn new(ops: Arc<dyn MemoryOps>, config: MemoryConfig) -> Self {
        AgentCoreMemory { ops, config }
    }

    fn namespace_list(&self) -> String {
        let namespaces: Vec<String> = self
            .config
            .namespaces
            .iter()
            .map(|namespace| namespace.to_string())
            .collect();
        namespaces.join(", ")
    }

    /// The scopes that a search of `requested` sends: `requested` when a
    /// configured namespace holds it, or else each configured namespace that
    /// `requested` holds.
    fn scopes_of(&self, requested: &NamespaceScope) -> Result<Vec<NamespaceScope>> {
        let namespaces = &self.config.namespaces;
        if namespaces
            .iter()
            .any(|namespace| namespace.encloses(requested))
        {
            return Ok(vec![requested.clone()]);
        }
        let held: Vec<NamespaceScope> = namespaces
            .iter()
            .filter(|namespace| requested.encloses(namespace))
            .map(|namespace| (**namespace).clone())
            .collect();
        if held.is_empty() {
            return Err(BackendError::not_found().with_code(format!(
                "outside the configured namespaces: {}",
                self.namespace_list()
            )));
        }
        Ok(held)
    }
}

impl Source for AgentCoreMemory {
    type Config = MemoryConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().list().get().search().ingest();

    fn validate_config(config: &MemoryConfig) -> std::result::Result<(), String> {
        config.check()
    }

    async fn init(config: MemoryConfig, clients: &SharedClients) -> Result<Self> {
        let memory_id = config.arn.memory_id().to_string();
        let ops: Arc<dyn MemoryOps> = match (&config.auth, &config.endpoint) {
            (EndpointAuth::SigV4(credentials), endpoint) => {
                let sdk = clients
                    .aws(credentials)
                    .sdk_config(&config.resolved_region())
                    .await;
                Arc::new(SdkMemoryOps::new(&sdk, memory_id, endpoint.as_deref()))
            }
            (auth, Some(url)) => {
                let endpoint = Endpoint::new(url, None, auth.clone())
                    .map_err(|error| BackendError::validation().with_code(error))?
                    .with_headers(config.headers.clone());
                Arc::new(HttpMemoryOps::new(
                    clients.rest(&endpoint).await?,
                    memory_id,
                ))
            }
            (_, None) => {
                return Err(BackendError::validation().with_code(DIRECT_NEEDS_SIGV4));
            }
        };
        Ok(AgentCoreMemory { ops, config })
    }

    fn source_description(&self) -> Option<String> {
        Some(format!(
            "ARN: {}\nNamespaces: {}\n",
            self.config.arn.as_str(),
            self.namespace_list()
        ))
    }

    fn hydration_plan(&self) -> HydrationPlan {
        crate::hydration::plan(&self.config)
    }
}

impl Lists for AgentCoreMemory {
    async fn list(&self, request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
        let page = self.ops.list_records(request).await?;
        let entries = page.items.into_iter().map(MemoryEntry::from).collect();
        Ok(Page::boxed(Page {
            items: entries,
            next: page.next,
        }))
    }
}

impl Gets for AgentCoreMemory {
    async fn get(&self, id: &BackendId) -> Result<Box<dyn FileProjection>> {
        Ok(Box::new(MemoryEntry::from(self.ops.get_record(id).await?)))
    }
}

impl Searches for AgentCoreMemory {
    async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
        let mut hits = Vec::new();
        // shortcut: one call after another, for at most `MAX_NAMESPACES`, and
        // the retry of `Mounted` sends each call again when one fails; send
        // them together, and retry each one, if a root search waits too long.
        for scope in self.scopes_of(&request.scope)? {
            let narrowed = SearchRequest {
                scope,
                ..request.clone()
            };
            hits.extend(self.ops.retrieve_records(&narrowed).await?);
        }
        let rank = |hit: &Scored<MemoryRecord>| hit.score.unwrap_or(f64::NEG_INFINITY);
        hits.sort_by(|a, b| rank(b).total_cmp(&rank(a)));
        // A record in two namespaces comes back from both calls.
        let mut seen = HashSet::new();
        hits.retain(|hit| seen.insert(hit.item.id.clone()));
        hits.truncate(request.limit.get());
        let k = hits.len();
        let corpus: Vec<&str> = hits.iter().map(|hit| hit.item.text.as_str()).collect();
        let terms = QueryTerms::new(&request.query, &corpus);
        Ok(hits
            .into_iter()
            .enumerate()
            .map(|(rank, hit)| {
                Scored {
                    item: MemoryEntry {
                        tier: Some(tier_of(rank, k)),
                        terms: Some(terms.clone()),
                        ..MemoryEntry::from(hit.item)
                    },
                    score: hit.score,
                }
                .boxed()
            })
            .collect())
    }
}

impl Ingests for AgentCoreMemory {
    /// The memory, the endpoint and the region that each call goes to, and
    /// the actor of the turns or the namespace of the notes.
    fn destination(config: &MemoryConfig, what: WriteBack) -> Option<Vec<String>> {
        let place = match what {
            WriteBack::Trajectory => config.write.trajectory.as_ref()?.actor.as_str(),
            WriteBack::Notes => config.write.notes.as_ref()?.namespace.as_str(),
        };
        Some(vec![
            config.arn.as_str().to_string(),
            config.endpoint.clone().unwrap_or_default(),
            config.resolved_region().to_string(),
            place.to_string(),
        ])
    }

    async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
        match item {
            WriteItem::Trajectory(batch) => self.append_turns(batch).await,
            WriteItem::Note { note, record } => self.put_note(note, record).await,
        }
    }
}

impl AgentCoreMemory {
    /// One `CreateEvent` as the actor of `write.trajectory`, stamped with the
    /// batch's newest turn. Its client token names the memory and the actor, so
    /// two writers to one memory each keep their copy.
    async fn append_turns(&self, batch: &TrajectoryBatch) -> Result<EventId> {
        let trajectory = self.config.write.trajectory.as_ref().ok_or_else(|| {
            BackendError::unsupported().with_code("this source does not write back")
        })?;
        let actor = &trajectory.actor;
        let at = batch
            .latest()
            .ok_or_else(|| BackendError::validation().with_code("empty event batch"))?;
        let memory_id = self.config.arn.memory_id();
        let client_token = batch.token_for(&[memory_id, actor]);
        tracing::debug!(
            "agentcore-memory: append_event memory_id={} actor_id={} session_id={} events={} event_timestamp={} client_token={}",
            memory_id,
            &**actor,
            batch.session.as_str(),
            batch.turns.len(),
            at_epoch_secs(at),
            client_token
        );
        self.ops.append_event(actor, &client_token, at, batch).await
    }

    /// One record in the namespace of `write.notes`, or an update of `record`.
    /// The client token of a create names the memory and the namespace, so
    /// two sources that keep one note in one memory each keep their copy. A
    /// note is a record with no strategy and not a `CreateEvent`, because a
    /// strategy rewrites an event and drops its metadata.
    async fn put_note(&self, note: &NoteCopy, record: Option<&BackendId>) -> Result<BackendId> {
        let notes =
            self.config.write.notes.as_ref().ok_or_else(|| {
                BackendError::unsupported().with_code("this source takes no notes")
            })?;
        let namespace = &notes.namespace;
        match record {
            None => {
                let token = note.token_for(&[self.config.arn.memory_id(), namespace.as_str()]);
                self.ops
                    .create_record(namespace.as_str(), &token, note)
                    .await
            }
            Some(id) => self.ops.update_record(id, namespace.as_str(), note).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::Ordering;

    use stash_backend::{
        AnySource, BackendDirPath, BackendErrorKind, Cursor, Mounted, NamespaceScope, Role,
        SessionId, Timestamp, Turn, from_epoch_secs,
    };

    use super::*;
    use crate::model::{MemoryRecord, MetadataBag, MetadataValue, StrategyType};
    use crate::ops::NamespaceFilter;
    use crate::ops::testing::FakeOps;
    use stash_backend::testing::fetched_at;
    use stash_backend::{Content, Namespace};

    /// A test that retries runs on paused time, so it counts attempts, not time.
    fn mounted(ops: FakeOps, writer: Option<&str>) -> Mounted<AgentCoreMemory> {
        let config = MemoryConfig {
            write: stash_backend::MemoryWrite {
                trajectory: writer.map(|actor| stash_backend::WriteTrajectory {
                    actor: actor.to_string().try_into().unwrap(),
                }),
                notes: None,
            },
            ..MemoryConfig::direct("mem-abcdefghij")
        };
        let writes = AgentCoreMemory::CAPABILITIES.write_backs(&config);
        Mounted::new(
            AgentCoreMemory::new(Arc::new(ops), config),
            stash_backend::Intervals::default(),
            &writes,
        )
        .with_clock(|| fetched_at().0)
    }

    fn record(id: &str, namespace: &str, text: &str) -> MemoryRecord {
        MemoryRecord {
            id: id.to_string(),
            namespace: BackendDirPath::parse(namespace).unwrap(),
            text: text.to_string(),
            created_at: Some(Timestamp(from_epoch_secs(1_700_000_000.0))),
            ..MemoryRecord::default()
        }
    }

    fn listing(records: Vec<MemoryRecord>) -> Page<MemoryRecord> {
        Page::last(records)
    }

    fn batch(stream: &str, turns: Vec<Turn>) -> TrajectoryBatch {
        TrajectoryBatch::new(SessionId::try_from(stream).unwrap(), turns)
    }

    /// The client token of a batch that the writer `actor` sends.
    fn token_of(batch: &TrajectoryBatch, actor: &str) -> String {
        batch.token_for(&["mem-abcdefghij", actor])
    }

    fn one_turn() -> Vec<Turn> {
        vec![Turn::new(
            Role::User,
            "hello",
            from_epoch_secs(1_700_000_000.0),
            "t1",
        )]
    }

    /// The body of `record`, as a read of its file gives it.
    async fn body(record: MemoryRecord) -> String {
        let id: BackendId = record.id.as_str().into();
        let content = mounted(FakeOps::new().with_record(record), None)
            .get(&id)
            .await
            .unwrap();
        text(&content)
    }

    fn text(content: &Content) -> String {
        String::from_utf8(content.bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_listed_record_becomes_a_named_entry_in_its_namespace() {
        let ops =
            FakeOps::new().listing(listing(vec![record("record-1", "actor/alice", "a fact")]));
        let page = mounted(ops, None).list(&ListRequest::new()).await.unwrap();

        let entry = &page.items[0];
        assert_eq!(&*entry.id, "record-1");
        assert_eq!(entry.path.to_string(), "actor/alice/2023-11-14__a-fact.md");
        assert_eq!(
            entry.content.as_ref().map(text).as_deref(),
            Some("a fact\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"),
            "content the listing returned inline is carried through"
        );
        assert_eq!(entry.preview.as_deref(), Some("a fact"));
        assert_eq!(entry.created_at, Some(from_epoch_secs(1_700_000_000.0)));
    }

    #[tokio::test]
    async fn a_record_whose_id_has_words_is_named_by_its_id() {
        let words = record("mem-team-deploy-runbook-v2", "", "Some longer text");
        let uuid = record(
            "mem-12345678-1234-1234-1234-123456789abc",
            "",
            "Team uses SQLAlchemy 2.0",
        );
        let page = mounted(FakeOps::new().listing(listing(vec![words, uuid])), None)
            .list(&ListRequest::new())
            .await
            .unwrap();
        assert_eq!(
            page.items[0].path.to_string(),
            "2023-11-14__team-deploy-runbook-v2.md"
        );
        assert_eq!(
            page.items[1].path.to_string(),
            "2023-11-14__team-uses-sqlalchemy-2-0.md",
            "a UUID carries no words, so the text names the file"
        );
    }

    #[tokio::test]
    async fn a_records_update_stamp_reaches_the_entry() {
        // The bag is the only place either transport carries it.
        let stamped = MemoryRecord {
            metadata: MetadataBag::from([(
                crate::model::UPDATED_AT_KEY.to_string(),
                MetadataValue::DateTime(from_epoch_secs(1_800_000_000.0)),
            )]),
            ..record("record-1", "", "body")
        };
        let page = mounted(FakeOps::new().listing(listing(vec![stamped])), None)
            .list(&ListRequest::new())
            .await
            .unwrap();
        assert_eq!(
            page.items[0].updated_at,
            Some(from_epoch_secs(1_800_000_000.0))
        );
    }

    #[tokio::test]
    async fn search_results_carry_their_score_and_content() {
        let ops = FakeOps::new().hits(
            NamespaceScope::All,
            vec![Scored {
                item: record("record-1", "team", "relevant"),
                score: Some(0.75),
            }],
        );
        let request = SearchRequest::new("query", NamespaceScope::All, NonZeroUsize::MIN);
        let hits = mounted(ops, None).search(&request).await.unwrap();

        assert_eq!(hits[0].score, Some(0.75));
        assert_eq!(
            hits[0].item.content.as_ref().map(text).as_deref(),
            Some("relevant\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n")
        );
    }

    #[tokio::test]
    async fn a_note_hit_previews_the_excerpt_of_its_tier() {
        let text = format!(
            "{}- Release builds sign the zebra artifact.\n",
            "- The build runs in the default container.\n".repeat(40)
        );
        let note = MemoryRecord {
            metadata: MetadataBag::from([(
                stash_backend::NOTE_KEY.to_string(),
                MetadataValue::Text("s1:build-steps".to_string()),
            )]),
            ..record("note-1", "notes", &text)
        };
        let ops = FakeOps::new().hits(
            NamespaceScope::All,
            vec![Scored {
                item: note,
                score: Some(0.9),
            }],
        );
        let request = SearchRequest::new("zebra artifact", NamespaceScope::All, NonZeroUsize::MIN);
        let hits = mounted(ops, None).search(&request).await.unwrap();

        let terms = QueryTerms::new("zebra artifact", &[&text]);
        let top = stash_backend::excerpt(&terms, &text, 1200);
        assert_eq!(hits[0].item.preview, Some(top));
    }

    fn subtree(path: &str) -> NamespaceScope {
        NamespaceScope::subtree(BackendDirPath::parse(path).unwrap())
    }

    fn exact(path: &str) -> NamespaceScope {
        NamespaceScope::exact(BackendDirPath::parse(path).unwrap())
    }

    fn showing(namespaces: &[&str], ops: FakeOps) -> AgentCoreMemory {
        let config = MemoryConfig {
            namespaces: namespaces
                .iter()
                .map(|namespace| Namespace::try_from(namespace.to_string()).unwrap())
                .collect(),
            ..MemoryConfig::direct("mem-abcdefghij")
        };
        config.check().unwrap();
        AgentCoreMemory::new(Arc::new(ops), config)
    }

    fn scored(id: &str, namespace: &str, score: f64) -> Scored<MemoryRecord> {
        Scored {
            item: record(id, namespace, id),
            score: Some(score),
        }
    }

    fn search_in(scope: NamespaceScope, top_k: usize) -> SearchRequest {
        SearchRequest::new("query", scope, NonZeroUsize::new(top_k).unwrap())
    }

    fn ids(hits: &[Scored<Box<dyn FileProjection>>]) -> Vec<&str> {
        hits.iter().map(|hit| hit.item.id()).collect()
    }

    #[tokio::test]
    async fn a_search_at_the_source_root_sends_only_the_configured_namespace() {
        let alice = subtree("actor/alice");
        let ops = FakeOps::new().hits(alice.clone(), vec![scored("a-1", "actor/alice", 0.5)]);
        let searched = ops.searched();
        let hits = showing(&["/actor/alice/*"], ops)
            .search(&search_in(NamespaceScope::All, 10))
            .await
            .unwrap();

        let searched = searched.lock().unwrap().clone();
        assert_eq!(searched, [alice]);
        assert_eq!(
            NamespaceFilter::of(&searched[0]),
            NamespaceFilter::Path("/actor/alice".to_string()),
            "the service gets the namespace path /actor/alice"
        );
        assert_eq!(ids(&hits), ["a-1"]);
    }

    #[tokio::test]
    async fn with_the_default_namespaces_a_root_search_is_one_call_at_the_root() {
        let ops = FakeOps::new().hits(NamespaceScope::All, vec![scored("r-1", "team", 0.5)]);
        let searched = ops.searched();
        let hits = showing(&["/*"], ops)
            .search(&search_in(NamespaceScope::All, 10))
            .await
            .unwrap();

        let searched = searched.lock().unwrap().clone();
        assert_eq!(searched, [NamespaceScope::All]);
        assert_eq!(
            NamespaceFilter::of(&searched[0]),
            NamespaceFilter::Path("/".to_string())
        );
        assert_eq!(ids(&hits), ["r-1"]);
    }

    #[tokio::test]
    async fn a_search_outside_each_configured_namespace_fails_and_names_them() {
        let ops = FakeOps::new();
        let calls = ops.calls();
        let memory = showing(&["/actor/alice/*", "/team"], ops);
        for outside in [
            subtree("actor/bob"),
            exact("actor/bob"),
            exact("actor"),
            subtree("team/facts"),
        ] {
            let error = memory.search(&search_in(outside.clone(), 10)).await.err();
            let error = error.unwrap_or_else(|| panic!("{outside} is not refused"));
            assert_eq!(error.kind, BackendErrorKind::NotFound, "{outside}");
            assert!(
                error.to_string().contains("/actor/alice/*, /team"),
                "{outside}: {error}"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "nothing reached the service"
        );

        let long: Vec<String> = (1..=5)
            .map(|n| format!("/strategies/semantic-{n}-abcdefghij/actors/alice/*"))
            .collect();
        let long_refs: Vec<&str> = long.iter().map(String::as_str).collect();
        let error = showing(&long_refs, FakeOps::new())
            .search(&search_in(subtree("actor/bob"), 10))
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&long.join(", ")),
            "each of five long namespaces is named: {error}"
        );
    }

    #[tokio::test]
    async fn a_search_above_or_inside_a_configured_namespace_sends_only_what_is_in_it() {
        let ops = FakeOps::new();
        let searched = ops.searched();
        let memory = showing(&["/actor/alice/*", "/team/*"], ops);
        for requested in [subtree("actor"), exact("actor/alice/facts")] {
            memory.search(&search_in(requested, 10)).await.unwrap();
        }
        assert_eq!(
            *searched.lock().unwrap(),
            [subtree("actor/alice"), exact("actor/alice/facts")]
        );
    }

    #[tokio::test]
    async fn a_root_search_merges_the_hits_of_each_namespace_by_score_once_each_up_to_top_k() {
        let (alice, team) = (subtree("actor/alice"), subtree("team"));
        // A record in both namespaces comes back from both calls.
        let ops = FakeOps::new()
            .hits(
                alice.clone(),
                vec![
                    scored("both", "team", 0.7),
                    scored("a-mid", "actor/alice", 0.5),
                    scored("a-low", "actor/alice", 0.2),
                ],
            )
            .hits(
                team.clone(),
                vec![scored("t-high", "team", 0.9), scored("both", "team", 0.7)],
            );
        let searched = ops.searched();
        let hits = showing(&["/actor/alice/*", "/team/*"], ops)
            .search(&search_in(NamespaceScope::All, 3))
            .await
            .unwrap();

        assert_eq!(*searched.lock().unwrap(), [alice, team]);
        assert_eq!(ids(&hits), ["t-high", "both", "a-mid"]);
    }

    #[tokio::test]
    async fn a_failed_call_fails_the_whole_search() {
        let ops = FakeOps::new()
            .hits(
                subtree("actor/alice"),
                vec![scored("a-1", "actor/alice", 0.9)],
            )
            .failing_in(subtree("team"));
        let error = showing(&["/actor/alice/*", "/team/*"], ops)
            .search(&search_in(NamespaceScope::All, 10))
            .await
            .err();
        assert_eq!(
            error,
            Some(BackendError::unavailable()),
            "the hits of /actor/alice are not returned without /team"
        );
    }

    #[tokio::test]
    async fn metadata_is_rendered_as_typed_yaml_after_the_text_and_the_preview_skips_it() {
        let metadata = MetadataBag::from([
            (
                "updated".to_string(),
                MetadataValue::DateTime(from_epoch_secs(1_700_000_000.0)),
            ),
            ("score".to_string(), MetadataValue::Number(2.5)),
            (
                "labels".to_string(),
                MetadataValue::TextList(vec!["architecture".to_string(), "memory".to_string()]),
            ),
        ]);
        let with_metadata = MemoryRecord {
            metadata,
            ..record("record-1", "", "Remember this.")
        };
        let ops = FakeOps::new().listing(listing(vec![with_metadata]));
        let page = mounted(ops, None).list(&ListRequest::new()).await.unwrap();
        let entry = &page.items[0];

        assert_eq!(
            text(entry.content.as_ref().unwrap()),
            "Remember this.\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\nlabels:\n- architecture\n- memory\nscore: 2.5\n\
             updated: \"2023-11-14T22:13:20Z\"\n````\n"
        );
        assert_eq!(entry.preview.as_deref(), Some("Remember this."));
    }

    #[tokio::test]
    async fn a_json_record_is_a_markdown_file_with_its_metadata_after_it() {
        let preference = MemoryRecord {
            strategy_type: Some(StrategyType::UserPreference),
            metadata: MetadataBag::from([(
                "x-amz-agentcore-memory-strategyType".to_string(),
                MetadataValue::Text("USER_PREFERENCE".to_string()),
            )]),
            ..record(
                "record-1",
                "",
                r#"{"context":"C","preference":"P","categories":["a","b"]}"#,
            )
        };
        let ops = FakeOps::new().listing(listing(vec![preference]));
        let page = mounted(ops, None).list(&ListRequest::new()).await.unwrap();
        let entry = &page.items[0];

        assert_eq!(
            text(entry.content.as_ref().unwrap()),
            "## Context\n\nC\n\n## Preference\n\nP\n\n## Categories\n\n- a\n- b\n\n\
             ````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\nx-amz-agentcore-memory-strategyType: USER_PREFERENCE\n````\n"
        );
        assert_eq!(
            entry.preview.as_deref(),
            Some("## Context\n\nC\n\n## Preference\n\nP")
        );
    }

    #[tokio::test]
    async fn the_metadata_block_quotes_each_string_that_yaml_could_read_as_another_type() {
        const LONG: &str = "the user prefers dark mode in every editor and wants the font size \
                            at fourteen points always";
        let text = |s: &str| MetadataValue::Text(s.to_string());
        let metadata = MetadataBag::from([
            (
                "at".to_string(),
                MetadataValue::DateTime(from_epoch_secs(1_700_000_000.0)),
            ),
            ("whole".to_string(), MetadataValue::Number(3.0)),
            ("part".to_string(), MetadataValue::Number(2.5)),
            (
                "labels".to_string(),
                MetadataValue::TextList(vec!["a".to_string(), "b c".to_string()]),
            ),
            ("empty-list".to_string(), MetadataValue::TextList(vec![])),
            ("plain".to_string(), text("hello")),
            ("multiline".to_string(), text("one\ntwo")),
            ("bool-word".to_string(), text("yes")),
            ("number-word".to_string(), text("42")),
            ("colon".to_string(), text("a: b")),
            ("hash".to_string(), text("#tag")),
            ("blank".to_string(), text("")),
            ("padded".to_string(), text(" x")),
            ("long".to_string(), text(LONG)),
            ("unknown".to_string(), MetadataValue::Unknown),
        ]);
        let rendered = body(MemoryRecord {
            metadata,
            ..record("record-1", "", "body")
        })
        .await;

        assert_eq!(
            rendered,
            format!(
                "body\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\nat: \"2023-11-14T22:13:20Z\"\nblank: \"\"\nbool-word: \"yes\"\n\
             colon: \"a: b\"\nempty-list: []\nhash: \"#tag\"\nlabels:\n- a\n- b c\n\
             long: {LONG}\nmultiline: |-\n  one\n  two\nnumber-word: \"42\"\npadded: \" x\"\n\
             part: 2.5\nplain: hello\nunknown: <unknown>\nwhole: 3.0\n````\n"
            )
        );
    }

    #[tokio::test]
    async fn empty_metadata_leaves_the_text_unchanged() {
        assert_eq!(
            body(record("record-1", "", "body")).await,
            "body\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"
        );
    }

    #[tokio::test]
    async fn a_batch_is_appended_under_the_writers_actor() {
        let ops = FakeOps::new();
        let appended = ops.appended();
        let sent = batch("session-1", one_turn());
        let id = mounted(ops, Some("alice"))
            .ingest(stash_backend::WriteItem::Trajectory(&sent))
            .await
            .unwrap();

        assert_eq!(&*id, "event-1");
        let seen = appended.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].actor_id, "alice");
        assert_eq!(seen[0].session_id, "session-1");
        assert_eq!(seen[0].at, from_epoch_secs(1_700_000_000.0));
        assert_eq!(seen[0].client_token, token_of(&sent, "alice"));
        assert_eq!(seen[0].turns, 1);
    }

    #[tokio::test]
    async fn the_batch_is_stamped_with_its_newest_turn() {
        // A harness may emit out of order.
        let ops = FakeOps::new();
        let appended = ops.appended();
        mounted(ops, Some("alice"))
            .ingest(stash_backend::WriteItem::Trajectory(&batch(
                "session-1",
                vec![
                    Turn::new(Role::User, "first", from_epoch_secs(30.0), "t1"),
                    Turn::new(Role::Assistant, "second", from_epoch_secs(10.0), "t2"),
                ],
            )))
            .await
            .unwrap();
        assert_eq!(appended.lock().unwrap()[0].at, from_epoch_secs(30.0));
    }

    #[tokio::test]
    async fn an_empty_batch_never_reaches_the_transport() {
        let ops = FakeOps::new();
        let appended = ops.appended();
        let memory = mounted(ops, Some("alice"));

        let no_turns = memory
            .ingest(stash_backend::WriteItem::Trajectory(&batch(
                "session-1",
                Vec::new(),
            )))
            .await
            .unwrap_err();
        assert_eq!(no_turns.code.as_deref(), Some("empty event batch"));
        assert!(appended.lock().unwrap().is_empty(), "it was not sent");
    }

    #[tokio::test]
    async fn appending_without_a_write_table_is_unsupported() {
        let err = mounted(FakeOps::new(), None)
            .ingest(stash_backend::WriteItem::Trajectory(&batch(
                "session-1",
                one_turn(),
            )))
            .await
            .unwrap_err();
        assert_eq!(err.kind, BackendErrorKind::Unsupported);
    }

    #[tokio::test(start_paused = true)]
    async fn a_throttled_read_is_retried_without_the_caller_knowing() {
        let ops = FakeOps::new()
            .with_record(record("record-1", "", "body"))
            .failing(2);
        let calls = ops.calls();
        let content = mounted(ops, None).get(&"record-1".into()).await.unwrap();
        assert_eq!(
            text(&content),
            "body\n\n````yaml\nstash-fetched-at: \"2026-10-14T09:30:00Z\"\n````\n"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retried_list_resumes_from_the_same_cursor() {
        let ops = FakeOps::new().failing(1);
        let cursors = ops.cursors();
        mounted(ops, None)
            .list(&ListRequest::new().resume_at(Cursor::new("page-2")))
            .await
            .unwrap();
        assert_eq!(
            *cursors.lock().unwrap(),
            vec![Some(Cursor::new("page-2")); 2]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_throttled_ingest_is_retried_under_the_same_client_token() {
        let ops = FakeOps::new().failing(1);
        let (calls, appended) = (ops.calls(), ops.appended());
        let sent = batch("session-1", one_turn());
        mounted(ops, Some("alice"))
            .ingest(stash_backend::WriteItem::Trajectory(&sent))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let appended = appended.lock().unwrap();
        assert_eq!(appended.len(), 1, "the failed attempt wrote nothing");
        assert_eq!(appended[0].client_token, token_of(&sent, "alice"));
    }

    #[tokio::test]
    async fn a_terminal_failure_is_not_retried() {
        let ops = FakeOps::new();
        let calls = ops.calls();
        let err = mounted(ops, None).get(&"ghost".into()).await.unwrap_err();
        assert_eq!(err, BackendError::not_found());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn two_writers_to_one_memory_send_their_own_tokens_and_a_retry_sends_the_same_one() {
        let reader = MemoryConfig::direct("mem-abcdefghij");
        assert!(
            !AgentCoreMemory::CAPABILITIES.writes(&reader, WriteBack::Trajectory),
            "a source with no write.trajectory does not write"
        );

        let sent = batch("s-1", one_turn());
        let tokens_of = |actor: &'static str| {
            let sent = sent.clone();
            async move {
                let ops = FakeOps::new();
                let appended = ops.appended();
                let writer = mounted(ops, Some(actor));
                assert!(writer.can(stash_backend::Capability::Ingest));
                writer
                    .ingest(stash_backend::WriteItem::Trajectory(&sent))
                    .await
                    .unwrap();
                writer
                    .ingest(stash_backend::WriteItem::Trajectory(&sent))
                    .await
                    .unwrap();
                let appended = appended.lock().unwrap();
                appended
                    .iter()
                    .map(|event| event.client_token.clone())
                    .collect::<Vec<_>>()
            }
        };
        let alice = tokens_of("alice").await;
        let bob = tokens_of("bob").await;
        assert_eq!(alice[0], alice[1], "a retry is stored once");
        assert_ne!(
            alice[0], bob[0],
            "another actor's copy of the same turns is not dropped as a duplicate"
        );
    }

    /// The config of the memory `mem-abcdefghij` with the keys `keys`.
    fn memory_config(keys: &str) -> MemoryConfig {
        let config: MemoryConfig = toml::from_str(&format!(
            "arn = \"arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mem-abcdefghij\"\n\
             auth = {{ sigv4 = {{}} }}\n{keys}"
        ))
        .unwrap();
        config.check().unwrap();
        config
    }

    /// A source of the memory `mem-abcdefghij` with the write keys `keys`.
    fn writing(ops: impl MemoryOps, keys: &str) -> Mounted<AgentCoreMemory> {
        let config = memory_config(keys);
        let writes = AgentCoreMemory::CAPABILITIES.write_backs(&config);
        Mounted::new(
            AgentCoreMemory::new(Arc::new(ops), config),
            stash_backend::Intervals::default(),
            &writes,
        )
        .with_clock(|| fetched_at().0)
    }

    #[tokio::test]
    async fn an_upserted_note_lists_back_with_its_key() {
        let memory = writing(FakeOps::new(), r#"write.notes.namespace = "/notes/alice/""#);

        let note = crate::ops::testing::build_steps();
        let newer = NoteCopy {
            text: "# Build steps\n\n## Key facts\n- Run `make lint` first.\n".into(),
            ..note.clone()
        };
        stash_backend::testing::assert_an_upserted_note_lists_back_with_its_key(
            &memory, &note, &newer,
        )
        .await;
    }

    #[tokio::test]
    async fn a_source_with_only_a_notes_write_takes_notes_and_writes_no_turn() {
        let ops = FakeOps::new();
        let (appended, created) = (ops.appended(), ops.created());
        let memory = writing(ops, r#"write.notes.namespace = "/notes/alice/""#);

        assert!(!memory.writes(WriteBack::Trajectory));
        let refused = memory
            .ingest(stash_backend::WriteItem::Trajectory(&batch(
                "session-1",
                one_turn(),
            )))
            .await;
        assert_eq!(refused.unwrap_err().kind, BackendErrorKind::Unsupported);
        assert!(memory.writes(WriteBack::Notes));
        memory
            .ingest(stash_backend::WriteItem::Note {
                note: &crate::ops::testing::build_steps(),
                record: None,
            })
            .await
            .unwrap();
        assert!(appended.lock().unwrap().is_empty());
        assert_eq!(created.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_note_goes_to_the_notes_namespace_under_a_token_of_the_memory_and_the_namespace() {
        let note = crate::ops::testing::build_steps();
        let created_by = |write: &'static str| {
            let note = note.clone();
            async move {
                let ops = FakeOps::new();
                let created = ops.created();
                writing(ops, write)
                    .ingest(stash_backend::WriteItem::Note {
                        note: &note,
                        record: None,
                    })
                    .await
                    .unwrap();
                created.lock().unwrap()[0].clone()
            }
        };

        let (alice, token) =
            created_by("write.trajectory.actor = \"a\"\nwrite.notes.namespace = \"/notes/alice/\"")
                .await;
        assert_eq!(alice.namespace.to_string(), "notes/alice");
        assert_eq!(
            token,
            note.token_for(&["mem-abcdefghij", "/notes/alice/"]),
            "the actor is not part of the token"
        );
        let (_, bob) = created_by(r#"write.notes.namespace = "/notes/bob/""#).await;
        assert_ne!(token, bob, "another namespace keeps its own copy");
    }

    #[test]
    fn a_memory_destination_is_the_store_that_its_calls_reach_and_its_actor_or_namespace() {
        let destinations = |keys: &str| {
            WriteBack::ALL.map(|what| AgentCoreMemory::destination(&memory_config(keys), what))
        };
        let both = "write.trajectory.actor = \"alice\"\nwrite.notes.namespace = \"/notes/alice/\"";
        let parts = |place: &str| {
            let arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mem-abcdefghij";
            Some(vec![
                arn.into(),
                String::new(),
                "us-east-1".into(),
                place.into(),
            ])
        };

        assert_eq!(destinations(both), [parts("alice"), parts("/notes/alice/")]);
        for (keys, moves) in [
            ("prefetch = [{ from = \"/team/*\" }]", false),
            ("region = \"us-east-1\"", false),
            ("region = \"us-west-2\"", true),
            ("endpoint = \"https://memory.example.com\"", true),
        ] {
            let edited = destinations(&format!("{both}\n{keys}"));
            assert_eq!(edited != destinations(both), moves, "{keys}");
        }
        assert_eq!(
            destinations(""),
            [None, None],
            "a source that writes nothing back has no destination"
        );
    }

    #[tokio::test]
    async fn a_retry_of_a_note_sends_the_same_client_token_and_request_identifier() {
        use serde_json::json;
        use stash_backend::stub::{StubEndpoint, StubResponse};

        let stub = StubEndpoint::serving(vec![
            StubResponse::status(503, "{}"),
            StubResponse::json(json!({
                "successfulRecords": [{ "memoryRecordId": "record-1", "status": "SUCCEEDED" }],
                "failedRecords": [],
            })),
        ])
        .await;
        let client = stash_backend::RestClient::new(
            stub.base_url(),
            stash_backend::Auth::Anonymous,
            std::time::Duration::from_secs(5),
        )
        .unwrap();
        let ops = HttpMemoryOps::new(Arc::new(client), "mem-abcdefghij");
        let note = crate::ops::testing::build_steps();

        let id = writing(ops, r#"write.notes.namespace = "/notes/alice/""#)
            .ingest(stash_backend::WriteItem::Note {
                note: &note,
                record: None,
            })
            .await
            .unwrap();

        assert_eq!(&*id, "record-1");
        let token = note.token_for(&["mem-abcdefghij", "/notes/alice/"]);
        let sent: Vec<(String, String)> = stub
            .requests()
            .iter()
            .map(|request| {
                let body = request.json();
                let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
                (
                    text(&body["clientToken"]),
                    text(&body["records"][0]["requestIdentifier"]),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [(token.clone(), token.clone()), (token.clone(), token)]
        );
    }

    #[test]
    fn the_sources_file_names_the_arn_and_each_namespace() {
        let namespaces = ["/actor/alice/*", "/team/*"]
            .map(|path| Namespace::try_from(path.to_string()).unwrap());
        let config = MemoryConfig {
            namespaces: namespaces.to_vec(),
            ..MemoryConfig::direct("mem-abcdefghij")
        };
        let memory = AgentCoreMemory::new(Arc::new(FakeOps::new()), config);
        assert_eq!(
            memory.source_description().unwrap(),
            "ARN: arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/mem-abcdefghij\n\
             Namespaces: /actor/alice/*, /team/*\n"
        );
    }
}
