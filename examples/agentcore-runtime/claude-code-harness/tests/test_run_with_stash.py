from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).parents[1] / "run-with-stash.sh"


class RunWithStashTests(unittest.TestCase):
    def test_launcher_leaves_runtime_control_root_selection_to_stash(self):
        text = SCRIPT.read_text(encoding="utf-8")

        self.assertNotIn("STASH_CONTROL_ROOT", text)
        self.assertNotIn("/tmp/stash-control", text)

    def test_an_unsafe_session_id_creates_no_workspace(self):
        with tempfile.TemporaryDirectory() as directory:
            storage = Path(directory) / "storage"
            environment = {
                "PATH": os.environ["PATH"],
                "STASH_RUNTIME_SESSION_ID": "../escaped-session",
                "STASH_S3FILES_ROOT": str(storage),
            }
            completed = subprocess.run(
                ["bash", str(SCRIPT)],
                env=environment,
                text=True,
                capture_output=True,
                check=False,
            )

            self.assertEqual(completed.returncode, 2)
            self.assertIn("unsafe path", completed.stderr)
            self.assertFalse((storage / "stash" / "escaped-session").exists())
