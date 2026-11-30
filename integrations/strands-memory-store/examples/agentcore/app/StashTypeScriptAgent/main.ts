import { Agent } from '@strands-agents/sdk'
import { BedrockModel } from '@strands-agents/sdk/models/bedrock'
import { BedrockAgentCoreApp } from 'bedrock-agentcore/runtime'
import { z } from 'zod'

import { SYSTEM_PROMPT } from './prompt.js'
import { createRunSessionId, loadSettings } from './settings.js'
import { FILE_TOOLS, createMemoryManager } from './store.js'

const RUN_SESSION_ID = createRunSessionId()
const SETTINGS = loadSettings()
const MEMORY = createMemoryManager(SETTINGS, RUN_SESSION_ID)

const AGENT = new Agent({
  model: new BedrockModel({ modelId: SETTINGS.modelId }),
  systemPrompt: SYSTEM_PROMPT,
  tools: FILE_TOOLS,
  memoryManager: MEMORY,
})

// `initialize()` runs the manager, which proves that the mount serves and adds
// its session context to the prompt. The agent would run it before its first
// turn. It runs here, so a mount that does not serve fails the start of the app
// and not the first ask.
await AGENT.initialize()

const app = new BedrockAgentCoreApp({
  invocationHandler: {
    requestSchema: z.object({ prompt: z.string().trim().min(1) }),
    async *process(payload) {
      for await (const event of AGENT.stream(payload.prompt)) {
        if (
          event.type === 'modelStreamUpdateEvent' &&
          event.event?.type === 'modelContentBlockDeltaEvent' &&
          event.event.delta?.type === 'textDelta'
        ) {
          yield { data: event.event.delta.text }
        }
      }

      // Stash accepts a write into a durable local queue. Flush at the end of
      // each invocation, so the newest turn is not left buffered.
      await MEMORY.flush()
    },
  },
})

console.info(`Stash run session ID: ${RUN_SESSION_ID}`)
app.run({ port: Number.parseInt(process.env.PORT ?? '8080', 10) })
