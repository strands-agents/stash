# Stash middleware for LangGraph

Stash mounts memory, search, and tool sources as files that an agent can inspect
when needed. `LangGraphStash` adds lifecycle integration and a session-aware
filesystem backend. The application gives that backend to its filesystem
middleware.

Install the Stash CLI separately, start the mount as part of the application
lifecycle, and install the integration package:

```sh
python -m pip install langgraph-stash
```

The application starts the Stash mount before it invokes the graph. The
middleware does not create or stop the mount.

```python
import os

from deepagents.backends import CompositeBackend, StateBackend
from deepagents.middleware.filesystem import FilesystemMiddleware
from langchain.agents import create_agent
from stash_langgraph import LangGraphStash

configured_stash_route = os.environ["APP_STASH_ROUTE"]
stash = LangGraphStash(
    mount_name="team-memory",
    virtual_workspace_root=configured_stash_route,
)
stash_route = stash.backend.virtual_workspace_root
backend = CompositeBackend(
    default=StateBackend(),
    routes={f"{stash_route.rstrip('/')}/": stash.backend},
)

agent = create_agent(
    model,
    middleware=[FilesystemMiddleware(backend=backend), stash],
)

result = agent.invoke(
    {"messages": [{"role": "user", "content": "What changed?"}]},
    config={
        "configurable": {
            "thread_id": "session-123",
            "actor_id": "user-123",
        }
    },
)
```

`thread_id` follows the AgentCore Memory session-ID contract: it starts with a
letter or digit, contains only letters, digits, `-`, and `_`, and has at most
100 characters. The middleware passes it to Stash unchanged.

The `actor_id` remains available to the checkpointer, store, and application.
Bind the same actor into the Stash configuration when an AgentCore Memory source
writes trajectories.

`virtual_workspace_root` is the agent-visible route that exposes the Stash
mount to filesystem tools. It is not a reserved Stash path. The application
chooses an absolute route and supplies it to `LangGraphStash`.
Use `stash.backend.virtual_workspace_root` when registering the
`CompositeBackend` route; this is the validated, normalized value that Stash
also uses for steering. `APP_STASH_ROUTE` above is example application
configuration, not a Stash-defined environment variable.

Choose a dedicated route when the application also needs a writable workspace.
Do not assign the same route to another `CompositeBackend` backend. `/` is
valid only when the Stash mount is intentionally the complete filesystem
namespace; it causes every filesystem operation to use the read-only Stash
backend. The selected route is fixed for the lifetime of the compiled agent.

A Deep Agent already includes `FilesystemMiddleware`. Pass the composite
backend to `create_deep_agent` and add only the Stash lifecycle middleware:

```python
from deepagents import create_deep_agent

agent = create_deep_agent(
    model,
    backend=backend,
    middleware=[stash],
)
```

## Tools and backend

The integration implements Deep Agents' `BackendProtocol` and confines it to
the resolved Stash mount. The application's
`FilesystemMiddleware` registers the standard filesystem tools:

- `ls`
- `read_file`
- `write_file`
- `edit_file`
- `delete`
- `glob`
- `grep`

These tools see the application's default backend plus the Stash route. They
replace Stash-specific read, list, glob, and grep tools. The Stash route allows
`ls`, `read_file`, `glob`, and `grep`, but rejects `write_file`, `edit_file`,
`delete`, and file uploads. The same mutation tools can still write through a
different route when the application's default backend allows it.

A rejected mutation returns this guidance to the agent:

```text
The Stash mount is read-only. Use stash_save_note to save durable knowledge.
```

This protects the route managed by `FilesystemMiddleware`. If the application
also gives the agent a shell or another file tool that can reach the physical
mount, restrict or isolate that tool separately.

Stash registers five semantic and source tools:

- `stash_search` searches one or more paths listed under `_sources/`.
- `stash_status` reports mount and source health.
- `stash_list_tools` lists tools exposed by configured Stash sources.
- `stash_call_tool` calls one listed source tool by its `SOURCE/TOOL` address.
- `stash_save_note` saves durable knowledge for the current thread.

The integration registers native LangGraph tools instead of starting
`stash mcp`. Each wrapper reads `thread_id` from `ToolRuntime`, so one compiled
graph routes each invocation to the correct Stash session. Configured Gateway
and MCP source tools remain available through `stash_list_tools` and
`stash_call_tool`. An MCP adapter would need separate session routing and would
duplicate the native tools.

When Stash is unavailable, tools return a diagnostic without stopping the graph.

The model receives each tool's name, description, and input schema from
LangGraph. Stash session context supplies the workflow: inspect the mount's
`_sources/`, browse mounted context before searching remotely, then read the
files produced by searches and source-tool calls. The backend confines file
operations to the application workspace.

## Runtime paths

At session start, Stash resolves the physical mount from its active home. That
mount, not Stash's control directory or another mount, becomes the backend root:

```text
mount:     $STASH_STORAGE_PREFIX/sessions/<thread_id>/mounts/<mount_name>
```

Filesystem tools see the Runtime mount at the application-selected
`virtual_workspace_root`. One compiled graph can serve concurrent Runtime
sessions without fixing a physical root at graph construction time.

The application should use the Runtime session ID as its LangGraph `thread_id`
when it wants one Runtime session, graph thread, Memory session, and Stash home.

## Local example

The [local example](../examples/README.md) shows how to build the current Stash
checkout, install the unreleased integration, create a mount, and run both the
sample agent and the real-daemon smoke test.

## Write-back

After an invocation, the middleware writes the most recent human turn and its
assistant and tool messages. Valid-length LangChain IDs stay unchanged; longer
or missing IDs receive deterministic hashes. Large text is split, while tool
records remain valid JSON within the ingest limit.

Stash accepts the batch into its local durable queue. The daemon sends it to
each configured writer later. A note request returned by the daemon is added to
the system context of the next invocation on that thread.

## Failure behavior

Invalid constructor options raise immediately. Invocation-time failures log a
warning and let the graph continue without Stash context or write-back.
