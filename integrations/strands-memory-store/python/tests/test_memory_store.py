from __future__ import annotations

import ast
import asyncio
import json
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from strands.memory import AddMessagesContext, MemoryManager, MemoryMessageFilter, MemoryStore

from stash_strands import StashError
from stash_strands.memory_store import (
    INGEST_MAX_MESSAGE_BYTES,
    StashMemoryStore,
)
from stash_strands.types import StashConfig

EXAMPLE_CONFIG = Path(__file__).parents[2] / "examples" / "agentcore" / "stash.example.toml"


class StashMemoryStoreTests(unittest.IsolatedAsyncioTestCase):
    def test_constructor_derives_hld_contract_from_toml(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = _write_config(root, writable=True)
            store = StashMemoryStore(config_path=config, session_id="session-1", mount_name="mount")

            self.assertEqual(store.name, "stash")
            self.assertEqual(store.max_search_results, 5)
            self.assertEqual(store.mount_root, root / "mount")
            self.assertTrue(store.writable)
            self.assertEqual(
                store.extraction,
                {"filter": MemoryMessageFilter(exclude=[])},
                "a writable store sends the whole turn, as each harness does",
            )
            self.assertIn("team-memory", store.description)
            self.assertFalse(hasattr(store, "stop"))
            self.assertIn(MemoryStore, StashMemoryStore.__mro__)
            memory_manager = MemoryManager(stores=[store], injection=False)
            self.assertEqual(
                [memory_tool.tool_name for memory_tool in memory_manager.tools],
                ["search_memory"],
                "the store registers no tool, and a plain manager adds its own search tool",
            )
            config_type: StashConfig = {
                "config_path": config,
                "session_id": "session-1",
                "mount_name": "mount",
            }
            self.assertEqual(config_type["session_id"], "session-1")

    def test_a_shell_call_runs_through_sh_on_path_with_its_stdin_and_a_search_does_not(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = _write_config(root, writable=True)
            # A command path with a space and a quote, so the `sh -c` line must quote it.
            bin_dir = root / "my bin's dir"
            bin_dir.mkdir()
            fake = bin_dir / "stash"
            fake.write_text('#!/bin/sh\nprintf "%s|" "$@"\ncat\n', encoding="utf-8")
            fake.chmod(0o755)
            # A `sh` on PATH that records how the store starts it, then runs the real one.
            shell_dir = root / "shell"
            shell_dir.mkdir()
            record = root / "sh-args"
            shell = shell_dir / "sh"
            shell.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > {shlex.quote(str(record))}\nexec /bin/sh "$@"\n', encoding="utf-8")
            shell.chmod(0o755)
            store = StashMemoryStore(config_path=config, session_id="session-1", mount_name="team", command=str(fake))
            with patch.dict("os.environ", {"PATH": f"{shell_dir}:/usr/bin:/bin"}):
                hook = store._run_cli(["hook", "--name", "it's mine", "--event", "ingest"], operation="ingest", stdin="{}", shell=True)
                self.assertEqual(
                    record.read_text(encoding="utf-8").splitlines(),
                    ["-c", "exec " + shlex.join([str(fake), "hook", "--name", "it's mine", "--event", "ingest"])],
                )
                record.unlink()
                search = store._run_cli(["search", "team", "a; $(id)"], operation="search")
            self.assertEqual(hook.stdout, "hook|--name|it's mine|--event|ingest|{}")
            self.assertEqual(search.stdout, "search|team|a; $(id)|")
            self.assertFalse(record.exists(), "a search starts stash without sh")

    def test_source_parses_as_python_311(self) -> None:
        source = (
            Path(__file__).parents[1] / "src" / "stash_strands" / "memory_store.py"
        ).read_text(encoding="utf-8")

        ast.parse(source, feature_version=(3, 11))

    async def test_search_ranks_deduplicates_caps_and_reads_bounded_content(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            mount_root = root / "mount"
            team = mount_root / "agentcore-memory" / "team-memory"
            test = mount_root / "agentcore-memory" / "codex-test-memory"
            team.mkdir(parents=True)
            test.mkdir(parents=True)
            duplicate = team / "duplicate.md"
            preference = team / "preference.md"
            note = test / "note.md"
            duplicate.write_text("duplicate contents", encoding="utf-8")
            preference.write_text("dark mode", encoding="utf-8")
            note.write_text("lower ranked", encoding="utf-8")
            config = _write_config(root, mount_root=mount_root, writable=True)

            report = {
                "version": 1,
                "query": "preferences",
                "results": [
                    {
                        "path": "/agentcore-memory/team-memory/actor/alice/*",
                        "mount": "agentcore-memory/team-memory",
                        "hits": [
                            {"path": str(duplicate), "preview": "duplicate", "score": 0.80},
                            {"path": str(preference), "preview": "dark mode", "score": 0.90},
                        ],
                    },
                    {
                        "path": "/agentcore-memory/codex-test-memory/actor/alice/*",
                        "mount": "agentcore-memory/codex-test-memory",
                        "hits": [
                            {"path": str(duplicate), "preview": "better duplicate", "score": 0.95},
                            {"path": str(note), "preview": "note", "score": 0.70},
                        ],
                    },
                ],
            }
            completed = subprocess.CompletedProcess(
                args=[],
                returncode=0,
                stdout=json.dumps(report),
                stderr="",
            )
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                max_search_results=3,
                max_content_bytes=8,
            )

            with self.assertLogs("stash_strands.memory_store", level="INFO") as captured:
                with patch.object(store, "_run_cli", return_value=completed) as run:
                    entries = await store.search("preferences", {"max_search_results": 2})

            self.assertEqual([entry.content for entry in entries], ["duplicat", "dark mod"])
            self.assertEqual(entries[0].metadata["_relevance_score"], 0.95)
            args = run.call_args.args[0]
            self.assertEqual(args[:3], ["search", "mount", "preferences"])
            self.assertEqual(
                [args[index + 1] for index, value in enumerate(args) if value == "--path"],
                [
                    "/agentcore-memory/team-memory/actor/alice/*",
                    "/agentcore-memory/codex-test-memory/actor/alice/*",
                ],
            )
            self.assertEqual(args[args.index("--top-k") + 1], "2")
            logs = "\n".join(captured.output)
            self.assertIn("event=stash.search.request", logs)
            self.assertIn("query='preferences'", logs)
            self.assertIn("max_search_results=2", logs)
            self.assertIn("event=stash.search.response", logs)
            self.assertIn("result_count=2", logs)
            self.assertIn(str(duplicate.resolve()), logs)
            self.assertNotIn("duplicate contents", logs)

    async def test_search_cuts_the_content_of_a_hit_before_a_character_that_does_not_fit(self) -> None:
        # The bound of 3 bytes falls inside "€" (3 bytes, at bytes 2 to 4).
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            mount_root = root / "mount"
            folder = mount_root / "agentcore-memory" / "team-memory"
            folder.mkdir(parents=True)
            hit = folder / "price.md"
            hit.write_text("aa€aa", encoding="utf-8")
            report = {
                "version": 1,
                "query": "price",
                "results": [
                    {
                        "path": "/agentcore-memory/team-memory/actor/alice/*",
                        "mount": "agentcore-memory/team-memory",
                        "hits": [{"path": str(hit), "preview": "aa", "score": 0.9}],
                    }
                ],
            }
            store = StashMemoryStore(
                config_path=_write_config(root, mount_root=mount_root, writable=True),
                session_id="session-1",
                mount_name="mount",
                max_content_bytes=3,
            )
            printed = subprocess.CompletedProcess(
                args=[], returncode=0, stdout=json.dumps(report), stderr=""
            )

            with patch.object(store, "_run_cli", return_value=printed):
                [entry] = await store.search("price")

            self.assertEqual(entry.content, "aa")
            self.assertIs(entry.metadata["truncated"], True)

    async def test_add_messages_sends_each_turn_with_its_tool_calls_and_results(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = _write_config(root, writable=True)
            completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
            )

            with patch.object(store, "_run_cli", return_value=completed) as run:
                receipt = await store.add_messages(
                    [
                        {"role": "user", "content": [{"text": "hello"}], "tracking_id": "m1"},
                        {
                            "role": "assistant",
                            "content": [
                                {"text": "checking"},
                                {
                                    "toolUse": {
                                        "toolUseId": "tool-1",
                                        "name": "strands_stash_search",
                                        "input": {"query": "hello"},
                                    }
                                },
                            ],
                        },
                        {
                            "role": "user",
                            "content": [
                                {
                                    "toolResult": {
                                        "toolUseId": "tool-1",
                                        "status": "success",
                                        "content": [{"text": "memory hit"}],
                                    }
                                },
                                {"text": "and now?"},
                            ],
                        },
                        {"role": "assistant", "content": [{"text": "hi"}]},
                    ],
                    AddMessagesContext(sequence_numbers=[4, 5, 6, 7]),
                )

            self.assertEqual(receipt, {"accepted": 4, "run_id": "run-1"})
            self.assertEqual(
                run.call_args.args[0],
                ["hook", "--name", "mount", "--event", "ingest", "--source", "strands"],
            )
            payload = json.loads(run.call_args.kwargs["stdin"])
            self.assertEqual(payload["version"], 1)
            self.assertEqual(payload["session_id"], "session-1")
            self.assertEqual(payload["source"], "strands")
            self.assertEqual(payload["batch_id"], "run-1:4-7")
            # The order and the JSON are the order and the JSON of the daemon's
            # own harness capture: an assistant speaks and then calls, and a
            # result arrives before the user speaks again.
            self.assertEqual(
                payload["messages"],
                [
                    {"id": "run-1#4", "role": "USER", "content": "hello"},
                    {"id": "run-1#5", "role": "ASSISTANT", "content": "checking"},
                    {
                        "id": "run-1#5:tool1",
                        "role": "TOOL",
                        "content": json.dumps(
                            {
                                "type": "tool_use",
                                "name": "strands_stash_search",
                                "input": {"query": "hello"},
                            },
                            separators=(",", ":"),
                        ),
                    },
                    {
                        "id": "run-1#6:tool1",
                        "role": "TOOL",
                        "content": json.dumps(
                            {
                                "type": "tool_result",
                                "name": "strands_stash_search",
                                "is_error": False,
                                "output": "memory hit",
                            },
                            separators=(",", ":"),
                        ),
                    },
                    {"id": "run-1#6", "role": "USER", "content": "and now?"},
                    {"id": "run-1#7", "role": "ASSISTANT", "content": "hi"},
                ],
            )

    async def test_add_messages_splits_oversize_content_and_batches_to_ingest_limits(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
            )
            large_utf8 = "€" * 40_000
            messages = [{"role": "user", "content": [{"text": large_utf8}]}]
            messages.extend(
                {"role": "assistant", "content": [{"text": "x" * 100_000}]}
                for _ in range(11)
            )
            messages.extend(
                {"role": "assistant", "content": [{"text": "ok"}]}
                for _ in range(138)
            )

            with patch.object(store, "_run_cli", return_value=completed) as run:
                receipt = await store.add_messages(
                    messages,
                    AddMessagesContext(sequence_numbers=list(range(len(messages)))),
                )

            self.assertEqual(receipt, {"accepted": 150, "run_id": "run-1"})
            self.assertEqual(run.call_count, 3)
            payloads = [json.loads(call.kwargs["stdin"]) for call in run.call_args_list]
            self.assertEqual(
                [payload["batch_id"] for payload in payloads],
                ["run-1:0-149:1-3", "run-1:0-149:2-3", "run-1:0-149:3-3"],
            )
            for payload in payloads:
                self.assertLessEqual(len(payload["messages"]), 100)
                self.assertLessEqual(
                    sum(
                        len(message["content"].encode("utf-8"))
                        for message in payload["messages"]
                    ),
                    1024 * 1024,
                )
                for message in payload["messages"]:
                    self.assertLessEqual(
                        len(message["content"].encode("utf-8")), 100_000
                    )
            pieces = [
                message["content"]
                for payload in payloads
                for message in payload["messages"]
                if message["id"].startswith("run-1#0.")
            ]
            self.assertEqual("".join(pieces), large_utf8)

    async def test_exclude_tool_blocks_asks_strands_for_the_words_of_a_turn_only(self) -> None:
        # Strands applies the filter before it calls `add_messages`, so with the
        # option on, a turn that is only a tool call reaches the store empty and
        # writes nothing.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                exclude_tool_blocks=True,
            )

            self.assertEqual(
                store.extraction,
                {"filter": MemoryMessageFilter(exclude=["toolUse", "toolResult"])},
            )

    def test_exclude_tool_blocks_must_be_a_bool(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            with self.assertRaisesRegex(ValueError, "exclude_tool_blocks must be a bool"):
                StashMemoryStore(
                    config_path=config,
                    session_id="session-1",
                    mount_name="mount",
                    exclude_tool_blocks="yes",  # type: ignore[arg-type]
                )

    async def test_add_messages_sends_a_turn_that_is_only_a_tool_call(self) -> None:
        # The default keeps each tool block, so a turn that is only a call still
        # reaches the mount. A harness of `stash attach` sends that turn too, and
        # a reader of the memory sees one trajectory shape for every agent.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
            )

            with patch.object(store, "_run_cli", return_value=completed) as run:
                receipt = await store.add_messages(
                    [
                        {
                            "role": "assistant",
                            "content": [
                                {
                                    "toolUse": {
                                        "toolUseId": "tool-1",
                                        "name": "strands_stash_read_file",
                                        "input": {"path": "/mount/note.md"},
                                    }
                                }
                            ],
                        },
                        {
                            "role": "user",
                            "content": [
                                {
                                    "toolResult": {
                                        "toolUseId": "tool-2",
                                        "status": "error",
                                        "content": [{"json": {"error": "gone"}}],
                                    }
                                }
                            ],
                        },
                    ],
                    AddMessagesContext(sequence_numbers=[8, 9]),
                )

            self.assertEqual(receipt, {"accepted": 2, "run_id": "run-1"})
            payload = json.loads(run.call_args.kwargs["stdin"])
            self.assertEqual(
                [(message["id"], message["role"]) for message in payload["messages"]],
                [("run-1#8:tool1", "TOOL"), ("run-1#9:tool1", "TOOL")],
            )
            # A result whose call is not in this batch names no tool, as the
            # capture of a harness names none for an id it has not seen.
            self.assertEqual(
                json.loads(payload["messages"][1]["content"]),
                {
                    "type": "tool_result",
                    "name": None,
                    "is_error": True,
                    "output": '{"error":"gone"}',
                },
            )

    async def test_a_note_request_in_a_prompt_is_not_written_back(self) -> None:
        # Each harness leaves the request out of the turns that it writes back,
        # so the next count does not count it either.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
            store = StashMemoryStore(config_path=config, session_id="session-1", mount_name="mount")
            request = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it."

            with patch.object(store, "_run_cli", return_value=completed) as run:
                await store.add_messages(
                    [{"role": "user", "content": [{"text": "the question"}, {"text": request}]}]
                )

            payload = json.loads(run.call_args.kwargs["stdin"])
            self.assertEqual([m["content"] for m in payload["messages"]], ["the question"])

    async def test_the_request_of_an_ingest_is_given_once(self) -> None:
        # The daemon answers a batch with the request when a note is due, and a
        # request starts its count again, so the agent gets each request once.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=False)
            request = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work. Save it."
            store = StashMemoryStore(config_path=config, session_id="session-1", mount_name="mount")
            answers = [
                subprocess.CompletedProcess(args=[], returncode=0, stdout=f"{request}\n", stderr=""),
                subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr=""),
            ]

            with patch.object(store, "_run_cli", side_effect=answers) as run:
                await store.add_messages([{"role": "user", "content": [{"text": "one"}]}])
                first = store.take_note_request()
                second = store.take_note_request()
                await store.add_messages([{"role": "user", "content": [{"text": "two"}]}])

            self.assertEqual(run.call_args.args[0][:5], ["hook", "--name", "mount", "--event", "ingest"])
            self.assertEqual((first, second, store.take_note_request()), (request, None, None))

    async def test_a_long_tool_output_is_truncated_to_stay_one_record(self) -> None:
        # A record over the budget splits in the middle of its JSON, and then no
        # reader can parse either part. One search of a mount reaches the budget
        # with the default options, so the output gives way and says that it did.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            completed = subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
            )

            with patch.object(store, "_run_cli", return_value=completed) as run:
                await store.add_messages(
                    [
                        {
                            "role": "user",
                            "content": [
                                {
                                    "toolResult": {
                                        "toolUseId": "tool-1",
                                        "status": "success",
                                        "content": [{"text": "x" * 300_000}],
                                    }
                                }
                            ],
                        }
                    ],
                    AddMessagesContext(sequence_numbers=[1]),
                )

            payload = json.loads(run.call_args.kwargs["stdin"])
            self.assertEqual(len(payload["messages"]), 1)
            content = payload["messages"][0]["content"]
            self.assertLessEqual(len(content.encode()), INGEST_MAX_MESSAGE_BYTES)
            record = json.loads(content)
            self.assertEqual(record["type"], "tool_result")
            self.assertTrue(record["output"].endswith("…[truncated]"))

    async def test_add_messages_skips_a_turn_that_holds_no_words_and_no_tool_call(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                run_id="run-1",
            )

            with patch.object(store, "_run_cli") as run:
                receipt = await store.add_messages(
                    [
                        {
                            "role": "user",
                            "content": [
                                {"image": {"format": "png", "source": {"bytes": b""}}}
                            ],
                        }
                    ],
                    AddMessagesContext(sequence_numbers=[8]),
                )

            self.assertEqual(receipt, {"accepted": 0, "run_id": "run-1"})
            run.assert_not_called()

    def test_run_cli_caps_combined_output(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=False)
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                command=(sys.executable, "-c", "import sys;sys.stdout.write('x'*(4*1024*1024+1))"),
            )

            with self.assertRaisesRegex(StashError, "output exceeded the limit"):
                store._run_cli([], operation="search")

    def test_run_cli_timeout_bounds_a_blocked_stdin_write(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                command=(sys.executable, "-c", "import time;time.sleep(60)"),
                timeout_seconds=0.05,
            )

            with self.assertRaisesRegex(
                StashError, "stash ingest timed out after 0.05s"
            ):
                store._run_cli(
                    [], operation="ingest", stdin="x" * (1024 * 1024)
                )

    def test_constructor_rejects_empty_mount_name(self) -> None:
        # ingest now names its target mount rather than passing a config path, so
        # an empty name would enqueue nowhere resolvable.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)

            with self.assertRaisesRegex(ValueError, "mount_name must not be empty"):
                StashMemoryStore(
                    config_path=config,
                    session_id="session-1",
                    mount_name="   ",
                )

    def test_constructor_rejects_missing_mount_name(self) -> None:
        # A caller that omits mount_name entirely must get an actionable
        # ValueError, not an opaque KeyError.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)

            with self.assertRaisesRegex(ValueError, "mount_name is required"):
                StashMemoryStore(config_path=config, session_id="session-1")  # type: ignore[call-arg]

    async def test_session_context_is_what_the_cli_prints_for_the_mount(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
            )
            printed = _printed("<!-- BEGIN -->\nsteering\n\ndigest")

            with patch.object(store, "_run_cli", return_value=printed) as run:
                self.assertEqual(await store.session_context(), "<!-- BEGIN -->\nsteering\n\ndigest")

            self.assertEqual(
                run.call_args.args[0],
                ["hook", "--name", "team", "--event", "session-start", "--source", "strands"],
            )

    async def test_session_context_without_mcp_asks_for_the_steering_of_a_shell(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
                mcp=False,
            )

            with patch.object(store, "_run_cli", return_value=_printed("steering")) as run:
                await store.session_context()

            self.assertEqual(
                run.call_args.args[0],
                ["hook", "--name", "team", "--event", "session-start", "--source", "strands", "--no-mcp"],
            )

    def test_the_mcp_server_is_stash_mcp_of_the_mount_with_the_whole_environment_and_the_session(
        self,
    ) -> None:
        # The MCP SDK gives a server only `HOME`, `PATH`, and a few more, and
        # `stash mcp` needs the roots that the other `stash` calls get. It takes
        # the session of a note from `STRANDS_SESSION_ID`, also when the app
        # inherits the variable of another app.
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
                command=["uv", "run", "stash"],
            )

            with patch.dict(
                "os.environ", {"STASH_DATA_ROOT": "/data", "STRANDS_SESSION_ID": "another-app"}
            ):
                server = store.mcp_server()

            self.assertEqual(server.command, "uv")
            self.assertEqual(server.args, ["run", "stash", "mcp", "team"])
            self.assertEqual((server.env or {}).get("STASH_DATA_ROOT"), "/data")
            self.assertEqual((server.env or {}).get("STRANDS_SESSION_ID"), "session-1")

    def test_a_session_id_that_stash_refuses_is_refused(self) -> None:
        # `stash` refuses the same IDs at each ingest, count, and note.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=False)
            for session_id in ("", " ", "user@example.com", "-run", "a" * 101):
                with self.subTest(session_id=session_id):
                    with self.assertRaisesRegex(ValueError, "session_id must match"):
                        StashMemoryStore(
                            config_path=config, session_id=session_id, mount_name="team"
                        )
            StashMemoryStore(config_path=config, session_id="a" * 100, mount_name="team")

    def test_mcp_must_be_a_bool(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=True)
            with self.assertRaisesRegex(ValueError, "mcp must be a bool"):
                StashMemoryStore(
                    config_path=config,
                    session_id="session-1",
                    mount_name="mount",
                    mcp="yes",  # type: ignore[arg-type]
                )

    async def test_session_context_refuses_an_empty_answer_and_passes_on_the_warning(self) -> None:
        # The CLI prints nothing when no daemon answers, or the mount does not
        # exist or is not ready, and an agent with no steering cannot find its mount.
        with tempfile.TemporaryDirectory() as directory:
            config = _write_config(Path(directory), writable=False)
            store = StashMemoryStore(
                config_path=config, session_id="session-1", mount_name="team"
            )
            empty = subprocess.CompletedProcess(
                args=[], returncode=0, stdout="\n", stderr="the daemon is not running\n"
            )

            with patch.object(store, "_run_cli", return_value=empty):
                with self.assertRaises(StashError) as raised:
                    await store.session_context()
            self.assertRegex(str(raised.exception), "no session context.*daemon is not running")
            # The text says what to run, because the mount is started outside the app.
            self.assertIn(f"stash create team --config {config}", str(raised.exception))

    async def test_session_context_tells_a_shell_agent_that_stash_is_not_on_the_path(self) -> None:
        # The steering names `stash search`. An agent that reads the mount with
        # its own shell needs that command by name; the three memory tools do not.
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
                command="/opt/stash/bin/stash",
            )

            with (
                patch.object(store, "_run_cli", return_value=_printed("steering")),
                patch("stash_strands.memory_store.shutil.which", return_value=None),
                self.assertLogs("stash_strands.memory_store", level="INFO") as logs,
            ):
                await store.session_context()

            self.assertIn("stash is not on PATH", "\n".join(logs.output))

    async def test_the_default_command_logs_nothing_about_path(self) -> None:
        # In a box, `stash` is a tool of the box's shell and no file on PATH,
        # and the session-start call already ran it by name through `sh`.
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
            )

            with (
                patch.object(store, "_run_cli", return_value=_printed("steering")),
                patch("stash_strands.memory_store.shutil.which", return_value=None),
                self.assertNoLogs("stash_strands.memory_store", level="INFO"),
            ):
                await store.session_context()

    async def test_the_session_context_is_asked_of_the_cli_one_time(self) -> None:
        # Two agents can share one manager, and each one puts the context in its
        # own system prompt. The mount is the same, so the second costs no call.
        with tempfile.TemporaryDirectory() as directory:
            store = StashMemoryStore(
                config_path=_write_config(Path(directory), writable=False),
                session_id="session-1",
                mount_name="team",
            )

            with patch.object(store, "_run_cli", return_value=_printed("steering")) as run:
                self.assertEqual(await store.session_context(), "steering")
                self.assertEqual(await store.session_context(), "steering")

            self.assertEqual(run.call_count, 1)

    async def test_search_rejects_result_outside_configured_mount(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            mount_root = root / "mount"
            mount_root.mkdir()
            outside = root / "outside.md"
            outside.write_text("secret", encoding="utf-8")
            config = _write_config(root, mount_root=mount_root, writable=False)
            completed = subprocess.CompletedProcess(
                args=[],
                returncode=0,
                stdout=json.dumps(_report_for(outside)),
                stderr="",
            )
            store = StashMemoryStore(config_path=config, session_id="session-1", mount_name="mount")

            with patch.object(store, "_run_cli", return_value=completed):
                with self.assertRaisesRegex(StashError, "outside the configured mount"):
                    await store.search("query")

    def test_a_blank_actor_is_rejected(self) -> None:
        # Mirrors the Rust daemon: `write.trajectory` needs an actor.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "stash.toml"
            config.write_text(
                f"""\
version = 1
mount_point = {json.dumps(str(root / "mount"))}

[sources.team-memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"
write.trajectory.actor = " "
""",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(StashError, "write.trajectory.actor is blank"):
                StashMemoryStore(
                    config_path=config,
                    session_id="session-1",
                    mount_name="team-memory",
                )

    async def test_a_search_covers_every_source_whatever_its_kind(self) -> None:
        # The daemon shows each source below one folder for each part of its
        # kind, then its name. A kind that cannot search returns no hit, and
        # the other paths still search, so the agent reaches every source
        # through the one search tool.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "mount").mkdir()
            config = root / "stash.toml"
            config.write_text(
                f"""\
version = 1
mount_point = {json.dumps(str(root / "mount"))}

[sources.team-memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"
namespaces = ["/actor/alice/*", "/team"]

[sources.issues]
kind = "mcp"
url = "https://example.invalid/mcp"

[sources.web]
kind = "gateway.web-search"
endpoint = "https://example.invalid/gateway"
""",
                encoding="utf-8",
            )
            completed = subprocess.CompletedProcess(
                args=[],
                returncode=0,
                stdout=json.dumps({"version": 1, "query": "q", "results": []}),
                stderr="",
            )
            store = StashMemoryStore(
                config_path=config, session_id="session-1", mount_name="mount"
            )

            with patch.object(store, "_run_cli", return_value=completed) as run:
                await store.search("q")

            args = run.call_args.args[0]
            self.assertEqual(
                [args[index + 1] for index, value in enumerate(args) if value == "--path"],
                [
                    "/agentcore-memory/team-memory/actor/alice/*",
                    "/agentcore-memory/team-memory/team",
                    "/mcp/issues/*",
                    "/gateway/web-search/web/*",
                ],
            )
            self.assertIn("issues", store.description or "")
            self.assertIn("web", store.description or "")

    def test_a_source_with_no_kind_is_rejected(self) -> None:
        # `stash` refuses the same file: each source names its own kind.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "stash.toml"
            config.write_text(
                f"""\
version = 1
mount_point = {json.dumps(str(root / "mount"))}

[sources.team-memory]
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"
""",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(StashError, "has no kind"):
                StashMemoryStore(
                    config_path=config, session_id="session-1", mount_name="mount"
                )

    def test_the_shipped_example_config_builds_a_writable_store(self) -> None:
        store = StashMemoryStore(
            config_path=EXAMPLE_CONFIG,
            session_id="session-1",
            mount_name="agentcore-example",
        )

        self.assertTrue(store.writable)
        self.assertIn("agent-memory", store.description or "")

    def test_each_mount_takes_the_whole_turn_whether_or_not_a_source_writes_it_back(self) -> None:
        # The daemon takes the turns of each mount, as it takes those of a
        # harness: a source that writes back sends them, the read tracker of the
        # mount reads them, and the daemon counts their text for the notes.
        memory = (
            "[sources.team-memory]\n"
            'kind = "agentcore-memory"\n'
            'arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"\n'
            'namespaces = ["/actor/alice/*"]\n'
        )
        mcp = '[sources.issues]\nkind = "mcp"\nurl = "https://example.invalid/mcp"\n'
        for what, sources in (
            ("no source", ""),
            ("a memory that does not write back", memory),
            ("a memory that writes back", memory + 'write.trajectory.actor = "alice"\n'),
            ("an mcp source", mcp + 'write.trajectory.actor = "alice"\n'),
        ):
            with self.subTest(what), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                config = root / "stash.toml"
                config.write_text(
                    f"version = 1\nmount_point = {json.dumps(str(root / 'mount'))}\n\n{sources}",
                    encoding="utf-8",
                )
                store = StashMemoryStore(
                    config_path=config, session_id="session-1", mount_name="mount"
                )

                self.assertTrue(store.writable)
                self.assertEqual(store.extraction, {"filter": MemoryMessageFilter(exclude=[])})

    def test_a_search_of_a_mount_with_no_source_is_empty(self) -> None:
        # `stash search` needs at least one `--path`, and this config gives none.
        # The local store has no search, so the answer is empty, and the store
        # must not run a command that always exits 1.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "stash.toml"
            config.write_text(
                f"version = 1\nmount_point = {json.dumps(str(root / 'mount'))}\n",
                encoding="utf-8",
            )
            store = StashMemoryStore(
                config_path=config,
                session_id="session-1",
                mount_name="mount",
                command="/bin/false",
            )

            self.assertEqual(asyncio.run(store.search("anything")), [])

    def test_sources_that_are_not_tables_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory) / "stash.toml"
            for sources in ('sources = "x"', 'sources = { agentcore-memory = "x" }'):
                with self.subTest(sources=sources):
                    config.write_text(
                        f'version = 1\nmount_point = "/tmp/mount"\n{sources}\n', encoding="utf-8"
                    )
                    with self.assertRaisesRegex(StashError, "must be a table"):
                        StashMemoryStore(
                            config_path=config, session_id="session-1", mount_name="mount"
                        )

    def test_a_config_of_the_shape_before_version_1_is_rejected(self) -> None:
        # `stash` refuses the [context] shape, so a store that read it would send
        # the agent to a mount that the daemon never serves. A file with no
        # version reads as the current version, as `stash` reads it.
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory) / "stash.toml"
            for text, expected in (
                ('[context]\nmount_point = "/tmp/mount"\n', "shape before version 1"),
                ('version = 2\nmount_point = "/tmp/mount"\n', "this store reads version 1"),
            ):
                with self.subTest(text=text):
                    config.write_text(text, encoding="utf-8")
                    with self.assertRaisesRegex(StashError, expected):
                        StashMemoryStore(
                            config_path=config, session_id="session-1", mount_name="mount"
                        )

    def test_a_config_with_no_version_reads_as_the_current_version(self) -> None:
        # `stash` makes `version` optional, so a store that required it would
        # refuse the minimal config that `docs/user/configuration.md` documents.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "stash.toml"
            config.write_text(
                f'mount_point = {json.dumps(str(root / "mount"))}\n', encoding="utf-8"
            )

            store = StashMemoryStore(
                config_path=config, session_id="session-1", mount_name="mount"
            )

            self.assertEqual(store.mount_root, (root / "mount").absolute())

    def test_a_config_that_is_not_toml_is_rejected(self) -> None:
        # A Stash config is TOML, as the daemon reads it. A YAML example
        # must fail by name, and not parse into an empty mount.
        with tempfile.TemporaryDirectory() as directory:
            config = Path(directory) / "stash.toml"
            config.write_text("context:\n  mount_point: /tmp/mount\n", encoding="utf-8")

            with self.assertRaisesRegex(StashError, "invalid TOML"):
                StashMemoryStore(
                    config_path=config, session_id="session-1", mount_name="mount"
                )


def _write_config(
    root: Path,
    *,
    mount_root: Path | None = None,
    writable: bool,
) -> Path:
    mount_root = mount_root or root / "mount"
    config = root / "stash.toml"
    write = 'write.trajectory.actor = "alice"\n' if writable else ""
    config.write_text(
        f"""\
version = 1
mount_point = {json.dumps(str(mount_root))}

[sources.team-memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij"
description = "Team memory"
namespaces = ["/actor/alice/*"]

[sources.codex-test-memory]
kind = "agentcore-memory"
arn = "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/test-memory-abcdefghij"
namespaces = ["/actor/alice/*"]
{write}""",
        encoding="utf-8",
    )
    return config


def _printed(context: str) -> subprocess.CompletedProcess[str]:
    """The session context that the CLI prints for a mount that is `ready`."""
    return subprocess.CompletedProcess(args=[], returncode=0, stdout=f"{context}\n", stderr="")


def _report_for(path: Path) -> dict[str, object]:
    return {
        "version": 1,
        "query": "query",
        "results": [
            {
                "path": "/agentcore-memory/team-memory/actor/alice/*",
                "mount": "agentcore-memory/team-memory",
                "hits": [{"path": str(path), "preview": "preview", "score": 0.9}],
            }
        ],
    }


if __name__ == "__main__":
    unittest.main()
