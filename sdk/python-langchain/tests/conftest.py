"""Fixtures shared by the unit and integration suites."""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest

from taguru_langchain.checkpoints import FilesystemCheckpointStore


@pytest.fixture(autouse=True)
def _close_filesystem_checkpoint_stores(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """Close every FilesystemCheckpointStore a test built once it ends.

    A store holds each source's lock file open until it is closed. Tests
    that leave one to the garbage collector get a ResourceWarning later, in
    whichever test is running then, which breaks a test that asserts it
    caused no warnings."""
    built: list[FilesystemCheckpointStore] = []
    original_init = FilesystemCheckpointStore.__init__

    def recording_init(self: FilesystemCheckpointStore, *args: Any, **kwargs: Any) -> None:
        original_init(self, *args, **kwargs)
        built.append(self)

    monkeypatch.setattr(FilesystemCheckpointStore, "__init__", recording_init)
    yield
    for store in built:
        store.close()
