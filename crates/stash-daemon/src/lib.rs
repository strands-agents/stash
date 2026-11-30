//! The Stash daemon that runs in the background to manage
//! all mounts.
#![expect(unsafe_code, reason = "geteuid; see the SAFETY comments")]

pub mod configuration;
pub mod control;
mod error;
pub mod home;
pub mod runtime;
mod source_pages;
pub mod sources;
pub mod state;
#[cfg(test)]
mod test_config;
mod update;
pub mod workspace;

pub mod daemon;

mod hydration;
mod mount;
mod notes;
mod reads;
mod registry;
mod search;
mod telemetry;
mod tools;
pub mod usage_analytics;
mod usage_ping;

pub use control::{ControlClient, ControlError};
pub use daemon::run;
pub use error::DaemonError;
