# Local LangGraph agent with Stash

This example creates a local Stash mount and gives a LangGraph agent three
ways to use it:

- steering that explains the mounted context;
- Stash tools for status, search, source tools, and durable notes;
- standard filesystem tools routed to the read-only Stash mount.

The application chooses the agent-visible filesystem route. Stash resolves the
physical mount separately and renders steering with the configured route.

## Prerequisites

- Python 3.11 or later;
- Rust and Cargo;
- `uv` or another Python environment manager;
- AWS credentials for the Bedrock model used by the example.

The LangGraph package and the required Stash hook changes are not released yet.
Use the CLI and Python package from the same checkout while testing them.

## Build and start Stash

From the repository root:

```sh
cargo build -p stash-cli
export PATH="$PWD/target/debug:$PATH"

export STASH_DATA_ROOT=/tmp/stash-langgraph-example-data
export STASH_CONTROL_ROOT=/tmp/stash-langgraph-example-control
mkdir -p "$STASH_CONTROL_ROOT"
chmod 700 "$STASH_CONTROL_ROOT"

stash daemon start
stash create langgraph-example \
  --config integrations/langgraph/examples/stash.toml
```

The configuration enables the local note store. Add Memory, Gateway, MCP, or
other sources to the configuration when testing their search and tool
capabilities.

## Install and run the example

Create an isolated environment from the repository root:

```sh
python3 -m venv /tmp/stash-langgraph-example-venv
. /tmp/stash-langgraph-example-venv/bin/activate
python -m pip install -e integrations/langgraph/python langchain-aws
```

Choose an absolute route that is not assigned to another filesystem backend.
The route below is an example, not a Stash-reserved path:

```sh
export APP_STASH_ROUTE=/workspace/stash
export AWS_REGION=us-east-1
python integrations/langgraph/examples/agent.py
```

The example passes `APP_STASH_ROUTE` to `LangGraphStash`, then registers the
normalized value from `stash.backend.virtual_workspace_root` with
`CompositeBackend`. The model therefore sees `/workspace/stash` in steering
and uses the same path with `read_file`, `glob`, and `grep`.

Set `BEDROCK_MODEL_ID`, `STASH_MOUNT_NAME`, `LANGGRAPH_THREAD_ID`, or
`LANGGRAPH_ACTOR_ID` to replace the sample defaults.

## Test against the current Stash checkout

The smoke test does not call a model. It starts a real local daemon, creates a
mount, exercises `create_agent` and `create_deep_agent`, saves a note, reads it
through the routed filesystem backend, verifies steering, and removes the
mount.

From the repository root:

```sh
cargo build -p stash-cli
export STASH_CHECKOUT_BIN="$PWD/target/debug"
cd integrations/langgraph/python
PATH="$STASH_CHECKOUT_BIN:$PATH" \
  UV_CACHE_DIR=/tmp/stash-langgraph-uv-cache \
  uv run --extra test pytest -q tests/test_smoke.py
```

Run all integration tests with:

```sh
PATH="$STASH_CHECKOUT_BIN:$PATH" \
  UV_CACHE_DIR=/tmp/stash-langgraph-uv-cache \
  uv run --extra test pytest -q
uv run --extra test mypy src tests
```

## Clean up

```sh
stash delete langgraph-example -y --remove-data --force
stash daemon stop
```
