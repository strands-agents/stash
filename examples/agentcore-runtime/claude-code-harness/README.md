# Claude Code and Stash on AgentCore Runtime

This sample runs Claude Code and Stash in one AgentCore Runtime V2 session.

## What the agent does

The example provides a persistent Claude Code workspace for research and
development tasks. Claude can inspect or create workspace files, read context
hydrated from AgentCore Memory, search Memory and Gateway WebSearch through
Stash MCP, and open the files produced by those searches.

At the end of a turn, the installed hooks queue the completed Claude transcript
for write-back to Memory. Reconnecting with the same Runtime session ID returns
to the same durable workspace and Stash context.

Try asking Claude to research a current topic, compare it with a decision from
Memory, and save a summary in the workspace.

## How the example is structured

- `connect.py` opens a Runtime command shell and supplies a stable session ID.
- `run-with-stash.sh` selects the session workspace and starts Stash before
  Claude.
- `prepare_stash.py` creates and binds the `research` mount, waits for it to
  become ready, and runs `stash attach` against the Claude workspace.
- `stash.template.toml` declares the Memory and Gateway sources.
- `run-claude.sh` configures Claude Code for Bedrock and starts either an
  interactive shell or a one-shot prompt.
- `stash attach` writes the workspace steering, hooks, and MCP configuration
  that connect Claude Code to Stash.
- The Dockerfile and deployment scripts build, publish, deploy, connect to,
  and clean up the sample environment.

## Flow

```text
connect.py
  │ Runtime session ID
  ▼
AgentCore Runtime V2
  ├── prepare_stash.py
  │    ├── stash create
  │    ├── stash bind
  │    ├── wait for ready
  │    └── stash attach
  ├── Claude Code workspace
  │    ├── Stash steering
  │    ├── lifecycle hooks
  │    └── stash mcp
  ├── Stash daemon
  └── S3 Files session storage
```

`stash attach` adds Claude steering, hooks, and the workspace-scoped Stash MCP
server. The session-start hook warms the mount. The turn-end hook queues the
completed transcript for Memory write-back.

## Prerequisites

- AWS CLI and credentials for the target account;
- Docker Buildx with Linux ARM64 support;
- Python 3.11 or later;
- existing private Runtime networking and an S3 Files access point, or the
  optional `infra/` stack;
- an existing AgentCore Memory that you provide;
- an existing AgentCore Gateway with a WebSearch target that you provide;
- tested Stash and Claude Code npm versions.

All AWS resources must use the configured account and Region.

## Quick start

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
cp sample.env .env
```

Fill the required `.env` values. If you do not already have suitable networking
and S3 Files resources, run:

```sh
./infra/deploy.sh us-west-2
```

This optional stack fills the networking and storage values in `.env`; it does
not create Memory, Gateway, or other Stash sources.

Build, deploy, and connect:

```sh
./build-and-push.sh
python deploy.py
python connect.py
```

Reuse the printed session ID to reconnect:

```sh
python connect.py --session SESSION_ID
```

Verify `stash status research`, Memory search, Gateway WebSearch, materialized
files, and transcript write-back.

## Cleanup

```sh
python cleanup.py
```

Cleanup deletes the Runtime and its execution role. It keeps ECR, Memory,
Gateway, networking, S3 Files, and durable session data.

See the [complete sample guide](GUIDE.md) for configuration, IAM, deployment,
verification, observability, security, troubleshooting, and optional
infrastructure cleanup.
