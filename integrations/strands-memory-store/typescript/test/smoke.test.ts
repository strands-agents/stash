import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { accessSync, constants, statSync } from 'node:fs'
import { mkdtemp, readdir, realpath, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { delimiter, join } from 'node:path'
import process from 'node:process'
import test from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'

import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js'
import { McpClient } from '@strands-agents/sdk'

import { StashError } from '../src/index.js'
import { StashMemoryStore } from '../src/memory-store.js'

const READY_WAIT_MS = 30_000

test('a local-only mount initializes and shows its sources pages with the stash on PATH', async (t) => {
  const binary = findOnPath('stash')
  if (binary === undefined) {
    t.skip('skipping: no stash on PATH')
    return
  }

  const home = await realpath(await mkdtemp(join(tmpdir(), 'stash-smoke-')))
  const saved = { ...process.env }
  // The store's CLI calls inherit this environment, so they reach the daemon
  // of this HOME and never the user's.
  for (const key of Object.keys(process.env)) {
    if (key.startsWith('STASH_')) delete process.env[key]
  }
  process.env.HOME = home
  // An app that a Claude Code session started has its variable too.
  process.env.CLAUDE_CODE_SESSION_ID = 'outer-harness'
  try {
    // A release before the session-start hook for Strands, or before its
    // `--no-mcp`, exits 1 here.
    try {
      run(binary, 'hook', '--event', 'session-start', '--source', 'strands', '--name', 'probe', '--no-mcp')
    } catch (error) {
      const stderr = String((error as { stderr?: unknown }).stderr)
      if (!stderr.includes('is not a harness') && !stderr.includes("'--no-mcp'")) throw error
      t.skip(`skipping: ${binary} has no session-start hook for Strands with --no-mcp`)
      return
    }
    const configPath = join(home, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\nmount_point = ${JSON.stringify(join(home, 'mnt'))}\nextraction = { enabled = true }\n`,
      'utf8'
    )
    run(binary, 'daemon', 'start')
    try {
      run(binary, 'create', 'smoke', '--config', configPath)
      const store = new StashMemoryStore({
        configPath,
        sessionId: 'smoke-session',
        mountName: 'smoke',
        command: binary,
      })
      // The steering names the mount and sends the agent to these pages first.
      const context = await sessionContextWhenReady(store)
      assert.ok(context.includes('<!-- BEGIN strands-stash -->'), context)
      assert.ok(context.includes(`\`${store.mountRoot}\``), context)
      const pages = (await readdir(join(store.mountRoot, '_sources'))).filter((file) => file.endsWith('.md'))
      assert.ok(pages.length > 0)
      // By default, the steering names the tools of `stash mcp`.
      assert.ok(context.includes('the `stash` MCP server'), context)
      const client = new McpClient({ transport: new StdioClientTransport(store.mcpServer()) })
      try {
        const tools = await client.listTools()
        assert.ok(tools.some((served) => served.name === 'search'))
        const saveNote = tools.find((served) => served.name === 'save_note')
        assert.ok(saveNote)
        const saved = await client.callTool(saveNote, {
          topic: 'Build steps',
          body: '## Key facts\n- Run the tests.\n',
        })
        // The note of the agent goes to the folder of the session of the store,
        // not to that of the harness of the app.
        assert.match(JSON.stringify(saved), /\/local\/memories\/smoke-session\/build-steps\.md/)
        // The mount has no source that writes back, and still counts each
        // batch. The note above starts the count again; 90,000 characters are
        // 22,500 tokens, and a note is due at 45,000.
        const asked: Array<string | undefined> = []
        for (const word of ['one', 'two', 'three']) {
          await store.addMessages([{ role: 'user', content: [{ text: word + 'a'.repeat(90_000) }] }])
          asked.push(store.takeNoteRequest())
        }
        assert.deepEqual([asked[0], asked[2]], [undefined, undefined], String(asked))
        assert.ok((asked[1] ?? '').startsWith('Notes checkpoint: '), String(asked))
      } finally {
        await client.disconnect()
      }
    } finally {
      run(binary, 'daemon', 'stop')
    }
  } finally {
    for (const key of Object.keys(process.env)) delete process.env[key]
    Object.assign(process.env, saved)
    await rm(home, { recursive: true, force: true })
  }
})

function findOnPath(name: string): string | undefined {
  for (const directory of (process.env.PATH ?? '').split(delimiter)) {
    if (directory.length === 0) continue
    const candidate = join(directory, name)
    try {
      accessSync(candidate, constants.X_OK)
      if (statSync(candidate).isFile()) return candidate
    } catch {}
  }
  return undefined
}

function run(binary: string, ...args: string[]): void {
  execFileSync(binary, args, { encoding: 'utf8', timeout: 60_000, stdio: ['ignore', 'pipe', 'pipe'] })
}

async function sessionContextWhenReady(store: StashMemoryStore): Promise<string> {
  const deadline = Date.now() + READY_WAIT_MS
  for (;;) {
    try {
      return await store.sessionContext()
    } catch (error) {
      if (!(error instanceof StashError) || Date.now() > deadline) throw error
    }
    await sleep(200)
  }
}
