import { StrandsStash } from '@strands-agents/stash-memory-manager'
import { fileEditor } from '@strands-agents/sdk/vended-tools/file-editor'

import type { RuntimeSettings } from './settings.js'

/**
 * The steering tells the agent to read the files of the mount, and the tools of
 * `stash mcp` read no file. The manager checks at the start that this app can
 * read the mount point, so the tool can open each file. The tool can also write
 * a file, but the files of the mount are read-only.
 */
export const FILE_TOOLS = [fileEditor]

/**
 * The memory of the agent for the configured mount.
 *
 * `StrandsStash` builds the store, and starts `stash mcp` for the mount. The
 * agent searches with its `search` tool, and calls the tools of each source.
 * It opens each file with `FILE_TOOLS`. None of them runs a shell command,
 * so this agent needs no shell. It runs no search on each turn, because the
 * agent asks for one when it wants it.
 */
export function createMemoryManager(settings: RuntimeSettings, sessionId: string): StrandsStash {
  return new StrandsStash({
    configPath: settings.configPath,
    sessionId,
    mountName: settings.mountName,
    command: settings.command,
  })
}
