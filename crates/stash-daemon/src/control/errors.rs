//! What can go wrong on the control channel.

use std::io;

use thiserror::Error;

use super::ControlResponse;

/// A failure to prepare, exchange, or fulfill a daemon control request.
#[derive(Debug, Error)]
pub enum ControlError {
    /// No daemon is listening.
    #[error("the daemon is not running")]
    NoDaemon(#[source] io::Error),
    /// The daemon answered `Err { message }`.
    #[error("{0}")]
    Daemon(String),
    /// The daemon answered, but not with a variant this command expected.
    #[error("unexpected daemon response: {0:?}")]
    UnexpectedResponse(Box<ControlResponse>),
    /// Socket I/O failed, including timeouts and closure without a response.
    #[error("control socket I/O failed: {0}")]
    Transport(#[from] io::Error),
    /// A request could not be encoded or a response could not be decoded.
    #[error("invalid control protocol message: {0}")]
    Protocol(#[from] serde_json::Error),
    /// The response exceeded the control protocol's size limit.
    #[error("daemon response exceeds 16 MiB")]
    ResponseTooLarge,
    /// A daemon could not be spawned, or did not start answering once spawned.
    #[error("{0}")]
    Spawn(String),
}
