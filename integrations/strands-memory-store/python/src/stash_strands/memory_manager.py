"""Strands memory manager for a Stash mount that the agent reads as files."""

from __future__ import annotations

import os
from typing import TYPE_CHECKING, cast

from mcp import stdio_client
from strands.hooks import BeforeInvocationEvent
from strands.memory import MemoryManager
from strands.tools.mcp import MCPClient, MCPTransport
from typing_extensions import Unpack

from .memory_store import StashMemoryStore
from .types import StashConfig

if TYPE_CHECKING:
    from strands import Agent
    from strands.types.content import SystemContentBlock


# `MemoryManager` takes each of these from its caller. A Stash mount has one
# correct value for each, and the other value breaks the agent, so this manager
# sets them and refuses them. The text says what this manager does instead.
_MANAGER_KEYS = {
    "stores": "this manager holds the one store that it builds from config_path",
    "injection": "the agent asks for a search, so the manager pastes none into each turn",
    "add_tool_config": "the store writes whole turns through add_messages, and has no add",
    "search_tool_config": "the agent searches with the `search` tool of `stash mcp`, or with "
    "`stash search` in a shell, so the manager registers no search tool",
}

class StrandsStash(MemoryManager):
    """The memory of a Strands agent that reads a Stash mount.

    It builds one `StashMemoryStore` from the same parameters, and takes the
    two choices that the store needs: the mount's session context in the
    agent's system prompt, and no search on each turn.

    The agent reaches the mount in one of two ways:

    - By default, with the tools of `stash mcp`: `search`, `status`, and
      the tools of each source of the mount. When the mount has `[extraction]`,
      `stash mcp` also gives it `save_note`. A hit names a file of the mount,
      and the agent opens it with a file tool or a shell that the application
      gives it. So this process must be able to read the mount point, and the
      manager checks that when the agent starts.
    - With `mcp=False`, with `ls`, `cat`, `grep`, and `stash search` in a
      shell, which the application must give the agent. The manager registers
      no tool.

    ```python
    agent = Agent(
        model=model,
        system_prompt=SYSTEM_PROMPT,
        memory_manager=StrandsStash(
            config_path="/abs/path/stash.toml",
            session_id="session-123",
            mount_name="agentcore-example",
        ),
    )
    ```
    """

    def __init__(self, **config: Unpack[StashConfig]) -> None:
        """Build the store of one mount, with no search on each turn."""
        for key, reason in _MANAGER_KEYS.items():
            if key in config:
                raise ValueError(
                    f"StrandsStash: {key} is not an option, because {reason}. Remove it. "
                    f"A MemoryManager applies injection to every store that it holds, "
                    f"and a Stash mount needs it off, so this manager holds one store "
                    f"and sets it itself."
                )
        store = StashMemoryStore(**config)
        super().__init__(
            stores=[store],
            injection=False,
            search_tool_config=False,
        )
        self._store = store
        self._session_id = config["session_id"]

    @property
    def store(self) -> StashMemoryStore:
        """Return the store that this manager built."""
        return self._store

    async def init_agent(self, agent: Agent) -> None:
        """Put the session context of the mount in the agent's system prompt.

        Getting that text is what proves the mount, so a mount that does not
        serve raises and the prompt keeps the text that the application wrote.
        Strands runs this inside `Agent(...)`, so the construction fails. The
        alternative is worse: an agent whose system prompt sends it to files
        that are not there.
        """
        # The store has no `initialize`, so the one call below is what proves the
        # mount. The base call registers the manager, and asks the store nothing.
        await super().init_agent(agent)
        context = await self._store.session_context()
        if self._store.mcp:
            await self._store.check_readable()
        # Each child process that the app starts for the agent, such as its
        # shell, gets the session of its notes, as a child of a harness does.
        # shortcut: the process has one session, that of the newest agent; an
        # app that serves two sessions at once in one process needs a session
        # for each shell.
        os.environ["STRANDS_SESSION_ID"] = self._session_id
        agent.system_prompt = _with_session_context(agent.system_prompt_content, context)
        if self._store.mcp:
            server = self._store.mcp_server()
            # As for `Agent(tools=[client])`: the agent's tool registry starts the
            # client, and `agent.cleanup()` stops it.
            # `MCPTransport` names the streams of `mcp` 1.x, and Strands takes the
            # streams of 2.x too.
            agent.tool_registry.process_tools(
                [MCPClient(lambda: cast(MCPTransport, stdio_client(server)))]
            )
        agent.add_hook(self._ask_for_a_note, BeforeInvocationEvent)

    def _ask_for_a_note(self, event: BeforeInvocationEvent) -> None:
        """Give a due note request to the agent, at the end of its new prompt.

        The store gets the request with a write-back, after an earlier
        invocation, so the agent reads it with its next prompt. An invocation
        with no new prompt of the user keeps the request for the next one: in
        a message of the agent, the model reads the request as its own words.
        """
        if not event.messages:
            return
        *earlier, last = event.messages
        content = last.get("content")
        if last.get("role") != "user" or not isinstance(content, list):
            return
        request = self._store.take_note_request()
        if request is None:
            return
        event.messages = [*earlier, {**last, "content": [*content, {"text": request}]}]


def _with_session_context(
    blocks: list[SystemContentBlock] | None, context: str
) -> list[SystemContentBlock]:
    """Return the system prompt with the session context in its cached part.

    It adds a block, not a string. `Agent.system_prompt` gives back only the
    text of the prompt, so a round trip through it would drop a cache point that
    the application set. The two leading newlines keep the context apart from
    the prompt, because a model provider can put the blocks next to each other
    with no separator.

    A cache point ends a cached prefix, so the context goes before the last one
    and not after it. The context is the same for the life of the agent, which
    makes it the best part of the prompt to cache; after the last cache point,
    the model would read it again on each turn.
    """
    added: SystemContentBlock = {"text": f"\n\n{context}"}
    prompt = list(blocks or [])
    for index in range(len(prompt) - 1, -1, -1):
        if "cachePoint" in prompt[index]:
            prompt.insert(index, added)
            return prompt
    return [*prompt, added]
