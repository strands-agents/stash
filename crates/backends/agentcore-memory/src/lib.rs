//! AWS Bedrock AgentCore Memory as a [`Source`](stash_backend::Source).

#![forbid(unsafe_code)]

mod config;
mod error;
mod hydration;
mod model;
pub mod ops;
mod source;
mod templates;

pub use config::{MemoryArn, MemoryConfig};
pub use hydration::PROFILE_QUERIES;
pub use model::{MemoryRecord, MetadataBag, MetadataValue, RecordType, StrategyType};
pub use ops::MemoryOps;
pub use ops::http::HttpMemoryOps;
pub use ops::sdk::SdkMemoryOps;
pub use ops::{CREATED_AT_KEY, created_at_filter};
pub use source::AgentCoreMemory;
