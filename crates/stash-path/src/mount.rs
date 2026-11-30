use std::fmt;

use crate::{
    BackendDirPath, BackendFilePath, FileName, PathError, PathSegment, StashDirPath, StashFilePath,
};

/// The complete, non-root directory at which one source is mounted, for
/// example `agentcore-memory/team`.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MountRoot(StashDirPath);

impl MountRoot {
    pub fn new(path: StashDirPath) -> Result<Self, PathError> {
        if path.is_root() {
            Err(PathError::EmptyMountRoot)
        } else {
            Ok(MountRoot(path))
        }
    }

    pub fn from_segment(segment: PathSegment) -> Self {
        MountRoot(StashDirPath::root().join(segment))
    }

    pub fn under(prefix: StashDirPath, id: PathSegment) -> Self {
        MountRoot(prefix.join(id))
    }

    pub fn path(&self) -> &StashDirPath {
        &self.0
    }

    pub fn names(&self) -> &[PathSegment] {
        self.0.names()
    }

    /// The directories above the root, and the root's own final segment.
    ///
    /// The one place the non-empty invariant is asserted: every constructor
    /// either rejects the filesystem root or appends a segment to a prefix, so
    /// there is always a final segment to return.
    #[expect(
        clippy::expect_used,
        reason = "every constructor leaves at least one segment"
    )]
    pub fn split(&self) -> (&[PathSegment], &PathSegment) {
        self.0
            .names()
            .split_last()
            .map(|(name, parents)| (parents, name))
            .expect("a mount root is never empty")
    }

    /// The backend instance id, represented by the root's final segment.
    pub fn id(&self) -> &PathSegment {
        self.split().1
    }

    pub fn starts_with(&self, other: &MountRoot) -> bool {
        self.0.starts_with(&other.0)
    }

    pub fn join_dir(&self, relative: &BackendDirPath) -> StashDirPath {
        StashDirPath::from_names(
            self.names()
                .iter()
                .cloned()
                .chain(relative.names().iter().cloned()),
        )
    }

    pub fn join_file(&self, relative: &BackendFilePath) -> StashFilePath {
        let parent = self.join_dir(relative.parent());
        parent.file(FileName::from_name(relative.file_name().as_name().clone()))
    }

    pub fn strip_dir(&self, visible: &StashDirPath) -> Option<BackendDirPath> {
        visible
            .strip_prefix(&self.0)
            .map(|relative| BackendDirPath::from_names(relative.into_names()))
    }
}

impl fmt::Display for MountRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for MountRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MountRoot({:?})", self.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_root_is_non_empty() {
        assert_eq!(
            MountRoot::new(StashDirPath::root()),
            Err(PathError::EmptyMountRoot)
        );
    }

    #[test]
    fn mount_root_converts_backend_directories_and_files() {
        let root = MountRoot::under(
            StashDirPath::parse("agentcore-memory").unwrap(),
            PathSegment::new("team").unwrap(),
        );
        let backend_dir = BackendDirPath::parse("actor/alice").unwrap();
        let backend_file = BackendFilePath::parse("actor/alice/notes.md").unwrap();

        assert_eq!(
            root.join_dir(&backend_dir).to_string(),
            "agentcore-memory/team/actor/alice"
        );
        assert_eq!(
            root.join_file(&backend_file).to_string(),
            "agentcore-memory/team/actor/alice/notes.md"
        );
        assert_eq!(
            root.strip_dir(&root.join_dir(&backend_dir)),
            Some(backend_dir)
        );
    }
}
