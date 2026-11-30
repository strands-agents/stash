//! What can go wrong inside the daemon, in the terms its callers act on.

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The configuration is unusable: unreadable, unparseable, or rejected. The
    /// message is customer-facing, so it names the file and what is wrong with it.
    #[error("{0}")]
    Configuration(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, DaemonError>;
