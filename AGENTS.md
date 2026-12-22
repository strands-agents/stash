# Stash

Mounts AgentCore Memory (and Gateway sources) as a read-only filesystem an agent
can `ls`/`cat`/`grep`, plus write-back of agent trajectories.

Rules for coding agents in the whole workspace. `CLAUDE.md` imports this file;
edit `AGENTS.md`. A crate with its own `AGENTS.md` adds rules: **read it before
you change that crate**. Skills (`.agents/skills/`) and agents
(`.agents/agents/`) own the procedures; `.claude/skills` and `.claude/agents`
link there. `docs/user/commands.md` and `docs/user/configuration.md` own the
commands, flags, and config keys; on a conflict, `crates/stash-cli/src/args.rs` and the config types win.
`docs/design/product.md` owns the Product tenets, and
`docs/design/decisions.md` the reason and cost of each development decision.

The skills: `explore` (research, notes stay local), `kd` (one decision, which
the user makes; `decision-critic` reviews the draft), `add-kind`, `deslop`,
`run-tests`, `issue`, `pm`, and `run-code-review` (once, immediately before each
commit; it runs the `feature-critic` agent, which does not change the working
tree). **Use the `develop` skill for each change to code, tests, build files,
or CI.** For a change to guidance only, see "Commit and pull request flow".

**When two rules conflict, the higher one wins:**

1. the STOP table;
2. the Product tenets in `docs/design/product.md`: a conflict with one goes to
   the user, and no agent resolves it;
3. the invariants: "Durable and process-control roots", "Invariants not to
   break", and the crate files;
4. the gates: lint, the unit suite, the end-to-end suite, and the review must
   pass, even when a house rule says otherwise;
5. the house rules: "Commit and pull request flow", "Conventions" (except
   "Writing"), and `develop`;
6. "Writing".

When guidance names code that does not exist, or says that code does what it
does not do, the code and its tests win, except over the STOP table and the
Product tenets. Tell the user, and correct the guidance as a follow-up edit.

## Commit and pull request flow

- Open a pull request only when the user asks: a **draft** against `main`, with
  its URL in your reply. The user marks it ready. The gates run first.
- **Squash the branch into one commit before you open it. After, add a new
  commit for each change**, so the reviewer sees what changed. Never amend,
  squash, or force-push a commit that a reviewer saw. To resolve a conflict,
  merge `main` into the branch.
- The title is the commit subject. `develop` → "Pull request" says how to fill
  in `.github/PULL_REQUEST_TEMPLATE.md`.

**A process change** adds or changes a step, rule, convention, checklist item,
skill, or agent. Tell the user. It goes in its own pull request, which changes
only agent guidance: each `AGENTS.md` and `CLAUDE.md`, and `.agents/` with its
`.claude/` links.

**A code change keeps the guidance true in the same pull request**, with a
**follow-up edit** that changes no rule; the description names each one. It
fixes a renamed symbol, file, or test, a moved owner in "Crates", a changed
value or limit, or an invariant that the code now holds in another place. If
the user asks for one pull request for both kinds, tell the user this rule; if
the user confirms, write that decision in the description.

`README.md` and `docs/design/decisions.md` are not agent guidance. Update each
one in the pull request that makes it false. Edit a `decisions.md` entry only
when its statement or its cost becomes false; never add mechanics, test lists,
or history to it. If a change disagrees with a Product tenet, tell the user, and
do not edit `docs/design/product.md` to match the code.

**A guidance-only change** does not use `develop`: run `deslop` pass 2 on the
prose, then `run-code-review` once. An `.md` change cannot change lint or the
test suites, so do not run them; record that in `## Tests`.

## Issues

Planned work is in `strands-agents/stash` issues. File each one with `issue`,
which owns the issue shape that `pm` reads. Labels, assignees, and linked pull
requests show their state; a board only shows it.

- **File an issue first**, except for a fix of a few lines, or a dependency or
  CI change.
- **A Task is one pull request**, and its title is the commit subject.
- **Only a person adds the `ready` label.** `ready` approves the scope of the
  issue and each STOP-table surface that it moves. A worker starts only a
  `ready` Task.
- **Mark the Task that you work on** (`issue` → "Owner comments"), so `pm`
  does not start it twice.
- **A pull request names its issue, if any:** `Closes #N` first in the
  description, the footer `Refs: #N`, and the branch `<type>/<N>-<slug>`
  (`feat/116-cli-command-tree`), or `<type>/<slug>` with no issue.

## User documentation

Read `docs/user/AGENTS.md` before you change a page under `docs/user/`.
Update:

- `docs/user/commands.md`: when `Command`, `DaemonCommand`, their arguments, or
  user-visible command behavior changes.
- `docs/user/configuration.md`: when the tables serde reads (`Document`,
  `TelemetryBlock`), `COMMON_KEYS`, `defaults`, `source_config!`, the config
  type of a kind (`MemoryConfig`, `McpConfig`, `PluginConfig`,
  `WebSearchConfig`, `KnowledgeBaseConfig`, `AwsContextConfig`, `S3Config`,
  `LocalConfig`),
  or their validation rules change. Then
  `the_published_schema_matches_the_config_types` rewrites
  `schema/stash.schema.json` and fails once; commit the rewritten file.
- `docs/user/plugins.md` and `integrations/plugin-sdk/python`: when the plugin
  protocol changes.

## STOP — interfaces need approval before they change

A change to anything that a harness, an operator's file, or an older or newer
`stash` process can observe needs the user's explicit approval **before** you
write code. An agent may not grant it to itself. A rename or an addition counts.
Never move one **incidentally**: in a refactor, a cleanup, or for a test.

| surface | owner |
|---|---|
| CLI verbs, flags, and exit codes | `stash-cli/src/args.rs`, `commands/*` |
| the control-socket protocol | `stash-daemon/src/control/types.rs`, at `PROTOCOL_VERSION` |
| the `daemon.state` record | `stash-daemon/src/state.rs`, at `VERSION` |
| config keys | `stash-config` (see its `AGENTS.md`), `source_config!` in `stash-backend`, the config type of each kind |
| the files `attach` writes, and the steering markers | `commands/attach.rs` layouts; the markers in `stash-daemon/src/workspace.rs`; the steering text in `stash-prompts/templates/` |
| what a hook prints and how it exits | `commands/hook.rs`; its text in `stash-prompts/templates/` |
| the on-disk layout under the data root | "Durable and process-control roots" below |
| the files Stash writes in a mount point: the owner marker, `_sources/`, tool results, `local/memories/`, `local/scratchpad/` | `stash-core/src/disk.rs`, `stash-daemon/src/source_pages.rs`, `backends/local/src/note.rs`; the `_sources/` text in `stash-prompts/templates/` |
| the plugin protocol | `backends/plugin/src/client.rs`, at `PROTOCOL_VERSION`; `docs/user/plugins.md` |
| metric names and the OTLP resource | `stash-telemetry/src/names.rs` |
| the AgentCore Runtime locator (`active-home.json`) | `stash-daemon/src/runtime.rs`, at `FORMAT_VERSION` |

**A `ready` issue is that approval** for each surface that its `### Interfaces`
section names; name the issue in the commit and the review brief. Otherwise,
ask first and name what breaks. Bump `PROTOCOL_VERSION` or
`VERSION` when its shape changes. **A hook never exits 2**
([why](docs/design/decisions.md#a-hook-never-exits-2)). `feature-critic` treats
an unapproved change here as a blocker.

## Durable and process-control roots

```
$STASH_CONTROL_ROOT/
  control.sock
  control.lock                 (one daemon for each control root)
  daemon.stderr                (ephemeral detached-daemon diagnostic fallback)

$STASH_DATA_ROOT/ (default ~/.stash)
daemon.lock  command.lock
daemon.state
daemon.pid                     (the daemon writes it at startup; `daemon stop` signals it when the socket does not answer)
daemon.control                 (the control root that the running daemon bound; clients read it)
session.json                   (AgentCore Runtime session-home identity only)
usage-analytics/state.json     (the daemon only: on or off and why, the ping schedule, and the integrations that were active since the last ping)
logs/daemon/<UTC-day>.log      (daily daemon logs, kept fourteen days)
mounts/<name>/config.toml
mounts/<name>/bindings.json    (after a `bind` that adds a value)
mounts/<name>/projection.json  (each file the mount made in its mount point: kind, SHA-256, keywords)
mounts/<name>/metrics/metrics.jsonl (stash-telemetry: fourteen days of OTLP JSON snapshots)
mounts/<name>/metrics/metrics.jsonl.compacted (last successful metrics compaction)
mounts/<name>/logs/search/<UTC-day>.log (`stash search`: daily query logs, kept fourteen days)
mounts/<name>/store-id         (the ID of the local store, which the key of each copy of a note holds)
mounts/<name>/streams/<id>/   (stash-sync, `Queue`: transcript.json, notes.json,
                                 log/<seq>.json, cursors/writer_<writer>.json,
                                 cursors/reader_signals.json)
mounts/<name>/writers/<writer>/ (stash-sync: terminal/, redrive/, dequeued/, records.json)
mounts/<name>/removing/        (stash-sync: a stream the trim takes away)
```

On AgentCore Runtime, `create --session-id` selects the durable root at
`$STASH_STORAGE_PREFIX/sessions/<sessionId>/.stash`, and mounts at the sibling
`mounts/<name>` path. Runtime ignores `STASH_DATA_ROOT`. It keeps its ephemeral
coordination files under `/tmp/stash-runtime-<uid>-<storage-root-id>/`:
`active-home.json` (with `active-home.lock`) lets later commands resolve the
durable session home, and `control.sock` connects them to its daemon without
`XDG_RUNTIME_DIR`.

1. **`config.toml` says *how* a mount is configured. `daemon.state` says *which*
   mounts exist.** Never conflate them. `create <name>` makes a mount exist, and
   `restore()` reads `daemon.state`
   ([why](docs/design/decisions.md#config-says-how-state-says-which)).
2. **The daemon is the only writer of `daemon.state`** (mounts *and* workspace
   routes). The CLI asks over the control socket (`SetWorkspace`)
   ([why](docs/design/decisions.md#the-daemon-is-the-only-writer-of-daemon-state)).
3. **Resolve both roots once, at the process boundary**, and pass `&StashHome`
   down. On AgentCore Runtime, the first `create --session-id` derives the
   session home, and later processes read its local locator. No subsystem finds
   paths for itself
   ([why](docs/design/decisions.md#resolve-both-roots-at-the-process-boundary)).

## Invariants not to break

Each rule links to its reason and its cost.

- **Liveness is `daemon.lock`, not the socket**
  ([why](docs/design/decisions.md#liveness-is-the-daemon-lock)).
- **`create` is an idempotent ensure**
  ([why](docs/design/decisions.md#create-is-an-idempotent-ensure)). A config
  with unbound `${...}` variables waits for `bind`
  ([why](docs/design/decisions.md#template-variables-are-bound-once)).
- **The daemon runs `delete`, and it removes nothing until the delete can
  finish.** Without `--remove-data` it keeps all the data of the mount. With it,
  it refuses while an unsent write stays that `force` does not name, commits
  `removing` in `daemon.state`, removes the files and `mounts/<name>/`, and then
  forgets the mount and its routes in one commit
  ([why](docs/design/decisions.md#delete-drains-or-refuses)).
- **A mount that dies becomes `failed`**, and is not removed. States
  (`MountState`): `pending_config_resolution`/`starting`/`ready`/`failed`
  ([why](docs/design/decisions.md#a-mount-that-dies-becomes-failed)).
- **A mount does not serve past its daemon.** `daemon stop` suspends mounts:
  serving and sync tasks end, and durable records and owned projections remain
  for the next daemon to restore. `delete` forgets a mount, and
  `delete --remove-data` also cleans it
  ([why](docs/design/decisions.md#a-mount-does-not-outlive-its-daemon)).
- **`attach` and `detach` need a running daemon and never start one.** They
  check before they touch a harness file
  ([why](docs/design/decisions.md#attach-never-starts-a-daemon)).
- **The steering block** between `<!-- BEGIN/END strands-stash -->` is
  generated. `attach` preserves each byte outside the markers
  ([why](docs/design/decisions.md#the-steering-block-is-generated)).
- **An unreadable or future-versioned `daemon.state` fails the daemon**
  ([why](docs/design/decisions.md#an-unreadable-daemon-state-fails-the-daemon)).

## Crates

Each owner below is the one place for its concern. Do not add a second one.
"(file)" marks a crate whose `AGENTS.md` names its modules and rules.

- **stash-daemon** (file): the daemon: roots, `daemon.state`, the control
  socket, the registry, the actor of each mount, search, tool calls, and
  hydration.
- **stash-cli** (file): the commands, `attach` and its harness files, and the
  hooks.
- **stash-config** (file): config parsing, templates, and the one list of kinds.
- **stash-sync** (file): the write-back queue of one mount: capture, batching,
  send, and retry.
- **stash-core** (file): the files of one mount, as functions that keep no state.
- **stash-backend** (file): `Source`, its capability traits, and each rule that
  all kinds share.
- **backends/{agentcore-memory,gateway,mcp,plugin,s3}**: the kinds (`plugin` has a
  file). Each Gateway connector is a module of `backends/gateway`. Use
  `add-kind` to add one. **backends/local**: the local store.
- **stash-telemetry**: `Recorder` counts for one mount, sent to each
  `Destination`. `metrics_layer` makes them from the `tracing` spans of other
  crates, which never depend on this leaf crate.
- **stash-persistence**: `write_atomic` (mode 0600, parent fsync, temp-file
  cleanup), `probe_publication_mode`, `publish_new` (native no-replace or a
  guarded fallback), and `DailyLog` (daily files, kept fourteen days).
- **stash-prompts**: each text that Stash gives an agent, as a template file;
  its `README.md` lists them. A leaf crate. `render` fails on a name that the
  caller does not pass (`a_template_name_that_the_code_does_not_pass_is_an_error`).
- **stash-path**: the checked path types (`PathSegment`, `MountRoot`).
  **stash-tests**: the end-to-end suite.

`integrations/strands-memory-store` and `integrations/plugin-sdk/python` are
outside the Rust workspace and `develop`; read each `README.md`. The unit
suite needs `python3` (`crates/backends/plugin/AGENTS.md`).

## Building and testing

Use the `make` targets (`make help`), so a local run matches CI; `run-tests`
says which. Use `cargo` only to run one test by name. `make build` also links
`~/.cargo/bin/stash` to this tree; in a worktree, tell the user. Each
end-to-end fixture sets its own `STASH_DATA_ROOT`, so the suite never touches
the real `~/.stash`.

To run the real binary without the real `~/.stash` or the user's daemon, put
both roots in a new temporary directory, with the control root at mode 0700.
For AWS sources, use the live-mount check in `run-tests`.

```sh
S=$(mktemp -d) && mkdir -m 700 "$S/control"
export STASH_DATA_ROOT="$S/data" STASH_CONTROL_ROOT="$S/control"
./target/debug/stash daemon start && ./target/debug/stash ls
./target/debug/stash daemon stop
```

**Do not run `attach` on this repository.** It writes `CLAUDE.md` or
`AGENTS.md` and the hook file of each harness, such as `.claude/settings.local.json`.

## Conventions

- **Commits** follow [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/#summary)
  in the shape of `develop` → "Commit message", also for a STOP-table change.
  **Comments** and **test names** follow `develop` → "Comments" and "Tests".
- **No environment-variable escape hatches.** A variable that changes behaviour
  for a test or a debug run is a second config that no file shows.
- **Guidance tells why, and names what holds it.** Do not describe what a
  function does. Name a symbol or, better, a test, so a rename or a failure
  shows that the claim is old. Do not cite `file.rs:LINE`.
- **The end-to-end suite runs before each pull request.** `run-tests` owns when,
  who can waive it, and what to record.
- **A harness with no subagents** (Codex, Kiro) cannot start a critic. Ask the
  user to run it in a new session with only the critic file and the brief, or
  say in the report that the review did not run in a fresh context.

### Documentation bar

`feature-critic` and `deslop` enforce this bar.

- **A decision** in `decisions.md` meets the bar in the [`kd` skill](.agents/skills/kd/SKILL.md).
- **One owner for each fact.** Write it once, and link to it from elsewhere.
- **Word budgets.** Each kind of file has a ceiling (`deslop` → pass 2 owns the
  table). A diff never grows a file that is over its ceiling.
- **The repository is public.** Write no internal host names, account IDs other
  than `123456789012`, aliases, personal names, dates of internal decisions, or
  links to private notes.

### Writing

For all prose (comments, docs, commits, pull requests, reviews, reports, and
replies), but not identifiers. The reader may not know the code, or have
English as a first language.

- **Use ASD-STE100 Simplified Technical English** ([specification](https://www.asd-ste100.org/))
  for the sentences; this repository sets the structure. `README.md` and the
  pages of the Strands docs site use a plain-English voice that a reader can
  read aloud (`docs/user/AGENTS.md`), so the word counts below do not apply to
  them; the other rules do.
- One idea in each sentence. A step has 20 words or fewer; a description has 25
  or fewer.
- Use the common word: "use", not "utilize"; "empty", not "vacuous"; "make
  sure", not "ensure". No idioms or marketing words.
- Use the software terms that a developer knows, which are clearer than a
  paraphrase: "materialize", "idempotent", "projection", and the names in
  "Crates", the STOP table, and the CLI. Explain each Stash-specific term and
  acronym the first time.
- Use the active voice, and name who acts: "the daemon writes the file".
- Give an example when a rule is abstract. Tell the reader what to do, and the
  result. Do not hint.
- If a sentence needs a second read, rewrite it.

## AGENTS.md maintenance

Do NOT update this file, or any `crates/<crate>/AGENTS.md`, unless explicitly
asked. A follow-up edit ("Commit and pull request flow") is the one exception.
