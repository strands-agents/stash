# Stash Strands memory manager for TypeScript

Part of [Strands Stash](https://github.com/strands-agents/stash), which gives an agent its memory, knowledge bases, and MCP tools as files.

`StrandsStash` gives a Strands agent a Stash mount. It extends `MemoryManager`,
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
