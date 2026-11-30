//! The tools of a source: what a kind lists and answers, as MCP writes it,
//! and what Stash makes of each tool for the agent.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::render::file_stem;

/// The folder under a source root that holds tool files. A record file always
/// ends in `.md`, so no record takes this name.
pub const TOOLS_FOLDER: &str = "_tools";

/// The most characters of a tool's description that a listing shows.
const MAX_DESCRIPTION: usize = 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    /// Name accepted by the provider's invocation method.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for the tool's arguments.
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
    /// Optional JSON Schema for structured output.
    #[serde(rename = "outputSchema", skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Annotations, metadata, and extension fields.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One output block, including types unknown to the caller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Additional fields such as image data, resources, and annotations.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The answer of one tool call, also of a call that the tool reports as
/// failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: Vec<ContentBlock>,
    /// The tool says that the call failed (`isError`). The content says why.
    #[serde(
        default,
        rename = "isError",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub is_error: bool,
    /// Any JSON value: an object at protocol `2025-11-25`, and also an array
    /// or a scalar at `2026-07-28`.
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ToolOutput {
    /// The text of the first block that has text.
    pub fn first_text(&self) -> Option<&str> {
        self.content.iter().find_map(|block| block.text.as_deref())
    }
}

/// One tool that a source can call, as `stash tool list` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolEntry {
    /// The name that the source calls the tool by.
    pub name: String,
    /// The first sentence of the tool's description, as plain text.
    pub description: Option<String>,
    /// The tool's required arguments, with `*`, and how many others it takes,
    /// as its line on the `_sources` page shows them.
    pub arguments: String,
    /// The tool's file name in `_tools/`, without `.json`. Its call folders
    /// are under `_tools_results/<stem>/`.
    pub stem: String,
    /// The bytes of [`schema_file`](Self::schema_file).
    pub schema: Vec<u8>,
    /// The call changes nothing, so a hydration plan may make it. An MCP
    /// server says so with the `readOnlyHint` annotation.
    pub read_only: bool,
}

impl ToolEntry {
    /// The file under the source root that holds the tool's full schema.
    pub fn schema_file(&self) -> String {
        format!("{TOOLS_FOLDER}/{}.json", self.stem)
    }
}

/// The entry of each tool of `tools`, in order. The file keeps the tool's
/// name, and the file name is made safe from it.
pub(crate) fn named(tools: &[ToolDescriptor]) -> Vec<ToolEntry> {
    let mut taken = HashSet::new();
    tools
        .iter()
        .filter_map(|tool| {
            let bytes = serde_json::to_vec_pretty(tool).ok()?;
            Some(ToolEntry {
                name: tool.name.clone(),
                description: tool.description.as_deref().and_then(short),
                arguments: arguments(&tool.input_schema),
                stem: file_stem(&tool.name, &mut taken),
                schema: bytes,
                read_only: read_only_hint(tool),
            })
        })
        .collect()
}

/// An absent hint is `false`, as the MCP specification says.
fn read_only_hint(tool: &ToolDescriptor) -> bool {
    tool.extra
        .get("annotations")
        .and_then(|annotations| annotations.get("readOnlyHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// [`ToolEntry::arguments`], so an agent can often call the tool without
/// reading its schema, and a source with many tools stays short in `_sources/`.
fn arguments(schema: &Value) -> String {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let optional = schema
        .get("properties")
        .and_then(Value::as_object)
        .map_or(0, |properties| {
            properties
                .keys()
                .filter(|name| !required.contains(&name.as_str()))
                .count()
        });
    let mut parts: Vec<String> = required.iter().map(|name| format!("{name}*")).collect();
    if optional > 0 {
        parts.push(format!("+{optional} optional"));
    }
    parts.join(", ")
}

/// The first sentence of the first paragraph of `text`. A sentence longer than [`MAX_DESCRIPTION`] characters is cut at
/// a word break and ends with `…`. The full text stays in the tool's file.
fn short(text: &str) -> Option<String> {
    let paragraph = first_paragraph(text);
    let sentence = first_sentence(&paragraph);
    if sentence.is_empty() {
        return None;
    }
    if sentence.chars().count() <= MAX_DESCRIPTION {
        return Some(sentence.to_string());
    }
    let cut: String = sentence.chars().take(MAX_DESCRIPTION).collect();
    let at_word = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    Some(format!("{}…", at_word.trim_end()))
}

/// The first paragraph of `text`, on one line: the lines up to the first
/// blank one, with each run of white space made one space. The text stays as
/// the server wrote it, HTML too, so that nothing in it is lost.
fn first_paragraph(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The text up to the first `.`, `!`, or `?` that a space and a capital letter
/// follow, or all of it.
fn first_sentence(plain: &str) -> &str {
    for (at, c) in plain.char_indices() {
        if !matches!(c, '.' | '!' | '?') {
            continue;
        }
        let end = at + c.len_utf8();
        let next_starts = plain
            .get(end..)
            .and_then(|rest| rest.strip_prefix(' '))
            .and_then(|after| after.chars().next())
            .is_some_and(char::is_uppercase);
        if next_starts {
            return plain.get(..end).unwrap_or(plain);
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listed(tools: Value) -> Vec<ToolEntry> {
        named(&serde_json::from_value::<Vec<ToolDescriptor>>(tools).unwrap())
    }

    #[test]
    fn a_tool_name_that_is_not_a_file_name_is_made_safe_and_keeps_its_real_name() {
        let tools = listed(json!([
            { "name": "github/search" },
            { "name": "Search" },
            { "name": "search" },
            { "name": ".hidden" },
            { "name": "a b" }
        ]));

        let files: Vec<String> = tools.iter().map(|tool| tool.schema_file()).collect();
        assert_eq!(
            files,
            [
                "_tools/github_search.json",
                "_tools/Search.json",
                "_tools/search_2.json",
                "_tools/_hidden.json",
                "_tools/a_b.json"
            ]
        );
        assert_eq!(tools[0].stem, "github_search");
        let file: Value = serde_json::from_slice(&tools[0].schema).unwrap();
        assert_eq!(file["name"], "github/search");
        assert_eq!(tools[0].name, "github/search");
    }

    #[test]
    fn a_suffixed_tool_file_name_stays_within_the_cap() {
        let long = "a".repeat(200);
        let tools = listed(json!([{ "name": long }, { "name": long.to_uppercase() }]));

        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].schema_file(), format!("_tools/{long}.json"));
        assert_eq!(
            tools[1].schema_file(),
            format!("_tools/{}_2.json", "A".repeat(198))
        );
    }

    #[test]
    fn each_tool_is_listed_with_its_short_description_its_arguments_and_its_file() {
        let long = format!("Search. {}", "x ".repeat(80));
        let tools = listed(json!([
            { "name": "Search", "description": long,
              "inputSchema": { "type": "object", "required": ["q"],
                               "properties": { "state": {}, "q": {} } } },
            { "name": "Get" }
        ]));

        let description = tools[0].description.as_deref().unwrap();
        assert!(description.ends_with('…'), "{description}");
        assert!(description.chars().count() <= MAX_DESCRIPTION + 1);
        assert_eq!(tools[0].arguments, "q*, +1 optional");
        assert_eq!(
            tools[1],
            ToolEntry {
                name: "Get".to_string(),
                description: None,
                arguments: String::new(),
                stem: "Get".to_string(),
                schema: tools[1].schema.clone(),
                read_only: false,
            }
        );
        let file: Value = serde_json::from_slice(&tools[0].schema).unwrap();
        assert_eq!(file["description"], long, "the file keeps the whole text");
    }

    #[test]
    fn a_tool_is_read_only_only_when_the_server_says_so() {
        let tools = listed(json!([
            { "name": "Search", "annotations": { "readOnlyHint": true } },
            { "name": "Put", "annotations": { "readOnlyHint": false } },
            { "name": "Get" }
        ]));

        let read_only: Vec<bool> = tools.iter().map(|tool| tool.read_only).collect();
        assert_eq!(read_only, [true, false, false]);
    }

    #[test]
    fn the_optional_count_skips_a_required_name_that_has_no_property() {
        let schema = json!({ "required": ["q", "ghost"], "properties": { "q": {}, "limit": {} } });
        assert_eq!(arguments(&schema), "q*, ghost*, +1 optional");
    }

    #[test]
    fn a_description_shows_the_first_sentence_of_its_first_paragraph() {
        let shown = |text: &str| short(text).unwrap_or_default();
        assert_eq!(shown("Find issues."), "Find issues.");
        assert_eq!(
            shown("Search the knowledge graph using keywords.\nArguments: query"),
            "Search the knowledge graph using keywords."
        );
        assert_eq!(
            shown("Answer a question. The service provisions an agent that reads the graph."),
            "Answer a question."
        );
        assert_eq!(
            shown("<p>Queries a knowledge base.</p> <p>More.</p>"),
            "<p>Queries a knowledge base.</p> <p>More.</p>",
            "HTML stays as the server wrote it"
        );
        assert_eq!(
            shown("Returns a List<String> of names. Each is unique."),
            "Returns a List<String> of names."
        );
        assert_eq!(
            shown("Returns v1.2 results, e.g. lists."),
            "Returns v1.2 results, e.g. lists.",
            "a stop that no capital follows does not end the sentence"
        );
        assert_eq!(shown("Keeps a < b and\n  spaces"), "Keeps a < b and spaces");
        assert_eq!(
            shown("Returns x <y with no close"),
            "Returns x <y with no close"
        );
        assert_eq!(
            shown("Get issue\n\nArgs:\n  id: the issue id"),
            "Get issue",
            "a blank line ends the paragraph"
        );
        assert_eq!(short("  \n "), None);
    }

    #[test]
    fn a_description_with_many_unclosed_angle_brackets_is_read_in_linear_time() {
        let text = "<a".repeat(50_000);
        let started = std::time::Instant::now();

        let shown = short(&text).unwrap();

        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(shown.starts_with("<a<a"), "{shown}");
    }

    #[test]
    fn a_long_sentence_is_cut_at_a_word_and_ends_with_a_mark() {
        // Character 100 falls inside a word, so a cut that is not at a word
        // break leaves part of it.
        let long = format!("abcd {}", "abcdef ".repeat(30));
        let cut = short(&long).unwrap();
        assert!(cut.ends_with(" abcdef…"), "{cut}");
        assert!(cut.chars().count() <= MAX_DESCRIPTION + 1, "{cut}");
    }
}
