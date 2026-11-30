from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from mcp import stdio_client
from strands.tools.mcp import MCPClient

from stash_strands import StashError
from stash_strands.memory_store import StashMemoryStore

READY_WAIT_SECONDS = 30.0


class RealBinarySmokeTest(unittest.IsolatedAsyncioTestCase):
    async def test_a_local_only_mount_initializes_and_shows_its_sources_pages_with_the_stash_on_path(self) -> None:
        binary = shutil.which("stash")
        if binary is None:
            self.skipTest("skipping: no stash on PATH")

        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            config = home / "stash.toml"
            config.write_text(
                f"version = 1\nmount_point = {json.dumps(str(home / 'mnt'))}\n"
                "extraction = { enabled = true }\n",
                encoding="utf-8",
            )
            # The store's CLI calls inherit this environment, so they reach the
            # daemon of this HOME and never the user's.
            environment = {
                key: value for key, value in os.environ.items() if not key.startswith("STASH_")
            }
            environment["HOME"] = str(home)
            # An app that a Claude Code session started has its variable too.
            environment["CLAUDE_CODE_SESSION_ID"] = "outer-harness"
            with patch.dict(os.environ, environment, clear=True):
                # A release before the session-start hook for Strands, or before
                # its `--no-mcp`, exits 1 here.
                probe = subprocess.run(
                    [binary, "hook", "--event", "session-start", "--source", "strands"]
                    + ["--name", "probe", "--no-mcp"],
                    capture_output=True,
                    text=True,
                    timeout=60,
                    check=False,
                )
                if "is not a harness" in probe.stderr or "'--no-mcp'" in probe.stderr:
                    self.skipTest(f"skipping: {binary} has no session-start hook for Strands with --no-mcp")
                self.assertEqual(probe.returncode, 0, probe.stderr)
                _run(binary, "daemon", "start")
                try:
                    _run(binary, "create", "smoke", "--config", str(config))
                    store = StashMemoryStore(
                        config_path=config,
                        session_id="smoke-session",
                        mount_name="smoke",
                        command=binary,
                    )
                    # The steering names the mount and sends the agent to these
                    # pages first.
                    context = await _session_context_when_ready(store)
                    self.assertIn("<!-- BEGIN strands-stash -->", context)
                    self.assertIn(f"`{store.mount_root}`", context)
                    self.assertTrue(list((store.mount_root / "_sources").glob("*.md")))
                    # By default, the steering names the tools of `stash mcp`.
                    self.assertIn("the `stash` MCP server", context)
                    with MCPClient(lambda: stdio_client(store.mcp_server())) as client:
                        names = [served.tool_name for served in client.list_tools_sync()]
                        saved = client.call_tool_sync(
                            "save-1",
                            "save_note",
                            {"topic": "Build steps", "body": "## Key facts\n- Run the tests.\n"},
                        )
                    self.assertIn("search", names)
                    # The note of the agent goes to the folder of the session
                    # of the store, not to that of the harness of the app.
                    self.assertEqual(saved["status"], "success", saved)
                    self.assertIn(
                        "/local/memories/smoke-session/build-steps.md", str(saved["content"])
                    )
                    # The mount has no source that writes back, and still counts
                    # each batch. The note above starts the count again; 90,000
                    # characters are 22,500 tokens, and a note is due at 45,000.
                    asked = []
                    for word in ("one", "two", "three"):
                        await store.add_messages(
                            [{"role": "user", "content": [{"text": word + "a" * 90_000}]}]
                        )
                        asked.append(store.take_note_request())
                    self.assertEqual([asked[0], asked[2]], [None, None], asked)
                    self.assertTrue(
                        (asked[1] or "").startswith("Notes checkpoint: "), asked
                    )
                finally:
                    _run(binary, "daemon", "stop")


def _run(binary: str, *args: str) -> None:
    completed = subprocess.run(
        [binary, *args], capture_output=True, text=True, timeout=60, check=False
    )
    if completed.returncode != 0:
        raise AssertionError(
            f"stash {' '.join(args)} exited {completed.returncode}: {completed.stderr}"
        )


async def _session_context_when_ready(store: StashMemoryStore) -> str:
    deadline = time.monotonic() + READY_WAIT_SECONDS
    while True:
        try:
            return await store.session_context()
        except StashError:
            if time.monotonic() > deadline:
                raise
        await asyncio.sleep(0.2)


if __name__ == "__main__":
    unittest.main()
