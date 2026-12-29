#![forbid(unsafe_code)]

//! What a source implements, the clients that reach a service, and how a
//! record is named as a file.

// `source_config!` writes serde paths as text, where `$crate` does not expand.
extern crate self as stash_backend;

/// The `schemars` of `source_config!`, so a kind needs no dependency of its own
/// on it.
#[doc(hidden)]
pub use schemars as __schemars;

mod auth;
mod aws;
mod capability;
mod config;
mod error;
mod events;
mod excerpt;
mod file_projection;
mod hydration;
mod jsonrpc;
mod mcp;
mod mcp_http;
mod memory;
mod mounted;
mod observe;
mod render;
mod rest;
mod retry;
pub mod shown;
mod source;
#[cfg(any(test, feature = "testing"))]
pub mod spans;
pub mod stdio;
#[cfg(any(test, feature = "testing"))]
pub mod stub;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tier;
mod tool_call;
mod tool_error;
mod tool_result;
mod tools;
mod types;

pub use stash_path::{
    BackendDirPath, BackendFilePath, BackendScope, FileName, MountRoot, NamespaceScope, PathError,
    PathSegment, StashDirPath, StashFilePath, StashScope,
};

pub use auth::Auth;
pub use aws::AwsConnection;
pub use capability::{
    Capability, CapabilitySet, Gets, Grouping, Ingests, Invokes, Lists, MAX_CALL_DURATION,
    Searches, WriteBack, WriteItem,
};
pub use config::{
    AwsCredentials, Endpoint, EndpointAuth, EnvSource, EnvValue, Field, GatewayKeys, Headers,
    MemoryKeys, MemoryWrite, Namespace, NonBlank, NoteNamespace, Predicate, Region, Secret,
    SecretFile, Selector, Target, When, WriteNotes, WriteTrajectory, check_header_name,
    is_default_auth,
};
pub use error::{BackendError, BackendErrorKind, Result};
pub use events::{
    EventId, NoteCopy, Role, SessionId, TrajectoryBatch, Turn, at_epoch_secs, from_epoch_secs,
    is_session_note, note_key,
};
pub use excerpt::{QueryTerms, excerpt, keywords, truncate};
pub use file_projection::{
    AddFilters, AdditionalFile, Body, Fields, FileProjection, RecordLifecycle, Templates, Timestamp,
};
pub use hydration::{HydrationPlan, Step};
pub use jsonrpc::RpcError;
pub use mcp::McpClient;
pub use memory::{MemoryEntry, MetadataValue, NOTE_KEY};
pub use minijinja::Environment as TemplateEnvironment;
pub use mounted::{AnySource, Intervals, Mounted};
pub use observe::{
    UNSENT, api, finish, observed_request, observed_request_with, operation_span, outcome_of,
};
pub use render::{chosen_path, content_id, dated_name, day_folder_name, preview, url_folder_name};
pub use rest::{RestClient, endpoint_url, may_carry_credential};
pub use retry::{ATTEMPT_TIMEOUT, RetryPolicy};
pub use source::{SharedClients, Source};
pub use tier::{Tier, tier_of};
pub use tool_call::{ToolCall, ToolUse, tool_uses};
pub use tool_result::{
    CallFailure, CallFolder, Invocation, InvokeResult, Presentation, ProjectedRecord,
    RESULTS_FOLDER, RecordRole, RenderedRecord, project,
};
pub use tools::{ContentBlock, TOOLS_FOLDER, ToolDescriptor, ToolEntry, ToolOutput};
pub use types::{
    BackendEntry, BackendId, Content, Cursor, FilterOp, FilterValue, ListRequest, MetadataFilter,
    Page, Scored, SearchRequest,
};
