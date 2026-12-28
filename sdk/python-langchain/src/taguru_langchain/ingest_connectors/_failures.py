from __future__ import annotations

from typing import Final

from taguru import (
    AuthenticationError,
    IncompatibleServerError,
    NotFoundError,
    PayloadTooLargeError,
    PermissionDeniedError,
    ValidationError,
)

from ..ingest import _DocumentRejected

MAX_CONSECUTIVE_FAILURES: Final = 5

_STOPS_THE_RUN: Final = (
    AuthenticationError,
    PermissionDeniedError,
    NotFoundError,
    IncompatibleServerError,
)
_COSTS_ONLY_THE_DOCUMENT: Final = (_DocumentRejected, ValidationError, PayloadTooLargeError)


class IngestFailures:
    def __init__(self) -> None:
        self._kind: str | None = None
        self._streak = 0

    def imported(self) -> None:
        self._kind = None
        self._streak = 0

    def costs_only_the_document(self, error: Exception) -> bool:
        if isinstance(error, _STOPS_THE_RUN):
            return False
        if isinstance(error, _COSTS_ONLY_THE_DOCUMENT):
            return True
        kind = type(error).__name__
        self._streak = self._streak + 1 if kind == self._kind else 1
        self._kind = kind
        return self._streak < MAX_CONSECUTIVE_FAILURES


def failure_message(error: Exception) -> str:
    return str(error) or type(error).__name__
