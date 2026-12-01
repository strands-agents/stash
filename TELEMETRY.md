# Usage telemetry

Stash sends anonymous usage analytics so the Strands Agents team can
see which versions, operating systems, harnesses, and source kinds are in use.
Usage analytics is on by default; run `stash usage-analytics disable` to turn it
off for the data root. See
[`stash usage-analytics`](docs/user/commands.md#stash-usage-analytics) to check
the setting or turn it off through environment variables.

## How it works

- The Stash daemon, the background process that serves your mounts, sends the
  pings to `https://telemetry.strandsagents.com/stash/ping`.
- It sends a start ping one time for each data root, when a mount has been
  ready for five minutes. Then it sends a heartbeat about once a day.
- After the daemon starts, it waits at least five minutes before it sends the
  first ping. You can run `stash usage-analytics disable` during that time or
  at any time after.
- If a ping fails, Stash keeps working and does not send that ping again. The
  daemon waits at most three seconds for a ping, and the daemon log names each
  one. A host that sleeps sends its heartbeat within one hour after it wakes.

## What we collect when usage analytics is on

| What | Detail |
| --- | --- |
| Event | `start/1` or `heartbeat/1`. |
| Version | The Stash version as `x.y.z`, with no prerelease tag. |
| Operating system | `linux`, `macos`, or `other`. No OS version. |
| Runtime | Whether the daemon runs on AgentCore Runtime. |
| Harnesses | Each of Claude Code, Codex, and Kiro that `stash attach` installed. Also Strands, when a Strands agent was active on a ready mount since the last ping. |
| Sources | For each kind of source across all mounts, such as `agentcore-memory`, `mcp`, or `gateway.web-search`, how many there are. |

The [`stash usage-analytics` reference](docs/user/commands.md#stash-usage-analytics)
lists the exact payload and each field's values.

## What we do not collect

A ping holds no installation or session ID, and no name, path, URL, host, ARN,
AWS Region, account, query, tool name, or content. It sends no count of
searches or tool calls, and no prompt, agent output, credential, or config
text.

## Mount metrics are separate

Usage analytics is different from the metrics that each mount records on your
machine. Turning usage analytics off does not change those metrics. See
[Observe and measure](docs/user/guides/observe.md).

## Turn it off

```sh
stash usage-analytics disable
```

Set `DO_NOT_TRACK=1` (or `CI`) before `stash create` or `stash daemon start` to
start a new data root with usage analytics off. On AgentCore Runtime, each
session has its own data root: set `DO_NOT_TRACK` where the agent runs
`stash create --session-id`. See [Usage analytics](docs/user/guides/usage-analytics.md).

Turning usage analytics off stops future pings. It does not delete data that
Stash already sent.
