# Strands SDK and Stash on AgentCore Runtime

This sample runs a Python Strands agent and Stash in one AgentCore Runtime V2
session. The application passes `StrandsStash` to the agent as its memory
manager.

## What the agent does

The example is a research assistant. Give it a question that may require both
prior organizational context and current public information. The agent:

1. starts with facts hydrated from AgentCore Memory;
2. searches Memory or Gateway WebSearch through Stash when the prompt needs
   more context;
3. uses the Strands file editor to inspect files materialized by Stash;
4. streams its answer back through AgentCore Runtime; and
5. flushes the completed turn and tool activity through the Stash memory
   manager for Memory write-back.

For example, ask it to combine a previous architectural decision stored in
Memory with recent public information returned by WebSearch.

## How the example is structured

- `app.py` is the Runtime entry point. It validates the prompt, creates the
  Bedrock-backed Strands `Agent`, registers the file editor, streams agent
  events, and flushes the memory manager after the turn.
- `runtime_stash.py` prepares the Runtime session. It creates and binds the
  `research` mount, waits for it to become ready, and returns the resolved
  configuration to `StrandsStash`.
- `stash.template.toml` declares the Memory and Gateway sources and their
  hydration and write-back behavior.
- `invoke.py` sends a prompt with a stable Runtime session ID.
- `stop-session.py` stops that Runtime session so recovery can be exercised.
- The Dockerfile and deployment scripts build, publish, deploy, and clean up
  the sample environment.

## Packages

The Runtime image installs the Stash CLI from `@strands-agents/stash` on npm
and `StrandsStash` from `strands-stash-memory-manager` on PyPI. It does not
build either package from this repository. Keep the package versions pinned to
releases that you have tested together.

## Flow

```text
invoke.py
  │ Runtime session ID + prompt
  ▼
AgentCore Runtime V2
  ├── runtime_stash.prepare()
  │    ├── stash create
  │    ├── stash bind
  │    └── wait for ready
  ├── Agent(memory_manager=StrandsStash(...))
  │    ├── Bedrock model
  │    ├── file editor
  │    └── Stash memory and MCP tools
  ├── Stash daemon
  └── S3 Files session storage
```

## Prerequisites

- AWS CLI and credentials for the target account;
- Docker Buildx with Linux ARM64 support;
- Python 3.11 or later;
- existing private Runtime networking and an S3 Files access point, or the
  optional `infra/` stack;
- an existing AgentCore Memory that you provide;
- an existing AgentCore Gateway with a WebSearch target that you provide;
- access to the configured Bedrock model.

## Quick start

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
cp sample.env .env
```

Fill the required `.env` values. Then build, deploy, and invoke:

```sh
./build-and-push.sh
python deploy.py
python invoke.py \
  --session 00000000-0000-4000-8000-000000000123 \
  "Use prior context and current web results to summarize recent AgentCore changes."
```

If you do not already have suitable networking and S3 Files resources, run
`./infra/deploy.sh us-west-2` before building. This optional stack fills those
infrastructure values in `.env`; it does not create Memory, Gateway, or other
Stash sources.

Verify Runtime logs, `stash status research`, hydrated context, search results,
file access, and Memory write-back.

## Cleanup

```sh
python cleanup.py
```

Cleanup deletes the Runtime endpoint, Runtime, and execution role. It keeps
ECR, Memory, Gateway, networking, S3 Files, and durable session data.

See the [complete sample guide](GUIDE.md) for package setup, configuration,
IAM, durable recovery verification, diagnostics, and cleanup.
