#!/usr/bin/env python3
"""Prepare and attach one Stash mount for a Claude Runtime session."""

from __future__ import annotations

import os
import re
import subprocess
import time
from pathlib import Path

MOUNT_NAME = "research"
SESSION_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$")
REQUIRED_BINDINGS = {
    "memoryArn": "STASH_MEMORY_ARN",
    "actorId": "STASH_ACTOR_ID",
    "gatewayUrl": "STASH_GATEWAY_URL",
    "gatewayTarget": "STASH_GATEWAY_TARGET",
}


def required(name: str) -> str:
    value = os.environ.get(name, "").strip()
    if not value:
        raise RuntimeError(f"{name} is required")
    return value


def run(*arguments: str) -> subprocess.CompletedProcess[str]:
    completed = subprocess.run(
        ["stash", *arguments],
        text=True,
        capture_output=True,
        check=False,
        timeout=180,
    )
    if completed.returncode:
        detail = completed.stderr.strip() or completed.stdout.strip() or "no diagnostics"
        raise RuntimeError(
            f"stash {' '.join(arguments[:2])} exited {completed.returncode}: {detail}"
        )
    return completed


def wait_until_ready(timeout_seconds: float = 120) -> None:
    deadline = time.monotonic() + timeout_seconds
    latest = ""
    while time.monotonic() < deadline:
        completed = run("status", MOUNT_NAME)
        latest = completed.stdout + completed.stderr
        if "state: ready" in latest:
            return
        if "state: failed" in latest:
            raise RuntimeError(f"Stash mount failed to start:\n{latest.strip()}")
        time.sleep(2)
    raise TimeoutError(f"Stash mount did not become ready:\n{latest.strip()}")


def prepare() -> None:
    session_id = required("STASH_RUNTIME_SESSION_ID")
    if not SESSION_ID.fullmatch(session_id):
        raise ValueError("Runtime session ID contains unsafe path characters")

    workspace = Path(required("STASH_AGENT_WORKSPACE"))
    workspace.mkdir(mode=0o700, parents=True, exist_ok=True)

    config = Path(
        os.environ.get(
            "STASH_CONFIG",
            "/opt/stash-runtime/stash.template.toml",
        )
    )
    if not config.is_file():
        raise RuntimeError(f"Stash config does not exist: {config}")

    run(
        "create",
        MOUNT_NAME,
        "--session-id",
        session_id,
        "--config",
        str(config),
    )

    binding_args: list[str] = ["bind", MOUNT_NAME]
    for variable, environment_name in REQUIRED_BINDINGS.items():
        binding_args.extend(["--set", f"{variable}={required(environment_name)}"])
    run(*binding_args)
    wait_until_ready()
    run("attach", MOUNT_NAME, str(workspace))

    print(f"Stash mount {MOUNT_NAME!r} is ready and attached to {workspace}")


if __name__ == "__main__":
    prepare()
