# Stash Strands memory manager for Python

Part of [Strands Stash](https://github.com/strands-agents/stash), which gives an agent its memory, knowledge bases, and MCP tools as files.

`StrandsStash` gives a Strands agent a Stash mount. It is a `MemoryManager`
that builds the Stash memory store, puts the session context of the mount in
the system prompt, and turns off the search on each turn. `init_agent` runs
inside `Agent(...)`, so a mount that does not serve fails there.

```python
from stash_strands import StrandsStash
from strands import Agent

agent = Agent(
    memory_manager=StrandsStash(
        config_path="stash.toml",
        session_id="session-123",
        mount_name="team-memory",
    ),
)
```

- By default, the agent gets the tools of `stash mcp`. `agent.cleanup()` stops
  that client. Pass `mcp=False` to give the agent a shell instead, such as the
  vended Strands `shell`.
- Pass `exclude_tool_blocks=True` to write back the words of each turn only.
  `flush()` writes the turns that Strands has not sent yet.
- `Agent(...)` blocks its thread while the manager runs. In an event loop, use
  `await asyncio.to_thread(lambda: Agent(...))`.

The [user guide](https://github.com/strands-agents/stash/blob/main/docs/user/integrations/strands.md)
has the config, the install, and each option. The
[integration README](https://github.com/strands-agents/stash/blob/main/integrations/strands-memory-store/README.md)
says how the manager works, and how to run the tests.
