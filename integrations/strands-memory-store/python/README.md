# Stash Strands memory manager for Python

[Strands Stash](https://github.com/strands-agents/stash) is a stateful
workspace for agents. It mounts your context sources as one directory of
files: Amazon Bedrock AgentCore Memory, knowledge bases, web search, AWS
Context, MCP servers, and any store that a plugin serves. Your agent reads
that directory with tools it already knows, such as `ls`, `cat`, `grep`, and
`jq`. Source files stay outside the context window until the agent reads
them. Stash sends steering, digests, and compact result views through the
integration.

[Strands Agents](https://strandsagents.com) is an open-source SDK for
building AI agents. A Strands memory manager connects an agent to its memory
stores. It can add context to the system prompt, search the stores on each
turn, and write each turn back.

This package is the Stash integration for Strands. `StrandsStash` gives a Strands agent a Stash mount. It is a `MemoryManager`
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
