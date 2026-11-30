---
name: stash-diagnose
description: 'Find why Stash does not work in this workspace, and offer a fix for each problem. It checks the binary, the daemon, the mount and its sources, the attach of this folder, the hooks, steering, and `stash` MCP server that the harness reads, harness trust, AWS credentials, and native MCP servers that duplicate a Stash source. It changes nothing without a yes. Use when the user says Stash does not work, the agent has no `stash` tools, sessions do not reach the memory, or the user asks for "stash status", "check stash", or "stash diagnose".'
---

# Diagnosing Stash

This skill runs read-only checks, then reports each problem with its cause and
a fix. It makes a fix only after the user says yes to it. To set Stash up or
attach another folder, use `/stash-setup`. To route MCP servers through Stash,
use `/stash-import-mcp-servers`. Use `stash <command> --help` for flags.

## Skill Invocation

`/stash-diagnose` (this folder and its mount), or `/stash-diagnose <mount>`.

## Rules

1. **Read first, then ask.** Run every check before you change anything. Show
   the report, then offer each fix on its own.
2. **Never print a secret.** Print the names of variables, profiles, servers,
   and keys, not their values.
3. **The running harness first.** Check another harness only when the user
   asks.
4. **To turn a native server off**, follow step 7 of
   `/stash-import-mcp-servers`: only in the scope of `stash`, with a disable
   that keeps the entry, never for a server of a plugin, and only after the
   user sees that `stash` lists the same tools.

## Checks

Run them in order. Stop at the first check that blocks the rest, and report it.

1. **Binary.** `command -v stash` and `stash --version`. Two `stash` on `PATH`
   can mean that the harness runs another build: compare with the command of
   the `stash` MCP server in check 5.
2. **Daemon.** `stash daemon status` shows `daemon: running` and `data_root`.
   With no daemon, sessions get no `stash` tools and send no turns. Fix:
   `AWS_PROFILE=PROFILE AWS_REGION=REGION stash daemon start`, then a new
   session, because `stash mcp` lists its tools once.
3. **Mount.** `stash ls`, then `stash status NAME`.
   - `state` is `ready`. A `failed` mount shows its `error`. "unknown field"
     names a key of an older release. Fix: "Upgrade" in `/stash-setup`. "takes
     only SigV4" or "sends no credential" means a source with no `auth`: add
     `auth = { sigv4 = {} }`.
   - Under `Sources`, each source is `started`. A source that is `not started`
     gives its reason, and `MOUNT_POINT/_sources/NAME.md` says more. The mount
     still serves the other sources.
   - `unbound`: a template variable that waits for `stash bind`.
4. **This folder.** `Workspaces` in `stash status NAME` lists this folder, a
   parent of it, or `global`. If not, the folder is not attached. Fix:
   `/stash-setup attach <dir>`. If a folder attach and a global attach of two
   mounts both cover this folder, say that Claude Code merges user and project
   hooks, so a turn can go to both mounts.
5. **Harness files.** `DIR` is the attached folder. For a global attach, read
   the same files in the home folder (`~/.claude/`, `~/.codex/`, `~/.kiro/`). A global Claude
   attach writes its hooks in `~/.claude/settings.json`.

   | harness | hooks | steering | MCP server |
   |---|---|---|---|
   | Claude Code | `DIR/.claude/settings.local.json` | `DIR/CLAUDE.md` | `DIR/.mcp.json`; none for a global attach |
   | Codex | `DIR/.codex/hooks.json` | `DIR/AGENTS.md` | `DIR/.codex/config.toml` |
   | Kiro | `DIR/.kiro/hooks/strands-stash.json` | `DIR/.kiro/steering/strands-stash.md` | `DIR/.kiro/settings/mcp.json` |

   Check that:
   - the hooks file holds the Stash hooks, with `--name NAME`;
   - the steering file has a block between `<!-- BEGIN strands-stash -->` and
     `<!-- END strands-stash -->`;
   - the MCP file has a server named `stash` that runs `stash mcp NAME`. For
     Claude Code, `stash` is also in `enabledMcpjsonServers`.

   A global attach to Claude Code writes no MCP server, and its steering names
   the shell commands. Fix: `/stash-setup attach <dir>`. A missing file or
   block means an older attach or a changed file. Fix: `stash attach NAME DIR`.
6. **Trust.**
   - Claude Code: an untrusted folder skips the allow rules, and Claude asks
     before it runs a `.mcp.json` server. `claude mcp list` in the folder shows
     whether `stash` is connected.
   - Codex: the project is trusted for `.codex/config.toml`, and the hooks are
     trusted in `/hooks`.
   - Kiro: the session uses the v3 engine (`kiro-cli chat --v3`).
7. **Credentials.** Read the last 50 lines of the newest files in
   `<data root>/logs/daemon/`. `ExpiredToken`, or "security token included in
   the request is expired", means that the credentials of the daemon expired.
   The daemon refreshes SSO, assume-role, and `credential_process`
   credentials, not static keys. Fix: the user refreshes them, then
   `stash daemon stop`,
   `AWS_PROFILE=PROFILE AWS_REGION=REGION stash daemon start`, and
   `stash redrive` to send the failed writes again.
8. **Native duplicates.** For each `mcp` source in
   `<data root>/mounts/NAME/config.toml`, look in the MCP files of the harness
   (the table in `/stash-import-mcp-servers`) for a server with the same
   `command` and `args`, or the same `url`. The agent sees its tools twice, and
   the mount does not save a result from the native copy. Report the file and
   the server. Fix: step 7 of `/stash-import-mcp-servers`.
9. **A live check.** Run `stash search NAME "QUERY" --path 'PATH'` with a path
   from `MOUNT_POINT/_sources/`, and `stash tool list NAME`. Both must answer.
   Ask the user to start a new session, and check that `stash` lists `search`
   and the tools of each source.

## Report

One table: each check, `ok` or the problem, and the fix. Offer the fixes one at
a time, in table order, and run each check again after its fix. End with what
the user must do outside the agent: trust a folder, approve a server, refresh
credentials, or start a new session.
