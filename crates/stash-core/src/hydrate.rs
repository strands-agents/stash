//! Hydration: what a mount loads at start. [`hydrate`] runs the steps of each
//! source's plan, then places what they got in a new index with no IO, so the
//! daemon can cancel it at each fetch.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use stash_backend::{
    BackendEntry, BackendError, BackendFilePath, BackendId, CallFailure, RecordLifecycle, Step,
};
use stash_path::{MountRoot, StashFilePath};

use crate::index::{Change, Index, Key, Limits, Placed, Restored, Words, expiry_interval, merged};
use crate::search::query_words;
use crate::sources::{self, SourceSpec, check, list_all_pages, with_content};
use crate::write::now;

/// What the steps of one source got.
#[derive(Default)]
struct Fetched {
    records: Vec<BackendEntry>,
    /// The keywords of the hydration searches that found each record, the
    /// later step first.
    words: HashMap<BackendId, Words>,
    /// The records that a search found, in the order of the last step that
    /// found each one.
    searched: Vec<BackendId>,
    /// The files of the tool calls.
    files: Vec<(BackendFilePath, Arc<[u8]>)>,
}

/// A step of a plan that failed.
#[derive(Debug)]
pub struct HydrationIssue {
    pub mount: MountRoot,
    pub step: Step,
    pub error: BackendError,
}

/// Check `sources`, run the steps of each one's plan, and place what they got
/// with the virtual `files` in a new index that holds the `restored` files of
/// the last run first. `notes` gives the file of each note of the mount by the
/// key of its copy, so that no copy is placed. Returns the index, the change that writes it, and each step that
/// failed. The `SessionStart` digest names what failed.
pub async fn hydrate(
    sources: &[SourceSpec],
    files: Vec<(StashFilePath, Vec<u8>)>,
    notes: Vec<(Arc<str>, StashFilePath)>,
    limits: Limits,
    restored: Restored,
) -> Result<(Index, Change, Vec<HydrationIssue>), String> {
    check(sources)?;
    let mut issues = Vec::new();
    let mut fetched = Vec::with_capacity(sources.len());
    let wall = SystemTime::now();
    for spec in sources {
        // A source whose records the last run kept starts from them, with no
        // fetch. Only a source with a refresh interval fetches them again.
        let kept = restored.records_under(&spec.root, expiry_interval(spec, limits), wall);
        fetched.push(if kept > 0 {
            Fetched::default()
        } else {
            fetch(spec, &mut issues).await
        });
    }
    let (index, change) = place(sources, fetched, files, notes, limits, restored)?;
    Ok((index, change, issues))
}

/// Run each step of the plan of `spec`, in plan order. A step that fails is
/// pushed to `issues`, and the rest go on: a partial tree is better than an
/// empty one.
async fn fetch(spec: &SourceSpec, issues: &mut Vec<HydrationIssue>) -> Fetched {
    let mut got = Fetched::default();
    for step in &spec.hydration_plan.steps {
        let done = match step {
            Step::List(request) => list_all_pages(spec.source.as_ref(), request)
                .await
                .map(|found| got.records.extend(found)),
            // A hit with no content is skipped: only a listing fetches the
            // content that it left out.
            Step::Search(request) => sources::search(spec, request).await.map(|hits| {
                let words = query_words(&request.query);
                for entry in hits.into_iter().map(|hit| hit.item) {
                    if entry.content.is_some() {
                        let held = got.words.entry(entry.id.clone()).or_default();
                        *held = merged(&words, held);
                        got.searched.retain(|id| *id != entry.id);
                        got.searched.push(entry.id.clone());
                        got.records.push(entry);
                    }
                }
            }),
            Step::Invoke { tool, input } => invoke(spec, tool, input, &mut got).await,
        };
        if let Err(error) = done {
            // sources::search logs a failed search; log the other steps here.
            // The daemon log keeps the whole error as plain text.
            if !matches!(step, Step::Search(_)) {
                tracing::warn!("{}: hydration {step} failed: {error}", spec.root);
            }
            issues.push(HydrationIssue {
                mount: spec.root.clone(),
                step: step.clone(),
                error,
            });
        }
    }
    // Overlapping scopes, and a search in a listed scope, return a record
    // again. Keep the first, so that its content is fetched once.
    let mut seen = HashSet::new();
    got.records.retain(|entry| seen.insert(entry.id.clone()));
    got.records = with_content(spec.source.as_ref(), &spec.root, got.records).await;
    got
}

/// Call `tool`, and add the files of its result to `got`, also when the
/// result is an error: the records of a laid-out answer as records, and each
/// other file as a tool file. A tool that the source does not list as
/// read-only is not called, because a plan runs at each start.
async fn invoke(
    spec: &SourceSpec,
    tool: &str,
    input: &serde_json::Value,
    got: &mut Fetched,
) -> Result<(), BackendError> {
    if !spec
        .source
        .tools()
        .iter()
        .any(|entry| entry.name == tool && entry.read_only)
    {
        return Err(BackendError::validation().with_code(format!(
            "{tool} is not a read-only tool of this source, so a hydration plan does not call it"
        )));
    }
    let folder = spec.source.invoke(tool, input, SystemTime::now()).await?;
    // The issue holds the summary, which the digest shows; the log keeps the
    // whole error.
    if let Some(CallFailure::Unanswered(error)) = &folder.failure {
        tracing::warn!("{}: tool {tool} got no answer: {error}", spec.root);
    }
    let failed = folder.is_error().then(|| folder.summary.clone());
    for record in folder.records {
        match record.lifecycle {
            RecordLifecycle::Refreshed => got.records.push(record.entry),
            RecordLifecycle::Snapshot => {
                if let Some(content) = record.entry.content {
                    got.files.push((record.entry.path, content.bytes));
                }
            }
        }
    }
    match failed {
        Some(summary) => Err(BackendError::other().with_code(summary)),
        None => Ok(()),
    }
}

/// Place what [`fetch`] got, `files`, and `notes` in a new index: first the
/// `restored` files, so that each one keeps its path and is not written again,
/// then the records and the tool files of each source. Each source's root and
/// planned directories stay even when they are empty.
fn place(
    sources: &[SourceSpec],
    fetched: Vec<Fetched>,
    files: Vec<(StashFilePath, Vec<u8>)>,
    notes: Vec<(Arc<str>, StashFilePath)>,
    limits: Limits,
    restored: Restored,
) -> Result<(Index, Change), String> {
    let wall = SystemTime::now();
    let mut index = Index::new(sources, limits);
    for (key, path) in notes {
        index.add_note(key, path);
    }
    let mut change = Change::default();
    let now = now();
    index.restore(&mut change, restored, now, wall);
    for spec in sources {
        index.preserve(&mut change, spec.root.path().clone());
        for dir in &spec.hydration_plan.directories {
            index.preserve(&mut change, spec.root.join_dir(dir));
        }
    }
    for ((source, mut got), spec) in fetched.into_iter().enumerate().zip(sources) {
        // The oldest record takes a path that two records want, so the tree
        // does not depend on the order of the steps.
        got.records.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        for entry in got.records {
            let (id, path) = (entry.id.clone(), entry.path.clone());
            let placed = index.insert(&mut change, source, entry, now, wall);
            if let (Placed::At(at), Some(words)) = (&placed, got.words.get(&id)) {
                index.add_words(&mut change, at, words);
            }
            if !matches!(placed, Placed::At(_) | Placed::Note(_)) {
                tracing::warn!(
                    "skipping {id:?} in {:?}: backend path {path}: {placed:?}",
                    spec.root
                );
            }
        }
        // A record that a later search step found counts as used later, so the
        // digest names the words of a source's own queries before the words of
        // the default ones, which run first.
        for id in got.searched {
            let key = Key { source, id };
            if let Some(path) = index.path_of(&key).cloned() {
                index.set_used(&path);
            }
        }
        for (path, bytes) in got.files {
            let placed = index.insert_snapshot(&mut change, source, &path, bytes, now, wall);
            if !matches!(placed, Placed::At(_)) {
                tracing::warn!("skipping tool file {path:?} of {:?}: {placed:?}", spec.root);
            }
        }
    }
    for (path, bytes) in files {
        if !index.put_virtual(&mut change, &path, bytes.into(), wall) {
            return Err(format!("could not install file {path}: the path is taken"));
        }
    }
    Ok((index, change))
}
