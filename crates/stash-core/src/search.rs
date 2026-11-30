//! Search: a source finds records, and the projection writes them before the
//! agent sees their paths.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::SystemTime;

use stash_backend::{
    BackendErrorKind, Scored, SearchRequest, SessionId, WriteBack, is_session_note,
};
use stash_path::{StashFilePath, StashScope};
use tokio::sync::Mutex;

use crate::disk::MountDir;
use crate::index::{Change, Index, Key, Placed, Words};
use crate::sources::{self, SourceSpec, route};
use crate::write::{STOPPED, forget_removed, now, write};

/// The hits of a search, and the size of what the source returned.
#[derive(Debug)]
pub struct Searched {
    pub hits: Vec<SearchResult>,
    /// The bytes of the records that the source returned with their content,
    /// also of those that the mount did not place.
    pub retrieved_bytes: u64,
}

/// Why a search failed: the kind, which the metrics read, and the words for a
/// person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchError {
    pub kind: BackendErrorKind,
    pub message: String,
}

impl SearchError {
    fn new(kind: BackendErrorKind, message: impl std::fmt::Display) -> Self {
        SearchError {
            kind,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SearchError {}

/// Search one scope of the mount. The hits are on disk when this returns.
/// `own_session` is the ID of the local store and the session of the agent
/// that searches: the search leaves out the notes of that session, which the
/// agent already has, and they take no place in `limit`.
///
/// A scope that no source holds is `Validation`, a failure of the source has its
/// own kind, and a mount that stopped or a write that failed is `Other`.
pub async fn search(
    sources: &[SourceSpec],
    files: &Mutex<Option<Index>>,
    dir: &MountDir,
    query: &str,
    scope: &StashScope,
    limit: NonZeroUsize,
    own_session: Option<(&str, &SessionId)>,
) -> Result<Searched, SearchError> {
    let Some((source, spec, routed)) = route(sources, scope)
        .and_then(|(source, routed)| Some((source, sources.get(source)?, routed)))
    else {
        return Err(SearchError::new(
            BackendErrorKind::Validation,
            format!("no source holds {scope:?}"),
        ));
    };
    let own_notes = match own_session {
        // shortcut: the index does not know a note that someone deleted
        // before the mount started, so the search leaves out its copy but asks
        // for no hit in its place, and can give fewer than `limit` hits.
        Some((store, session)) if spec.source.writes(WriteBack::Notes) => (files.lock().await)
            .as_ref()
            .map_or(0, |index| index.session_notes(store, session)),
        _ => 0,
    };
    let request = SearchRequest::new(query, routed, limit.saturating_add(own_notes));
    let found = sources::search(spec, &request)
        .await
        // `sources::search` logged the whole error.
        .map_err(|error| SearchError::new(error.kind, error.clipped()))?;
    let retrieved_bytes = found
        .iter()
        .filter_map(|hit| hit.item.content.as_ref())
        .map(|content| content.bytes.len() as u64)
        .sum();
    let root = &spec.root;
    let now = now();
    let wall = SystemTime::now();
    let mut files = files.lock().await;
    let Some(index) = files.as_mut() else {
        return Err(SearchError::new(BackendErrorKind::Other, STOPPED));
    };
    let mut change = Change::default();
    let keys = found.iter().map(|hit| Key {
        source,
        id: hit.item.id.clone(),
    });
    forget_removed(index, &mut change, &dir.root, keys).await;
    let words = query_words(query);
    let is_own = |key: Option<&str>| match (own_session, key) {
        (Some((store, session)), Some(key)) => is_session_note(key, store, session),
        _ => false,
    };
    let mut hits: Vec<SearchResult> = found
        .into_iter()
        .filter(|hit| !is_own(hit.item.key.as_deref()))
        .take(limit.get())
        .filter_map(|Scored { item: entry, score }| {
            let preview = entry.preview.clone().unwrap_or_default();
            let id = entry.id.clone();
            match index.insert(&mut change, source, entry, now, wall) {
                Placed::At(path) => {
                    index.add_words(&mut change, &path, &words);
                    Some(SearchResult {
                        path,
                        preview,
                        score,
                    })
                }
                Placed::Note(path) => Some(SearchResult {
                    path,
                    preview,
                    score,
                }),
                placed => {
                    tracing::warn!("search hit {id:?} in {root} not placed: {placed:?}");
                    None
                }
            }
        })
        .collect();
    write(index, dir, change)
        .await
        .inspect_err(|error| {
            tracing::warn!("{root}: the hits of a search were not written: {error}")
        })
        .map_err(|error| SearchError::new(BackendErrorKind::Other, error))?;
    // A hit whose path holds what someone else made is not on disk. The file
    // of a note is not a file of the index, so a hit that names it stays.
    hits.retain(|hit| index.holds(&hit.path) || index.is_note(&hit.path));
    Ok(Searched {
        hits,
        retrieved_bytes,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct SearchResult {
    /// Where the hit landed, mount included. A hit on a copy of a note of the
    /// mount names the note.
    pub path: StashFilePath,
    /// The preview that the record's templates make, so a caller can triage
    /// hits without reading each one. Empty when the content was unavailable.
    pub preview: String,
    /// The source's relevance score, when the source reports one.
    pub score: Option<f64>,
}

/// The keywords of `query`, shared by each file that one search places,
/// without the words of [`QUERY_FILLER`].
pub(crate) fn query_words(query: &str) -> Words {
    stash_backend::keywords(query)
        .into_iter()
        .filter(|word| !QUERY_FILLER.contains(&word.as_str()))
        .map(Arc::<str>::from)
        .collect()
}

/// Words that the questions of a hydration plan share, such as "What … has the
/// user mentioned?", and that say nothing about a file.
const QUERY_FILLER: [&str; 4] = ["user", "users", "mentioned", "described"];
