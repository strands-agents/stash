# Strands SDK in a Box, with Stash, on AgentCore Runtime

This sample runs a Python Strands agent inside a [Box](https://github.com/strands-agents/box),
with Stash, in one AgentCore Runtime V2 session. The application serves the Stash mount and
starts the box. The agent reaches the mount, Stash, and Bedrock only through the box, under its
policy.

## What the agent does

The example is a research assistant. Ask it a question that needs prior organizational context.
The agent:

1. starts with facts hydrated from AgentCore Memory;
2. reads the mount with `ls`, `cat`, and `grep` in the box's shell;
3. runs `stash search` in the box's shell when the prompt needs more context;
4. returns its answer through AgentCore Runtime; and
5. flushes the completed turn and tool activity through the Stash memory manager for Memory
   write-back.

## How the example is structured

- `app.py` is the Runtime entry point. It validates the prompt, prepares the session's mount, and
  runs `box run box/profile.toml` from the mount.
- `runtime_stash.py` prepares the Runtime session. It creates and binds the `research` mount,
  waits for it to become ready, and returns the resolved configuration and mount point.
- `stash.template.toml` declares the Memory source and its hydration and write-back behavior.
- `box/profile.toml` names the `stash` and `strands-agent` packs. The project is
  the mount, which the agent and its tools read and do not change.
- `box/policy.dw` lets the box's shell run commands, and keeps `stash` to `search` and `hook` on
  the `research` mount.
- `box/packs/strands-agent/` runs `agent.py`, the Bedrock-backed Strands `Agent` with a shell
  tool and `StrandsStash`. Its Bedrock route signs each request with the Runtime role, outside
  the box.
- `box/packs/stash/` lets the box run the `stash` CLI. The Dockerfile adds it to the agent's
  own packs.
- `invoke.py` sends a prompt with a stable Runtime session ID.
- The Dockerfile and deployment scripts build, publish, deploy, and clean up the sample
  environment.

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
  ├── box run box/profile.toml, from the mount
  │    └── agent.py
  │         ├── Bedrock model, signed by the box
  │         ├── shell tool: ls, cat, grep, stash search
  │         └── StrandsStash: stash hook, through the box's shell
  ├── Stash daemon
  └── managed session storage
```

The agent holds no AWS credentials. In the box, `stash` is the tool of the `stash` pack, which reaches
the session's daemon through the data root and control root that `app.py` gives `box run`.

## Prerequisites

- AWS CLI and credentials for the target account;
- Docker Buildx with Linux ARM64 support;
- Python 3.11 or later;
- an existing AgentCore Memory that you provide;
- access to the configured Bedrock model.

## Quick start

```sh
python3 -m venv .venv
source .venv/bin/activate
pip install -r requirements.txt
cp sample.env .env
```

Fill the required `.env` values, and set the namespaces in `stash.template.toml` to the ones
that your Memory's strategies write. Then build, deploy, and invoke:

```sh
./build-and-push.sh
python deploy.py
python invoke.py \
  --session 00000000-0000-4000-8000-000000000123 \
  "What do we already know about our deployment process?"
```

The Runtime log shows the box's grants, each refusal, and each command the agent ran.

## Cleanup

```sh
python cleanup.py
```

Cleanup deletes the Runtime endpoint, Runtime, and execution role. It keeps ECR, Memory, and
session storage.
