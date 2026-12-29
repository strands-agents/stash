"""Session-aware filesystem backend for LangGraph agents using Stash."""

from __future__ import annotations

import logging
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from deepagents.backends.filesystem import FilesystemBackend
from deepagents.backends.protocol import (
    BackendProtocol,
    DeleteResult,
    EditResult,
    FileDownloadResponse,
    FileUploadResponse,
    GlobResult,
    GrepResult,
    LsResult,
    ReadResult,
    WriteResult,
)
from langgraph.config import get_config

from .client import StashClient, StashError
from .types import SessionContext

logger = logging.getLogger(__name__)

_READ_ONLY_MOUNT_ERROR = (
    "The Stash mount is read-only. Use stash_save_note to save durable knowledge."
)


class StashWorkspaceBackend(BackendProtocol):
    """Expose the filesystem root that Stash resolves for the current thread."""

    def __init__(
        self,
        client: StashClient,
    ) -> None:
        self._client = client
        self.virtual_workspace_root = client.virtual_workspace_root

    def workspace_root(self) -> Path:
        """Resolve the Stash mount for the current LangGraph invocation."""
        return self._context().mount_point

    def ls(self, path: str) -> LsResult:
        try:
            return self._backend().ls(path)
        except StashError as error:
            return LsResult(error=self._unavailable(error))

    def read(self, file_path: str, offset: int = 0, limit: int = 2000) -> ReadResult:
        try:
            return self._backend().read(file_path, offset, limit)
        except StashError as error:
            return ReadResult(error=self._unavailable(error))

    def grep(
        self,
        pattern: str,
        path: str | None = None,
        glob: str | None = None,
        *,
        max_count: int | None = None,
        ignore_case: bool = False,
    ) -> GrepResult:
        try:
            return self._backend().grep(
                pattern,
                path,
                glob,
                max_count=max_count,
                ignore_case=ignore_case,
            )
        except StashError as error:
            return GrepResult(error=self._unavailable(error))

    def glob(self, pattern: str, path: str | None = None) -> GlobResult:
        try:
            return self._backend().glob(pattern, path)
        except StashError as error:
            return GlobResult(error=self._unavailable(error))

    def write(self, file_path: str, content: str) -> WriteResult:
        del file_path, content
        return WriteResult(error=_READ_ONLY_MOUNT_ERROR)

    def edit(
        self,
        file_path: str,
        old_string: str,
        new_string: str,
        replace_all: bool = False,
    ) -> EditResult:
        del file_path, old_string, new_string, replace_all
        return EditResult(error=_READ_ONLY_MOUNT_ERROR)

    def delete(self, file_path: str) -> DeleteResult:
        del file_path
        return DeleteResult(error=_READ_ONLY_MOUNT_ERROR)

    def upload_files(self, files: list[tuple[str, bytes]]) -> list[FileUploadResponse]:
        return [
            FileUploadResponse(path=path, error=_READ_ONLY_MOUNT_ERROR)
            for path, _content in files
        ]

    def download_files(self, paths: list[str]) -> list[FileDownloadResponse]:
        try:
            return self._backend().download_files(paths)
        except StashError as error:
            message = self._unavailable(error)
            return [FileDownloadResponse(path=path, error=message) for path in paths]

    def _backend(self) -> FilesystemBackend:
        return FilesystemBackend(root_dir=self.workspace_root(), virtual_mode=True)

    def _session_id(self) -> str:
        try:
            config: Mapping[str, Any] = get_config()
        except RuntimeError as error:
            raise StashError(
                "LangGraphStash: filesystem access requires an active LangGraph invocation."
            ) from error
        configurable = config.get("configurable")
        value = (
            configurable.get("thread_id") if isinstance(configurable, Mapping) else None
        )
        return self._client.validate_session_id(value)

    def _context(self) -> SessionContext:
        return self._client.cached_session(self._session_id())

    @staticmethod
    def _unavailable(error: StashError) -> str:
        message = f"Stash filesystem is unavailable: {error}"
        logger.warning(message)
        return message
