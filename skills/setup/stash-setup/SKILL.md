---
name: stash-setup
description: 'Get Stash started in this workspace: install or upgrade it, ask the user for each source to mount (an AgentCore Memory, a Gateway web search, knowledge base, or AWS Context target, MCP servers, or a plugin), write the mount config, create the mount, and attach the folder for the running harness (Claude Code, Codex, or Kiro), with the `stash` MCP server. It creates no AWS resource. Use when the user asks to install, set up, configure, upgrade, or attach Stash, or to attach another folder. For a setup that exists and does not work, use /stash-diagnose.'
---

# Setting up Stash

This skill asks the questions of `stash configure`, one source kind at a time.
It writes the config, creates the mount, and attaches one folder. The agent
then calls `search` and the tools of each source through one MCP server,
`stash`. The skill creates no AWS resource, Gateway, MCP server, or plugin: the
user gives the details of each one that exists.

Use `stash <command> --help` for flags. The keys of each kind are in
`docs/user/configuration.md`. A command that refuses an input names it:
`create` names the line and the key. A user who wants the terminal wizard can
run `stash configure`, which writes the same file; then continue at step 5.

## Skill Invocation

`/stash-setup` (a new mount), `/stash-setup attach <dir>` (attach another
folder), or `/stash-setup upgrade`.

## Rules

1. **Ask before you write a file or run a command that changes something.**
   Show the config or the command first.
2. **Never copy a secret.** A token goes in a variable or a file that the
   config names. Print the names of variables and profiles, not their values.
3. **The running harness only:** `claude` for Claude Code, `codex` for Codex
   CLI, or `kiro` for Kiro CLI.
4. **Attach one folder, not `--global`.** A folder attach writes the `stash`
   MCP server for each harness. A global attach to Claude Code writes no
   server, and its steering names shell commands.
5. **Ask one kind at a time:** "Add a … source?" Ask a less common key only
   when the user wants to customize the source.

## Know your harness

- **Claude Code** asks once before it runs the `stash` server of a `.mcp.json`
  in an untrusted folder. The allow rules of `attach` apply only after the user
  trusts the folder.
- **Codex** reads `.codex/config.toml` only in a trusted project, and runs a
  new hook only after the user trusts it in `/hooks`.
- **Kiro** syncs sessions only with the v3 engine (`kiro-cli chat --v3`). Tell
  a Kiro user this first.

## Set up

1. **Install.** Run `stash --version`. If it fails, ask, then install the
   latest release ("Install" in the Stash `README.md`):
   `curl -fsSL https://github.com/strands-agents/stash/releases/latest/download/install.sh | sh`.
   It installs the binary at `~/.local/bin/stash`. If `~/.local/bin` is not on
   `PATH`, say so.
2. **Mount.** Ask for the mount name (default `memory`), the mount point
   (default `$HOME/stash/<name>`, absolute, with no `~`), and the folder to
   attach (default: the current folder).
3. **Sources.** Show the four kinds: AgentCore Memory, Gateway, MCP servers,
   and plugin. Ask about each kind in this order, also after a no. A source
   name has ASCII letters, digits, `-`, `_`, and `.`, is unique, and is not
   `local`. A mount has up to 25 sources.
   - **AgentCore Memory** (`agentcore-memory`). Ask for the memory ARN and the
     AWS profile that can read it. Ask "Write each session back to this
     memory?" A yes asks for the actor (`write.trajectory.actor`), for example
     the user's name. Use ASCII letters, digits, `-`, `_`, and `/`, with a
     letter or digit first: Stash does not check the actor, and AgentCore
     Memory refuses others. Ask "Keep a copy of each note in this memory?" A
     yes asks for `write.notes.namespace`, for example `/notes/<actor>/`. Ask
     whether to limit the `namespaces` that the mount reads. For a memory
     behind a Gateway, set `endpoint` to the Gateway URL (which ends in `/mcp`),
     then `/TARGET`. Write back to one memory only, unless the user asks for
     more.
   - **Gateway** (`gateway.web-search`, `gateway.bedrock-knowledge-bases`,
     `gateway.aws-context`). For each connector, ask for `gateway_url` and
     `target`, and for AWS Context also `context_graph_id`. Ask how to sign:
     SigV4 with the credentials of the mount, another profile, or a bearer token
     in a variable or a file.
   - **MCP servers** (`mcp`). Ask: "Use the MCP servers of your harness? All,
     some, or none?" For all or some, do steps 1 to 3 of
     `/stash-import-mcp-servers`, and keep the tables that it plans. For a
     server that the harness does not have, ask for its `url`, or its `command`
     and `args`, and the names of the variables that it needs.
   - **Plugin** (`plugin`). Ask for the `plugin` name: Stash runs
     `stash-source-<plugin>` from `PATH`. Ask for `command` only when that
     program is not on `PATH`. Ask for its `settings` and the names of its
     variables. Ask "Write each session back to the plugin?" A yes writes
     `write.trajectory = {}`.

   A mount with no source has only the local store: notes in
   `MOUNT_POINT/local/memories/`, and no search.
4. **Write the config** to `CONFIG_FILE`, for example
   `$HOME/.config/stash/<name>.toml`. Top-level keys go before the first table:

   ```toml
   mount_point = "MOUNT_POINT"
   harnesses = ["HARNESS"]

   [sources.personal]
   kind = "agentcore-memory"
   arn = "arn:aws:bedrock-agentcore:REGION:ACCOUNT:memory/MEMORY_ID"
   auth = { sigv4 = {} }
   write.trajectory.actor = "ACTOR"
   write.notes.namespace = "/notes/ACTOR/"

   [sources.web]
   kind = "gateway.web-search"
   gateway_url = "GATEWAY_URL"
   target = "TARGET"
   auth = { sigv4 = {} }
   ```

   Set `auth` on each memory and Gateway source, because a source with no
   `auth` sends no credential. `{ sigv4 = {} }` uses the credentials of the
   mount, and `{ sigv4 = { profile = "PROFILE" } }` another profile. A bearer
   token is `{ bearer = { env = "VARIABLE" } }` or
   `{ bearer = { file = "/abs/path" } }`. Show the whole file, change what the
   user asks for, and save it.
5. **Create.** A machine has one daemon. It keeps the AWS credentials and
   variables of the shell that started it. Run `stash daemon status`. If it
   shows `daemon: running`, and a source reads a variable or you do not know
   the credentials of the daemon, ask before you run `stash daemon stop`: its
   other mounts stop too, and the next daemon restores them. Check each
   variable with `test -n "$VAR"`. Then run
   `AWS_PROFILE=PROFILE AWS_REGION=REGION stash create NAME --config CONFIG_FILE`.
   `create` exits while the mount is `starting`: run `stash status NAME` until
   it shows `ready` or `failed` (with its error). If `create` rejects the
   config, fix the line and key that it names, and run it again.
6. **Attach.** Run `stash attach NAME DIR`. Tell the user which files its
   output names, and that Stash keeps their other content. Relay each step
   that it prints: trust the folder in Claude Code; trust the project and
   `/hooks` in Codex; the `permissions.yaml` rule in Kiro.
7. **Check.** In `stash status NAME`, each source under `Sources` is `started`.
   A source that is `not started` gives its reason, and
   `MOUNT_POINT/_sources/SOURCE.md` says more. Run one
   `stash search NAME "QUERY" --path 'PATH'` with a path from `_sources/`, and
   `stash tool list NAME --source SOURCE` for a source with tools. A new memory
   gives `0 result(s)`, which is correct. If step 3 imported MCP servers, do
   steps 6 to 8 of `/stash-import-mcp-servers` now.
8. **Tell the user:**
   - Start a new session in `DIR`: hooks, steering, and MCP servers load only
     at the start. Approve the `stash` server when Claude Code asks. It lists
     `search` and the tools of each source.
   - A folder that is not attached does not use the mount:
     `/stash-setup attach <dir>`.
   - The daemon must run before a session starts. After a reboot, start it with
     the same credentials, in a shell with the variables of the sources:
     `AWS_PROFILE=PROFILE AWS_REGION=REGION stash daemon start`.
   - A memory gets long-term records some minutes after a session ends.
   - The daemon sends an anonymous daily usage ping.
     `stash usage-analytics disable` turns it off, and `DO_NOT_TRACK` in the
     shell that starts the daemon keeps it off.

## Attach another folder

1. Run `stash ls`, and ask which mount.
2. Read `harnesses` in `<data root>/mounts/NAME/config.toml`. `attach`
   installs the harnesses of the config. If the running harness is not in it,
   add it with "Change the sources of a mount".
3. Do steps 6 to 8 of "Set up" for `DIR`.

## Upgrade

Upgrade with a clean start. A release can change config keys, so do not carry
an old config or daemon forward. The records in each source stay.

1. **Ask first.** Tell the user what the upgrade removes: the Stash hooks and
   steering of each attached folder, and each mount with its local notes, tool
   results, search history, and unsent writes. Ask them to end other sessions
   first, so that the last turns are sent.
2. **Note the old setup** with the old binary. If `stash daemon status` does
   not show `daemon: running`, run
   `AWS_PROFILE=PROFILE AWS_REGION=REGION stash daemon start`. For each mount
   in `stash ls`, note the workspaces and sources in `stash status NAME`.
3. **Remove.** For each workspace, run `stash detach DIR`, or
   `stash detach --global` for `global`. For each mount, run
   `stash delete NAME --yes --remove-data`. If it refuses because of unsent
   writes, tell the user, and ask before you add `--force`. Then run
   `stash daemon stop`.
4. **Install** the latest release (step 1 of "Set up").
5. **Set up again** from step 2 of "Set up", for each mount. Offer the values of
   step 2 as defaults. Write a new config file.

## Change the sources of a mount

`stash update NAME --config CONFIG_FILE` gives a mount a new config. It does
not ask (see "`stash update`" in `docs/user/commands.md`).

1. If the user does not have `CONFIG_FILE`, copy
   `<data root>/mounts/NAME/config.toml` to a new file.
2. Do steps 3 and 4 of "Set up" on it.
3. Tell the user what the update removes, and ask: the files of each source
   that the new file leaves out or whose read keys change, and the failed
   writes of each kind that stops or moves. Notes, records in each source, and
   the files of other sources stay.
4. Run `stash update NAME --config CONFIG_FILE`. If it prints a `bind`
   command, run it, then `stash attach NAME DIR` in each workspace that it
   names. If the plan has a `harnesses` line, attach each workspace again.
   Then do step 7 of "Set up".
5. `update` refuses a change of `mount_point`, `cache_max_bytes`, or
   `[telemetry]`. For one of those, run `stash delete NAME --yes --remove-data`,
   and do "Set up" from step 5.
