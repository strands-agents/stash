use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{BackendSpace, DirPath, StashSpace};

/// Which part of a relative namespace an operation selects. The plugin
/// protocol sends it as `"all"`, `{"exact": "health"}`, or `{"subtree": "health"}`.
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", bound = "")]
pub enum NamespaceScope<S = BackendSpace> {
    #[default]
    All,
    Exact(DirPath<S>),
    Subtree(DirPath<S>),
}

pub type BackendScope = NamespaceScope<BackendSpace>;
pub type StashScope = NamespaceScope<StashSpace>;

impl<S: PartialEq> NamespaceScope<S> {
    pub fn exact(path: DirPath<S>) -> Self {
        NamespaceScope::Exact(path)
    }

    pub fn subtree(path: DirPath<S>) -> Self {
        if path.is_root() {
            NamespaceScope::All
        } else {
            NamespaceScope::Subtree(path)
        }
    }

    pub fn path(&self) -> Option<&DirPath<S>> {
        match self {
            NamespaceScope::All => None,
            NamespaceScope::Exact(path) | NamespaceScope::Subtree(path) => Some(path),
        }
    }

    pub fn contains(&self, path: &DirPath<S>) -> bool {
        match self {
            NamespaceScope::All => true,
            NamespaceScope::Exact(namespace) => path == namespace,
            NamespaceScope::Subtree(namespace) => path.starts_with(namespace),
        }
    }

    /// Whether every path selected by `other` is also selected by `self`.
    pub fn encloses(&self, other: &NamespaceScope<S>) -> bool {
        match (self, other) {
            (NamespaceScope::All, _) => true,
            (NamespaceScope::Subtree(path), NamespaceScope::All) => path.is_root(),
            (_, NamespaceScope::All) => false,
            (NamespaceScope::Exact(visible), NamespaceScope::Exact(requested)) => {
                visible == requested
            }
            (NamespaceScope::Exact(_), NamespaceScope::Subtree(_)) => false,
            (
                NamespaceScope::Subtree(visible),
                NamespaceScope::Exact(requested) | NamespaceScope::Subtree(requested),
            ) => requested.starts_with(visible),
        }
    }
}

impl<S> fmt::Display for NamespaceScope<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NamespaceScope::All => f.write_str("/*"),
            NamespaceScope::Exact(path) if path.is_root() => f.write_str("/"),
            NamespaceScope::Exact(path) => write!(f, "/{path}"),
            NamespaceScope::Subtree(path) if path.is_root() => f.write_str("/*"),
            NamespaceScope::Subtree(path) => write!(f, "/{path}/*"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::StashDirPath;

    use super::*;

    #[test]
    fn namespace_scope_uses_relative_paths() {
        let scope = NamespaceScope::Subtree(StashDirPath::parse("actor/alice").unwrap());
        assert!(scope.contains(&StashDirPath::parse("actor/alice/facts").unwrap()));
        assert!(!scope.contains(&StashDirPath::parse("actor/bob").unwrap()));
    }

    #[test]
    fn namespace_scope_enclosure_respects_recursion() {
        let exact = NamespaceScope::Exact(StashDirPath::parse("actor/alice").unwrap());
        let subtree = NamespaceScope::Subtree(StashDirPath::parse("actor/alice").unwrap());
        let child = NamespaceScope::Exact(StashDirPath::parse("actor/alice/facts").unwrap());

        assert!(!exact.encloses(&subtree));
        assert!(subtree.encloses(&exact));
        assert!(subtree.encloses(&child));
        assert!(!exact.encloses(&child));
    }
}
