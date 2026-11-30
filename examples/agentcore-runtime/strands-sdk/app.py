"""Strands agent using Stash on Amazon Bedrock AgentCore Runtime."""

from __future__ import annotations

import asyncio
import os
import threading

from bedrock_agentcore.runtime import BedrockAgentCoreApp
from runtime_stash import PreparedStash, prepare
from stash_strands import StrandsStash
from strands import Agent
from strands.models.bedrock import BedrockModel
from strands.vended_tools import file_editor

app = BedrockAgentCoreApp()
log = app.logger
_lock = threading.Lock()
_active: tuple[str, Agent, StrandsStash] | None = None


def build_agent(session_id: str) -> tuple[Agent, StrandsStash]:
    global _active
    with _lock:
        if _active is not None:
            active_session, agent, manager = _active
            if active_session != session_id:
                raise RuntimeError(
                    "this Runtime process already selected another Stash session"
                )
            return agent, manager

        prepared: PreparedStash = prepare(session_id)
        manager = StrandsStash(
            config_path=prepared.config_path,
            session_id=session_id,
            mount_name=prepared.mount_name,
            command="stash",
        )
        agent = Agent(
            model=BedrockModel(model_id=os.environ["BEDROCK_MODEL_ID"]),
            system_prompt=(
                "You are a research assistant. Read Stash context before answering, "
                "and use its search tools when current or prior information is needed."
            ),
            tools=[file_editor],
            memory_manager=manager,
        )
        _active = (session_id, agent, manager)
        return agent, manager


def prompt_from(payload: object) -> str:
    prompt = payload.get("prompt") if isinstance(payload, dict) else None
    if not isinstance(prompt, str) or not prompt.strip():
        raise ValueError("payload.prompt must be a non-empty string")
    return prompt


@app.entrypoint
async def invoke(payload: object, context):
    session_id = getattr(context, "session_id", "")
    if not session_id:
        raise ValueError("AgentCore Runtime did not provide a session ID")
    agent, manager = await asyncio.to_thread(build_agent, session_id)
    log.info("Invoking the Strands Stash agent for session %s", session_id)
    async for event in agent.stream_async(prompt_from(payload)):
        if isinstance(event, dict) and "event" in event:
            yield event
    await manager.flush()


if __name__ == "__main__":
    app.run()
