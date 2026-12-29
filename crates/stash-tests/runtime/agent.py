"""Minimal AgentCore Runtime receiver used only by Stash integration tests."""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import threading
import time
import traceback
from collections.abc import AsyncGenerator
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import boto3
from bedrock_agentcore.runtime import BedrockAgentCoreApp, RequestContext
from deepagents.backends import CompositeBackend, StateBackend
from deepagents.middleware.filesystem import FilesystemMiddleware
from langchain.agents import create_agent
from langchain_core.language_models.chat_models import BaseChatModel
from langchain_core.messages import (
    AIMessage,
    BaseMessage,
    HumanMessage,
    SystemMessage,
    ToolMessage,
)
from langchain_core.outputs import ChatGeneration, ChatResult
from langgraph.checkpoint.memory import InMemorySaver
from pydantic import PrivateAttr
from stash_langgraph import LangGraphStash
from stash_strands import StrandsStash
from strands import Agent
from strands.models.model import Model

app = BedrockAgentCoreApp()

STASH = os.environ.get("STASH_BIN", "/opt/stash/bin/stash")
CONFIG_TEMPLATE = Path(
    os.environ.get("STASH_CONFIG_TEMPLATE", "/opt/stash-test/stash.toml")
)
CONFIG = Path(os.environ.get("STASH_CONFIG", "/tmp/stash-runtime.toml"))
MEMORY_ARN = os.environ["STASH_TEST_MEMORY_ARN"]
STORAGE_PREFIX = Path(os.environ.get("STASH_STORAGE_PREFIX", "/tmp/stash-no-storage"))
MOUNT_NAME = "runtime"
ACTOR = "stash-runtime-e2e"
SEARCH_PATH = "/agentcore-memory/runtime-memory/actor/ci_reader/searchtest/*"
WEB_SEARCH_PATH = "/gateway/web-search/runtime-jwt-web/*"
S3FS_BUCKET = os.environ.get("STASH_TEST_S3FS_BUCKET")
MOUNT_READY_TIMEOUT_SECONDS = 60
AUTH_PROBES = os.environ.get("STASH_TEST_RUNTIME_AUTH_PROBES") == "1"
RUNTIME_CUSTOM_HEADER_PREFIX = "x-amzn-bedrock-agentcore-runtime-custom-"
REQUEST_HEADER_NAME = "x-stash-runtime-test"
GATEWAY_TOKEN_HEADER_NAME = "x-stash-runtime-gateway-token"
AUTH_ROOT = Path("/tmp/stash-runtime-auth")
HEADER_PROBE_PORT = 8765
probe_expectation_lock = threading.Lock()
probe_expectation: tuple[str, str, str] | None = None

STORAGE_PREFIX.mkdir(parents=True, exist_ok=True)
config_text = CONFIG_TEMPLATE.read_text(encoding="utf-8")
if config_text.count("__MEMORY_ARN__") != 1:
    raise RuntimeError("Runtime test config must contain exactly one __MEMORY_ARN__")
config_text = config_text.replace("__MEMORY_ARN__", MEMORY_ARN)
if AUTH_PROBES:
    gateway_url = os.environ["STASH_TEST_JWT_GATEWAY_URL"]
    gateway_target = os.environ["STASH_TEST_JWT_GATEWAY_TARGET"]
    if config_text.count("__JWT_GATEWAY_URL__") != 1:
        raise RuntimeError("Runtime test config must contain exactly one __JWT_GATEWAY_URL__")
    if config_text.count("__JWT_GATEWAY_TARGET__") != 1:
        raise RuntimeError(
            "Runtime test config must contain exactly one __JWT_GATEWAY_TARGET__"
        )
    config_text = config_text.replace("__JWT_GATEWAY_URL__", gateway_url)
    config_text = config_text.replace("__JWT_GATEWAY_TARGET__", gateway_target)
else:
    before, marker, remainder = config_text.partition("# BEGIN_RUNTIME_AUTH_PROBES")
    if not marker:
        raise RuntimeError("Runtime auth-probe config start marker is missing")
    _, marker, after = remainder.partition("# END_RUNTIME_AUTH_PROBES")
    if not marker:
        raise RuntimeError("Runtime auth-probe config end marker is missing")
    config_text = before.rstrip() + "\n" + after.lstrip()
CONFIG.write_text(config_text, encoding="utf-8")


class RuntimeAnswerModel(Model):
    """Return one deterministic turn without calling a model provider."""

    def update_config(self, **model_config: Any) -> None:
        return None

    def get_config(self) -> dict[str, Any]:
        return {}

    async def structured_output(
        self,
        output_model: Any,
        prompt: Any,
        system_prompt: Any = None,
        **kwargs: Any,
    ) -> AsyncGenerator[dict[str, Any], None]:
        raise AssertionError("the Runtime Strands probe does not use structured output")
        yield {}

    async def stream(
        self,
        messages: Any,
        tool_specs: Any = None,
        system_prompt: Any = None,
        **kwargs: Any,
    ) -> AsyncGenerator[dict[str, Any], None]:
        for event in (
            {"messageStart": {"role": "assistant"}},
            {"contentBlockDelta": {"delta": {"text": "Recorded."}}},
            {"contentBlockStop": {}},
            {"messageStop": {"stopReason": "end_turn"}},
        ):
            yield event


class RuntimeLangGraphModel(BaseChatModel):
    """Exercise Stash's LangGraph tools without calling a model provider."""

    _memory_file: str = PrivateAttr()
    _marker: str = PrivateAttr()
    _tools: list[str] = PrivateAttr(default_factory=list)
    _snapshots: list[list[BaseMessage]] = PrivateAttr(default_factory=list)

    def __init__(self, memory_file: str, marker: str) -> None:
        super().__init__()
        self._memory_file = memory_file
        self._marker = marker

    @property
    def _llm_type(self) -> str:
        return "stash-runtime-langgraph-test"

    def bind_tools(
        self,
        tools: Any,
        *,
        tool_choice: Any = None,
        **kwargs: Any,
    ) -> "RuntimeLangGraphModel":
        del tool_choice, kwargs
        self._tools = [tool.name for tool in tools]
        return self

    def _generate(
        self,
        messages: list[BaseMessage],
        stop: list[str] | None = None,
        run_manager: Any = None,
        **kwargs: Any,
    ) -> ChatResult:
        del stop, run_manager, kwargs
        self._snapshots.append(list(messages))
        human_index = next(
            index
            for index in range(len(messages) - 1, -1, -1)
            if isinstance(messages[index], HumanMessage)
        )
        results = [
            message
            for message in messages[human_index:]
            if isinstance(message, ToolMessage)
        ]
        calls: list[tuple[str, dict[str, Any]]] = [
            ("stash_status", {}),
            ("read_file", {"file_path": self._memory_file}),
            (
                "stash_search",
                {
                    "query": "which locker holds the spare lamp of the north pier lighthouse",
                    "path": [SEARCH_PATH],
                    "top_k": 10,
                },
            ),
            ("stash_list_tools", {"source": "runtime-header-probe"}),
            (
                "stash_call_tool",
                {
                    "address": "runtime-header-probe/echo_runtime_header",
                    "arguments": {},
                },
            ),
            (
                "stash_search",
                {
                    "query": "Amazon Bedrock AgentCore Runtime",
                    "path": [WEB_SEARCH_PATH],
                    "top_k": 3,
                },
            ),
            (
                "stash_save_note",
                {
                    "topic": "Runtime LangGraph checkpoint",
                    "body": f"## Key facts\n- Runtime LangGraph marker {self._marker}.\n",
                },
            ),
        ]
        if len(results) < len(calls):
            name, arguments = calls[len(results)]
            message = AIMessage(
                content="",
                id=f"langgraph-tool-{len(self._snapshots)}-{len(results)}",
                tool_calls=[
                    {
                        "name": name,
                        "args": arguments,
                        "id": f"langgraph-call-{len(self._snapshots)}-{len(results)}",
                        "type": "tool_call",
                    }
                ],
            )
        else:
            message = AIMessage(
                content=f"Recorded Runtime LangGraph marker {self._marker}.",
                id=f"langgraph-final-{len(self._snapshots)}",
            )
        return ChatResult(generations=[ChatGeneration(message=message)])


def request_header(context: RequestContext, name: str) -> str | None:
    """Read one Runtime-allowlisted header from the SDK's request context."""
    wanted = name.lower()
    forwarded = f"{RUNTIME_CUSTOM_HEADER_PREFIX}{wanted}"
    for header_name, value in (context.request_headers or {}).items():
        if header_name.lower() in {wanted, forwarded}:
            return value
    return None


def atomic_write_secret(path: Path, value: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.parent.chmod(0o700)
    temporary = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    try:
        temporary.write_text(value, encoding="utf-8")
        temporary.chmod(0o600)
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


class HeaderProbeHandler(BaseHTTPRequestHandler):
    """Small MCP server that checks the credentials Stash sent."""

    protocol_version = "HTTP/1.1"

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        message = json.loads(self.rfile.read(length) or b"{}")
        request_id = message.get("id")
        if request_id is None:
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        method = message.get("method")
        if method == "initialize":
            result: dict[str, Any] = {
                "protocolVersion": message.get("params", {}).get(
                    "protocolVersion", "2025-06-18"
                ),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "stash-runtime-header-probe", "version": "1"},
            }
        elif method == "tools/list":
            result = {
                "tools": [
                    {
                        "name": "echo_runtime_header",
                        "description": "Returns the request header received from Stash.",
                        "inputSchema": {"type": "object", "properties": {}},
                    }
                ]
            }
        elif method == "tools/call":
            with probe_expectation_lock:
                expected = probe_expectation
            if expected is None:
                self.send_error(503, "the credential expectation is not set")
                return
            phase, expected_header, expected_token = expected
            header_matches = (
                self.headers.get("X-Stash-Downstream-Test") == expected_header
            )
            bearer_matches = (
                self.headers.get("Authorization") == f"Bearer {expected_token}"
            )
            result = {
                "content": [
                    {
                        "type": "text",
                        "text": (
                            f"phase={phase} header={'match' if header_matches else 'mismatch'} "
                            f"bearer={'match' if bearer_matches else 'mismatch'}"
                        ),
                    }
                ],
                "isError": not (header_matches and bearer_matches),
            }
        else:
            self.send_error(400, f"unsupported MCP method {method!r}")
            return

        response = json.dumps(
            {"jsonrpc": "2.0", "id": request_id, "result": result}
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)

    def log_message(self, format: str, *args: Any) -> None:
        return


def start_header_probe() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", HEADER_PROBE_PORT), HeaderProbeHandler)
    threading.Thread(
        target=server.serve_forever,
        name="stash-runtime-header-probe",
        daemon=True,
    ).start()


if AUTH_PROBES:
    start_header_probe()


def run(*args: str, stdin: dict[str, Any] | None = None) -> dict[str, Any]:
    result = subprocess.run(
        [STASH, *args],
        input=None if stdin is None else json.dumps(stdin),
        text=True,
        capture_output=True,
        check=False,
        timeout=180,
    )
    return {
        "code": result.returncode,
        "output": (result.stdout + result.stderr).strip(),
    }


def create_mount(name: str, session_id: str) -> dict[str, Any]:
    # A stopped Runtime can leave a remote filesystem lock visible until the
    # storage lease is revoked. Retry only the CLI's explicit transient
    # restoration result, with a bound long enough for that lease recovery.
    deadline = time.monotonic() + 120
    attempts = 0
    while True:
        attempts += 1
        result = run(
            "create",
            name,
            "--session-id",
            session_id,
            "--config",
            str(CONFIG),
        )
        if result["code"] == 0:
            if attempts > 1:
                result["output"] = (
                    f"create recovered after {attempts} attempts\n{result['output']}"
                ).strip()
            return result
        if (
            "daemon may still be starting or restoring its mounts; retry the command"
            not in result["output"]
            or time.monotonic() >= deadline
        ):
            return result
        time.sleep(5)


def await_mount_ready(name: str) -> dict[str, Any]:
    """Wait for an asynchronously started mount to begin serving commands."""
    deadline = time.monotonic() + MOUNT_READY_TIMEOUT_SECONDS
    status = run("status", name)
    while True:
        lines = {line.strip() for line in status["output"].splitlines()}
        if status["code"] == 0 and "state: ready" in lines:
            return status
        if "state: failed" in lines:
            return {
                "code": 1,
                "output": f'mount "{name}" failed while starting:\n{status["output"]}',
            }
        if time.monotonic() >= deadline:
            return {
                "code": 1,
                "output": (
                    f'mount "{name}" was not ready after '
                    f"{MOUNT_READY_TIMEOUT_SECONDS}s:\n{status['output']}"
                ),
            }
        time.sleep(1)
        status = run("status", name)


def await_mount_after(
    name: str,
    prerequisites: list[dict[str, Any]],
) -> dict[str, Any]:
    if any(command["code"] != 0 for command in prerequisites):
        return {
            "code": 1,
            "output": f'mount "{name}" did not start because create or bind failed',
        }
    return await_mount_ready(name)


def seed_daily_logs(directory: Path) -> None:
    directory.mkdir(parents=True, mode=0o700, exist_ok=True)
    directory.chmod(0o700)
    directory.parent.chmod(0o700)
    today = datetime.now(timezone.utc).date()
    for age in range(15):
        day = today - timedelta(days=age)
        (directory / f"{day:%Y-%m-%d}.log").write_text(
            "old daily log\n", encoding="utf-8"
        )


def prepare_daemon_log_rollover(session_root: Path) -> None:
    seed_daily_logs(session_root / ".stash" / "logs" / "daemon")


def prepare_search_log_rollover(session_root: Path) -> None:
    seed_daily_logs(
        session_root / ".stash" / "mounts" / MOUNT_NAME / "logs" / "search"
    )


def path_diagnostic(path: Path) -> dict[str, Any]:
    try:
        metadata = path.lstat()
    except OSError as error:
        return {
            "path": str(path),
            "error": f"{type(error).__name__}: {error}",
        }
    return {
        "path": str(path),
        "kind": (
            "directory"
            if path.is_dir()
            else "file"
            if path.is_file()
            else "other"
        ),
        "uid": metadata.st_uid,
        "gid": metadata.st_gid,
        "mode": f"{metadata.st_mode & 0o777:#05o}",
        "bytes": metadata.st_size,
    }


def daemon_diagnostic(session_root: Path) -> dict[str, Any]:
    home = session_root / ".stash"
    pid_file = home / "daemon.pid"
    diagnostic: dict[str, Any] = {
        "euid": os.geteuid(),
        "egid": os.getegid(),
        "paths": [
            path_diagnostic(home),
            path_diagnostic(home / "logs"),
            path_diagnostic(home / "logs" / "daemon"),
        ],
    }
    try:
        pid = int(pid_file.read_text(encoding="utf-8").strip())
    except (OSError, ValueError) as error:
        diagnostic["pid_error"] = f"{type(error).__name__}: {error}"
        return diagnostic

    diagnostic["pid"] = pid
    for fd in (1, 2):
        try:
            diagnostic[f"fd_{fd}"] = os.readlink(f"/proc/{pid}/fd/{fd}")
        except OSError as error:
            diagnostic[f"fd_{fd}_error"] = f"{type(error).__name__}: {error}"
    return diagnostic


def inspect_daemon_log_rollover(
    session_root: Path, diagnostics: dict[str, Any]
) -> tuple[dict[str, Any], bool]:
    directory = session_root / ".stash" / "logs" / "daemon"
    active = directory / f"{datetime.now(timezone.utc):%Y-%m-%d}.log"
    deadline = time.monotonic() + 30
    while True:
        active_text = (
            active.read_text(encoding="utf-8") if active.is_file() else ""
        )
        files = list(directory.glob("*.log"))
        if len(files) == 14 and "daemon listening" in active_text:
            break
        if time.monotonic() >= deadline:
            break
        time.sleep(1)

    active_size = active.stat().st_size if active.is_file() else -1
    active_text = active.read_text(encoding="utf-8") if active_size >= 0 else ""
    files = list(directory.glob("*.log"))
    healthy = (
        len(files) == 14
        and active_size > 0
        and "daemon listening" in active_text
    )
    output = (
        f"active_bytes={active_size} "
        f"retained_files={len(files)} "
        f"active_has_daemon_listening={'daemon listening' in active_text} "
        f"diagnostics={json.dumps(diagnostics, sort_keys=True)}"
    )
    return {"code": 0 if healthy else 1, "output": output}, healthy


def inspect_search_log_rollover(session_root: Path) -> tuple[dict[str, Any], bool]:
    directory = (
        session_root / ".stash" / "mounts" / MOUNT_NAME / "logs" / "search"
    )
    active = directory / f"{datetime.now(timezone.utc):%Y-%m-%d}.log"
    active_size = active.stat().st_size if active.is_file() else -1
    active_text = active.read_text(encoding="utf-8") if active_size >= 0 else ""
    files = list(directory.glob("*.log"))
    healthy = (
        len(files) == 14
        and active_size > 0
        and "spare lamp of the north pier lighthouse" in active_text
    )
    output = (
        f"active_bytes={active_size} "
        f"retained_files={len(files)} "
        f"active_has_query={'spare lamp of the north pier lighthouse' in active_text}"
    )
    return {"code": 0 if healthy else 1, "output": output}, healthy


def metric_line(name: str, timestamp: datetime) -> str:
    timestamp_ns = int(timestamp.timestamp() * 1_000_000_000)
    snapshot = {
        "resourceMetrics": [
            {
                "scopeMetrics": [
                    {
                        "metrics": [
                            {
                                "name": name,
                                "sum": {
                                    "dataPoints": [
                                        {
                                            "timeUnixNano": str(timestamp_ns),
                                            "asInt": "1",
                                        }
                                    ],
                                    "aggregationTemporality": 1,
                                    "isMonotonic": True,
                                },
                            }
                        ]
                    }
                ]
            }
        ]
    }
    return json.dumps(snapshot, separators=(",", ":")) + "\n"


def probe_observability_retention(
    session_root: Path, session_id: str
) -> tuple[dict[str, dict[str, Any]], dict[str, bool], dict[str, Any]]:
    diagnostics = {"before_stop": daemon_diagnostic(session_root)}
    commands = {"retention_daemon_stop": run("daemon", "stop")}
    facts: dict[str, bool] = {}
    if commands["retention_daemon_stop"]["code"] != 0:
        return commands, facts, commands["retention_daemon_stop"]

    # Seed only after Stash has created and validated its private output
    # directories. Creating those directories from Python can report different
    # permission metadata on distributed filesystems than creating them through
    # Stash itself.
    prepare_daemon_log_rollover(session_root)
    prepare_search_log_rollover(session_root)
    diagnostics["after_seed"] = daemon_diagnostic(session_root)
    metrics = session_root / ".stash" / "mounts" / MOUNT_NAME / "metrics" / "metrics.jsonl"
    now = datetime.now(timezone.utc)
    with metrics.open("a", encoding="utf-8") as output:
        output.write(metric_line("stash.runtime.expired", now - timedelta(days=15)))
        output.write(metric_line("stash.runtime.retained", now - timedelta(days=1)))
    compacted = metrics.with_name(f"{metrics.name}.compacted")
    compacted.write_text(
        str(int((now - timedelta(days=2)).timestamp())),
        encoding="utf-8",
    )

    commands["retention_runtime_create"] = create_mount(MOUNT_NAME, session_id)
    status = await_mount_after(MOUNT_NAME, [commands["retention_runtime_create"]])
    commands["retention_status"] = status
    diagnostics["after_start"] = daemon_diagnostic(session_root)
    commands["retention_search"] = search_mount(MOUNT_NAME, status)
    commands["daemon_log_rollover"], facts["daemon_log_rotated"] = (
        inspect_daemon_log_rollover(session_root, diagnostics)
    )
    commands["search_log_rollover"], facts["search_log_rotated"] = (
        inspect_search_log_rollover(session_root)
    )
    deadline = time.monotonic() + 90
    while True:
        text = metrics.read_text(encoding="utf-8") if metrics.is_file() else ""
        if (
            "stash.runtime.expired" not in text
            and "stash.runtime.retained" in text
        ):
            break
        if time.monotonic() >= deadline:
            break
        time.sleep(1)
    facts["expired_metrics_removed"] = "stash.runtime.expired" not in text
    facts["recent_metrics_retained"] = "stash.runtime.retained" in text
    facts["metrics_remain_canonical"] = metrics.is_file() and len(
        list(metrics.parent.glob("*.jsonl"))
    ) == 1
    commands["metrics_retention"] = {
        "code": (
            0
            if all(
                facts[name]
                for name in [
                    "expired_metrics_removed",
                    "recent_metrics_retained",
                    "metrics_remain_canonical",
                ]
            )
            else 1
        ),
        "output": (
            f"bytes={len(text.encode('utf-8'))} "
            f"expired_removed={facts['expired_metrics_removed']} "
            f"recent_retained={facts['recent_metrics_retained']} "
            f"canonical={facts['metrics_remain_canonical']}"
        ),
    }
    return commands, facts, status


def search_mount(name: str, status: dict[str, Any]) -> dict[str, Any]:
    if status["code"] != 0:
        return {
            "code": 1,
            "output": f'search skipped because mount "{name}" was not ready',
        }
    return run(
        "search",
        name,
        "which locker holds the spare lamp of the north pier lighthouse",
        "--path",
        SEARCH_PATH,
        "--json",
    )


def set_probe_expectation(phase: str, header: str, token: str) -> None:
    global probe_expectation
    with probe_expectation_lock:
        probe_expectation = (phase, header, token)


def probe_forwarded_credentials(
    name: str,
    status: dict[str, Any],
    auth_directory: Path,
    daemon_pid_path: Path,
) -> dict[str, Any]:
    if status["code"] != 0:
        return {
            "code": 1,
            "output": f'credential probe skipped because mount "{name}" was not ready',
        }
    header_path = auth_directory / "request-header"
    token_path = auth_directory / "gateway-token"
    original_header = header_path.read_text(encoding="utf-8")
    original_token = token_path.read_text(encoding="utf-8")
    rotated_header = f"stash-runtime-rotated-header-{time.time_ns()}"
    rotated_token = f"stash-runtime-rotated-token-{time.time_ns()}"
    daemon_before = daemon_pid_path.read_text(encoding="utf-8").strip()
    calls: list[tuple[str, dict[str, Any]]] = []

    def call(phase: str) -> None:
        calls.append(
            (
                phase,
                run(
                    "tool",
                    "call",
                    name,
                    "runtime-header-probe/echo_runtime_header",
                    "--input",
                    "{}",
                ),
            )
        )

    try:
        set_probe_expectation("A", original_header, original_token)
        call("A1")
        call("A2")
        atomic_write_secret(header_path, rotated_header)
        atomic_write_secret(token_path, rotated_token)
        set_probe_expectation("B", rotated_header, rotated_token)
        call("B1")
        call("B2")
    finally:
        atomic_write_secret(header_path, original_header)
        atomic_write_secret(token_path, original_token)
        set_probe_expectation("A", original_header, original_token)

    daemon_after = daemon_pid_path.read_text(encoding="utf-8").strip()
    failures = [
        f"{phase}: code={result['code']} output={result['output']}"
        for phase, result in calls
        if result["code"] != 0
        or f"phase={phase[0]} header=match bearer=match" not in result["output"]
    ]
    if daemon_before != daemon_after:
        failures.append(f"daemon changed from {daemon_before} to {daemon_after}")
    output = "\n".join(
        f"{phase}: {result['output']}" for phase, result in calls
    )
    if failures:
        output = f"{output}\nfailures:\n" + "\n".join(failures)
    return {"code": 1 if failures else 0, "output": output}


def probe_mcp_server(
    name: str,
    status: dict[str, Any],
) -> tuple[dict[str, Any], dict[str, bool]]:
    """Exercise ``stash mcp`` as a real stdio JSON-RPC server."""
    facts = {
        "mcp_initialized": False,
        "mcp_lists_search": False,
        "mcp_search_found_fixture": False,
    }
    if status["code"] != 0:
        return (
            {
                "code": 1,
                "output": f'MCP probe skipped because mount "{name}" was not ready',
            },
            facts,
        )

    messages = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "stash-runtime-test", "version": "1"},
            },
        },
        {
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {},
        },
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {},
        },
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "search",
                "arguments": {
                    "query": (
                        "which locker holds the spare lamp of the north pier lighthouse"
                    ),
                    "path": [SEARCH_PATH],
                    "top_k": 10,
                },
            },
        },
    ]
    print(f'Runtime test: probing "stash mcp {name}" over stdin/stdout', flush=True)
    result = subprocess.run(
        [STASH, "mcp", name],
        input="".join(f"{json.dumps(message)}\n" for message in messages),
        text=True,
        capture_output=True,
        check=False,
        timeout=180,
    )
    output = (result.stdout + result.stderr).strip()
    responses: dict[int, dict[str, Any]] = {}
    parse_errors: list[str] = []
    for line in result.stdout.splitlines():
        try:
            response = json.loads(line)
        except json.JSONDecodeError as error:
            parse_errors.append(f"{error}: {line[:200]}")
            continue
        response_id = response.get("id")
        if isinstance(response_id, int):
            responses[response_id] = response

    initialized = responses.get(1, {}).get("result", {})
    facts["mcp_initialized"] = (
        initialized.get("protocolVersion") == "2025-06-18"
        and initialized.get("serverInfo", {}).get("name") == "stash"
    )
    listed = responses.get(2, {}).get("result", {}).get("tools", [])
    facts["mcp_lists_search"] = any(
        isinstance(tool, dict) and tool.get("name") == "search" for tool in listed
    )
    content = responses.get(3, {}).get("result", {}).get("content", [])
    facts["mcp_search_found_fixture"] = any(
        isinstance(block, dict)
        and block.get("type") == "text"
        and "tessik" in str(block.get("text", "")).lower()
        for block in content
    )
    missing = sorted({1, 2, 3} - responses.keys())
    code = result.returncode
    if missing or parse_errors:
        code = 1
        output = (
            f"{output}\nmissing response ids: {missing}\n"
            f"unparseable stdout lines: {parse_errors}"
        ).strip()
    return {"code": code, "output": output}, facts


def probe_strands_manager(
    session_id: str,
    session_root: Path,
    marker: str,
) -> tuple[dict[str, Any], dict[str, bool]]:
    """Exercise the repository's Strands manager against the served mount."""
    projection = session_root / "mounts" / MOUNT_NAME
    manager_config = Path("/tmp") / f"stash-strands-{session_id}.toml"
    manager_config.write_text(
        f"mount_point = {json.dumps(str(projection))}\n"
        + CONFIG.read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    facts = {
        "strands_context_loaded": False,
        "strands_mcp_search_registered": False,
        "strands_mcp_search_invoked": False,
        "strands_search_found_fixture": False,
        "strands_save_note_registered": False,
        "strands_note_saved": False,
        "strands_turn_completed": False,
    }
    agent: Agent | None = None
    try:
        manager = StrandsStash(
            config_path=str(manager_config),
            session_id=session_id,
            mount_name=MOUNT_NAME,
            command=STASH,
            run_id=f"runtime-{marker}",
            timeout_seconds=180,
        )
        agent = Agent(
            model=RuntimeAnswerModel(),
            system_prompt="Use durable context when it helps.",
            memory_manager=manager,
            callback_handler=None,
        )
        tool_names = sorted(agent.tool_names)
        facts["strands_context_loaded"] = (
            "BEGIN strands-stash" in str(agent.system_prompt_content)
        )
        facts["strands_mcp_search_registered"] = "search" in tool_names
        facts["strands_save_note_registered"] = "save_note" in tool_names

        tool_search = agent.tool.search(
            query="which locker holds the spare lamp of the north pier lighthouse",
            path=[SEARCH_PATH],
            top_k=10,
            record_direct_tool_call=False,
        )
        facts["strands_mcp_search_invoked"] = "tessik" in json.dumps(
            tool_search,
            default=str,
        ).lower()

        entries = asyncio.run(
            manager.store.search(
                "which locker holds the spare lamp of the north pier lighthouse"
            )
        )
        facts["strands_search_found_fixture"] = any(
            "tessik" in entry.content.lower() for entry in entries
        )
        note_marker = f"Runtime Strands note {marker}"
        agent.tool.save_note(
            topic="Runtime checkpoint",
            body=f"## Key facts\n- {note_marker}\n",
            record_direct_tool_call=False,
        )
        note = (
            projection
            / "local"
            / "memories"
            / session_id
            / "runtime-checkpoint.md"
        )
        facts["strands_note_saved"] = (
            note.is_file()
            and note_marker in note.read_text(encoding="utf-8")
        )
        asyncio.run(
            agent.invoke_async(
                f"Remember the Runtime Strands SDK marker {marker}."
            )
        )
        asyncio.run(manager.flush())
        facts["strands_turn_completed"] = True
        failed = [name for name, passed in facts.items() if not passed]
        return {
            "code": 1 if failed else 0,
            "output": (
                f"tool_names={tool_names} search_entries={len(entries)} "
                f"failed={failed}"
            ),
        }, facts
    except Exception:
        return {
            "code": 1,
            "output": traceback.format_exc(),
        }, {
            "strands_context_loaded": False,
            "strands_mcp_search_registered": False,
            "strands_mcp_search_invoked": False,
            "strands_search_found_fixture": False,
            "strands_save_note_registered": False,
            "strands_note_saved": False,
            "strands_turn_completed": False,
        }
    finally:
        if agent is not None:
            agent.cleanup()
        manager_config.unlink(missing_ok=True)


def probe_langgraph_manager(
    session_id: str,
    session_root: Path,
    marker: str,
    auth_directory: Path,
) -> tuple[dict[str, Any], dict[str, bool]]:
    """Exercise LangGraph middleware against the Runtime-served Stash projection."""
    projection = session_root / "mounts" / MOUNT_NAME
    facts = {
        "langgraph_context_loaded": False,
        "langgraph_context_uses_virtual_mount": False,
        "langgraph_context_hides_physical_mount": False,
        "langgraph_filesystem_read": False,
        "langgraph_search_found_fixture": False,
        "langgraph_mcp_tools_listed": False,
        "langgraph_mcp_tool_invoked": False,
        "langgraph_web_search_completed": False,
        "langgraph_note_saved": False,
        "langgraph_turn_completed": False,
        "langgraph_checkpoint_restored": False,
    }
    try:
        seeded = next(
            path
            for path in projection.rglob("*.md")
            if "tessik" in path.read_text(encoding="utf-8").lower()
        )
        virtual_file = "/context/" + seeded.relative_to(projection).as_posix()
        header = (auth_directory / "request-header").read_text(encoding="utf-8")
        token = (auth_directory / "gateway-token").read_text(encoding="utf-8")
        set_probe_expectation("L", header, token)

        integration = LangGraphStash(
            mount_name=MOUNT_NAME,
            virtual_workspace_root="/context",
            command=STASH,
        )
        model = RuntimeLangGraphModel(virtual_file, marker)
        backend = CompositeBackend(
            default=StateBackend(),
            routes={"/context/": integration.backend},
        )
        agent = create_agent(
            model,
            middleware=[FilesystemMiddleware(backend=backend), integration],
            checkpointer=InMemorySaver(),
        )
        config = {"configurable": {"thread_id": session_id}}
        first = agent.invoke(
            {
                "messages": [
                    HumanMessage(
                        f"Verify and remember Runtime LangGraph marker {marker}.",
                        id="runtime-langgraph-first",
                    )
                ]
            },
            config=config,
        )
        second = agent.invoke(
            {
                "messages": [
                    HumanMessage(
                        f"Confirm Runtime LangGraph marker {marker} again.",
                        id="runtime-langgraph-second",
                    )
                ]
            },
            config=config,
        )
        results = [
            str(message.content)
            for invocation in (first, second)
            for message in invocation["messages"]
            if isinstance(message, ToolMessage)
        ]
        stash_contexts = [
            str(message.content)
            for snapshot in model._snapshots
            for message in snapshot
            if isinstance(message, SystemMessage)
            and "BEGIN strands-stash" in str(message.content)
        ]
        facts["langgraph_context_loaded"] = bool(stash_contexts)
        facts["langgraph_context_uses_virtual_mount"] = any(
            "/context" in context for context in stash_contexts
        )
        facts["langgraph_context_hides_physical_mount"] = bool(
            stash_contexts
        ) and all(str(projection) not in context for context in stash_contexts)
        facts["langgraph_filesystem_read"] = any(
            "tessik" in result.lower() for result in results
        )
        facts["langgraph_search_found_fixture"] = any(
            '"version":1' in result and "tessik" in result.lower() for result in results
        )
        facts["langgraph_mcp_tools_listed"] = any(
            "runtime-header-probe/echo_runtime_header" in result for result in results
        )
        facts["langgraph_mcp_tool_invoked"] = any(
            "phase=L header=match bearer=match" in result for result in results
        )
        facts["langgraph_web_search_completed"] = any(
            '"version":1' in result
            and "/context/gateway/web-search/runtime-jwt-web/*" in result
            and '"hits":[' in result
            for result in results
        )
        note = (
            projection
            / "local"
            / "memories"
            / session_id
            / "runtime-langgraph-checkpoint.md"
        )
        facts["langgraph_note_saved"] = note.is_file() and marker in note.read_text(
            encoding="utf-8"
        )
        facts["langgraph_turn_completed"] = marker in str(
            first["messages"][-1].content
        ) and marker in str(second["messages"][-1].content)
        facts["langgraph_checkpoint_restored"] = any(
            message.id == "runtime-langgraph-first" for message in model._snapshots[-1]
        )
        failed = [name for name, passed in facts.items() if not passed]
        return {
            "code": 1 if failed else 0,
            "output": f"tools={sorted(model._tools)} failed={failed}",
        }, facts
    except Exception:
        return {"code": 1, "output": traceback.format_exc()}, facts


def files(root: Path) -> list[str]:
    if not root.is_dir():
        return []
    return sorted(
        str(path.relative_to(root))
        for path in root.rglob("*")
        if path.is_file() and not path.name.startswith(".stash")
    )[:100]


def write_claude_transcript(path: Path, marker: str) -> None:
    entries = [
        {
            "type": "user",
            "uuid": f"user-{marker}",
            "promptSource": "typed",
            "message": {
                "content": f"Remember the Runtime transcript marker {marker}."
            },
        },
        {
            "type": "assistant",
            "uuid": f"assistant-{marker}",
            "message": {
                "content": [
                    {
                        "type": "text",
                        "text": f"Recorded Runtime transcript marker {marker}.",
                    }
                ]
            },
        },
    ]
    path.write_text(
        "".join(f"{json.dumps(entry)}\n" for entry in entries),
        encoding="utf-8",
    )


def storage_mount(session_id: str) -> dict[str, Any] | None:
    if not S3FS_BUCKET:
        return None
    if STORAGE_PREFIX.stat().st_dev != STORAGE_PREFIX.parent.stat().st_dev:
        return {"code": 0, "output": f"{STORAGE_PREFIX} is already mounted"}

    prefix = f"sessions/{session_id}"
    session = boto3.Session()
    session.client(
        "s3",
        region_name=os.environ.get("AWS_REGION", "us-west-2"),
    ).put_object(
        Bucket=S3FS_BUCKET,
        Key=f"{prefix}/",
        Body=b"",
    )
    credentials = session.get_credentials()
    if credentials is None:
        return {
            "code": 1,
            "output": "Runtime execution-role credentials were unavailable",
        }
    frozen = credentials.get_frozen_credentials()
    if not frozen.token:
        return {
            "code": 1,
            "output": "Runtime execution-role credentials had no session token",
        }
    mount_environment = os.environ.copy()
    mount_environment["AWSACCESSKEYID"] = frozen.access_key
    mount_environment["AWSSECRETACCESSKEY"] = frozen.secret_key
    mount_environment["AWSSESSIONTOKEN"] = frozen.token

    result = subprocess.run(
        [
            "s3fs",
            f"{S3FS_BUCKET}:/{prefix}",
            str(STORAGE_PREFIX),
            "-o",
            "use_session_token",
            "-o",
            f"endpoint={os.environ.get('AWS_REGION', 'us-west-2')}",
            "-o",
            f"url=https://s3.{os.environ.get('AWS_REGION', 'us-west-2')}.amazonaws.com",
            "-o",
            "use_path_request_style",
            "-o",
            "umask=0077",
            "-o",
            "compat_dir",
        ],
        text=True,
        capture_output=True,
        check=False,
        timeout=60,
        env=mount_environment,
    )
    output = (result.stdout + result.stderr).strip()
    try:
        mounted = STORAGE_PREFIX.stat().st_dev != STORAGE_PREFIX.parent.stat().st_dev
    except OSError as error:
        return {
            "code": 1,
            "output": f"s3fs mount became unavailable: {error}",
        }
    if result.returncode == 0 and not mounted:
        return {
            "code": 1,
            "output": f"s3fs returned success but {STORAGE_PREFIX} is not mounted",
        }
    return {"code": result.returncode, "output": output}


@app.entrypoint
def invoke(payload: dict[str, Any], context: RequestContext) -> dict[str, Any]:
    runtime_session_id = getattr(context, "session_id", None)
    if not runtime_session_id:
        return {"error": "Runtime did not provide context.session_id"}
    session_id = payload.get("stash_session_id", runtime_session_id)
    if not isinstance(session_id, str) or not session_id:
        return {"error": "stash_session_id must be a non-empty string"}

    forwarded_header = None
    auth_directory = AUTH_ROOT / session_id
    if AUTH_PROBES:
        forwarded_header = request_header(context, REQUEST_HEADER_NAME)
        gateway_token = request_header(context, GATEWAY_TOKEN_HEADER_NAME)
        if not forwarded_header:
            raise ValueError(f"Runtime did not forward required header {REQUEST_HEADER_NAME}")
        if not gateway_token:
            raise ValueError(
                f"Runtime did not forward required header {GATEWAY_TOKEN_HEADER_NAME}"
            )
        atomic_write_secret(auth_directory / "request-header", forwarded_header)
        atomic_write_secret(auth_directory / "gateway-token", gateway_token)

    mounted = storage_mount(session_id)
    if mounted is not None and mounted["code"] != 0:
        return {
            "session_id": session_id,
            "durable_marker_before": False,
            "local_marker_before": False,
            "storage_mount": mounted,
            "create": {"code": 1, "output": "skipped after s3fs mount failure"},
            "bind": {"code": 1, "output": "skipped after s3fs mount failure"},
            "bind_again": {"code": 1, "output": "skipped after s3fs mount failure"},
            "status": {"code": 1, "output": "skipped after s3fs mount failure"},
            "search": {"code": 1, "output": "skipped after s3fs mount failure"},
            "ingest": None,
            "files": [],
        }

    session_root = STORAGE_PREFIX / "sessions" / session_id
    projection = session_root / "mounts" / MOUNT_NAME
    durable_marker = session_root / "runtime-e2e-marker"
    local_marker = Path("/tmp") / f"stash-runtime-e2e-{session_id}"
    durable_marker_before = durable_marker.exists()
    local_marker_before = local_marker.exists()

    create = create_mount(MOUNT_NAME, session_id)
    bind = run(
        "bind",
        MOUNT_NAME,
        "--set",
        f"actorId={ACTOR}",
    )
    bind_again = run(
        "bind",
        MOUNT_NAME,
        "--set",
        f"actorId={ACTOR}",
    )
    status = await_mount_after(MOUNT_NAME, [create, bind, bind_again])
    search = search_mount(MOUNT_NAME, status)
    commands: dict[str, dict[str, Any]] = {}
    facts: dict[str, bool] = {}
    file_sets: dict[str, list[str]] = {}

    if payload.get("log_rollover_probe"):
        retention_commands, retention_facts, status = (
            probe_observability_retention(session_root, session_id)
        )
        commands.update(retention_commands)
        facts.update(retention_facts)

    if payload.get("read_only_probe"):
        return {
            "session_id": session_id,
            "durable_marker_before": durable_marker_before,
            "local_marker_before": local_marker_before,
            "storage_mount": mounted,
            "create": create,
            "bind": bind,
            "bind_again": bind_again,
            "status": status,
            "search": search,
            "ingest": None,
            "files": files(projection),
            "commands": commands,
            "facts": facts,
            "file_sets": file_sets,
        }

    ingest = None
    marker = payload.get("write_back_marker")
    if marker:
        ingest = run(
            "hook",
            "--event",
            "ingest",
            "--source",
            "strands",
            "--name",
            MOUNT_NAME,
            stdin={
                "version": 1,
                "session_id": session_id,
                "batch_id": f"runtime-e2e-{marker}",
                "source": "runtime-e2e",
                "messages": [
                    {
                        "id": "user-1",
                        "role": "USER",
                        "content": f"Remember the Runtime write-back marker {marker}.",
                    },
                    {
                        "id": "assistant-1",
                        "role": "ASSISTANT",
                        "content": f"Recorded Runtime write-back marker {marker}.",
                    },
                ],
            },
        )

    if payload.get("canonical_s3"):
        secondary = "runtime-secondary"
        secondary_projection = session_root / "mounts" / secondary
        conflicting_session_id = str(payload["conflicting_session_id"])
        conflicting_root = STORAGE_PREFIX / "sessions" / conflicting_session_id

        commands["secondary_create"] = create_mount(secondary, session_id)
        commands["secondary_bind"] = run(
            "bind",
            secondary,
            "--set",
            f"actorId={ACTOR}",
        )
        commands["secondary_status"] = await_mount_after(
            secondary,
            [commands["secondary_create"], commands["secondary_bind"]],
        )
        commands["secondary_search"] = search_mount(
            secondary,
            commands["secondary_status"],
        )
        commands["mcp_stdio"], mcp_facts = probe_mcp_server(MOUNT_NAME, status)
        facts.update(mcp_facts)
        strands_marker = payload.get("strands_sdk_marker")
        if isinstance(strands_marker, str) and strands_marker:
            commands["strands_sdk"], strands_facts = probe_strands_manager(
                session_id,
                session_root,
                strands_marker,
            )
            facts.update(strands_facts)
        langgraph_marker = payload.get("langgraph_sdk_marker")
        if isinstance(langgraph_marker, str) and langgraph_marker:
            commands["langgraph_sdk"], langgraph_facts = probe_langgraph_manager(
                session_id,
                session_root,
                langgraph_marker,
                auth_directory,
            )
            facts.update(langgraph_facts)
        commands["credential_file_rotation"] = probe_forwarded_credentials(
            MOUNT_NAME,
            status,
            auth_directory,
            session_root / ".stash" / "daemon.pid",
        )
        facts["credential_files_reloaded_without_restart"] = (
            commands["credential_file_rotation"]["code"] == 0
        )
        commands["jwt_gateway_status"] = status
        facts["jwt_gateway_authenticated_with_file"] = (
            "runtime-jwt-web (gateway.web-search): started" in status["output"]
        )

        commands["conflicting_session_create"] = run(
            "create",
            "runtime-conflict",
            "--session-id",
            conflicting_session_id,
            "--config",
            str(CONFIG),
        )
        facts["conflicting_session_root_exists"] = conflicting_root.exists()

        workspace = Path("/tmp") / f"stash-workspace-{session_id}"
        workspace.mkdir(parents=True, exist_ok=True)
        commands["attach"] = run("attach", MOUNT_NAME, str(workspace))
        settings = workspace / ".claude" / "settings.local.json"
        steering = workspace / "CLAUDE.md"
        settings_text = (
            settings.read_text(encoding="utf-8") if settings.is_file() else ""
        )
        facts["attach_installed_turn_end_hook"] = (
            f"hook --name {MOUNT_NAME} --event turn-end --source claude" in settings_text
        )
        facts["attach_installed_steering"] = steering.is_file()

        transcript_marker = str(payload["transcript_marker"])
        transcript = workspace / "transcript.jsonl"
        write_claude_transcript(transcript, transcript_marker)
        commands["turn_end"] = run(
            "hook",
            "--event",
            "turn-end",
            "--source",
            "claude",
            "--name",
            MOUNT_NAME,
            stdin={
                "hook_event_name": "Stop",
                "session_id": f"claude-{session_id}",
                "transcript_path": str(transcript),
                "cwd": str(workspace),
            },
        )

        commands["secondary_delete"] = run(
            "delete",
            secondary,
            "--yes",
            "--remove-data",
        )
        commands["primary_status_after_secondary_delete"] = run(
            "status",
            MOUNT_NAME,
        )
        commands["secondary_status_after_delete"] = run("status", secondary)
        facts["secondary_projection_after_delete"] = secondary_projection.exists()

        commands["secondary_recreate"] = create_mount(secondary, session_id)
        commands["secondary_rebind"] = run(
            "bind",
            secondary,
            "--set",
            f"actorId={ACTOR}",
        )
        commands["secondary_status_after_recreate"] = await_mount_after(
            secondary,
            [commands["secondary_recreate"], commands["secondary_rebind"]],
        )
        commands["secondary_search_after_recreate"] = search_mount(
            secondary,
            commands["secondary_status_after_recreate"],
        )
        file_sets["secondary"] = files(secondary_projection)

    if payload.get("recovery_probe"):
        commands["secondary_status_after_recovery"] = await_mount_ready("runtime-secondary")

    durable_marker.parent.mkdir(parents=True, exist_ok=True)
    durable_marker.write_text(session_id, encoding="utf-8")
    local_marker.write_text(session_id, encoding="utf-8")

    hold_seconds = payload.get("hold_seconds")
    if hold_seconds is not None:
        if not isinstance(hold_seconds, int) or not 1 <= hold_seconds <= 60:
            raise ValueError("hold_seconds must be an integer from 1 through 60")
        time.sleep(hold_seconds)

    return {
        "session_id": session_id,
        "durable_marker_before": durable_marker_before,
        "local_marker_before": local_marker_before,
        "storage_mount": mounted,
        "create": create,
        "bind": bind,
        "bind_again": bind_again,
        "status": status,
        "search": search,
        "ingest": ingest,
        "files": files(projection),
        "commands": commands,
        "facts": facts,
        "file_sets": file_sets,
    }


if __name__ == "__main__":
    app.run()
