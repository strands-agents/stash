import assert from 'node:assert/strict'
import test from 'node:test'

import { SYSTEM_PROMPT } from '../prompt.js'

test('system prompt defines an SDE best-practices agent', () => {
  const normalized = SYSTEM_PROMPT.toLowerCase()

  assert.match(normalized, /senior software development engineer/)
  assert.match(normalized, /software engineering best practices/)
  assert.match(normalized, /security/)
  assert.match(normalized, /reliability/)
  assert.match(normalized, /testability/)
  assert.match(normalized, /long-term memory only when it is relevant/)
})

test('system prompt names no Stash tool', () => {
  // The session context, which the manager adds after this prompt, names each
  // tool. A name here too would go stale when the store renames one.
  assert.doesNotMatch(SYSTEM_PROMPT, /strands_stash_/)
})
