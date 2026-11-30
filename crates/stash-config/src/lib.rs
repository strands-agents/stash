#![forbid(unsafe_code)]

use regex::Regex;

pub mod defaults;
mod error;
mod fingerprint;
pub(crate) mod parse;
pub mod schema;
mod sources;
pub mod template;
#[cfg(test)]
mod test_support;
pub(crate) mod types;
mod update;

pub use error::{ConfigError, Result};
pub use fingerprint::configuration_fingerprint;
pub use parse::{
    CliOverrides, authored_mount_point, document_schema, kind_of, load_config, load_config_str,
    mount_point_of, read_document, without_mount_point,
};
pub use sources::{AnySourceConfig, KeyError, VisitSource};
pub use stash_backend_local::LocalConfig;
pub use stash_path::{BackendDirPath, NamespaceScope, PathSegment};
pub use types::{
    COMMON_KEYS, ExportAuth, ExportBlock, Extraction, HeaderSecret, MountConfig, Signal,
    SourceEntry, TelemetryBlock, TelemetryExport,
};
pub use update::{KindChange, Refusal, UpdatePlan, WriterChange, update_base, update_plan};

/// The version of the config shape that this Stash reads. It goes up with each
/// change to the schema that a file of the version before does not read under.
pub const CONFIG_VERSION: i64 = 1;

/// Maximum number of sources one configuration may mount. The local store is
/// not one of them.
pub const MAX_SOURCES: usize = 25;

/// The name of the local store: its folder below the mount point, and its
/// `_sources` page.
pub const LOCAL: &str = "local";

/// Compile a pattern that is a literal in this crate.
///
/// The one place a regex is compiled: every pattern passed here is a constant,
/// so a failure is a typo in this crate's source, caught by the first test that
/// touches the pattern rather than by a customer at runtime.
#[expect(
    clippy::expect_used,
    reason = "the patterns are literals in this crate, each exercised by a test"
)]
pub(crate) fn literal_regex(pattern: &'static str) -> Regex {
    Regex::new(pattern).expect("a literal regex pattern is valid")
}
