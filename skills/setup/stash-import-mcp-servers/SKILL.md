---
name: stash-import-mcp-servers
description: Write Stash `mcp` source tables for the MCP servers that the running harness (Claude Code, Codex, or Kiro) already uses, without copying a secret, then create or update the mount, serve its tools as the `stash` MCP server, and check each source. Use when a user asks to "use my MCP servers", "import my MCP servers", or "port my MCPs to Stash". Stash must be installed.
---

# Importing the MCP servers of a harness

This skill reads the MCP config of the harness that runs it. It writes one
`[sources.<name>]` table with `kind = "mcp"` for each server, creates or
updates the mount, and checks each source. `attach` adds the `stash` MCP
server, which serves each imported tool as `<source>__<tool>` (or a shorter
name that ends with a hash). If `stash --version` fails, stop, and use
`/stash-setup`.

When `/stash-setup` calls this skill, do steps 1 to 3 without the question of
which file, and return the planned tables. `/stash-setup` writes them and
creates the mount. Then do steps 6 to 8 here.

Use `stash <command> --help` for flags. The source keys are in
`docs/user/configuration.md` ("`mcp`"). A command that refuses an input names
it: `create` names the line and the key.

## Skill Invocation

`/stash-import-mcp-servers` (a new config file), or
`/stash-import-mcp-servers <config file>` (add to a config that exists).

## Rules

1. **The running harness only.** Read the servers of another harness only when
   the user asks.
2. **Never copy a secret.** A token can be in `env`, in `headers`, or in a URL.
   Do not print, write, or repeat it. Write the variable name only. When you
   read a harness file, print key names, not values.
3. **Ask before you write, create, or turn off.** Get a yes for the plan
   (step 3), for the create or update (step 5), and for each native server that
   you turn off (step 7).
4. **Keep each native server on until the user says yes.** With `stash`
   working, the agent sees each imported tool twice. Offer to turn off each
   native server, one at a time. Keep one that Stash cannot import, or that
   shows fewer tools in Stash.
5. **One source for each server.** A server can be in two scopes, or in a
   plugin with fewer tools (`--include-tools`). Keep the entry with the most
   tools, with its `env`, and say which entries you merged.
6. **Skip Stash's own server.** Do not import an entry that runs `stash mcp`.

## Where each harness keeps its servers

| harness | file | servers |
|---|---|---|
| Claude Code | `~/.claude.json` | `mcpServers` (user); `projects.<dir>.mcpServers` (local) |
| Claude Code | `<workspace>/.mcp.json` | `mcpServers` (project) |
| Claude Code | each plugin in `enabledPlugins` (`~/.claude/settings.json`) | the plugin's `.mcp.json` under `~/.claude/plugins/cache/` |
| Codex | `${CODEX_HOME:-~/.codex}/config.toml` | `[mcp_servers.<name>]` (user) |
| Codex | `<workspace>/.codex/config.toml` | `[mcp_servers.<name>]` (trusted project) |
| Kiro | `~/.kiro/settings/mcp.json`, `<workspace>/.kiro/settings/mcp.json` | `mcpServers` |

`claude mcp list` prints each Claude Code server, plugins included. In Codex,
`codex mcp list` in the workspace shows the effective servers: a project entry
overrides a user entry of the same name, and a server with `enabled = false`
stays off. If a file is missing, check the docs of the harness before you say
that it has no servers.

## How each entry maps to a source

| harness entry | Stash source |
|---|---|
| `command`, `args` (stdio) | `command`, `args`, unchanged |
| `env` value `${NAME}` | `VAR = { from_env = "NAME" }` |
| `env` plain setting (`"repos,issues"`) | `VAR = "repos,issues"` |
| `env` literal secret | `VAR = { from_env = "VAR" }` or `{ file = "/abs/path" }`; tell the user to export the variable or write the file |
| `url` (Streamable HTTP) | `url` |
| `Authorization: Bearer ${VAR}`, or `bearer_token_env_var` | `auth = { bearer = { env = "VAR" } }`, or `{ bearer = { file = "/abs/path" } }` for a token that another tool refreshes |
| a SigV4 proxy (`mcp-proxy-for-aws`) | `command` and `args`, and `env` with `AWS_PROFILE` and `AWS_REGION` from `from_env` |
| another header, from `${VAR}` or a file | `headers = { NAME = { env = "VAR" } }` or `{ file = "/abs/path" }`. Stash refuses some names (`authorization`, `x-amz-*`, and others; see "Gateway endpoint headers" in `configuration.md`): skip a server that needs one, and say why |
| a literal secret in a header, a token in the URL, OAuth, `sse` | not supported: skip it, and say why |
| the server name | the source name: ASCII letters, digits, `-`, `_`, `.`; unique; not `local` |
| its description | `description`, or one line about its purpose |

## Procedure

1. **Find.** List each server of the running harness: scope, name, transport
   (`command` or `url`), the names of its `env` keys and headers, and whether
   it is on.
2. **Merge.** Find the same server in more than one place (same command and
   arguments, or same URL). Keep one entry (rule 5).
2a. **Tool set.** Stash sends `clientInfo.name = "stash"`, and a server can pick
   its tools by client name. For each `command` server, look in
   `<command> --help` or its README for an option that selects tool sets. Add
   it to `args`, so that Stash gets at least the tools of the harness. Name
   each option in the plan.
3. **Plan.** Show one table: each server, its source name, its table, the
   variables that it needs (names only), and each skipped server with the
   reason. Ask which file to write: a new one, or the config of a mount in
   `stash ls`. For a mount, use the file that created it. If the user does not
   have it, copy `<data root>/mounts/<name>/config.toml` to a new file and edit
   the copy. Only `stash update` changes the stored file.
4. **Write.** Add the tables. A new file also needs an absolute `mount_point`,
   and `harnesses = ["<harness>"]`.
5. **Create or update.** Run `stash ls`. Ask "Create the mount now?" or "Update
   the mount now?". If no, print the commands and the variables to export, tell
   the user to run this skill again to check, and stop. If yes:
   - **A source reads a variable:** the daemon has the variables of the shell
     that started it. Run `stash daemon stop` first; it suspends all mounts,
     and the next daemon restores them. Check each variable with
     `test -n "$VAR"`, without printing it.
   - **A new mount:**
     `AWS_PROFILE=PROFILE AWS_REGION=REGION stash create <mount> --config <file>`.
     A daemon that this starts keeps these credentials. Run
     `stash status <mount>` until it shows `ready` or `failed` (with its
     error). Ask for the folder where the user works (default: the current
     one), and run `stash attach <mount> <dir>`. Check that its output names
     the `stash` MCP server.
   - **A mount that exists:** `create` refuses another config for the name, so
     use `stash update <mount> --config <file>`. It does not ask, so first tell
     the user what it removes: the files of each source that the new file
     leaves out, and the failed writes of each source that stops writing back.
     See "`stash update`" in `docs/user/commands.md`. If it says that the update
     was refused or did not apply, read the reason in its output and in
     `stash status <mount>`. If the plan has a `harnesses` line, run
     `stash attach <mount> <dir>` again in each workspace.
   - **The config is rejected:** fix the key that the error names, and run the
     command again.
6. **Check.** In `stash ls`, the mount is `ready`. For each source, compare
   tool names, one by one: the harness list (`mcp__<server>__<tool>` in this
   session, or `/mcp` in Claude Code) and `stash tool list <mount> --source
   <name>`. A count is not enough. A server that adds tools after it starts
   can show fewer at the start of a session, so take its list later. Name each
   tool that only one side has. A source is not done while a harness tool is
   missing.
   - **failed:** read `stash status <mount>` and `_sources/<name>.md`. Usually
     the daemon lacks a variable, or the command is not on its `PATH`.
   - **missing tools:** look for an option that selects tool sets (step 2a),
     add it, update the mount, and compare again. A server that changes its
     tools after it starts (`tools/list_changed`) can lose tools: Stash waits
     only a short time for a local server, and takes one list from a `url`
     server. If a tool is still missing, keep the native server on, and name
     the tool.
   - **extra tools:** an option can add tools that the harness does not have.
     Name them.

   Then ask the user to start a new session, because a harness reads MCP
   servers only at the start. The `stash` server must list `search` and the
   tools of each source. In Claude Code, `claude mcp list` in the workspace
   shows `stash` as connected. Claude Code asks once before it runs a
   `.mcp.json` server in an untrusted folder. Codex reads `.codex/config.toml`
   only in a trusted project. The daemon must run before the session starts.
7. **Native servers.** Do this only after the user confirms that a new session
   lists `stash` and its tools. If it does not, stop and report: the native
   server is then the only path to its tools.

   For each server with a `ready` source and the same tools:
   - **Scope.** `stash` is only in the attached workspace. Turn the native
     server off only there. For a user-scope server, use the per-project
     disable of the harness; if it has none, keep the server, and say why.
   - **Ask:** "Turn off the native `<server>` server? The agent then reaches
     its tools only through Stash, while the daemon runs. After a reboot, run
     `stash daemon start` before the session."
   - **Disable, do not delete:** `"disabled": true` in Kiro, `enabled = false`
     in Codex, or `/mcp` or `disabledMcpjsonServers` in Claude Code. If the
     harness can only remove the server, say that an undo needs its secret
     again, and ask again. Do not turn off a server of a plugin. Warn before
     you change a `.mcp.json` that the team shares in git.
   - Show the file, the change, and how to undo it.

   If the user says no, tell them that the agent sees both tools, and the
   steering asks it to use the `stash` ones.
8. **Report.** One table: each server, its source, its state, its tool count
   against the harness, each missing or extra tool, and whether its native
   server is on. Then each step left for the user: a variable to set where the
   daemon starts, a skipped server and why, or a native server to turn off.
