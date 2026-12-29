# stash-cli

Read the root `AGENTS.md` first. Every verb, flag, and exit code here is on the
STOP table.

Modules: `args`, `bootstrap` (spawn, wait, locks), `output`, `logging` (the
one `tracing` subscriber of the process), `harness` (where each harness keeps
the files that `attach` writes, their hooks, and the `stash mcp` server), and
one module per command under `commands/` (`detach` is in `attach.rs`).

## What the CLI deliberately lacks

Do not add these:

- **`harnesses` carries no paths**, only the name of each harness:
  each harness owns where its files go (`MountConfig::harnesses`).

## The hook

`capture` and `ingest_batch` (`commands/hook.rs`) send the turn to the daemon
(`Capture`, `Ingest`), which writes it into the queue of the mount, so a hook
and a `delete` never race on a file. The exit code tells whether the mount was
meant to capture the turn
([why](../../docs/design/decisions.md#a-hook-never-exits-2)):

- **0**: the daemon queued it; the mount is pending
  (`a_pending_mount_captures_nothing_and_its_hook_exits_0`); or the mount is
  read-only (`a_read_only_mount_captures_the_turn_for_its_read_tracker_and_its_hook_exits_0`).
- **1**: no daemon runs (`a_hook_with_the_daemon_stopped_exits_1_and_starts_no_daemon`);
  `--name` is missing or names no mount; or a mount with a writer cannot write
  the turn (`a_turn_that_the_queue_cannot_write_fails_only_for_a_mount_with_a_writer`).
  An ingest that cannot be written exits 1 also with no writer
  (`an_ingest_that_the_queue_cannot_write_fails_also_on_a_mount_with_no_writer`).
- **Kiro**: a failed capture hook exits 0 (`failure_code`,
  `a_failed_capture_hook_for_kiro_exits_0_and_logs_why`).

When a note is due:

- the tool-end hook of Claude Code and Codex prints the request as
  `additionalContext`, and exits 0
  (`the_tool_end_hook_gives_a_due_request_as_additional_context_on_claude_and_codex`);
- the Kiro capture hook prints it on standard error, and exits 1
  (`the_capture_hook_prints_the_request_for_kiro`);
- the ingest hook of an integration prints it as plain text, and exits 0
  (`the_ingest_hook_of_a_mount_with_no_writer_prints_the_request_when_a_note_is_due`).

## `delete`

The daemon owns the delete (`crates/stash-daemon/AGENTS.md`). The CLI part:

- Without `--remove-data`, it counts nothing. With it, it counts the unsent
  writes in `streams/` (`UnsentWrites::count`) before it asks; a count that
  fails refuses before the request
  (`delete_yes_with_a_writer_folder_that_cannot_be_read_refuses_before_it_asks_the_daemon`).
- A "y" sends `Force::Failed` when a failed write stays in a writer's
  `terminal/` or `redrive/`, and `Force::No` otherwise. Only `--force` sends
  `Force::All`, which also discards the queued writes. `--force` requires
  `--remove-data` (`delete_takes_force_only_with_remove_data`).
  `--yes --remove-data` refuses while a failed write stays, and names `--force`
  (`yes_with_unsent_writes_refuses_and_names_force`).
- Only after a `Deleted` reply does it remove the hook entries of the
  workspaces that the reply names (`attach::uninstall_workspace`), so a refused
  delete changes no workspace
  (`a_refused_delete_leaves_the_hooks_and_steering_of_each_workspace`). A hook
  file that it cannot change gets a warning, and the mount is still deleted.
  The reply wait is `REPLY_WAIT`.

## Attach layouts

A harness file location changes only in `files` (`harness.rs`). Two files
differ between a workspace and the user home: the steering file (`CLAUDE.md` at
a workspace root is the instructions of that project), and Claude's MCP
servers. A global attach does not write `~/.claude.json`, because Claude
rewrites it; the `claude` CLI adds the server
(`each_harness_names_its_mcp_config_and_a_global_claude_has_its_user_config`).

`attach` records its time in the route (`attached_at`); see
`crates/stash-sync/AGENTS.md` ("A workspace sends a mount only the turns from
its attach onward").

## The `SessionStart` digest

`attach --global` installs into the harness's own home and registers the global
route (`Scope::Global`), but a workspace exists only once a session does. So
each harness also gets `hook --name <mount> --event session-start --source
<harness>`. It reports the session's `cwd`, asks for the warm-up of its `--name` mount, and
prints the notes pointer (`notes_pointer`), the `MountMap`, and the notes of
earlier sessions (`notes_digest`) in the context channel of the harness
(`session_context`). An agent that cannot tell a warm
tree from an empty one asks again for what is cached.

- **The digest maps what the mount holds now**, from `hydration::current`: each
  source's file count and fullest folders, and the keywords of the files that
  the agent used last, for the mount and each folder that they set apart. A
  source with no files is "nothing loaded yet"; with no source, `digest_text`
  prints nothing.
- **The text is capped**, because the session pays for it before the agent asks
  anything: `FAILURES_NAMED`, `NOTE_LINE_CHARS`, and `MAX_CONTEXT_BYTES`
  (`commands/hook.rs`); `FOLDERS_NAMED`, `FOLDER_DEPTH`, `RECENT_FILES`,
  `MOUNT_WORDS`, and `FOLDER_WORDS` (the daemon's `hydration`).
  `MAX_CONTEXT_BYTES` caps the pointer, the digest, and the notes digest; each
  gets what the parts before it leave (`digest_budget`). The steering
  block that `--source strands` prints first is capped by `MAX_SOURCE_LINE`,
  `TOOLS_NAMED`, and `TOOLS_NAMED_FOR_CALLS` (`commands/attach.rs`).
- **Claude and Codex keep each hook under its event key**, so their three hooks
  are added and removed separately. Stash finds its own hook by `--event` and
  `--name`, with any mount or binary path (`is_ours`,
  `a_hook_is_ours_for_its_own_event_with_any_mount_or_binary_path`,
  `a_codex_workspace_attach_writes_both_hooks_and_detach_keeps_each_other_entry`).
  Stash owns the whole Kiro hook file, so `add_hooks` writes both hooks in it
  (`a_kiro_workspace_attach_writes_the_hook_file_and_detach_deletes_it`).
- **Framework integrations.** A LangGraph or Strands app has no stdin,
  attached harness workspace, steering file, or harness transcript, so `--source langgraph` and
  `--source strands` do no warm-up and print no pointer. Each prints the
  steering block (`attach::steering_block`, with the notes folder in the mount
  point) and then `digest_text` and `notes_digest`, as plain text for the system prompt
  (`integration_session_context`,
  `a_strands_session_start_prints_the_steering_and_the_digest_as_plain_text`).
  A LangGraph caller can give `--virtual-workspace-root`; the hook then returns
  versioned JSON with the physical workspace, physical mount, displayed mount,
  and steering rendered for that displayed mount
  (`a_langgraph_virtual_workspace_maps_the_mount_and_context`).

The daemon side of hydration is in `crates/stash-daemon/AGENTS.md`
("Hydration").
