from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any, cast

import pytest
from deepagents import create_deep_agent
from deepagents.backends import CompositeBackend, StateBackend
from deepagents.middleware.filesystem import FilesystemMiddleware
from langchain.agents import create_agent
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import (
    AIMessage,
    BaseMessage,
    HumanMessage,
    SystemMessage,
    ToolMessage,
)
from langchain_core.outputs import ChatGeneration, ChatResult
from pydantic import PrivateAttr

from stash_langgraph import LangGraphStash


class NoteModel(BaseChatModel):
    _virtual_file: str = PrivateAttr()
    _marker: str = PrivateAttr()
    _saw_stash_context: bool = PrivateAttr(default=False)
    _stash_context: str = PrivateAttr(default="")

    def __init__(self, virtual_file: str, marker: str) -> None:
        super().__init__()
        self._virtual_file = virtual_file
        self._marker = marker

    @property
    def _llm_type(self) -> str:
        return "stash-smoke"

    def bind_tools(
        self, tools: Any, *, tool_choice: Any = None, **kwargs: Any
    ) -> NoteModel:
        del tools, tool_choice, kwargs
        return self

    def _generate(
        self,
        messages: list[BaseMessage],
        stop: list[str] | None = None,
        run_manager: Any = None,
        **kwargs: Any,
    ) -> ChatResult:
        del stop, run_manager, kwargs
        for message in messages:
            if (
                isinstance(message, SystemMessage)
                and "BEGIN strands-stash" in str(message.content)
            ):
                self._saw_stash_context = True
                self._stash_context = str(message.content)
        results = [message for message in messages if isinstance(message, ToolMessage)]
        if not results:
            response = AIMessage(
                content="",
                id="assistant-status",
                tool_calls=[
                    {
                        "name": "stash_status",
                        "args": {},
                        "id": "status-1",
                        "type": "tool_call",
                    }
                ],
            )
        elif len(results) == 1:
            response = AIMessage(
                content="",
                id="assistant-tool",
                tool_calls=[
                    {
                        "name": "stash_save_note",
                        "args": {
                            "topic": "Build steps",
                            "body": f"## Key facts\n- {self._marker}.\n",
                        },
                        "id": "note-1",
                        "type": "tool_call",
                    }
                ],
            )
        elif len(results) == 2:
            response = AIMessage(
                content="",
                id="assistant-read",
                tool_calls=[
                    {
                        "name": "read_file",
                        "args": {"file_path": self._virtual_file},
                        "id": "read-1",
                        "type": "tool_call",
                    }
                ],
            )
        else:
            response = AIMessage(content="saved", id="assistant-final")
        return ChatResult(generations=[ChatGeneration(message=response)])


@pytest.mark.parametrize(
    "deep_agent", [False, True], ids=["create-agent", "deep-agent"]
)
def test_a_real_local_mount_supplies_context_tools_and_write_back(
    monkeypatch: pytest.MonkeyPatch,
    deep_agent: bool,
) -> None:
    binary = shutil.which("stash")
    if binary is None:
        pytest.skip("skipping: no stash on PATH")

    with tempfile.TemporaryDirectory(prefix="stash-langgraph-") as directory:
        root = Path(directory)
        control = root / "control"
        control.mkdir(mode=0o700)
        mount = root / "mount"
        config = root / "stash.toml"
        config.write_text(
            f'version = 1\nmount_point = "{mount}"\n\n[extraction]\nenabled = true\n',
            encoding="utf-8",
        )
        monkeypatch.setenv("STASH_DATA_ROOT", str(root / "data"))
        monkeypatch.setenv("STASH_CONTROL_ROOT", str(control))

        _run(binary, "daemon", "start")
        try:
            _run(binary, "create", "smoke", "--config", str(config))
            marker = (
                "Deep Agent read the note" if deep_agent else "LangGraph read the note"
            )
            configured_route = "/workspace//stash/"
            virtual_route = "/workspace/stash"
            virtual_file = (
                f"{virtual_route}/local/memories/langgraph-smoke/build-steps.md"
            )
            integration = LangGraphStash(
                mount_name="smoke",
                virtual_workspace_root=configured_route,
                command=binary,
            )
            assert integration.backend.virtual_workspace_root == virtual_route
            backend = CompositeBackend(
                default=StateBackend(),
                routes={f"{integration.backend.virtual_workspace_root}/": integration.backend},
            )
            model = NoteModel(virtual_file, marker)
            if deep_agent:
                agent = create_deep_agent(
                    model,
                    backend=backend,
                    middleware=[integration],
                )
            else:
                agent = create_agent(
                    model,
                    middleware=cast(
                        Any,
                        [FilesystemMiddleware(backend=backend), integration],
                    ),
                )
            result = agent.invoke(
                {"messages": [HumanMessage("save this", id="human-1")]},
                config={"configurable": {"thread_id": "langgraph-smoke"}},
            )

            note = mount / "local/memories/langgraph-smoke/build-steps.md"
            assert marker in note.read_text(encoding="utf-8")
            assert model._saw_stash_context
            assert virtual_route in model._stash_context
            assert configured_route not in model._stash_context
            assert str(mount) not in model._stash_context
            tool_results = [
                str(message.content)
                for message in result["messages"]
                if isinstance(message, ToolMessage)
            ]
            assert any(
                "smoke" in output and "ready" in output for output in tool_results
            )
            assert any(marker in output for output in tool_results)
            assert result["messages"][-1].content == "saved"
        finally:
            _run(binary, "delete", "smoke", "-y", "--remove-data", "--force")
            _run(binary, "daemon", "stop")


def _run(binary: str, *args: str) -> None:
    completed = subprocess.run(
        [binary, *args],
        env=os.environ,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if completed.returncode != 0:
        raise AssertionError(
            f"stash {' '.join(args)} exited {completed.returncode}: {completed.stderr}"
        )
