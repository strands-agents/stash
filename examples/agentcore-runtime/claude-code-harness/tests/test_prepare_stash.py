from __future__ import annotations

import importlib.util
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


MODULE_PATH = Path(__file__).parents[1] / "prepare_stash.py"
SPEC = importlib.util.spec_from_file_location("prepare_stash", MODULE_PATH)
assert SPEC and SPEC.loader
prepare_stash = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(prepare_stash)


class PrepareStashTests(unittest.TestCase):
    def test_prepare_creates_binds_waits_and_attaches_one_session_workspace(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "stash.template.toml"
            template.write_text(
                'harnesses = ["claude"]\n',
                encoding="utf-8",
            )
            workspace = root / "session" / "workspace"
            commands: list[tuple[str, ...]] = []

            def fake_run(*arguments: str):
                commands.append(arguments)

                class Completed:
                    stdout = "state: ready\n"
                    stderr = ""

                return Completed()

            environment = {
                "STASH_RUNTIME_SESSION_ID": "runtime-session-1",
                "STASH_AGENT_WORKSPACE": str(workspace),
                "STASH_CONFIG": str(template),
                "STASH_MEMORY_ARN": "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/m",
                "STASH_ACTOR_ID": "claude-runtime",
                "STASH_GATEWAY_URL": "https://gateway.example/mcp",
                "STASH_GATEWAY_TARGET": "web-search",
            }
            with patch.dict(os.environ, environment, clear=True), patch.object(
                prepare_stash, "run", side_effect=fake_run
            ):
                prepare_stash.prepare()

            self.assertTrue(workspace.is_dir())
            self.assertEqual(
                commands[0],
                (
                    "create",
                    "research",
                    "--session-id",
                    "runtime-session-1",
                    "--config",
                    str(template),
                ),
            )
            self.assertEqual(
                commands[1],
                (
                    "bind",
                    "research",
                    "--set",
                    "memoryArn=arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/m",
                    "--set",
                    "actorId=claude-runtime",
                    "--set",
                    "gatewayUrl=https://gateway.example/mcp",
                    "--set",
                    "gatewayTarget=web-search",
                ),
            )
            self.assertEqual(commands[2], ("status", "research"))
            self.assertEqual(commands[3], ("attach", "research", str(workspace)))

    def test_wait_until_ready_retries_a_starting_mount(self):
        responses = [
            type("Completed", (), {"stdout": "state: starting\n", "stderr": ""})(),
            type("Completed", (), {"stdout": "state: ready\n", "stderr": ""})(),
        ]
        with patch.object(prepare_stash, "run", side_effect=responses) as run, patch.object(
            prepare_stash.time, "sleep"
        ) as sleep:
            prepare_stash.wait_until_ready()

        self.assertEqual(run.call_count, 2)
        sleep.assert_called_once_with(2)

    def test_rejects_a_session_id_that_can_escape_its_prefix(self):
        with patch.dict(
            os.environ,
            {
                "STASH_RUNTIME_SESSION_ID": "../other-session",
                "STASH_AGENT_WORKSPACE": "/tmp/session/workspace",
            },
            clear=True,
        ):
            with self.assertRaisesRegex(ValueError, "unsafe path"):
                prepare_stash.prepare()


if __name__ == "__main__":
    unittest.main()
