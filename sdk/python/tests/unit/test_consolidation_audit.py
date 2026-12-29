from __future__ import annotations

import json
from typing import Any

import httpx

from .conftest import ok_response, sync_client

AUDIT: dict[str, Any] = {
    "detector": "consolidation/1",
    "staleness": {"total": 0, "undatable": 0, "candidates": []},
}


def _bodies_of(calls: list[httpx.Request]) -> list[Any]:
    return [json.loads(request.content) for request in calls]


def test_audit_consolidation_forwards_the_walk_cursor() -> None:
    calls: list[httpx.Request] = []

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(request)
        return ok_response(AUDIT)

    context = sync_client(handler).context("aomine")
    assert context.audit_consolidation(["staleness"]) == AUDIT
    context.audit_consolidation(["staleness"], limit=1000, after={"staleness": ""})
    context.audit_consolidation(["staleness"], after={"staleness": "00f1a2b3c4d5e6f7"})

    assert [request.url.path for request in calls] == ["/contexts/aomine/consolidation/audit"] * 3
    assert _bodies_of(calls) == [
        {"checks": ["staleness"]},
        {"checks": ["staleness"], "limit": 1000, "after": {"staleness": ""}},
        {"checks": ["staleness"], "after": {"staleness": "00f1a2b3c4d5e6f7"}},
    ]
