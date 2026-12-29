//! The harnesses this engine knows how to sync. [`Harness::ALL`] is the one
//! list of them, and [`Harness::as_str`] is the one spelling of each: in a
//! config, a hook command, the control socket, and each file that names one.

use serde::{Deserialize, Serialize};
use stash_backend::SessionId;

use crate::capture::{
    Transcript, claude::ClaudeTranscript, codex::CodexTranscript, kiro::KiroTranscript,
};
use crate::error::{Result, SyncError};

/// The variables in which framework integrations give each command the session
/// ID of the app. They are not harnesses because they submit structured turns.
const LANGGRAPH_SESSION_VARIABLE: &str = "LANGGRAPH_SESSION_ID";
const STRANDS_SESSION_VARIABLE: &str = "STRANDS_SESSION_ID";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "&'static str")]
pub enum Harness {
    Claude,
    Kiro,
    Codex,
}

impl Harness {
    pub const ALL: [Harness; 3] = [Harness::Claude, Harness::Kiro, Harness::Codex];

    pub fn as_str(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Kiro => "kiro",
            Harness::Codex => "codex",
        }
    }

    pub fn parse(tag: &str) -> Result<Self> {
        Harness::ALL
            .into_iter()
            .find(|harness| harness.as_str() == tag)
            .ok_or_else(|| SyncError::UnknownHarness(tag.to_string()))
    }

    pub fn transcript(self) -> Box<dyn Transcript> {
        match self {
            Harness::Claude => Box::new(ClaudeTranscript),
            Harness::Kiro => Box::new(KiroTranscript::default()),
            Harness::Codex => Box::new(CodexTranscript),
        }
    }

    /// The variable in which the harness gives each command of its agent the
    /// session ID that its hooks get.
    pub fn session_variable(self) -> &'static str {
        match self {
            Harness::Claude => "CLAUDE_CODE_SESSION_ID",
            Harness::Kiro => "KIRO_SESSION_ID",
            Harness::Codex => "CODEX_THREAD_ID",
        }
    }

    /// Each variable that can give the session of a note, in the order that
    /// [`Harness::agent_session`] reads them: framework integrations first,
    /// then each harness.
    pub fn session_variables() -> impl Iterator<Item = &'static str> {
        // A harness that runs inside another one also inherits its variable.
        // An integration app can run inside the harness that started it, so
        // integration variables are read first. Claude Code most often runs
        // the others, so its variable is read last. This is a shortcut: read
        // the process tree if nested integrations become a real use case.
        [LANGGRAPH_SESSION_VARIABLE, STRANDS_SESSION_VARIABLE]
            .into_iter()
            .chain(
                Harness::ALL
                    .into_iter()
                    .filter(|harness| *harness != Harness::Claude)
                    .chain([Harness::Claude])
                    .map(Harness::session_variable),
            )
    }

    /// The session ID that the harness or framework integration gives this
    /// process, or `None` when neither runs it. A value
    /// that is not a session ID is refused, because the ID names a folder.
    pub fn agent_session() -> std::result::Result<Option<SessionId>, String> {
        let Some((variable, id)) = Harness::session_variables().find_map(|variable| {
            std::env::var(variable)
                .ok()
                .filter(|id| !id.is_empty())
                .map(|id| (variable, id))
        }) else {
            return Ok(None);
        };
        SessionId::try_from(id)
            .map(Some)
            .map_err(|error| format!("{variable} is not a session ID: {error}"))
    }
}

impl From<Harness> for &'static str {
    fn from(harness: Harness) -> Self {
        harness.as_str()
    }
}

impl TryFrom<String> for Harness {
    type Error = SyncError;

    fn try_from(tag: String) -> Result<Self> {
        Harness::parse(&tag)
    }
}

impl std::fmt::Display for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Harness {
    type Err = SyncError;

    fn from_str(s: &str) -> Result<Self> {
        Harness::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_is_written_and_read_as_its_tag() {
        for h in Harness::ALL {
            assert_eq!(Harness::parse(h.as_str()).unwrap(), h);
            let written = serde_json::to_value(h).unwrap();
            assert_eq!(written, serde_json::json!(h.as_str()));
            assert_eq!(serde_json::from_value::<Harness>(written).unwrap(), h);
        }
    }

    #[test]
    fn an_unknown_tag_names_itself_in_the_error() {
        // The tag has to survive into the error, because it is what lands in the
        // failure reason an operator reads.
        assert!(matches!(
            Harness::parse("emacs"),
            Err(SyncError::UnknownHarness(h)) if h == "emacs"
        ));
    }

    #[test]
    fn every_harness_has_a_transcript_reader() {
        // Dispatch is total: this is the property that lets `transcript()` return
        // a reader rather than a `Result`.
        for h in Harness::ALL {
            let _: Box<dyn Transcript> = h.transcript();
        }
    }

    #[test]
    fn integration_sessions_take_precedence_over_harness_sessions() {
        assert_eq!(
            Harness::session_variables().collect::<Vec<_>>(),
            [
                "LANGGRAPH_SESSION_ID",
                "STRANDS_SESSION_ID",
                "KIRO_SESSION_ID",
                "CODEX_THREAD_ID",
                "CLAUDE_CODE_SESSION_ID",
            ]
        );
    }
}
