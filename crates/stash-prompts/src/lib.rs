//! The text that Stash gives an agent, other than the files of a kind's
//! records. Each constant is one file under `templates/`, or the files of the
//! steering, so the words change with no change to the code. `README.md` lists
//! each template and where the agent sees it.

pub use minijinja::{Error, Value, context};

/// The files of the steering block that `attach` writes between the markers.
const STEERING: [(&str, &str); 13] = [
    (
        "steering.md.j2",
        include_str!("../templates/steering/steering.md.j2"),
    ),
    ("cli.md.j2", include_str!("../templates/steering/cli.md.j2")),
    ("mcp.md.j2", include_str!("../templates/steering/mcp.md.j2")),
    (
        "langgraph.md.j2",
        include_str!("../templates/steering/langgraph.md.j2"),
    ),
    (
        "mount.md.j2",
        include_str!("../templates/steering/mount.md.j2"),
    ),
    (
        "sources.md.j2",
        include_str!("../templates/steering/sources.md.j2"),
    ),
    (
        "search.md.j2",
        include_str!("../templates/steering/search.md.j2"),
    ),
    (
        "tools.md.j2",
        include_str!("../templates/steering/tools.md.j2"),
    ),
    (
        "notes_local.md.j2",
        include_str!("../templates/steering/notes_local.md.j2"),
    ),
    (
        "notes_remote.md.j2",
        include_str!("../templates/steering/notes_remote.md.j2"),
    ),
    (
        "written.md.j2",
        include_str!("../templates/steering/written.md.j2"),
    ),
    (
        "note_taking.md.j2",
        include_str!("../templates/steering/note_taking.md.j2"),
    ),
    (
        "rules.md.j2",
        include_str!("../templates/steering/rules.md.j2"),
    ),
];

/// The `instructions` of the `stash mcp` server.
pub const MCP_INSTRUCTIONS: &str = include_str!("../templates/mcp/instructions.md.j2");
/// The description of the `search` tool of `stash mcp`.
pub const MCP_SEARCH: &str = include_str!("../templates/mcp/search.md.j2");
/// The input schema of the `search` tool of `stash mcp`, as JSON.
pub const MCP_SEARCH_SCHEMA: &str = include_str!("../templates/mcp/search.schema.json");
/// The description of the `save_note` tool of `stash mcp`.
pub const MCP_SAVE_NOTE: &str = include_str!("../templates/mcp/save_note.md.j2");
/// The input schema of the `save_note` tool of `stash mcp`, as JSON.
pub const MCP_SAVE_NOTE_SCHEMA: &str = include_str!("../templates/mcp/save_note.schema.json");
/// The description of the `status` tool of `stash mcp`.
pub const MCP_STATUS: &str = include_str!("../templates/mcp/status.md.j2");
/// The input schema of the `status` tool of `stash mcp`, as JSON.
pub const MCP_STATUS_SCHEMA: &str = include_str!("../templates/mcp/status.schema.json");

/// The `SessionStart` digest: what the mount holds now.
pub const SESSION_DIGEST: &str = include_str!("../templates/session_start/digest.md.j2");
/// The `SessionStart` line that names the folder of the notes of this
/// session, once the folder holds a note.
pub const SESSION_POINTER: &str = include_str!("../templates/session_start/pointer.md.j2");
/// The `SessionStart` lines that list the notes of earlier sessions on a mount
/// with local notes: the topic and the first line of each.
pub const NOTES_DIGEST: &str = include_str!("../templates/session_start/notes_digest.md.j2");

/// The request for a note that a checkpoint gives the agent.
pub const CHECKPOINT: &str = include_str!("../templates/notes/checkpoint.md.j2");
/// The first sentence of [`CHECKPOINT`]. A reader finds it to leave the
/// request out of the turns, so it is plain text with no line end.
pub const CHECKPOINT_START: &str = include_str!("../templates/notes/checkpoint_start.txt");
/// The structure of a note: its title line, then the four sections of the
/// note schema. It is plain text with no line end, because the steering shows
/// it and the user guide shows it word for word.
pub const NOTE_BODY: &str = include_str!("../templates/notes/note_body.md");

/// The `_sources/<name>.md` page of a source that started.
pub const SOURCE_PAGE: &str = include_str!("../templates/sources/page.md.j2");
/// The `_sources/<name>.md` page of a source that did not start.
pub const FAILED_SOURCE_PAGE: &str = include_str!("../templates/sources/failed_page.md.j2");
/// The lines of the `local` source on its `_sources` page.
pub const LOCAL_SOURCE: &str = include_str!("../templates/sources/local.md.j2");
/// The lines of a `gateway.aws-context` source on its `_sources` page: how to
/// write a search, and what one search can do.
pub const AWS_CONTEXT_SOURCE: &str = include_str!("../templates/sources/aws_context.md.j2");
/// The lines of a `gateway.web-search` source on its `_sources` page: what a
/// search prints, and what the file of each hit holds.
pub const WEB_SEARCH_SOURCE: &str = include_str!("../templates/sources/web_search.md.j2");

/// Render `template` with the names in `context`. A name that the template uses
/// and the caller does not pass is an error, not an empty string in the text
/// that the agent reads.
pub fn render(template: &str, context: Value) -> Result<String, Error> {
    let mut env = environment();
    env.add_template("template", template)?;
    env.get_template("template")?.render(context)
}

/// Render the steering block with the names in `context`. Its `via` is `cli`
/// `mcp`, or `langgraph`, and selects the file of words that the blocks use.
pub fn steering(context: Value) -> Result<String, Error> {
    let mut env = environment();
    for (name, source) in STEERING {
        env.add_template(name, source)?;
    }
    env.get_template("steering.md.j2")?.render(context)
}

fn environment() -> minijinja::Environment<'static> {
    let mut env = minijinja::Environment::new();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_steering_call_surface_sets_the_same_names() {
        let names = |file: &str| {
            let (_, words) = STEERING.iter().find(|(name, _)| *name == file).unwrap();
            let mut names: Vec<&str> = words
                .split("{%")
                .filter_map(|tag| {
                    let tag = tag.trim_start_matches('-').trim_start();
                    let rest = tag
                        .strip_prefix("set ")
                        .or_else(|| tag.strip_prefix("macro "))?;
                    rest.split(|c: char| !c.is_alphanumeric() && c != '_')
                        .next()
                })
                .collect();
            names.sort_unstable();
            names
        };
        assert!(!names("cli.md.j2").is_empty());
        assert_eq!(names("cli.md.j2"), names("mcp.md.j2"));
        assert_eq!(names("cli.md.j2"), names("langgraph.md.j2"));
    }

    #[test]
    fn only_the_skeleton_of_the_steering_chooses_its_blocks() {
        let choices = [
            "include",
            "import",
            "if extraction",
            "if writes",
            "if notes_remote",
            "if via",
        ];
        for (name, block) in STEERING
            .iter()
            .filter(|(name, _)| *name != "steering.md.j2")
        {
            for tag in block.split("{%").skip(1) {
                let tag = tag.trim_start_matches('-').trim_start();
                for choice in choices {
                    assert!(!tag.starts_with(choice), "{name} holds {choice:?}");
                }
            }
        }
    }

    #[test]
    fn the_plain_text_files_have_no_line_end_that_their_readers_would_see() {
        for (name, text) in [
            ("CHECKPOINT_START", CHECKPOINT_START),
            ("NOTE_BODY", NOTE_BODY),
        ] {
            assert!(!text.ends_with('\n'), "{name} must not end with a line end");
        }
    }

    #[test]
    fn a_template_name_that_the_code_does_not_pass_is_an_error() {
        let context = || context! { mount => "/tmp/stash", name => "demo" };
        assert!(render("{{ mount }} {{ name }}", context()).is_ok());
        assert!(
            render("{{ mount }} {{ not_passed }}", context()).is_err(),
            "an unknown name must fail the render, not write an empty string"
        );
    }
}
