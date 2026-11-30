import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { chmod, mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { Agent, CachePointBlock, MemoryManager, Model, TextBlock } from '@strands-agents/sdk'
import type { BaseModelConfig, LocalAgent, MemoryStore, Message, ModelStreamEvent, SystemPrompt } from '@strands-agents/sdk'

import { StrandsStash, type StashConfig } from '../src/index.js'
import { StashMemoryStore } from '../src/memory-store.js'


const CONTEXT = '<!-- BEGIN strands-stash -->\nsteering\n<!-- END strands-stash -->'
const REQUEST = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it now."

test('the manager builds the store from the same configuration', async () => {
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, true),
      sessionId: 'session-1',
      mountName: 'mount',
      runId: 'run-1',
      mcp: false,
    })

    assert.ok(manager.store instanceof StashMemoryStore)
    assert.equal(manager.store.writable, true)
    assert.deepEqual(manager.getTools(), [], 'with mcp: false, the agent reads the mount with a shell')
  })
})

test('the agent gives each child process of the app its session', async () => {
  // A shell that the app gives the agent runs `stash note save`, which takes
  // the session from `STRANDS_SESSION_ID`.
  const before = process.env.STRANDS_SESSION_ID
  process.env.STRANDS_SESSION_ID = 'another-app'
  try {
    await withTempDirectory(async (directory) => {
      const manager = new StrandsStash({
        configPath: await writeConfig(directory, true),
        sessionId: 'session-1',
        mountName: 'mount',
        command: await countingStash(directory, CONTEXT),
        mcp: false,
      })
      const built = process.env.STRANDS_SESSION_ID
      await manager.initAgent(fakeAgent('Be useful.').agent)
      const child = execFileSync(process.execPath, ['-e', 'process.stdout.write(process.env.STRANDS_SESSION_ID ?? "")'], {
        encoding: 'utf8',
      })

      assert.equal(built, 'another-app', 'a manager that no agent uses changes nothing')
      assert.equal(child, 'session-1')
    })
  } finally {
    if (before === undefined) delete process.env.STRANDS_SESSION_ID
    else process.env.STRANDS_SESSION_ID = before
  }
})

test('the manager refuses each choice that it makes', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const base = { configPath, sessionId: 'session-1', mountName: 'mount' }

    // TypeScript also refuses each key, so the cast is what an untyped caller
    // does: a plain object, or a `MemoryManagerConfig` that it reused.
    for (const [key, value] of Object.entries({
      stores: [],
      injection: true,
      addToolConfig: true,
      searchToolConfig: { name: 'memory' },
    })) {
      const config = { ...base, [key]: value } as unknown as StashConfig
      assert.throws(() => new StrandsStash(config), new RegExp(`StrandsStash: ${key} is not an option`), key)
    }
  })
})

test('initAgent puts the session context in the system prompt', async () => {
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await countingStash(directory, CONTEXT),
      mcp: false,
    })
    const agent = fakeAgent('Be useful.')

    await manager.initAgent(agent.agent)

    assert.ok(
      (agent.agent.systemPrompt as string).startsWith(`Be useful.\n\n${CONTEXT}`),
      'the prompt of the application comes first, then the session context'
    )
    assert.equal(
      await callCount(directory),
      1,
      'one call both proves the mount and gives the text'
    )
  })
})

test('a mount that does not serve leaves the system prompt alone', async () => {
  // The agent must not start with a system prompt that sends it to files that
  // are not there.
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await countingStash(directory, ''),
    })
    const agent = fakeAgent('Be useful.')

    await assert.rejects(manager.initAgent(agent.agent), /printed no session context/)
    assert.equal(agent.agent.systemPrompt, 'Be useful.')
  })
})

test('the manager registers no injection middleware', async () => {
  // Injection calls the store's search on each turn. Strands fails open on a
  // store search error, so an agent with injection on keeps going with one
  // warning for each turn, and with no memory at all.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const command = await countingStash(directory, CONTEXT)
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
      command,
    })

    const stash = await middlewareCount(
      new StrandsStash({ configPath, sessionId: 'session-1', mountName: 'mount', command, mcp: false })
    )
    const theDefault = await middlewareCount(new MemoryManager({ stores: [store as MemoryStore] }))

    assert.equal(
      stash + 1,
      theDefault,
      'the default manager adds the injection middleware, and this one adds none'
    )
  })
})

test('the manager keeps the shape of system prompt that the application gave', async () => {
  await withTempDirectory(async (directory) => {
    assert.equal(await initialized(directory, undefined), CONTEXT, 'the prompt is the context alone')
    assert.ok(
      ((await initialized(directory, 'Be useful.')) as string).startsWith(
        `Be useful.\n\n${CONTEXT}`
      )
    )
    const blocks = (await initialized(directory, [new TextBlock('Be useful.')])) as TextBlock[]
    assert.deepEqual(blocks[0], new TextBlock('Be useful.'))
    assert.ok(blocks[1]?.text.startsWith(`\n\n${CONTEXT}`))
    assert.equal(blocks.length, 2)
  })
})

test('the session context goes inside the cached prefix', async () => {
  // The text goes in as a block, not as a string. The string form of the prompt
  // holds only text, so a round trip through it would lose a cache point that
  // the application set.
  //
  // It goes before the last cache point. A cache point ends a cached prefix, so
  // the context would otherwise be read again on each turn.
  await withTempDirectory(async (directory) => {
    const cachePoint = new CachePointBlock({ cacheType: 'default' })

    const prompt = (await initialized(directory, [
      new TextBlock('Be useful.'),
      cachePoint,
    ])) as (TextBlock | CachePointBlock)[]

    assert.deepEqual(prompt[0], new TextBlock('Be useful.'))
    assert.ok((prompt[1] as TextBlock).text.startsWith(`\n\n${CONTEXT}`))
    assert.equal(prompt[2], cachePoint)
    assert.equal(prompt.length, 3)
  })
})

test('the context joins the last of several cached prefixes', async () => {
  // Only the last segment of the prompt changes, so each earlier cache point
  // keeps the prefix that it already had.
  await withTempDirectory(async (directory) => {
    const first = new CachePointBlock({ cacheType: 'default' })
    const last = new CachePointBlock({ cacheType: 'default' })

    const prompt = (await initialized(directory, [
      new TextBlock('Be useful.'),
      first,
      new TextBlock('A long policy.'),
      last,
    ])) as (TextBlock | CachePointBlock)[]

    assert.deepEqual(prompt[0], new TextBlock('Be useful.'))
    assert.equal(prompt[1], first)
    assert.deepEqual(prompt[2], new TextBlock('A long policy.'))
    assert.ok((prompt[3] as TextBlock).text.startsWith(`\n\n${CONTEXT}`))
    assert.equal(prompt[4], last)
    assert.equal(prompt.length, 5)
  })
})

test('by default the agent gets the tools of stash mcp and one search tool', async () => {
  // The steering names the `search` tool of `stash mcp`, so the manager
  // registers no search tool of its own.
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await mcpStash(directory, ['search', 'issues__search_issues']),
    })
    const agent = fakeAgent('Be useful.')

    try {
      await manager.initAgent(agent.agent)
    } finally {
      await manager.disconnect()
    }

    assert.deepEqual(agent.tools.sort(), ['issues__search_issues', 'search'])
    assert.deepEqual(manager.getTools(), [])
    assert.deepEqual(await calls(directory), [
      ['hook', '--name', 'mount', '--event', 'session-start', '--source', 'strands'],
      ['mcp', 'mount'],
    ])
  })
})

test('by default, a mount point that this process cannot read fails the agent', async (t) => {
  // A hit names a file of the mount, and a file tool of the application opens
  // it in this process. A folder with mode 0o444 lists its names, but no file
  // in it opens.
  if (process.getuid?.() === 0) return t.skip('skipping: root reads each folder')
  for (const mode of [0o000, 0o444]) {
    await withTempDirectory(async (directory) => {
      const manager = new StrandsStash({
        configPath: await writeConfig(directory, false),
        sessionId: 'session-1',
        mountName: 'mount',
        command: await mcpStash(directory, ['search']),
      })
      const mount = join(directory, 'mount')
      await chmod(mount, mode)
      try {
        await assert.rejects(
          manager.initAgent(fakeAgent('Be useful.').agent),
          /cannot read the mount point/,
          mode.toString(8)
        )
      } finally {
        await chmod(mount, 0o755)
        await manager.disconnect()
      }
    })
  }
})

test('with mcp off, the manager does not check the mount point', async (t) => {
  // The shell of the application can run with another file system, such as a
  // sandbox, so this process cannot tell what the shell reads.
  if (process.getuid?.() === 0) return t.skip('skipping: root reads each folder')
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await countingStash(directory, CONTEXT),
      mcp: false,
    })
    const mount = join(directory, 'mount')
    await chmod(mount, 0o000)
    try {
      await manager.initAgent(fakeAgent('Be useful.').agent)
    } finally {
      await chmod(mount, 0o755)
    }
  })
})

test('with mcp off, no client starts and the steering is for a shell', async () => {
  await withTempDirectory(async (directory) => {
    const manager = new StrandsStash({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await mcpStash(directory, ['search']),
      mcp: false,
    })
    const agent = fakeAgent('Be useful.')

    await manager.initAgent(agent.agent)

    assert.deepEqual(agent.tools, [])
    assert.deepEqual(await calls(directory), [
      ['hook', '--name', 'mount', '--event', 'session-start', '--source', 'strands', '--no-mcp'],
    ])
  })
})

test('a read-only mount takes the turns, and the request reaches the next prompt', async () => {
  await withTempDirectory(async (directory) => {
    // The daemon counts the text of each batch, and answers a batch with the
    // request when a note is due. The batch goes every 5 invocations, so the
    // agent reads the request with its next prompt.
    const words = ['one', 'two', 'three', 'four', 'five', 'six']
    const { prompts, ingests } = await invocations(directory, words)

    assert.deepEqual(prompts.slice(0, 5), words.slice(0, 5).map((word) => [{ text: word }]))
    assert.deepEqual(prompts[5], [{ text: 'six' }, { text: REQUEST }])
    assert.equal(ingests.length, 2, 'one batch after the fifth invocation, and one at the flush')
    assert.match(JSON.stringify(ingests[0]), /five/)
    assert.match(JSON.stringify(ingests[1]), /six/)
    assert.doesNotMatch(JSON.stringify(ingests[1]), /Notes checkpoint/, 'the request is not written back or counted')
  })
})

/** A model that answers each prompt, and keeps the content of each prompt. */
class AnswerModel extends Model<BaseModelConfig> {
  readonly prompts: unknown[] = []

  updateConfig(): void {}

  getConfig(): BaseModelConfig {
    return {}
  }

  async *stream(messages: Message[]): AsyncIterable<ModelStreamEvent> {
    this.prompts.push(messages.at(-1)?.content.map((block) => block.toJSON()))
    yield { type: 'modelMessageStartEvent', role: 'assistant' }
    yield { type: 'modelContentBlockDeltaEvent', delta: { type: 'textDelta', text: 'Done.' } }
    yield { type: 'modelContentBlockStopEvent' }
    yield { type: 'modelMessageStopEvent', stopReason: 'endTurn' }
  }
}

/**
 * Run one invocation of {@link AnswerModel} for each of `words`, on a read-only
 * mount, with a fake `stash` whose first ingest answers with the request.
 *
 * The manager has its defaults, so it also starts the client of `stash mcp`. It
 * flushes after the fifth invocation, so its batch is in before the sixth
 * starts, and again at the end. It returns the content of each prompt, and the
 * payload of each ingest.
 */
async function invocations(
  directory: string,
  words: string[]
): Promise<{ prompts: unknown[]; ingests: unknown[] }> {
  const script = join(directory, 'scripted-stash.mjs')
  const log = join(directory, 'ingest.log')
  await writeFile(
    script,
    `import { appendFileSync, existsSync, readFileSync } from 'node:fs'\n` +
      `import { createInterface } from 'node:readline'\n` +
      `const reply = (id, result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, result }) + '\\n')\n` +
      `if (process.argv[2] === 'mcp') {\n` +
      `  createInterface({ input: process.stdin }).on('line', (line) => {\n` +
      `    const { id, method, params } = JSON.parse(line)\n` +
      `    if (method === 'initialize') reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'stash', version: '0' } })\n` +
      `    else if (method === 'tools/list') reply(id, { tools: [{ name: 'search', inputSchema: { type: 'object' } }] })\n` +
      `    else if (id !== undefined) reply(id, {})\n` +
      `  })\n` +
      `} else if (process.argv.includes('session-start')) {\n` +
      `  process.stdout.write(${JSON.stringify(`${CONTEXT}\n`)})\n` +
      `} else if (process.argv.includes('ingest')) {\n` +
      `  const first = !existsSync(${JSON.stringify(log)})\n` +
      `  appendFileSync(${JSON.stringify(log)}, readFileSync(0, 'utf8'))\n` +
      `  if (first) process.stdout.write(${JSON.stringify(`${REQUEST}\n`)})\n` +
      `} else {\n` +
      `  process.stderr.write('an invocation runs no other stash command'); process.exitCode = 2\n` +
      `}\n`,
    'utf8'
  )
  const manager = new StrandsStash({
    configPath: await writeConfig(directory, false),
    sessionId: 'session-1',
    mountName: 'mount',
    command: [process.execPath, script],
  })
  const model = new AnswerModel()
  const agent = new Agent({ model, printer: false, memoryManager: manager })
  try {
    for (const [index, word] of words.entries()) {
      await agent.invoke(word)
      if (index === 4) await manager.flush()
    }
    await manager.flush()
  } finally {
    await manager.disconnect()
  }
  const ingests = (await readFile(log, 'utf8')).trim().split('\n').map((line) => JSON.parse(line))
  return { prompts: model.prompts, ingests }
}

/** The system prompt of an agent that a `StrandsStash` manager initialized. */
async function initialized(
  directory: string,
  systemPrompt: SystemPrompt | undefined
): Promise<SystemPrompt | undefined> {
  const agent = fakeAgent(systemPrompt)
  const manager = new StrandsStash({
    configPath: await writeConfig(directory, false),
    sessionId: 'session-1',
    mountName: 'mount',
    command: await countingStash(directory, CONTEXT),
    mcp: false,
  })
  await manager.initAgent(agent.agent)
  return agent.agent.systemPrompt
}

/** An agent that records what a plugin does to it while it initializes. */
function fakeAgent(systemPrompt?: SystemPrompt): {
  agent: LocalAgent
  middleware: number
  tools: string[]
} {
  const tools: string[] = []
  const state = {
    systemPrompt,
    middleware: 0,
    toolRegistry: {
      add(added: { name: string } | { name: string }[]) {
        tools.push(...[added].flat().map((one) => one.name))
      },
    },
    addMiddleware() {
      state.middleware += 1
      return () => undefined
    },
    addHook() {
      return () => undefined
    },
  }
  return { agent: state as unknown as LocalAgent, get middleware() { return state.middleware }, tools }
}

async function middlewareCount(manager: MemoryManager): Promise<number> {
  const agent = fakeAgent('Be useful.')
  await manager.initAgent(agent.agent)
  return agent.middleware
}

/** A fake `stash` that prints `output` and counts how many times it ran. */
async function countingStash(directory: string, output: string): Promise<string[]> {
  const script = join(directory, 'counting-stash.mjs')
  await writeFile(
    script,
    `import { appendFileSync } from 'node:fs'\n` +
      `appendFileSync(${JSON.stringify(join(directory, 'calls.log'))}, 'x')\n` +
      `process.stdout.write(${JSON.stringify(`${output}\n`)})\n`,
    'utf8'
  )
  return [process.execPath, script]
}

/**
 * A fake `stash` that logs its arguments. `hook` prints the session context,
 * and `mcp` serves `tools` as a stdio MCP server.
 */
async function mcpStash(directory: string, tools: string[]): Promise<string[]> {
  const script = join(directory, 'mcp-stash.mjs')
  await writeFile(
    script,
    `import { appendFileSync } from 'node:fs'\n` +
      `import { createInterface } from 'node:readline'\n` +
      `const args = process.argv.slice(2)\n` +
      `appendFileSync(${JSON.stringify(join(directory, 'calls.jsonl'))}, JSON.stringify(args) + '\\n')\n` +
      `const reply = (id, result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, result }) + '\\n')\n` +
      `if (args[0] !== 'mcp') process.stdout.write(${JSON.stringify(`${CONTEXT}\n`)})\n` +
      `else createInterface({ input: process.stdin }).on('line', (line) => {\n` +
      `  const { id, method, params } = JSON.parse(line)\n` +
      `  if (method === 'initialize') reply(id, { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: 'stash', version: '0' } })\n` +
      `  else if (method === 'tools/list') reply(id, { tools: ${JSON.stringify(tools)}.map((name) => ({ name, inputSchema: { type: 'object' } })) })\n` +
      `  else if (id !== undefined) reply(id, {})\n` +
      `})\n`,
    'utf8'
  )
  return [process.execPath, script]
}

async function calls(directory: string): Promise<string[][]> {
  const log = await readFile(join(directory, 'calls.jsonl'), 'utf8')
  return log.trim().split('\n').map((line) => JSON.parse(line) as string[])
}

async function callCount(directory: string): Promise<number> {
  return (await readFile(join(directory, 'calls.log'), 'utf8')).length
}

/** A Stash config with one memory source, and its mount point. */
async function writeConfig(directory: string, writable: boolean): Promise<string> {
  await mkdir(join(directory, 'mount'), { recursive: true })
  const configPath = join(directory, 'stash.toml')
  await writeFile(
    configPath,
    `version = 1\n` +
      `mount_point = ${JSON.stringify(join(directory, 'mount'))}\n\n` +
      `[sources.team-memory]\nkind = "agentcore-memory"\n` +
      `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n` +
      `auth = { sigv4 = {} }\n` +
      `description = "Team memory"\n` +
      `namespaces = ["/actor/alice/*"]\n` +
      (writable ? `write.trajectory.actor = "alice"\n` : ''),
    'utf8'
  )
  return configPath
}

async function withTempDirectory(body: (directory: string) => Promise<void>): Promise<void> {
  const directory = await realpath(await mkdtemp(join(tmpdir(), 'stash-strands-manager-')))
  try {
    await body(directory)
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}
