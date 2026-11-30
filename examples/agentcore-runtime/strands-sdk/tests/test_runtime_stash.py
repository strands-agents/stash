from __future__ import annotations

import importlib.util
import os
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

MODULE = Path(__file__).parents[1] / "runtime_stash.py"
SPEC = importlib.util.spec_from_file_location("runtime_stash", MODULE)
assert SPEC and SPEC.loader
runtime_stash = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = runtime_stash
SPEC.loader.exec_module(runtime_stash)


class RuntimeStashTests(unittest.TestCase):
    def test_prepare_uses_the_runtime_session_mount_for_the_manager(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "stash.toml"
            template.write_text(
                'version = 1\nmount_point = "__RUNTIME_MOUNT_POINT__"\n',
                encoding="utf-8",
            )
            commands = []
            resolved_mount = (
                root
                / "storage/sessions/00000000-0000-4000-8000-000000000123"
                / "mounts/research"
            )

            def fake_run(*arguments):
                commands.append(arguments)
                return type(
                    "Completed",
                    (),
                    {
                        "stdout": (
                            f"state: ready\nmount_point: {resolved_mount}\n"
                            if arguments == ("status", "research")
                            else ""
                        ),
                        "stderr": "",
                    },
                )()

            environment = {
                "STASH_STORAGE_PREFIX": str(root / "storage"),
                "STASH_CONFIG_TEMPLATE": str(template),
                "STASH_MEMORY_ARN": (
                    "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/m"
                ),
                "STASH_ACTOR_ID": "strands-runtime",
                "STASH_GATEWAY_URL": "https://gateway.example/mcp",
                "STASH_GATEWAY_TARGET": "web-search",
            }
            with patch.dict(os.environ, environment, clear=True), patch.object(
                runtime_stash, "run", side_effect=fake_run
            ):
                prepared = runtime_stash.prepare(
                    "00000000-0000-4000-8000-000000000123"
                )

            rendered = Path(prepared.config_path).read_text(encoding="utf-8")
            self.assertIn(str(resolved_mount), rendered)
            self.assertTrue((root / "storage").is_dir())
            self.assertEqual(
                commands[0][0:4],
                (
                    "create",
                    "research",
                    "--session-id",
                    "00000000-0000-4000-8000-000000000123",
                ),
            )
            self.assertEqual(commands[-1], ("status", "research"))
            Path(prepared.config_path).unlink()

    def test_prepare_passes_the_mount_point_reported_by_stash_to_the_manager(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "stash.toml"
            template.write_text(
                'version = 1\nmount_point = "__RUNTIME_MOUNT_POINT__"\n',
                encoding="utf-8",
            )
            reported_mount = root / 'future"layout\\root' / "research"

            def fake_run(*arguments):
                output = (
                    f"state: ready\nmount_point: {reported_mount}\n"
                    if arguments == ("status", "research")
                    else ""
                )
                return type("Completed", (), {"stdout": output, "stderr": ""})()

            environment = {
                "STASH_STORAGE_PREFIX": str(root / "storage"),
                "STASH_CONFIG_TEMPLATE": str(template),
                "STASH_MEMORY_ARN": (
                    "arn:aws:bedrock-agentcore:us-west-2:123456789012:memory/m"
                ),
                "STASH_ACTOR_ID": "strands-runtime",
                "STASH_GATEWAY_URL": "https://gateway.example/mcp",
                "STASH_GATEWAY_TARGET": "web-search",
            }
            with patch.dict(os.environ, environment, clear=True), patch.object(
                runtime_stash, "run", side_effect=fake_run
            ):
                prepared = runtime_stash.prepare(
                    "00000000-0000-4000-8000-000000000123"
                )

            rendered = Path(prepared.config_path).read_text(encoding="utf-8")
            self.assertEqual(
                tomllib.loads(rendered)["mount_point"],
                str(reported_mount),
            )
            self.assertNotIn("/sessions/", rendered)
            Path(prepared.config_path).unlink()

    def test_prepare_rejects_a_session_that_can_escape_the_storage_prefix(self):
        with self.assertRaisesRegex(ValueError, "not valid"):
            runtime_stash.prepare("../other")

    def test_prepare_rejects_a_session_too_short_for_runtime(self):
        with self.assertRaisesRegex(ValueError, "not valid"):
            runtime_stash.prepare("session-123")

    def test_prepare_does_not_create_a_missing_storage_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            missing = Path(directory) / "not-mounted" / "stash"
            with patch.dict(
                os.environ,
                {"STASH_STORAGE_PREFIX": str(missing)},
                clear=True,
            ):
                with self.assertRaisesRegex(RuntimeError, "mounted storage parent"):
                    runtime_stash.prepare(
                        "00000000-0000-4000-8000-000000000123"
                    )
            self.assertFalse(missing.parent.exists())


if __name__ == "__main__":
    unittest.main()
