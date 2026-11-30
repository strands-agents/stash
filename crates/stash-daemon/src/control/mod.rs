//! The daemon's control channel: one Unix socket per daemon that the CLI drives
//! to create, delete, inspect, and search mounts, one NDJSON request and
//! response per exchange.
//!
//! Mounts are addressed by **name** here, not by mount point: the name is what
//! the customer typed and what the catalog is keyed by, and it stays meaningful
//! while a mount is still starting or has failed — when it may have no live
//! filesystem at all. Search is the exception, and takes a mount point, because
//! its caller has a path in hand rather than a name.
//!
//! Binding the socket is not the daemon's liveness signal; the process lock is
//! (see `home::daemon_lock`). A socket can outlive the process that bound it.

mod client;
mod errors;
pub(crate) mod server;
mod types;

pub use client::ControlClient;
pub use errors::ControlError;
pub(crate) use server::ControlServer;
pub use types::*;
