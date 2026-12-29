from __future__ import annotations

import sys
import subprocess
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import pytest

from stash_langgraph.client import SESSION_CONTEXT_CACHE_SIZE, StashClient, StashError
from stash_langgraph.types import SessionContext


@pytest.mark.parametrize(
    "session_id",
    ["", "thread/other", "thread with spaces", "x" * 101, "éclair"],
)
def test_session_ids_follow_the_agentcore_memory_contract(session_id: str) -> None:
    with pytest.raises(StashError, match="configurable.thread_id"):
        StashClient.validate_session_id(session_id)


def test_cli_output_is_bounded_while_the_command_runs() -> None:
    client = StashClient(
        mount_name="team",
        command=[sys.executable, "-c", "import sys; sys.stdout.write('x' * 5000000)"],
    )

    with pytest.raises(StashError, match="output exceeded the limit"):
        client.run([], operation="test", session_id="thread-1")


def test_each_command_gets_only_its_langgraph_session() -> None:
    client = StashClient(
        mount_name="team",
        command=[
            sys.executable,
            "-c",
            "import os; print(os.environ['LANGGRAPH_SESSION_ID'])",
        ],
    )

    assert (
        client.run([], operation="test", session_id="thread-2").stdout.strip()
        == "thread-2"
    )


def test_session_context_discovers_and_caches_the_physical_mount() -> None:
    client: Any = StashClient(mount_name="team", virtual_workspace_root="/context")
    client.run = Mock(
        return_value=subprocess.CompletedProcess(
            [],
            0,
            '{"version":1,"state":"ready","workspace_root":"/physical/session/mounts/team",'
            '"mount_point":"/physical/session/mounts/team",'
            '"display_mount_point":"/context","context":"use virtual"}',
            "",
        )
    )

    resolved = client.session_context("thread-1")

    assert resolved.workspace_root == Path("/physical/session/mounts/team")
    assert resolved.mount_point == Path("/physical/session/mounts/team")
    assert resolved.display_mount_point == "/context"
    assert resolved.context == "use virtual"
    assert client.cached_session("thread-1") is resolved
    assert "--no-mcp" not in client.run.call_args.args[0]


def test_a_virtual_workspace_route_has_one_leading_separator() -> None:
    client = StashClient(
        mount_name="team",
        virtual_workspace_root="//workspace//stash/",
    )

    assert client.virtual_workspace_root == "/workspace/stash"


def test_search_strips_the_agent_visible_mount_route() -> None:
    client: Any = StashClient(mount_name="team", virtual_workspace_root="/context")
    outputs = [
        subprocess.CompletedProcess(
            [],
            0,
            '{"version":1,"state":"ready","workspace_root":"/physical/session/mounts/team",'
            '"mount_point":"/physical/session/mounts/team",'
            '"display_mount_point":"/context","context":"context"}',
            "",
        ),
        subprocess.CompletedProcess([], 0, '{"version":1,"results":[]}', ""),
    ]
    client.run = Mock(side_effect=outputs)
    client.session_context("thread-1")

    client.search(
        "thread-1",
        "query",
        ["/context/agentcore-memory/team/*"],
        5,
    )

    search_args = client.run.call_args_list[1].args[0]
    assert search_args[4] == "/agentcore-memory/team/*"


def test_search_at_the_displayed_mount_maps_to_the_mount_root() -> None:
    context = SessionContext(
        workspace_root=Path("/physical/session"),
        mount_point=Path("/physical/session/mounts/team"),
        virtual_workspace_root="/",
        display_mount_point="/mounts/team",
        context="context",
    )

    assert StashClient._search_path("/mounts/team", context) == "/"


def test_search_rewrites_only_path_fields_not_customer_text() -> None:
    context = SessionContext(
        workspace_root=Path("/physical/session/mounts/team"),
        mount_point=Path("/physical/session/mounts/team"),
        virtual_workspace_root="/context",
        display_mount_point="/context",
        context="context",
    )
    report = {
        "version": 1,
        "query": "customer wrote /physical/session/mounts/team in a record",
        "results": [
            {
                "path": "/agentcore-memory/team/*",
                "note": "customer wrote /physical/session/mounts/team in a record",
                "hits": [
                    {
                        "path": "/physical/session/mounts/team/result.md",
                        "preview": "customer wrote /physical/session/mounts/team in a record",
                    }
                ],
            }
        ],
    }

    mapped = StashClient._map_search_report(report, context)

    assert mapped["query"] == report["query"]
    assert mapped["results"][0]["path"] == "/context/agentcore-memory/team/*"
    assert mapped["results"][0]["note"] == report["query"]
    assert mapped["results"][0]["hits"][0]["path"] == "/context/result.md"
    assert mapped["results"][0]["hits"][0]["preview"] == report["query"]


def test_cli_output_rewrites_only_stash_owned_paths() -> None:
    context = SessionContext(
        workspace_root=Path("/physical/session/mounts/team"),
        mount_point=Path("/physical/session/mounts/team"),
        virtual_workspace_root="/context",
        display_mount_point="/context",
        context="context",
    )
    physical = str(context.mount_point)
    customer = f"customer wrote {physical} in a record"

    status = f"Mount\n  mount_point: {physical}\n  error: {customer}\n"
    assert StashClient._map_status_output(status, context) == (
        f"Mount\n  mount_point: /context\n  error: {customer}\n"
    )

    tools = (
        "TOOL  DESCRIPTION  SCHEMA\n"
        f"source/tool  {customer}  {physical}/_sources/source.md\n"
    )
    assert StashClient._map_tool_listing(tools, context) == (
        "TOOL  DESCRIPTION  SCHEMA\n"
        f"source/tool  {customer}  /context/_sources/source.md\n"
    )

    result = f"  {physical}/_tools/result/\n  content.json\n{customer}\n"
    assert StashClient._map_tool_output(result, context) == (
        f"  /context/_tools/result/\n  content.json\n{customer}\n"
    )

    binary = (
        f"  {physical}/_tools/result/\n"
        "  image.png  archive.bin\n"
        f"[image/png, 2 KiB: open {physical}/_tools/result/image.png to see it]\n"
        f"[4 KiB that is not text: {physical}/_tools/result/archive.bin]\n"
        f"{customer}\n"
    )
    assert StashClient._map_tool_output(binary, context) == (
        "  /context/_tools/result/\n"
        "  image.png  archive.bin\n"
        "[image/png, 2 KiB: open /context/_tools/result/image.png to see it]\n"
        "[4 KiB that is not text: /context/_tools/result/archive.bin]\n"
        f"{customer}\n"
    )

    single_binary = (
        f"[image/png, 2 KiB: open {physical}/_tools/result/image.png to see it]\n"
    )
    assert StashClient._map_tool_output(single_binary, context) == (
        "[image/png, 2 KiB: open /context/_tools/result/image.png to see it]\n"
    )

    saved = f"Saved {physical}/local/memories/session/topic.md"
    assert StashClient._map_note_output(saved, context) == (
        "Saved /context/local/memories/session/topic.md"
    )


def test_an_invalid_displayed_mount_is_a_stash_error() -> None:
    client = StashClient(mount_name="team", virtual_workspace_root="/context")
    with pytest.raises(StashError, match="invalid displayed mount"):
        client._parse_session_context(
            {
                "version": 1,
                "state": "ready",
                "workspace_root": "/physical/mount",
                "mount_point": "/physical/mount",
                "display_mount_point": "relative",
                "context": "context",
            },
            "/context",
        )


def test_the_session_context_cache_is_bounded() -> None:
    client: Any = StashClient(mount_name="team", virtual_workspace_root="/context")
    client.run = Mock(
        return_value=subprocess.CompletedProcess(
            [],
            0,
            '{"version":1,"state":"ready","workspace_root":"/physical/mount",'
            '"mount_point":"/physical/mount",'
            '"display_mount_point":"/context","context":"context"}',
            "",
        )
    )

    for index in range(SESSION_CONTEXT_CACHE_SIZE + 1):
        client.session_context(f"thread-{index}")

    assert len(client._session_contexts) == SESSION_CONTEXT_CACHE_SIZE
    assert "thread-0" not in client._session_contexts


@pytest.mark.parametrize("operation", ["tool", "note"])
def test_a_stateful_command_resolves_context_before_it_runs(operation: str) -> None:
    client: Any = StashClient(mount_name="team", virtual_workspace_root="/context")
    client.cached_session = Mock(side_effect=StashError("offline"))
    client.run = Mock()

    with pytest.raises(StashError, match="offline"):
        if operation == "tool":
            client.call_tool("thread-1", "source/tool", {})
        else:
            client.save_note("thread-1", "topic", "body")

    client.run.assert_not_called()
