import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { join } from 'node:path'
import test from 'node:test'

test('AgentCore runtime uses the compiled TypeScript entrypoint', async () => {
  const configPath = join(process.cwd(), '..', '..', 'agentcore', 'agentcore.json')
  const config = JSON.parse(await readFile(configPath, 'utf8')) as {
    runtimes: Array<{ name: string; entrypoint: string }>
  }
  const runtime = config.runtimes.find((candidate) => candidate.name === 'StashTypeScriptAgent')

  assert.ok(runtime)
  assert.equal(runtime.entrypoint, 'dist/main.js')
})
