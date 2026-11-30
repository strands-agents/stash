import assert from 'node:assert/strict'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'

import { Agent } from '@strands-agents/sdk'

import { FILE_TOOLS, createMemoryManager } from '../store.js'

async function withSettings(
  use: (settings: {
    configPath: string
    mountName: string
    command: string
    modelId: string
  }) => Promise<void>
): Promise<void> {
  const directory = await mkdtemp(join(tmpdir(), 'stash-example-store-'))
  try {
    const configPath = join(directory, 'stash.toml')
    await writeFile(
      configPath,
      `version = 1\nmount_point = ${JSON.stringify(join(directory, 'mnt'))}\n`,
      'utf8'
    )
    // The fake prints a session context only for the session-start hook of
    // `team-memory`, as the real CLI does for a mount that is `ready`. For any
    // other mount it prints nothing, so a store that asks about one fails.
    const command = join(directory, 'stash')
    await writeFile(
      command,
      `#!${process.execPath}\n` +
        'const argv = process.argv.slice(2)\n' +
        "const asked = argv[0] === 'hook' && argv[argv.indexOf('--name') + 1] === 'team-memory'\n" +
        "if (asked) process.stdout.write('<!-- BEGIN strands-stash -->\\nsteering\\n')\n",
      { mode: 0o755 }
    )

    await use({ configPath, mountName: 'team-memory', command, modelId: 'example.model-v1' })
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
}

test('the memory manager checks the configured mount', async () => {
  await withSettings(async (settings) => {
    await createMemoryManager(settings, 'stash-run-1').store.sessionContext()

    const other = createMemoryManager({ ...settings, mountName: 'other' }, 'stash-run-1')

    await assert.rejects(other.store.sessionContext(), /no session context/)
  })
})

// The manager adds no tool: the agent searches with the tools of the `stash mcp`
// server, which the manager starts with the agent.
test('the memory manager searches the mount with the tools of stash mcp', async () => {
  await withSettings(async (settings) => {
    const manager = createMemoryManager(settings, 'stash-run-1')

    assert.ok(manager.store.mcp)
    assert.deepEqual(manager.getTools(), [])
  })
})

// This app gives the agent no shell, so it opens each file of the mount with
// its file tool.
test('the agent opens a read-only file of the mount with its file tool', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'stash-example-file-'))
  try {
    const page = join(directory, 'memory.md')
    await writeFile(page, 'the memory source\n', { mode: 0o444 })
    const agent = new Agent({ tools: FILE_TOOLS })

    const result = await agent.tool.fileEditor.invoke(
      { command: 'view', path: page },
      { recordDirectToolCall: false }
    )

    assert.equal(result.status, 'success')
    assert.match(JSON.stringify(result.content), /the memory source/)
  } finally {
    await rm(directory, { recursive: true, force: true })
  }
})
