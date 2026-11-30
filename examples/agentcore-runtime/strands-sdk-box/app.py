"""Strands agent in a Box, using Stash on Amazon Bedrock AgentCore Runtime."""

from __future__ import annotations

import asyncio
import json
import os
import threading
from pathlib import Path

from bedrock_agentcore.runtime import BedrockAgentCoreApp
from runtime_stash import PreparedStash, prepare

app = BedrockAgentCoreApp()
log = app.logger
_lock = threading.Lock()
_active: tuple[str, PreparedStash] | None = None

BOX = "/opt/box/box"
PROFILE = Path(__file__).resolve().parent / "box" / "profile.toml"


def prepare_session(session_id: str) -> PreparedStash:
    global _active
    with _lock:
        if _active is not None:
            active_session, prepared = _active
            if active_session != session_id:
                raise RuntimeError(
                    "this Runtime process already selected another Stash session"
                )
            return prepared

        prepared = prepare(session_id)
        _active = (session_id, prepared)
        return prepared


def box_environment(session_id: str, prepared: PreparedStash) -> dict[str, str]:
    # The box gives the agent none of these. @box/stash and the strands-agent pack
    # read them for the run, so the box's stash reaches this session's daemon.
    data_root = Path(os.environ["STASH_STORAGE_PREFIX"]) / "sessions" / session_id / ".stash"
    return {
        **os.environ,
        "STASH_DATA_ROOT": str(data_root),
        "STASH_CONTROL_ROOT": (data_root / "daemon.control").read_text().strip(),
        "STASH_CONFIG": prepared.config_path,
        "STASH_SESSION_ID": session_id,
        "STASH_MOUNT_NAME": prepared.mount_name,
    }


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
    prompt = prompt_from(payload)
    prepared = await asyncio.to_thread(prepare_session, session_id)
    log.info("Running the Strands Stash agent in a box for session %s", session_id)
    # The box's project is the mount. The agent starts there and reads it.
    process = await asyncio.create_subprocess_exec(
        BOX, "run", str(PROFILE), "--no-banner", "--", prompt,
        cwd=prepared.mount_point,
        env=box_environment(session_id, prepared),
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        stdout, stderr = await asyncio.wait_for(process.communicate(), timeout=900)
    except TimeoutError:
        # Stop the box, so that a retry of the session does not run a second one beside it.
        process.kill()
        await process.wait()
        raise
    # The box's grants, each refusal, and each command of the agent go to the Runtime log.
    log.info("box run:\n%s", stderr.decode(errors="replace"))
    lines = stdout.decode(errors="replace").strip().splitlines()
    if process.returncode or not lines or not lines[-1].startswith("{"):
        raise RuntimeError(f"box run exited {process.returncode}")
    return json.loads(lines[-1])


if __name__ == "__main__":
    app.run()
