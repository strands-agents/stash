# Decisions

Each entry records one architecture choice that constrains new code: what is
true, the strongest alternative and why it lost, and what the choice costs. The
[product tenets](product.md) say what Stash is for; each entry here agrees with
them.

An entry passes the bar in the `kd` skill: a real alternative exists, the choice
constrains future changes, the code cannot say it, and someone accepted a cost.
A choice that fails the bar goes in a comment at its owner, not here.

The code and its tests are the authority for behaviour. A change that makes the
statement or the cost of an entry false rewrites the entry in the same pull
request. Code and other documents link to each entry by its anchor, so do not
rename an anchor.

- [The daemon and its state](#the-daemon-and-its-state)
- [Mounts](#mounts)
- [Configuration](#configuration)
- [Harness integration](#harness-integration)
- [Hydration and search](#hydration-and-search)
- [Sources](#sources)

## The daemon and its state

<a id="the-daemon-is-the-only-writer-of-daemon-state"></a>
### The daemon is the only writer of `daemon.state`

The daemon writes the mounts and the workspace routes in `daemon.state`. The CLI
asks for each change over the control socket, for example `SetWorkspace`. A CLI
that writes the file under `command.lock` lost: that lock orders CLI commands
against each other, but not against the daemon, which rewrites the file on
`create` and `delete`.
**Cost:** a command that changes a route needs a running daemon.

<a id="liveness-is-the-daemon-lock"></a>
### Liveness is `daemon.lock`, not the socket

A process is alive while it holds `daemon.lock`. The daemon holds it until each
mount has stopped, so when `daemon stop` returns, no mount still changes its
projection. A check of the socket file lost, because the file stays after its
process stops.
`stopping_waits_for_the_process_lock_even_after_the_socket_is_gone` pins this.
**Cost:** a liveness check must open the lock, not only look for the socket.

<a id="an-unreadable-daemon-state-fails-the-daemon"></a>
### An unreadable or future-versioned `daemon.state` fails the daemon

`DaemonState::load` refuses a file that does not parse or whose version is not
`VERSION`, so the daemon does not start. A daemon that starts empty lost,
because an empty state forgets each mount and each attach with no message.
`an_unreadable_or_future_daemon_state_is_an_error_not_an_empty_state` pins this.
**Cost:** a binary cannot start on a data root of another version. Each
incompatible change to the record bumps `VERSION` and needs migration code.

<a id="resolve-both-roots-at-the-process-boundary"></a>
### Both roots are resolved one time, at the process boundary

`StashHome` resolves the data root and the control root one time, at the start
of the process, and each subsystem gets `&StashHome` from its caller. A
subsystem that reads the environment for itself lost, because two readers can
find two roots.
**Cost:** each new subsystem takes a `StashHome` or a path from its caller. The
control socket is a Unix socket, and its transport is a STOP-table surface, so a
port to a platform with no Unix sockets is an interface change.

## Mounts

<a id="config-says-how-state-says-which"></a>
### `config.toml` says how a mount is configured, and `daemon.state` says which mounts exist

`create <name>` makes a mount exist, and `RegistryActor::restore` reads
`daemon.state` at start, not the config directory. A daemon that mounts each
config on disk lost, because then a file that a person wrote by hand mounts
itself.
**Cost:** to bring up a mount, a person runs `create`, also when its config is
already on disk.

<a id="a-mount-does-not-outlive-its-daemon"></a>
### A mount does not serve past its daemon

`daemon stop` ends the serving and sync tasks of each mount, and keeps its
record in `daemon.state` and its owned projection. The next start restores it as
after a crash. Only state that the daemon cannot make again is durable: the
record, the config, the bindings, the projection manifest, the search log, the
queues, and the notes. The start makes clients, the index, timers, and sync tasks
again. A record of live objects lost, because they do not survive a process.
**Cost:** `daemon stop` does not free the projection; `delete` forgets a mount,
and `delete --remove-data` also removes its files.

<a id="create-is-an-idempotent-ensure"></a>
### `create` is an idempotent ensure

`create` fingerprints the config (`configuration_fingerprint`). A `create` with
the same fingerprint joins the existing mount, and a different one is refused,
also after a delete that kept the data. A `create` that replaces the config
lost, because a retry of a harness would then restart a serving mount.
`a_create_of_a_mount_that_exists_is_an_ensure_and_another_config_is_refused`
pins this.
**Cost:** a config change goes through `stash update`. `update` refuses
`mount_point`, `cache_max_bytes`, and `[telemetry]`, so a change of one of them
needs `delete --remove-data`, which also removes the notes.

<a id="delete-drains-or-refuses"></a>
### `delete` keeps the data unless it is told to remove it, and a removal refuses to discard an unsent write

The daemon runs `delete`. `DeleteData::Keep` forgets the mount and its routes,
and keeps its files and `mounts/<name>/`. `DeleteData::Remove` refuses while an
unsent write remains that its `Force` does not name. Then it commits
`removing` in `daemon.state` before it removes a file, so the next daemon
finishes a removal that a stop cut short. A delete that drops unsent writes
lost, because the queue is their only copy.
**Cost:** kept data stays until someone removes it. A removal takes each file in
the mount point, also the files of the user.

<a id="an-update-stops-and-starts-only-its-mount"></a>
### An update stops and starts only its mount

`RegistryActor::update` stops only the actor of that mount, applies the new
config, and starts the mount again, as one registry request. The other mounts
serve during it. A restart of the whole daemon lost: it stops each mount, and
the new daemon takes the environment of the shell that ran `update`. A staged
update with a journal lost, because it needs skip points in the cursors.
**Cost:** each other registry request, such as a hook or `create`, waits for the
update. A call in flight gets `STOP_GRACE`, then fails. The failed writes of a
kind that stops or moves go to `dequeued/` with no question, unlike
[`delete`](#delete-drains-or-refuses).

<a id="a-mount-that-dies-becomes-failed"></a>
### A mount that dies becomes `failed`, and it is not removed

The registry keeps a mount that stops on its own, in `MountState::Failed`, with
its reason, so `status` can tell why it does not serve. A registry that removes
the mount lost, because the reason goes with it.
`a_failed_mount_says_why_and_a_delete_removes_it` pins this.
**Cost:** a failed mount holds its name and its mount point until `delete`. A
`create` of a failed mount is refused, and names `delete`.

<a id="projection-ownership-is-durable"></a>
### Projection ownership is durable before Stash changes a path

`mounts/<name>/projection.json` lists each file that the mount wrote, with its
SHA-256. Stash removes or replaces a file only while its bytes match the
manifest. A file that someone else made or changed is theirs, and Stash leaves
it. The manifest takes the new digest before the write, so a crash leaves each
file Stash's or gone. A mount that owns its whole mount point lost, because it
deletes the files of the user.
It holds the tenet [Stash changes only what it wrote](product.md#stash-changes-only-what-it-wrote).
**Cost:** each write saves the whole manifest, and each start hashes each file.
Only `delete --remove-data` removes a file that Stash does not own.

## Configuration

<a id="template-variables-are-bound-once"></a>
### A template is text until its last value, and a value is fixed when the mount starts

A config with unbound `${...}` variables stays text, in the
`pending_config_resolution` state, until `bind` gives its last value. Then Stash
reads the config into its types and checks all of it. Until the mount starts, a
new value replaces the old one. After the start, each value is fixed
(`a_value_is_bound_once_and_a_bind_names_only_variables_of_the_config`).
Checking a template into its types at `create` lost, because a field with its
own format check, such as `arn`, refuses the `${...}` text.
**Cost:** a typo in a templated config shows only at the last bind. Then the
user deletes the mount and creates it again. Do not add a pending flag:
`config.toml` and `bindings.json` give that state.

<a id="the-config-version-goes-up-with-each-breaking-change"></a>
### A config file can name its version, and the version goes up with each breaking change

`CONFIG_VERSION` is the only config version that Stash reads. A file with no
`version` reads as the current version, and a file that names another version
fails at that line. From the 0.1 release, a schema change that an older file
cannot read raises `CONFIG_VERSION`. A migration reader for each old version
lost, because it is code that Stash must keep for each old version.
**Cost:** each bump makes each config that names a version fail until a person
writes it again.

<a id="a-source-signs-only-with-what-its-config-names"></a>
### A source signs only with what its config names

`auth = { sigv4 = { profile = "x" } }` signs only as profile `x`, and never with
environment keys or instance metadata
(`a_named_profile_signs_with_its_own_keys_and_never_with_environment_keys`).
`sigv4 = {}` uses the default chain of the host. A source with no `auth` sends
no credential (`EndpointAuth::default`). The SDK default chain lost, because it
tries the environment first. Then two sources with two profiles can sign as one
identity, and a SigV4 default signs as whatever identity the host has.
**Cost:** each memory or Gateway source must name `auth = { sigv4 = {} }`. Do not
add a `role_arn` key: a profile assumes a role.

## Harness integration

<a id="attach-never-starts-a-daemon"></a>
### `attach` and `detach` need a running daemon, and they never start one

`attach` and `detach` call `require_daemon` before they touch a harness file. A
refusal leaves the workspace as it was. An implicit start lost, because a daemon
start also brings up each mount, and a workspace command must not do that as a
side effect.
**Cost:** a user runs `daemon start` before the first `attach`.

<a id="a-hook-never-exits-2"></a>
### A hook never exits 2

Some harnesses read exit 2 as "stop the turn", and a failed hook must not stop
the agent. So `main` parses with `Cli::try_parse`, because `Cli::parse` exits 2
on a parse failure. A hook exits 0 when the mount was not meant to capture the
turn. It exits 1 when the mount was meant to capture the turn and the hook could
not. `hook::failure_code` gives the exceptions for each harness. For example,
Kiro reads exit 1 from a `Stop` hook as "keep working".
It holds the tenet [a failure never stops the agent](product.md#a-failure-never-stops-the-agent).
**Cost:** the agent continues and the turn is lost. Only the log line tells why.

<a id="a-workspace-sends-a-mount-only-the-turns-from-its-attach-onward"></a>
### A workspace sends a mount only the turns from its attach onward

`attach` records `attached_at` in the workspace route, in whole seconds rounded
up. The capture drops each transcript entry that is older than the attach time
of the most specific route that holds the session's `cwd`
(`Routes::attached_since`). This applies also when the session already has a
cursor. Two alternatives lost. Sending the whole session again sends each
earlier turn to two memories. Giving the new mount the old cursor joins two
queues that must stay separate.
**Cost:** the bound depends on the transcript timestamps. An entry with no
timestamp is sent. An entry written later in the second of the attach goes to
neither mount.

<a id="the-steering-block-is-generated"></a>
### The steering block is generated, and the text outside it belongs to the customer

`attach` rewrites the text between `<!-- BEGIN/END strands-stash -->`
(`STEERING_BEGIN`) each time, and keeps each byte outside the markers. `detach`
removes only the block (`detach_removes_only_the_owned_steering_block`). A merge
of edits inside the block lost, because Stash cannot tell a user's edit from its
own old text.
**Cost:** an edit inside the markers is lost at the next `attach`.

<a id="the-notes-of-earlier-sessions-at-a-session-start"></a>
### At a session start, a mount with local notes lists the notes of earlier sessions

With `[extraction]` and no source with `write.notes`, the `SessionStart` text
ends with one line for each note of an earlier session: its topic and its first
line, oldest first, in the bytes of `MAX_CONTEXT_BYTES` that the pointer and the
digest leave
(`the_notes_digest_keeps_the_newest_notes_that_fit_and_never_only_its_header`).
So the agent learns what each note holds before its first command, and it opens
or greps only the notes that it needs. Commands in the steering that list the
notes, and an index file that the daemon writes, lost: the agent must run or
read them first.
**Cost:** the list can take the rest of the cap at each session start. A note
saved with no session is listed, but `cat …/*/<topic>.md` does not open it.

## Hydration and search

<a id="the-cache-budget-bounds-the-mount"></a>
### The cache budget bounds the mount: a file of a source exists only while it fits

The `Index` counts the bytes of each record and each tool-call snapshot
against `cache_max_bytes`. When a new file does not fit, the `Index` evicts
the files that were used least recently, and the same `Change` removes them
from the disk (`a_byte_cap_bounds_the_files_a_mount_holds`). Virtual files,
such as `_sources` pages and notes, do not count. The strongest alternative
kept each evicted path and dropped only its bytes. It lost, because then the
files on disk have no bound.
**Cost:** a path that an agent or a search showed can stop existing. An
evicted record comes back only through a new search. An evicted tool result
comes back only through a new call, which can act again.

A config refuses a `cache_max_bytes` under 10 MB (`CACHE_MAX_BYTES_MIN`,
`a_cache_max_bytes_below_10_mb_is_refused_and_10_mb_is_taken`). One file may
fill at most 25% of the budget, so a small budget refuses most tool results,
and `0` refuses each one. The user chose the floor over a refusal of only `0`
on 2026-11-25, because a budget of a few bytes loses the results in the same
way.
**Cost:** a mount whose stored config has less becomes `failed` when the
daemon restores it. `stash update` cannot change the value, so the user runs
`stash delete NAME --remove-data`, which also removes the notes of the mount,
and creates it again. The end-to-end tests of eviction fill 10 MB.

<a id="a-plan-calls-only-read-only-tools"></a>
### A hydration plan says what to fetch, and it calls only the tools that a source marks read-only

A `HydrationPlan` holds `Step::List`, `Step::Search`, and `Step::Invoke`
steps, and core runs each step through the capability of the source. The
kind's templates and the `Index` decide how a response becomes files. A
planned call runs only when the source marks the tool `ToolEntry::read_only`,
because the plan runs at each start
(`a_planned_call_of_a_tool_that_is_not_read_only_is_reported_and_not_made`).
A hydration method in each kind lost: a planned call and `stash tool call`
would then make their files in two ways.
**Cost:** the guard trusts the kind's code and the server's `readOnlyHint`,
and MCP calls that annotation only a hint. Each step adds calls at each start,
so a new step must show its value against
[the goal](product.md#the-goal-is-better-context-for-less).

<a id="a-local-mcp-server-is-a-command-that-each-mount-runs-as-its-own-child-process"></a>
### A child process of a source gets only the inherited variables and its own `env`

Each local `mcp` source runs its own server process in each mount, so no
state or crash crosses mounts or sources. The process gets only the variables
in `INHERITED` and its own `env` table
(`a_local_server_gets_only_the_inherited_variables_and_its_own_env`), as the
MCP SDKs do. So it never gets the AWS keys or the tokens of another source.
The full environment of the daemon lost, because then each server gets each
credential of the daemon.
**Cost:** a server that needs another variable must name it in `env`. The
server runs as the user, so it can still read the user's files. A new value
in a file reaches the server only at its next start.

<a id="stash-tool-call-exits-0-when-it-called-the-tool"></a>
### A tool call always gives a result folder, and `stash tool call` exits 0 when it called the tool

Each call writes its own folder under `_tools_results/`, in one layout for
each kind, and a failed call still gives a folder whose metadata says why.
`stash tool call` exits `0` when the tool ran, also when the tool reports an
error, times out, or its result cannot be written
(`a_result_that_cannot_be_written_is_still_a_call_that_ran`). It exits `1`
only when nothing was called. An exit `1` for a failed call lost: an agent or
a script that sees it calls a tool with side effects again. The daemon never
retries a call.
**Cost:** a script reads `is_error` in `call_metadata.json` to tell a failed
call from a good one. A `delete` or a `daemon stop` waits for each call in
flight, up to `MAX_CALL_DURATION`.

<a id="stash-mcp-serves-the-tools-as-mcp-tools-and-attach-adds-it-by-default"></a>
### `stash mcp` serves the tools as MCP tools, and `attach` adds it by default

`stash mcp NAME` is a stdio MCP server. It lists each tool of the sources as
an MCP tool, and also `search`, `status`, and `save_note` with `[extraction]`. It answers
each call with what the CLI command prints, so the mount still saves each
result
(`stash_mcp_lists_each_source_tool_as_an_mcp_tool_and_a_call_saves_its_result_in_the_mount`).
`stash mcp` is an attachment mode, not a second interface: each result still
lands as files, and the agent reads them with file tools
([file semantics](product.md#agents-already-know-files)). `attach` adds the
server unless it gets `--no-mcp`. The steering and `stash tool call` alone lost:
agents often did not recall a tool that only the steering and the `_sources`
pages named.
**Cost:** each tool schema, and the instructions of the server, go into the
context of each session.

`status` takes the `name` of a mount, as `stash status NAME` does, so an agent
can see why a source has no tools
(`the_tool_list_has_a_status_tool_that_takes_the_name_of_a_mount_and_only_reads`).
With the server, the steering also tells the agent to call it when a source or
a tool that it expects is missing, because `stash update` can change the
sources during a session
(`with_the_mcp_server_the_steering_names_its_tools_in_place_of_stash_tool_call`).
**Cost:** about 130 tokens in each session for the tool (131 by Bedrock
CountTokens with Claude Sonnet 4.5), and about 50 for the steering line, also
when every source started. The user accepted the tool on 2026-11-21, the line
on 2026-11-22, and the name and its input on 2026-11-24. A Strands app with its
own `status` tool fails at its start, as one with its own `search` tool does.

A harness reads the instructions and lists the tools once, often before the
mount serves. So `initialize` and `tools/list` wait for a mount that starts,
until 25 seconds after the server started (`START_WAIT`,
`initialize_waits_for_a_mount_that_starts_and_its_instructions_name_its_servers`,
`the_wait_counts_from_the_start_of_the_server_so_a_list_after_a_wait_does_not_wait_again`).
That stays under the 30 s that Codex and Claude Code give each request by
default. The user chose the wait over `notifications/tools/list_changed` on
2026-11-24.
**Cost:** the start of a harness can take 25 s more, and a mount that needs
more time gets only the tools of `stash mcp` for the session.

## Sources

<a id="a-kind-turns-a-response-into-data"></a>
### A kind turns a response into data, and its templates lay the data out

Each kind turns the response of its store into a record struct. The kind's
own templates, a body and a preview, decide how the file reads. A filter that only one kind needs is code of that kind
(`Templates::with_filters`). It moves to the shared list of `render` when a
second kind needs it, and nobody copies it. A preview that Rust makes lost,
because then the template decides nothing.
**Cost:** a wrong filter name fails when a record renders, not at compile
time. A body template must not read a per-search field such as `tier`,
because the bytes of a file must not change with each search.

<a id="a-tool-error-gets-its-kind-only-from-a-known-text-format"></a>
### A tool result with `isError` gets its kind only from a text format that Stash knows

MCP gives a tool result with `isError` no error code. `ToolOutput::flagged_kind`
matches its first text block against the error formats that Stash knows, such
as those of an AgentCore Gateway and of the TypeScript MCP SDK. A known format
gives its kind, so a bad query counts as 4xx. Any other text stays `Other`, a
5xx.
**Cost:** other services own these formats and can change them, and a changed
format falls back to 5xx with no error. A gateway can hide the status of a
downstream failure, so that failure stays 5xx.

