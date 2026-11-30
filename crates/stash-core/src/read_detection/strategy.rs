//! Each strategy is a `<name>_strategy` module beside this one.

use std::path::PathBuf;

use stash_backend::ToolUse;

pub trait DetectionStrategy: Send + Sync {
    fn name(&self) -> &'static str;
    fn find(&self, used: &ToolUse) -> Found;
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub paths: Vec<PathBuf>,
    /// Absolute folders, each with a glob pattern of the paths below it that
    /// the call read.
    pub globs: Vec<(PathBuf, String)>,
    /// The paths explain the whole call, so the later strategies do not run.
    pub complete: bool,
}
