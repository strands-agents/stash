//! The tool calls of an agent, in one shape for each harness.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{Role, Turn};

/// The text of a `TOOL` turn, for example
/// `{"type":"tool_use","name":"Bash","input":{…}}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolCall {
    ToolUse {
        name: Option<String>,
        input: Value,
    },
    ToolResult {
        name: Option<String>,
        /// `None` when the harness does not record whether the tool failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        output: String,
    },
}

impl ToolCall {
    pub fn to_json(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }
}

/// A tool call, with the output of its result.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolUse {
    pub name: String,
    pub input: Value,
    /// `None` when these turns hold no result for the call.
    pub output: Option<String>,
    pub cwd: Option<PathBuf>,
}

/// A result answers the oldest open call of the same tool, because a turn
/// keeps no call id. So two parallel calls of one tool can pair the wrong way.
pub fn tool_uses(turns: &[Turn]) -> Vec<ToolUse> {
    let mut out: Vec<ToolUse> = Vec::new();
    let mut open: HashMap<String, VecDeque<usize>> = HashMap::new();
    let calls = turns
        .iter()
        .filter(|turn| turn.role == Role::Tool)
        .filter_map(|turn| Some((serde_json::from_str::<ToolCall>(&turn.text).ok()?, turn)));
    for (call, turn) in calls {
        match call {
            ToolCall::ToolUse {
                name: Some(name),
                input,
            } => {
                open.entry(name.clone()).or_default().push_back(out.len());
                out.push(ToolUse {
                    name,
                    input,
                    output: None,
                    cwd: turn.cwd.clone(),
                });
            }
            ToolCall::ToolResult {
                name: Some(name),
                output,
                ..
            } => {
                let answered = open.get_mut(&name).and_then(VecDeque::pop_front);
                if let Some(used) = answered.and_then(|at| out.get_mut(at)) {
                    used.output = Some(output);
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use serde_json::json;

    use super::*;

    fn tool(call: ToolCall, cwd: Option<&str>) -> Turn {
        Turn::new(
            Role::Tool,
            call.to_json().unwrap(),
            SystemTime::UNIX_EPOCH,
            "t",
        )
        .with_cwd(cwd.map(PathBuf::from))
    }

    fn used(name: &str, input: Value, cwd: Option<&str>) -> Turn {
        let call = ToolCall::ToolUse {
            name: Some(name.into()),
            input,
        };
        tool(call, cwd)
    }

    fn result(name: &str, output: &str) -> Turn {
        let call = ToolCall::ToolResult {
            name: Some(name.into()),
            is_error: None,
            output: output.into(),
        };
        tool(call, None)
    }

    #[test]
    fn a_result_answers_the_oldest_open_call_of_the_same_tool() {
        let turns = [
            used("Read", json!(1), None),
            used("Bash", json!(2), None),
            used("Read", json!(3), None),
            result("Read", "first"),
            result("Bash", "shell"),
            result("Read", "second"),
            result("Grep", "no call"),
        ];

        let uses = tool_uses(&turns);
        let got: Vec<(&str, Option<&str>)> = uses
            .iter()
            .map(|used| (used.name.as_str(), used.output.as_deref()))
            .collect();

        assert_eq!(
            got,
            [
                ("Read", Some("first")),
                ("Bash", Some("shell")),
                ("Read", Some("second")),
            ],
            "a result with no call is dropped"
        );
    }

    #[test]
    fn a_tool_use_has_the_directory_of_its_turn_and_other_turns_give_none() {
        let prompt = Turn::new(
            Role::User,
            "{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{}}",
            SystemTime::UNIX_EPOCH,
            "u",
        );
        let turns = [
            prompt,
            used("Bash", json!({ "command": "cat a.md" }), Some("/m/sub")),
        ];

        let uses = tool_uses(&turns);

        assert_eq!(
            uses.len(),
            1,
            "a user turn is not a tool call, whatever its text"
        );
        assert_eq!(uses[0].cwd, Some(PathBuf::from("/m/sub")));
    }
}
