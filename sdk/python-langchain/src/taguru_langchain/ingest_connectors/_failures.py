from __future__ import annotations

from typing import Final

from taguru import (
    AuthenticationError,
    ConflictError,
    IncompatibleServerError,
    NotFoundError,
    PayloadTooLargeError,
    PermissionDeniedError,
    RequestTimeoutError,
    StorageFullError,
    UnexpectedStatusError,
    ValidationError,
)

from ..ingest import IngestOutcome, _DocumentRejected
from .document import Diagnostic

MAX_CONSECUTIVE_FAILURES: Final = 5

_STOPS_THE_RUN: Final = (
    AuthenticationError,
    PermissionDeniedError,
    NotFoundError,
    IncompatibleServerError,
    StorageFullError,
    UnexpectedStatusError,
)
_COSTS_ONLY_THE_DOCUMENT: Final = (
    _DocumentRejected,
    ValidationError,
    PayloadTooLargeError,
    ConflictError,
    RequestTimeoutError,
)


class IngestFailures:
    def __init__(self) -> None:
        self._streak = 0

    def imported(self) -> None:
        self._streak = 0

    @staticmethod
    def stops_the_run(error: Exception) -> bool:
        return isinstance(error, _STOPS_THE_RUN)

    def costs_only_the_document(self, error: Exception) -> bool:
        if self.stops_the_run(error):
            return False
        if isinstance(error, _COSTS_ONLY_THE_DOCUMENT):
            return True
        self._streak += 1
        return self._streak < MAX_CONSECUTIVE_FAILURES


def failure_message(error: Exception) -> str:
    return str(error) or type(error).__name__


def failure_after_import(
    source: str, outcome: IngestOutcome, error: Exception | None
) -> Diagnostic | None:
    reason = failure_message(error) if error is not None else outcome.embeddings_refresh_warning
    if reason is None:
        return None
    return Diagnostic(
        code="unreadable",
        message=f"imported, but a step after the import failed: {reason}",
        source=source,
    )
