import asyncio
import json
import subprocess
from pathlib import Path
from unittest.mock import patch

from strands import Agent

from settings import RuntimeSettings
from store import FILE_TOOLS, create_memory_manager


def _settings(tmp_path: Path) -> RuntimeSettings:
    config = tmp_path / "stash.toml"
    config.write_text(
        f"version = 1\nmount_point = {json.dumps(str(tmp_path / 'mnt'))}\n", encoding="utf-8"
    )
    return RuntimeSettings(
        config_path=str(config),
        mount_name="team-memory",
        command="stash",
        model_id="example.model-v1",
    )


def test_the_memory_manager_checks_the_configured_mount(tmp_path: Path) -> None:
    manager = create_memory_manager(_settings(tmp_path), "stash-run-1")
    ready = subprocess.CompletedProcess(
        args=[],
        returncode=0,
        stdout="<!-- BEGIN strands-stash -->\nsteering\n<!-- END strands-stash -->\n",
        stderr="",
    )

    with patch.object(manager.store, "_run_cli", return_value=ready) as run:
        asyncio.run(manager.store.session_context())

    assert run.call_args.args[0] == [
        "hook",
        "--event",
        "session-start",
        "--source",
        "strands",
        "--name",
        "team-memory",
    ]


# The manager adds no tool: the agent searches with the tools of the `stash mcp`
# server, which the manager starts with the agent.
def test_the_memory_manager_searches_the_mount_with_the_tools_of_stash_mcp(tmp_path: Path) -> None:
    manager = create_memory_manager(_settings(tmp_path), "stash-run-1")

    assert manager.store.mcp
    assert list(manager.tools) == []


# This app gives the agent no shell, so it opens each file of the mount with
# its file tool.
def test_the_agent_opens_a_read_only_file_of_the_mount_with_its_file_tool(tmp_path: Path) -> None:
    page = tmp_path / "mnt" / "_sources" / "memory.md"
    page.parent.mkdir(parents=True)
    page.write_text("the memory source\n", encoding="utf-8")
    page.chmod(0o444)
    agent = Agent(tools=FILE_TOOLS)

    result = agent.tool.file_editor(command="view", path=str(page), record_direct_tool_call=False)

    assert result["status"] == "success"
    assert "the memory source" in str(result["content"])
