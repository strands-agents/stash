# Stash Strands memory manager

This directory holds `StrandsStash`, the Strands memory manager for Stash, in
[Python](python/) and [TypeScript](typescript/), and the
[AgentCore examples](examples/agentcore/README.md). To use it, read the user
guide: [Strands Agents](../../docs/user/integrations/strands.md). It has the
config, the install, the options, and the code to build an agent. This file is
for a developer who changes the integration.

## What the manager does

`StrandsStash` is the one class that an application builds. It is the Strands
form of `stash attach`. It writes no file, so it is not named `attach`.

- **The session context.** `init_agent`/`initAgent` runs
  `stash hook --name <mount> --event session-start --source strands`. That
  prints the steering block that `attach` writes, then the digest of the mount.
  The manager adds it as a block before the last cache point of the system
  prompt. The text does not change while the agent runs, so it belongs in the
  cached part. A round trip through the string form of the prompt would lose a
  cache point that the application set.
- **The readiness check.** The CLI prints a session context only for a ready
  mount. So the same call fails the start of the agent when the mount does not
  serve or no daemon answers. The store has no `initialize`, because that would
  be a second check of the same mount. The integration does not start or stop
  the mount: the application or AgentCore Runtime owns that.
- **The tools.** By default the manager starts `stash mcp <mount>` and registers
  its tools: `search`, `status`, `save_note` with `[extraction]`, and
  `SOURCE__TOOL`.
  The server gets the whole environment of the application, so it finds the
  same daemon. A hit names a file of the mount, which the agent opens with a
  file tool or a shell of the application. So at the start, the manager checks
  that the process can read the `mount_point` of the config. On AgentCore
  Runtime, `stash create --session-id` serves the mount in another folder,
  which this check and `search` do not see. With `mcp=False` (`mcp: false`),
  the manager registers no tool, and the session context names `ls`, `cat`,
  `grep`, `stash search`, and `stash tool call`.
- **Note requests.** With `[extraction]`, the daemon counts the text of each
  batch. When a note is due, `stash hook --event ingest` prints the request,
  and the manager adds it to the end of the next prompt. The store leaves the
  request out of the turns that it writes back. At the start, the manager sets
  `STRANDS_SESSION_ID` in the environment of the process. Then `stash mcp`
  and each shell of the application file each note under this session. With two
  agents in one process, a new shell gets the session of the agent that started
  last, and each `stash mcp` keeps the session of its own agent.
- **Write-back.** The store sends each batch with
  `stash hook --name <mount> --event ingest --source strands`, and
  `add_messages`/`addMessages` returns when the local queue accepts it. The
  daemon sends it later. Each mount takes the batch, also a mount whose sources
  do not write back. A write carries the whole turn: its words, each tool call,
  and each tool result. Each tool call is one `TOOL` record in the JSON shape of
  the harness capture of the daemon. A long tool output is truncated with a
  marker, so one tool call is always one record. `exclude_tool_blocks`
  (`excludeToolBlocks`) writes the words only. The write costs no model call:
  AgentCore Memory does the extraction.

Why the manager owns the store, and the package does not export it: a
`MemoryManager` applies `injection` to each store that it holds. Stash needs it
off; a second store needs it on. So `StrandsStash` refuses `stores`,
`injection`, and `add_tool_config` (`addToolConfig`). An agent that needs a
second memory store gives it a manager of its own. A plain `MemoryManager` with
the store searches on every turn, and never tells the agent where the mount is.
The store stays reachable at `stash_strands.memory_store` and
`src/memory-store.js` for that case.

## Write semantics

- Each store makes one run UUID, unless the caller gives one. The store
  combines it with the Strands sequence number, so a retry stays idempotent
  when the sequence restarts for a new agent run.
- The store splits long UTF-8 content without loss. Each batch stays inside the
  Stash limits on messages, bytes for each message, and total bytes, and keeps
  its retry IDs.
- `session_id`/`sessionId` starts with a letter or a digit, has only letters,
  digits, `-`, and `_`, and has at most 100 characters. The store refuses
  another ID, because `stash` refuses it.
- The store reads the config only for the mount point, the search paths, and
  the description. It refuses a blank `write.trajectory.actor`.
- The store logs each search request and response at INFO: paths, byte counts,
  truncation, and relevance metadata. It never logs the contents of a record.

## Strands interfaces

Python: `StashMemoryStore` inherits the Strands `MemoryStore` protocol, as the
vended `FileMemoryStore` does. It takes the Strands `MemoryEntry`,
`SearchOptions`, `Message`, and `AddMessagesContext` types, and
`Unpack[StashConfig]` for its constructor. `StashConfig` has only Stash fields:
the name, description, write-back, and extraction come from the config file.

TypeScript: `StashMemoryStore` declares `implements MemoryStore`, and
`StashConfig` is `MemoryStoreConfig` without the fields that come from the
config. The package needs Node.js 22, as the Strands SDK does.

## The Strands Harness

`create_harness`/`createHarness` takes the same manager. The harness builds its
own memory only when it gets no manager, so do not pass `memory=False`. The
`subagent` delegate gets no mount: the harness sets the memory of each child to
`False` when the application gives a manager.

## A shell for the agent

With `mcp=False`, the agent needs a shell. The vended Strands shell runs
commands in the sandbox of the agent, or on the host with the privileges of the
process when there is no sandbox. A sandbox must show the mount point at the
same path. For `stash search`, it also needs `stash` and the same `HOME` (or
`STASH_DATA_ROOT`) as the daemon.

Stash writes mount files with mode `0444`, which stops an edit but not a
delete. A shell of the same user can remove mount files and the unsent queue
under `~/.stash/mounts/<name>/`. The steering tells the agent not to write to
the mount.

The vended shell has no allowlist. An application can add one with a
`BeforeToolCallEvent` hook that sets `cancel_tool`:

```python
from strands.hooks import BeforeToolCallEvent

ALLOWED = {"ls", "cat", "grep", "stash"}

def only_reads(event: BeforeToolCallEvent) -> None:
    if event.tool_use["name"] != "shell":
        return
    given = event.tool_use["input"]  # what the model sent; not always a dict
    command = given.get("command", "") if isinstance(given, dict) else ""
    first = command.split()
    if not first or first[0] not in ALLOWED:
        event.cancel_tool = "This agent runs only ls, cat, grep, and stash."

agent.add_hook(only_reads, BeforeToolCallEvent)
```

This is not a security boundary: `cat x; rm y` passes it. For a boundary, run
the agent in a sandbox that holds only the mount.

## Tests

```sh
cd integrations/strands-memory-store/python
python3 -m pip install -e '.[test]'
python3 -m pytest -q

cd ../typescript
npm ci
npm test
```

## Releases

Each package has a version of its own, apart from the `stash` CLI. The PyPI
name is `strands-stash-memory-manager`, and the npm name is
`@strands-agents/stash-memory-manager`. To release one, run the workflow of the
package by hand on `main`, first with `dry_run` on, and then with it off:
`.github/workflows/release-strands-stash-memory-manager-python.yml` or
`release-strands-stash-memory-manager-typescript.yml`. Give it the version; the
manifests hold the placeholder `0.0.0`, so no commit sets the version.

The workflow tests, builds, and checks the package. After a reviewer of the
`release-gate` environment approves, it tags the commit
`strands-stash-memory-manager-python-v<version>` or
`strands-stash-memory-manager-typescript-v<version>`, and uploads the package
([releasing](../../docs/design/releasing.md#cut-a-release),
[trusted publishers](../../docs/design/releasing.md#trusted-publishers)).
