import { randomUUID } from 'node:crypto'
import { isAbsolute, resolve } from 'node:path'

export const DEFAULT_MODEL_ID = 'global.anthropic.claude-sonnet-4-5-20250929-v1:0'
export const DEFAULT_MOUNT_NAME = 'agentcore-example'

export function createRunSessionId(): string {
  return 'stash-run-' + randomUUID()
}

export interface RuntimeSettings {
  configPath: string
  mountName: string
  command: string
  modelId: string
}

/**
 * The environment that the memory manager needs.
 *
 * Only `STASH_CONFIG` has no default, because which mount to read is a choice
 * that this example cannot make for you. A blank value takes the default.
 */
export function loadSettings(
  environment: NodeJS.ProcessEnv = process.env
): RuntimeSettings {
  const configValue = environment.STASH_CONFIG?.trim() ?? ''
  if (configValue.length === 0) {
    throw new Error('STASH_CONFIG must point to a Stash TOML file.')
  }
  if (!isAbsolute(configValue)) {
    throw new Error('STASH_CONFIG must be an absolute path.')
  }

  return {
    configPath: resolve(configValue),
    mountName: environment.STASH_MOUNT_NAME?.trim() || DEFAULT_MOUNT_NAME,
    command: environment.STASH_COMMAND?.trim() || 'stash',
    modelId: environment.BEDROCK_MODEL_ID?.trim() || DEFAULT_MODEL_ID,
  }
}
