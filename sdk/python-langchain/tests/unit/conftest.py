"""Unit-test helpers: a routed in-memory Taguru server via httpx.MockTransport."""

from __future__ import annotations

import json
import re
from typing import Any

import httpx
import pytest
from taguru import AsyncTaguru, Taguru

AOMINE_ASSOCIATION = {
    "subject": "青嶺酒造",
    "label": "杜氏",
    "object": "高瀬",
    "weight": 1.0,
    "count": 1,
    "attributions": [
        {"source_id": "docs/aomine.md", "weight": 1.0, "count": 1, "paragraph": 1, "section": None}
    ],
}

FACT_ONLY_ASSOCIATION = {
    "subject": "青嶺酒造",
    "label": "創業年",
    "object": "1907年",
    "weight": 1.0,
    "count": 1,
    "attributions": [
        {"source_id": "口伝", "weight": 1.0, "count": 1, "paragraph": None, "section": None}
    ],
}

# Keyed by id (#995); rows name their children by id, as the server's do (#996).
GROUP_ROWS = {
    "gid-brewery": {
        "id": "gid-brewery",
        "name": "brewery",
        "description": "蔵元一式",
        "context_ids": ["id-sake", "id-tea"],
        "group_ids": [],
    },
    "gid-parent": {
        "id": "gid-parent",
        "name": "parent",
        "description": "",
        "context_ids": ["id-sake"],
        "group_ids": ["gid-childg"],
    },
    "gid-childg": {
        "id": "gid-childg",
        "name": "childg",
        "description": "",
        "context_ids": ["id-tea"],
        "group_ids": [],
    },
}


def ok(result: object) -> httpx.Response:
    return httpx.Response(200, json={"result": result, "status": "ok", "time": 0.001})


class FakeServer:
    """Answers the retriever/ingester call surface; records every request."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, Any]] = []
        self.imported: list[str] = []
        # Context names whose graph-lane requests (resolve/activate/
        # citations) should fail with a 500, to exercise cross-context
        # partial-failure handling. Deliberately excludes that context's
        # own /sources/search (the text lane) — see `fail_text_search`
        # below — so a bare single-context retriever can exercise "graph
        # fails, text still returns" with this knob alone.
        self.fail_contexts: set[str] = set()
        # When set, EVERY /sources/search call fails with a 500 — the
        # top-level cross-context one AND a single context's own
        # `Context.search_passages` — to exercise text/graph lane
        # isolation for both the cross-context and bare-context retrievers.
        self.fail_text_search = False
        # Group ids whose GET /groups/{id} fails with a 500 — to exercise a
        # group walk that cannot read a group, at its root or partway down.
        self.fail_groups: set[str] = set()
        # 200 = refreshed; 501 = no embedding provider configured (default);
        # 502 = the provider itself failed. The 501/502 pair both map to
        # EmbeddingUnavailableError, distinguished by its `reason`.
        self.embeddings_refresh_status = 501
        # The refresh error body's `code`, when set — a router's 502
        # `shard_unreachable` is a shard outage, not a provider failure.
        self.embeddings_refresh_code: str | None = None
        self.embeddings_refresh_result: dict[str, Any] = {"embedded": 0, "total": 0}
        # When set, /import fails with a 500 — exercises the "checkpoints
        # survive an import failure" case (issue #211).
        self.fail_import = False
        self.import_status_by_source: dict[str, int] = {}
        # Overrides the one canned ImportOutcome /import always answers
        # with below — set per test to assert a specific server-reported
        # field (e.g. sections_stored/locators_dropped, issue #347) copies
        # through TaguruIngester._record into IngestOutcome correctly.
        self.import_result_override: dict[str, Any] | None = None
        # The context's current source list, and every source
        # `Context.retract_source` has been asked to withdraw (in call
        # order) — backs `sync_object_storage`'s own `retract`/`mirror`
        # deletion-policy tests (issue #351): seed `sources` to simulate
        # what the server already holds, then assert `retracted`.
        self.sources: list[str] = []
        self.retracted: list[str] = []
        # The context's schema document (ADR 0009 §11), or None (the
        # default) for a 404 "no schema" — the same best-effort case
        # TaguruIngester._fetch_schema treats identically to a
        # schema-unaware server, so every pre-existing test keeps
        # exercising the schema-free prompt/checkpoint path unchanged.
        self.schema_document: dict[str, Any] | None = None
        # When set, GET /contexts answers this status (e.g. 403, 404) — to
        # exercise the ingester's id lookup telling "no such context"
        # apart from a listing that failed for another reason.
        self.contexts_listing_status: int | None = None
        # When set, every GET /contexts page carries this as the envelope's
        # top-level `unreached` — a `taguru router` that could not reach a
        # shard, answering a partial directory.
        self.contexts_unreached: list[dict[str, Any]] | None = None

    def handler(self, request: httpx.Request) -> httpx.Response:
        path = request.url.path
        if path == "/version":
            # The client's one-time compatibility preflight (ADR 0005
            # §3.8, §6) — routed ABOVE `self.calls.append` below and
            # not itself recorded, so it doesn't pollute the exact
            # call-list assertions the rest of this suite makes, and
            # doesn't need every existing test to route a path it
            # never used to send.
            return httpx.Response(
                200,
                json={"server": "0.6.0", "http_contract": {"current": 2, "supported": [2]}},
            )
        if path == "/contexts" and request.method == "GET":
            # The ingester/retriever resolve their configured context
            # NAMES to the ids every /contexts/{id}/… route takes
            # (#964) — routed above `self.calls.append` like /version,
            # so the resolution round trip doesn't pollute the exact
            # call-list assertions below.
            if self.contexts_listing_status is not None:
                return httpx.Response(
                    self.contexts_listing_status,
                    json={
                        "status": "error",
                        "code": "simulated",
                        "error": "simulated listing failure",
                        "time": 0.001,
                    },
                )

            def row(name: str) -> dict[str, Any]:
                return {
                    "id": f"id-{name}",
                    "name": name,
                    "description": "",
                    "pinned": False,
                    "loaded": False,
                    "dice_floor": None,
                    "semantic_floor": None,
                    "stats": {
                        "associations": 0,
                        "concepts": 0,
                        "labels": 0,
                        "sources": 0,
                        "footprint_bytes": 0,
                        "dead_edges": 0,
                        "dead_attributions": 0,
                        "arena_slack": 0,
                        "unsourced_edges": 0,
                        "unsourced_weight": 0.0,
                        "top_concepts": [],
                        "label_sample": [],
                    },
                    "usage": {
                        "reads": 0,
                        "empty_reads": 0,
                        "writes": 0,
                        "last_read_epoch": 0,
                        "last_write_epoch": 0,
                    },
                }

            rows = [] if request.url.params.get("after") else [row("sake"), row("tea")]
            listing = ok({"total": 2, "contexts": rows})
            if self.contexts_unreached is not None:
                listing = httpx.Response(
                    200,
                    json={
                        "result": {"total": 2, "contexts": rows},
                        "status": "ok",
                        "time": 0.001,
                        "unreached": self.contexts_unreached,
                    },
                )
            return listing
        body: Any = None
        if request.content:
            try:
                body = json.loads(request.content)
            except json.JSONDecodeError:
                body = request.content.decode("utf-8")
        self.calls.append((path, body))
        context_match = re.match(r"^/contexts/([^/]+)/", path)
        if (
            context_match
            and context_match.group(1) in self.fail_contexts
            and not path.endswith("/sources/search")
        ):
            return httpx.Response(
                500,
                json={
                    "status": "error",
                    "code": "internal",
                    "error": "simulated failure",
                    "time": 0.001,
                },
            )
        if path.startswith("/groups/"):
            group_id = path.removeprefix("/groups/")
            if group_id in self.fail_groups:
                return httpx.Response(
                    500,
                    json={
                        "status": "error",
                        "code": "internal",
                        "error": "simulated failure",
                        "time": 0.001,
                    },
                )
            row = GROUP_ROWS.get(group_id)
            if row is None:
                return httpx.Response(
                    404,
                    json={
                        "status": "error",
                        "code": "no_group",
                        "error": "group not found",
                        "time": 0.001,
                    },
                )
            return ok(row)
        if path == "/sources/search":
            if self.fail_text_search:
                return httpx.Response(
                    500,
                    json={
                        "status": "error",
                        "code": "internal",
                        "error": "simulated failure",
                        "time": 0.001,
                    },
                )
            # The cross-context search: one tagged hit per target, already
            # rank-interleaved the way the server merges, the plan listing
            # every target (#151). Targets resolve as the server's own
            # `cross_targets` does: direct ids first, then every `group`'s
            # transitive members in id order, deduped; an unknown `group`
            # refuses the whole request.
            if len(body.get("context_ids", [])) > 1000:
                # The server's input-items cap on a cross search's list.
                return httpx.Response(
                    400,
                    json={
                        "status": "error",
                        "code": "over_limit",
                        "error": "'context_ids' lists more than 1000 items",
                        "time": 0.001,
                    },
                )
            targets = list(dict.fromkeys(body.get("context_ids", [])))
            members: set[str] = set()
            pending = list(body.get("group_ids", []))
            while pending:
                group = GROUP_ROWS.get(pending.pop())
                if group is None:
                    return httpx.Response(
                        404,
                        json={
                            "status": "error",
                            "code": "no_group",
                            "error": "group not found",
                            "time": 0.001,
                        },
                    )
                members.update(group["context_ids"])
                pending.extend(group["group_ids"])
            targets.extend(sorted(members - set(targets)))
            return ok(
                {
                    "plan": {
                        "contexts": [
                            {
                                "context_id": context_id,
                                "context_name": context_id.removeprefix("id-"),
                                "lanes": {
                                    "bm25": {"ran": True},
                                    "vector": {
                                        "ran": False,
                                        "reason": "no embedding provider is configured",
                                    },
                                },
                            }
                            for context_id in targets
                        ]
                    },
                    "hits": [
                        {
                            "context_id": context_id,
                            "context_name": context_id.removeprefix("id-"),
                            "source_id": f"docs/{context_id.removeprefix('id-')}.md",
                            "paragraph": 0,
                            "score": 2.0,
                            "text": f"{context_id.removeprefix('id-')} の段落。",
                            "lanes": {"bm25": {"rank": 0, "score": 2.0}},
                        }
                        for context_id in targets
                    ],
                }
            )
        if path.endswith("/resolve"):
            hits = (
                [{"name": "青嶺酒造", "score": 1.0, "tier": "lexical", "kind": "exact"}]
                if "青嶺" in body["cue"]
                else []
            )
            return ok(hits)
        if path.endswith("/activate"):
            return ok(
                {
                    "total": 2,
                    "matches": [
                        {"strength": 0.9, "path": ["青嶺酒造"], "association": AOMINE_ASSOCIATION},
                        {
                            "strength": 0.5,
                            "path": ["青嶺酒造"],
                            "association": FACT_ONLY_ASSOCIATION,
                        },
                    ],
                }
            )
        if path.endswith("/citations"):
            return ok(
                {
                    "text": "杜氏は高瀬である。",
                    "source_id": body["source_id"],
                    "section": "人物",
                    "locator": {"kind": "page", "value": "3"},
                    "annotations": [
                        {
                            "id": "note-toji",
                            "source_id": body["source_id"],
                            "body": "高瀬は二代目",
                            "created_at": 1,
                            "paragraph": 1,
                            "author": "reader",
                            "stale": True,
                        }
                    ],
                    "annotations_omitted": 2,
                }
            )
        if path.endswith("/sources/search"):
            if self.fail_text_search:
                return httpx.Response(
                    500,
                    json={
                        "status": "error",
                        "code": "internal",
                        "error": "simulated failure",
                        "time": 0.001,
                    },
                )
            return ok(
                {
                    "plan": {
                        "contexts": [
                            {
                                "context_id": "id-sake",
                                "context_name": "sake",
                                "lanes": {
                                    "bm25": {"ran": True},
                                    "vector": {
                                        "ran": False,
                                        "reason": "no embedding provider is configured",
                                    },
                                },
                            }
                        ]
                    },
                    "hits": [
                        {
                            "source_id": "docs/aomine.md",
                            "paragraph": 1,
                            "score": 3.0,
                            "text": "杜氏は高瀬である。",
                            "lanes": {"bm25": {"rank": 0, "score": 3.0}},
                        },
                        {
                            "source_id": "docs/other.md",
                            "paragraph": 0,
                            "score": 1.0,
                            "text": "別の文書の段落。",
                            "section": "比較表",
                            "locator": {"kind": "table", "value": "2"},
                            "annotations": [
                                {
                                    "id": "note-other",
                                    "source_id": "docs/other.md",
                                    "body": "表は2019年版",
                                    "created_at": 2,
                                    "stale": False,
                                }
                            ],
                            "lanes": {"bm25": {"rank": 1, "score": 1.0}},
                        },
                    ],
                }
            )
        if path.endswith("/labels"):
            return ok({"total": 2, "labels": ["代表銘柄", "杜氏"]})
        if path.endswith("/schema") and request.method == "GET":
            if self.schema_document is None:
                return httpx.Response(
                    404,
                    json={
                        "status": "error",
                        "code": "no_schema",
                        "error": "context has no schema document",
                        "time": 0.001,
                    },
                )
            return ok(self.schema_document)
        if path.endswith("/sources/retract"):
            source = body["source_id"]
            if source in self.sources:
                self.sources.remove(source)
            self.retracted.append(source)
            return ok({"associations_touched": 0, "passage_removed": True})
        if path.endswith("/sources") and request.method == "GET":
            params = request.url.params
            prefix = params.get("prefix")
            after = params.get("after")
            limit_raw = params.get("limit")
            limit = int(limit_raw) if limit_raw is not None else None
            candidates = sorted(s for s in self.sources if prefix is None or s.startswith(prefix))
            # `total` is the prefix-filtered count, BEFORE `after`/`limit`
            # slice it down for this one page — matching the real server's
            # own SourcePage contract (src/api/sources.rs).
            total = len(candidates)
            if after is not None:
                candidates = [s for s in candidates if s > after]
            if limit is not None:
                candidates = candidates[:limit]
            return ok(
                {
                    "total": total,
                    "entries": [{"id": source} for source in candidates],
                }
            )
        if path == "/import":
            if self.fail_import:
                return httpx.Response(
                    500,
                    json={
                        "status": "error",
                        "code": "internal",
                        "error": "simulated import failure",
                        "time": 0.001,
                    },
                )
            batch = request.content.decode("utf-8")
            for source, status in self.import_status_by_source.items():
                if json.dumps(source) in batch:
                    return httpx.Response(
                        status,
                        json={
                            "status": "error",
                            "code": "simulated",
                            "error": f"simulated {status}",
                            "time": 0.001,
                        },
                    )
            self.imported.append(body if isinstance(body, str) else "")
            batch_result = self.import_result_override or {
                "context_id": "sake",
                "source_id": "docs/aomine.md",
                "created": False,
                "retracted": 0,
                "associations": 2,
                "aliases": 1,
                "passage_stored": True,
                "passage_dropped": False,
                "questions_stored": 1,
                "questions_dropped": 0,
                "sections_stored": 0,
                "sections_dropped": 0,
                "locators_stored": 0,
                "locators_dropped": 0,
                "association_paragraphs_dropped": 0,
            }
            return ok({"batches": [batch_result]})
        if path.endswith("/embeddings/refresh"):
            if self.embeddings_refresh_status == 200:
                return ok(self.embeddings_refresh_result)
            message = "no provider" if self.embeddings_refresh_status == 501 else "provider failed"
            refusal: dict[str, Any] = {"status": "error", "error": message, "time": 0.001}
            if self.embeddings_refresh_code is not None:
                refusal["code"] = self.embeddings_refresh_code
            return httpx.Response(self.embeddings_refresh_status, json=refusal)
        raise AssertionError(f"unrouted path: {path}")


@pytest.fixture
def fake_server() -> FakeServer:
    return FakeServer()


@pytest.fixture
def sync_client(fake_server: FakeServer) -> Taguru:
    transport = httpx.MockTransport(fake_server.handler)
    return Taguru("http://test", api_key="", http_client=httpx.Client(transport=transport))


@pytest.fixture
def async_client(fake_server: FakeServer) -> AsyncTaguru:
    transport = httpx.MockTransport(fake_server.handler)
    return AsyncTaguru(
        "http://test", api_key="", http_client=httpx.AsyncClient(transport=transport)
    )
