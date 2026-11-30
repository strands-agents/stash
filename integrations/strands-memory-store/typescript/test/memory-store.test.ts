import assert from 'node:assert/strict'
import { chmod, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import type { MemoryStore } from '@strands-agents/sdk'
import { MemoryManager } from '@strands-agents/sdk'

import { StashError } from '../src/index.js'
import { StashMemoryStore, type StashConfig } from '../src/memory-store.js'

// The suite compiles into a temporary directory, so this path starts at the
// package root that `npm test` runs in, and not at this file.
const EXAMPLE_CONFIG = join(process.cwd(), '..', 'examples', 'agentcore', 'stash.example.toml')

test('constructor derives the HLD contract from TOML', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const config: StashConfig = { configPath, sessionId: 'session-1', mountName: 'mount' }
    const store = new StashMemoryStore(config)
    const memoryStore: MemoryStore = store

    assert.equal(memoryStore.name, 'stash')
    assert.equal(store.maxSearchResults, 5)
    assert.equal(store.mountRoot, join(directory, 'mount'))
    assert.equal(store.writable, true)
    assert.deepEqual(store.extraction, { filter: { exclude: [] } }, 'the store sends the whole turn, as each harness does')
    assert.match(store.description, /team-memory/)
    assert.equal('stop' in store, false)
    const memoryManager = new MemoryManager({ stores: [store], injection: false })
    assert.deepEqual(
      memoryManager.getTools().map((memoryTool) => memoryTool.name),
      ['search_memory'],
      'the store registers no tool, and a plain manager adds its own search tool'
    )
  })
})

test('search ranks, deduplicates, caps, and reads bounded content', async () => {
  await withTempDirectory(async (directory) => {
    const mountRoot = join(directory, 'mount')
    const team = join(mountRoot, 'agentcore-memory', 'team-memory')
    const testMemory = join(mountRoot, 'agentcore-memory', 'codex-test-memory')
    await mkdir(team, { recursive: true })
    await mkdir(testMemory, { recursive: true })
    const duplicate = join(team, 'duplicate.md')
    const preference = join(team, 'preference.md')
    const note = join(testMemory, 'note.md')
    await writeFile(duplicate, 'duplicate contents', 'utf8')
    await writeFile(preference, 'dark mode', 'utf8')
    await writeFile(note, 'lower ranked', 'utf8')
    const configPath = await writeConfig(directory, true, mountRoot)

    const report = {
      version: 1,
      query: 'preferences',
      results: [
        {
          path: '/agentcore-memory/team-memory/actor/alice/*',
          mount: 'agentcore-memory/team-memory',
          hits: [
            { path: duplicate, preview: 'duplicate', score: 0.8 },
            { path: preference, preview: 'dark mode', score: 0.9 },
          ],
        },
        {
          path: '/agentcore-memory/codex-test-memory/actor/alice/*',
          mount: 'agentcore-memory/codex-test-memory',
          hits: [
            { path: duplicate, preview: 'better duplicate', score: 0.95 },
            { path: note, preview: 'note', score: 0.7 },
          ],
        },
      ],
    }
    const command = await fakeStash(directory, report)
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
      maxSearchResults: 3,
      maxContentBytes: 8,
      command,
    })

    const logs: string[] = []
    const originalInfo = console.info
    const entries = await (async () => {
      console.info = (...values: unknown[]) => logs.push(values.map(String).join(' '))
      try {
        return await store.search('preferences', { maxSearchResults: 2 })
      } finally {
        console.info = originalInfo
      }
    })()

    assert.deepEqual(
      entries.map((entry) => entry.content),
      ['duplicat', 'dark mod']
    )
    assert.equal(entries[0]?.metadata?._relevanceScore, 0.95)
    assert.equal(entries[0]?.metadata?.searchPath, '/agentcore-memory/codex-test-memory/actor/alice/*')
    assert.deepEqual(
      (store as unknown as { _searchPaths: readonly string[] })._searchPaths,
      [
        '/agentcore-memory/team-memory/actor/alice/*',
        '/agentcore-memory/codex-test-memory/actor/alice/*',
      ]
    )
    const request = JSON.parse(logs.find((line) => line.includes('stash.search.request')) ?? '{}') as {
      query?: string
      maxSearchResults?: number
    }
    const response = JSON.parse(logs.find((line) => line.includes('stash.search.response')) ?? '{}') as {
      resultCount?: number
      results?: Array<{ path?: string }>
    }
    assert.equal(request.query, 'preferences')
    assert.equal(request.maxSearchResults, 2)
    assert.equal(response.resultCount, 2)
    assert.equal(response.results?.[0]?.path, duplicate)
    assert.doesNotMatch(logs.join('\n'), /duplicate contents/)
  })
})

test('search cuts the content of a hit before a character that does not fit', async () => {
  // The bound of 3 bytes falls inside "€" (3 bytes, at bytes 2 to 4).
  await withTempDirectory(async (directory) => {
    const mountRoot = join(directory, 'mount')
    const folder = join(mountRoot, 'agentcore-memory', 'team-memory')
    await mkdir(folder, { recursive: true })
    const hit = join(folder, 'price.md')
    await writeFile(hit, 'aa€aa', 'utf8')
    const report = {
      version: 1,
      query: 'price',
      results: [
        {
          path: '/agentcore-memory/team-memory/actor/alice/*',
          mount: 'agentcore-memory/team-memory',
          hits: [{ path: hit, preview: 'aa', score: 0.9 }],
        },
      ],
    }
    const store = new StashMemoryStore({
      configPath: await writeConfig(directory, true, mountRoot),
      sessionId: 'session-1',
      mountName: 'mount',
      maxContentBytes: 3,
      command: await fakeStash(directory, report),
    })

    const info = console.info
    console.info = () => undefined
    let entries: Awaited<ReturnType<StashMemoryStore['search']>>
    try {
      entries = await store.search('price')
    } finally {
      console.info = info
    }

    assert.equal(entries.length, 1)
    assert.equal(entries[0]!.content, 'aa')
    assert.equal(entries[0]!.metadata?.truncated, true)
  })
})

test("addMessages sends each turn with its tool calls and results", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const capturePath = join(directory, "payload.json")
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command,
    })

    const receipt = await store.addMessages(
      [
        { role: "user", content: [{ text: "hello" }], trackingId: "m1" },
        {
          role: "assistant",
          content: [
            { text: "checking" },
            {
              toolUse: {
                toolUseId: "tool-1",
                name: "strands_stash_search",
                input: { query: "hello" },
              },
            },
          ],
        },
        {
          role: "user",
          content: [
            {
              toolResult: {
                toolUseId: "tool-1",
                status: "success",
                content: [{ text: "memory hit" }],
              },
            },
            { text: "and now?" },
          ],
        },
        { role: "assistant", content: [{ text: "hi" }] },
      ],
      { sequenceNumbers: [4, 5, 6, 7] }
    )

    assert.deepEqual(receipt, { accepted: 4, runId: "run-1" })
    const payload = JSON.parse(await readFile(capturePath, "utf8")) as {
      batch_id: string
      messages: unknown[]
    }
    assert.equal(payload.batch_id, "run-1:4-7")
    // The order and the JSON are the order and the JSON of the daemon's own
    // harness capture: an assistant speaks and then calls, and a result arrives
    // before the user speaks again.
    assert.deepEqual(payload.messages, [
      { id: "run-1#4", role: "USER", content: "hello" },
      { id: "run-1#5", role: "ASSISTANT", content: "checking" },
      {
        id: "run-1#5:tool1",
        role: "TOOL",
        content: JSON.stringify({
          type: "tool_use",
          name: "strands_stash_search",
          input: { query: "hello" },
        }),
      },
      {
        id: "run-1#6:tool1",
        role: "TOOL",
        content: JSON.stringify({
          type: "tool_result",
          name: "strands_stash_search",
          is_error: false,
          output: "memory hit",
        }),
      },
      { id: "run-1#6", role: "USER", content: "and now?" },
      { id: "run-1#7", role: "ASSISTANT", content: "hi" },
    ])
  })
})

test("addMessages rejects unsupported runtime roles", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command: join(directory, "stash-command-that-does-not-exist"),
    })

    await assert.rejects(
      store.addMessages([{ role: "system", content: [{ text: "policy" }] } as never]),
      /unsupported Strands message role/
    )
  })
})

test("addMessages splits oversize content and batches to ingest limits", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const capturePath = join(directory, "payloads.jsonl")
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command,
    })
    const largeUtf8 = "€".repeat(40_000)
    const messages = [
      { role: "user" as const, content: [{ text: largeUtf8 }] },
      ...Array.from({ length: 11 }, () => ({
        role: "assistant" as const,
        content: [{ text: "x".repeat(100_000) }],
      })),
      ...Array.from({ length: 138 }, () => ({
        role: "assistant" as const,
        content: [{ text: "ok" }],
      })),
    ]

    const receipt = await store.addMessages(messages, {
      sequenceNumbers: messages.map((_, index) => index),
    })

    assert.deepEqual(receipt, { accepted: 150, runId: "run-1" })
    const payloads = (await readFile(capturePath, "utf8"))
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line) as {
        batch_id: string
        messages: Array<{ id: string; content: string }>
      })
    assert.deepEqual(
      payloads.map((payload) => payload.batch_id),
      ["run-1:0-149:1-3", "run-1:0-149:2-3", "run-1:0-149:3-3"]
    )
    for (const payload of payloads) {
      assert.ok(payload.messages.length <= 100)
      assert.ok(
        payload.messages.reduce(
          (total, message) => total + Buffer.byteLength(message.content, "utf8"),
          0
        ) <= 1024 * 1024
      )
      for (const message of payload.messages) {
        assert.ok(Buffer.byteLength(message.content, "utf8") <= 100_000)
      }
    }
    const pieces = payloads
      .flatMap((payload) => payload.messages)
      .filter((message) => message.id.startsWith("run-1#0."))
      .map((message) => message.content)
    assert.equal(pieces.join(""), largeUtf8)
  })
})

test("excludeToolBlocks asks Strands for the words of a turn only", async () => {
  // Strands applies the filter before it calls `addMessages`, so with the option
  // on, a turn that is only a tool call reaches the store empty and writes
  // nothing.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      excludeToolBlocks: true,
    })

    assert.deepEqual(store.extraction, { filter: { exclude: ["toolUse", "toolResult"] } })
  })
})

test("excludeToolBlocks must be a boolean", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    assert.throws(
      () =>
        new StashMemoryStore({
          configPath,
          sessionId: "session-1",
          mountName: "mount",
          excludeToolBlocks: "yes" as never,
        }),
      /excludeToolBlocks must be a boolean/
    )
  })
})

test("addMessages sends a turn that is only a tool call", async () => {
  // The default keeps each tool block, so a turn that is only a call still
  // reaches the mount. A harness of `stash attach` sends that turn too, and a
  // reader of the memory sees one trajectory shape for every agent.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const capturePath = join(directory, "payload.json")
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command,
    })

    const receipt = await store.addMessages(
      [
        {
          role: "assistant",
          content: [
            {
              toolUse: {
                toolUseId: "tool-1",
                name: "strands_stash_read_file",
                input: { path: "/mount/note.md" },
              },
            },
          ],
        },
        {
          role: "user",
          content: [
            {
              toolResult: {
                toolUseId: "tool-2",
                status: "error",
                content: [{ json: { error: "gone" } }],
              },
            },
          ],
        },
      ],
      { sequenceNumbers: [8, 9] }
    )

    assert.deepEqual(receipt, { accepted: 2, runId: "run-1" })
    const payload = JSON.parse(await readFile(capturePath, "utf8")) as {
      messages: Array<{ id: string; role: string; content: string }>
    }
    assert.deepEqual(
      payload.messages.map((message) => [message.id, message.role]),
      [
        ["run-1#8:tool1", "TOOL"],
        ["run-1#9:tool1", "TOOL"],
      ]
    )
    // A result whose call is not in this batch names no tool, as the capture of
    // a harness names none for an id it has not seen.
    assert.deepEqual(JSON.parse(payload.messages[1]!.content), {
      type: "tool_result",
      name: null,
      is_error: true,
      output: '{"error":"gone"}',
    })
  })
})

test('a note request in a prompt is not written back', async () => {
  // Each harness leaves the request out of the turns that it writes back, so
  // the next count does not count it either.
  await withTempDirectory(async (directory) => {
    const capturePath = join(directory, 'payload.json')
    const store = new StashMemoryStore({
      configPath: await writeConfig(directory, true),
      sessionId: 'session-1',
      mountName: 'mount',
      command: await fakeStash(directory, { version: 1, results: [] }, capturePath),
    })
    const request = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it."

    await store.addMessages([{ role: 'user', content: [{ text: 'the question' }, { text: request }] }])

    const payload = JSON.parse(await readFile(capturePath, 'utf8')) as { messages: Array<{ content: string }> }
    assert.deepEqual(payload.messages.map((message) => message.content), ['the question'])
  })
})

test('the request of an ingest is given once', async () => {
  // The daemon answers a batch with the request when a note is due, and a
  // request starts its count again, so the agent gets each request once.
  await withTempDirectory(async (directory) => {
    const request = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it."
    const log = join(directory, 'ingest.log')
    const script = join(directory, 'ingest-stash.mjs')
    await writeFile(
      script,
      `import { appendFileSync, existsSync, readFileSync } from 'node:fs'\n` +
        `const first = !existsSync(${JSON.stringify(log)})\n` +
        `appendFileSync(${JSON.stringify(log)}, JSON.stringify(process.argv.slice(2)) + '\\n')\n` +
        `readFileSync(0)\n` +
        `if (first) process.stdout.write(${JSON.stringify(`${request}\n`)})\n`,
      'utf8'
    )
    const store = new StashMemoryStore({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'mount',
      command: [process.execPath, script],
    })

    await store.addMessages([{ role: 'user', content: [{ text: 'one' }] }])
    const first = store.takeNoteRequest()
    const second = store.takeNoteRequest()
    await store.addMessages([{ role: 'user', content: [{ text: 'two' }] }])

    const calls = (await readFile(log, 'utf8')).trim().split('\n').map((line) => JSON.parse(line) as string[])
    assert.deepEqual(calls.map((args) => args.slice(0, 5)), [['hook', '--name', 'mount', '--event', 'ingest'], ['hook', '--name', 'mount', '--event', 'ingest']])
    assert.deepEqual([first, second, store.takeNoteRequest()], [request, undefined, undefined])
  })
})

test("a long tool output is truncated to stay one record", async () => {
  // A record over the budget splits in the middle of its JSON, and then no
  // reader can parse either part. One search of a mount reaches the budget with
  // the default options, so the output gives way and says that it did.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const capturePath = join(directory, "payload.json")
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command,
    })

    await store.addMessages(
      [
        {
          role: "user",
          content: [
            {
              toolResult: {
                toolUseId: "tool-1",
                status: "success",
                content: [{ text: "x".repeat(300_000) }],
              },
            },
          ],
        },
      ],
      { sequenceNumbers: [1] }
    )

    const payload = JSON.parse(await readFile(capturePath, "utf8")) as {
      messages: Array<{ content: string }>
    }
    assert.equal(payload.messages.length, 1)
    const content = payload.messages[0]!.content
    assert.ok(Buffer.byteLength(content, "utf8") <= 100_000)
    const record = JSON.parse(content) as { type: string; output: string }
    assert.equal(record.type, "tool_result")
    assert.ok(record.output.endsWith("…[truncated]"))
  })
})

test("addMessages skips a turn that holds no words and no tool call", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command: join(directory, "stash-command-that-does-not-exist"),
    })

    const receipt = await store.addMessages(
      [{ role: "user", content: [{ image: { format: "png", source: { bytes: "" } } } as never] }],
      { sequenceNumbers: [8] }
    )

    assert.deepEqual(receipt, { accepted: 0, runId: "run-1" })
  })
})

test('addMessages reports an early child stdin closure', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const script = join(directory, 'close-stdin.mjs')
    await writeFile(
      script,
      `
process.stdin.destroy()
setTimeout(() => process.exit(0), 100)
`,
      'utf8'
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
      runId: 'run-1',
      command: [process.execPath, script],
    })

    await assert.rejects(
      store.addMessages(
        [
          {
            role: 'user',
            content: [{ text: 'x'.repeat(8 * 1024 * 1024) }],
          },
        ],
        { sequenceNumbers: [10] }
      ),
      /failed to receive input/
    )
  })
})

test("addMessages kills a child that exceeds the CLI output limit", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const script = join(directory, "runaway-output.mjs")
    await writeFile(
      script,
      `process.stdin.resume()\nprocess.stdout.write("x".repeat(4 * 1024 * 1024 + 1))\nsetInterval(() => {}, 1000)\n`,
      "utf8"
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command: [process.execPath, script],
      timeoutMs: 5_000,
    })

    await assert.rejects(
      store.addMessages([{ role: "user", content: [{ text: "hello" }] }]),
      /output exceeded the limit/
    )
  })
})

test("search kills a child that exceeds the CLI output limit", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const script = join(directory, "runaway-search-output.mjs")
    await writeFile(
      script,
      `process.stdout.write("x".repeat(4 * 1024 * 1024 + 1))\nsetInterval(() => {}, 1000)\n`,
      "utf8"
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      command: [process.execPath, script],
      timeoutMs: 5_000,
    })

    await assert.rejects(store.search("memory"), /output exceeded the limit/)
  })
})

test("the session context force-kills a child that ignores timeout termination", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const script = join(directory, "ignore-status-term.mjs")
    await writeFile(
      script,
      `process.on("SIGTERM", () => {})\nsetInterval(() => {}, 1000)\n`,
      "utf8"
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      command: [process.execPath, script],
      timeoutMs: 50,
    })

    await assert.rejects(store.sessionContext(), /timed out after 50 ms/)
  })
})

test("addMessages force-kills a child that ignores timeout termination", async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    const script = join(directory, "ignore-term.mjs")
    await writeFile(
      script,
      `process.stdin.resume()\nprocess.on("SIGTERM", () => {})\nsetInterval(() => {}, 1000)\n`,
      "utf8"
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: "session-1",
      mountName: "mount",
      runId: "run-1",
      command: [process.execPath, script],
      timeoutMs: 50,
    })

    await assert.rejects(
      store.addMessages([{ role: "user", content: [{ text: "hello" }] }]),
      /timed out after 50 ms/
    )
  })
})

test('constructor rejects an empty mountName', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    assert.throws(
      () =>
        new StashMemoryStore({
          configPath,
          sessionId: 'session-1',
          mountName: '   ',
        }),
      /mountName must not be empty/
    )
  })
})

test('constructor rejects a missing mountName with an actionable error', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    assert.throws(
      () =>
        // @ts-expect-error deliberately omitting the required mountName
        new StashMemoryStore({ configPath, sessionId: 'session-1' }),
      /mountName is required/
    )
  })
})

test('the session context is what the CLI prints for the mount', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const capturePath = join(directory, 'args.json')
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath, 'steering')
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'team', command })

    assert.equal(await store.sessionContext(), 'steering')
    assert.deepEqual(JSON.parse(await readFile(capturePath, 'utf8')), [
      'hook',
      '--name',
      'team',
      '--event',
      'session-start',
      '--source',
      'strands',
    ])
  })
})

test('without mcp, the session context asks for the steering of a shell', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const capturePath = join(directory, 'args.json')
    const command = await fakeStash(directory, { version: 1, results: [] }, capturePath, 'steering')
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'team', command, mcp: false })

    await store.sessionContext()

    assert.deepEqual(JSON.parse(await readFile(capturePath, 'utf8')), [
      'hook',
      '--name',
      'team',
      '--event',
      'session-start',
      '--source',
      'strands',
      '--no-mcp',
    ])
  })
})

test('the MCP server is stash mcp of the mount, with the whole environment and the session', async () => {
  // The MCP SDK gives a server only `HOME`, `PATH`, and a few more, and
  // `stash mcp` needs the roots that the other `stash` calls get.
  await withTempDirectory(async (directory) => {
    const store = new StashMemoryStore({
      configPath: await writeConfig(directory, false),
      sessionId: 'session-1',
      mountName: 'team',
      command: ['uv', 'run', 'stash'],
    })
    // `stash mcp` takes the session of a note from `STRANDS_SESSION_ID`, also
    // when the app inherits the variable of another app.
    const before = { ...process.env }
    process.env.STASH_DATA_ROOT = '/data'
    process.env.STRANDS_SESSION_ID = 'another-app'
    try {
      const server = store.mcpServer()
      assert.equal(server.command, 'uv')
      assert.deepEqual(server.args, ['run', 'stash', 'mcp', 'team'])
      assert.equal(server.env?.STASH_DATA_ROOT, '/data')
      assert.equal(server.env?.STRANDS_SESSION_ID, 'session-1')
    } finally {
      for (const key of Object.keys(process.env)) delete process.env[key]
      Object.assign(process.env, before)
    }
  })
})

test('a session ID that stash refuses is refused', async () => {
  // `stash` refuses the same IDs at each ingest, count, and note.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    for (const sessionId of ['', ' ', 'user@example.com', '-run', 'a'.repeat(101)]) {
      assert.throws(
        () => new StashMemoryStore({ configPath, sessionId, mountName: 'team' }),
        /sessionId must match/,
        sessionId
      )
    }
    new StashMemoryStore({ configPath, sessionId: 'a'.repeat(100), mountName: 'team' })
  })
})

test('mcp must be a boolean', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, true)
    assert.throws(
      () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount', mcp: 'yes' as never }),
      /mcp must be a boolean/
    )
  })
})

test('the session context refuses an empty answer and passes on the warning', async () => {
  // The CLI prints nothing when no daemon answers, or the mount does not exist
  // or is not ready, and an agent with no steering cannot find its mount.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const script = join(directory, 'silent.mjs')
    await writeFile(script, `process.stderr.write('the daemon is not running')\n`, 'utf8')
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'team',
      command: [process.execPath, script],
    })

    await assert.rejects(store.sessionContext(), (error: unknown) => {
      assert.ok(error instanceof StashError)
      assert.match(error.message, /no session context.*daemon is not running/s)
      // The text says what to run, because the mount is started outside the app.
      assert.match(error.message, new RegExp(`stash create team --config ${configPath}`))
      return true
    })
  })
})

test('a hook call runs as sh -c, with each argument quoted, and a search does not', async () => {
  // In a box, only the box's shell runs the box's `stash` tool.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    // A command path with a space and a quote, so the `sh -c` line must quote it.
    const bin = join(directory, "my bin's dir")
    await mkdir(bin)
    const fake = join(bin, 'stash')
    await writeFile(fake, '#!/bin/sh\nprintf "%s|" "$@"\n', 'utf8')
    await chmod(fake, 0o755)
    // A `sh` on PATH that records how the store starts it, then runs the real one.
    const shells = join(directory, 'shell')
    await mkdir(shells)
    const record = join(directory, 'sh-args')
    await writeFile(join(shells, 'sh'), `#!/bin/sh\nprintf "%s\\n" "$@" > '${record}'\nexec /bin/sh "$@"\n`, 'utf8')
    await chmod(join(shells, 'sh'), 0o755)
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: "it's mine", command: [fake] })
    const originalPath = process.env.PATH
    try {
      process.env.PATH = `${shells}:/usr/bin:/bin`
      assert.equal(await store.sessionContext(), "hook|--name|it's mine|--event|session-start|--source|strands|")
      const quoted = `'${fake.replace(/'/g, `'"'"'`)}'`
      assert.deepEqual((await readFile(record, 'utf8')).split('\n').filter(Boolean), [
        '-c',
        `exec ${quoted} hook --name 'it'"'"'s mine' --event session-start --source strands`,
      ])
      await rm(record)
      const search = await (store as unknown as { _run(args: string[], operation: string): Promise<{ stdout: string }> })._run(
        ['search', 'team', 'a; $(id)'],
        'search'
      )
      assert.equal(search.stdout, 'search|team|a; $(id)|')
    } finally {
      process.env.PATH = originalPath
    }
    await assert.rejects(readFile(record, 'utf8'), /ENOENT/, 'a search starts stash without sh')
  })
})

test('with the default command, the session context logs nothing about PATH', async () => {
  // In a box, `stash` is a tool of the box's shell and no file on PATH, and the
  // session-start call already ran it by name through `sh`.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const bin = join(directory, 'bin')
    await mkdir(bin)
    await writeFile(join(bin, 'sh'), '#!/bin/sh\nprintf steering\n', 'utf8')
    await chmod(join(bin, 'sh'), 0o755)
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'team' })
    const originalPath = process.env.PATH
    const lines: string[] = []
    const originalInfo = console.info
    console.info = (line: string) => lines.push(line)
    try {
      process.env.PATH = bin
      assert.equal(await store.sessionContext(), 'steering')
    } finally {
      console.info = originalInfo
      process.env.PATH = originalPath
    }
    assert.doesNotMatch(lines.join('\n'), /not on PATH/)
  })
})

test('the session context tells a shell agent that stash is not on PATH', async () => {
  // The steering names `stash search`. An agent that reads the mount with its
  // own shell needs that command by name; the three memory tools do not.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const command = await fakeStash(directory, { version: 1, results: [] }, undefined, 'steering')
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'team', command })
    const originalPath = process.env.PATH
    const lines: string[] = []
    const originalInfo = console.info
    console.info = (line: string) => lines.push(line)
    try {
      // A PATH with `sh` and no `stash`: the store runs each call through `sh`.
      const shOnly = join(directory, 'sh-only')
      await mkdir(shOnly)
      await symlink('/bin/sh', join(shOnly, 'sh'))
      process.env.PATH = shOnly
      await store.sessionContext()
    } finally {
      console.info = originalInfo
      process.env.PATH = originalPath
    }

    assert.match(lines.join('\n'), /stash is not on PATH/)
  })
})

test('the session context is asked of the CLI one time', async () => {
  // Two agents can share one manager, and each one puts the context in its own
  // system prompt. The mount is the same, so the second costs no call.
  await withTempDirectory(async (directory) => {
    const configPath = await writeConfig(directory, false)
    const capturePath = join(directory, 'calls.log')
    const script = join(directory, 'counting.mjs')
    await writeFile(
      script,
      `import { appendFileSync } from 'node:fs'\n` +
        `appendFileSync(${JSON.stringify(capturePath)}, 'x')\n` +
        `process.stdout.write('steering\\n')\n`,
      'utf8'
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'team',
      command: [process.execPath, script],
    })

    assert.equal(await store.sessionContext(), 'steering')
    assert.equal(await store.sessionContext(), 'steering')
    assert.equal((await readFile(capturePath, 'utf8')).length, 1)
  })
})

test('search rejects a result outside the configured mount', async () => {
  await withTempDirectory(async (directory) => {
    const mountRoot = join(directory, 'mount')
    await mkdir(mountRoot)
    const outside = join(directory, 'outside.md')
    await writeFile(outside, 'secret', 'utf8')
    const configPath = await writeConfig(directory, false, mountRoot)
    const command = await fakeStash(directory, reportFor(outside))
    const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount', command })

    await assert.rejects(store.search('query'), /outside the configured mount/)
  })
})

test('each mount takes the whole turn, whether or not a source writes it back', async () => {
  // The daemon takes the turns of each mount, as it takes those of a harness:
  // a source that writes back sends them, the read tracker of the mount reads
  // them, and the daemon counts their text for the notes.
  const memory =
    `[sources.team-memory]\nkind = "agentcore-memory"\n` +
    `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n` +
    `namespaces = ["/actor/alice/*"]\n`
  const mcp = `[sources.issues]\nkind = "mcp"\nurl = "https://example.invalid/mcp"\n`
  for (const [what, sources] of [
    ['no source', ''],
    ['a memory that does not write back', memory],
    ['a memory that writes back', `${memory}write.trajectory.actor = "alice"\n`],
    ['an mcp source', `${mcp}write.trajectory.actor = "alice"\n`],
  ] as const) {
    await withTempDirectory(async (directory) => {
      const configPath = join(directory, 'stash.toml')
      await writeFile(
        configPath,
        `version = 1\nmount_point = ${JSON.stringify(join(directory, 'mount'))}\n\n${sources}`,
        'utf8'
      )
      const store = new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount' })

      assert.equal(store.writable, true, what)
      assert.deepEqual(store.extraction, { filter: { exclude: [] } }, what)
    })
  }
})

test('a blank actor is rejected', async () => {
  // Mirrors the Rust daemon: `write.trajectory` needs an actor.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\n` +
        `mount_point = ${JSON.stringify(join(directory, 'mount'))}\n\n` +
        `[sources.team-memory]\nkind = "agentcore-memory"\n` +
        `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n` +
        `write.trajectory.actor = " "\n`,
      'utf8'
    )
    assert.throws(
      () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'team-memory' }),
      /write.trajectory.actor is blank/
    )
  })
})

test('a search covers every source, whatever its kind', async () => {
  // The daemon shows each source below one folder for each part of its kind,
  // then its name. A kind that cannot search returns no hit, and the other
  // paths still search, so the agent reaches every source through the one
  // search tool.
  await withTempDirectory(async (directory) => {
    const mountRoot = join(directory, 'mount')
    await mkdir(mountRoot, { recursive: true })
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\n` +
        `mount_point = ${JSON.stringify(mountRoot)}\n\n` +
        `[sources.team-memory]\nkind = "agentcore-memory"\n` +
        `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n` +
        `namespaces = ["/actor/alice/*", "/team"]\n\n` +
        `[sources.issues]\nkind = "mcp"\nurl = "https://example.invalid/mcp"\n\n` +
        `[sources.web]\nkind = "gateway.web-search"\n` +
        `endpoint = "https://example.invalid/gateway"\n`,
      'utf8'
    )
    const capturePath = join(directory, 'search-args.json')
    const command = await fakeStash(directory, { version: 1, query: 'q', results: [] }, capturePath)
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
      command,
    })

    assert.deepEqual(await store.search('q'), [])
    const args = JSON.parse(await readFile(capturePath, 'utf8')) as string[]
    assert.deepEqual(
      args.filter((_value, index) => args[index - 1] === '--path'),
      [
        '/agentcore-memory/team-memory/actor/alice/*',
        '/agentcore-memory/team-memory/team',
        '/mcp/issues/*',
        '/gateway/web-search/web/*',
      ]
    )
    assert.match(store.description, /issues/)
    assert.match(store.description, /web/)
  })
})

test('a source with no kind is rejected', async () => {
  // `stash` refuses the same file: each source names its own kind.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\n` +
        `mount_point = ${JSON.stringify(join(directory, 'mount'))}\n\n` +
        `[sources.team-memory]\n` +
        `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n`,
      'utf8'
    )
    assert.throws(
      () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount' }),
      /has no kind/
    )
  })
})

test('the shipped example config builds a writable store', async () => {
  const store = new StashMemoryStore({
    configPath: EXAMPLE_CONFIG,
    sessionId: 'session-1',
    mountName: 'agentcore-example',
  })

  assert.equal(store.writable, true)
  assert.match(store.description, /agent-memory/)
})

test('a search of a mount with no source is empty', async () => {
  // `stash search` needs at least one `--path`, and this config gives none. The
  // local store has no search, so the answer is empty, and the store must not
  // run a command that always exits 1.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\nmount_point = ${JSON.stringify(join(directory, 'mount'))}\n`,
      'utf8'
    )
    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
      command: '/bin/false',
    })

    assert.deepEqual(await store.search('anything'), [])
  })
})

test('sources that are not tables are rejected', async () => {
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    for (const sources of ['sources = "x"', 'sources = { agentcore-memory = "x" }']) {
      await writeFile(configPath, `version = 1\nmount_point = "/tmp/mount"\n${sources}\n`, 'utf8')
      assert.throws(
        () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount' }),
        /must be a table/,
        sources
      )
    }
  })
})

test('a config of the shape before version 1 is rejected', async () => {
  // `stash` refuses the [context] shape, so a store that read it would send the
  // agent to a mount that the daemon never serves. A file with no version reads
  // as the current version, as `stash` reads it.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    for (const [text, expected] of [
      ['[context]\nmount_point = "/tmp/mount"\n', /shape before version 1/],
      ['version = 2\nmount_point = "/tmp/mount"\n', /this store reads version 1/],
    ] as const) {
      await writeFile(configPath, text, 'utf8')
      assert.throws(
        () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount' }),
        expected,
        text
      )
    }
  })
})

test('a config with no version reads as the current version', async () => {
  // `stash` makes `version` optional, so a store that required it would refuse
  // the minimal config that `docs/user/configuration.md` documents.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `mount_point = ${JSON.stringify(join(directory, 'mount'))}\n`,
      'utf8'
    )

    const store = new StashMemoryStore({
      configPath,
      sessionId: 'session-1',
      mountName: 'mount',
    })

    assert.equal(store.mountRoot, join(directory, 'mount'))
  })
})

test('a config that is not TOML is rejected', async () => {
  // A Stash config is TOML, as the daemon reads it. A YAML example must
  // fail by name, and not parse into an empty mount.
  await withTempDirectory(async (directory) => {
    const configPath = join(directory, 'stash.toml')
    await writeFile(configPath, 'context:\n  mount_point: /tmp/mount\n', 'utf8')

    assert.throws(
      () => new StashMemoryStore({ configPath, sessionId: 'session-1', mountName: 'mount' }),
      /is not valid TOML/
    )
  })
})

async function writeConfig(
  directory: string,
  writable: boolean,
  mountRoot = join(directory, 'mount')
): Promise<string> {
  const configPath = join(directory, 'stash.toml')
  await writeFile(
    configPath,
    `version = 1\n` +
      `mount_point = ${JSON.stringify(mountRoot)}\n\n` +
      `[sources.team-memory]\nkind = "agentcore-memory"\n` +
      `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n` +
      `description = "Team memory"\n` +
      `namespaces = ["/actor/alice/*"]\n\n` +
      `[sources.codex-test-memory]\nkind = "agentcore-memory"\n` +
      `arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-memory-abcdefghij"\n` +
      `namespaces = ["/actor/alice/*"]\n` +
      (writable ? `write.trajectory.actor = "alice"\n` : ''),
    'utf8'
  )
  return configPath
}

/**
 * A fake `stash` command.
 *
 * `search` prints `report`. `hook --event session-start` prints
 * `sessionContext` and writes its arguments to `capturePath` as JSON.
 * `hook --event ingest` appends its standard input to `capturePath`.
 */
async function fakeStash(
  directory: string,
  report: object,
  capturePath?: string,
  sessionContext = ''
): Promise<readonly string[]> {
  const script = join(directory, `fake-stash-${Math.random().toString(16).slice(2)}.mjs`)
  await writeFile(
    script,
    `
import { appendFileSync, writeFileSync } from 'node:fs'
const args = process.argv.slice(2)
const capturePath = args.shift()
const command = args[0]
if (command === 'search') {
  if (capturePath !== '-') writeFileSync(capturePath, JSON.stringify(args))
  process.stdout.write(${JSON.stringify(JSON.stringify(report))})
} else if (command === 'hook' && args.includes('session-start')) {
  if (capturePath !== '-') writeFileSync(capturePath, JSON.stringify(args))
  process.stdout.write(${JSON.stringify(`${sessionContext}\n`)})
} else if (command === 'hook' && args.includes('ingest')) {
  let input = ''
  process.stdin.setEncoding('utf8')
  for await (const chunk of process.stdin) input += chunk
  if (capturePath !== '-') appendFileSync(capturePath, input)
} else {
  process.stderr.write('unexpected command: ' + command)
  process.exit(9)
}
`,
    'utf8'
  )
  return [process.execPath, script, capturePath ?? '-']
}

function reportFor(path: string): object {
  return {
    version: 1,
    query: 'query',
    results: [
      {
        path: '/agentcore-memory/team-memory/actor/alice/*',
        mount: 'agentcore-memory/team-memory',
        hits: [{ path, preview: 'preview', score: 0.9 }],
      },
    ],
  }
}

async function withTempDirectory(work: (directory: string) => Promise<void>): Promise<void> {
  const directory = await mkdtemp(join(tmpdir(), 'stash-memory-store-'))
  try {
    await work(directory)
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}
