# stash-prompts

This crate holds the text that Stash gives an agent. Each file under
`templates/` is one [minijinja](https://docs.rs/minijinja) template or one plain
file, and `src/lib.rs` gives it one constant. To change the words, edit the
file.

`render` fails on a name that the caller does not pass
(`a_template_name_that_the_code_does_not_pass_is_an_error`). The tests of each
caller pin the text that the agent gets.

## Where the agent sees each template

| file | the agent sees it | caller |
|---|---|---|
| `templates/steering/` | in the steering block that `stash attach` writes for a coding harness, or in the session context that a Strands or LangGraph integration adds to its agent | `stash-cli` `commands/attach.rs`, `commands/hook.rs` |
| `templates/session_start/digest.md.j2` | at the start of a session: what the mount holds now | `stash-cli` `commands/hook.rs` |
| `templates/session_start/pointer.md.j2` | at the start of a session, with `[extraction]`, once the session has a note: the folder of its notes | `stash-cli` `commands/hook.rs` |
| `templates/session_start/notes_digest.md.j2` | at the start of a session, on a mount with local notes, once another session has a note: the topic and the first line of each | `stash-cli` `commands/hook.rs` |
| `templates/mcp/instructions.md.j2` | as the `instructions` of the `stash mcp` server | `stash-cli` `commands/mcp.rs` |
| `templates/mcp/search.md.j2`, `search.schema.json` | as the `search` tool of `stash mcp` | `stash-cli` `commands/mcp.rs` |
| `templates/mcp/save_note.md.j2`, `save_note.schema.json` | as the `save_note` tool of `stash mcp` | `stash-cli` `commands/mcp.rs` |
| `templates/mcp/status.md.j2`, `status.schema.json` | as the `status` tool of `stash mcp` | `stash-cli` `commands/mcp.rs` |
| `templates/notes/checkpoint.md.j2`, `checkpoint_start.txt` | in a turn, when a checkpoint asks for a note | `stash-sync` `notes.rs` |
| `templates/notes/note_body.md` | in the steering block, as the structure of a note | `stash-cli` `commands/attach.rs` |
| `templates/sources/page.md.j2` | in `_sources/<name>.md`, for each source that started | `stash-daemon` `source_pages.rs` |
| `templates/sources/failed_page.md.j2` | in `_sources/<name>.md`, for each source that did not start | `stash-daemon` `source_pages.rs` |
| `templates/sources/local.md.j2` | in `_sources/<name>.md` of the `local` source | `stash-backend-local` |
| `templates/sources/aws_context.md.j2` | in `_sources/<name>.md` of a `gateway.aws-context` source: how to write a search, what one search can do, and the agent context id for each other tool that takes one | `stash-backend-gateway` `aws_context.rs` |
| `templates/sources/web_search.md.j2` | in `_sources/<name>.md` of a `gateway.web-search` source: what a search prints, and what the file of each hit holds | `stash-backend-gateway` `web_search.rs` |

## The blocks of the steering

`steering/steering.md.j2` lists the blocks of the steering in order. It is the
only file that chooses which blocks go in: `notes_remote.md.j2` when a source
takes notes, or else `notes_local.md.j2` only with `[extraction]`, `written.md.j2` only when a source
writes the session back, and `note_taking.md.j2` only with `[extraction]`
(`only_the_skeleton_of_the_steering_chooses_its_blocks`). The words that change
with how the agent calls Stash are in `cli.md.j2`, `mcp.md.j2`, and
`langgraph.md.j2`, under the same names
(`each_steering_call_surface_sets_the_same_names`). The LangGraph words name
the native tools that its middleware registers; the other files name CLI or
MCP operations. A block uses the selected words as `{{ call.<name> }}`, for
example `{{ call.how_to_search }}`. To add a block, add its file, name it in
`STEERING` in `src/lib.rs`, and include it in `steering.md.j2`.

## Templates of the records of each kind

Each kind keeps the templates of its own records, because the kind gives the
fields ([why](../../docs/design/decisions.md#a-kind-turns-a-response-into-data)). Each
kind has a body (`*.md.j2`), which is the file in the mount, and a preview
(`*.preview.j2` or `preview.j2`), which a search hit and the digest show.

| kind | templates |
|---|---|
| a memory record of any kind | `crates/stash-backend/templates/memory/` |
| `agentcore-memory` | `crates/backends/agentcore-memory/templates/` |
| `gateway.aws-context` | `crates/backends/gateway/templates/aws-context/` |
| `gateway.bedrock-knowledge-bases` | `crates/backends/gateway/templates/knowledge-base/` |
| `gateway.web-search` | `crates/backends/gateway/templates/web-search/` |
| `plugin` | `crates/backends/plugin/templates/` |

## Text that is not here

- The steering markers, `<!-- BEGIN/END strands-stash -->`
  (`STEERING_BEGIN` and `STEERING_END` in `stash-daemon` `workspace.rs`).
  `detach` finds the block by them.
- The text that an MCP server or a plugin gives for its own tools. Stash shows
  it as the server gives it.
- Error messages and the output of the CLI.
