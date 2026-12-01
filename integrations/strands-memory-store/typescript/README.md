# Stash Strands memory manager for TypeScript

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

This package is the Stash integration for Strands. `StrandsStash` gives a Strands agent a Stash mount. It extends `MemoryManager`,
builds the Stash memory store, puts the session context of the mount in the
system prompt, and turns off the search on each turn. `initAgent` runs from
`agent.initialize()`. Call that at the start of the app, so that a mount that
does not serve fails there.

```typescript
import { Agent } from '@strands-agents/sdk'
import { StrandsStash } from '@strands-agents/stash-memory-manager'

const manager = new StrandsStash({
  configPath: 'stash.toml',
  sessionId: 'session-123',
  mountName: 'team-memory',
})
const agent = new Agent({ memoryManager: manager })
await agent.initialize()
// ...
await manager.disconnect()
```

- By default, the agent gets the tools of `stash mcp`. The agent never closes
  an MCP client, so call `await manager.disconnect()` after its last use.
  Without it, the Node.js process does not exit. Pass `mcp: false` to give the
  agent a shell instead, such as `makeShell()`.
- Pass `excludeToolBlocks: true` to write back the words of each turn only.
  `flush()` writes the turns that Strands has not sent yet.
- The package needs Node.js 22.

The [user guide](https://github.com/strands-agents/stash/blob/main/docs/user/integrations/strands.md)
has the config, the install, and each option. The
[integration README](https://github.com/strands-agents/stash/blob/main/integrations/strands-memory-store/README.md)
says how the manager works, and how to run the tests.
