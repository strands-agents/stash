#![forbid(unsafe_code)]

//! The Gateway kinds: each connector of an AgentCore Gateway target as a
//! [`Source`](stash_backend::Source), reached over MCP.

mod aws_context;
mod knowledge_base;
mod markdown;
mod page_fetcher;
mod target;
mod web_search;

pub use aws_context::{Answer, AwsContext, AwsContextConfig};
pub use knowledge_base::{KnowledgeBase, KnowledgeBaseConfig, Passage};
pub use target::McpTarget;
pub use web_search::{WebResult, WebSearch, WebSearchConfig};
