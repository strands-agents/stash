"""Prepare the session-scoped Stash mount used by the Strands agent."""

from __future__ import annotations

import json
import os
import re
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

MOUNT_NAME = "research"
SESSION_ID = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_-]{32,99}$")
REQUIRED_BINDINGS = {
    "memoryArn": "STASH_MEMORY_ARN",
    "actorId": "STASH_ACTOR_ID",
    "gatewayUrl": "STASH_GATEWAY_URL",
    "gatewayTarget": "STASH_GATEWAY_TARGET",
}


@dataclass(frozen=True)
class PreparedStash:
    config_path: str
    mount_name: str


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


def status_field(output: str, name: str) -> str | None:
    for line in output.splitlines():
        key, separator, value = line.strip().partition(":")
        if separator and key == name:
            return value.strip()
    return None


def render_config(template: str, mount_point: Path) -> str:
    return template.replace(
        '"__RUNTIME_MOUNT_POINT__"',
        json.dumps(str(mount_point)),
    )


def wait_until_ready(timeout_seconds: float = 180) -> Path:
    deadline = time.monotonic() + timeout_seconds
    latest = ""
    while time.monotonic() < deadline:
        completed = run("status", MOUNT_NAME)
        latest = completed.stdout + completed.stderr
        state = status_field(latest, "state")
        if state == "ready":
            mount_point = status_field(latest, "mount_point")
            if mount_point is None:
                raise RuntimeError(
                    f"Stash reported a ready mount without a mount_point:\n{latest.strip()}"
                )
            resolved = Path(mount_point)
            if not resolved.is_absolute():
                raise RuntimeError(
                    f"Stash reported a non-absolute mount_point: {mount_point}"
                )
            return resolved
        if state == "failed":
            raise RuntimeError(f"Stash mount failed to start:\n{latest.strip()}")
        time.sleep(2)
    raise TimeoutError(f"Stash mount did not become ready:\n{latest.strip()}")


def prepare(session_id: str) -> PreparedStash:
    if not SESSION_ID.fullmatch(session_id):
        raise ValueError("Runtime session ID is not valid for Stash")

    storage_prefix = Path(
        os.environ.get("STASH_STORAGE_PREFIX", "/mnt/s3files/stash")
    )
    if not storage_prefix.parent.is_dir():
        raise RuntimeError(
            f"the mounted storage parent does not exist: {storage_prefix.parent}"
        )
    storage_prefix.mkdir(mode=0o700, exist_ok=True)
    os.environ["STASH_STORAGE_PREFIX"] = str(storage_prefix)
    mount_point = storage_prefix / "sessions" / session_id / "mounts" / MOUNT_NAME

    template = Path(
        os.environ.get(
            "STASH_CONFIG_TEMPLATE",
            "/opt/stash-runtime/stash.template.toml",
        )
    )
    text = template.read_text(encoding="utf-8")
    config = Path("/tmp") / f"stash-{session_id}.toml"
    config.write_text(
        render_config(text, mount_point),
        encoding="utf-8",
    )
    config.chmod(0o600)

    run("create", MOUNT_NAME, "--session-id", session_id, "--config", str(config))
    binding_args: list[str] = ["bind", MOUNT_NAME]
    for variable, environment_name in REQUIRED_BINDINGS.items():
        binding_args.extend(["--set", f"{variable}={required(environment_name)}"])
    run(*binding_args)
    resolved_mount_point = wait_until_ready()
    config.write_text(
        render_config(text, resolved_mount_point),
        encoding="utf-8",
    )
    config.chmod(0o600)
    return PreparedStash(config_path=str(config), mount_name=MOUNT_NAME)
