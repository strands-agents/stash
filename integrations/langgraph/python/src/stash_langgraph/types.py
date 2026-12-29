"""Public types for the Stash LangGraph middleware."""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

from typing_extensions import NotRequired, TypedDict


class StashConfig(TypedDict):
    """Configuration accepted by :class:`~stash_langgraph.LangGraphStash`."""

    mount_name: str
    virtual_workspace_root: NotRequired[str]
    command: NotRequired[str | Sequence[str]]
    timeout_seconds: NotRequired[float]


@dataclass(frozen=True)
class SessionContext:
    """Resolved physical paths and agent-visible context for one thread."""

    workspace_root: Path
    mount_point: Path
    virtual_workspace_root: str
    display_mount_point: str
    context: str
