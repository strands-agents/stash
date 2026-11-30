"""AgentCore Runtime application using the Python Stash memory manager."""

from __future__ import annotations

from bedrock_agentcore.runtime import BedrockAgentCoreApp
from strands import Agent
from strands.models.bedrock import BedrockModel

from prompt import SYSTEM_PROMPT
from settings import create_run_session_id, extract_prompt, load_settings
from store import FILE_TOOLS, create_memory_manager

RUN_SESSION_ID = create_run_session_id()

app = BedrockAgentCoreApp()
log = app.logger
log.info("Stash run session ID: %s", RUN_SESSION_ID)

SETTINGS = load_settings()
MEMORY = create_memory_manager(SETTINGS, RUN_SESSION_ID)

# `Agent(...)` runs the manager, which proves that the mount serves and adds its
# session context to the prompt. It runs here, at import, so a mount that does
# not serve fails the start of the app and not the first ask. The manager
# blocks the thread that calls it, and at import there is no event loop to stall.
AGENT = Agent(
    model=BedrockModel(model_id=SETTINGS.model_id),
    system_prompt=SYSTEM_PROMPT,
    tools=FILE_TOOLS,
    memory_manager=MEMORY,
)


@app.entrypoint
async def invoke(payload: object):
    """Stream a response using the application-owned run session."""
    prompt = extract_prompt(payload)
    log.info("Invoking Stash agent for run session %s", RUN_SESSION_ID)

    async for event in AGENT.stream_async(prompt):
        if not isinstance(event, dict) or "event" not in event:
            continue
        content_start = event["event"].get("contentBlockStart")
        if content_start is not None and not content_start.get("start"):
            continue
        yield event

    # Stash accepts a write into a durable local queue. Flush at the end of each
    # invocation, so the newest turn is not left buffered.
    await MEMORY.flush()


if __name__ == "__main__":
    app.run()
