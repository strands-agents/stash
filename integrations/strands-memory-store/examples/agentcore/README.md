# Stash Strands agents for AgentCore dev

A Python agent and a TypeScript agent that read a Stash mount through
`StrandsStash`, and run with `agentcore dev`. Each agent gets the session
context of the mount in its system prompt, the tools of `stash mcp`, and the
file editor of the Strands SDK (`file_editor` in Python, `fileEditor` in
TypeScript). Neither agent has a shell. The file editor opens each file that a
search names. The mount files are read-only (mode `0444`).

## Prerequisites

- AWS credentials for Amazon Bedrock and the AgentCore Memory.
- Rust, Python 3.14 with `uv`, and Node.js 22 with npm.
- The AgentCore CLI: `npm install -g @aws/agentcore`.

Run each command from `integrations/strands-memory-store/examples/agentcore`.

## 1. Build and configure

```sh
cargo build --manifest-path ../../../../Cargo.toml -p stash-cli
uv sync --project app/StashPythonAgent --dev
npm --prefix app/StashTypeScriptAgent ci
npm --prefix app/StashTypeScriptAgent run build
cp stash.example.toml stash.local.toml
cp agentcore/.env.example agentcore/.env.local
```

In `stash.local.toml`, replace the memory ARN. Replace `demo-user` in
`write.trajectory.actor` and in the namespace with the same actor ID.

In `agentcore/.env.local`, which `agentcore dev` loads:

- set absolute paths for `STASH_CONFIG` and `STASH_COMMAND`. The agents run
  `STASH_COMMAND` by its path;
- keep `STASH_MOUNT_NAME`, or choose another name;
- set the AWS profile and Region;
- set `STASH_MEMORY_ID` and `STASH_ACTOR_ID` to the values of the TOML file.

## 2. Start Stash

Terminal 1:

```sh
set -a; . agentcore/.env.local; set +a
"$STASH_COMMAND" create "$STASH_MOUNT_NAME" --config "$STASH_CONFIG"
"$STASH_COMMAND" status "$STASH_MOUNT_NAME"   # wait for state: ready
```

If the `mount_point` exists, it must be empty. Run `agentcore dev` with the
same `HOME` (or `STASH_DATA_ROOT`) as `stash create`, so that the agents find
the same daemon.

To stop serving and keep the mount, run `"$STASH_COMMAND" daemon stop`. To
remove the mount and its files, run
`"$STASH_COMMAND" delete "$STASH_MOUNT_NAME" --yes --remove-data`. It refuses
while the mount has unsent turns.

## 3. Look at the mount

```sh
cat /tmp/stash-agentcore-example/_sources/*.md
"$STASH_COMMAND" search "$STASH_MOUNT_NAME" "deployment patterns" \
  --path '/agentcore-memory/agent-memory/*'
```

The search writes each hit into the mount as a file. The `search` tool of the
agent runs the same search. `agentcore dev --logs` shows the
`stash.search.request` and `stash.search.response` lines, and each tool call.

## 4. Start and invoke an agent

Terminal 2 (use `StashTypeScriptAgent` to test TypeScript):

```sh
agentcore dev --runtime StashPythonAgent --skip-deploy --logs
```

The log prints `Stash run session ID: stash-run-<uuid>`. Terminal 3:

```sh
agentcore dev --runtime StashPythonAgent --stream \
  "Check the Stash mount for deployment patterns before answering."
```

## 5. Check the write-back

```sh
set -a; . agentcore/.env.local; set +a
aws bedrock-agentcore list-events \
  --memory-id "$STASH_MEMORY_ID" --actor-id "$STASH_ACTOR_ID" \
  --session-id "stash-run-<uuid-from-log>" --include-payloads \
  --profile "$AWS_PROFILE" --region "$AWS_REGION" --output json > events.json
grep -E '"role": "(USER|ASSISTANT|TOOL)"' events.json
grep -q tool_use events.json || echo "no tool call was written back" >&2
```

The daemon sends the turns in the background. If no turn shows, wait a few
seconds and run it again. A pass shows the user and assistant text, and one
`TOOL` record for the tool call that read the mount.
