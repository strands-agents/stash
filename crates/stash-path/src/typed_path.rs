use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::iter;
use std::marker::PhantomData;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{FileName, PathError, PathSegment};

/// The complete virtual filesystem namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StashSpace {}

/// A namespace exposed by one backend, relative to its mount root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BackendSpace {}

/// A directory path in coordinate space `S`. Empty represents that space's root.
#[derive(PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DirPath<S>(Vec<PathSegment>, PhantomData<fn() -> S>);

pub type StashDirPath = DirPath<StashSpace>;
pub type BackendDirPath = DirPath<BackendSpace>;

impl<S> Clone for DirPath<S> {
    fn clone(&self) -> Self {
        DirPath(self.0.clone(), PhantomData)
    }
}

impl<S> Default for DirPath<S> {
    fn default() -> Self {
        Self::root()
    }
}

impl<S> DirPath<S> {
    pub const fn root() -> Self {
        DirPath(Vec::new(), PhantomData)
    }

    pub fn from_names(names: impl IntoIterator<Item = PathSegment>) -> Self {
        DirPath(names.into_iter().collect(), PhantomData)
    }

    /// Parse the canonical relative representation for this coordinate space.
    pub fn parse(value: &str) -> Result<Self, PathError> {
        parse_names(value).map(Self::from_names)
    }

    pub fn names(&self) -> &[PathSegment] {
        &self.0
    }

    pub fn into_names(self) -> Vec<PathSegment> {
        self.0
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.is_root()
    }

    pub fn depth(&self) -> usize {
        self.0.len()
    }

    pub fn name(&self) -> Option<&PathSegment> {
        self.0.last()
    }

    pub fn parent(&self) -> Option<Self> {
        self.0
            .split_last()
            .map(|(_, rest)| DirPath(rest.to_vec(), PhantomData))
    }

    pub fn push(&mut self, name: PathSegment) {
        self.0.push(name);
    }

    pub fn join(&self, name: PathSegment) -> Self {
        let mut joined = self.clone();
        joined.push(name);
        joined
    }

    pub fn file(&self, name: FileName) -> FilePath<S> {
        FilePath::new(self.clone(), name)
    }

    pub fn starts_with(&self, prefix: &DirPath<S>) -> bool {
        self.0.starts_with(&prefix.0)
    }

    pub fn strip_prefix(&self, prefix: &DirPath<S>) -> Option<Self> {
        self.0
            .strip_prefix(prefix.0.as_slice())
            .map(|rest| DirPath(rest.to_vec(), PhantomData))
    }
}

impl<S> fmt::Display for DirPath<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&display_names(&self.0))
    }
}

impl<S> fmt::Debug for DirPath<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DirPath({:?})", self.to_string())
    }
}

impl<S> Serialize for DirPath<S> {
    fn serialize<Z: Serializer>(&self, serializer: Z) -> Result<Z::Ok, Z::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de, S> Deserialize<'de> for DirPath<S> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        DirPath::parse(&text)
            .map_err(|error| de::Error::custom(format!("the folder {text:?}: {error}")))
    }
}

impl<S> TryFrom<&str> for DirPath<S> {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        DirPath::parse(value)
    }
}

/// A file path in coordinate space `S`.
///
/// The parent is explicitly a directory path and the leaf is explicitly a
/// filename; a file path can therefore never represent the typed root.
pub struct FilePath<S> {
    parent: DirPath<S>,
    name: FileName,
}

pub type StashFilePath = FilePath<StashSpace>;
pub type BackendFilePath = FilePath<BackendSpace>;

impl<S> FilePath<S> {
    pub fn new(parent: DirPath<S>, name: FileName) -> Self {
        FilePath { parent, name }
    }

    pub fn parse(value: &str) -> Result<Self, PathError> {
        let mut names = parse_names(value)?;
        let name = names.pop().ok_or(PathError::EmptyFilePath)?;
        Ok(FilePath::new(
            DirPath::from_names(names),
            FileName::from_name(name),
        ))
    }

    pub fn parent(&self) -> &DirPath<S> {
        &self.parent
    }

    pub fn file_name(&self) -> &FileName {
        &self.name
    }

    pub fn depth(&self) -> usize {
        self.parent.depth() + 1
    }

    pub fn names(&self) -> impl DoubleEndedIterator<Item = &PathSegment> {
        self.parent
            .names()
            .iter()
            .chain(iter::once(self.name.as_name()))
    }

    pub fn starts_with(&self, prefix: &DirPath<S>) -> bool {
        self.parent.starts_with(prefix)
    }

    pub fn ancestors(&self) -> impl DoubleEndedIterator<Item = DirPath<S>> + '_ {
        (0..=self.parent.depth()).map(|depth| {
            let names = self.parent.names().get(..depth).unwrap_or_default();
            DirPath(names.to_vec(), PhantomData)
        })
    }
}

impl<S> Clone for FilePath<S> {
    fn clone(&self) -> Self {
        FilePath {
            parent: self.parent.clone(),
            name: self.name.clone(),
        }
    }
}

impl<S: PartialEq> PartialEq for FilePath<S> {
    fn eq(&self, other: &Self) -> bool {
        self.parent == other.parent && self.name == other.name
    }
}

impl<S: Eq> Eq for FilePath<S> {}

impl<S> Hash for FilePath<S> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for name in self.names() {
            name.hash(state);
        }
    }
}

impl<S: Eq> PartialOrd for FilePath<S> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<S: Eq> Ord for FilePath<S> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.names().cmp(other.names())
    }
}

impl<S> fmt::Display for FilePath<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.parent.is_root() {
            fmt::Display::fmt(&self.name, f)
        } else {
            write!(f, "{}/{}", self.parent, self.name)
        }
    }
}

impl<S> fmt::Debug for FilePath<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FilePath({:?})", self.to_string())
    }
}

impl<S> TryFrom<&str> for FilePath<S> {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        FilePath::parse(value)
    }
}

fn parse_names(value: &str) -> Result<Vec<PathSegment>, PathError> {
    if value.starts_with('/') {
        return Err(PathError::AbsolutePath(value.to_string()));
    }
    if value.is_empty() {
        return Ok(Vec::new());
    }
    value.split('/').map(PathSegment::new).collect()
}

pub fn display_names(names: &[PathSegment]) -> String {
    names
        .iter()
        .map(PathSegment::as_str)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn name(value: &str) -> PathSegment {
        PathSegment::new(value).unwrap()
    }

    fn file(value: &str) -> StashFilePath {
        StashFilePath::parse(value).unwrap()
    }

    #[test]
    fn directory_root_is_first_class() {
        let root = StashDirPath::parse("").unwrap();
        assert!(root.is_root());
        assert_eq!(root.to_string(), "");
    }

    #[test]
    fn file_path_rejects_root() {
        assert_eq!(StashFilePath::parse(""), Err(PathError::EmptyFilePath));
    }

    #[test]
    fn parser_requires_canonical_relative_syntax() {
        assert!(matches!(
            StashFilePath::parse("/actor/alice/notes.md"),
            Err(PathError::AbsolutePath(_))
        ));
        assert_eq!(
            StashFilePath::parse("actor//alice/notes.md"),
            Err(PathError::EmptyName)
        );
        assert_eq!(
            StashFilePath::parse("actor/alice/notes.md/"),
            Err(PathError::EmptyName)
        );
        assert!(matches!(
            StashFilePath::parse("actor/../notes.md"),
            Err(PathError::DotName(_))
        ));
    }

    #[test]
    fn file_path_separates_parent_from_filename() {
        let path = file("actor/alice/notes.md");
        assert_eq!(path.parent(), &StashDirPath::parse("actor/alice").unwrap());
        assert_eq!(path.file_name().as_str(), "notes.md");
    }

    #[test]
    fn directory_path_can_construct_a_file() {
        let parent = StashDirPath::parse("actor/alice").unwrap();
        assert_eq!(
            parent.file(FileName::new("notes.md").unwrap()),
            file("actor/alice/notes.md")
        );
    }

    #[test]
    fn file_ancestors_are_directories() {
        let got: Vec<_> = file("actor/alice/notes.md")
            .ancestors()
            .map(|path| path.to_string())
            .collect();
        assert_eq!(got, ["", "actor", "actor/alice"]);
    }

    #[test]
    fn file_prefix_matching_only_uses_parent_directories() {
        let path = file("a/b/c.md");

        assert!(path.starts_with(&StashDirPath::root()));
        assert!(path.starts_with(&StashDirPath::parse("a").unwrap()));
        assert!(path.starts_with(&StashDirPath::parse("a/b").unwrap()));
        assert!(!path.starts_with(&StashDirPath::parse("a/b/c.md").unwrap()));
    }

    #[test]
    fn prefix_matching_is_name_wise() {
        let path = StashDirPath::parse("foobar/notes.md").unwrap();
        assert!(!path.starts_with(&StashDirPath::parse("foo").unwrap()));
        assert!(path.starts_with(&StashDirPath::parse("foobar").unwrap()));
        assert!(path.starts_with(&StashDirPath::root()));
    }

    #[test]
    fn file_ordering_is_full_path_ordering() {
        assert!(file("a/b.md") < file("a-b/c.md"));
        assert!(file("a/z.md") < file("a-b.md"));
    }

    #[test]
    fn rendering_round_trips() {
        for value in ["a.md", "a/b.md", "actor/alice/facts/notes.md"] {
            let path = file(value);
            assert_eq!(path.to_string(), value);
            assert_eq!(StashFilePath::parse(&path.to_string()).unwrap(), path);
        }
        assert_eq!(StashDirPath::root().to_string(), "");
    }

    #[test]
    fn path_clones_share_name_allocations() {
        let path = file("actor/alice/notes.md");
        let clone = path.clone();
        assert!(Arc::ptr_eq(
            path.parent().names()[0].as_arc(),
            clone.parent().names()[0].as_arc()
        ));
    }

    #[test]
    fn from_names_builds_a_directory_path() {
        let path = StashDirPath::from_names([name("actor"), name("alice")]);
        assert_eq!(path.to_string(), "actor/alice");
    }
}
