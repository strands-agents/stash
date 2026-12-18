#![forbid(unsafe_code)]

//! The projection shows a mount's sources as files that an agent can read.
//! The sources keep the records. The projection holds a bounded, refreshed
//! copy. This crate keeps no state: the caller owns the [`Index`] of each
//! mount, and passes it to each function.
//!
//! - `sources`: where the records come from.
//! - `index`: every file of a mount. It does no IO.
//! - `disk`: the mount directory, and the manifest of the paths that the
//!   mount made in it.
//! - `hydrate`: what a mount loads at start.
//! - `search`: a search, whose hits are written before it returns.
//! - `write`: each later write, and the refresh of expired records.
//! - `read_detection`: which files of the mount each tool call of the agent
//!   read.
//! - `paths`: `canonical`, for a path that need not exist yet.

mod disk;
mod hydrate;
mod index;
pub mod paths;
mod read_detection;
mod search;
mod sources;
mod write;

pub use disk::{Counts, MountDir, claim, files_under, remove, remove_roots};
pub use hydrate::{HydrationIssue, hydrate};
pub use index::{
    Change, Compacted, FileCount, Index, Limits, RecentFile, Restored, SourceRead, SourceStats,
    Stats, Words,
};
pub use read_detection::{
    DetectionStrategy, FileRead, Found, ReadDetector, Targets, ToolInputStrategy,
};
pub use search::{SearchError, SearchResult, Searched, search};
pub use sources::{SourceSpec, route};
pub use write::{
    CallOutcome, CallWritten, compact, now, prune, put_virtual, refresh, write, write_call_result,
};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests;
