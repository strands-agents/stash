use std::borrow::Borrow;
use std::ffi::OsStr;
use std::fmt;
use std::sync::Arc;

/// Maximum bytes in one filesystem name.
pub const MAX_NAME_BYTES: usize = 255;

/// A failure to construct a virtual path value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PathError {
    EmptyName,
    EmptyFilePath,
    EmptyMountRoot,
    AbsolutePath(String),
    Separator(String),
    InteriorNul(String),
    DotName(String),
    TooLong { bytes: usize },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::EmptyName => write!(f, "empty filesystem name"),
            PathError::EmptyFilePath => write!(f, "file path has no filename"),
            PathError::EmptyMountRoot => write!(f, "mount root cannot be empty"),
            PathError::AbsolutePath(path) => {
                write!(
                    f,
                    "virtual path {path:?} must be relative to its typed root"
                )
            }
            PathError::Separator(name) => write!(f, "name {name:?} contains '/'"),
            PathError::InteriorNul(name) => write!(f, "name {name:?} contains NUL"),
            PathError::DotName(name) => write!(f, "name {name:?} is a dot path"),
            PathError::TooLong { bytes } => {
                write!(f, "name is {bytes} bytes, over the {MAX_NAME_BYTES} limit")
            }
        }
    }
}

impl std::error::Error for PathError {}

/// One UTF-8 name in the virtual filesystem.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PathSegment(Arc<str>);

impl PathSegment {
    pub fn new(s: impl Into<Arc<str>>) -> Result<Self, PathError> {
        let s: Arc<str> = s.into();
        if s.is_empty() {
            return Err(PathError::EmptyName);
        }
        if s.contains('/') {
            return Err(PathError::Separator(s.to_string()));
        }
        if s.contains('\0') {
            return Err(PathError::InteriorNul(s.to_string()));
        }
        if &*s == "." || &*s == ".." {
            return Err(PathError::DotName(s.to_string()));
        }
        if s.len() > MAX_NAME_BYTES {
            return Err(PathError::TooLong { bytes: s.len() });
        }
        Ok(PathSegment(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn as_arc(&self) -> &Arc<str> {
        &self.0
    }
}

impl fmt::Debug for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl fmt::Display for PathSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for PathSegment {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl AsRef<OsStr> for PathSegment {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(&*self.0)
    }
}

impl Borrow<str> for PathSegment {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for PathSegment {
    fn eq(&self, other: &str) -> bool {
        &*self.0 == other
    }
}

impl PartialEq<&str> for PathSegment {
    fn eq(&self, other: &&str) -> bool {
        &*self.0 == *other
    }
}

impl TryFrom<&str> for PathSegment {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        PathSegment::new(value)
    }
}

/// A validated name occupying the leaf position of a file path.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileName(PathSegment);

impl FileName {
    pub fn new(s: impl Into<Arc<str>>) -> Result<Self, PathError> {
        PathSegment::new(s).map(FileName)
    }

    pub fn from_name(name: PathSegment) -> Self {
        FileName(name)
    }

    pub fn as_name(&self) -> &PathSegment {
        &self.0
    }

    pub fn into_name(self) -> PathSegment {
        self.0
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FileName({:?})", self.as_str())
    }
}

impl fmt::Display for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl AsRef<str> for FileName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<OsStr> for FileName {
    fn as_ref(&self) -> &OsStr {
        self.0.as_ref()
    }
}

impl TryFrom<&str> for FileName {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        FileName::new(value)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn name_validation_rejects_unaddressable_names() {
        assert_eq!(PathSegment::new(""), Err(PathError::EmptyName));
        assert!(matches!(
            PathSegment::new("a/b"),
            Err(PathError::Separator(_))
        ));
        assert!(matches!(
            PathSegment::new("a\0b"),
            Err(PathError::InteriorNul(_))
        ));
        assert!(matches!(PathSegment::new(".."), Err(PathError::DotName(_))));
    }

    #[test]
    fn name_limit_counts_utf8_bytes() {
        assert!(PathSegment::new("a".repeat(MAX_NAME_BYTES)).is_ok());
        assert!(matches!(
            PathSegment::new("a".repeat(MAX_NAME_BYTES + 1)),
            Err(PathError::TooLong { .. })
        ));
        assert!(PathSegment::new("日".repeat(85)).is_ok());
        assert!(PathSegment::new("日".repeat(86)).is_err());
    }

    #[test]
    fn name_map_can_be_probed_with_str() {
        let mut children = HashMap::new();
        children.insert(PathSegment::new("notes.md").unwrap(), 7);
        assert_eq!(children.get("notes.md"), Some(&7));
    }

    #[test]
    fn filename_preserves_extensionless_and_dot_names() {
        assert_eq!(FileName::new("Makefile").unwrap().as_str(), "Makefile");
        assert_eq!(FileName::new(".gitignore").unwrap().as_str(), ".gitignore");
    }
}
