use stash_backend::BackendError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SyncError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("backend: {0}")]
    Backend(#[from] BackendError),

    #[error(
        "unknown harness {0:?}, expected one of {known}",
        known = crate::Harness::ALL.map(crate::Harness::as_str).join(", ")
    )]
    UnknownHarness(String),

    /// The transcript could not be read or parsed.
    #[error("capture: {0}")]
    Capture(String),

    /// A captured record could not be normalized into a turn.
    #[error("adapt: {0}")]
    Adapt(String),

    /// A hook payload or config was missing a required field.
    #[error("config: {0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, SyncError>;
