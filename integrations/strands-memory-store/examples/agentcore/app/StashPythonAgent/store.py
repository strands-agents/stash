"""The Stash memory manager of the example agent."""

from __future__ import annotations

from stash_strands import StrandsStash
from strands.vended_tools import file_editor

from settings import RuntimeSettings

# The steering tells the agent to read the files of the mount, and the tools of
# `stash mcp` read no file. The manager checks at the start that this app can
# read the mount point, so the tool can open each file. The tool can also write
# a file, but the files of the mount are read-only.
FILE_TOOLS = [file_editor]


def create_memory_manager(settings: RuntimeSettings, session_id: str) -> StrandsStash:
    """Return the memory of the agent for the configured mount.

    `StrandsStash` builds the store, and starts `stash mcp` for the mount. The
    agent searches with its `search` tool, and calls the tools of each source.
    It opens each file with `FILE_TOOLS`. None of them runs a shell command,
    so this agent needs no shell. It runs no search on each turn, because the
    agent asks for one when it wants it.
    """
    return StrandsStash(
        config_path=settings.config_path,
        session_id=session_id,
        mount_name=settings.mount_name,
        command=settings.command,
    )
