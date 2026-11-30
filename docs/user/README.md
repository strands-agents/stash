# Stash user documentation

These pages tell how to use Stash. `docs/site-manifest.json` selects each page below,
and publishes it to the Strands docs site in its navigation group. This README is not
published.

When you add, move, or remove a page, change the manifest in the same pull request.
The `title` of each manifest entry is the text of the first line of its page, after
`# `.


## Get started

- [Overview](overview.md)
- [Quickstart](quickstart.md)
- [How Stash works](how-it-works.md)

## Capabilities

- [One interface](capabilities/one-interface.md)
- [Hydration](capabilities/hydration.md)
- [Progressive disclosure](capabilities/progressive-disclosure.md)
- [Managed workspace](capabilities/managed-workspace.md)
- [Local memory](capabilities/local-memory.md)
- [Feedback loops](capabilities/feedback-loops.md)

## Guides

- [Connect sources](guides/connect-sources.md)
- [The mount](guides/mount.md)
- [Attachment modes: MCP or CLI](guides/attachment-modes.md)
- [Secure Stash](guides/security.md)
- [Observe and measure](guides/observe.md)
- [Usage analytics](guides/usage-analytics.md)
- [Troubleshoot](guides/troubleshoot.md)

## Sources

- [AgentCore Memory source](sources/agentcore-memory.md)
- [AgentCore Gateway sources](sources/gateway.md)
- [MCP source](sources/mcp.md)
- [Plugin source](sources/plugin.md)
- [Write a plugin](sources/write-a-plugin.md)

## Integrations

- [Supported harnesses and frameworks](integrations/harnesses.md)
- [Claude Code](integrations/claude-code.md)
- [Codex](integrations/codex.md)
- [Kiro](integrations/kiro.md)
- [Strands Agents](integrations/strands.md)
- [Deploy on AgentCore Runtime](integrations/agentcore-runtime.md)
- [Run an agent in a box](integrations/box.md)
- [The local store](integrations/local-store.md)

## Reference

- [Command reference](commands.md)
- [Configuration reference](configuration.md)
- [Plugin protocol](plugins.md)

The repository [README](../../README.md) also has the install steps, a first
mount, and the recovery steps.
