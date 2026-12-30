#![forbid(unsafe_code)]

//! An S3 bucket as a source. Each object below the source's prefix is a file
//! whose path below the source's folder is its key, with the bytes that the
//! bucket keeps.
//! An object over `max_object_bytes` is not downloaded.

mod config;
mod listing;
mod object;
mod ops;
mod source;
mod tool;
mod write;

pub use config::{S3Config, S3Prefetch, S3Write, S3WritePrefix};
pub use source::S3;
