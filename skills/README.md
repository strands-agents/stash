# Agent skills for Stash users

These skills let your agent do Stash tasks for you. They are for users of
Stash. The skills for developers of this repository are in `.agents/skills/`.
Each skill is one `SKILL.md` that the agent reads and follows. Each one asks
before it changes a file, and none of them copies a secret or creates an AWS
resource.

| Skill | What it does |
|---|---|
| [`/stash-setup`](setup/stash-setup/SKILL.md) | Installs or upgrades Stash, asks for each source to mount (an AgentCore Memory, a Gateway target, your MCP servers, or a plugin), writes the config, creates the mount, and attaches your folder with the `stash` MCP server. It also attaches another folder. |
| [`/stash-import-mcp-servers`](setup/stash-import-mcp-servers/SKILL.md) | Adds the MCP servers of your harness to the mount as `mcp` sources, compares their tools by name, and asks before it turns off a native server. |
| [`/stash-diagnose`](diagnose/stash-diagnose/SKILL.md) | Finds why Stash does not work in a folder: the daemon, the mount, the attach, the harness files, trust, credentials, and duplicate native servers. It makes each fix only after you say yes. |
| [`/stash-run-eval`](evaluation/stash-run-eval/SKILL.md) | Runs one multi-turn task from your work with your native MCP servers and through Stash, and compares tokens, cost, turns, tool routing, and outcome. |

The first three work with Claude Code, Codex, and Kiro. `/stash-run-eval`
needs the Claude Code CLI. It makes real model and tool calls, so it tells you
the cost and what it can write, and asks before it starts.

## Install the skills

Copy the folder of each skill to the place where your harness loads skills:

| Harness | All projects | One project | How you call one |
|---|---|---|---|
| Claude Code | `~/.claude/skills/` | `.claude/skills/` | `/stash-setup` |
| Codex | `~/.agents/skills/` | `.agents/skills/` | `$stash-setup`, or `/skills` |
| Kiro | `~/.kiro/skills/` | `.kiro/skills/` | `/stash-setup` |

For example, for Claude Code in all projects:

```sh
mkdir -p ~/.claude/skills
cp -r skills/setup/stash-setup skills/setup/stash-import-mcp-servers \
  skills/diagnose/stash-diagnose skills/evaluation/stash-run-eval ~/.claude/skills/
```

Start a new session. Then call a skill, or ask, for example, "set up Stash",
"import my MCP servers into Stash", or "why does Stash not work here".

## For maintainers

Each skill names only the commands, flags, and files in
[`docs/user/`](../docs/user/README.md). The unit test
`each_stash_command_in_the_user_skills_names_a_real_command_and_flag` checks
each `stash …` command in each `SKILL.md` against the command line of the
binary. It reads no other file, so keep each command in `SKILL.md`.
