"""Strands memory store backed by the Stash CLI and mounted filesystem."""

from __future__ import annotations

import asyncio
import codecs
import json
import logging
import os
import re
import shlex
import shutil
import subprocess
import threading
import tomllib
import uuid
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any

from mcp import StdioServerParameters
from strands.memory import (
    AddMessagesContext,
    ExtractionConfig,
    MemoryContentBlockType,
    MemoryEntry,
    MemoryMessageFilter,
    MemoryStore,
    SearchOptions,
)
from typing_extensions import Unpack

from .types import StashConfig

if TYPE_CHECKING:
    from strands.types.content import Message


logger = logging.getLogger(__name__)

SEARCH_JSON_VERSION = 1
INGEST_PAYLOAD_VERSION = 1

# The config shape that this store reads. `stash` reads only its own version
# too, so a file of another version needs another store, not a guess.
CONFIG_VERSION = 1

# Only a memory kind takes the turns of the agent back, so only its source may
# carry `write.trajectory`. The daemon refuses it on any other kind.
_MEMORY_KIND = "agentcore-memory"

# What Strands leaves out of a turn by default, and what `exclude_tool_blocks`
# asks for.
_TOOL_BLOCKS: tuple[MemoryContentBlockType, ...] = ("toolUse", "toolResult")

# What `_tool_record_json` writes in place of the bytes that did not fit.
_TRUNCATION_MARKER = "…[truncated]"

# The first sentence of each note request, `REQUEST_START` in `stash-sync`. The
# manager adds a request to a prompt, and each harness leaves the request out of
# the turns, so `_message_text` leaves it out too.
_NOTE_REQUEST_START = "Notes checkpoint: update this session's notes now if the work since the last checkpoint holds anything worth recording; otherwise go on with your work."

# A session ID that `stash` takes, `SessionId` in `stash-backend`: it names the
# folder of the notes of the session.
_SESSION_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,99}")

INGEST_MAX_MESSAGES = 100
INGEST_MAX_MESSAGE_BYTES = 100_000
INGEST_MAX_BATCH_BYTES = 1024 * 1024
DEFAULT_MAX_SEARCH_RESULTS = 5
DEFAULT_MAX_CONTENT_BYTES = 64 * 1024
DEFAULT_TIMEOUT_SECONDS = 15.0
MAX_CLI_OUTPUT_BYTES = 4 * 1024 * 1024


class StashError(RuntimeError):
    """Stash command, response, configuration, or file-access failure."""


@dataclass(frozen=True, slots=True)
class _Candidate:
    path: str
    preview: str
    score: float | None
    search_path: str
    mount: str
    order: int


@dataclass(frozen=True, slots=True)
class _ParsedConfig:
    mount_root: Path
    search_paths: tuple[str, ...]
    description: str


class StashMemoryStore(MemoryStore):
    """Stash-backed implementation of the Strands ``MemoryStore`` protocol."""

    name: str = "stash"
    description: str | None
    max_search_results: int
    writable: bool
    extraction: ExtractionConfig | bool | None

    def __init__(
        self,
        **config: Unpack[StashConfig],
    ) -> None:
        """Parse Stash configuration and establish the store contract."""
        config_path = config["config_path"]
        session_id = config["session_id"]
        try:
            mount_name = config["mount_name"]
        except KeyError:
            raise ValueError(
                "StashMemoryStore: mount_name is required. Pass the target mount "
                "name (the same name given to `stash create <name>`)."
            ) from None
        max_search_results = config.get("max_search_results", DEFAULT_MAX_SEARCH_RESULTS)
        max_content_bytes = config.get("max_content_bytes", DEFAULT_MAX_CONTENT_BYTES)
        command = config.get("command", "stash")
        timeout_seconds = config.get("timeout_seconds", DEFAULT_TIMEOUT_SECONDS)
        run_id = config.get("run_id")
        exclude_tool_blocks = config.get("exclude_tool_blocks", False)
        if not isinstance(exclude_tool_blocks, bool):
            raise ValueError("StashMemoryStore: exclude_tool_blocks must be a bool.")
        mcp = config.get("mcp", True)
        if not isinstance(mcp, bool):
            raise ValueError("StashMemoryStore: mcp must be a bool.")
        if not isinstance(session_id, str) or _SESSION_ID.fullmatch(session_id) is None:
            raise ValueError(
                "StashMemoryStore: session_id must match [A-Za-z0-9][A-Za-z0-9_-]* and have "
                "at most 100 characters, because it names the folder of the notes of the session."
            )
        if not isinstance(mount_name, str) or not mount_name.strip():
            raise ValueError("StashMemoryStore: mount_name must not be empty.")
        _require_positive_int(max_search_results, "max_search_results")
        _require_positive_int(max_content_bytes, "max_content_bytes")
        _require_positive_number(timeout_seconds, "timeout_seconds")

        normalized_command: tuple[str, ...]
        if isinstance(command, str):
            normalized_command = (command,)
        else:
            normalized_command = tuple(command)
        if not normalized_command or any(not isinstance(part, str) or not part for part in normalized_command):
            raise ValueError("StashMemoryStore: command must contain at least one non-empty argument.")

        self._config_path = Path(config_path).expanduser().absolute()
        parsed = _load_config(self._config_path)

        self.description = parsed.description
        self.max_search_results = max_search_results
        # `MemoryManager` sends turns only to a writable store.
        self.writable = True
        # This field is the write-back wiring: `MemoryManager` calls
        # `add_messages` only for a store whose `extraction` resolves. Each
        # mount takes the batch, as it takes a turn of a harness: a source that
        # writes back sends it, the read tracker of the mount reads it, and the
        # daemon counts its text for the note requests.
        #
        # The batch is the whole turn. Strands leaves out each `toolUse` and
        # `toolResult` block by default, and the empty filter keeps them, so a
        # Strands agent writes back what each harness of `stash attach` writes
        # back.
        whole_turn: ExtractionConfig = {
            "filter": MemoryMessageFilter(
                exclude=list(_TOOL_BLOCKS) if exclude_tool_blocks else []
            )
        }
        self.extraction = whole_turn

        self._session_id = session_id
        self._mount_name = mount_name
        self._run_id = run_id if run_id is not None else str(uuid.uuid4())
        if not self._run_id.strip():
            raise ValueError("StashMemoryStore: run_id must not be empty.")
        self._mount_root = parsed.mount_root
        self._search_paths = parsed.search_paths
        self._max_content_bytes = max_content_bytes
        self._command = normalized_command
        self._mcp = mcp
        self._timeout_seconds = float(timeout_seconds)
        self._next_sequence = 0
        self._sequence_lock = threading.Lock()
        self._session_context: str | None = None
        self._note_request: str | None = None
        self._note_request_lock = threading.Lock()

    @property
    def mount_root(self) -> Path:
        """Return the configured Stash mount root."""
        return self._mount_root

    @property
    def mcp(self) -> bool:
        """Return True when the agent gets the tools of `stash mcp`."""
        return self._mcp

    def mcp_server(self) -> StdioServerParameters:
        """Return the command that serves the tools of this mount over MCP.

        The server gets the whole environment. The MCP SDK otherwise gives it
        only a few variables, such as `HOME` and `PATH`, and without
        `STASH_DATA_ROOT` and `STASH_CONTROL_ROOT` it finds another daemon. It
        also gets the session of this store in `STRANDS_SESSION_ID`, so each
        note that the agent saves goes to the folder of this session, as a
        harness gives its session to each MCP server of its agent.
        """
        command, *args = self._command
        return StdioServerParameters(
            command=command,
            args=[*args, "mcp", self._mount_name],
            env={**os.environ, "STRANDS_SESSION_ID": self._session_id},
        )

    async def session_context(self) -> str:
        """Return the steering and the digest of the mount, for the system prompt.

        It is the steering block that `stash attach` writes into a harness's
        steering file, then what the mount already holds. Getting this text is
        also what proves the mount, so the store needs no `initialize`: the CLI
        prints it only for a mount that serves.
        """
        if self._session_context is None:
            self._session_context = await asyncio.to_thread(self._fetch_session_context)
        return self._session_context

    async def check_readable(self) -> None:
        """Raise `StashError` when this process cannot list the mount point.

        With `stash mcp`, a hit names a file of the mount, and the agent opens it
        with a file tool of the application, which runs in this process.
        """
        # shortcut: this is the `mount_point` of the config; on AgentCore Runtime,
        # `create --session-id` serves another folder, which `search` also does
        # not see. Check the served folder when the CLI prints it.
        try:
            await asyncio.to_thread(_list_one, self._mount_root)
        except OSError as error:
            raise StashError(
                f"StashMemoryStore: this process cannot read the mount point "
                f"{self._mount_root}: {error}. The agent opens each file that a search "
                f"names, so give the process read access to the mount point."
            ) from error

    def _fetch_session_context(self) -> str:
        # `--name` comes first, where a box's policy can find the mount.
        args = ["hook", "--name", self._mount_name, "--event", "session-start", "--source", "strands"]
        completed = self._run_cli(
            args if self._mcp else [*args, "--no-mcp"], operation="session-start", shell=True
        )
        context = completed.stdout.strip()
        if not context:
            # The CLI prints nothing when no daemon answers, or the mount does not
            # exist or is not ready. An agent with no steering cannot find its mount.
            raise StashError(
                f"StashMemoryStore: stash printed no session context for mount "
                f"{self._mount_name!r}: {completed.stderr.strip() or 'no diagnostics'}; "
                f"the mount must be ready, so start it externally with `stash create "
                f"{self._mount_name} --config {self._config_path}`."
            )
        if self._command != ("stash",) and shutil.which("stash") is None:
            # The steering tells the agent to run `stash search`, as for a CLI
            # harness. An agent that reads the mount with a shell needs the
            # command by name; one that uses the search tool does not. With the
            # default command, the call above ran `stash` by name through `sh`,
            # as the agent's shell does, also in a box where `stash` is a tool
            # of the shell and no file on PATH.
            logger.info(
                "stash is not on PATH: an agent that reads the mount with a shell cannot run "
                "the `stash search` that the steering names. The store's own command option "
                "does not reach that shell."
            )
        return context

    async def search(
        self,
        query: str,
        options: SearchOptions | None = None,
    ) -> list[MemoryEntry]:
        """Return Stash files matching ``query``, ordered by relevance."""
        caller_limit = options.get("max_search_results") if options is not None else None
        effective_limit = caller_limit if caller_limit is not None else self.max_search_results
        logger.info(
            "event=stash.search.request store=%s query=%r max_search_results=%s search_paths=%s",
            self.name,
            query,
            effective_limit,
            json.dumps(self._search_paths),
        )
        try:
            entries = await asyncio.to_thread(self._search_sync, query, options)
        except Exception:
            logger.exception(
                "event=stash.search.error store=%s query=%r max_search_results=%s",
                self.name,
                query,
                effective_limit,
            )
            raise
        logger.info(
            "event=stash.search.response store=%s query=%r result_count=%d results=%s",
            self.name,
            query,
            len(entries),
            json.dumps(
                [_search_log_entry(entry) for entry in entries],
                separators=(",", ":"),
                sort_keys=True,
            ),
        )
        return entries

    async def add_messages(
        self,
        messages: list[Message],
        context: AddMessagesContext | None = None,
    ) -> Mapping[str, Any]:
        """Durably queue one role-preserving Strands message batch.

        When a note is due, the daemon answers with the note request, and
        `take_note_request` gives it.
        """
        return await asyncio.to_thread(self._add_messages_sync, messages, context)

    def take_note_request(self) -> str | None:
        """Return the newest note request of the daemon once, or None."""
        with self._note_request_lock:
            request, self._note_request = self._note_request, None
        return request

    def _search_sync(
        self,
        query: str,
        options: SearchOptions | None,
    ) -> list[MemoryEntry]:
        if not isinstance(query, str) or not query.strip():
            raise ValueError("StashMemoryStore: query must not be empty.")

        caller_limit = options.get("max_search_results") if options is not None else None
        if caller_limit is not None:
            _require_positive_int(caller_limit, "options.max_search_results")
        limit = caller_limit or self.max_search_results

        # `stash search` needs at least one `--path`, and a config with no
        # `[sources.<name>]` table gives none. Such a mount serves its local
        # store, which has no search, so the answer is empty and the agent reads
        # the files of that mount.
        if not self._search_paths:
            logger.info("stash search skipped: mount %s has no source", self._mount_name)
            return []

        report = self._run_search(query, limit)
        candidates = _parse_candidates(report)

        try:
            mount_root = self._mount_root.resolve(strict=True)
        except OSError as error:
            raise StashError(
                f"StashMemoryStore: mount root is unavailable: {self._mount_root}"
            ) from error

        entries: list[MemoryEntry] = []
        seen_paths: set[Path] = set()
        for candidate in candidates:
            try:
                resolved_path = Path(candidate.path).resolve(strict=True)
            except FileNotFoundError:
                continue
            except OSError as error:
                raise StashError(
                    f"StashMemoryStore: failed to resolve result path: {candidate.path}"
                ) from error

            try:
                resolved_path.relative_to(mount_root)
            except ValueError as error:
                raise StashError(
                    "StashMemoryStore: refusing to read a result outside the configured mount: "
                    f"{resolved_path}"
                ) from error

            if resolved_path in seen_paths:
                continue
            seen_paths.add(resolved_path)

            try:
                content, truncated = _read_bounded(resolved_path, self._max_content_bytes)
            except FileNotFoundError:
                continue
            except OSError as error:
                raise StashError(
                    f"StashMemoryStore: failed to read result path: {resolved_path}"
                ) from error

            metadata: dict[str, Any] = {
                "path": str(resolved_path),
                "search_path": candidate.search_path,
                "mount": candidate.mount,
                "preview": candidate.preview,
                "truncated": truncated,
                "_source_location": {
                    "type": "stash",
                    "path": str(resolved_path),
                },
            }
            if candidate.score is not None:
                metadata["_relevance_score"] = candidate.score

            entries.append(MemoryEntry(content=content, metadata=metadata))
            if len(entries) == limit:
                break

        return entries

    def _run_search(self, query: str, limit: int) -> Mapping[str, Any]:
        args = ["search", self._mount_name, query]
        for search_path in self._search_paths:
            args.extend(("--path", search_path))
        args.extend(("--top-k", str(limit), "--json"))
        completed = self._run_cli(args, operation="search")

        try:
            report = json.loads(completed.stdout)
        except json.JSONDecodeError as error:
            raise StashError("StashMemoryStore: stash search returned invalid JSON.") from error
        if not isinstance(report, Mapping):
            raise StashError("StashMemoryStore: stash search JSON must be an object.")
        if report.get("version") != SEARCH_JSON_VERSION:
            raise StashError(
                "StashMemoryStore: unsupported stash search JSON version "
                f"{report.get('version')!r}; expected {SEARCH_JSON_VERSION}."
            )
        return report

    def _add_messages_sync(
        self,
        messages: list[Message],
        context: AddMessagesContext | None,
    ) -> Mapping[str, Any]:
        if isinstance(messages, (str, bytes)):
            raise ValueError("StashMemoryStore: messages must be a sequence of message objects.")
        if not messages:
            return {"accepted": 0, "run_id": self._run_id}

        sequence_numbers = _context_sequence_numbers(context)
        if sequence_numbers is not None:
            if len(sequence_numbers) != len(messages):
                raise ValueError(
                    "StashMemoryStore: context.sequence_numbers must align one-to-one with messages."
                )
            for sequence in sequence_numbers:
                _require_non_negative_int(sequence, "context.sequence_numbers")
            if len(set(sequence_numbers)) != len(sequence_numbers):
                raise ValueError("StashMemoryStore: context.sequence_numbers must be unique.")
        else:
            with self._sequence_lock:
                start = self._next_sequence
                self._next_sequence += len(messages)
            sequence_numbers = list(range(start, start + len(messages)))

        serialized: list[dict[str, Any]] = []
        accepted_sequences: list[int] = []
        # A tool result names no tool, so the `toolUse` of the same batch gives
        # the name. A result whose call stayed in an earlier batch gets none, as
        # the daemon's harness capture writes none for an id it has not seen.
        tool_names: dict[str, str] = {}
        for message, sequence in zip(messages, sequence_numbers, strict=True):
            role = message.get("role")
            if role not in ("user", "assistant"):
                raise ValueError(
                    f"StashMemoryStore: unsupported Strands message role {role!r}."
                )
            records = _message_records(message, role, tool_names)
            if not records:
                continue
            base_id = f"{self._run_id}#{sequence}"
            for record_role, suffix, text in records:
                record_id = f"{base_id}{suffix}"
                chunks = _split_ingest_content(text)
                for chunk_index, chunk in enumerate(chunks, start=1):
                    serialized.append(
                        {
                            "id": record_id
                            if len(chunks) == 1
                            else f"{record_id}.{chunk_index}",
                            "role": record_role,
                            "content": chunk,
                        }
                    )
            accepted_sequences.append(sequence)

        if not serialized:
            return {"accepted": 0, "run_id": self._run_id}

        batches = _ingest_batches(serialized)
        base_batch_id = f"{self._run_id}:{accepted_sequences[0]}-{accepted_sequences[-1]}"
        for batch_index, batch in enumerate(batches, start=1):
            batch_id = (
                base_batch_id
                if len(batches) == 1
                else f"{base_batch_id}:{batch_index}-{len(batches)}"
            )
            payload = {
                "version": INGEST_PAYLOAD_VERSION,
                "session_id": self._session_id,
                "batch_id": batch_id,
                "source": "strands",
                "messages": batch,
            }
            completed = self._run_cli(
                ["hook", "--name", self._mount_name, "--event", "ingest", "--source", "strands"],
                operation="ingest",
                stdin=json.dumps(payload, separators=(",", ":")) + "\n",
                shell=True,
            )
            request = completed.stdout.strip()
            if request:
                with self._note_request_lock:
                    self._note_request = request
        return {"accepted": len(accepted_sequences), "run_id": self._run_id}

    def _run_cli(
        self,
        args: Sequence[str],
        *,
        operation: str,
        stdin: str | None = None,
        shell: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        # A `shell` call runs through `sh`, found on PATH. In a box that is the
        # box's shell, which runs the box's `stash` tool under its policy: the
        # agent cannot start a host program itself, and a box refuses
        # `/bin/sh`. `exec` makes the timeout's kill reach `stash`. Only the
        # hook calls use it: their line holds only the command, fixed words,
        # and the mount name, each quoted. A `search`, whose query is free
        # text, starts `stash` directly.
        command = (
            ["sh", "-c", "exec " + shlex.join([*self._command, *args])]
            if shell
            else [*self._command, *args]
        )
        try:
            process = subprocess.Popen(
                command,
                stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )
        except OSError as error:
            raise StashError(
                f"StashMemoryStore: failed to execute {command[0]!r}: {error}"
            ) from error

        stdout_chunks: list[bytes] = []
        stderr_chunks: list[bytes] = []
        output_exceeded = threading.Event()
        output_lock = threading.Lock()
        output_size = 0

        # A reader runs on its own thread, so an error of its own must come back
        # to the caller. A raise here would reach `threading.excepthook`, and
        # the caller would read a truncated output as a whole one.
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
                process.stdin.write(stdin.encode("utf-8"))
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
            threading.Thread(target=drain, args=(process.stdout, stdout_chunks), daemon=True),
            threading.Thread(target=drain, args=(process.stderr, stderr_chunks), daemon=True),
        ]
        for reader in readers:
            reader.start()
        writer = (
            threading.Thread(target=write_input, daemon=True) if stdin is not None else None
        )
        if writer is not None:
            writer.start()

        try:
            process.wait(timeout=self._timeout_seconds)
        except subprocess.TimeoutExpired as error:
            process.kill()
            process.wait()
            raise StashError(
                f"StashMemoryStore: stash {operation} timed out after "
                f"{self._timeout_seconds:g}s."
            ) from error
        finally:
            if writer is not None:
                writer.join()
            for reader in readers:
                reader.join()

        if output_exceeded.is_set():
            raise StashError(
                f"StashMemoryStore: stash {operation} output exceeded the limit."
            )

        if read_errors:
            raise StashError(
                f"StashMemoryStore: stash {operation} failed to return its output."
            ) from read_errors[0]

        if input_errors:
            raise StashError(
                f"StashMemoryStore: stash {operation} failed to receive input."
            ) from input_errors[0]

        completed = subprocess.CompletedProcess(
            command,
            process.returncode,
            b"".join(stdout_chunks).decode("utf-8", errors="replace"),
            b"".join(stderr_chunks).decode("utf-8", errors="replace"),
        )
        if completed.returncode != 0:
            detail = completed.stderr.strip() or completed.stdout.strip() or "no diagnostics"
            raise StashError(
                f"StashMemoryStore: stash {operation} exited "
                f"{completed.returncode}: {detail}"
            )
        return completed


def _load_config(path: Path) -> _ParsedConfig:
    try:
        raw = tomllib.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise StashError(f"StashMemoryStore: cannot read config {path}: {error}") from error
    except tomllib.TOMLDecodeError as error:
        raise StashError(f"StashMemoryStore: invalid TOML in {path}: {error}") from error

    if not isinstance(raw, Mapping):
        raise StashError("StashMemoryStore: config must be a table.")
    # The shape before version 1 held each key in a `[context]` table. `stash`
    # refuses that file, so this store names the same fix.
    if "context" in raw:
        raise StashError(
            f"StashMemoryStore: config {path} is in the shape before version "
            f"{CONFIG_VERSION}: move each key of [context] to the top of the file."
        )
    # A file with no version reads as the current version, as `stash` reads it.
    version = raw.get("version", CONFIG_VERSION)
    if version != CONFIG_VERSION:
        raise StashError(
            f"StashMemoryStore: config {path} is version {version!r}, and this store "
            f"reads version {CONFIG_VERSION}."
        )
    mount_point = raw.get("mount_point")
    if not isinstance(mount_point, str) or not mount_point:
        raise StashError("StashMemoryStore: mount_point must be a non-empty string.")
    mount_root = Path(mount_point).expanduser()
    if not mount_root.is_absolute():
        raise StashError("StashMemoryStore: mount_point must be absolute.")

    # A config with no source is valid: the mount serves its local store, and
    # nothing is written back.
    raw_sources = raw.get("sources", {})
    if not isinstance(raw_sources, Mapping):
        raise StashError("StashMemoryStore: sources must be a table.")

    search_paths: list[str] = []
    descriptions: list[str] = []
    for name, source in raw_sources.items():
        at = f"sources.{name}"
        if not isinstance(source, Mapping):
            raise StashError(f"StashMemoryStore: {at} must be a table.")
        if not isinstance(name, str) or not name or "/" in name:
            raise StashError(f"StashMemoryStore: {at} is not a valid source name.")
        kind = source.get("kind")
        if not isinstance(kind, str) or not kind.strip():
            raise StashError(
                f"StashMemoryStore: {at} has no kind; name one, as "
                f"`kind = \"{_MEMORY_KIND}\"`."
            )
        # Every source is searchable, so the agent reaches each one through the
        # search tool. A source of a kind that cannot search returns no hit,
        # and the other paths still search.
        search_paths.extend(_source_search_paths(source, at, kind, name))
        description = source.get("description")
        if isinstance(description, str) and description.strip():
            descriptions.append(f"{name}: {description.strip()}")
        else:
            descriptions.append(name)
        # Write-back is opt-in for each memory source: `write.trajectory.actor`
        # names the actor that receives the trajectories (a literal, or
        # `${actorId}` to bind later). This mirrors the Rust daemon's config
        # contract, where only a memory kind has the key.
        write = source.get("write") if kind == _MEMORY_KIND else None
        trajectory = write.get("trajectory") if isinstance(write, Mapping) else None
        if trajectory is not None:
            actor = trajectory.get("actor") if isinstance(trajectory, Mapping) else None
            if not isinstance(actor, str) or not actor.strip():
                raise StashError(
                    f"StashMemoryStore: {at}.write.trajectory.actor is blank; set an actor "
                    "(a literal, or `${actorId}` to bind later)."
                )

    return _ParsedConfig(
        mount_root=mount_root.absolute(),
        search_paths=tuple(search_paths),
        description="Stash mount (" + ("; ".join(descriptions) or "no source") + ")",
    )


def _source_search_paths(
    source: Mapping[str, Any], at: str, kind: str, name: str
) -> list[str]:
    # A source shows below one folder for each part of its kind, then its name:
    # `kind = "gateway.web-search"` named `web` shows at `gateway/web-search/web`.
    # `root()` in stash-daemon maps a kind the same way, so a kind that the
    # daemon adds needs no change here. The daemon owns which kinds exist: it
    # rejects a path that names no source, and this store does not keep a second
    # list of kinds that would go stale.
    folder = kind.strip().replace(".", "/")
    base = f"/{folder}/{name}"
    # Only a memory kind takes `namespaces`, which show below the source. Any
    # other kind shows its own files, so the whole source is one path.
    namespaces = source.get("namespaces") if kind == _MEMORY_KIND else None
    if namespaces is None:
        return [f"{base}/*"]
    if not isinstance(namespaces, list) or not namespaces:
        raise StashError(f"StashMemoryStore: {at}.namespaces must be a non-empty list.")

    paths: list[str] = []
    for namespace_index, namespace in enumerate(namespaces):
        entry_at = f"{at}.namespaces[{namespace_index}]"
        if not isinstance(namespace, str) or not namespace.strip():
            raise StashError(f"StashMemoryStore: {entry_at} must be a non-empty string.")
        # A namespace is written relative to its source, so it joins below the
        # source. `Namespace` in stash-backend owns what a namespace may say,
        # and `stash create` already read this file through it. A second parser
        # here would drift from that one, and it would still miss the rules that
        # `MemoryConfig::validate` holds, such as the count and the overlap.
        inside = namespace.strip().strip("/")
        paths.append(f"{base}/{inside}" if inside else f"{base}/*")
    return paths


def _context_sequence_numbers(context: AddMessagesContext | None) -> list[int] | None:
    if context is None:
        return None
    value = context.get("sequence_numbers") if isinstance(context, Mapping) else getattr(
        context, "sequence_numbers", None
    )
    if value is None:
        return None
    if isinstance(value, (str, bytes)) or not isinstance(value, Sequence):
        raise ValueError("StashMemoryStore: context.sequence_numbers must be a sequence.")
    return list(value)


def _split_ingest_content(content: str) -> list[str]:
    encoded = content.encode("utf-8")
    chunks: list[str] = []
    offset = 0
    while offset < len(encoded):
        end = min(offset + INGEST_MAX_MESSAGE_BYTES, len(encoded))
        while end < len(encoded) and end > offset and encoded[end] & 0xC0 == 0x80:
            end -= 1
        if end == offset:
            raise ValueError("StashMemoryStore: could not split UTF-8 message content.")
        chunks.append(encoded[offset:end].decode("utf-8"))
        offset = end
    return chunks


def _ingest_batches(messages: list[dict[str, Any]]) -> list[list[dict[str, Any]]]:
    batches: list[list[dict[str, Any]]] = []
    current: list[dict[str, Any]] = []
    current_bytes = 0
    for message in messages:
        content = message["content"]
        content_bytes = len(content.encode("utf-8"))
        if current and (
            len(current) >= INGEST_MAX_MESSAGES
            or current_bytes + content_bytes > INGEST_MAX_BATCH_BYTES
        ):
            batches.append(current)
            current = []
            current_bytes = 0
        current.append(message)
        current_bytes += content_bytes
    if current:
        batches.append(current)
    return batches


def _message_records(
    message: Message,
    role: str,
    tool_names: dict[str, str],
) -> list[tuple[str, str, str]]:
    """Each ingest record of one Strands message: role, id suffix, and content.

    One message becomes the records that the daemon's own harness capture makes
    of one transcript entry. The order is the order of that capture: an
    assistant speaks and then calls, and a result arrives before the user
    speaks again.
    """
    blocks = message.get("content")
    if not isinstance(blocks, Sequence) or isinstance(blocks, (str, bytes)):
        raise ValueError("StashMemoryStore: message.content must be a sequence.")

    tools: list[tuple[str, str, str]] = []
    for block in blocks:
        if not isinstance(block, Mapping):
            continue
        call = _tool_call_json(block, tool_names)
        if call is not None:
            tools.append(("TOOL", f":tool{len(tools) + 1}", call))

    text = _message_text(blocks)
    words = [(role.upper(), "", text)] if text else []
    return [*words, *tools] if role == "assistant" else [*tools, *words]


def _tool_call_json(block: Mapping[str, Any], tool_names: dict[str, str]) -> str | None:
    """One tool block as the content of a `TOOL` record, or None for any other block.

    The keys are the keys that the daemon's harness capture writes for Claude
    Code, Codex, and Kiro, so each reader of a trajectory sees one shape.
    """
    use = block.get("toolUse")
    if isinstance(use, Mapping):
        raw_name = use.get("name")
        name = raw_name if isinstance(raw_name, str) and raw_name else None
        use_id = use.get("toolUseId")
        if name is not None and isinstance(use_id, str) and use_id:
            tool_names[use_id] = name
        return _tool_record_json(
            {"type": "tool_use", "name": name, "input": use.get("input")}, "input"
        )

    result = block.get("toolResult")
    if isinstance(result, Mapping):
        use_id = result.get("toolUseId")
        return _tool_record_json(
            {
                "type": "tool_result",
                "name": tool_names.get(use_id) if isinstance(use_id, str) else None,
                "is_error": result.get("status") == "error",
                "output": _tool_result_output(result),
            },
            "output",
        )

    return None


def _tool_record_json(payload: dict[str, Any], key: str) -> str:
    """One tool record as JSON, inside the byte budget of one ingest message.

    A record over the budget would split in the middle of its JSON, and then no
    reader could parse either part. So the long field gives way, and a marker
    says that it did. A search of a Stash mount reaches the budget with the
    default options: five results of up to 64 KiB each.

    `default=str` is for a tool input or output that JSON cannot hold.
    """
    body = json.dumps(payload, separators=(",", ":"), default=str)
    if len(body.encode()) <= INGEST_MAX_MESSAGE_BYTES:
        return body

    value = payload[key]
    full = (
        value
        if isinstance(value, str)
        else json.dumps(value, separators=(",", ":"), default=str)
    )
    keep = len(full)
    while True:
        body = json.dumps(
            {**payload, key: f"{full[:keep]}{_TRUNCATION_MARKER}"},
            separators=(",", ":"),
            default=str,
        )
        over = len(body.encode()) - INGEST_MAX_MESSAGE_BYTES
        # A name alone over the budget leaves nothing to cut, and the record
        # splits as any other long record does.
        if over <= 0 or keep == 0:
            return body
        keep = max(0, keep - over)


def _tool_result_output(result: Mapping[str, Any]) -> str:
    """What one tool returned, as text.

    A Strands tool that returns a value gets a `text` part of its JSON, so a
    `text` part and a `json` part are both the words of the result. An image or
    a document part writes nothing, as it does for a harness.
    """
    content = result.get("content")
    if not isinstance(content, Sequence) or isinstance(content, (str, bytes)):
        return ""

    parts: list[str] = []
    for part in content:
        if not isinstance(part, Mapping):
            continue
        text = part.get("text")
        if isinstance(text, str) and text:
            parts.append(text)
        elif "json" in part:
            parts.append(json.dumps(part["json"], separators=(",", ":"), default=str))
    return "\n".join(parts).strip()


def _message_text(blocks: Sequence[Any]) -> str:
    """The words of one turn, and nothing else.

    An image or a reasoning block writes nothing, and so does a note request
    that the manager added to a prompt. A tool block is its own record, so
    `_message_records` keeps it out of here.
    """
    parts: list[str] = []
    for block in blocks:
        if not isinstance(block, Mapping):
            continue
        text = block.get("text")
        if isinstance(text, str) and text and not text.startswith(_NOTE_REQUEST_START):
            parts.append(text)
    return "\n".join(parts).strip()


def _parse_candidates(report: Mapping[str, Any]) -> list[_Candidate]:
    results = report.get("results")
    if not isinstance(results, list):
        raise StashError("StashMemoryStore: search JSON is missing a results array.")

    candidates: list[_Candidate] = []
    order = 0
    for result in results:
        if not isinstance(result, Mapping):
            raise StashError("StashMemoryStore: each search result group must be an object.")
        search_path = _required_string(result, "path")
        mount = _required_string(result, "mount")
        hits = result.get("hits")
        if not isinstance(hits, list):
            raise StashError("StashMemoryStore: each search result group must contain hits.")

        for hit in hits:
            if not isinstance(hit, Mapping):
                raise StashError("StashMemoryStore: each search hit must be an object.")
            score = _optional_number(hit.get("score"), "score")
            candidates.append(
                _Candidate(
                    path=_required_string(hit, "path"),
                    preview=_required_string(hit, "preview"),
                    score=score,
                    search_path=search_path,
                    mount=mount,
                    order=order,
                )
            )
            order += 1

    candidates.sort(
        key=lambda candidate: (
            candidate.score is None,
            -(candidate.score if candidate.score is not None else 0.0),
            candidate.order,
        )
    )
    return candidates


def _required_string(value: Mapping[str, Any], field: str) -> str:
    item = value.get(field)
    if not isinstance(item, str):
        raise StashError(f"StashMemoryStore: {field} must be a string.")
    return item


def _optional_number(value: Any, field: str) -> float | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise StashError(f"StashMemoryStore: {field} must be a number or null.")
    return float(value)


def _require_positive_int(value: int, field: str) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        raise ValueError(f"StashMemoryStore: {field} must be at least 1.")


def _require_non_negative_int(value: int, field: str) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f"StashMemoryStore: {field} must contain non-negative integers.")


def _require_positive_number(value: float, field: str) -> None:
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
        raise ValueError(f"StashMemoryStore: {field} must be greater than 0.")


def _list_one(folder: Path) -> None:
    """List `folder`, and raise when its files cannot be opened.

    Listing needs read access, and opening a file in it needs search access.
    """
    with os.scandir(folder) as entries:
        next(entries, None)
    if not os.access(folder, os.X_OK):
        raise PermissionError(f"no search access to {folder}")


def _read_bounded(path: Path, max_bytes: int) -> tuple[str, bool]:
    with path.open("rb") as stream:
        data = stream.read(max_bytes + 4)
    content, bytes_read = _decode_utf8_chunk(data, max_bytes)
    return content, bytes_read < len(data)


def _search_log_entry(entry: MemoryEntry) -> dict[str, Any]:
    metadata = entry.metadata or {}
    item: dict[str, Any] = {
        "path": metadata.get("path"),
        "content_bytes": len(entry.content.encode("utf-8")),
        "truncated": metadata.get("truncated") is True,
    }
    relevance_score = metadata.get("_relevance_score")
    if isinstance(relevance_score, (int, float)) and not isinstance(relevance_score, bool):
        item["relevance_score"] = relevance_score
    search_path = metadata.get("search_path")
    if isinstance(search_path, str):
        item["search_path"] = search_path
    return item


def _decode_utf8_chunk(data: bytes, max_bytes: int) -> tuple[str, int]:
    if len(data) <= max_bytes:
        return data.decode("utf-8", errors="replace"), len(data)

    upper_bound = min(len(data), max_bytes + 3)
    for limit in range(max_bytes, upper_bound + 1):
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        content = decoder.decode(data[:limit], final=False)
        pending, _ = decoder.getstate()
        bytes_read = limit - len(pending)
        if bytes_read > 0:
            return content, bytes_read

    chunk = data[:max_bytes]
    return chunk.decode("utf-8", errors="replace"), len(chunk)
