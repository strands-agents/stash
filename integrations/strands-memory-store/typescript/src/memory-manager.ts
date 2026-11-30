import {
  BeforeInvocationEvent,
  CachePointBlock,
  McpClient,
  MemoryManager,
  MessageAddedEvent,
  TextBlock,
} from '@strands-agents/sdk'
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js'
import type { LocalAgent, SystemPrompt } from '@strands-agents/sdk'

import { StashMemoryStore } from './memory-store.js'
import type { StashConfig } from './memory-store.js'

// `MemoryManager` takes each of these from its caller. A Stash mount has one
// correct value for each, and the other value breaks the agent, so this manager
// sets them and refuses them. The text says what this manager does instead.
const MANAGER_KEYS: Record<string, string> = {
  stores: 'this manager holds the one store that it builds from configPath',
  injection: 'the agent asks for a search, so the manager pastes none into each turn',
  addToolConfig: 'the store writes whole turns through addMessages, and has no add',
  searchToolConfig:
    'the agent searches with the `search` tool of `stash mcp`, or with `stash search` in a ' +
    'shell, so the manager registers no search tool',
}

/**
 * The memory of a Strands agent that reads a Stash mount.
 *
 * It builds one {@link StashMemoryStore} from the same configuration, and takes
 * the two choices that the store needs: the mount's session context in the
 * agent's system prompt, and no search on each turn.
 *
 * The agent reaches the mount in one of two ways:
 *
 * - By default, with the tools of `stash mcp`: `search`, `status`, and the
 *   tools of each source of the mount. When the mount has `[extraction]`,
 *   `stash mcp` also gives it `save_note`. A hit names a file of the mount, and
 *   the agent opens it with a file tool or a shell that the application gives
 *   it. So this process must be able to read the mount point, and the manager
 *   checks that when the agent starts.
 * - With `mcp: false`, with `ls`, `cat`, `grep`, and `stash search` in a shell,
 *   which the application must give the agent. The manager registers no tool.
 *
 * @example
 * ```typescript
 * const memory = new StrandsStash({
 *   configPath: '/abs/path/stash.toml',
 *   sessionId: 'session-123',
 *   mountName: 'agentcore-example',
 * })
 * const agent = new Agent({ model, systemPrompt: SYSTEM_PROMPT, memoryManager: memory })
 * // The agent runs this before its first turn. Run it early, and a mount
 * // that does not serve fails the start of the app, not the first ask.
 * await agent.initialize()
 * try {
 *   await agent.invoke('What did we decide about retries?')
 * } finally {
 *   // The agent never closes an MCP client. Close it after the last use of
 *   // the agent, or the Node.js process does not exit.
 *   await memory.disconnect()
 * }
 * ```
 */
export class StrandsStash extends MemoryManager {
  private readonly _stashStore: StashMemoryStore
  private readonly _mcpClients: McpClient[] = []
  private readonly _sessionId: string

  constructor(config: StashConfig) {
    const given = config as Record<string, unknown>
    for (const [key, reason] of Object.entries(MANAGER_KEYS)) {
      if (key in given) {
        throw new Error(
          `StrandsStash: ${key} is not an option, because ${reason}. Remove it. A ` +
            'MemoryManager applies injection to every store that it holds, and a ' +
            'Stash mount needs it off, so this manager holds one store and sets ' +
            'it itself.',
        )
      }
    }
    const store = new StashMemoryStore(config)
    super({
      stores: [store],
      injection: false,
      searchToolConfig: false,
    })
    this._stashStore = store
    this._sessionId = config.sessionId
  }

  /** The store that this manager built. */
  get store(): StashMemoryStore {
    return this._stashStore
  }

  /**
   * Puts the session context of the mount in the agent's system prompt.
   *
   * Getting that text is what proves the mount, so a mount that does not serve
   * throws and the prompt keeps the text that the application wrote. Strands
   * runs this from `Agent.initialize()`, which the agent itself runs before its
   * first turn, so the agent fails before it answers. The alternative is worse:
   * an agent whose system prompt sends it to files that are not there.
   */
  override async initAgent(agent: LocalAgent): Promise<void> {
    // The store has no `initialize`, so the one call below is what proves the
    // mount. The base call registers the manager, and asks the store nothing.
    await super.initAgent(agent)
    const context = await this._stashStore.sessionContext()
    if (this._stashStore.mcp) await this._stashStore.checkReadable()
    // Each child process that the app starts for the agent, such as its shell,
    // gets the session of its notes, as a child of a harness does.
    // shortcut: the process has one session, that of the newest agent; an app
    // that serves two sessions at once in one process needs a session for each
    // shell.
    process.env.STRANDS_SESSION_ID = this._sessionId
    agent.systemPrompt = withSessionContext(agent.systemPrompt, context)
    if (this._stashStore.mcp) {
      // The agent lists the tools of its own MCP clients before it runs this
      // manager, so the manager lists the tools of this client itself.
      const client = new McpClient({ transport: new StdioClientTransport(this._stashStore.mcpServer()) })
      this._mcpClients.push(client)
      agent.toolRegistry.add(await client.listTools())
    }
    // The TypeScript SDK gives `BeforeInvocationEvent` no messages, so the
    // request goes into the first message that the invocation adds.
    let invoked = false
    agent.addHook(BeforeInvocationEvent, () => {
      invoked = true
    })
    agent.addHook(MessageAddedEvent, (event) => {
      if (!invoked) return
      invoked = false
      this._askForANote(event.message)
    })
  }

  /**
   * Close the `stash mcp` client of each agent of this manager. A client that a
   * later call opened again closes on the next call of this method.
   */
  async disconnect(): Promise<void> {
    await Promise.all(this._mcpClients.map((client) => client.disconnect()))
  }

  /**
   * Gives a due note request to the agent, at the end of its new prompt.
   *
   * The store gets the request when an ingest finishes, after the invocation
   * that the agent answered, so the next prompt is the first place that the
   * agent can read it.
   */
  private _askForANote(message: MessageAddedEvent['message']): void {
    if (message.role !== 'user') return
    const request = this._stashStore.takeNoteRequest()
    if (request !== undefined) message.content.push(new TextBlock(request))
  }
}

/**
 * The system prompt with the session context in its cached part.
 *
 * It keeps the shape that the application gave. A string stays a string, and a
 * block list gets one more block, so a cache point that the application set
 * survives. The empty line is there because the model joins the blocks with
 * nothing, so without it the first line of the context joins the last line of
 * the prompt.
 *
 * A cache point ends a cached prefix, so the context goes before the last one
 * and not after it. The context is the same for the life of the agent, which
 * makes it the best part of the prompt to cache; after the last cache point,
 * the model would read it again on each turn.
 */
function withSessionContext(prompt: SystemPrompt | undefined, context: string): SystemPrompt {
  if (prompt === undefined) return context
  if (typeof prompt === 'string') return `${prompt}\n\n${context}`
  const block = new TextBlock(`\n\n${context}`)
  for (let index = prompt.length - 1; index >= 0; index -= 1) {
    if (prompt[index] instanceof CachePointBlock) {
      return [...prompt.slice(0, index), block, ...prompt.slice(index)]
    }
  }
  return [...prompt, block]
}
