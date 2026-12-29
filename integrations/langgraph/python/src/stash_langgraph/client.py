"""Stash command and mount operations used by LangGraph middleware."""

from __future__ import annotations

import json
import os
import re
import subprocess
import threading
from collections import OrderedDict
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any, cast

from .types import SessionContext

SEARCH_JSON_VERSION = 1
SESSION_CONTEXT_VERSION = 1
DEFAULT_TIMEOUT_SECONDS = 15.0
MAX_CLI_OUTPUT_BYTES = 4 * 1024 * 1024
SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,99}")
SESSION_CONTEXT_CACHE_SIZE = 1024


class StashError(RuntimeError):
    """A Stash command, response, session, or file-access failure."""


class StashClient:
    """Run Stash operations for one mount and per-invocation session IDs."""

    def __init__(
        self,
        *,
        mount_name: str,
        virtual_workspace_root: str = "/",
        command: str | Sequence[str] = "stash",
        timeout_seconds: float = DEFAULT_TIMEOUT_SECONDS,
    ) -> None:
        if not isinstance(mount_name, str) or not mount_name.strip():
            raise ValueError("LangGraphStash: mount_name must not be empty.")
        if not isinstance(timeout_seconds, (int, float)) or timeout_seconds <= 0:
            raise ValueError("LangGraphStash: timeout_seconds must be positive.")
        normalized = (command,) if isinstance(command, str) else tuple(command)
        if not normalized or any(
            not isinstance(part, str) or not part for part in normalized
        ):
            raise ValueError(
                "LangGraphStash: command must contain a non-empty argument."
            )

        self.mount_name = mount_name
        self.virtual_workspace_root = self.validate_virtual_workspace_root(
            virtual_workspace_root
        )
        self.command = normalized
        self.timeout_seconds = float(timeout_seconds)
        self._session_contexts: OrderedDict[str, SessionContext] = OrderedDict()
        self._session_lock = threading.Lock()

    @staticmethod
    def validate_session_id(value: Any) -> str:
        """Return an AgentCore-compatible LangGraph thread ID."""
        if not isinstance(value, str) or SESSION_ID.fullmatch(value) is None:
            raise StashError(
                "LangGraphStash: configurable.thread_id must match "
                "[A-Za-z0-9][A-Za-z0-9_-]* and have at most 100 characters."
            )
        return value

    @staticmethod
    def validate_virtual_workspace_root(value: Any) -> str:
        """Return a normalized absolute path in the agent filesystem namespace."""
        if not isinstance(value, str) or not value.startswith("/"):
            raise ValueError("LangGraphStash: virtual_workspace_root must be absolute.")
        parts = value.split("/")
        if any(part in {".", ".."} for part in parts):
            raise ValueError(
                "LangGraphStash: virtual_workspace_root must not contain . or .. components."
            )
        return "/" + "/".join(part for part in parts if part)

    def session_context(self, session_id: str) -> SessionContext:
        completed = self.run(
            [
                "hook",
                "--name",
                self.mount_name,
                "--event",
                "session-start",
                "--source",
                "langgraph",
                "--virtual-workspace-root",
                self.virtual_workspace_root,
            ],
            operation="session-start",
            session_id=session_id,
        )
        output = completed.stdout.strip()
        if not output:
            raise StashError(
                f"LangGraphStash: stash returned no session context for mount "
                f"{self.mount_name!r}: {completed.stderr.strip() or 'no diagnostics'}"
            )
        try:
            payload = json.loads(output)
        except json.JSONDecodeError as error:
            raise StashError(
                "LangGraphStash: stash session-start returned invalid JSON."
            ) from error
        context = self._parse_session_context(payload, self.virtual_workspace_root)
        with self._session_lock:
            self._session_contexts[session_id] = context
            self._session_contexts.move_to_end(session_id)
            while len(self._session_contexts) > SESSION_CONTEXT_CACHE_SIZE:
                self._session_contexts.popitem(last=False)
        return context

    def cached_session(self, session_id: str) -> SessionContext:
        """Return the latest session resolution, or resolve it before filesystem use."""
        with self._session_lock:
            context = self._session_contexts.get(session_id)
            if context is not None:
                self._session_contexts.move_to_end(session_id)
        if context is not None:
            return context
        return self.session_context(session_id)

    def search(
        self, session_id: str, query: str, paths: Sequence[str], top_k: int
    ) -> str:
        if not query.strip():
            raise StashError("LangGraphStash: search query must not be empty.")
        if not paths or any(
            not isinstance(path, str) or not path.strip() for path in paths
        ):
            raise StashError(
                "LangGraphStash: search path must contain non-empty paths."
            )
        if not isinstance(top_k, int) or top_k <= 0:
            raise StashError("LangGraphStash: top_k must be a positive integer.")
        context = self.cached_session(session_id)
        args = ["search", self.mount_name, query]
        for path in paths:
            args.extend(("--path", self._search_path(path, context)))
        args.extend(("--top-k", str(top_k), "--json"))
        completed = self.run(args, operation="search", session_id=session_id)
        try:
            report = json.loads(completed.stdout)
        except json.JSONDecodeError as error:
            raise StashError(
                "LangGraphStash: stash search returned invalid JSON."
            ) from error
        if (
            not isinstance(report, Mapping)
            or report.get("version") != SEARCH_JSON_VERSION
        ):
            raise StashError(
                "LangGraphStash: stash search returned an unsupported response."
            )
        mapped = self._map_search_report(report, context)
        return json.dumps(mapped, ensure_ascii=False, separators=(",", ":"))

    def status(self, session_id: str) -> str:
        output = self.run(
            ["status", self.mount_name], operation="status", session_id=session_id
        ).stdout.strip()
        return self._map_status_output(output, self.cached_session(session_id))

    def list_tools(self, session_id: str, source: str | None = None) -> str:
        args = ["tool", "list", self.mount_name]
        if source is not None:
            if not source.strip():
                raise StashError("LangGraphStash: tool source must not be empty.")
            args.extend(("--source", source))
        output = self.run(
            args, operation="tool-list", session_id=session_id
        ).stdout.strip()
        return self._map_tool_listing(output, self.cached_session(session_id))

    def call_tool(
        self, session_id: str, address: str, arguments: Mapping[str, Any]
    ) -> str:
        if not address.strip():
            raise StashError("LangGraphStash: tool address must not be empty.")
        if not isinstance(arguments, Mapping):
            raise StashError("LangGraphStash: tool arguments must be an object.")
        context = self.cached_session(session_id)
        encoded = json.dumps(arguments, ensure_ascii=False, separators=(",", ":"))
        output = self.run(
            ["tool", "call", self.mount_name, address, "--input", encoded],
            operation="tool-call",
            session_id=session_id,
        ).stdout.strip()
        return self._map_tool_output(output, context)

    def save_note(self, session_id: str, topic: str, body: str) -> str:
        if not topic.strip() or not body.strip():
            raise StashError("LangGraphStash: note topic and body must not be empty.")
        context = self.cached_session(session_id)
        output = self.run(
            ["note", "save", self.mount_name, "--topic", topic],
            operation="save-note",
            session_id=session_id,
            stdin=body,
        ).stdout.strip()
        return self._map_note_output(output, context)

    def _parse_session_context(
        self, payload: Any, virtual_workspace_root: str
    ) -> SessionContext:
        if (
            not isinstance(payload, Mapping)
            or payload.get("version") != SESSION_CONTEXT_VERSION
        ):
            raise StashError(
                "LangGraphStash: stash session-start returned an unsupported response."
            )
        if payload.get("state") != "ready":
            raise StashError("LangGraphStash: the Stash mount is not ready.")
        values = {
            key: payload.get(key)
            for key in (
                "workspace_root",
                "mount_point",
                "display_mount_point",
                "context",
            )
        }
        if any(not isinstance(value, str) or not value for value in values.values()):
            raise StashError(
                "LangGraphStash: stash session-start omitted a required field."
            )
        workspace_root = Path(cast(str, values["workspace_root"]))
        mount_point = Path(cast(str, values["mount_point"]))
        if not workspace_root.is_absolute() or not mount_point.is_absolute():
            raise StashError(
                "LangGraphStash: stash session-start returned a relative physical path."
            )
        try:
            mount_point.relative_to(workspace_root)
        except ValueError as error:
            raise StashError(
                "LangGraphStash: the resolved mount is outside its workspace."
            ) from error
        try:
            display_mount_point = self.validate_virtual_workspace_root(
                values["display_mount_point"]
            )
        except ValueError as error:
            raise StashError(
                "LangGraphStash: stash session-start returned an invalid displayed mount."
            ) from error
        if (
            display_mount_point != virtual_workspace_root
            and not display_mount_point.startswith(
                virtual_workspace_root.rstrip("/") + "/"
            )
        ):
            raise StashError(
                "LangGraphStash: the displayed mount is outside the virtual workspace."
            )
        return SessionContext(
            workspace_root=workspace_root,
            mount_point=mount_point,
            virtual_workspace_root=virtual_workspace_root,
            display_mount_point=display_mount_point,
            context=cast(str, values["context"]),
        )

    @staticmethod
    def _search_path(path: str, context: SessionContext) -> str:
        displayed = context.display_mount_point.rstrip("/")
        if path == (displayed or "/"):
            return "/"
        if displayed and path.startswith(displayed + "/"):
            return path[len(displayed) :]
        return path

    @classmethod
    def _map_search_report(
        cls, report: Mapping[str, Any], context: SessionContext
    ) -> dict[str, Any]:
        mapped = dict(report)
        results: list[Any] = []
        for raw_result in report.get("results", []):
            if not isinstance(raw_result, Mapping):
                results.append(raw_result)
                continue
            result = dict(raw_result)
            path = result.get("path")
            if isinstance(path, str):
                result["path"] = cls._display_search_path(path, context)
            hits: list[Any] = []
            for raw_hit in result.get("hits", []):
                if not isinstance(raw_hit, Mapping):
                    hits.append(raw_hit)
                    continue
                hit = dict(raw_hit)
                hit_path = hit.get("path")
                if isinstance(hit_path, str):
                    hit["path"] = cls._map_path(hit_path, context)
                hits.append(hit)
            if "hits" in result:
                result["hits"] = hits
            results.append(result)
        mapped["results"] = results
        return mapped

    @staticmethod
    def _display_search_path(path: str, context: SessionContext) -> str:
        displayed = context.display_mount_point.rstrip("/")
        if path == "/":
            return displayed or "/"
        if path.startswith("/"):
            return (displayed or "") + path
        return path

    @staticmethod
    def _map_path(path: str, context: SessionContext) -> str:
        physical = str(context.mount_point).rstrip("/")
        displayed = context.display_mount_point.rstrip("/")
        if path == physical:
            return displayed or "/"
        if path.startswith(physical + "/"):
            return (displayed or "") + path[len(physical) :]
        return path

    @classmethod
    def _map_status_output(cls, output: str, context: SessionContext) -> str:
        return "".join(
            cls._map_path_line(line, "  mount_point: ", context)
            for line in output.splitlines(keepends=True)
        )

    @classmethod
    def _map_tool_listing(cls, output: str, context: SessionContext) -> str:
        lines = []
        for line in output.splitlines(keepends=True):
            body, ending = cls._line_parts(line)
            before, separator, path = body.rpartition("  ")
            mapped = cls._map_path(path, context) if separator else path
            lines.append(f"{before}{separator}{mapped}{ending}")
        return "".join(lines)

    @classmethod
    def _map_tool_output(cls, output: str, context: SessionContext) -> str:
        lines = [
            cls._map_tool_annotation(line, context)
            for line in output.splitlines(keepends=True)
        ]
        if len(lines) >= 2:
            first, _ = cls._line_parts(lines[0])
            second, _ = cls._line_parts(lines[1])
            if (
                first.startswith("  ")
                and first.endswith("/")
                and second.startswith("  ")
            ):
                lines[0] = cls._map_path_line(lines[0], "  ", context)
        return "".join(lines)

    @classmethod
    def _map_tool_annotation(cls, line: str, context: SessionContext) -> str:
        body, ending = cls._line_parts(line)
        annotations = (
            (": open ", " to see it]"),
            (" that is not text: ", "]"),
        )
        for separator, suffix in annotations:
            before, found, tail = body.partition(separator)
            if not found or not tail.endswith(suffix):
                continue
            path = tail[: -len(suffix)]
            mapped = cls._map_path(path, context)
            return f"{before}{separator}{mapped}{suffix}{ending}"
        return line

    @classmethod
    def _map_note_output(cls, output: str, context: SessionContext) -> str:
        action, separator, path = output.partition(" ")
        if action not in {"Saved", "Replaced"} or not separator:
            return output
        return f"{action} {cls._map_path(path, context)}"

    @classmethod
    def _map_path_line(
        cls, line: str, prefix: str, context: SessionContext
    ) -> str:
        body, ending = cls._line_parts(line)
        if not body.startswith(prefix):
            return line
        path = body[len(prefix) :]
        return f"{prefix}{cls._map_path(path, context)}{ending}"

    @staticmethod
    def _line_parts(line: str) -> tuple[str, str]:
        if line.endswith("\r\n"):
            return line[:-2], "\r\n"
        if line.endswith("\n"):
            return line[:-1], "\n"
        return line, ""

    def ingest(self, session_id: str, payload: Mapping[str, Any]) -> str | None:
        completed = self.run(
            [
                "hook",
                "--name",
                self.mount_name,
                "--event",
                "ingest",
                "--source",
                "langgraph",
            ],
            operation="ingest",
            session_id=session_id,
            stdin=json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n",
        )
        return completed.stdout.strip() or None

    def run(
        self,
        args: Sequence[str],
        *,
        operation: str,
        session_id: str,
        stdin: str | None = None,
    ) -> subprocess.CompletedProcess[str]:
        session_id = self.validate_session_id(session_id)
        environment = {**os.environ, "LANGGRAPH_SESSION_ID": session_id}
        command = [*self.command, *args]
        try:
            process = subprocess.Popen(
                command,
                stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=environment,
            )
        except (OSError, ValueError) as error:
            raise StashError(
                f"LangGraphStash: stash {operation} could not run: {error}"
            ) from error

        stdout_chunks: list[bytes] = []
        stderr_chunks: list[bytes] = []
        output_exceeded = threading.Event()
        output_lock = threading.Lock()
        output_size = 0
        read_errors: list[OSError] = []

        def drain(stream: Any, chunks: list[bytes]) -> None:
            nonlocal output_size
            try:
                while chunk := stream.read(64 * 1024):
                    with output_lock:
                        output_size += len(chunk)
                        if output_size > MAX_CLI_OUTPUT_BYTES:
                            output_exceeded.set()
                            process.kill()
                            return
                    chunks.append(chunk)
            except OSError as error:
                if not output_exceeded.is_set():
                    read_errors.append(error)

        input_errors: list[OSError] = []

        def write_input() -> None:
            assert process.stdin is not None
            assert stdin is not None
            try:
                process.stdin.write(stdin.encode())
            except BrokenPipeError:
                pass
            except OSError as error:
                input_errors.append(error)
            finally:
                try:
                    process.stdin.close()
                except BrokenPipeError:
                    pass
                except OSError as error:
                    input_errors.append(error)

        assert process.stdout is not None
        assert process.stderr is not None
        readers = [
            threading.Thread(
                target=drain, args=(process.stdout, stdout_chunks), daemon=True
            ),
            threading.Thread(
                target=drain, args=(process.stderr, stderr_chunks), daemon=True
            ),
        ]
        for reader in readers:
            reader.start()
        writer = (
            threading.Thread(target=write_input, daemon=True)
            if stdin is not None
            else None
        )
        if writer is not None:
            writer.start()

        try:
            process.wait(timeout=self.timeout_seconds)
        except subprocess.TimeoutExpired as error:
            process.kill()
            process.wait()
            raise StashError(
                f"LangGraphStash: stash {operation} timed out after "
                f"{self.timeout_seconds:g}s."
            ) from error
        finally:
            if writer is not None:
                writer.join()
            for reader in readers:
                reader.join()

        if output_exceeded.is_set():
            raise StashError(
                f"LangGraphStash: stash {operation} output exceeded the limit."
            )
        if read_errors:
            raise StashError(
                f"LangGraphStash: stash {operation} failed to return its output."
            ) from read_errors[0]
        if input_errors:
            raise StashError(
                f"LangGraphStash: stash {operation} failed to receive input."
            ) from input_errors[0]

        completed = subprocess.CompletedProcess(
            command,
            process.returncode,
            b"".join(stdout_chunks).decode("utf-8", errors="replace"),
            b"".join(stderr_chunks).decode("utf-8", errors="replace"),
        )
        if completed.returncode != 0:
            detail = (
                completed.stderr.strip() or completed.stdout.strip() or "no diagnostics"
            )
            raise StashError(
                f"LangGraphStash: stash {operation} exited {completed.returncode}: {detail}"
            )
        return completed
