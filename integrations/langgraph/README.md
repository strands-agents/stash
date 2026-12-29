# Stash LangGraph middleware

This directory holds `LangGraphStash`, the Python middleware that connects a
LangGraph agent to a Stash mount. To use it, read the
[Python package guide](python/README.md). This file is for a developer who
changes the integration.

The middleware uses LangGraph's `configurable.thread_id` as the Stash session
ID. One compiled graph can therefore serve multiple sessions while Stash keeps
their mounts, filesystem paths, tools, and trajectory write-back separate.

## What the middleware does

- **Session context.** On the first model call for a session, the middleware calls
  `stash hook --event session-start --source langgraph` for the current
  `thread_id`. Stash returns the steering, mount digest, physical mount, and
  agent-visible mount path. The client caches that result by session, so a
  multi-tool model loop does not start another Stash process for every model
  call. The cache is bounded to 1,024 sessions.
- **Filesystem routing.** `StashWorkspaceBackend` implements Deep Agents'
  `BackendProtocol`. It resolves the physical mount for the current
  `thread_id`, while the application's `FilesystemMiddleware` exposes it at a
  stable, application-selected route. The application owns the middleware and
  its other routes; Stash adds no second filesystem middleware.
- **Native tools.** The middleware registers `stash_search`, `stash_status`,
  `stash_list_tools`, `stash_call_tool`, and `stash_save_note`. Source tools
  stay behind the stable list-and-call interface, so adding a source does not
  add every source schema to the model's prompt.
- **Note requests.** When extraction asks the agent for a note, the middleware
  adds that request to the next invocation of the same thread. The agent saves
  the note through `stash_save_note`.
- **Write-back.** After an invocation, the middleware sends the current human,
  assistant, and tool turn through `stash hook --event ingest --source
  langgraph`. IDs within the ingest limit stay unchanged; longer or missing
  IDs receive deterministic hashes. Large text is split, while tool records
  remain valid JSON within the per-message limit.
- **Failure behavior.** Invalid constructor options fail immediately. A Stash
  failure during an invocation logs a warning and lets the graph continue
  without the unavailable context, tool result, or write-back.

## Filesystem contract

The Stash route is a read-only projection. It supports the backend operations
that inspect or export mounted context:

| Operation | Stash route |
|---|---|
| `ls` | allowed |
| `read` | allowed |
| `glob` | allowed |
| `grep` | allowed |
| `download_files` | allowed |
| `write` | rejected |
| `edit` | rejected |
| `delete` | rejected |
| `upload_files` | rejected |

`FilesystemMiddleware` registers one set of filesystem tools for its complete
backend. A `CompositeBackend` can therefore keep the application's normal
workspace writable while routing its configured Stash workspace route to the
read-only Stash backend:

```python
stash = LangGraphStash(
    mount_name="team-memory",
    virtual_workspace_root=app_config.stash_workspace_route,
)
stash_route = stash.backend.virtual_workspace_root
backend = CompositeBackend(
    default=FilesystemBackend(root_dir=workspace, virtual_mode=True),
    routes={f"{stash_route.rstrip('/')}/": stash.backend},
)
```

`LangGraphStash` validates and normalizes the configured route. Use the value
on `stash.backend` when registering the route so steering and filesystem tools
share one authoritative path. A write outside that route uses the writable
default backend, while a write beneath it returns an error. The error directs
the agent to `stash_save_note`, which validates the note and associates it with
the current Stash session.

The backend restriction is an integration contract, not a process security
boundary. An application that separately gives the agent a shell or another
tool with access to the physical mount can bypass the backend. Isolate or
restrict that tool when the application needs enforcement beyond the
LangGraph filesystem route.

## Session and path resolution

The backend reads `thread_id` from the active LangGraph invocation. Outside
AgentCore Runtime, the physical path is the configured `mount_point`. Runtime
derives it from the storage prefix and session:

```text
physical: $STASH_STORAGE_PREFIX/sessions/<thread_id>/mounts/<mount_name>
virtual:  <application-selected Stash workspace route>
```

The physical path is used only by the backend. Steering and tool results use
the virtual path, so the model does not need to know the Runtime storage
layout. The same cached resolution is shared by model context, filesystem
reads, searches, and source-tool results.

The `thread_id` must start with a letter or digit, contain only letters,
digits, `-`, and `_`, and have at most 100 characters. The application may use
other configurable values, such as `actor_id`, for its checkpointer or store;
Stash does not reinterpret them.

## LangGraph interfaces

`LangGraphStash` is an `AgentMiddleware` for `create_agent` and
`create_deep_agent`. The package exposes:

- `LangGraphStash`, which owns lifecycle hooks and Stash-native tools;
- `LangGraphStashState`, the middleware's graph-state extension;
- `StashWorkspaceBackend`, available as `LangGraphStash.backend`;
- `StashConfig`, the constructor's typed configuration;
- `SessionContext`, the validated session-start response;
- `StashError`, the integration error type.

`StashClient` owns subprocess execution and session resolution internally; it
is not part of the package's public surface.

The integration does not own graph checkpointing. A checkpointer preserves
LangGraph execution state; Stash supplies mounted context, source tools,
notes, and optional trajectory write-back. Applications should avoid sending
the same transcript to the same destination through both systems.

## Tests

```sh
cd integrations/langgraph/python
python3 -m venv .venv
.venv/bin/pip install -e '.[test]'
.venv/bin/pytest -q
.venv/bin/mypy src tests
```

The smoke test uses `stash` from `PATH` and skips when no binary is available.
It exercises both `create_agent` and `create_deep_agent` against a real local
daemon. Unit tests cover session isolation, context caching, virtual path
mapping, read-only routing, tools, failure behavior, and write-back.

## Releases

The PyPI package is `langgraph-stash`. Its release workflow is
`.github/workflows/release-langgraph-stash-python.yml`, and its tag is
`langgraph-stash-python-v<version>`. The package manifest keeps version
`0.0.0`; the release workflow stamps the requested version before building and
publishing it.
