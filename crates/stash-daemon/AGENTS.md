# stash-daemon

Read the root `AGENTS.md` first.

## Modules

`daemon` (startup and shutdown); `home` (the paths of both roots, their locks,
and the cleanup of the control root); `configuration` (the config catalog);
`state` (`DaemonState`: the mounts and the workspace routes); `registry`
(`RegistryActor`: create, bind, delete, routes, and `restore`; the only writer
of `daemon.state` and `usage-analytics/state.json`; the facts that a usage ping
counts, `RegistryActor::usage_facts`, while `usage_ping::decide` takes the
integrations of a due ping from `state.json`); `update` (the disk steps of
`stash update`, which the registry runs after it stops the mount for `Update`);
`mount` (one actor for each mount); `notes` (`NoteSave` under the `files`
lock); `sources` (how each source starts, from the list of kinds in
`stash-config`, and the local store); `search`; `tools`; `hydration`;
`source_pages` (the `_sources` pages, and the `_tools/` schema file of each
tool that a source can call); `workspace`; `runtime` (the AgentCore Runtime
session home); `reads` (the reads of `ReadDetector` under the index lock, and
the read counter); `telemetry`; `usage_analytics` (whether the data root sends
usage analytics: `UsageState`, which the registry owns); `usage_ping` (the ping
task); and `control` (the socket protocol, client, and server).

## Invariants

- **The registry is one task.** Each create, bind, delete, update
  (`RegistryActor::update`), route change, hook turn, note save
  (`Registry::note_saved`), usage analytics report (`Registry::usage_analytics`),
  and ping check (`Registry::usage_schedule`) goes through its inbox, one at a
  time, so a wait inside `RegistryActor::handle` blocks all of them. A search, a
  tool call, or a status goes to the published mounts and the mount actor, and
  never waits for the registry
  (`a_search_goes_to_the_actor_of_its_mount_and_its_hits_are_on_disk`). `commit`
  saves `daemon.state` before it changes the state in memory.
- **The registry keys mounts by name.** `claimant` compares canonical mount
  points (`two_mounts_cannot_serve_one_directory`). At `create` of a mount that
  `daemon.state` does not record, `nested` also refuses a mount point inside or
  around another one
  (`a_mount_point_inside_or_around_another_mount_is_refused_and_a_sibling_is_not`).
  A restore keeps a nested pair that `daemon.state` records
  (`a_nested_pair_that_daemon_state_records_is_restored_whole`), and `remove`
  keeps the files of the inner mount
  (`the_data_of_a_mount_that_holds_another_mount_is_not_removed`).
- **A `mount_point` cannot overlap the data root**, or a projected tree could
  delete the catalog. `stash_core::paths::canonical` checks it for a path that
  need not exist yet
  (`a_folder_with_no_config_is_no_mount_and_state_cannot_be_projected`).
- **A pending mount** (`pending_config_resolution`) claims its name and its
  effective mount point: on AgentCore Runtime the session-selected mount, and
  elsewhere the authored one. A restart derives pending again from
  `config.toml`, `bindings.json`, and the Runtime session metadata, so no flag
  can drift. Template rules: `crates/stash-config/AGENTS.md`.
- **`RegistryActor::restore`** starts each mount that `daemon.state` records,
  and finishes each record with `removing: true`
  (`the_next_daemon_finishes_a_delete_that_passed_its_last_count`;
  [why](../../docs/design/decisions.md#a-mount-does-not-outlive-its-daemon)).
- **A mount actor stops in one order:** it refuses its queued commands ("is
  stopping"), joins its tasks, retires its recorder, ends its sync engine, takes
  the `Index`, and aborts its refresh. So the writers end before the registry
  removes the folder
  (`a_daemon_stop_reaches_the_sync_engine_before_the_registry_sends_a_stop`,
  `an_actor_that_is_aborted_still_ends_its_sync_engine`,
  `an_aborted_actor_leaves_no_recorder_and_the_name_can_start_again`). The stop
  of an update (`MountCmd::StopAfterGrace`) gives its tasks `STOP_GRACE`; then
  `join_tasks` takes the `files` lock before it aborts them, so a disk step in
  flight ends first
  (`the_disk_step_of_a_call_that_the_grace_ends_finishes_before_the_update_applies`).
  Last, `stop_servers` ends each local server, so its new process finds no old
  one (`a_changed_local_server_has_exited_before_its_new_process_starts`).
- **A spawn that reaches a source keeps `.in_current_span()`.** Without it, the
  metrics of its calls go to no mount, and nothing fails
  (`a_task_spawned_without_the_mount_span_is_counted_as_unrouted`).
- **The sync queue of a mount is `mounts/<name>/`** (`streams/`, `writers/`),
  and its queue actor is apart from the mount actor. A turn for a mount folder that waits for its `create` is
  queued (`a_turn_for_the_folder_of_a_mount_that_waits_for_its_create_is_queued`).
  A queue write error fails the hook only for a mount with a writer
  (`a_turn_that_the_queue_cannot_write_fails_only_for_a_mount_with_a_writer`).
  A redrive never reaches another mount
  (`a_named_redrive_moves_only_that_mounts_records`).
- **`RegistryActor::delete`** holds the root invariant on `delete`. Without
  `--remove-data`, it forgets the mount and its routes in one commit, then stops
  the mount, and removes no file
  (`a_delete_that_keeps_the_data_leaves_the_files_and_the_folder_and_a_create_serves_them_again`).
  With it, it counts the unsent writes once and does not wait for a drain. It
  refuses unless `Force` names them: `Force::All` discards each write, and `Force::Failed` only the files in
  `terminal/` and `redrive/`
  (`a_delete_refuses_while_a_write_is_unsent_unless_it_is_forced`,
  `a_removal_of_kept_data_refuses_its_unsent_writes_unless_forced_and_then_removes_it`).
  Then it commits `removing: true`, stops the mount and its queue, removes the
  mount point whole (`stash_core::remove`) and `mounts/<name>/`, and forgets the
  mount and its routes in a final commit. The reply names the workspaces that were attached
  (`a_delete_forgets_the_mount_and_its_routes_and_names_its_workspaces`).
- **A workspace route names a recorded mount** (`set_workspace`). A workspace
  is attached to one mount until it is detached, and an attach again keeps the
  first `attached_at`. A detach first closes the streams of the workspace
  (`a_workspace_is_attached_to_one_mount_until_it_is_detached`,
  `a_detach_closes_the_sessions_of_the_workspace_in_its_mount`).

## Hydration

A mount is warm before the first turn of the agent. Three inputs fill it.

**The plan, at mount time.** Each kind builds a `HydrationPlan`
(`stash-backend`) in `Source::hydration_plan`. Its `steps` are listings,
searches, and tool calls (`Step::Invoke`).

- A planned tool call runs only when the source lists the tool as read-only
  (`ToolEntry::read_only`), because the plan runs at each start
  ([why](../../docs/design/decisions.md#a-plan-calls-only-read-only-tools),
  `a_planned_call_of_a_tool_that_is_not_read_only_is_reported_and_not_made`).
- A memory source builds its plan from its `prefetch` selectors. A selector
  with a `query` is a search. Without one, it lists records `from` a namespace,
  capped by `limit`, with an optional `where` filter (today `createdAt`, for
  example `now-7d`) that the server applies on the list and the retrieve verb.
- The default memory plan and its fixed profile searches are in agentcore-memory
  `hydration.rs` (`DEFAULT_LISTING_*`, `PROFILE_QUERIES`), so `prefetch = []`
  still warms the profile.

**At a restart**, a source starts from the records that the last run kept:
`crates/stash-core/AGENTS.md` ("A restart keeps what the manifest still holds").

**The prose of the workspace, after the mount is up.** `attach DIR` sends
`HydrateWorkspace` and does not wait. `workspace::queries_from` reads only the
root `*.md`/`*.txt` of the directory: no recursion, one truncated query per
file. It skips harness steering files and each file with the steering markers
(`harness_steering_files_are_skipped_by_name`). A detached task searches the
whole subtree of each source whose kind the `sources!` list marks `memory`, so
the text never goes to a web search (`a_warm_up_asks_each_memory_source_each_query`).
The hits go into the same tree. It is best effort: a failure means a colder
first turn, never a failed `attach`.

`hydration::current` builds the digest (`crates/stash-cli/AGENTS.md`) from the
`Index` when the hook asks, so it counts what later searches placed.
`Mount.hydration` keeps only the steps that failed at the start.
