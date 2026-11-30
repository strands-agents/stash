import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { access, open, opendir, realpath } from 'node:fs/promises'
import { accessSync, constants, readFileSync as readFileSyncNow, statSync } from 'node:fs'
import { delimiter, isAbsolute, join, relative, resolve, sep } from 'node:path'
import process from 'node:process'
import { StringDecoder } from 'node:string_decoder'
import { parse as parseToml } from 'smol-toml'
import type { StdioServerParameters } from '@modelcontextprotocol/sdk/client/stdio.js'
import type {
  AddMessagesContext,
  ExtractionConfig,
  JSONValue,
  MemoryEntry,
  MemoryStore,
  MemoryStoreConfig,
  MessageData,
  SearchOptions,
} from '@strands-agents/sdk'

const SEARCH_JSON_VERSION = 1
const INGEST_PAYLOAD_VERSION = 1
// The config shape that this store reads. `stash` reads only its own version
// too, so a file of another version needs another store, not a guess.
const CONFIG_VERSION = 1
// Only a memory kind takes the turns of the agent back, so only its source may
// carry `write.trajectory`. The daemon refuses it on any other kind.
const MEMORY_KIND = 'agentcore-memory'
// What Strands leaves out of a turn by default, and what `excludeToolBlocks`
// asks for.
const TOOL_BLOCKS = ['toolUse', 'toolResult'] as const
// What `toolRecordJson` writes in place of the bytes that did not fit.
const TRUNCATION_MARKER = '…[truncated]'
// The first sentence of each note request, `REQUEST_START` in `stash-sync`. The
// manager adds a request to a prompt, and each harness leaves the request out of
// the turns, so `messageText` leaves it out too.
const NOTE_REQUEST_START = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work."
// A session ID that `stash` takes, `SessionId` in `stash-backend`: it names the
// folder of the notes of the session.
const SESSION_ID = /^[A-Za-z0-9][A-Za-z0-9_-]{0,99}$/
const INGEST_MAX_MESSAGES = 100
const INGEST_MAX_MESSAGE_BYTES = 100_000
const INGEST_MAX_BATCH_BYTES = 1024 * 1024
const DEFAULT_MAX_SEARCH_RESULTS = 5
const DEFAULT_MAX_CONTENT_BYTES = 64 * 1024
const DEFAULT_TIMEOUT_MS = 15_000
const MAX_CLI_OUTPUT_BYTES = 4 * 1024 * 1024
const FORCE_KILL_GRACE_MS = 1_000

/**
 * Configuration for {@link StrandsStash} and the store that it builds.
 *
 * StrandsStash derives the store name, description, writability, and extraction
 * settings from its TOML configuration, so only the Stash-specific fields are
 * here.
 */
export type StashConfig = Omit<
  MemoryStoreConfig,
  'name' | 'description' | 'writable' | 'extraction'
> & {
  configPath: string
  sessionId: string
  mountName: string
  maxContentBytes?: number
  command?: string | readonly string[]
  timeoutMs?: number
  runId?: string

  /**
   * A write-back sends the whole turn, as each harness of `stash attach` does.
   * True asks for the Strands default instead: each `toolUse` and `toolResult`
   * block goes away, and only the words of a turn are written.
   */
  excludeToolBlocks?: boolean

  /**
   * True (the default) gives the agent the tools of `stash mcp`, and the
   * steering names them. False gives it no tool, and the steering names
   * `stash search` and `stash tool call` for a shell that the application gives
   * the agent.
   */
  mcp?: boolean
}

interface CommandOutput {
  stdout: string
  stderr: string
}

interface ParsedConfig {
  mountRoot: string
  searchPaths: readonly string[]
  description: string
}

interface IngestMessagePayload {
  id: string
  role: "USER" | "ASSISTANT" | "TOOL"
  content: string
}

interface MessageRecord {
  role: IngestMessagePayload['role']
  suffix: string
  content: string
}

interface SearchReport {
  version: number
  results: unknown[]
}

interface Candidate {
  path: string
  preview: string
  score: number | undefined
  searchPath: string
  mount: string
  order: number
}

export class StashError extends Error {
  constructor(message: string, options?: ErrorOptions) {
    super(message, options)
    this.name = 'StashError'
  }
}

/**
 * The Strands memory store of one Stash mount.
 *
 * {@link StrandsStash} owns this store, and the package does not export it. A
 * `MemoryManager` applies `injection` to every store that it holds, and a Stash
 * mount needs it off, so the manager holds this store alone.
 *
 * The store registers no tool: the agent reads the mount with the tools of
 * `stash mcp`, or with a shell. {@link StashMemoryStore.addMessages} sends the
 * turns of the agent back to the mount. It has no `initialize`, because
 * {@link StashMemoryStore.sessionContext} proves the mount.
 */
export class StashMemoryStore implements MemoryStore {
  readonly name = 'stash' as const
  readonly description: string
  readonly maxSearchResults: number
  readonly writable: boolean
  readonly extraction: ExtractionConfig

  private readonly _configPath: string
  private readonly _sessionId: string
  private readonly _mountName: string
  private readonly _runId: string
  private readonly _mountRoot: string
  private readonly _searchPaths: readonly string[]
  private readonly _maxContentBytes: number
  private readonly _command: readonly string[]
  private readonly _mcp: boolean
  private readonly _timeoutMs: number
  private _nextSequence = 0
  private _sessionContext: string | undefined
  private _noteRequest: string | undefined

  constructor(config: StashConfig) {
    if (typeof config.sessionId !== 'string' || !SESSION_ID.test(config.sessionId)) {
      throw new Error(
        'StashMemoryStore: sessionId must match [A-Za-z0-9][A-Za-z0-9_-]* and have at most 100 ' +
          'characters, because it names the folder of the notes of the session.'
      )
    }
    if (config.mountName == null) {
      throw new Error(
        'StashMemoryStore: mountName is required. Pass the target mount name ' +
          '(the same name given to `stash create <name>`).',
      )
    }
    if (config.mountName.trim().length === 0) {
      throw new Error('StashMemoryStore: mountName must not be empty.')
    }
    const maxSearchResults = config.maxSearchResults ?? DEFAULT_MAX_SEARCH_RESULTS
    requirePositiveInteger(maxSearchResults, 'maxSearchResults')
    const maxContentBytes = config.maxContentBytes ?? DEFAULT_MAX_CONTENT_BYTES
    requirePositiveInteger(maxContentBytes, 'maxContentBytes')
    const timeoutMs = config.timeoutMs ?? DEFAULT_TIMEOUT_MS
    requirePositiveInteger(timeoutMs, 'timeoutMs')
    const excludeToolBlocks = config.excludeToolBlocks ?? false
    if (typeof excludeToolBlocks !== 'boolean') {
      throw new Error('StashMemoryStore: excludeToolBlocks must be a boolean.')
    }
    const mcp = config.mcp ?? true
    if (typeof mcp !== 'boolean') {
      throw new Error('StashMemoryStore: mcp must be a boolean.')
    }

    const command = typeof config.command === 'string' ? [config.command] : [...(config.command ?? ['stash'])]
    if (command.length === 0 || command.some((part) => part.length === 0)) {
      throw new Error('StashMemoryStore: command must contain at least one non-empty argument.')
    }

    this._configPath = resolve(config.configPath)
    const parsed = loadConfig(this._configPath)
    this.description = parsed.description
    this.maxSearchResults = maxSearchResults
    // `MemoryManager` sends turns only to a writable store.
    this.writable = true
    // This field is the write-back wiring: `MemoryManager` calls `addMessages`
    // only for a store whose `extraction` resolves. Each mount takes the batch,
    // as it takes a turn of a harness: a source that writes back sends it, the
    // read tracker of the mount reads it, and the daemon counts its text for
    // the note requests.
    //
    // The batch is the whole turn. Strands leaves out each `toolUse` and
    // `toolResult` block by default, and the empty filter keeps them, so a
    // Strands agent writes back what each harness of `stash attach` writes
    // back.
    this.extraction = { filter: { exclude: excludeToolBlocks ? [...TOOL_BLOCKS] : [] } }
    this._sessionId = config.sessionId
    this._mountName = config.mountName
    this._runId = config.runId ?? randomUUID()
    if (this._runId.trim().length === 0) {
      throw new Error('StashMemoryStore: runId must not be empty.')
    }
    this._mountRoot = parsed.mountRoot
    this._searchPaths = parsed.searchPaths
    this._maxContentBytes = maxContentBytes
    this._command = command
    this._mcp = mcp
    this._timeoutMs = timeoutMs
  }

  get mountRoot(): string {
    return this._mountRoot
  }

  /** True when the agent gets the tools of `stash mcp`. */
  get mcp(): boolean {
    return this._mcp
  }

  /**
   * The command that serves the tools of this mount over MCP.
   *
   * The server gets the whole environment. The MCP SDK otherwise gives it only
   * a few variables, such as `HOME` and `PATH`, and without `STASH_DATA_ROOT`
   * and `STASH_CONTROL_ROOT` it finds another daemon. It also gets the session
   * of this store in `STRANDS_SESSION_ID`, so each note that the agent saves
   * goes to the folder of this session, as a harness gives its session to each
   * MCP server of its agent.
   */
  mcpServer(): StdioServerParameters {
    const [command = 'stash', ...args] = this._command
    const env: Record<string, string> = {}
    for (const [key, value] of Object.entries(process.env)) {
      if (value !== undefined) env[key] = value
    }
    env.STRANDS_SESSION_ID = this._sessionId
    return { command, args: [...args, 'mcp', this._mountName], env }
  }

  /**
   * The steering and the digest of the mount, for the system prompt.
   *
   * It is the steering block that `stash attach` writes into a harness's
   * steering file, then what the mount already holds. Getting this text is also
   * what proves the mount, so the store needs no `initialize`: the CLI prints
   * it only for a mount that serves.
   */
  async sessionContext(): Promise<string> {
    this._sessionContext ??= await this._fetchSessionContext()
    return this._sessionContext
  }

  /**
   * Throws a {@link StashError} when this process cannot list the mount point.
   *
   * With `stash mcp`, a hit names a file of the mount, and the agent opens it
   * with a file tool of the application, which runs in this process.
   */
  async checkReadable(): Promise<void> {
    // shortcut: this is the `mount_point` of the config; on AgentCore Runtime,
    // `create --session-id` serves another folder, which `search` also does not
    // see. Check the served folder when the CLI prints it.
    try {
      const folder = await opendir(this._mountRoot)
      try {
        await folder.read()
      } finally {
        await folder.close()
      }
      // Listing needs read access, and opening a file in it needs search access.
      await access(this._mountRoot, constants.X_OK)
    } catch (error) {
      throw new StashError(
        `StashMemoryStore: this process cannot read the mount point ${this._mountRoot}: ` +
          `${error instanceof Error ? error.message : String(error)}. The agent opens each file ` +
          'that a search names, so give the process read access to the mount point.',
        { cause: error }
      )
    }
  }

  private async _fetchSessionContext(): Promise<string> {
    // `--name` comes first, where a box's policy can find the mount.
    const args = ['hook', '--name', this._mountName, '--event', 'session-start', '--source', 'strands']
    const { stdout, stderr } = await this._run(this._mcp ? args : [...args, '--no-mcp'], 'session-start', undefined, true)
    const context = stdout.trim()
    // The CLI prints nothing when no daemon answers, or the mount does not
    // exist or is not ready. An agent with no steering cannot find its mount.
    if (context.length === 0) {
      throw new StashError(
        `StashMemoryStore: stash printed no session context for mount '${this._mountName}': ` +
          (stderr.trim() || 'no diagnostics') +
          `; the mount must be ready, so start it externally with \`stash create ` +
          `${this._mountName} --config ${this._configPath}\`.`
      )
    }
    const defaultCommand = this._command.length === 1 && this._command[0] === 'stash'
    if (!defaultCommand && !onPath('stash')) {
      // The steering tells the agent to run `stash search`, as for a CLI
      // harness. An agent that reads the mount with a shell needs the command
      // by name; one that uses the search tool does not. With the default
      // command, the call above ran `stash` by name through `sh`, as the
      // agent's shell does, also in a box where `stash` is a tool of the shell
      // and no file on PATH.
      console.info(
        'StashMemoryStore: stash is not on PATH: an agent that reads the mount with a shell ' +
          'cannot run the `stash search` that the steering names. The store\'s own command ' +
          'option does not reach that shell.'
      )
    }
    return context
  }

  async search(query: string, options?: SearchOptions): Promise<MemoryEntry[]> {
    if (query.trim().length === 0) {
      throw new Error('StashMemoryStore: query must not be empty.')
    }
    if (options?.maxSearchResults !== undefined) {
      requirePositiveInteger(options.maxSearchResults, 'options.maxSearchResults')
    }
    const limit = options?.maxSearchResults ?? this.maxSearchResults
    logStashSearch('request', {
      store: this.name,
      query,
      maxSearchResults: limit,
      searchPaths: this._searchPaths,
    })
    // `stash search` needs at least one `--path`, and a config with no
    // `[sources.<name>]` table gives none. Such a mount serves its local store,
    // which has no search, so the answer is empty and the agent reads the files
    // of that mount.
    if (this._searchPaths.length === 0) {
      logStashSearch('response', { store: this.name, query, results: 0, noSearchableSource: true })
      return []
    }
    const report = await this._runSearch(query, limit)
    const candidates = parseCandidates(report)

    let mountRoot: string
    try {
      mountRoot = await realpath(this._mountRoot)
    } catch (error) {
      throw new StashError(`StashMemoryStore: mount root is unavailable: ${this._mountRoot}`, {
        cause: error,
      })
    }

    const entries: MemoryEntry[] = []
    const seenPaths = new Set<string>()
    for (const candidate of candidates) {
      let resolvedPath: string
      try {
        resolvedPath = await realpath(candidate.path)
      } catch (error) {
        if (isNodeError(error) && error.code === 'ENOENT') continue
        throw new StashError(`StashMemoryStore: failed to resolve result path: ${candidate.path}`, {
          cause: error,
        })
      }

      if (!isWithin(mountRoot, resolvedPath)) {
        throw new StashError(
          `StashMemoryStore: refusing to read a result outside the configured mount: ${resolvedPath}`
        )
      }
      if (seenPaths.has(resolvedPath)) continue
      seenPaths.add(resolvedPath)

      let content: string
      let truncated: boolean
      try {
        ;({ content, truncated } = await readBounded(resolvedPath, this._maxContentBytes))
      } catch (error) {
        if (isNodeError(error) && error.code === 'ENOENT') continue
        throw new StashError(`StashMemoryStore: failed to read result path: ${resolvedPath}`, {
          cause: error,
        })
      }

      const metadata: Record<string, JSONValue> = {
        path: resolvedPath,
        searchPath: candidate.searchPath,
        mount: candidate.mount,
        preview: candidate.preview,
        truncated,
        _sourceLocation: {
          type: 'stash',
          path: resolvedPath,
        },
      }
      if (candidate.score !== undefined) metadata._relevanceScore = candidate.score

      entries.push({ content, metadata })
      if (entries.length === limit) break
    }
    logStashSearch('response', {
      store: this.name,
      query,
      resultCount: entries.length,
      results: entries.map((entry) => ({
        path: typeof entry.metadata?.path === 'string' ? entry.metadata.path : null,
        contentBytes: Buffer.byteLength(entry.content, 'utf8'),
        truncated: entry.metadata?.truncated === true,
        ...(typeof entry.metadata?._relevanceScore === 'number'
          ? { relevanceScore: entry.metadata._relevanceScore }
          : {}),
        ...(typeof entry.metadata?.searchPath === 'string'
          ? { searchPath: entry.metadata.searchPath }
          : {}),
      })),
    })
    return entries
  }

  /**
   * Durably queues one role-preserving Strands message batch. When a note is
   * due, the daemon answers with the note request, and {@link takeNoteRequest}
   * gives it.
   */
  async addMessages(
    messages: MessageData[],
    context?: AddMessagesContext
  ): Promise<Record<string, JSONValue>> {
    if (messages.length === 0) return { accepted: 0, runId: this._runId }

    let sequences: readonly number[]
    if (context?.sequenceNumbers !== undefined) {
      if (context.sequenceNumbers.length !== messages.length) {
        throw new Error(
          'StashMemoryStore: context.sequenceNumbers must align one-to-one with messages.'
        )
      }
      context.sequenceNumbers.forEach((value) => requireNonNegativeInteger(value, 'context.sequenceNumbers'))
      if (new Set(context.sequenceNumbers).size !== context.sequenceNumbers.length) {
        throw new Error('StashMemoryStore: context.sequenceNumbers must be unique.')
      }
      sequences = context.sequenceNumbers
    } else {
      const start = this._nextSequence
      this._nextSequence += messages.length
      sequences = messages.map((_, index) => start + index)
    }

    const serialized: IngestMessagePayload[] = []
    const acceptedSequences: number[] = []
    // A tool result names no tool, so the `toolUse` of the same batch gives the
    // name. A result whose call stayed in an earlier batch gets none, as the
    // daemon's harness capture writes none for an id it has not seen.
    const toolNames = new Map<string, string>()
    messages.forEach((message, index) => {
      const role = message.role
      if (role !== "user" && role !== "assistant") {
        throw new Error(
          `StashMemoryStore: unsupported Strands message role ${JSON.stringify(role)}.`
        )
      }
      const records = messageRecords(message, role, toolNames)
      if (records.length === 0) return
      const sequence = sequences[index]
      if (sequence === undefined) throw new Error("StashMemoryStore: missing message sequence.")
      const baseId = `${this._runId}#${sequence}`
      for (const record of records) {
        const recordId = `${baseId}${record.suffix}`
        const chunks = splitIngestContent(record.content)
        chunks.forEach((content, chunkIndex) => {
          serialized.push({
            id: chunks.length === 1 ? recordId : `${recordId}.${chunkIndex + 1}`,
            role: record.role,
            content,
          })
        })
      }
      acceptedSequences.push(sequence)
    })
    if (serialized.length === 0) return { accepted: 0, runId: this._runId }

    const batches = ingestBatches(serialized)
    const baseBatchId = `${this._runId}:${acceptedSequences[0]}-${acceptedSequences.at(-1)}`
    for (const [batchIndex, batch] of batches.entries()) {
      const batchId = batches.length === 1
        ? baseBatchId
        : `${baseBatchId}:${batchIndex + 1}-${batches.length}`
      const payload = JSON.stringify({
        version: INGEST_PAYLOAD_VERSION,
        session_id: this._sessionId,
        batch_id: batchId,
        source: "strands",
        messages: batch,
      })
      const { stdout } = await this._run(
        ['hook', '--name', this._mountName, '--event', 'ingest', '--source', 'strands'],
        'ingest',
        `${payload}\n`,
        true
      )
      const request = stdout.trim()
      if (request.length > 0) this._noteRequest = request
    }
    return { accepted: acceptedSequences.length, runId: this._runId }
  }

  /** The newest note request of the daemon, once, or undefined. */
  takeNoteRequest(): string | undefined {
    const request = this._noteRequest
    this._noteRequest = undefined
    return request
  }

  private async _runSearch(query: string, limit: number): Promise<SearchReport> {
    const args = ['search', this._mountName, query]
    for (const searchPath of this._searchPaths) args.push('--path', searchPath)
    args.push('--top-k', String(limit), '--json')
    const { stdout } = await this._run(args, 'search')

    let report: unknown
    try {
      report = JSON.parse(stdout)
    } catch (error) {
      throw new StashError('StashMemoryStore: stash search returned invalid JSON.', {
        cause: error,
      })
    }
    if (!isRecord(report) || report.version !== SEARCH_JSON_VERSION || !Array.isArray(report.results)) {
      throw new StashError(
        `StashMemoryStore: unsupported or malformed search JSON; expected version ${SEARCH_JSON_VERSION}.`
      )
    }
    return { version: report.version, results: report.results }
  }

  private async _run(
    args: readonly string[],
    operation: string,
    input?: string,
    shell = false
  ): Promise<CommandOutput> {
    if (this._command.length === 0) throw new StashError('StashMemoryStore: command is empty.')
    // A `shell` call runs through `sh`, found on PATH. In a box that is the
    // box's shell, which runs the box's `stash` tool under its policy: the
    // agent cannot start a host program itself, and a box refuses `/bin/sh`.
    // `exec` makes the timeout's kill reach `stash`. Only the hook calls use
    // it: their line holds only the command, fixed words, and the mount name,
    // each quoted. A `search`, whose query is free text, starts `stash`
    // directly.
    if (!shell) {
      const [file, ...prefix] = this._command
      return runCommand(file!, [...prefix, ...args], this._timeoutMs, operation, input)
    }
    const line = 'exec ' + [...this._command, ...args].map(shellQuote).join(' ')
    return runCommand('sh', ['-c', line], this._timeoutMs, operation, input)
  }
}

function loadConfig(path: string): ParsedConfig {
  let raw: unknown
  try {
    raw = parseToml(readFileSyncNow(path, 'utf8'))
  } catch (error) {
    throw new StashError(`StashMemoryStore: config ${path} is not valid TOML.`, { cause: error })
  }
  if (!isRecord(raw)) {
    throw new StashError('StashMemoryStore: config must be a table.')
  }
  // The shape before version 1 held each key in a `[context]` table. `stash`
  // refuses that file, so this store names the same fix.
  if (raw.context !== undefined) {
    throw new StashError(
      `StashMemoryStore: config ${path} is in the shape before version ${CONFIG_VERSION}: ` +
        'move each key of [context] to the top of the file.'
    )
  }
  // A file with no version reads as the current version, as `stash` reads it.
  const version = raw.version ?? CONFIG_VERSION
  if (version !== CONFIG_VERSION) {
    throw new StashError(
      `StashMemoryStore: config ${path} is version ${String(version)}, and this store ` +
        `reads version ${CONFIG_VERSION}.`
    )
  }
  if (typeof raw.mount_point !== 'string' || !isAbsolute(raw.mount_point)) {
    throw new StashError('StashMemoryStore: mount_point must be an absolute path.')
  }
  const mountPoint = raw.mount_point
  // A config with no source is valid: the mount serves its local store, and
  // nothing is written back.
  const sources = raw.sources ?? {}
  if (!isRecord(sources)) {
    throw new StashError('StashMemoryStore: sources must be a table.')
  }

  const searchPaths: string[] = []
  const descriptions: string[] = []
  for (const [name, source] of Object.entries(sources)) {
    const at = `sources.${name}`
    if (!isRecord(source)) {
      throw new StashError(`StashMemoryStore: ${at} must be a table.`)
    }
    if (name.length === 0 || name.includes('/')) {
      throw new StashError(`StashMemoryStore: ${at} is not a valid source name.`)
    }
    const kind = source.kind
    if (typeof kind !== 'string' || kind.trim().length === 0) {
      throw new StashError(
        `StashMemoryStore: ${at} has no kind; name one, as \`kind = "${MEMORY_KIND}"\`.`
      )
    }
    // Every source is searchable, so the agent reaches each one through the
    // search tool. A source of a kind that cannot search returns no hit, and
    // the other paths still search.
    searchPaths.push(...sourceSearchPaths(source, at, kind, name))
    descriptions.push(
      typeof source.description === 'string' && source.description.trim().length > 0
        ? `${name}: ${source.description.trim()}`
        : name
    )
    // Write-back is opt-in for each memory source: `write.trajectory.actor`
    // names the actor that receives the trajectories (a literal, or
    // `${actorId}` to bind later). This mirrors the Rust daemon's config
    // contract, where only a memory kind has the key.
    const write = kind === MEMORY_KIND && isRecord(source.write) ? source.write : undefined
    const trajectory = write?.trajectory
    if (trajectory !== undefined) {
      const actor = isRecord(trajectory) ? trajectory.actor : undefined
      if (typeof actor !== 'string' || actor.trim().length === 0) {
        throw new StashError(
          `StashMemoryStore: ${at}.write.trajectory.actor is blank; set an actor ` +
            '(a literal, or `${actorId}` to bind later).',
        )
      }
    }
  }

  return {
    mountRoot: resolve(mountPoint),
    searchPaths,
    description: `Stash mount (${descriptions.join('; ') || 'no source'})`,
  }
}

function sourceSearchPaths(
  source: Record<string, unknown>,
  at: string,
  kind: string,
  name: string
): string[] {
  // A source shows below one folder for each part of its kind, then its name:
  // `kind = "gateway.web-search"` named `web` shows at `gateway/web-search/web`.
  // `root()` in stash-daemon maps a kind the same way, so a kind that the daemon
  // adds needs no change here. The daemon owns which kinds exist: it rejects a
  // path that names no source, and this store does not keep a second list of
  // kinds that would go stale.
  const base = `/${kind.trim().split('.').join('/')}/${name}`
  // Only a memory kind takes `namespaces`, which show below the source. Any
  // other kind shows its own files, so the whole source is one path.
  const namespaces = kind === MEMORY_KIND ? source.namespaces : undefined
  if (namespaces === undefined) return [`${base}/*`]
  if (!Array.isArray(namespaces) || namespaces.length === 0) {
    throw new StashError(
      `StashMemoryStore: ${at}.namespaces must be a non-empty list.`
    )
  }

  return namespaces.map((namespace: unknown, namespaceIndex: number) => {
    const entryAt = `${at}.namespaces[${namespaceIndex}]`
    if (typeof namespace !== 'string' || namespace.trim().length === 0) {
      throw new StashError(`StashMemoryStore: ${entryAt} must be a non-empty string.`)
    }
    // A namespace is written relative to its source, so it joins below the
    // source. `Namespace` in stash-backend owns what a namespace may say, and
    // `stash create` already read this file through it. A second parser here
    // would drift from that one, and it would still miss the rules that
    // `MemoryConfig::validate` holds, such as the count and the overlap.
    const inside = namespace.trim().replace(/^\/+/, '').replace(/\/+$/, '')
    return inside.length === 0 ? `${base}/*` : `${base}/${inside}`
  })
}

/** One word for a POSIX shell: bare when safe, single-quoted otherwise. */
function shellQuote(word: string): string {
  return /^[A-Za-z0-9@%+=:,./_-]+$/.test(word) ? word : `'${word.replace(/'/g, `'"'"'`)}'`
}

function runCommand(
  file: string,
  args: readonly string[],
  timeoutMs: number,
  operation: string,
  input?: string
): Promise<CommandOutput> {
  return new Promise((fulfill, reject) => {
    const child = spawn(file, args, { stdio: ["pipe", "pipe", "pipe"] })
    const stdout: Buffer[] = []
    const stderr: Buffer[] = []
    let size = 0
    let outputExceeded = false
    let timedOut = false
    let forceKillTimer: NodeJS.Timeout | undefined
    const clearTimers = (): void => {
      clearTimeout(timer)
      if (forceKillTimer !== undefined) clearTimeout(forceKillTimer)
    }
    const terminate = (): void => {
      child.kill("SIGTERM")
      forceKillTimer = setTimeout(() => child.kill("SIGKILL"), FORCE_KILL_GRACE_MS)
    }
    const timer = setTimeout(() => {
      timedOut = true
      terminate()
    }, timeoutMs)
    const capture = (chunk: Buffer, target: Buffer[]): void => {
      size += chunk.length
      if (size <= MAX_CLI_OUTPUT_BYTES) {
        target.push(chunk)
      } else if (!outputExceeded) {
        outputExceeded = true
        child.kill("SIGKILL")
      }
    }
    child.stdout.on("data", (chunk: Buffer) => capture(chunk, stdout))
    child.stderr.on("data", (chunk: Buffer) => capture(chunk, stderr))
    // A Readable with no `error` listener throws, and the caller loses the whole
    // process instead of this one call. The kill replaces the timer this clears,
    // so the child cannot outlive the call. A read that fails after an oversize
    // or timeout kill is the end this code asked for, and `close` reports it.
    const readFailed = (error: Error): void => {
      if (outputExceeded || timedOut) return
      clearTimers()
      child.kill("SIGKILL")
      reject(
        new StashError(`StashMemoryStore: stash ${operation} failed to return its output.`, {
          cause: error,
        })
      )
    }
    child.stdout.on("error", readFailed)
    child.stderr.on("error", readFailed)
    child.on("error", (error) => {
      clearTimers()
      reject(new StashError(`StashMemoryStore: failed to execute ${file}.`, { cause: error }))
    })
    child.stdin.on("error", (error) => {
      if (input === undefined) return
      clearTimers()
      child.kill("SIGKILL")
      reject(new StashError(`StashMemoryStore: stash ${operation} failed to receive input.`, { cause: error }))
    })
    child.on("close", (code, signal) => {
      clearTimers()
      const out = Buffer.concat(stdout).toString("utf8")
      const err = Buffer.concat(stderr).toString("utf8")
      if (outputExceeded) {
        reject(new StashError(`StashMemoryStore: stash ${operation} output exceeded the limit.`))
      } else if (timedOut) {
        reject(new StashError(`StashMemoryStore: stash ${operation} timed out after ${timeoutMs} ms.`))
      } else if (code !== 0) {
        reject(new StashError(`StashMemoryStore: stash ${operation} failed: ${err.trim() || out.trim() || signal || code}`))
      } else {
        fulfill({ stdout: out, stderr: err })
      }
    })
    child.stdin.end(input)
  })
}

function splitIngestContent(content: string): string[] {
  const encoded = Buffer.from(content, "utf8")
  const chunks: string[] = []
  let offset = 0
  while (offset < encoded.length) {
    let end = Math.min(offset + INGEST_MAX_MESSAGE_BYTES, encoded.length)
    while (end < encoded.length && end > offset && (encoded[end]! & 0xc0) === 0x80) end -= 1
    if (end === offset) {
      throw new Error("StashMemoryStore: could not split UTF-8 message content.")
    }
    chunks.push(encoded.subarray(offset, end).toString("utf8"))
    offset = end
  }
  return chunks
}

function ingestBatches(messages: readonly IngestMessagePayload[]): IngestMessagePayload[][] {
  const batches: IngestMessagePayload[][] = []
  let current: IngestMessagePayload[] = []
  let currentBytes = 0
  for (const message of messages) {
    const contentBytes = Buffer.byteLength(message.content, "utf8")
    if (
      current.length > 0 &&
      (current.length >= INGEST_MAX_MESSAGES || currentBytes + contentBytes > INGEST_MAX_BATCH_BYTES)
    ) {
      batches.push(current)
      current = []
      currentBytes = 0
    }
    current.push(message)
    currentBytes += contentBytes
  }
  if (current.length > 0) batches.push(current)
  return batches
}

/**
 * Each ingest record of one Strands message: its role, its id suffix, and its
 * content.
 *
 * One message becomes the records that the daemon's own harness capture makes of
 * one transcript entry. The order is the order of that capture: an assistant
 * speaks and then calls, and a result arrives before the user speaks again.
 */
function messageRecords(
  message: MessageData,
  role: 'user' | 'assistant',
  toolNames: Map<string, string>
): MessageRecord[] {
  const blocks = message.content
  if (!Array.isArray(blocks)) {
    throw new Error('StashMemoryStore: message.content must be an array.')
  }

  const tools: MessageRecord[] = []
  for (const block of blocks) {
    if (!isRecord(block)) continue
    const call = toolCallJson(block, toolNames)
    if (call !== undefined) {
      tools.push({ role: 'TOOL', suffix: `:tool${tools.length + 1}`, content: call })
    }
  }

  const text = messageText(blocks)
  const words: MessageRecord[] =
    text.length === 0 ? [] : [{ role: role === 'user' ? 'USER' : 'ASSISTANT', suffix: '', content: text }]
  return role === 'assistant' ? [...words, ...tools] : [...tools, ...words]
}

/**
 * One tool block as the content of a `TOOL` record, or nothing for any other block.
 *
 * The keys are the keys that the daemon's harness capture writes for Claude
 * Code, Codex, and Kiro, so each reader of a trajectory sees one shape.
 */
function toolCallJson(
  block: Record<string, unknown>,
  toolNames: Map<string, string>
): string | undefined {
  const use = block.toolUse
  if (isRecord(use)) {
    const name = typeof use.name === 'string' && use.name.length > 0 ? use.name : null
    const useId = use.toolUseId
    if (name !== null && typeof useId === 'string' && useId.length > 0) toolNames.set(useId, name)
    return toolRecordJson({ type: 'tool_use', name, input: use.input ?? null }, 'input')
  }

  const result = block.toolResult
  if (isRecord(result)) {
    const useId = result.toolUseId
    return toolRecordJson(
      {
        type: 'tool_result',
        name: (typeof useId === 'string' ? toolNames.get(useId) : undefined) ?? null,
        is_error: result.status === 'error',
        output: toolResultOutput(result),
      },
      'output'
    )
  }

  return undefined
}

/**
 * One tool record as JSON, inside the byte budget of one ingest message.
 *
 * A record over the budget would split in the middle of its JSON, and then no
 * reader could parse either part. So the long field gives way, and a marker says
 * that it did. A search of a Stash mount reaches the budget with the default
 * options: five results of up to 64 KiB each.
 */
function toolRecordJson(payload: Record<string, unknown>, key: string): string {
  let body = toolJson(payload)
  if (Buffer.byteLength(body, 'utf8') <= INGEST_MAX_MESSAGE_BYTES) return body

  const value = payload[key]
  const full = typeof value === 'string' ? value : toolJson(value)
  let keep = full.length
  for (;;) {
    body = toolJson({ ...payload, [key]: `${full.slice(0, keep)}${TRUNCATION_MARKER}` })
    const over = Buffer.byteLength(body, 'utf8') - INGEST_MAX_MESSAGE_BYTES
    // A name alone over the budget leaves nothing to cut, and the record splits
    // as any other long record does.
    if (over <= 0 || keep === 0) return body
    keep = Math.max(0, keep - over)
  }
}

/**
 * What one tool returned, as text.
 *
 * A Strands tool that returns a value gets a `text` part of its JSON, so a
 * `text` part and a `json` part are both the words of the result. An image or a
 * document part writes nothing, as it does for a harness.
 */
function toolResultOutput(result: Record<string, unknown>): string {
  const content = result.content
  if (!Array.isArray(content)) return ''

  const parts: string[] = []
  for (const part of content) {
    if (!isRecord(part)) continue
    if (typeof part.text === 'string' && part.text.length > 0) {
      parts.push(part.text)
    } else if ('json' in part) {
      parts.push(toolJson(part.json ?? null))
    }
  }
  return parts.join('\n').trim()
}

/** One tool input or output as compact JSON. A value that JSON cannot hold becomes its text. */
function toolJson(value: unknown): string {
  return JSON.stringify(value, (_key, item) => (typeof item === 'bigint' ? String(item) : item))
}

/**
 * The words of one turn, and nothing else.
 *
 * An image or a reasoning block writes nothing, and so does a note request that
 * the manager added to a prompt. A tool block is its own record, so
 * `messageRecords` keeps it out of here.
 */
function messageText(blocks: readonly unknown[]): string {
  const parts: string[] = []
  for (const block of blocks) {
    if (!isRecord(block)) continue
    if (typeof block.text === 'string' && block.text.length > 0 && !block.text.startsWith(NOTE_REQUEST_START)) {
      parts.push(block.text)
    }
  }
  return parts.join('\n').trim()
}

/** Whether a shell that inherits this environment finds `command` by name. */
function onPath(command: string): boolean {
  if (command.includes(sep)) return isExecutable(command)
  for (const directory of (process.env.PATH ?? '').split(delimiter)) {
    if (directory.length > 0 && isExecutable(join(directory, command))) return true
  }
  return false
}

function isExecutable(path: string): boolean {
  try {
    if (!statSync(path).isFile()) return false
    accessSync(path, constants.X_OK)
    return true
  } catch {
    return false
  }
}

function parseCandidates(report: SearchReport): Candidate[] {
  const candidates: Candidate[] = []
  let order = 0
  for (const result of report.results) {
    if (!isRecord(result)) throw new StashError('StashMemoryStore: each search result group must be an object.')
    const searchPath = requiredString(result, 'path')
    const mount = requiredString(result, 'mount')
    if (!Array.isArray(result.hits)) throw new StashError('StashMemoryStore: each search result group must contain hits.')
    for (const hit of result.hits) {
      if (!isRecord(hit)) throw new StashError('StashMemoryStore: each search hit must be an object.')
      candidates.push({
        path: requiredString(hit, 'path'),
        preview: requiredString(hit, 'preview'),
        score: optionalNumber(hit.score, 'score'),
        searchPath,
        mount,
        order: order++,
      })
    }
  }
  candidates.sort((left, right) => {
    if (left.score === undefined && right.score !== undefined) return 1
    if (left.score !== undefined && right.score === undefined) return -1
    if (left.score !== undefined && right.score !== undefined && left.score !== right.score) return right.score - left.score
    return left.order - right.order
  })
  return candidates
}

async function readBounded(
  path: string,
  maxBytes: number
): Promise<{ content: string; truncated: boolean }> {
  const handle = await open(path, 'r')
  try {
    const buffer = Buffer.alloc(maxBytes + 4)
    const { bytesRead: availableBytes } = await handle.read(buffer, 0, buffer.length, 0)
    const { content, bytesRead } = decodeUtf8Chunk(buffer.subarray(0, availableBytes), maxBytes)
    return {
      content,
      truncated: bytesRead < availableBytes,
    }
  } finally {
    await handle.close()
  }
}

function decodeUtf8Chunk(buffer: Buffer, maxBytes: number): { content: string; bytesRead: number } {
  const decoder = new StringDecoder('utf8')
  if (buffer.length <= maxBytes) {
    return { content: decoder.end(buffer), bytesRead: buffer.length }
  }

  const upperBound = Math.min(buffer.length, maxBytes + 3)
  for (let limit = maxBytes; limit <= upperBound; limit += 1) {
    const bytesRead = utf8PrefixLength(buffer, limit)
    if (bytesRead > 0) {
      return {
        content: decoder.write(buffer.subarray(0, bytesRead)),
        bytesRead,
      }
    }
  }

  return {
    content: decoder.end(buffer.subarray(0, maxBytes)),
    bytesRead: maxBytes,
  }
}

function utf8PrefixLength(buffer: Buffer, limit: number): number {
  let leadIndex = limit - 1
  while (leadIndex >= 0 && (buffer[leadIndex]! & 0xc0) === 0x80) leadIndex -= 1
  if (leadIndex < 0) return limit

  const lead = buffer[leadIndex]!
  let expectedLength = 1
  if (lead >= 0xc2 && lead <= 0xdf) expectedLength = 2
  else if (lead >= 0xe0 && lead <= 0xef) expectedLength = 3
  else if (lead >= 0xf0 && lead <= 0xf4) expectedLength = 4

  return limit - leadIndex < expectedLength ? leadIndex : limit
}

function logStashSearch(
  phase: 'request' | 'response',
  payload: Record<string, unknown>
): void {
  console.info(JSON.stringify({ event: 'stash.search.' + phase, ...payload }))
}

function isWithin(root: string, candidate: string): boolean {
  const relation = relative(root, candidate)
  return relation === '' || (relation !== '..' && !relation.startsWith(`..${sep}`) && !isAbsolute(relation))
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function requiredString(value: Record<string, unknown>, field: string): string {
  const item = value[field]
  if (typeof item !== 'string') throw new StashError(`StashMemoryStore: ${field} must be a string.`)
  return item
}

function optionalNumber(value: unknown, field: string): number | undefined {
  if (value === null || value === undefined) return undefined
  if (typeof value !== 'number' || !Number.isFinite(value)) throw new StashError(`StashMemoryStore: ${field} must be a number or null.`)
  return value
}

function requirePositiveInteger(value: number, field: string): void {
  if (!Number.isInteger(value) || value < 1) throw new Error(`StashMemoryStore: ${field} must be at least 1.`)
}

function requireNonNegativeInteger(value: number, field: string): void {
  if (!Number.isInteger(value) || value < 0) throw new Error(`StashMemoryStore: ${field} must contain non-negative integers.`)
}

function isNodeError(value: unknown): value is NodeJS.ErrnoException {
  return value instanceof Error && 'code' in value
}
