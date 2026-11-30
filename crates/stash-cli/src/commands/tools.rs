//! `stash tool list` — the tools of a mount's sources, each with the file that
//! holds its schema.
//!
//! ```text
//! stash tool list team
//! stash tool list team --source issues
//! ```

use anstyle::Style;
use stash_config::AnySourceConfig;
use stash_daemon::control::{SourceState, SourceStatus, ToolInfo};
use stash_daemon::home::StashHome;
use stash_daemon::{ControlClient, ControlError};

use super::status::source_line;
use crate::ToolListArgs;
use crate::output::out;

pub fn run(args: ToolListArgs, home: &StashHome) -> i32 {
    // Like `search`, this asks a serving mount, so it never starts a daemon.
    let client = ControlClient::new(home.control_socket());
    match client.tools(args.name.clone(), args.source.clone()) {
        Ok(tools) => {
            // The daemon refuses `--source` of a source that did not start,
            // so only the list of the whole mount asks for the sources.
            let sources = match &args.source {
                Some(_) => Vec::new(),
                None => match client.status(args.name.clone()) {
                    Ok(status) => status.sources,
                    Err(error) => {
                        tracing::warn!(
                            "could not read the sources of mount {:?}: {error}",
                            args.name
                        );
                        Vec::new()
                    }
                },
            };
            let (lines, code) = not_started(&tools, &sources);
            for line in lines {
                tracing::warn!("{line}");
            }
            out!("{}", listing(&tools, &args.name, args.source.as_deref()));
            code
        }
        Err(ControlError::NoDaemon(_)) => {
            tracing::error!(
                "no mount {:?} is being served: the daemon is not running",
                args.name
            );
            1
        }
        Err(error) => {
            tracing::error!("{error}");
            1
        }
    }
}

/// One line for each source that did not start, as `stash status` words it,
/// and the exit status. It is 1 when no tool is listed and a source of a kind
/// that has tools ([`AnySourceConfig::has_tools`]) did not start: "no tools"
/// then means that a server is down.
fn not_started(tools: &[ToolInfo], sources: &[SourceStatus]) -> (Vec<String>, i32) {
    let failed: Vec<&SourceStatus> = sources
        .iter()
        .filter(|status| matches!(status.state, SourceState::Failed { .. }))
        .collect();
    let down = failed
        .iter()
        .any(|status| AnySourceConfig::has_tools(&status.kind));
    let lines = failed
        .iter()
        .map(|status| source_line(status, Style::new()))
        .collect();
    (lines, i32::from(tools.is_empty() && down))
}

/// The description of a tool that has none, so that each row keeps three
/// columns.
const NO_DESCRIPTION: &str = "(none)";

/// A table with a header, as `stash ls` prints: one line for each tool,
/// with its `<source>/<tool>` address, its description, and its schema file.
/// With no tool, one line says so.
fn listing(tools: &[ToolInfo], mount: &str, source: Option<&str>) -> String {
    if tools.is_empty() {
        return match source {
            Some(source) => format!("{source} has no tools\n"),
            None => format!("mount {mount} has no tools\n"),
        };
    }
    let rows: Vec<[String; 3]> = tools
        .iter()
        .map(|tool| {
            [
                format!("{}/{}", tool.source, tool.tool),
                tool.description
                    .as_deref()
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .unwrap_or(NO_DESCRIPTION)
                    .to_string(),
                tool.schema_file.clone(),
            ]
        })
        .collect();
    const HEADERS: [&str; 3] = ["TOOL", "DESCRIPTION", "SCHEMA"];
    // `format!` pads by characters, so a description with `…` lines up.
    let mut widths = HEADERS.map(|header| header.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: [&str; 3]| {
        format!(
            "{:<w0$}  {:<w1$}  {}\n",
            cells[0],
            cells[1],
            cells[2],
            w0 = widths[0],
            w1 = widths[1],
        )
    };
    std::iter::once(line(HEADERS))
        .chain(rows.iter().map(|row| line([&row[0], &row[1], &row[2]])))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(source: &str, name: &str, description: Option<&str>) -> ToolInfo {
        ToolInfo {
            source: source.to_string(),
            tool: name.to_string(),
            description: description.map(str::to_string),
            schema_file: format!("/tmp/stash/mcp/{source}/_tools/{name}.json"),
        }
    }

    #[test]
    fn each_tool_is_one_row_under_a_header_with_its_address_description_and_file() {
        let tools = [
            tool("issues", "search_issues", Some("Find issues by text…")),
            tool("issues", "get_issue", None),
        ];

        assert_eq!(
            listing(&tools, "team", None),
            "TOOL                  DESCRIPTION           SCHEMA\n\
             issues/search_issues  Find issues by text…  /tmp/stash/mcp/issues/_tools/search_issues.json\n\
             issues/get_issue      (none)                /tmp/stash/mcp/issues/_tools/get_issue.json\n"
        );
    }

    #[test]
    fn a_tool_with_no_description_or_only_spaces_shows_none() {
        let tools = [tool("web", "WebSearch", Some("  \n "))];

        let listing = listing(&tools, "team", None);

        assert!(listing.contains("web/WebSearch  (none)  "), "{listing}");
    }

    fn source(name: &str, kind: &str, failed: Option<&str>) -> SourceStatus {
        SourceStatus {
            name: name.to_string(),
            kind: kind.to_string(),
            state: match failed {
                Some(reason) => SourceState::Failed {
                    reason: reason.to_string(),
                },
                None => SourceState::Ok,
            },
        }
    }

    #[test]
    fn a_mount_whose_every_source_failed_names_each_and_exits_1() {
        let sources = [
            source("bad", "mcp", Some("service unavailable\n(exited)")),
            source("web", "gateway.web-search", Some("down")),
        ];

        assert_eq!(
            not_started(&[], &sources),
            (
                vec![
                    "bad (mcp): not started (service unavailable (exited))".to_string(),
                    "web (gateway.web-search): not started (down)".to_string()
                ],
                1
            )
        );
    }

    #[test]
    fn a_failed_source_beside_a_listed_tool_is_named_and_the_list_exits_0() {
        let tools = [tool("good", "search", None)];
        let sources = [
            source("good", "mcp", None),
            source("bad", "mcp", Some("down")),
        ];

        assert_eq!(
            not_started(&tools, &sources),
            (vec!["bad (mcp): not started (down)".to_string()], 0)
        );
    }

    #[test]
    fn a_failed_source_of_a_kind_with_no_tools_is_named_and_the_list_exits_0() {
        let sources = [source("memory", "agentcore-memory", Some("no credentials"))];

        assert_eq!(
            not_started(&[], &sources),
            (
                vec!["memory (agentcore-memory): not started (no credentials)".to_string()],
                0
            )
        );
    }

    #[test]
    fn a_mount_whose_sources_started_with_no_tools_names_none_and_exits_0() {
        assert_eq!(
            not_started(&[], &[source("issues", "mcp", None)]),
            (Vec::new(), 0)
        );
    }

    #[test]
    fn a_mount_or_a_source_with_no_tools_says_so() {
        assert_eq!(listing(&[], "team", None), "mount team has no tools\n");
        assert_eq!(
            listing(&[], "team", Some("memory")),
            "memory has no tools\n"
        );
    }
}
