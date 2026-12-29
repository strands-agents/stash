"""LangGraph middleware that gives an agent a Stash mount."""

from __future__ import annotations

import asyncio
import hashlib
import json
import logging
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Any

from langchain.agents.middleware import (
    AgentMiddleware,
    AgentState,
    ModelRequest,
    ModelResponse,
)
from langchain_core.messages import (
    AIMessage,
    BaseMessage,
    HumanMessage,
    SystemMessage,
    ToolMessage,
    message_to_dict,
)
from langchain_core.tools import BaseTool, tool
from langgraph.config import get_config
from langgraph.prebuilt import ToolRuntime
from typing_extensions import NotRequired, Unpack

from .backend import StashWorkspaceBackend
from .client import StashClient, StashError
from .types import StashConfig

logger = logging.getLogger(__name__)

INGEST_VERSION = 1
INGEST_MAX_MESSAGES = 100
INGEST_MAX_MESSAGE_BYTES = 100_000
INGEST_MAX_BATCH_BYTES = 1024 * 1024
INGEST_MAX_ID_BYTES = 256
INGEST_MAX_TOOL_NAME_BYTES = 1024
_TRUNCATION_MARKER = "…[truncated]"


class LangGraphStashState(AgentState[Any]):
    """Agent state used to carry a note request between graph invocations."""

    stash_note_request: NotRequired[str | None]


class LangGraphStash(AgentMiddleware[LangGraphStashState, Any]):
    """Give a LangGraph agent Stash context, tools, and trajectory write-back."""

    state_schema = LangGraphStashState
    tools: Sequence[BaseTool]

    def __init__(self, **config: Unpack[StashConfig]) -> None:
        self._client = StashClient(
            mount_name=config["mount_name"],
            virtual_workspace_root=config.get("virtual_workspace_root", "/"),
            command=config.get("command", "stash"),
            timeout_seconds=config.get("timeout_seconds", 15.0),
        )
        self.backend = StashWorkspaceBackend(self._client)
        self.tools = self._build_tools()

    def wrap_model_call(
        self,
        request: ModelRequest[Any],
        handler: Callable[[ModelRequest[Any]], ModelResponse[Any]],
    ) -> ModelResponse[Any]:
        session_id = self._session_id(get_config())
        additions = self._model_context(session_id, request.state)
        return handler(
            request.override(
                system_message=_with_system_text(request.system_message, additions)
            )
        )

    async def awrap_model_call(
        self,
        request: ModelRequest[Any],
        handler: Callable[[ModelRequest[Any]], Awaitable[ModelResponse[Any]]],
    ) -> ModelResponse[Any]:
        session_id = self._session_id(get_config())
        additions = await asyncio.to_thread(
            self._model_context, session_id, request.state
        )
        return await handler(
            request.override(
                system_message=_with_system_text(request.system_message, additions)
            )
        )

    def after_agent(
        self, state: LangGraphStashState, runtime: Any
    ) -> dict[str, Any] | None:
        del runtime
        session_id = self._session_id(get_config())
        return {
            "stash_note_request": self._ingest(session_id, state.get("messages", []))
        }

    async def aafter_agent(
        self, state: LangGraphStashState, runtime: Any
    ) -> dict[str, Any] | None:
        del runtime
        session_id = self._session_id(get_config())
        request = await asyncio.to_thread(
            self._ingest, session_id, state.get("messages", [])
        )
        return {"stash_note_request": request}

    def _model_context(
        self, session_id: str | None, state: Mapping[str, Any]
    ) -> list[str]:
        additions: list[str] = []
        if session_id is not None:
            try:
                additions.append(self._client.cached_session(session_id).context)
            except StashError as error:
                logger.warning("Stash session context is unavailable: %s", error)
        note_request = state.get("stash_note_request")
        if isinstance(note_request, str) and note_request:
            additions.append(note_request)
        return additions

    def _ingest(
        self, session_id: str | None, messages: Sequence[BaseMessage]
    ) -> str | None:
        if session_id is None:
            return None
        turn = _current_turn(messages)
        if not turn:
            return None
        try:
            records = _message_records(turn)
            if not records:
                return None
            requests: list[str] = []
            for payload in _ingest_payloads(session_id, records):
                request = self._client.ingest(session_id, payload)
                if request:
                    requests.append(request)
            return requests[-1] if requests else None
        except (StashError, ValueError) as error:
            logger.warning("Stash trajectory write-back failed: %s", error)
            return None

    def _session_id(self, config: Mapping[str, Any]) -> str | None:
        configurable = config.get("configurable")
        value = (
            configurable.get("thread_id") if isinstance(configurable, Mapping) else None
        )
        try:
            return self._client.validate_session_id(value)
        except StashError as error:
            logger.warning("Stash is disabled for this invocation: %s", error)
            return None

    def _build_tools(self) -> list[BaseTool]:
        client = self._client

        @tool("stash_search")
        def search(
            query: str,
            path: list[str],
            runtime: ToolRuntime,
            top_k: int = 10,
        ) -> str:
            """Search Stash sources. Use paths from the mount's _sources pages."""
            return _tool_result(
                runtime,
                client,
                lambda session: client.search(session, query, path, top_k),
            )

        @tool("stash_status")
        def status(runtime: ToolRuntime) -> str:
            """Show the state and source health of the Stash mount."""
            return _tool_result(runtime, client, client.status)

        @tool("stash_list_tools")
        def list_tools(runtime: ToolRuntime, source: str | None = None) -> str:
            """List tools exposed by Stash sources, optionally for one source."""
            return _tool_result(
                runtime,
                client,
                lambda session: client.list_tools(session, source),
            )

        @tool("stash_call_tool")
        def call_tool(
            address: str,
            arguments: dict[str, Any],
            runtime: ToolRuntime,
        ) -> str:
            """Call a Stash source tool by its SOURCE/TOOL address."""
            return _tool_result(
                runtime,
                client,
                lambda session: client.call_tool(session, address, arguments),
            )

        @tool("stash_save_note")
        def save_note(topic: str, body: str, runtime: ToolRuntime) -> str:
            """Save durable session knowledge as a Stash note."""
            return _tool_result(
                runtime,
                client,
                lambda session: client.save_note(session, topic, body),
            )

        return [
            search,
            status,
            list_tools,
            call_tool,
            save_note,
        ]


def _tool_result(
    runtime: ToolRuntime,
    client: StashClient,
    operation: Callable[[str], str],
) -> str:
    configurable = runtime.config.get("configurable")
    value = configurable.get("thread_id") if isinstance(configurable, Mapping) else None
    try:
        return operation(client.validate_session_id(value))
    except (StashError, OSError) as error:
        logger.warning("Stash tool failed: %s", error)
        return f"Stash is unavailable: {error}"


def _with_system_text(
    message: SystemMessage | None, additions: Sequence[str]
) -> SystemMessage | None:
    text = "\n\n".join(addition for addition in additions if addition)
    if not text:
        return message
    if message is None:
        return SystemMessage(content=text)
    if isinstance(message.content, str):
        content: str | list[str | dict[str, Any]] = f"{message.content}\n\n{text}"
    else:
        content = [*message.content, {"type": "text", "text": text}]
    return message.model_copy(update={"content": content})


def _current_turn(messages: Sequence[BaseMessage]) -> list[BaseMessage]:
    for index in range(len(messages) - 1, -1, -1):
        if isinstance(messages[index], HumanMessage):
            return list(messages[index:])
    return []


def _message_records(messages: Sequence[BaseMessage]) -> list[dict[str, str]]:
    records: list[dict[str, str]] = []
    tool_names: dict[str, str] = {}
    for message in messages:
        identifier = _bounded_id(message.id or _message_hash(message))
        text = _message_text(message)
        if isinstance(message, HumanMessage):
            if text:
                records.append({"id": identifier, "role": "USER", "content": text})
        elif isinstance(message, AIMessage):
            if text:
                records.append({"id": identifier, "role": "ASSISTANT", "content": text})
            for index, call in enumerate(message.tool_calls):
                raw_name = call.get("name")
                name = raw_name if isinstance(raw_name, str) and raw_name else None
                call_id = call.get("id")
                if name is not None and isinstance(call_id, str) and call_id:
                    tool_names[call_id] = name
                records.append(
                    {
                        "id": _bounded_id(identifier, f".tool.{index}"),
                        "role": "TOOL",
                        "content": _tool_record_json(
                            {
                                "type": "tool_use",
                                "name": name,
                                "input": call.get("args"),
                            },
                            "input",
                        ),
                    }
                )
        elif isinstance(message, ToolMessage):
            records.append(
                {
                    "id": identifier,
                    "role": "TOOL",
                    "content": _tool_record_json(
                        {
                            "type": "tool_result",
                            "name": tool_names.get(message.tool_call_id),
                            "is_error": message.status == "error",
                            "output": message.content,
                        },
                        "output",
                    ),
                }
            )
        elif text:
            records.append({"id": identifier, "role": "OTHER", "content": text})
    return _split_records(records)


def _tool_record_json(payload: dict[str, Any], large_field: str) -> str:
    payload = dict(payload)
    name = payload.get("name")
    if isinstance(name, str):
        payload["name"] = _truncate_utf8(name, INGEST_MAX_TOOL_NAME_BYTES)
    body = json.dumps(
        payload,
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
        default=str,
    )
    if len(body.encode()) <= INGEST_MAX_MESSAGE_BYTES:
        return body

    value = payload[large_field]
    full = (
        value
        if isinstance(value, str)
        else json.dumps(value, ensure_ascii=False, separators=(",", ":"), default=str)
    )
    keep = len(full)
    while True:
        body = json.dumps(
            {**payload, large_field: f"{full[:keep]}{_TRUNCATION_MARKER}"},
            ensure_ascii=False,
            separators=(",", ":"),
            sort_keys=True,
            default=str,
        )
        over = len(body.encode()) - INGEST_MAX_MESSAGE_BYTES
        if over <= 0:
            return body
        if keep == 0:
            raise ValueError(
                "LangGraphStash: canonical tool record exceeds the ingest limit."
            )
        keep = max(0, keep - over)


def _truncate_utf8(value: str, limit: int) -> str:
    encoded = value.encode()
    if len(encoded) <= limit:
        return value
    marker = _TRUNCATION_MARKER.encode()
    end = max(0, limit - len(marker))
    while end > 0 and encoded[end] & 0xC0 == 0x80:
        end -= 1
    return encoded[:end].decode() + _TRUNCATION_MARKER


def _message_text(message: BaseMessage) -> str:
    if isinstance(message.content, str):
        return message.content
    parts: list[str] = []
    for block in message.content:
        if isinstance(block, str):
            parts.append(block)
        elif isinstance(block, Mapping):
            text = block.get("text")
            if isinstance(text, str):
                parts.append(text)
    return "\n".join(parts)


def _message_hash(message: BaseMessage) -> str:
    serialized = json.dumps(
        message_to_dict(message),
        ensure_ascii=False,
        separators=(",", ":"),
        sort_keys=True,
        default=str,
    )
    return "msg-" + hashlib.sha256(serialized.encode()).hexdigest()[:24]


def _bounded_id(value: str, suffix: str = "") -> str:
    candidate = f"{value}{suffix}"
    if len(candidate.encode()) <= INGEST_MAX_ID_BYTES:
        return candidate
    return "msg-" + hashlib.sha256(candidate.encode()).hexdigest()


def _split_records(records: Sequence[dict[str, str]]) -> list[dict[str, str]]:
    split: list[dict[str, str]] = []
    for record in records:
        content = record["content"].encode()
        if record["role"] == "TOOL" and len(content) > INGEST_MAX_MESSAGE_BYTES:
            raise ValueError(
                "LangGraphStash: canonical tool record exceeds the ingest limit."
            )
        offset = 0
        index = 1
        while offset < len(content):
            end = min(offset + INGEST_MAX_MESSAGE_BYTES, len(content))
            while end < len(content) and end > offset and content[end] & 0xC0 == 0x80:
                end -= 1
            if end == offset:
                raise ValueError(
                    "LangGraphStash: could not split UTF-8 message content."
                )
            chunk = content[offset:end].decode()
            split.append(
                {
                    **record,
                    "id": (
                        record["id"]
                        if len(content) <= INGEST_MAX_MESSAGE_BYTES
                        else _bounded_id(record["id"], f".{index}")
                    ),
                    "content": chunk,
                }
            )
            offset = end
            index += 1
    return split


def _ingest_payloads(
    session_id: str, records: Sequence[dict[str, str]]
) -> list[dict[str, Any]]:
    batches: list[list[dict[str, str]]] = []
    current: list[dict[str, str]] = []
    size = 0
    for record in records:
        record_size = len(record["content"].encode())
        if current and (
            len(current) >= INGEST_MAX_MESSAGES
            or size + record_size > INGEST_MAX_BATCH_BYTES
        ):
            batches.append(current)
            current = []
            size = 0
        current.append(record)
        size += record_size
    if current:
        batches.append(current)

    digest = hashlib.sha256(
        "\x1f".join(record["id"] for record in records).encode()
    ).hexdigest()[:24]
    return [
        {
            "version": INGEST_VERSION,
            "session_id": session_id,
            "batch_id": f"langgraph-{digest}-{index}",
            "source": "langgraph",
            "messages": batch,
        }
        for index, batch in enumerate(batches, start=1)
    ]
