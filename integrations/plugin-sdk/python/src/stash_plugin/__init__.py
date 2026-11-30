"""Write a Stash source plugin in Python.

A plugin is a program that Stash starts. Stash sends it JSON-RPC 2.0
requests on stdin, one on each line, and reads one response for each on
stdout. This module speaks that protocol: decorate a function for each method
that the plugin serves, and call ``Plugin.run``.

    plugin = Plugin("notes")

    @plugin.initialize
    def start(settings, env):
        return settings["root"]

    @plugin.get
    def get(root, id):
        return Record(id=id, body=open(f"{root}/{id}").read())

    main = plugin.run
"""

from __future__ import annotations

import inspect
import json
import os
import sys
import threading
import traceback
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
from typing import IO, Any, Callable, Dict, Iterable, Optional, Tuple, Union

__all__ = ["Failure", "Plugin", "Record", "PROTOCOL_VERSION"]

PROTOCOL_VERSION = 1

_METHODS = ("list", "get", "search", "ingest", "plan")

# The requests that run at the same time. Stash times each request from
# when it sends it, so a request must not wait behind a slow one.
_WORKERS = 8

Time = Union[datetime, str, None]


@dataclass
class Record:
    """One record of the store. Stash shows it as the file ``<dir>/<name>``.

    ``id`` must be the same for the same record in each call. ``name`` is the
    whole file name, such as ``deploy.md`` or ``menu.csv``; with none, the file
    is ``<date of created_at>__<words of the body>.md``. A ``.md`` file is the
    body, then the time of the fetch; any other file is the body alone.
    ``preview`` is the line that a search shows; with none, the body. A time is
    a ``datetime`` (a naive one is UTC) or RFC 3339 text.
    """

    id: str
    body: str
    dir: str = ""
    name: Optional[str] = None
    preview: Optional[str] = None
    created_at: Time = None
    updated_at: Time = None

    def to_json(self) -> Dict[str, Any]:
        if not str(self.id).strip():
            raise Failure.malformed("a record has a blank id")
        record: Dict[str, Any] = {"id": str(self.id), "body": self.body}
        if self.dir.strip("/"):
            record["dir"] = self.dir.strip("/")
        if self.name is not None:
            record["name"] = self.name
        if self.preview is not None:
            record["preview"] = self.preview
        for key in ("created_at", "updated_at"):
            at = _time(getattr(self, key))
            if at is not None:
                record[key] = at
        return record


def _time(at: Time) -> Optional[str]:
    if isinstance(at, datetime):
        if at.tzinfo is None:
            at = at.replace(tzinfo=timezone.utc)
        return at.isoformat()
    return at


class Failure(Exception):
    """A failure that Stash acts on by its kind: it retries ``throttled``,
    ``unavailable``, and ``timeout``, and starts the plugin again, with its
    secrets read again, after ``access_denied``."""

    def __init__(self, kind: str, message: str):
        super().__init__(message)
        self.kind = kind
        self.message = message

    @classmethod
    def not_found(cls, message: str) -> "Failure":
        return cls("not_found", message)

    @classmethod
    def access_denied(cls, message: str) -> "Failure":
        return cls("access_denied", message)

    @classmethod
    def throttled(cls, message: str) -> "Failure":
        return cls("throttled", message)

    @classmethod
    def unavailable(cls, message: str) -> "Failure":
        return cls("unavailable", message)

    @classmethod
    def timeout(cls, message: str) -> "Failure":
        return cls("timeout", message)

    @classmethod
    def validation(cls, message: str) -> "Failure":
        return cls("validation", message)

    @classmethod
    def malformed(cls, message: str) -> "Failure":
        return cls("malformed", message)

    @classmethod
    def unsupported(cls, message: str) -> "Failure":
        return cls("unsupported", message)

    @classmethod
    def other(cls, message: str) -> "Failure":
        return cls("other", message)


class _RpcError(Exception):
    def __init__(self, code: int, message: str):
        super().__init__(message)
        self.code = code
        self.message = message


Handler = Callable[..., Any]


class Plugin:
    """The methods of one plugin. Each decorator registers the function that
    serves one method, and the plugin declares each method that it has.

    A request to ``list`` or ``search`` can name a folder and filters. The
    function gets them as the keyword arguments ``scope`` and ``filters`` only
    when it has those parameters. Without them, the SDK refuses such a request
    with ``unsupported``, so that the function never answers it wrongly.

    After ``initialize``, the functions can run at the same time on different
    threads. Keep the state safe to use from more than one thread: for
    example, put a client that is not safe behind a ``threading.Lock``."""

    def __init__(self, name: str, description: Optional[str] = None):
        self.name = name
        self.description = description
        self._start: Optional[Handler] = None
        self._handlers: Dict[str, Handler] = {}
        self._state: Any = None
        self._started = False

    def initialize(self, function: Handler) -> Handler:
        """``function(settings, env) -> state``: called once, before any other
        method. ``settings`` is the source's ``settings`` table, and ``env`` is
        the plugin's environment. Each other method gets ``state`` first."""
        self._start = function
        return function

    def list(self, function: Handler) -> Handler:
        """``function(state, cursor, limit, scope=None, filters=()) ->
        (records, next_cursor)``, or ``records`` alone for the last page.
        ``cursor`` is ``None`` for the
        first page, and a ``next_cursor`` of ``None`` ends the listing.
        ``limit`` can be ``None``."""
        self._handlers["list"] = function
        return function

    def get(self, function: Handler) -> Handler:
        """``function(state, id) -> Record``. Raise ``Failure.not_found`` for
        a record that does not exist."""
        self._handlers["get"] = function
        return function

    def search(self, function: Handler) -> Handler:
        """``function(state, query, limit, scope=None, filters=()) ->
        [(Record, score) or Record]``, best first. A score can be ``None``."""
        self._handlers["search"] = function
        return function

    def plan(self, function: Handler) -> Handler:
        """``function(state, replays) -> {"directories": [...], "steps": [...]}``:
        what the mount loads when it starts. Each step is ``{"list": {...}}`` or
        ``{"search": {...}}``, with the parameters of that method. Without a
        plan, Stash lists 100 records of a plugin that lists."""
        self._handlers["plan"] = function
        return function

    def ingest(self, function: Handler) -> Handler:
        """``function(state, token, session, turns) -> id``: write the turns of
        an agent's session. Each turn has ``id``, ``role``, ``text``, and
        ``at``. Stash can send the same batch again, with the same
        ``token``: write it once. Return an id of the write, or ``None`` for
        the token."""
        self._handlers["ingest"] = function
        return function

    def run(self) -> None:
        """Serve requests on stdin until it closes. While a method runs,
        ``print`` goes to stderr, which Stash logs, so that it cannot break
        the protocol on stdout."""
        out = sys.stdout
        sys.stdout = sys.stderr
        try:
            self.serve(sys.stdin, out)
        except KeyboardInterrupt:
            pass
        finally:
            sys.stdout = out

    def serve(self, lines: Iterable[str], out: IO[str]) -> None:
        """Answer each request in ``lines`` on ``out``. ``initialize`` runs
        before the next line is read. After it, the requests run at the same
        time, and each answer goes out when it is ready."""
        lock = threading.Lock()

        def answer(line: str) -> None:
            response = self.handle(line)
            if response is None:
                return
            try:
                text = json.dumps(response, ensure_ascii=False)
            except (TypeError, ValueError) as error:
                # On a worker thread, an answer that is lost costs a timeout
                # and a restart of the plugin.
                text = json.dumps(_error(response.get("id"), -32000,
                                         f"the answer is not JSON: {error}", "malformed"))
            with lock:
                out.write(text + "\n")
                out.flush()

        with ThreadPoolExecutor(max_workers=_WORKERS) as pool:
            for line in lines:
                if not line.strip():
                    continue
                if self._started:
                    pool.submit(answer, line)
                else:
                    answer(line)

    def handle(self, line: str) -> Optional[Dict[str, Any]]:
        """The response to one message, or ``None`` for a notification."""
        try:
            message = json.loads(line)
        except ValueError as error:
            return _error(None, -32700, f"the line is not JSON: {error}")
        if not isinstance(message, dict) or not isinstance(message.get("method"), str):
            return _error(message.get("id") if isinstance(message, dict) else None,
                          -32600, "the message is not a request")
        if "id" not in message:
            return None
        id = message["id"]
        params = message.get("params") or {}
        try:
            result = self._dispatch(message["method"], params)
        except Failure as failure:
            return _error(id, -32000, failure.message, failure.kind)
        except _RpcError as error:
            return _error(id, error.code, error.message)
        except Exception as error:  # noqa: BLE001 - each failure is an answer
            traceback.print_exc(file=sys.stderr)
            return _error(id, -32000, f"{type(error).__name__}: {error}", "other")
        return {"jsonrpc": "2.0", "id": id, "result": result}

    def _dispatch(self, method: str, params: Dict[str, Any]) -> Any:
        if method == "initialize":
            return self._initialize(params)
        handler = self._handlers.get(method)
        if handler is None:
            raise _RpcError(-32601, f"{self.name} has no method {method}")
        if not self._started:
            raise Failure.validation("initialize must come first")
        if method == "plan":
            return handler(self._state, params.get("replays") or [])
        if method == "list":
            answer = handler(
                self._state,
                params.get("cursor"),
                params.get("limit"),
                **_narrowing(handler, method, params),
            )
            # A tuple of records is one page too. Only `(records, cursor)` has a cursor.
            if isinstance(answer, tuple) and len(answer) == 2 and not isinstance(answer[0], Record):
                records, next_cursor = answer
            else:
                records, next_cursor = answer, None
            return {
                "records": [_record(record) for record in records],
                "next": None if next_cursor is None else str(next_cursor),
            }
        if method == "get":
            record = handler(self._state, params["id"])
            if record is None:
                raise Failure.not_found(f"no record {params['id']}")
            return {"record": _record(record)}
        if method == "search":
            hits = handler(
                self._state,
                params["query"],
                params.get("limit"),
                **_narrowing(handler, method, params),
            )
            return {"results": [_hit(hit) for hit in hits]}
        token = params["token"]
        written = handler(self._state, token, params["session"], params["turns"])
        return {"id": token if written is None else str(written)}

    def _initialize(self, params: Dict[str, Any]) -> Dict[str, Any]:
        version = params.get("protocol_version")
        if version != PROTOCOL_VERSION:
            raise Failure.validation(
                f"{self.name} speaks the plugin protocol {PROTOCOL_VERSION}, not {version}"
            )
        if self._start is not None:
            self._state = self._start(params.get("settings") or {}, dict(os.environ))
        self._started = True
        hello: Dict[str, Any] = {
            "protocol_version": PROTOCOL_VERSION,
            "capabilities": [method for method in _METHODS if method in self._handlers],
        }
        if self.description:
            hello["description"] = self.description
        return hello


def _narrowing(handler: Handler, method: str, params: Dict[str, Any]) -> Dict[str, Any]:
    narrowing = {key: params[key] for key in ("scope", "filters") if params.get(key)}
    accepted = inspect.signature(handler).parameters
    takes_any = any(p.kind is inspect.Parameter.VAR_KEYWORD for p in accepted.values())
    for key in narrowing:
        if not takes_any and key not in accepted:
            raise Failure.unsupported(f"{method} cannot take a {key}")
    return narrowing


def _record(record: Any) -> Dict[str, Any]:
    if not isinstance(record, Record):
        raise TypeError(f"a method returned {type(record).__name__}, not a Record")
    return record.to_json()


def _hit(hit: Union[Record, Tuple[Record, Optional[float]]]) -> Dict[str, Any]:
    record, score = hit if isinstance(hit, tuple) else (hit, None)
    found: Dict[str, Any] = {"record": _record(record)}
    if score is not None:
        found["score"] = float(score)
    return found


def _error(id: Any, code: int, message: str, kind: Optional[str] = None) -> Dict[str, Any]:
    error: Dict[str, Any] = {"code": code, "message": message}
    if kind is not None:
        error["data"] = {"kind": kind}
    return {"jsonrpc": "2.0", "id": id, "error": error}
