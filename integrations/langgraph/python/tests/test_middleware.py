from __future__ import annotations

import asyncio
import json
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, cast
from unittest.mock import Mock, patch

import pytest
import stash_langgraph.middleware as middleware_module
from deepagents import create_deep_agent
from deepagents.backends import CompositeBackend, StateBackend
from deepagents.backends.filesystem import FilesystemBackend
from deepagents.middleware.filesystem import FilesystemMiddleware
from langchain.agents import create_agent
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import AIMessage, BaseMessage, HumanMessage, ToolMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from langchain_core.runnables import RunnableConfig
from langgraph.checkpoint.memory import InMemorySaver
from pydantic import PrivateAttr

from stash_langgraph import LangGraphStash, SessionContext, StashError


class RecordingModel(BaseChatModel):
    _seen: list[list[BaseMessage]] = PrivateAttr(default_factory=list)
    _tool_call: dict[str, Any] | None = PrivateAttr(default=None)
    _bound_tools: list[str] = PrivateAttr(default_factory=list)

    def __init__(self, *, tool_call: dict[str, Any] | None = None) -> None:
        super().__init__()
        self._tool_call = tool_call

    @property
    def _llm_type(self) -> str:
        return "stash-test"

    def bind_tools(
        self, tools: Any, *, tool_choice: Any = None, **kwargs: Any
    ) -> RecordingModel:
        del tool_choice, kwargs
        self._bound_tools = [item.name for item in tools]
        return self

    def _generate(
        self,
        messages: list[BaseMessage],
        stop: list[str] | None = None,
        run_manager: Any = None,
        **kwargs: Any,
    ) -> ChatResult:
        del stop, run_manager, kwargs
        self._seen.append(messages)
        if self._tool_call and not any(
            isinstance(message, ToolMessage) for message in messages
        ):
            response = AIMessage(
                content="",
                id="assistant-tool",
                tool_calls=[
                    {
                        "name": self._tool_call["name"],
                        "args": self._tool_call["args"],
                        "id": "call-1",
                        "type": "tool_call",
                    }
                ],
            )
        else:
            response = AIMessage(content="answer", id=f"assistant-{len(self._seen)}")
        return ChatResult(generations=[ChatGeneration(message=response)])

    async def _agenerate(
        self,
        messages: list[BaseMessage],
        stop: list[str] | None = None,
        run_manager: Any = None,
        **kwargs: Any,
    ) -> ChatResult:
        return self._generate(messages, stop=stop, run_manager=run_manager, **kwargs)


def middleware() -> LangGraphStash:
    return LangGraphStash(mount_name="team")


def resolved(
    *,
    workspace: str = "/tmp/team",
    mount: str = "/tmp/team",
    virtual: str = "/",
    display: str = "/",
    context: str = "STASH CONTEXT",
) -> SessionContext:
    return SessionContext(
        workspace_root=Path(workspace),
        mount_point=Path(mount),
        virtual_workspace_root=virtual,
        display_mount_point=display,
        context=context,
    )


def stub_session(
    integration: LangGraphStash, context: SessionContext | None = None
) -> Any:
    client: Any = integration._client
    value = context or resolved()
    client.session_context = Mock(return_value=value)
    client.cached_session = Mock(return_value=value)
    return client


def test_one_thread_gets_context_write_back_and_the_next_note_request() -> None:
    integration = middleware()
    client = stub_session(integration)
    client.ingest = Mock(side_effect=["SAVE A NOTE", None])
    model = RecordingModel()
    agent = create_agent(model, middleware=[integration], checkpointer=InMemorySaver())
    config: RunnableConfig = {"configurable": {"thread_id": "thread-1"}}

    first = agent.invoke(
        cast(Any, {"messages": [HumanMessage("first", id="human-1")]}), config=config
    )
    second = agent.invoke(
        cast(Any, {"messages": [HumanMessage("second", id="human-2")]}), config=config
    )

    assert first["stash_note_request"] == "SAVE A NOTE"
    assert second["stash_note_request"] is None
    assert model._seen[0][0].content == "STASH CONTEXT"
    assert model._seen[1][0].content == "STASH CONTEXT\n\nSAVE A NOTE"
    payloads = [call.args[1] for call in client.ingest.call_args_list]
    assert [
        [message["id"] for message in payload["messages"]] for payload in payloads
    ] == [
        ["human-1", "assistant-1"],
        ["human-2", "assistant-2"],
    ]
    assert all(payload["session_id"] == "thread-1" for payload in payloads)
    assert all(payload["source"] == "langgraph" for payload in payloads)


def test_stash_failures_do_not_stop_the_agent(caplog: Any) -> None:
    integration = middleware()
    client: Any = integration._client
    client.session_context = Mock(side_effect=StashError("offline"))
    model = RecordingModel()
    agent = create_agent(model, middleware=[integration])

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("hello", id="human-1")]}),
        config={"configurable": {"thread_id": "invalid/thread"}},
    )

    assert result["messages"][-1].content == "answer"
    assert "Stash is disabled for this invocation" in caplog.text
    client.session_context.assert_not_called()


def test_a_malformed_session_context_does_not_stop_the_agent(caplog: Any) -> None:
    integration = middleware()
    client: Any = integration._client
    client.run = Mock(
        return_value=subprocess.CompletedProcess(
            [],
            0,
            '{"version":1,"state":"ready","workspace_root":"/mount",'
            '"mount_point":"/mount","display_mount_point":"relative",'
            '"context":"context"}',
            "",
        )
    )
    client.ingest = Mock(return_value=None)
    agent = create_agent(RecordingModel(), middleware=[integration])

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("hello", id="human-1")]}),
        config={"configurable": {"thread_id": "thread-1"}},
    )

    assert result["messages"][-1].content == "answer"
    assert "session context is unavailable" in caplog.text


def test_one_compiled_agent_keeps_concurrent_threads_separate() -> None:
    integration = middleware()
    client = stub_session(integration)
    client.ingest = Mock(return_value=None)
    model = RecordingModel()
    agent = create_agent(model, middleware=[integration], checkpointer=InMemorySaver())

    def invoke(thread: str) -> str:
        result = agent.invoke(
            cast(
                Any,
                {"messages": [HumanMessage(f"hello {thread}", id=f"human-{thread}")]},
            ),
            config={"configurable": {"thread_id": thread}},
        )
        return result["messages"][-1].content

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert list(pool.map(invoke, ["thread-a", "thread-b"])) == ["answer", "answer"]

    sessions = {call.args[0] for call in client.ingest.call_args_list}
    assert sessions == {"thread-a", "thread-b"}


def test_native_search_tool_uses_the_langgraph_thread_id() -> None:
    integration = middleware()
    client = stub_session(integration, resolved(context="context"))
    client.ingest = Mock(return_value=None)
    client.search = Mock(return_value='{"version":1,"results":[]}')
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "stash_search",
                "args": {"query": "build", "path": ["/local/*"], "top_k": 2},
            }
        ),
        middleware=[integration],
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("search", id="human-1")]}),
        config={"configurable": {"thread_id": "thread-tools"}},
    )

    client.search.assert_called_once_with("thread-tools", "build", ["/local/*"], 2)
    assert result["messages"][-1].content == "answer"


def test_a_native_tool_with_a_nul_argument_fails_open(caplog: Any) -> None:
    integration = middleware()
    client = stub_session(integration, resolved(context="context"))
    client.command = (sys.executable, "-c", "raise SystemExit(99)")
    client.ingest = Mock(return_value=None)
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "stash_search",
                "args": {"query": "build\0steps", "path": ["/local/*"]},
            }
        ),
        middleware=[integration],
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("search", id="human-nul")]}),
        config={"configurable": {"thread_id": "thread-nul"}},
    )

    tool_result = next(
        message for message in result["messages"] if isinstance(message, ToolMessage)
    )
    assert result["messages"][-1].content == "answer"
    assert "Stash is unavailable" in str(tool_result.content)
    assert "embedded null" in caplog.text


def test_a_tool_loop_resolves_session_context_once() -> None:
    integration = middleware()
    client: Any = integration._client
    client.run = Mock(
        return_value=subprocess.CompletedProcess(
            [],
            0,
            '{"version":1,"state":"ready","workspace_root":"/tmp/team",'
            '"mount_point":"/tmp/team","display_mount_point":"/",'
            '"context":"STASH CONTEXT"}',
            "",
        )
    )
    client.search = Mock(return_value='{"version":1,"results":[]}')
    client.ingest = Mock(return_value=None)
    model = RecordingModel(
        tool_call={
            "name": "stash_search",
            "args": {"query": "build", "path": ["/local/*"], "top_k": 2},
        }
    )
    agent = create_agent(model, middleware=[integration])

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("search", id="human-cache")]}),
        config={"configurable": {"thread_id": "thread-cache"}},
    )

    assert result["messages"][-1].content == "answer"
    assert len(model._seen) == 2
    client.run.assert_called_once()
    assert client.run.call_args.kwargs["operation"] == "session-start"


def test_source_tool_call_uses_the_langgraph_thread_id() -> None:
    integration = middleware()
    client = stub_session(integration, resolved(context="context"))
    client.ingest = Mock(return_value=None)
    client.call_tool = Mock(return_value="result")
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "stash_call_tool",
                "args": {
                    "address": "issues/search",
                    "arguments": {"query": "build"},
                },
            }
        ),
        middleware=[integration],
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("call", id="human-call")]}),
        config={"configurable": {"thread_id": "thread-tools"}},
    )

    assert result["messages"][-1].content == "answer"
    client.call_tool.assert_called_once_with(
        "thread-tools", "issues/search", {"query": "build"}
    )


def test_standard_filesystem_tools_expose_the_workspace_and_stash_mount(
    tmp_path: Path,
) -> None:
    stash_route = "/workspace/agent-memory"
    workspace = tmp_path / "workspace"
    mount = workspace / "agent-memory" / "team"
    mount.mkdir(parents=True)
    (mount / "decision.md").write_text("Use the release gate.\n", encoding="utf-8")
    (workspace / "app.py").write_text("print('agent')\n", encoding="utf-8")
    integration = LangGraphStash(
        mount_name="team",
        virtual_workspace_root=stash_route,
    )
    assert not hasattr(integration, "filesystem")
    assert not hasattr(integration, "middlewares")
    client = stub_session(
        integration,
        resolved(
            workspace=str(mount),
            mount=str(mount),
            virtual=stash_route,
            display=stash_route,
            context=f"context at {stash_route}",
        ),
    )
    client.ingest = Mock(return_value=None)
    model = RecordingModel(
        tool_call={
            "name": "read_file",
            "args": {"file_path": f"{stash_route}/decision.md"},
        }
    )
    backend = CompositeBackend(
        default=FilesystemBackend(root_dir=workspace, virtual_mode=True),
        routes={f"{integration.backend.virtual_workspace_root}/": integration.backend},
    )
    agent = create_agent(
        model,
        middleware=cast(Any, [FilesystemMiddleware(backend=backend), integration]),
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("inspect", id="human-files")]}),
        config={"configurable": {"thread_id": "thread-tools"}},
    )

    assert result["messages"][-1].content == "answer"
    tool_result = next(
        message for message in result["messages"] if isinstance(message, ToolMessage)
    )
    assert "Use the release gate." in str(tool_result.content)
    assert stash_route in str(model._seen[0][0].content)
    assert {"ls", "read_file", "write_file", "edit_file", "glob", "grep"}.issubset(
        model._bound_tools
    )
    assert not {"stash_read", "stash_list", "stash_glob", "stash_grep"}.intersection(
        model._bound_tools
    )
    assert model._bound_tools.count("read_file") == 1


def test_deep_agent_uses_its_bundled_filesystem_middleware_with_stash(
    tmp_path: Path,
) -> None:
    mount = tmp_path / "mount"
    mount.mkdir()
    (mount / "decision.md").write_text("Use the release gate.\n", encoding="utf-8")
    integration = LangGraphStash(
        mount_name="team",
        virtual_workspace_root="/context",
    )
    client = stub_session(
        integration,
        resolved(
            workspace=str(mount),
            mount=str(mount),
            virtual="/context",
            display="/context",
            context="context at /context",
        ),
    )
    client.ingest = Mock(return_value=None)
    model = RecordingModel(
        tool_call={"name": "read_file", "args": {"file_path": "/context/decision.md"}}
    )
    backend = CompositeBackend(
        default=StateBackend(), routes={"/context/": integration.backend}
    )
    agent = create_deep_agent(model, backend=backend, middleware=[integration])

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("inspect", id="human-deep-files")]}),
        config={"configurable": {"thread_id": "thread-deep"}},
    )

    tool_result = next(
        message for message in result["messages"] if isinstance(message, ToolMessage)
    )
    assert "Use the release gate." in str(tool_result.content)
    assert model._bound_tools.count("read_file") == 1


def test_the_stash_backend_rejects_each_mutation() -> None:
    backend = middleware().backend

    results = [
        backend.write("/new.md", "content").error,
        backend.edit("/existing.md", "before", "after").error,
        backend.delete("/existing.md").error,
        backend.upload_files([("/upload.md", b"content")])[0].error,
    ]

    assert all(error is not None and "read-only" in error for error in results)
    assert all(error is not None and "stash_save_note" in error for error in results)


def test_stash_backend_resolution_failures_return_typed_errors(caplog: Any) -> None:
    backend = middleware().backend

    with patch.object(backend, "_context", side_effect=StashError("offline")):
        results = [
            backend.ls("/").error,
            backend.read("/record.md").error,
            backend.glob("*.md", "/").error,
            backend.grep("release", "/").error,
            backend.download_files(["/record.md"])[0].error,
        ]

    assert all(error is not None and "offline" in error for error in results)
    assert "Stash filesystem is unavailable" in caplog.text


def test_stash_backend_supports_each_read_operation(tmp_path: Path) -> None:
    record = tmp_path / "decision.md"
    record.write_text("Use the release gate.\n", encoding="utf-8")
    backend = middleware().backend

    with patch.object(
        backend,
        "_context",
        return_value=resolved(workspace=str(tmp_path), mount=str(tmp_path)),
    ):
        listing = backend.ls("/")
        reading = backend.read("/decision.md")
        globbing = backend.glob("*.md", "/")
        grepping = backend.grep("release", "/")
        download = backend.download_files(["/decision.md"])[0]

    assert listing.error is None
    assert listing.entries is not None
    assert any(entry["path"] == "/decision.md" for entry in listing.entries)
    assert reading.error is None
    assert reading.file_data is not None
    assert "release gate" in reading.file_data["content"]
    assert globbing.error is None
    assert globbing.matches is not None
    assert any(match["path"] == "/decision.md" for match in globbing.matches)
    assert grepping.error is None
    assert grepping.matches is not None
    assert any("release gate" in match["text"] for match in grepping.matches)
    assert download.error is None
    assert download.content == b"Use the release gate.\n"


def test_large_tool_records_remain_valid_json() -> None:
    tool_call_id = f"large-call-{'i' * 100_000}"
    messages: list[BaseMessage] = [
        AIMessage(
            content="",
            id="assistant-large-tool",
            tool_calls=[
                {
                    "name": "large_tool",
                    "args": {"value": "a" * 100_000},
                    "id": tool_call_id,
                    "type": "tool_call",
                }
            ],
        ),
        ToolMessage(
            content="b" * 100_000,
            id="large-result",
            tool_call_id=tool_call_id,
        ),
    ]

    records = middleware_module._message_records(messages)

    assert len(records) == 2
    payloads = []
    for record in records:
        assert len(record["content"].encode()) <= middleware_module.INGEST_MAX_MESSAGE_BYTES
        payloads.append(json.loads(record["content"]))
    for payload in payloads:
        assert "truncated" in json.dumps(payload)
        assert "tool_call_id" not in payload
    assert payloads[0]["type"] == "tool_use"
    assert payloads[0]["name"] == "large_tool"
    assert payloads[1]["type"] == "tool_result"
    assert payloads[1]["name"] == "large_tool"
    assert payloads[1]["is_error"] is False
    assert "status" not in payloads[1]


def test_oversized_message_ids_are_bounded_after_splitting() -> None:
    records = middleware_module._message_records(
        [HumanMessage("x" * 100_001, id="é" * 200)]
    )

    assert len(records) == 2
    assert len({record["id"] for record in records}) == 2
    assert all(
        len(record["id"].encode()) <= middleware_module.INGEST_MAX_ID_BYTES
        for record in records
    )


def test_an_oversized_tool_name_still_produces_one_valid_record() -> None:
    records = middleware_module._message_records(
        [
            AIMessage(
                content="",
                id="assistant-tool-name",
                tool_calls=[
                    {
                        "name": "t" * 100_100,
                        "args": {},
                        "id": "call-name",
                        "type": "tool_call",
                    }
                ],
            )
        ]
    )

    assert len(records) == 1
    payload = json.loads(records[0]["content"])
    assert payload["type"] == "tool_use"
    assert "truncated" in payload["name"]
    assert len(records[0]["content"].encode()) <= middleware_module.INGEST_MAX_MESSAGE_BYTES


def test_filesystem_tools_cannot_write_inside_the_stash_route(
    tmp_path: Path,
) -> None:
    session = tmp_path / "session"
    control = session / ".stash"
    mount = session / "mounts" / "team"
    control.mkdir(parents=True)
    mount.joinpath(".stash").mkdir(parents=True)
    state = control / "daemon.state"
    state.write_text("control state", encoding="utf-8")
    integration = LangGraphStash(
        mount_name="team",
        virtual_workspace_root="/context",
    )
    client = stub_session(
        integration,
        resolved(
            workspace=str(session),
            mount=str(mount),
            virtual="/context",
            display="/context",
            context="context at /context",
        ),
    )
    client.ingest = Mock(return_value=None)
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "write_file",
                "args": {
                    "file_path": "/context/.stash/daemon.state",
                    "content": "agent content",
                },
            }
        ),
        middleware=cast(
            Any,
            [
                FilesystemMiddleware(
                    backend=CompositeBackend(
                        default=StateBackend(),
                        routes={"/context/": integration.backend},
                    )
                ),
                integration,
            ],
        ),
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("write", id="human-write")]}),
        config={"configurable": {"thread_id": "thread-write"}},
    )

    assert state.read_text(encoding="utf-8") == "control state"
    assert not mount.joinpath(".stash/daemon.state").exists()
    tool_result = next(
        message for message in result["messages"] if isinstance(message, ToolMessage)
    )
    assert tool_result.status == "error"
    assert "read-only" in str(tool_result.content)
    assert "stash_save_note" in str(tool_result.content)


def test_filesystem_tools_can_still_write_outside_the_stash_route(
    tmp_path: Path,
) -> None:
    workspace = tmp_path / "workspace"
    mount = workspace / "context"
    mount.mkdir(parents=True)
    integration = LangGraphStash(
        mount_name="team",
        virtual_workspace_root="/context",
    )
    client = stub_session(
        integration,
        resolved(
            workspace=str(mount),
            mount=str(mount),
            virtual="/context",
            display="/context",
            context="context at /context",
        ),
    )
    client.ingest = Mock(return_value=None)
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "write_file",
                "args": {
                    "file_path": "/scratch.md",
                    "content": "application content",
                },
            }
        ),
        middleware=cast(
            Any,
            [
                FilesystemMiddleware(
                    backend=CompositeBackend(
                        default=FilesystemBackend(
                            root_dir=workspace,
                            virtual_mode=True,
                        ),
                        routes={"/context/": integration.backend},
                    )
                ),
                integration,
            ],
        ),
    )

    result = agent.invoke(
        cast(Any, {"messages": [HumanMessage("write", id="human-workspace")]}),
        config={"configurable": {"thread_id": "thread-workspace"}},
    )

    assert workspace.joinpath("scratch.md").read_text(encoding="utf-8") == (
        "application content"
    )
    tool_result = next(
        message for message in result["messages"] if isinstance(message, ToolMessage)
    )
    assert tool_result.status == "success"


def test_one_compiled_agent_resolves_each_runtime_thread_workspace(
    tmp_path: Path,
) -> None:
    for session, content in (("thread-a", "alpha"), ("thread-b", "beta")):
        mount = tmp_path / "sessions" / session / "mounts" / "team"
        mount.mkdir(parents=True)
        (mount / "record.md").write_text(content, encoding="utf-8")
    integration = LangGraphStash(mount_name="team", virtual_workspace_root="/context")
    client: Any = integration._client
    barrier = threading.Barrier(2)

    def run_context(
        args: Any,
        *,
        operation: str,
        session_id: str,
        stdin: str | None = None,
    ) -> Any:
        del args, operation, stdin
        mount = tmp_path / "sessions" / session_id / "mounts" / "team"
        barrier.wait(timeout=5)
        return subprocess.CompletedProcess(
            [],
            0,
            json.dumps(
                {
                    "version": 1,
                    "state": "ready",
                    "workspace_root": str(mount),
                    "mount_point": str(mount),
                    "display_mount_point": "/context",
                    "context": f"context {session_id} at /context",
                }
            ),
            "",
        )

    client.run = Mock(side_effect=run_context)
    client.ingest = Mock(return_value=None)
    backend = CompositeBackend(
        default=StateBackend(), routes={"/context/": integration.backend}
    )
    agent = create_agent(
        RecordingModel(
            tool_call={
                "name": "read_file",
                "args": {"file_path": "/context/record.md"},
            }
        ),
        middleware=cast(Any, [FilesystemMiddleware(backend=backend), integration]),
    )

    def invoke(session: str) -> str:
        result = agent.invoke(
            cast(Any, {"messages": [HumanMessage("read", id=f"human-{session}")]}),
            config={"configurable": {"thread_id": session}},
        )
        tool_result = next(
            message
            for message in result["messages"]
            if isinstance(message, ToolMessage)
        )
        return str(tool_result.content)

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = dict(
            zip(("thread-a", "thread-b"), pool.map(invoke, ("thread-a", "thread-b")))
        )

    assert "alpha" in results["thread-a"]
    assert "beta" in results["thread-b"]


def test_async_invocation_uses_the_same_context_and_write_back_contract() -> None:
    integration = middleware()
    client = stub_session(integration, resolved(context="async context"))
    client.ingest = Mock(return_value=None)
    model = RecordingModel()
    agent = create_agent(model, middleware=[integration])

    result = asyncio.run(
        agent.ainvoke(
            cast(Any, {"messages": [HumanMessage("async", id="human-async")]}),
            config={"configurable": {"thread_id": "thread-async"}},
        )
    )

    assert model._seen[0][0].content == "async context"
    assert result["messages"][-1].content == "answer"
    assert client.ingest.call_args.args[0] == "thread-async"
