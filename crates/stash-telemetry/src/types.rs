//! The values that a call site passes to the recorder.

use std::sync::Arc;

/// What the agent asked Stash to do, or what Stash did for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Operation {
    Search,
    ToolCall,
}

impl Operation {
    /// The operation that `text` names, as [`as_str`](Self::as_str) writes it.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        [Operation::Search, Operation::ToolCall]
            .into_iter()
            .find(|operation| operation.as_str() == text)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Operation::Search => "search",
            Operation::ToolCall => "tool_call",
        }
    }
}

/// How a call ended, in the classes of an HTTP status. A timeout or a failed
/// connection counts as a server error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ResponseClass {
    Success,
    ClientError,
    ServerError,
}

impl ResponseClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            ResponseClass::Success => "2xx",
            ResponseClass::ClientError => "4xx",
            ResponseClass::ServerError => "5xx",
        }
    }
}

/// The source that a call belongs to, by its kind and by the name that the user
/// gave it. A label is not cut: the series limit of the SDK bounds the number of
/// labels, and a long name is exported whole.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Source {
    pub(crate) kind: Arc<str>,
    pub(crate) name: Arc<str>,
}

impl Source {
    pub fn new(kind: &str, name: &str) -> Self {
        Source {
            kind: kind.into(),
            name: name.into(),
        }
    }
}
