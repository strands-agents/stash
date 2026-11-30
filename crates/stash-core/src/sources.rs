//! Where a mount's records come from: each [`SourceSpec`] at its own root,
//! such as `agentcore-memory/team`. A source's index is its place in the
//! config.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Instant;

use stash_backend::{
    AnySource, BackendEntry, BackendError, BackendFilePath, CallFolder, Capability, Content,
    Cursor, HydrationPlan, ListRequest, Scored, SearchRequest,
};
use stash_path::{BackendScope, MountRoot, StashScope};

use crate::index::Key;

/// The index of the source whose root holds `scope`, and the scope inside
/// that source. `None` when no source holds it, or for the whole mount.
pub fn route(sources: &[SourceSpec], scope: &StashScope) -> Option<(usize, BackendScope)> {
    let (path, recursive) = match scope {
        StashScope::All => return None,
        StashScope::Exact(path) => (path, false),
        StashScope::Subtree(path) => (path, true),
    };
    let (source, relative) = sources.iter().enumerate().find_map(|(index, source)| {
        source
            .root
            .strip_dir(path)
            .map(|relative| (index, relative))
    })?;
    let scope = if relative.is_root() {
        BackendScope::All
    } else if recursive {
        BackendScope::Subtree(relative)
    } else {
        BackendScope::Exact(relative)
    };
    Some((source, scope))
}

/// Each search of a mount calls its source here, and each call logs one line.
/// A call that answers logs at `INFO` with the bytes of its hits: the sum of
/// the content lengths that the source returned. A call that fails logs its
/// whole error at `WARN`. No record content goes into the log. A source that
/// cannot search is not asked, and the result is `Unsupported`.
pub(crate) async fn search(
    spec: &SourceSpec,
    request: &SearchRequest,
) -> stash_backend::Result<Vec<Scored<BackendEntry>>> {
    if !spec.source.can(Capability::Search) {
        return Err(BackendError::unsupported());
    }
    let started = Instant::now();
    let searched = spec.source.search(request).await;
    let (root, scope, top_k) = (&spec.root, &request.scope, request.limit);
    let ms = started.elapsed().as_millis();
    match &searched {
        Ok(hits) => {
            let bytes: usize = hits
                .iter()
                .filter_map(|hit| hit.item.content.as_ref())
                .map(Content::len)
                .sum();
            let count = hits.len();
            tracing::info!(
                "{root}: search {scope} (top_k {top_k}): {count} hit(s), {bytes} bytes in {ms} ms"
            );
        }
        Err(error) => {
            tracing::warn!("{root}: search {scope} (top_k {top_k}) failed in {ms} ms: {error}");
        }
    }
    searched
}

/// The bytes that the source of `key` has for it now. A failure is logged
/// here, and its kind is the caller's to act on.
pub(crate) async fn refetch(sources: &[SourceSpec], key: &Key) -> stash_backend::Result<Arc<[u8]>> {
    let spec = sources
        .get(key.source)
        .ok_or_else(BackendError::not_found)?;
    let fetched = spec.source.get(&key.id).await;
    if let Err(error) = &fetched {
        tracing::warn!("{}: could not refetch {:?}: {error}", spec.root, key.id);
    }
    fetched.map(|content| content.bytes)
}

/// One source: its root in the mount, and what to load from it at start.
pub struct SourceSpec {
    pub root: MountRoot,
    pub source: Arc<dyn AnySource>,
    pub hydration_plan: HydrationPlan,
}

impl SourceSpec {
    pub fn new(root: MountRoot, source: Arc<dyn AnySource>, hydration_plan: HydrationPlan) -> Self {
        SourceSpec {
            root,
            source,
            hydration_plan,
        }
    }
}

/// List one namespace to the end of pagination or to the target's limit,
/// which counts the records of every page.
pub(crate) async fn list_all_pages(
    source: &dyn AnySource,
    target: &ListRequest,
) -> stash_backend::Result<Vec<BackendEntry>> {
    let mut entries = Vec::new();
    let cap = target.limit;
    let mut req = target.clone();
    let mut seen: HashSet<Cursor> = HashSet::new();
    loop {
        // Each page asks only for what the cap still allows.
        if let Some(cap) = cap {
            let Some(remaining) = NonZeroUsize::new(cap.get().saturating_sub(entries.len())) else {
                // Unreachable: the check after each page returns at the cap.
                entries.truncate(cap.get());
                return Ok(entries);
            };
            req = req.with_limit(remaining);
        }

        let page = source.list(&req).await?;
        entries.extend(page.items);
        // A backend can return more than it was asked for.
        if let Some(cap) = cap
            && entries.len() >= cap.get()
        {
            entries.truncate(cap.get());
            return Ok(entries);
        }
        match page.next {
            Some(cursor) => {
                if !seen.insert(cursor.clone()) {
                    return Err(BackendError::malformed(
                        "list returned a cursor it had already issued",
                    ));
                }
                req = req.resume_at(cursor);
            }
            None => return Ok(entries),
        }
    }
}

/// Fetch the content of each listed entry that came without it. An entry
/// whose source cannot fetch it, or whose fetch fails, is skipped.
pub(crate) async fn with_content(
    source: &dyn AnySource,
    root: &MountRoot,
    entries: Vec<BackendEntry>,
) -> Vec<BackendEntry> {
    let mut complete = Vec::with_capacity(entries.len());
    for mut entry in entries {
        if entry.content.is_none() {
            if !source.can(Capability::Get) {
                tracing::warn!(
                    "skipping {:?} in {root}: it was listed with no content",
                    entry.id
                );
                continue;
            }
            match source.get(&entry.id).await {
                Ok(content) => entry.content = Some(content),
                Err(error) => {
                    tracing::warn!(
                        "skipping {:?} in {root}: could not fetch it: {error}",
                        entry.id
                    );
                    continue;
                }
            }
        }
        complete.push(entry);
    }
    complete
}

/// Refuse sources whose roots repeat or nest, also when only the case of
/// ASCII letters tells them apart, and a plan that needs a capability that
/// its source does not have.
pub(crate) fn check(sources: &[SourceSpec]) -> Result<(), String> {
    let mut roots = HashSet::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        let root = &source.root;
        if !roots.insert(root) {
            return Err(format!("duplicate mount root {root}"));
        }
        if let Some(existing) = sources
            .iter()
            .take(index)
            .find(|existing| nest_ignoring_case(root, &existing.root))
        {
            let existing = &existing.root;
            return Err(
                if root.starts_with(existing) || existing.starts_with(root) {
                    format!("overlapping mount roots {existing} and {root}")
                } else {
                    format!(
                        "mount roots {existing} and {root} overlap on a file system that \
                         ignores case; give one of the sources another name"
                    )
                },
            );
        }
        let plan = &source.hydration_plan;
        let used = [
            (Capability::List, !plan.listings().is_empty()),
            (Capability::Search, !plan.searches().is_empty()),
            (Capability::Invoke, !plan.invokes().is_empty()),
        ];
        if let Some((capability, _)) = used
            .into_iter()
            .find(|&(capability, used)| used && !source.source.can(capability))
        {
            return Err(format!(
                "the hydration plan of {root} uses `{capability}`, which the source cannot do"
            ));
        }
    }
    Ok(())
}

/// Whether one of `a` and `b` holds the other when the case of ASCII letters
/// is ignored, as a file system that ignores case, such as the default on
/// macOS, does.
fn nest_ignoring_case(a: &MountRoot, b: &MountRoot) -> bool {
    a.names()
        .iter()
        .zip(b.names())
        .all(|(a, b)| a.as_str().eq_ignore_ascii_case(b.as_str()))
}

/// The files of a tool call's folder, with paths relative to the source at
/// `root`. A file whose path does not parse is skipped with a warning.
pub(crate) fn folder_files(
    root: &MountRoot,
    folder: &CallFolder,
) -> Vec<(BackendFilePath, Arc<[u8]>)> {
    folder
        .files
        .iter()
        .filter_map(|file| match BackendFilePath::parse(&file.path) {
            Ok(path) => Some((path, Arc::from(file.bytes.as_slice()))),
            Err(_) => {
                tracing::warn!("{root}: not placing {:?}: not a file path", file.path);
                None
            }
        })
        .collect()
}
