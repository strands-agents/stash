//! The config model. `crate::parse` reads a document into typed tables;
//! [`mount`] checks them and resolves the `MountConfig` the daemon runs, and
//! [`validate`] is every check a config must pass, in one place.

pub(crate) mod harness;
pub(crate) mod mount;
pub(crate) mod telemetry;
pub(crate) mod validate;

pub use mount::{COMMON_KEYS, Extraction, MountConfig, SourceEntry};
pub use telemetry::{
    ExportAuth, ExportBlock, HeaderSecret, Signal, TelemetryBlock, TelemetryExport,
};
