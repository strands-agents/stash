use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::error::Result;
use crate::events::{NoteCopy, TrajectoryBatch};
use crate::file_projection::FileProjection;
use crate::source::Source;
use crate::tool_result::{Invocation, InvokeResult};
use crate::tools::ToolDescriptor;
use crate::types::{BackendId, ListRequest, Page, Scored, SearchRequest};

/// One thing that a source can do.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Capability {
    List,
    Get,
    Search,
    /// Write back what the config of the source turns on ([`WriteBack`]).
    /// Only a source whose config writes something back has it.
    Ingest,
    /// Call one of the source's tools, and get its result as files.
    Invoke,
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Capability::List => "list",
            Capability::Get => "get",
            Capability::Search => "search",
            Capability::Ingest => "ingest",
            Capability::Invoke => "invoke",
        })
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` declares `list` in `CAPABILITIES`, but it does not implement `Lists`",
    label = "add `impl Lists for {Self}`",
    note = "`Lists` has one method: `async fn list(&self, request: &ListRequest) -> Result<Page<Box<dyn FileProjection>>>`",
    note = "if this kind cannot list, remove `.list()` from `CAPABILITIES`"
)]
pub trait Lists: Source {
    /// One page. Only `next: None` ends the listing.
    fn list(
        &self,
        request: &ListRequest,
    ) -> impl Future<Output = Result<Page<Box<dyn FileProjection>>>> + Send;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` declares `get` in `CAPABILITIES`, but it does not implement `Gets`",
    label = "add `impl Gets for {Self}`",
    note = "`Gets` has one method: `async fn get(&self, id: &BackendId) -> Result<Box<dyn FileProjection>>`",
    note = "if this kind cannot get, remove `.get()` from `CAPABILITIES`"
)]
pub trait Gets: Source {
    /// The whole record. An absent one is `NotFound`.
    fn get(&self, id: &BackendId) -> impl Future<Output = Result<Box<dyn FileProjection>>> + Send;
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` declares `search` in `CAPABILITIES`, but it does not implement `Searches`",
    label = "add `impl Searches for {Self}`",
    note = "`Searches` has one method: `async fn search(&self, request: &SearchRequest) -> Result<Vec<Scored<Box<dyn FileProjection>>>>`",
    note = "if this kind cannot search, remove `.search()` from `CAPABILITIES`"
)]
pub trait Searches: Source {
    /// The results, best first. A kind that cannot apply the request's scope or
    /// filters returns `Unsupported`.
    fn search(
        &self,
        request: &SearchRequest,
    ) -> impl Future<Output = Result<Vec<Scored<Box<dyn FileProjection>>>>> + Send;
}

/// What Stash writes back to a source. The config of the source turns each
/// one on: `write.trajectory` and `write.notes`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum WriteBack {
    Trajectory,
    Notes,
}

impl WriteBack {
    pub const ALL: [WriteBack; 2] = [WriteBack::Trajectory, WriteBack::Notes];
}

/// One thing to write back.
#[derive(Clone, Copy, Debug)]
pub enum WriteItem<'a> {
    /// Turns of the trajectory of a session. The source adds them.
    Trajectory(&'a TrajectoryBatch),
    /// A copy of a note. With `record`, the source updates that record, or
    /// returns `NotFound` when it is gone. With no `record`, it creates one.
    Note {
        note: &'a NoteCopy,
        record: Option<&'a BackendId>,
    },
}

impl WriteItem<'_> {
    pub fn write_back(&self) -> WriteBack {
        match self {
            WriteItem::Trajectory(_) => WriteBack::Trajectory,
            WriteItem::Note { .. } => WriteBack::Notes,
        }
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` declares `ingest` in `CAPABILITIES`, but it does not implement `Ingests`",
    label = "add `impl Ingests for {Self}`",
    note = "`Ingests` has two methods: `fn destination(config: &Self::Config, what: WriteBack) -> Option<Vec<String>>`, and `async fn ingest(&self, item: WriteItem<'_>) -> Result<BackendId>`",
    note = "if this kind cannot write back, remove `.ingest()` from `CAPABILITIES`"
)]
pub trait Ingests: Source {
    /// Where a source with `config` writes `what`: each value of `config`
    /// that chooses the store, or the process that writes to it, and the
    /// place in the store, for example a memory ARN and an actor. Two configs
    /// with one destination write `what` to one place. `None` when the source
    /// does not write `what` back. Two sources of one kind can differ. The
    /// registry asks before the source starts, and `Mounted` keeps the answer.
    fn destination(config: &Self::Config, what: WriteBack) -> Option<Vec<String>>;

    /// Write `item`, and return the ID of its event or its record. Called only
    /// for what [`destination`](Self::destination) names. A retry sends the same item
    /// again, so send the `token_for` of the item and of where this source
    /// writes it: the store keeps one copy, and another source that writes to
    /// the same store keeps its own.
    fn ingest(&self, item: WriteItem<'_>) -> impl Future<Output = Result<BackendId>> + Send;

    /// How a writer groups the turns that it sends to this source.
    fn grouping(&self) -> Grouping {
        Grouping::default()
    }
}

/// How a writer groups the turn records of a session. The turn records from
/// its cursor wait until enough are queued, or until the newest is old enough;
/// then all of them go, cut into calls by size. An ingest record is always one
/// call, at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grouping {
    /// Turn records wait until this many are queued...
    pub min_records: usize,
    /// ...or until the newest one is this old.
    pub idle: Duration,
    /// One call holds at most this many turns...
    pub max_turns: usize,
    /// ...and this many bytes of text. One turn above it goes alone, in pieces.
    pub max_bytes: usize,
}

impl Default for Grouping {
    fn default() -> Self {
        Grouping {
            min_records: 3,
            idle: Duration::from_secs(30),
            max_turns: 50,
            max_bytes: 50 * 1024,
        }
    }
}

#[diagnostic::on_unimplemented(
    message = "`{Self}` declares `invoke` in `CAPABILITIES`, but it does not implement `Invokes`",
    label = "add `impl Invokes for {Self}`",
    note = "`Invokes` has two methods: `fn tools(&self) -> Vec<ToolDescriptor>` and `async fn invoke(&self, call: &Invocation<'_>) -> Result<InvokeResult>`",
    note = "if this kind cannot call tools, remove `.invoke()` from `CAPABILITIES`"
)]
pub trait Invokes: Source {
    /// The tools that `invoke` takes, as the source found them at its start,
    /// each named as `invoke` takes it. `Mounted` names their `_tools` files
    /// and makes their lines on the source page from this list. No list after
    /// the start, because the serving task would rewrite `_tools/` while an
    /// agent reads it.
    fn tools(&self) -> Vec<ToolDescriptor>;

    /// Calls `call.tool` once and returns its answer as records, which
    /// `Mounted` turns into files.
    ///
    /// - A kind with no layout of its own returns
    ///   [`project`](crate::project) of the answer.
    /// - An answer in which the tool says it failed is still `Ok`.
    /// - `Err` means no answer came; `Mounted` then writes a folder that says
    ///   why.
    ///
    /// `Mounted` only calls it for a tool listed by `tools`, and stops it
    /// after [`MAX_CALL_DURATION`].
    fn invoke(&self, call: &Invocation<'_>) -> impl Future<Output = Result<InvokeResult>> + Send;
}

/// The longest that one tool call takes, the wait for a session and its
/// handshake included. It is shorter than the wait of `stash tool call`, so the
/// CLI always gets the folder of a call that ran.
pub const MAX_CALL_DURATION: Duration = Duration::from_secs(300);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
type ListFn<S> = for<'a> fn(&'a S, &'a ListRequest) -> BoxFuture<'a, Page<Box<dyn FileProjection>>>;
type GetFn<S> = for<'a> fn(&'a S, &'a BackendId) -> BoxFuture<'a, Box<dyn FileProjection>>;
type SearchFn<S> =
    for<'a> fn(&'a S, &'a SearchRequest) -> BoxFuture<'a, Vec<Scored<Box<dyn FileProjection>>>>;
type IngestFn<S> = for<'a> fn(&'a S, WriteItem<'a>) -> BoxFuture<'a, BackendId>;
type DestinationFn<S> = fn(&<S as Source>::Config, WriteBack) -> Option<Vec<String>>;
type GroupingFn<S> = fn(&S) -> Grouping;
type ToolsFn<S> = fn(&S) -> Vec<ToolDescriptor>;
type InvokeFn<S> = for<'a> fn(&'a S, &'a Invocation<'a>) -> BoxFuture<'a, InvokeResult>;
type OffersFn<S> = fn(&S, Capability) -> bool;

/// What a kind can do: one function pointer for each capability trait that it
/// implements. Each builder call needs its trait, so `Mounted` can make the
/// call when it knows only `S: Source`.
pub struct CapabilitySet<S: Source> {
    pub(crate) list: Option<ListFn<S>>,
    pub(crate) get: Option<GetFn<S>>,
    pub(crate) search: Option<SearchFn<S>>,
    pub(crate) ingest: Option<IngestFn<S>>,
    /// Set with `ingest`.
    pub(crate) destination: Option<DestinationFn<S>>,
    /// Set with `ingest`.
    pub(crate) grouping: Option<GroupingFn<S>>,
    pub(crate) invoke: Option<InvokeFn<S>>,
    /// Set with `invoke`.
    pub(crate) tools: Option<ToolsFn<S>>,
    /// Which of the others the running source does; `None` is all of them.
    pub(crate) offers: Option<OffersFn<S>>,
}

impl<S: Source> Default for CapabilitySet<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: Source> CapabilitySet<S> {
    pub const fn new() -> Self {
        CapabilitySet {
            list: None,
            get: None,
            search: None,
            ingest: None,
            destination: None,
            grouping: None,
            invoke: None,
            tools: None,
            offers: None,
        }
    }

    pub const fn list(mut self) -> Self
    where
        S: Lists,
    {
        self.list = Some(|source, request| Box::pin(source.list(request)));
        self
    }

    pub const fn get(mut self) -> Self
    where
        S: Gets,
    {
        self.get = Some(|source, id| Box::pin(source.get(id)));
        self
    }

    pub const fn search(mut self) -> Self
    where
        S: Searches,
    {
        self.search = Some(|source, request| Box::pin(source.search(request)));
        self
    }

    pub const fn ingest(mut self) -> Self
    where
        S: Ingests,
    {
        self.ingest = Some(|source, item| Box::pin(source.ingest(item)));
        self.destination = Some(S::destination);
        self.grouping = Some(S::grouping);
        self
    }

    pub const fn invoke(mut self) -> Self
    where
        S: Invokes,
    {
        self.invoke = Some(|source, call| Box::pin(source.invoke(call)));
        self.tools = Some(S::tools);
        self
    }

    /// For a kind that learns only when it starts which of its capabilities
    /// it does, such as a plugin. `Mounted` asks once, when it wraps the source.
    pub const fn offered_by(mut self, offers: OffersFn<S>) -> Self {
        self.offers = Some(offers);
        self
    }

    /// Whether a source of this kind with `config` writes `what` back:
    /// `false` for a kind that does not declare `ingest`.
    pub fn writes(&self, config: &S::Config, what: WriteBack) -> bool {
        self.destination(config, what).is_some()
    }

    /// Where a source of this kind with `config` writes `what`
    /// ([`Ingests::destination`]): `None` for a kind that does not declare
    /// `ingest`.
    pub fn destination(&self, config: &S::Config, what: WriteBack) -> Option<Vec<String>> {
        self.destination
            .and_then(|destination| destination(config, what))
    }

    /// Each of [`WriteBack::ALL`] that a source with `config` writes back.
    pub fn write_backs(&self, config: &S::Config) -> Vec<WriteBack> {
        WriteBack::ALL
            .into_iter()
            .filter(|what| self.writes(config, *what))
            .collect()
    }

    /// Whether the set has `capability`. On `S::CAPABILITIES`, that is what the
    /// kind declares, before a config or a running source narrows it.
    pub fn has(&self, capability: Capability) -> bool {
        match capability {
            Capability::List => self.list.is_some(),
            Capability::Get => self.get.is_some(),
            Capability::Search => self.search.is_some(),
            Capability::Ingest => self.ingest.is_some(),
            Capability::Invoke => self.invoke.is_some(),
        }
    }

    /// Removes each capability for which `keep` is `false`.
    pub(crate) fn retain(&mut self, keep: impl Fn(Capability) -> bool) {
        if !keep(Capability::List) {
            self.list = None;
        }
        if !keep(Capability::Get) {
            self.get = None;
        }
        if !keep(Capability::Search) {
            self.search = None;
        }
        if !keep(Capability::Ingest) {
            self.ingest = None;
        }
        if !keep(Capability::Invoke) {
            self.invoke = None;
            self.tools = None;
        }
    }
}
