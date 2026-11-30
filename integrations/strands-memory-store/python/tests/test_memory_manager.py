from __future__ import annotations

import ast
import json
import os
import subprocess
import sys
import tempfile
import unittest
from collections.abc import AsyncGenerator
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

from strands import Agent
from strands.hooks import BeforeInvocationEvent
from strands.memory import MemoryManager, MemoryStore
from strands.models.model import Model
from strands.tools import ToolProvider
from strands import tool

from stash_strands import StrandsStash, StashError
from stash_strands import memory_manager
from stash_strands.memory_store import StashMemoryStore


CONTEXT = "<!-- BEGIN strands-stash -->\nsteering\n<!-- END strands-stash -->"
REQUEST = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it now."


class _FakeModel(Model):
    """A model that refuses to stream. No test here reaches a turn."""

    def update_config(self, **model_config: Any) -> None:
        return None

    def get_config(self) -> Any:
        return {}

    async def structured_output(
        self, output_model: Any, prompt: Any, system_prompt: Any = None, **kwargs: Any
    ) -> AsyncGenerator[dict[str, Any], None]:
        raise AssertionError("no test calls the model")
        yield {}

    async def stream(
        self, messages: Any, tool_specs: Any = None, system_prompt: Any = None, **kwargs: Any
    ) -> AsyncGenerator[Any, None]:
        raise AssertionError("no test calls the model")
        yield {}


class _AnswerModel(_FakeModel):
    """A model that answers each prompt, and keeps the content of each prompt."""

    def __init__(self) -> None:
        self.prompts: list[Any] = []

    async def stream(
        self, messages: Any, tool_specs: Any = None, system_prompt: Any = None, **kwargs: Any
    ) -> AsyncGenerator[Any, None]:
        self.prompts.append(messages[-1]["content"])
        for event in (
            {"messageStart": {"role": "assistant"}},
            {"contentBlockDelta": {"delta": {"text": "Done."}}},
            {"contentBlockStop": {}},
            {"messageStop": {"stopReason": "end_turn"}},
        ):
            yield event


class StashMemoryManagerTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        # An agent sets the session of its notes in the environment of the
        # process, so each test gives back the environment that it found.
        self.enterContext(patch.dict(os.environ))

    def test_source_parses_as_python_311(self) -> None:
        source = (
            Path(__file__).parents[1] / "src" / "stash_strands" / "memory_manager.py"
        ).read_text(encoding="utf-8")

        ast.parse(source, feature_version=(3, 11))

    def test_the_manager_builds_the_store_from_the_same_parameters(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
                mcp=False,
            )

            self.assertIsInstance(manager.store, StashMemoryStore)
            self.assertTrue(manager.store.writable)
            self.assertEqual(
                list(manager.tools),
                [],
                "with mcp=False, the agent reads the mount with a shell",
            )

    def test_the_agent_gives_each_child_process_of_the_app_its_session(self) -> None:
        # A shell that the app gives the agent runs `stash note save`, which
        # takes the session from `STRANDS_SESSION_ID`.
        os.environ["STRANDS_SESSION_ID"] = "another-app"
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )
            built = os.environ["STRANDS_SESSION_ID"]
            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                agent = Agent(model=_FakeModel(), memory_manager=manager, callback_handler=None)
            child = subprocess.run(
                [sys.executable, "-c", "import os; print(os.environ['STRANDS_SESSION_ID'])"],
                capture_output=True,
                text=True,
                check=True,
            )

        self.assertIsNotNone(agent)
        self.assertEqual(built, "another-app", "a manager that no agent uses changes nothing")
        self.assertEqual(child.stdout.strip(), "session-1")

    def test_the_manager_refuses_each_choice_that_it_makes(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory))

            for key, value in (
                ("stores", []),
                ("injection", True),
                ("add_tool_config", True),
                ("search_tool_config", {"name": "memory"}),
            ):
                with self.subTest(key=key):
                    with self.assertRaisesRegex(ValueError, f"StrandsStash: {key} is not an option"):
                        StrandsStash(
                            config_path=config,
                            session_id="session-1",
                            mount_name="mount",
                            **{key: value},  # type: ignore[arg-type]
                        )

    async def test_constructing_the_agent_puts_the_session_context_in_the_prompt(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)) as run:
                agent = Agent(
                    model=_FakeModel(), system_prompt="Be useful.", memory_manager=manager
                )

            blocks: Any = agent.system_prompt_content
            self.assertEqual(blocks[0], {"text": "Be useful."})
            self.assertTrue(blocks[1]["text"].startswith(f"\n\n{CONTEXT}"))
            self.assertEqual(len(blocks), 2)
            self.assertEqual(
                run.call_count, 1, "one call both proves the mount and gives the text"
            )
            self.assertEqual(
                run.call_args.args[0][:7],
                ["hook", "--name", "mount", "--event", "session-start", "--source", "strands"],
            )

    async def test_the_session_context_goes_inside_the_cached_prefix(self) -> None:
        # The text goes in as a block, not as a string. `Agent.system_prompt`
        # gives back only text, so a round trip through it would lose a cache
        # point that the application set.
        #
        # It goes before the last cache point. A cache point ends a cached
        # prefix, so the context would otherwise be read again on each turn.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )
            prompt: Any = [{"text": "Be useful."}, {"cachePoint": {"type": "default"}}]

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                agent = Agent(model=_FakeModel(), system_prompt=prompt, memory_manager=manager)

            blocks: Any = agent.system_prompt_content
            self.assertEqual(blocks[0], {"text": "Be useful."})
            self.assertTrue(blocks[1]["text"].startswith(f"\n\n{CONTEXT}"))
            self.assertEqual(blocks[2], {"cachePoint": {"type": "default"}})
            self.assertEqual(len(blocks), 3)

    async def test_the_context_joins_the_last_of_several_cached_prefixes(self) -> None:
        # Only the last segment of the prompt changes, so each earlier cache
        # point keeps the prefix that it already had.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )
            prompt: Any = [
                {"text": "Be useful."},
                {"cachePoint": {"type": "default"}},
                {"text": "A long policy."},
                {"cachePoint": {"type": "default"}},
            ]

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                agent = Agent(model=_FakeModel(), system_prompt=prompt, memory_manager=manager)

            blocks: Any = agent.system_prompt_content
            self.assertEqual(blocks[0], {"text": "Be useful."})
            self.assertEqual(blocks[1], {"cachePoint": {"type": "default"}})
            self.assertEqual(blocks[2], {"text": "A long policy."})
            self.assertTrue(blocks[3]["text"].startswith(f"\n\n{CONTEXT}"))
            self.assertEqual(blocks[4], {"cachePoint": {"type": "default"}})
            self.assertEqual(len(blocks), 5)

    async def test_an_agent_with_no_system_prompt_gets_the_session_context(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                agent = Agent(model=_FakeModel(), memory_manager=manager)

            blocks: Any = agent.system_prompt_content
            self.assertEqual(blocks, [{"text": f"\n\n{CONTEXT}"}], "the prompt is the context alone")

    async def test_a_mount_that_is_not_ready_fails_the_agent_construction(self) -> None:
        # The agent must not start with a system prompt that sends it to files
        # that are not there.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )
            silent = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")

            with patch.object(manager.store, "_run_cli", return_value=silent):
                with self.assertRaisesRegex(StashError, "printed no session context"):
                    Agent(
                        model=_FakeModel(), system_prompt="Be useful.", memory_manager=manager
                    )

    async def test_with_mcp_off_the_agent_gets_no_tool_of_the_mount(self) -> None:
        # The session context sends the agent to `ls`, `cat`, `grep`, and
        # `stash search`, in the shell that the application gives it.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                agent = Agent(model=_FakeModel(), memory_manager=manager)

            self.assertEqual(list(agent.tool_names), [])

    async def test_by_default_the_agent_gets_the_tools_of_stash_mcp_and_one_search_tool(self) -> None:
        # The steering names the `search` tool of `stash mcp`, so the manager
        # registers no search tool of its own.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
            )

            started: list[Any] = []
            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)) as run:
                with patch.object(memory_manager, "MCPClient", _FakeStashMcp):
                    with patch.object(memory_manager, "stdio_client", started.append):
                        agent = Agent(model=_FakeModel(), memory_manager=manager)

            self.assertEqual(
                [(server.command, server.args) for server in started], [("stash", ["mcp", "mount"])]
            )
            self.assertEqual(sorted(agent.tool_names), ["issues__search_issues", "search"])
            self.assertNotIn("--no-mcp", run.call_args.args[0])

    async def test_by_default_a_mount_point_that_this_process_cannot_read_fails_the_agent(self) -> None:
        # A hit names a file of the mount, and a file tool of the application
        # opens it in this process. A folder with mode 0o444 lists its names,
        # but no file in it opens.
        if os.geteuid() == 0:
            self.skipTest("skipping: root reads each folder")
        for mode in (0o000, 0o444):
            with self.subTest(mode=oct(mode)), tempfile.TemporaryDirectory() as directory:
                config = _write_config(Path(directory))
                mount = Path(directory) / "mount"
                manager = StrandsStash(
                    config_path=config, session_id="session-1", mount_name="mount"
                )
                mount.chmod(mode)
                try:
                    with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                        with self.assertRaisesRegex(StashError, "cannot read the mount point"):
                            Agent(model=_FakeModel(), memory_manager=manager)
                finally:
                    mount.chmod(0o755)

    async def test_with_mcp_off_the_manager_does_not_check_the_mount_point(self) -> None:
        # The shell of the application can run with another file system, such
        # as a sandbox, so this process cannot tell what the shell reads.
        if os.geteuid() == 0:
            self.skipTest("skipping: root reads each folder")
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory))
            mount = Path(directory) / "mount"
            manager = StrandsStash(
                config_path=config, session_id="session-1", mount_name="mount", mcp=False
            )
            mount.chmod(0o000)
            try:
                with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)):
                    Agent(model=_FakeModel(), memory_manager=manager)
            finally:
                mount.chmod(0o755)

    async def test_with_mcp_off_no_client_starts_and_the_steering_is_for_a_shell(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )

            with patch.object(manager.store, "_run_cli", return_value=_printed(CONTEXT)) as run:
                with patch.object(memory_manager, "MCPClient") as client:
                    Agent(model=_FakeModel(), memory_manager=manager)

            client.assert_not_called()
            self.assertEqual(run.call_args.args[0][-1], "--no-mcp")

    async def test_a_read_only_mount_takes_the_turns_and_the_request_reaches_the_next_prompt(
        self,
    ) -> None:
        # The daemon counts the text of each batch, and answers a batch with the
        # request when a note is due. The batch goes every 5 invocations, so the
        # agent reads the request with its next prompt.
        prompts, ingests = await _invocations(["one", "two", "three", "four", "five", "six"])

        self.assertEqual(prompts[:5], [[{"text": word}] for word in ("one", "two", "three", "four", "five")])
        self.assertEqual(prompts[5], [{"text": "six"}, {"text": REQUEST}])
        self.assertEqual(len(ingests), 2, "one batch after the fifth invocation, and one at the flush")
        self.assertIn("five", str(ingests[0]))
        self.assertIn("six", str(ingests[1]))
        self.assertNotIn(
            "Notes checkpoint", str(ingests[1]), "the request is not written back or counted"
        )

    def test_a_request_waits_for_a_prompt_of_the_user(self) -> None:
        # A conversation that the app replays can end with a message of the
        # agent, and the model reads a request there as its own words.
        with tempfile.TemporaryDirectory() as directory:
            manager = StrandsStash(
                config_path=_write_config(Path(directory)),
                session_id="session-1",
                mount_name="mount",
                mcp=False,
            )
        manager.store._note_request = REQUEST
        agent = MagicMock()
        for message in ({"role": "assistant", "content": [{"text": "done"}]}, {"role": "user"}):
            event = BeforeInvocationEvent(agent=agent, messages=[message])
            manager._ask_for_a_note(event)
            self.assertEqual(event.messages, [message])
        prompt = BeforeInvocationEvent(
            agent=agent, messages=[{"role": "user", "content": [{"text": "next"}]}]
        )
        manager._ask_for_a_note(prompt)

        self.assertEqual(
            prompt.messages,
            [{"role": "user", "content": [{"text": "next"}, {"text": REQUEST}]}],
        )

    async def test_the_manager_registers_no_injection_middleware(self) -> None:
        # Injection calls the store's search on each turn. Strands fails open on
        # a store search error, so an agent with injection on keeps going with
        # one warning for each turn, and with no memory at all.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory))
            stash = StrandsStash(
                config_path=config, session_id="session-1", mount_name="mount", mcp=False
            )
            store = StashMemoryStore(
                config_path=config, session_id="session-1", mount_name="mount"
            )

            self.assertGreater(
                await _searches_in_one_turn(MemoryManager(stores=[store]), store),
                0,
                "the default manager searches on each turn, so the test can see a search",
            )
            self.assertEqual(
                await _searches_in_one_turn(stash, stash.store),
                0,
                "this manager adds no injection, so a turn runs no search",
            )


class _FakeStashMcp(ToolProvider):
    """The tools that `stash mcp` serves for a mount with one MCP source."""

    def __init__(self, transport: Any) -> None:
        self.transport = transport

    async def load_tools(self, **kwargs: Any) -> list[Any]:
        self.transport()

        @tool(name="search")
        def search(query: str) -> str:
            """Search the sources of the mount."""
            return query

        @tool(name="issues__search_issues")
        def search_issues(query: str) -> str:
            """Search the issues."""
            return query

        return [search, search_issues]

    def add_consumer(self, consumer_id: Any, **kwargs: Any) -> None:
        return None

    def remove_consumer(self, consumer_id: Any, **kwargs: Any) -> None:
        return None

async def _invocations(words: list[str]) -> tuple[list[Any], list[Any]]:
    """Run one invocation of `_AnswerModel` for each of `words`, on a read-only mount.

    The manager has its defaults, so it also starts the client of `stash mcp`.
    The first ingest of the store answers with the request. It flushes after the
    fifth invocation, so its batch is in before the sixth starts, and again at
    the end. It returns the content of each prompt, and the payload of each
    ingest.
    """
    ingests: list[Any] = []

    def run_cli(args: list[str], *, operation: str, stdin: str | None = None, shell: bool = False) -> Any:
        if operation == "session-start":
            return _printed(CONTEXT)
        if operation == "ingest":
            assert stdin is not None
            ingests.append(json.loads(stdin))
            return _printed(REQUEST if len(ingests) == 1 else "")
        raise AssertionError(f"an invocation runs no stash {operation}")

    model = _AnswerModel()
    with tempfile.TemporaryDirectory() as directory:
        manager = StrandsStash(
            config_path=_write_config(Path(directory), writable=False),
            session_id="session-1",
            mount_name="mount",
        )
        with (
            patch.object(manager.store, "_run_cli", side_effect=run_cli),
            patch.object(memory_manager, "MCPClient", _FakeStashMcp),
            patch.object(memory_manager, "stdio_client", lambda server: None),
        ):
            agent = Agent(model=model, memory_manager=manager, callback_handler=None)
            for index, word in enumerate(words):
                await agent.invoke_async(word)
                if index == 4:
                    await manager.flush()
            await manager.flush()
    return model.prompts, ingests


async def _searches_in_one_turn(manager: MemoryManager, store: MemoryStore) -> int:
    """Count the searches of `store` while an agent of `manager` answers one prompt."""
    with (
        patch.object(store, "_run_cli", return_value=_printed(CONTEXT)),
        patch.object(store, "search", new=AsyncMock(return_value=[])) as search,
    ):
        agent = Agent(model=_AnswerModel(), memory_manager=manager, callback_handler=None)
        await agent.invoke_async("hello")
    return search.await_count


def _write_config(root: Path, writable: bool = True) -> Path:
    """A Stash config with one memory source, and its mount point."""
    (root / "mount").mkdir()
    config = root / "stash.toml"
    config.write_text(
        f"""\
version = 1
mount_point = {json.dumps(str(root / "mount"))}

[sources.team-memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"
description = "Team memory"
namespaces = ["/actor/alice/*"]
"""
        + ('write.trajectory.actor = "alice"\n' if writable else ""),
        encoding="utf-8",
    )
    return config


def _printed(context: str) -> subprocess.CompletedProcess[str]:
    """The session context that the CLI prints for a mount that is `ready`."""
    return subprocess.CompletedProcess(args=[], returncode=0, stdout=f"{context}\n", stderr="")


if __name__ == "__main__":
    unittest.main()
