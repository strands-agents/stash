//! How a captured turn is kept, queued, and sent to its backend: the write
//! side of Stash, whatever harness or integration captured the turn.

mod sync_daemon;
mod sync_harness;
mod sync_layout;
mod sync_retries;
