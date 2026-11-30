//! What the router loads from a source when the mount starts.

use std::fmt;

use serde::Deserialize;
use serde_json::Value;
use stash_path::BackendDirPath;

use crate::types::{ListRequest, SearchRequest};

/// Initial tree population for one mounted backend. The default loads nothing.
/// Its serde form is the answer to `plan` of the plugin protocol.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct HydrationPlan {
    /// Configured directories that should exist even when hydration returns no records.
    pub directories: Vec<BackendDirPath>,
    /// What to fetch. Each step uses one capability of the source.
    pub steps: Vec<Step>,
}

/// One fetch of a hydration plan.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// A namespace to list. Its `limit` is the most records of the whole
    /// listing, which the router asks for page by page.
    List(ListRequest),
    /// A query to run after the listed tree exists.
    Search(SearchRequest),
    /// A call of a tool that the source lists as read-only.
    Invoke { tool: String, input: Value },
}

/// The step as the daemon log and the `SessionStart` digest name it, for
/// example `query "profile" in /actor/alice/*`.
impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::List(request) => write!(f, "listing {}", request.scope),
            Step::Search(request) => write!(f, "query {:?} in {}", request.query, request.scope),
            Step::Invoke { tool, .. } => write!(f, "tool {tool}"),
        }
    }
}

impl HydrationPlan {
    pub fn list_all() -> Self {
        HydrationPlan::default().with_listings(vec![ListRequest::new()])
    }

    pub fn with_directories(mut self, directories: Vec<BackendDirPath>) -> Self {
        self.directories = directories;
        self
    }

    /// Appends a listing step for each of `listings`.
    pub fn with_listings(mut self, listings: Vec<ListRequest>) -> Self {
        self.steps.extend(listings.into_iter().map(Step::List));
        self
    }

    /// Appends a search step for each of `searches`.
    pub fn with_searches(mut self, searches: Vec<SearchRequest>) -> Self {
        self.steps.extend(searches.into_iter().map(Step::Search));
        self
    }

    pub fn with_invoke(mut self, tool: impl Into<String>, input: Value) -> Self {
        self.steps.push(Step::Invoke {
            tool: tool.into(),
            input,
        });
        self
    }

    pub fn listings(&self) -> Vec<&ListRequest> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::List(listing) => Some(listing),
                _ => None,
            })
            .collect()
    }

    pub fn searches(&self) -> Vec<&SearchRequest> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::Search(search) => Some(search),
                _ => None,
            })
            .collect()
    }

    pub fn invokes(&self) -> Vec<(&str, &Value)> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                Step::Invoke { tool, input } => Some((tool.as_str(), input)),
                _ => None,
            })
            .collect()
    }
}
