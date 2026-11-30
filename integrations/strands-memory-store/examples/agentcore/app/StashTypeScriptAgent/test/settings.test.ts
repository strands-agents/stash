import assert from 'node:assert/strict'
import test from 'node:test'

import { DEFAULT_MODEL_ID, createRunSessionId, loadSettings } from '../settings.js'

const UUID_V4_PATTERN =
  /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/

test('createRunSessionId contains a unique UUID v4', () => {
  const first = createRunSessionId()
  const second = createRunSessionId()

  assert.ok(first.startsWith('stash-run-'))
  assert.match(first.slice('stash-run-'.length), UUID_V4_PATTERN)
  assert.notEqual(first, second)
})

test('loadSettings uses optional defaults', () => {
  const settings = loadSettings({ STASH_CONFIG: '/tmp/stash.toml' })

  assert.equal(settings.configPath, '/tmp/stash.toml')
  assert.equal(settings.mountName, 'agentcore-example')
  assert.equal(settings.command, 'stash')
  assert.equal(settings.modelId, DEFAULT_MODEL_ID)
})

test('loadSettings rejects a missing or relative config path', () => {
  assert.throws(() => loadSettings({}), /STASH_CONFIG/)
  assert.throws(() => loadSettings({ STASH_CONFIG: 'stash.toml' }), /absolute path/)
})

test('loadSettings accepts overrides', () => {
  const settings = loadSettings({
    STASH_CONFIG: '/tmp/stash.toml',
    STASH_MOUNT_NAME: 'team-memory',
    STASH_COMMAND: '/opt/stash/bin/stash',
    BEDROCK_MODEL_ID: 'example.model-v1',
  })

  assert.equal(settings.mountName, 'team-memory')
  assert.equal(settings.command, '/opt/stash/bin/stash')
  assert.equal(settings.modelId, 'example.model-v1')
})
