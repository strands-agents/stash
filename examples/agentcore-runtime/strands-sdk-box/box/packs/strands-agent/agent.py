"""The Strands agent that app.py runs in the box. It reaches Stash only through the box's shell."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys

from stash_strands import StrandsStash
from strands import Agent, tool
from strands.models.bedrock import BedrockModel


@tool
def shell(command: str) -> str:
    """Run one shell command in the box, such as `ls`, `cat`, `grep`, or `stash search`."""
    done = subprocess.run(["zsh", "-c", command], capture_output=True, text=True, timeout=120)
    output = (done.stdout + done.stderr)[-16000:] or f"(exit {done.returncode}, no output)"
    # The Runtime log gets each command and the start of its output.
    print(f"$ {command}\n{output[:2000]}", file=sys.stderr)
    return output


manager = StrandsStash(
    config_path=os.environ["STASH_CONFIG"],
    session_id=os.environ["STASH_SESSION_ID"],
    mount_name=os.environ["STASH_MOUNT_NAME"],
    command="stash",
    mcp=False,
)
agent = Agent(
    model=BedrockModel(model_id=os.environ["BEDROCK_MODEL_ID"]),
    system_prompt=(
        "You are a research assistant. Read Stash context before answering, "
        "and use `stash search` when prior information is needed."
    ),
    tools=[shell],
    memory_manager=manager,
    callback_handler=None,
)
answer = str(agent(sys.argv[1]))
# Write the turn back before the box ends.
asyncio.run(manager.flush())
print(json.dumps({"answer": answer}))
