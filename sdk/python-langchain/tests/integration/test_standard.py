"""LangChain's standard retriever conformance suite, run against the real server."""

from __future__ import annotations

from collections.abc import AsyncIterator
from typing import Any

import pytest
from langchain_core.retrievers import BaseRetriever
from langchain_tests.integration_tests.retrievers import RetrieversIntegrationTests

from taguru_langchain import TaguruRetriever

_built: list[TaguruRetriever] = []


class _ClosedTaguruRetriever(TaguruRetriever):
    """A TaguruRetriever that records itself, so the test that built it
    closes the HTTP clients it opened. The suite constructs retrievers
    itself and never closes them."""

    def __init__(self, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        _built.append(self)


class TestTaguruRetrieverStandard(RetrieversIntegrationTests):
    """Inherited: k constructor param, k invoke kwarg, invoke/ainvoke return
    Documents. The connection comes from TAGURU_URL/TAGURU_API_TOKEN, which
    the server fixture exports — the same zero-config path applications use."""

    @pytest.fixture(autouse=True)
    def _seeded_id(self, seeded: str) -> None:
        # The retriever's `context_id` field takes the id (#964); the
        # session-scoped fixture returns the seeded context's.
        self._context_id = seeded

    @pytest.fixture(autouse=True)
    async def _close_built_retrievers(self) -> AsyncIterator[None]:
        yield
        while _built:
            await _built.pop().aclose()

    @property
    def retriever_constructor(self) -> type[BaseRetriever]:
        return _ClosedTaguruRetriever

    @property
    def retriever_constructor_params(self) -> dict[str, object]:
        return {"context_id": self._context_id}

    @property
    def retriever_query_example(self) -> str:
        return "青嶺酒造"
