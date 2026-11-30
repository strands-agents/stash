//! What Stash does whatever its sources are: the CLI, creating, mounting,
//! updating, and deleting a mount, the cache, hydration, search, and sync (in
//! `sync/`).
//!
//! Each file here is a module of this one test binary, so the tests of every
//! file run in parallel with each other.

mod attach;
mod cache;
mod cli;
mod compact;
mod core_minimal_config;
mod delete;
mod hydration;
mod idempotent_create;
mod mounting;
mod reads;
mod search;
mod sync;
mod telemetry;
mod tool_output;
mod update;
