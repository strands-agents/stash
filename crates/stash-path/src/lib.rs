#![forbid(unsafe_code)]

//! Validated paths and coordinate conversion for Stash.
//!
//! A [`PathSegment`] is one validated path component. [`DirPath`] and
//! [`FilePath`] combine segments while keeping directories and files distinct.
//! They also carry their coordinate space in the type:
//!
//! - Backends return [`BackendFilePath`] values relative to their own root.
//!   Directories are derived from each file's parent [`BackendDirPath`].
//! - A backend-owned [`MountRoot`] identifies its complete location in the
//!   Stash namespace and converts backend-relative paths into
//!   [`StashFilePath`] or [`StashDirPath`] values.
//! - The host mount point, such as `/tmp/stash`, is outside this model and
//!   uses [`std::path::Path`] or [`std::path::PathBuf`].
//!
//! # Example
//!
//! A source mounted at `agentcore-memory/team` can return a file relative to
//! that root:
//!
//! ```
//! use stash_path::{
//!     BackendFilePath, StashDirPath, MountRoot, PathError, PathSegment,
//! };
//!
//! let root = MountRoot::under(
//!     StashDirPath::parse("agentcore-memory")?,
//!     PathSegment::new("team")?,
//! );
//! let backend_file = BackendFilePath::parse("actor/alice/notes.md")?;
//! let visible_file = root.join_file(&backend_file);
//!
//! assert_eq!(
//!     visible_file.to_string(),
//!     "agentcore-memory/team/actor/alice/notes.md"
//! );
//! # Ok::<(), PathError>(())
//! ```
//!
//! If the host mount point is `/tmp/stash`, the operating-system path for
//! that file is `/tmp/stash/agentcore-memory/team/actor/alice/notes.md`.

mod mount;
mod path_segment;
mod scope;
mod typed_path;

pub use mount::MountRoot;
pub use path_segment::{FileName, MAX_NAME_BYTES, PathError, PathSegment};
pub use scope::{BackendScope, NamespaceScope, StashScope};
pub use typed_path::{
    BackendDirPath, BackendFilePath, BackendSpace, DirPath, FilePath, StashDirPath, StashFilePath,
    StashSpace, display_names,
};
