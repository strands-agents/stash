"""Environment and request validation for the Python AgentCore example."""

from __future__ import annotations

import os
import uuid
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path


DEFAULT_MODEL_ID = "global.anthropic.claude-sonnet-4-5-20250929-v1:0"
DEFAULT_MOUNT_NAME = "agentcore-example"


def create_run_session_id() -> str:
    """Return an application-owned session ID for one process run."""
    return f"stash-run-{uuid.uuid4()}"


@dataclass(frozen=True, slots=True)
class RuntimeSettings:
    """Resolved settings for one AgentCore runtime process."""

    config_path: str
    mount_name: str
    command: str
    model_id: str


def load_settings(environment: Mapping[str, str] | None = None) -> RuntimeSettings:
    """Resolve the environment that the memory manager needs.

    Only `STASH_CONFIG` has no default, because which mount to read is a choice
    that this example cannot make for you. A blank value takes the default.
    """
    env = os.environ if environment is None else environment
    config_value = env.get("STASH_CONFIG", "").strip()
    if not config_value:
        raise RuntimeError("STASH_CONFIG must point to a Stash TOML file.")

    config_path = Path(config_value).expanduser()
    if not config_path.is_absolute():
        raise RuntimeError("STASH_CONFIG must be an absolute path.")

    return RuntimeSettings(
        config_path=str(config_path),
        mount_name=env.get("STASH_MOUNT_NAME", "").strip() or DEFAULT_MOUNT_NAME,
        command=env.get("STASH_COMMAND", "").strip() or "stash",
        model_id=env.get("BEDROCK_MODEL_ID", "").strip() or DEFAULT_MODEL_ID,
    )


def extract_prompt(payload: object) -> str:
    """Return a non-empty prompt from an AgentCore invocation payload."""
    prompt = payload.get("prompt") if isinstance(payload, dict) else None
    if not isinstance(prompt, str) or not prompt.strip():
        raise ValueError("payload.prompt must be a non-empty string.")
    return prompt
