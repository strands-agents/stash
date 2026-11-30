"""Configuration types for the Stash Strands memory manager."""

from __future__ import annotations

from collections.abc import Sequence
from pathlib import Path

from typing_extensions import Required, TypedDict


class StashConfig(TypedDict, total=False):
    """Configuration for :class:`~stash_strands.StrandsStash`.

    StrandsStash derives the Strands store identity, description, writability, and
    extraction settings from its TOML configuration, so only the Stash-specific
    fields are here. The manager passes each one to the store that it builds.
    """

    config_path: Required[str | Path]
    session_id: Required[str]
    mount_name: Required[str]
    max_search_results: int
    max_content_bytes: int
    command: str | Sequence[str]
    timeout_seconds: float
    run_id: str | None

    # A write-back sends the whole turn, as each harness of `stash attach`
    # does. True asks for the Strands default instead: each `toolUse` and
    # `toolResult` block goes away, and only the words of a turn are written.
    exclude_tool_blocks: bool

    # True (the default) gives the agent the tools of `stash mcp`, and the
    # steering names them. False gives it no tool, and the steering names
    # `stash search` and `stash tool call` for a shell that the application
    # gives the agent.
    mcp: bool
