use std::future::Future;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde_json::Value;
use tracing::Instrument;

use crate::capability::{
    Capability, CapabilitySet, Grouping, MAX_CALL_DURATION, WriteBack, WriteItem,
};
use crate::error::{BackendError, Result};
use crate::file_projection::Timestamp;

use crate::hydration::HydrationPlan;
use crate::observe;
use crate::render;
use crate::retry::RetryPolicy;
use crate::source::{SharedClients, Source};
use crate::tool_result::{CallFolder, Invocation, project};
use crate::tools::{ToolEntry, named};
use crate::types::{BackendEntry, BackendId, Content, ListRequest, Page, Scored, SearchRequest};

/// A running source, as the router, search, and sync see it. Each call that
/// [`can`](Self::can) does not allow returns `Unsupported`.
#[async_trait]
pub trait AnySource: Send + Sync {
    fn can(&self, capability: Capability) -> bool;

    /// When its records are fetched again and when they leave the mount. A
    /// `None` interval uses the mount's default.
    fn intervals(&self) -> Intervals {
        Intervals::default()
    }

    /// What the running source knows about itself, for its `_sources` file.
    fn source_description(&self) -> Option<String> {
        None
    }

    /// What the server of the source says about how to use it.
    fn instructions(&self) -> Option<String> {
        None
    }

    /// The tools that the source can call. Only a source that can
    /// [`invoke`](Self::invoke) has any.
    fn tools(&self) -> &[ToolEntry] {
        &[]
    }

    /// What to load when the mount starts.
    fn hydration_plan(&self) -> HydrationPlan {
        HydrationPlan::default()
    }

    /// Whether `attach` searches this source with the workspace's text.
    fn warms_from_workspace(&self) -> bool {
        false
    }

    async fn list(&self, _request: &ListRequest) -> Result<Page<BackendEntry>> {
        Err(BackendError::unsupported())
    }

    async fn get(&self, _id: &BackendId) -> Result<Content> {
        Err(BackendError::unsupported())
    }

    async fn search(&self, _request: &SearchRequest) -> Result<Vec<Scored<BackendEntry>>> {
        Err(BackendError::unsupported())
    }

    /// How a writer groups what it sends here.
    fn grouping(&self) -> Grouping {
        Grouping::default()
    }

    /// Whether the source writes `what` back.
    fn writes(&self, _what: WriteBack) -> bool {
        false
    }

    /// Write `item` back: the ID of its event or its record.
    async fn ingest(&self, _item: WriteItem<'_>) -> Result<BackendId> {
        Err(BackendError::unsupported())
    }

    async fn invoke(&self, _tool: &str, _input: &Value, _at: SystemTime) -> Result<CallFolder> {
        Err(BackendError::unsupported())
    }

    /// Stops the local process of the source, and waits for it to end. A
    /// source with no local process has nothing to stop.
    async fn stop(&self) {}
}

/// The two clocks of a source's files, from its config. `None` takes the
/// mount's default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Intervals {
    /// How long after a fetch a record is fetched again. Zero never fetches
    /// it again.
    pub refresh: Option<Duration>,
    /// How long a file stays in the mount after it was last written by a
    /// fetch or read by the agent.
    pub expiry: Option<Duration>,
}

/// A kind's runtime, as a source that the router can use: it calls the kind
/// through its [`CapabilitySet`], retries transient errors, and makes files of
/// the records.
pub struct Mounted<S: Source> {
    source: S,
    intervals: Intervals,
    /// `S::CAPABILITIES`, less what the config and the running source do not do.
    capabilities: CapabilitySet<S>,
    warms_from_workspace: bool,
    /// The kind and the name of the source, which its `call` spans carry.
    label: Option<(&'static str, String)>,
    /// The tools of the source, named once when it starts.
    tools: Vec<ToolEntry>,
    /// What the source writes back, as its config says.
    writes: Vec<WriteBack>,
    /// The time of each fetch, which the files of the records show.
    clock: fn() -> SystemTime,
}

impl<S: Source> Mounted<S> {
    /// `writes` is what [`CapabilitySet::writes`] says of the config that made
    /// `source`. [`init`](Self::init) asks it.
    pub fn new(source: S, intervals: Intervals, writes: &[WriteBack]) -> Self {
        let mut capabilities = S::CAPABILITIES;
        let offers = capabilities.offers;
        capabilities.retain(|capability| {
            (!writes.is_empty() || capability != Capability::Ingest)
                && offers.is_none_or(|offers| offers(&source, capability))
        });
        let tools = capabilities
            .tools
            .map_or_else(Vec::new, |tools| named(&tools(&source)));
        Mounted {
            source,
            intervals,
            capabilities,
            warms_from_workspace: false,
            label: None,
            tools,
            writes: writes.to_vec(),
            clock: SystemTime::now,
        }
    }

    /// Takes the time of each fetch from `clock`, so a test can compare the
    /// whole file of a record.
    pub fn with_clock(mut self, clock: fn() -> SystemTime) -> Self {
        self.clock = clock;
        self
    }

    /// Names the source in its `call` spans, by its kind and the name that the
    /// user gave it. A request below a source with no label is not counted.
    pub fn labelled(mut self, kind: &'static str, name: &str) -> Self {
        self.label = Some((kind, name.to_owned()));
        self
    }

    /// Runs `call`, one capability call with its retries, in a `call` span.
    async fn observed<T>(&self, call: impl Future<Output = Result<T>>) -> Result<T> {
        let (kind, name) = self.label.as_ref().map_or((None, None), |(kind, name)| {
            (Some(*kind), Some(name.as_str()))
        });
        call.instrument(observe::call_span(kind, name)).await
    }

    /// Lets `attach` search this source with the workspace's text. That text
    /// must reach only the user's own memory, so the `sources!` list sets it for
    /// each kind that it marks `memory`, and for no other.
    pub fn warming_from_workspace(mut self, warms: bool) -> Self {
        self.warms_from_workspace = warms;
        self
    }

    /// Builds the source from `config`, and asks its capabilities what it
    /// writes back.
    pub async fn init(
        config: S::Config,
        clients: &SharedClients,
        intervals: Intervals,
    ) -> Result<Self> {
        let writes = S::CAPABILITIES.write_backs(&config);
        Ok(Mounted::new(
            S::init(config, clients).await?,
            intervals,
            &writes,
        ))
    }
}

#[async_trait]
impl<S: Source> AnySource for Mounted<S> {
    fn can(&self, capability: Capability) -> bool {
        self.capabilities.has(capability)
    }

    fn intervals(&self) -> Intervals {
        self.intervals
    }

    fn source_description(&self) -> Option<String> {
        self.source.source_description()
    }

    fn instructions(&self) -> Option<String> {
        self.source.instructions()
    }

    fn tools(&self) -> &[ToolEntry] {
        &self.tools
    }

    fn hydration_plan(&self) -> HydrationPlan {
        self.source.hydration_plan()
    }

    fn warms_from_workspace(&self) -> bool {
        self.warms_from_workspace
    }

    async fn list(&self, request: &ListRequest) -> Result<Page<BackendEntry>> {
        self.observed(async {
            let list = self
                .capabilities
                .list
                .ok_or_else(BackendError::unsupported)?;
            let page = RetryPolicy::default()
                .run(|| list(&self.source, request))
                .await?;
            let fetched_at = Timestamp((self.clock)());
            Ok(Page {
                items: page
                    .items
                    .iter()
                    .map(|record| render::entry(record.as_ref(), fetched_at))
                    .collect::<Result<_>>()?,
                next: page.next,
            })
        })
        .await
    }

    async fn get(&self, id: &BackendId) -> Result<Content> {
        self.observed(async {
            let get = self
                .capabilities
                .get
                .ok_or_else(BackendError::unsupported)?;
            let record = RetryPolicy::default().run(|| get(&self.source, id)).await?;
            render::content(record.as_ref(), Timestamp((self.clock)()))
        })
        .await
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<Scored<BackendEntry>>> {
        self.observed(async {
            let search = self
                .capabilities
                .search
                .ok_or_else(BackendError::unsupported)?;
            let results = RetryPolicy::default()
                .run(|| search(&self.source, request))
                .await?;
            let fetched_at = Timestamp((self.clock)());
            results
                .iter()
                .map(|result| {
                    Ok(Scored {
                        item: render::entry(result.item.as_ref(), fetched_at)?,
                        score: result.score,
                    })
                })
                .collect()
        })
        .await
    }

    fn grouping(&self) -> Grouping {
        self.capabilities
            .grouping
            .map_or_else(Grouping::default, |grouping| grouping(&self.source))
    }

    fn writes(&self, what: WriteBack) -> bool {
        self.capabilities.ingest.is_some() && self.writes.contains(&what)
    }

    async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
        self.observed(async {
            let ingest = self
                .capabilities
                .ingest
                .filter(|_| self.writes(item.write_back()))
                .ok_or_else(|| {
                    BackendError::unsupported().with_code("this source does not write that back")
                })?;
            RetryPolicy::default()
                .run(|| ingest(&self.source, item))
                .await
        })
        .await
    }

    /// Never retried: the tool can have side effects, and a failed call already
    /// gives a folder that says why. A tool that the source did not list is
    /// an error, and nothing is called.
    async fn invoke(&self, tool: &str, input: &Value, at: SystemTime) -> Result<CallFolder> {
        self.observed(async {
            let invoke = self
                .capabilities
                .invoke
                .ok_or_else(BackendError::unsupported)?;
            let Some(named) = self.tools.iter().find(|named| named.name == tool) else {
                return Err(
                    BackendError::unsupported().with_code(format!("no tool is named {tool}"))
                );
            };
            let call = Invocation {
                tool,
                stem: &named.stem,
                input,
                at,
            };
            let answer = tokio::time::timeout(MAX_CALL_DURATION, invoke(&self.source, &call))
                .await
                .unwrap_or_else(|_| {
                    Err(BackendError::timeout().with_code(format!(
                        "the call did not finish within {} s; the server may still run it",
                        MAX_CALL_DURATION.as_secs()
                    )))
                });
            let result = answer.unwrap_or_else(|error| project(&call, &Err(error)));
            // A record that cannot render fails the call, and its folder says why.
            CallFolder::of(&call, result).or_else(|error| {
                tracing::warn!(
                    "tool {tool}: the source could not make the files of its answer: {error}"
                );
                CallFolder::of(&call, project(&call, &Err(error)))
            })
        })
        .await
    }

    async fn stop(&self) {
        self.source.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, SystemTime};

    use serde::Serialize;
    use stash_path::NamespaceScope;

    use super::*;
    use crate::capability::{Gets, Ingests, Invokes, Lists, Searches};
    use crate::events::{EventId, NoteCopy, SessionId, TrajectoryBatch};
    use crate::file_projection::{FileProjection, Templates, Timestamp};
    use crate::render::dated_name;
    use crate::tool_result::{Invocation, InvokeResult, project};
    use crate::tools::ToolDescriptor;
    use crate::{BackendErrorKind, CallFailure, Cursor};
    use stash_path::BackendDirPath;
    use stash_path::FileName;

    #[derive(Clone, Serialize)]
    struct Note {
        key: String,
        #[serde(skip)]
        folder: BackendDirPath,
        title: String,
        text: String,
        created: Option<Timestamp>,
    }

    static NOTE: Templates = Templates::new(
        "{{ title }}\n\n{{ text }}\nfiled {{ created_at | date }} as {{ id }}\nfetched {{ fetched_at }}\n",
        Templates::PREVIEW_FROM_BODY,
    );

    impl FileProjection for Note {
        fn templates(&self) -> &'static Templates {
            &NOTE
        }

        fn id(&self) -> &str {
            &self.key
        }

        fn file_name(&self) -> Result<FileName> {
            dated_name(self.created, &self.title)
        }

        fn dir(&self) -> &BackendDirPath {
            &self.folder
        }

        fn created_at(&self) -> Option<Timestamp> {
            self.created
        }
    }

    /// A kind that lists, gets, searches, and ingests a fixed set of notes.
    #[derive(Default)]
    struct Notes {
        notes: Vec<Note>,
        /// Fail this many calls with a transient error first.
        throttle: AtomicU32,
        calls: AtomicU32,
        /// The writer's actor, from the config. A source with none is read-only.
        actor: Option<String>,
        /// The token of each batch that the source wrote.
        appended: Mutex<Vec<String>>,
        /// Whether the config takes notes.
        takes_notes: bool,
        /// Each note that the source kept.
        kept: Mutex<Vec<NoteCopy>>,
        /// The capability that the running source says that it does not do.
        withheld: Option<Capability>,
        /// Each tool call waits forever.
        stalls: bool,
        /// The name of the one tool, when it is not `t`.
        tool: Option<&'static str>,
    }

    impl Notes {
        fn with(notes: Vec<Note>) -> Self {
            Notes {
                notes,
                ..Notes::default()
            }
        }

        fn writing_as(self, actor: &str) -> Self {
            Notes {
                actor: Some(actor.into()),
                ..self
            }
        }

        fn taking_notes(self) -> Self {
            Notes {
                takes_notes: true,
                ..self
            }
        }

        /// The config that made this source: its actor, and whether it takes
        /// notes.
        fn config(&self) -> (Option<String>, bool) {
            (self.actor.clone(), self.takes_notes)
        }

        fn call(&self) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self
                .throttle
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            {
                Ok(_) => Err(BackendError::throttled()),
                Err(_) => Ok(()),
            }
        }
    }

    impl Source for Notes {
        /// The writer's actor, and whether the source takes notes.
        type Config = (Option<String>, bool);
        const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new()
            .list()
            .get()
            .search()
            .ingest()
            .invoke()
            .offered_by(|notes, capability| notes.withheld != Some(capability));

        async fn init(
            (actor, takes_notes): (Option<String>, bool),
            _clients: &SharedClients,
        ) -> Result<Self> {
            Ok(Notes {
                actor,
                takes_notes,
                ..Notes::with(vec![release_notes()])
            })
        }
    }

    impl Lists for Notes {
        /// The notes, then each kept note, with no key.
        async fn list(&self, _request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
            self.call()?;
            let kept = self.kept.lock().unwrap();
            let kept = kept.iter().enumerate().map(|(n, note)| Note {
                key: format!("kept-{}", n + 1),
                folder: BackendDirPath::root(),
                title: note.name.clone(),
                text: note.text.clone(),
                created: Some(Timestamp(note.saved_at)),
            });
            Ok(Page::last(self.notes.iter().cloned().chain(kept).collect())
                .with_next(Cursor::new("2"))
                .boxed())
        }
    }

    impl Gets for Notes {
        async fn get(&self, id: &BackendId) -> Result<Box<dyn FileProjection>> {
            self.call()?;
            let note = self.notes.iter().find(|note| note.key == **id);
            Ok(Box::new(note.cloned().ok_or_else(BackendError::not_found)?))
        }
    }

    impl Invokes for Notes {
        fn tools(&self) -> Vec<ToolDescriptor> {
            let name = self.tool.unwrap_or("t");
            vec![serde_json::from_value(serde_json::json!({ "name": name })).unwrap()]
        }

        /// `own_layout` and `own_previews` return records of their own layout
        /// (one `Inline` record, one `Preview` record), `unrendered` returns a
        /// record that cannot render, and each other tool returns the
        /// `_tools_results/` folder of the text `done`.
        async fn invoke(&self, call: &Invocation<'_>) -> Result<InvokeResult> {
            self.call()?;
            if self.stalls {
                std::future::pending::<()>().await;
            }
            let own = |projection: Box<dyn FileProjection>, presentation| InvokeResult {
                records: vec![crate::ProjectedRecord {
                    projection,
                    presentation,
                    role: crate::RecordRole::Content,
                }],
                summary: Some("done".to_string()),
                failure: None,
            };
            Ok(match call.tool {
                "own_layout" => own(Box::new(release_notes()), crate::Presentation::Inline),
                "own_previews" => own(Box::new(release_notes()), crate::Presentation::Preview),
                "unrendered" => own(Box::new(Unrendered), crate::Presentation::Inline),
                _ => project(
                    call,
                    &Ok(serde_json::from_value(serde_json::json!({
                        "content": [{ "type": "text", "text": "done" }]
                    }))
                    .unwrap()),
                ),
            })
        }
    }

    /// A record whose file has no name.
    #[derive(Serialize)]
    struct Unrendered;

    impl FileProjection for Unrendered {
        fn templates(&self) -> &'static Templates {
            &NOTE
        }

        fn id(&self) -> &str {
            "unrendered"
        }

        fn file_name(&self) -> Result<FileName> {
            Err(BackendError::malformed("no name"))
        }
    }

    impl Searches for Notes {
        async fn search(
            &self,
            _request: &SearchRequest,
        ) -> Result<Vec<Scored<Box<dyn FileProjection>>>> {
            self.call()?;
            Ok(self
                .notes
                .iter()
                .cloned()
                .map(|note| {
                    Scored {
                        item: note,
                        score: Some(0.5),
                    }
                    .boxed()
                })
                .collect())
        }
    }

    impl Ingests for Notes {
        fn destination(
            (actor, takes): &(Option<String>, bool),
            what: WriteBack,
        ) -> Option<Vec<String>> {
            match what {
                WriteBack::Trajectory => actor.clone().map(|actor| vec!["notes-1".into(), actor]),
                WriteBack::Notes => takes.then(|| vec!["notes-1".into()]),
            }
        }

        fn grouping(&self) -> Grouping {
            Grouping {
                min_records: 1,
                ..Grouping::default()
            }
        }

        /// Each note is a new record, also an update.
        async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId> {
            self.call()?;
            let batch = match item {
                WriteItem::Trajectory(batch) => batch,
                WriteItem::Note { note, .. } => {
                    let mut kept = self.kept.lock().unwrap();
                    kept.push(note.clone());
                    return Ok(format!("kept-{}", kept.len()).as_str().into());
                }
            };
            let actor = self
                .actor
                .as_deref()
                .ok_or_else(BackendError::unsupported)?;
            let mut appended = self.appended.lock().unwrap();
            appended.push(batch.token_for(&["notes-1", actor]));
            let event: EventId = format!("evt-{}", appended.len()).as_str().into();
            Ok(event)
        }
    }

    fn release_notes() -> Note {
        Note {
            key: "note-release-1".into(),
            folder: BackendDirPath::parse("team/news").unwrap(),
            title: "Release Notes!".into(),
            text: "Rust 1.98 shipped.".into(),
            created: Some(Timestamp(
                SystemTime::UNIX_EPOCH + Duration::from_secs(1_791_936_000),
            )),
        }
    }

    fn mounted(notes: Notes) -> Mounted<Notes> {
        let writes = Notes::CAPABILITIES.write_backs(&notes.config());
        Mounted::new(notes, Intervals::default(), &writes).with_clock(fixed_clock)
    }

    fn fixed_clock() -> SystemTime {
        crate::testing::fetched_at().0
    }

    fn note_item(note: &NoteCopy) -> WriteItem<'_> {
        WriteItem::Note { note, record: None }
    }

    fn build_steps() -> NoteCopy {
        NoteCopy {
            store: "s1".into(),
            name: "build-steps".into(),
            text: "# Build steps\n".into(),
            saved_at: SystemTime::UNIX_EPOCH,
        }
    }

    fn search_all() -> SearchRequest {
        SearchRequest::new("q", NamespaceScope::All, NonZeroUsize::MIN)
    }

    #[tokio::test]
    async fn a_record_becomes_a_file_named_by_its_date_and_title_in_its_folder() {
        let source = mounted(Notes::with(vec![release_notes()]));
        let results = source.search(&search_all()).await.unwrap();
        let entry = &results[0].item;

        assert_eq!(
            entry.path.to_string(),
            "team/news/2026-10-14__release-notes.md"
        );
        assert_eq!(
            entry.disambiguated_path.as_ref().unwrap().to_string(),
            "team/news/2026-10-14__release-notes__1930a95f1fffcbaf.md"
        );
        let body = String::from_utf8(entry.content.as_ref().unwrap().bytes.to_vec()).unwrap();
        assert_eq!(
            body,
            "Release Notes!\n\nRust 1.98 shipped.\nfiled 2026-10-14 as note-release-1\n\
             fetched 2026-10-14T09:30:00Z\n"
        );
        assert_eq!(
            entry.preview.as_deref(),
            Some("Release Notes! | Rust 1.98 shipped. | filed 2026-10-14 as note-release-1")
        );
        assert_eq!(results[0].score, Some(0.5));
    }

    #[tokio::test]
    async fn a_record_with_no_date_and_no_words_is_named_undated_and_untitled() {
        let note = Note {
            title: "!!!".into(),
            created: None,
            folder: BackendDirPath::root(),
            ..release_notes()
        };
        let source = mounted(Notes::with(vec![note]));
        let entry = &source.search(&search_all()).await.unwrap()[0].item;
        assert_eq!(entry.path.to_string(), "undated__untitled.md");
    }

    #[tokio::test]
    async fn a_listed_record_has_its_body_and_the_cursor_passes_through() {
        let source = mounted(Notes::with(vec![release_notes()]));
        let page = source.list(&ListRequest::new()).await.unwrap();
        let entry = &page.items[0];
        let content = entry
            .content
            .as_ref()
            .expect("a listed record has its body");
        assert!(content.bytes.starts_with(b"Release Notes!\n"));
        assert!(entry.preview.is_some());
        assert_eq!(page.next, Some(Cursor::new("2")));
    }

    #[test]
    fn a_kind_can_get_only_when_it_declares_get() {
        let notes = mounted(Notes::with(vec![release_notes()]));
        let thread = Mounted::new(Thread, Intervals::default(), &[]);

        assert!(notes.can(Capability::Get));
        assert!(
            !thread.can(Capability::Get),
            "core never refreshes the records of a kind with no get"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn each_call_retries_a_transient_failure_and_an_absent_record_is_not_retried() {
        let source = mounted(
            Notes::with(vec![release_notes()])
                .writing_as("alice")
                .taking_notes(),
        );
        let id: BackendId = "note-release-1".into();
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        let note = build_steps();
        let throttle_once = || source.source.throttle.store(1, Ordering::SeqCst);
        let calls = || source.source.calls.load(Ordering::SeqCst);

        throttle_once();
        assert!(source.list(&ListRequest::new()).await.is_ok());
        throttle_once();
        assert!(source.get(&id).await.is_ok());
        throttle_once();
        assert!(source.search(&search_all()).await.is_ok());
        throttle_once();
        assert!(source.ingest(WriteItem::Trajectory(&batch)).await.is_ok());
        throttle_once();
        assert!(source.ingest(note_item(&note)).await.is_ok());
        assert_eq!(calls(), 10, "each of the five calls was tried two times");

        let absent = source.get(&"ghost".into()).await.unwrap_err();
        assert_eq!(absent.kind, BackendErrorKind::NotFound);
        assert_eq!(calls(), 11, "a terminal error is not retried");
    }

    #[tokio::test(start_paused = true)]
    async fn each_capability_call_is_one_call_span_that_names_the_source() {
        let (spans, _guard) = crate::spans::capture();
        let source = mounted(
            Notes::with(vec![release_notes()])
                .writing_as("alice")
                .taking_notes(),
        )
        .labelled("agentcore-memory", "team");
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        let note = build_steps();
        source.source.throttle.store(1, Ordering::SeqCst);

        source.list(&ListRequest::new()).await.unwrap();
        source.get(&"note-release-1".into()).await.unwrap();
        source.search(&search_all()).await.unwrap();
        source.ingest(WriteItem::Trajectory(&batch)).await.unwrap();
        source.ingest(note_item(&note)).await.unwrap();
        source
            .invoke("t", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();
        source.get(&"ghost".into()).await.unwrap_err();

        let calls = spans.take_named("call");
        assert_eq!(
            calls.len(),
            7,
            "one span for each call; the retry of the first is inside its span"
        );
        assert!(calls.iter().all(|call| {
            call.field("stash.source.kind") == Some("agentcore-memory")
                && call.field("stash.source.name") == Some("team")
        }));
    }

    #[tokio::test]
    async fn a_source_with_no_label_makes_a_call_span_with_no_kind_or_name() {
        let (spans, _guard) = crate::spans::capture();
        let source = mounted(Notes::with(vec![release_notes()]));

        source.search(&search_all()).await.unwrap();

        let calls = spans.take_named("call");
        assert_eq!(calls[0].field("stash.source.kind"), None);
        assert_eq!(calls[0].field("stash.source.name"), None);
    }

    #[test]
    fn each_error_kind_has_one_label_that_reads_back_as_that_kind() {
        assert_eq!(
            BackendErrorKind::ALL.map(BackendErrorKind::label),
            [
                "not_found",
                "access_denied",
                "throttled",
                "unavailable",
                "timeout",
                "validation",
                "malformed",
                "unsupported",
                "rejected",
                "resource_too_large",
                "other",
            ]
        );
        for kind in BackendErrorKind::ALL {
            assert_eq!(BackendErrorKind::from_label(kind.label()), Some(kind));
        }
        assert_eq!(BackendErrorKind::from_label("teapot"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_call_is_not_retried_after_a_transient_failure() {
        let source = mounted(Notes::default());
        source.source.throttle.store(1, Ordering::SeqCst);

        let failed = source
            .invoke("t", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        assert_eq!(
            failed.failure.as_ref().map(CallFailure::kind),
            Some(BackendErrorKind::Throttled)
        );
        assert!(failed.summary.contains("throttled"), "{}", failed.summary);
        assert_eq!(source.source.calls.load(Ordering::SeqCst), 1);
        assert!(source.can(Capability::Invoke));
    }

    #[tokio::test]
    async fn a_call_gives_a_folder_next_to_the_file_of_its_tool() {
        let source = mounted(Notes {
            tool: Some("github/search"),
            ..Notes::default()
        });

        let folder = source
            .invoke("github/search", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        assert_eq!(source.tools()[0].schema_file(), "_tools/github_search.json");
        assert!(
            folder.records[0]
                .entry
                .path
                .to_string()
                .starts_with("_tools_results/github_search/"),
            "{:?}",
            folder.records[0].entry.path
        );
        assert_eq!(folder.summary, "done");
        assert!(!folder.is_error());
    }

    #[tokio::test]
    async fn a_kinds_own_layout_takes_the_place_of_the_results_folder_and_keeps_the_summary() {
        let source = mounted(Notes {
            tool: Some("own_layout"),
            ..Notes::default()
        });

        let folder = source
            .invoke("own_layout", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        assert!(!folder.is_generic(), "no `_tools_results/` file");
        let [record] = folder.records.as_slice() else {
            panic!("one record: {:?}", folder.records);
        };
        assert_eq!(record.presentation, crate::Presentation::Inline);
        assert_eq!(
            record.entry.id,
            BackendId::from("note-release-1"),
            "the record keeps its id"
        );
        assert_eq!(
            record.entry.path.to_string(),
            "team/news/2026-10-14__release-notes.md"
        );
        let body = &record.entry.content.as_ref().expect("its content").bytes;
        let body = std::str::from_utf8(body).unwrap();
        assert!(
            body.contains("Rust 1.98 shipped."),
            "Mounted renders the record: {body}"
        );
        assert_eq!(folder.summary, "done");
        assert!(!folder.is_error());
    }

    #[tokio::test]
    async fn a_record_of_a_layout_carries_its_preview_for_the_output_of_the_call() {
        let source = mounted(Notes {
            tool: Some("own_previews"),
            ..Notes::default()
        });

        let folder = source
            .invoke("own_previews", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        let [record] = folder.records.as_slice() else {
            panic!("one record: {:?}", folder.records);
        };
        assert_eq!(record.presentation, crate::Presentation::Preview);
        let preview = record.entry.preview.as_deref().unwrap_or_default();
        assert!(
            preview.contains("Rust 1.98 shipped."),
            "the preview template of the record: {preview}"
        );
    }

    #[tokio::test]
    async fn a_record_that_cannot_render_fails_the_call_with_a_folder_that_says_why() {
        let source = mounted(Notes {
            tool: Some("unrendered"),
            ..Notes::default()
        });

        let folder = source
            .invoke("unrendered", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap();

        assert!(
            folder.records[0]
                .entry
                .path
                .to_string()
                .starts_with("_tools_results/unrendered/"),
            "{:?}",
            folder.records[0].entry.path
        );
        assert!(folder.is_generic());
        assert_eq!(
            folder.failure.as_ref().map(CallFailure::kind),
            Some(BackendErrorKind::Malformed)
        );
        assert!(folder.summary.contains("no name"), "{}", folder.summary);
    }

    #[tokio::test]
    async fn a_tool_that_the_source_did_not_list_is_refused_and_not_called() {
        let source = mounted(Notes::default());

        let refused = source
            .invoke("ghost", &Value::Null, SystemTime::UNIX_EPOCH)
            .await
            .unwrap_err();

        assert_eq!(refused.kind, BackendErrorKind::Unsupported);
        assert!(
            refused.to_string().contains("no tool is named ghost"),
            "{refused}"
        );
        assert_eq!(source.source.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_that_does_not_finish_in_time_still_gives_a_folder_that_says_so() {
        let source = mounted(Notes {
            stalls: true,
            ..Notes::default()
        });

        let folder = tokio::time::timeout(
            Duration::from_secs(600),
            source.invoke("t", &Value::Null, SystemTime::UNIX_EPOCH),
        )
        .await
        .expect("the deadline ends the call")
        .unwrap();

        assert_eq!(
            folder.failure.as_ref().map(CallFailure::kind),
            Some(BackendErrorKind::Timeout)
        );
        assert_eq!(
            folder.summary,
            "error: timed out (the call did not finish within 300 s; the server may still \
             run it)"
        );
    }

    #[tokio::test]
    async fn only_a_source_whose_config_writes_back_ingests_and_it_gets_the_batch_as_sync_made_it()
    {
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());

        let reader = mounted(Notes::default());
        assert!(!reader.can(Capability::Ingest));
        assert_eq!(
            reader
                .ingest(WriteItem::Trajectory(&batch))
                .await
                .unwrap_err()
                .kind,
            BackendErrorKind::Unsupported
        );
        assert_eq!(
            reader.source.calls.load(Ordering::SeqCst),
            0,
            "a read-only source is never asked to write"
        );

        let writer = mounted(Notes::default().writing_as("alice"));
        assert!(writer.can(Capability::Ingest));
        assert_eq!(
            &*writer.ingest(WriteItem::Trajectory(&batch)).await.unwrap(),
            "evt-1"
        );
        assert_eq!(
            *writer.source.appended.lock().unwrap(),
            vec![batch.token_for(&["notes-1", "alice"])]
        );
    }

    #[tokio::test]
    async fn a_call_that_the_running_source_does_not_offer_is_unsupported_and_never_reaches_it() {
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        for withheld in [
            Capability::List,
            Capability::Get,
            Capability::Search,
            Capability::Ingest,
            Capability::Invoke,
        ] {
            let source = mounted(Notes {
                withheld: Some(withheld),
                ..Notes::with(vec![release_notes()])
                    .writing_as("alice")
                    .taking_notes()
            });
            assert!(!source.can(withheld), "{withheld}");
            let refused = match withheld {
                Capability::List => source.list(&ListRequest::new()).await.map(drop),
                Capability::Get => source.get(&"note-release-1".into()).await.map(drop),
                Capability::Search => source.search(&search_all()).await.map(drop),
                Capability::Ingest => source.ingest(WriteItem::Trajectory(&batch)).await.map(drop),
                Capability::Invoke => source
                    .invoke("t", &Value::Null, SystemTime::UNIX_EPOCH)
                    .await
                    .map(drop),
            };
            assert_eq!(
                refused.unwrap_err().kind,
                BackendErrorKind::Unsupported,
                "{withheld}"
            );
            assert_eq!(source.source.calls.load(Ordering::SeqCst), 0, "{withheld}");
        }
    }

    #[tokio::test]
    async fn a_source_writes_notes_back_only_for_a_config_that_takes_notes() {
        let clients = SharedClients::default();
        let init = |config| Mounted::<Notes>::init(config, &clients, Intervals::default());

        assert!(
            !Mounted::new(Notes::default().taking_notes(), Intervals::default(), &[])
                .writes(WriteBack::Notes),
            "a source writes nothing back until it is told what its config writes"
        );
        assert!(!init((None, false)).await.unwrap().writes(WriteBack::Notes));
        let notes_only = init((None, true)).await.unwrap();
        assert!(notes_only.writes(WriteBack::Notes));
        assert!(!notes_only.writes(WriteBack::Trajectory));
        let lists_only = Mounted::<ListsOnly>::init((), &clients, Intervals::default());
        assert!(!lists_only.await.unwrap().writes(WriteBack::Notes));
        assert!(!ListsOnly::CAPABILITIES.writes(&(), WriteBack::Notes));
    }

    #[tokio::test]
    async fn a_source_whose_config_takes_no_notes_refuses_a_note_and_sends_nothing() {
        let source = mounted(Notes::default().writing_as("alice"));

        let refused = source.ingest(note_item(&build_steps())).await.unwrap_err();

        assert_eq!(
            refused,
            BackendError::unsupported().with_code("this source does not write that back")
        );
        assert_eq!(source.source.calls.load(Ordering::SeqCst), 0);
        assert!(source.source.kept.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_source_that_takes_only_notes_refuses_a_turn() {
        let batch = TrajectoryBatch::new(SessionId::try_from("s-1").unwrap(), Vec::new());
        let source = mounted(Notes::default().taking_notes());

        assert!(!source.writes(WriteBack::Trajectory));
        let refused = source
            .ingest(WriteItem::Trajectory(&batch))
            .await
            .unwrap_err();
        assert_eq!(refused.kind, BackendErrorKind::Unsupported);
        assert_eq!(
            &*source.ingest(note_item(&build_steps())).await.unwrap(),
            "kept-1"
        );
        assert!(source.source.appended.lock().unwrap().is_empty());
        assert_eq!(*source.source.kept.lock().unwrap(), [build_steps()]);
    }

    #[tokio::test]
    #[should_panic(expected = "lists back with its key")]
    async fn the_conformance_check_fails_an_upserted_note_that_lists_back_with_no_key() {
        let source = mounted(Notes::default().taking_notes());

        let newer = NoteCopy {
            text: "# Build\n".into(),
            ..build_steps()
        };
        crate::testing::assert_an_upserted_note_lists_back_with_its_key(
            &source,
            &build_steps(),
            &newer,
        )
        .await;
    }

    #[test]
    fn a_source_has_tools_only_while_it_offers_invoke() {
        let names = |source: Mounted<Notes>| -> Vec<String> {
            source
                .tools()
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        };
        assert_eq!(names(mounted(Notes::default())), ["t"]);
        let withheld = mounted(Notes {
            withheld: Some(Capability::Invoke),
            ..Notes::default()
        });
        assert!(
            names(withheld).is_empty(),
            "a source that cannot call its tools does not list them"
        );
    }

    /// A note whose body template reads a field that a note does not have.
    #[derive(Serialize)]
    struct Lacking(Note);

    static LACKING: Templates = Templates::new("{{ no_such_field }}", Templates::PREVIEW_FROM_BODY);

    impl FileProjection for Lacking {
        fn templates(&self) -> &'static Templates {
            &LACKING
        }

        fn id(&self) -> &str {
            self.0.id()
        }

        fn file_name(&self) -> Result<FileName> {
            self.0.file_name()
        }
    }

    /// A kind that declares only `list`, and lists a record that cannot render.
    struct ListsOnly;

    impl Source for ListsOnly {
        type Config = ();
        const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().list();

        async fn init(_config: (), _clients: &SharedClients) -> Result<Self> {
            Ok(ListsOnly)
        }
    }

    impl Lists for ListsOnly {
        async fn list(&self, _request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
            Ok(Page::last(vec![Lacking(release_notes())]).boxed())
        }
    }

    #[tokio::test]
    async fn a_kind_offers_only_what_it_declares() {
        let source = Mounted::new(ListsOnly, Intervals::default(), &[]);
        assert!(source.can(Capability::List));
        for capability in [Capability::Get, Capability::Search] {
            assert!(!source.can(capability), "{capability}");
        }
        let refused = source.search(&search_all()).await.unwrap_err();
        assert_eq!(refused.kind, BackendErrorKind::Unsupported);
    }

    #[tokio::test]
    async fn a_kind_starts_from_its_config_and_only_a_config_that_writes_back_ingests() {
        let clients = SharedClients::default();
        let intervals = Intervals {
            refresh: Some(Duration::from_secs(23)),
            expiry: Some(Duration::from_secs(29)),
        };

        let reader = Mounted::<Notes>::init((None, false), &clients, intervals)
            .await
            .unwrap();
        assert!(!reader.can(Capability::Ingest));
        assert_eq!(reader.intervals(), intervals);

        let writer = Mounted::<Notes>::init(
            (Some("alice".into()), false),
            &clients,
            Intervals::default(),
        )
        .await
        .unwrap();
        assert!(writer.can(Capability::Ingest));

        let cannot_ingest = Mounted::<ListsOnly>::init((), &clients, Intervals::default())
            .await
            .unwrap();
        assert!(!cannot_ingest.can(Capability::Ingest));
    }

    #[test]
    fn a_writer_groups_as_its_kind_says_and_a_kind_that_says_nothing_gets_the_default() {
        assert_eq!(mounted(Notes::default()).grouping().min_records, 1);
        assert_eq!(
            Mounted::new(ListsOnly, Intervals::default(), &[]).grouping(),
            Grouping::default()
        );
    }

    #[tokio::test]
    async fn a_template_that_reads_a_field_the_record_lacks_fails_and_names_the_template() {
        let error = Mounted::new(ListsOnly, Intervals::default(), &[])
            .list(&ListRequest::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::Malformed);
        let code = error.code.unwrap_or_default();
        assert!(code.contains("template `body`"), "{code}");
    }

    #[test]
    fn a_template_with_a_syntax_error_fails_each_render_and_names_the_template() {
        #[derive(Serialize)]
        struct Unparsed(Note);
        static UNPARSED: Templates = Templates::new("{{ title", Templates::PREVIEW_FROM_BODY);
        impl FileProjection for Unparsed {
            fn templates(&self) -> &'static Templates {
                &UNPARSED
            }
            fn id(&self) -> &str {
                self.0.id()
            }
            fn file_name(&self) -> Result<FileName> {
                self.0.file_name()
            }
        }
        for _ in 0..2 {
            let error = render::entry(&Unparsed(release_notes()), crate::testing::fetched_at())
                .unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::Malformed);
            let code = error.code.unwrap_or_default();
            assert!(code.contains("template `body`"), "{code}");
            assert!(code.contains("syntax error"), "{code}");
        }
    }

    /// A reply to a note: a second type of record, with its own templates.
    #[derive(Serialize)]
    struct Reply {
        key: String,
        to: String,
        text: String,
    }

    static REPLY: Templates = Templates::new("{{ text }}\n(a reply to {{ to }})\n", "reply");

    impl FileProjection for Reply {
        fn templates(&self) -> &'static Templates {
            &REPLY
        }

        fn id(&self) -> &str {
            &self.key
        }

        fn file_name(&self) -> Result<FileName> {
            dated_name(None, &self.text)
        }
    }

    /// A kind that lists a note and a reply to it.
    struct Thread;

    impl Source for Thread {
        type Config = ();
        const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().list();

        async fn init(_config: (), _clients: &SharedClients) -> Result<Self> {
            Ok(Thread)
        }
    }

    impl Lists for Thread {
        async fn list(&self, _request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>> {
            let reply = Reply {
                key: "reply-1".into(),
                to: "note-release-1".into(),
                text: "Thanks!".into(),
            };
            Ok(Page::last(vec![Box::new(release_notes()), Box::new(reply)]))
        }
    }

    #[tokio::test]
    async fn a_listed_found_or_fetched_record_shows_the_time_of_the_clock() {
        let source = mounted(Notes::with(vec![release_notes()]));
        let listed = source.list(&ListRequest::new()).await.unwrap().items;
        let found = source.search(&search_all()).await.unwrap();
        let fetched = source.get(&"note-release-1".into()).await.unwrap();
        for content in [
            listed[0].content.as_ref().unwrap(),
            found[0].item.content.as_ref().unwrap(),
            &fetched,
        ] {
            let body = String::from_utf8(content.bytes.to_vec()).unwrap();
            assert!(body.ends_with("\nfetched 2026-10-14T09:30:00Z\n"), "{body}");
        }
    }

    #[tokio::test]
    async fn the_default_clock_is_the_wall_clock() {
        let source = Mounted::new(
            Notes::with(vec![release_notes()]),
            Intervals::default(),
            &[],
        );
        let second = |at: SystemTime| Timestamp(at).utc().unwrap().replace_nanosecond(0).unwrap();
        let before = second(SystemTime::now());
        let listed = source.list(&ListRequest::new()).await.unwrap().items;
        let after = second(SystemTime::now());
        let body = String::from_utf8(listed[0].content.as_ref().unwrap().bytes.to_vec()).unwrap();
        let (_, at) = body.trim_end().rsplit_once("fetched ").unwrap();
        let at = time::OffsetDateTime::parse(at, &time::format_description::well_known::Rfc3339)
            .unwrap();
        assert!(
            before <= at && at <= after,
            "{at} is not in {before}..{after}"
        );
    }

    #[tokio::test]
    async fn one_source_lists_records_of_two_types_each_with_its_own_templates() {
        let page = Mounted::new(Thread, Intervals::default(), &[])
            .with_clock(fixed_clock)
            .list(&ListRequest::new())
            .await
            .unwrap();
        let bodies: Vec<String> = page
            .items
            .iter()
            .map(|entry| String::from_utf8(entry.content.as_ref().unwrap().bytes.to_vec()).unwrap())
            .collect();
        assert_eq!(
            bodies,
            [
                "Release Notes!\n\nRust 1.98 shipped.\nfiled 2026-10-14 as note-release-1\n\
                 fetched 2026-10-14T09:30:00Z\n",
                "Thanks!\n(a reply to note-release-1)\n",
            ]
        );
        assert_eq!(page.items[1].preview.as_deref(), Some("reply"));
    }
}
