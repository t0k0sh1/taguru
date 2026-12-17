"""TaguruRetriever against a routed fake server (no LLM involved)."""

from __future__ import annotations

import asyncio
from typing import Any

import pytest
from pydantic import ValidationError as PydanticValidationError
from taguru import (
    Activation,
    ActivationPage,
    Association,
    AsyncTaguru,
    Attribution,
    Citation,
    Taguru,
    TaguruError,
    TieredResolution,
)

from taguru_langchain import TaguruRetriever

from .conftest import GROUP_ROWS, FakeServer


def make_retriever(
    sync_client: Taguru, async_client: AsyncTaguru, **kwargs: Any
) -> TaguruRetriever:
    return TaguruRetriever(
        context_id="sake", client=sync_client, async_client=async_client, **kwargs
    )


def test_both_lanes_merge_and_dedup(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    retriever = make_retriever(sync_client, async_client)
    documents = retriever.invoke("青嶺酒造")

    # The (docs/aomine.md, 1) paragraph surfaced in BOTH lanes → one Document.
    merged = [d for d in documents if d.metadata.get("lane") == "graph+text"]
    assert len(merged) == 1
    top = merged[0]
    assert top.page_content == "杜氏は高瀬である。"
    assert top.metadata["source"] == "docs/aomine.md"
    assert top.metadata["paragraph"] == 1
    assert top.metadata["section"] == "人物"  # graph lane brought the citation's section
    assert top.metadata["locator"] == {"kind": "page", "value": "3"}  # ... and its locator
    assert top.metadata["associations"][0]["label"] == "杜氏"
    assert top.metadata["lanes"]["bm25"]["rank"] == 0
    # ADR 0067: readers' notes ride beside the verbatim text, never in it.
    assert top.metadata["annotations"] == [
        {
            "id": "note-toji",
            "body": "高瀬は二代目",
            "paragraph": 1,
            "author": "reader",
            "stale": True,
            "created_at": 1,
        }
    ]
    assert top.metadata["annotations_omitted"] == 2
    # Dual-lane evidence outranks everything single-lane.
    assert documents[0] is top

    # The graph-only fact (no stored passage) still became a Document.
    facts = [d for d in documents if d.metadata["paragraph"] is None]
    assert len(facts) == 1
    assert facts[0].page_content == "青嶺酒造 創業年 1907年"
    assert facts[0].metadata["lane"] == "graph"
    assert facts[0].metadata["source"] == "口伝"

    # The text-only hit is present and tagged.
    text_only = [d for d in documents if d.metadata.get("lane") == "text"]
    assert [d.metadata["source"] for d in text_only] == ["docs/other.md"]
    # ADR 0060 §2.8: a text-lane hit carries its own section and locator.
    assert text_only[0].metadata["section"] == "比較表"
    assert text_only[0].metadata["locator"] == {"kind": "table", "value": "2"}
    assert facts[0].metadata["section"] is None
    assert facts[0].metadata["locator"] is None
    assert facts[0].metadata["annotations"] == []
    assert facts[0].metadata["annotations_omitted"] == 0
    assert text_only[0].metadata["annotations"] == [
        {
            "id": "note-other",
            "body": "表は2019年版",
            "paragraph": None,
            "author": None,
            "stale": False,
            "created_at": 2,
        }
    ]
    assert text_only[0].metadata["annotations_omitted"] == 0


async def test_async_lane_matches_sync(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    retriever = make_retriever(sync_client, async_client)
    sync_documents = retriever.invoke("青嶺酒造")
    async_documents = await retriever.ainvoke("青嶺酒造")
    assert [d.page_content for d in async_documents] == [d.page_content for d in sync_documents]
    assert [d.metadata["lane"] for d in async_documents] == [
        d.metadata["lane"] for d in sync_documents
    ]


def test_lane_toggles(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    graph_only = make_retriever(sync_client, async_client, include_text=False)
    documents = graph_only.invoke("青嶺酒造")
    assert all("graph" in d.metadata["lane"] for d in documents)
    assert not any(path.endswith("/sources/search") for path, _ in fake_server.calls)

    fake_server.calls.clear()
    text_only = make_retriever(sync_client, async_client, include_graph=False)
    documents = text_only.invoke("青嶺酒造")
    assert all(d.metadata["lane"] == "text" for d in documents)
    assert not any(path.endswith("/resolve") for path, _ in fake_server.calls)


def test_unresolvable_cue_still_serves_the_text_lane(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = make_retriever(sync_client, async_client)
    documents = retriever.invoke("無関係な話題")
    assert documents
    assert all(d.metadata["lane"] == "text" for d in documents)


def test_k_truncates(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    retriever = make_retriever(sync_client, async_client, k=1)
    documents = retriever.invoke("青嶺酒造")
    assert len(documents) == 1


def test_graph_only_facts_can_be_switched_off(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = make_retriever(sync_client, async_client, include_graph_only_facts=False)
    documents = retriever.invoke("青嶺酒造")
    assert all(d.metadata["paragraph"] is not None for d in documents)


def test_a_target_is_required(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    with pytest.raises(PydanticValidationError, match="name a target"):
        TaguruRetriever(client=sync_client, async_client=async_client)


def test_cross_contexts_tag_documents_and_share_one_text_call(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    documents = retriever.invoke("青嶺酒造")

    # Every Document names the context it came from.
    assert all(d.metadata["context"] in {"id-sake", "id-tea"} for d in documents)
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}

    # The graph lane ran per context; the text lane rode the server's own
    # cross-context search — one top-level call naming both targets.
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    # Cross targets are context ids (#965): the graph lane addresses the
    # per-context routes with them directly.
    assert resolves == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-sake", "id-tea"], "query": "青嶺酒造", "limit": 5}
    ]

    # Same source id in two contexts stays two Documents (keys carry context).
    graph_backed = [d for d in documents if "graph" in d.metadata["lane"]]
    by_context = {d.metadata["context"] for d in graph_backed}
    assert by_context == {"id-sake", "id-tea"}


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_groups_resolve_to_members_nested_children_included(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    lane: str,
) -> None:
    # gid-childg is named twice — as a root and as gid-parent's child.
    retriever = TaguruRetriever(
        group_ids=["gid-parent", "gid-childg"], client=sync_client, async_client=async_client
    )
    if lane == "sync":
        documents = retriever.invoke("青嶺酒造")
    else:
        documents = await retriever.ainvoke("青嶺酒造")

    # parent reaches sake directly and tea through its child group — walked
    # one get per group reached (#1024), each group once, never the whole
    # directory listing — for the per-context graph lane. The text lane
    # names the groups themselves and the server expands them: a group may
    # reach more contexts than one request's `context_ids` cap allows.
    fetched = [path for path, _ in fake_server.calls if path.startswith("/groups")]
    assert sorted(fetched) == ["/groups/gid-childg", "/groups/gid-parent"]
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"group_ids": ["gid-parent", "gid-childg"], "query": "青嶺酒造", "limit": 5}
    ]
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}


def test_a_group_id_names_one_group_and_a_name_names_none(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Names are not unique (#995): a second "childg" leaves the id
    # unambiguous — gid-childg reaches tea only, never the twin's member.
    twin = {"id": "gid-twin", "name": "childg", "description": "", "group_ids": []}
    monkeypatch.setitem(GROUP_ROWS, "gid-twin", {**twin, "context_ids": ["id-other"]})
    by_id = TaguruRetriever(
        context_ids=["id-sake"],
        group_ids=["gid-childg"],
        client=sync_client,
        async_client=async_client,
    )
    by_id.invoke("青嶺酒造")
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-sake"], "group_ids": ["gid-childg"], "query": "青嶺酒造", "limit": 5}
    ]
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]
    # A display name in group_ids is not an id (#997): it resolves nothing
    # (404), so it drops out of the text lane too — sent on, it would refuse
    # the whole search — and the direct target stands alone.
    fake_server.calls.clear()
    by_name = TaguruRetriever(
        context_ids=["id-sake"], group_ids=["childg"], client=sync_client, async_client=async_client
    )
    by_name.invoke("青嶺酒造")
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [{"context_ids": ["id-sake"], "query": "青嶺酒造", "limit": 5}]


def test_still_resolves_the_groups_it_can_when_one_group_fails_to_fetch(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = TaguruRetriever(
        group_ids=["gid-parent", "gid-no-such-group"],
        client=sync_client,
        async_client=async_client,
    )
    documents = retriever.invoke("青嶺酒造")
    # parent's members (sake, tea) still come back even though the
    # sibling group 404s.
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}


async def test_async_still_resolves_the_groups_it_can_when_one_group_fails_to_fetch(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = TaguruRetriever(
        group_ids=["gid-parent", "gid-no-such-group"],
        client=sync_client,
        async_client=async_client,
    )
    documents = await retriever.ainvoke("青嶺酒造")
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}


def test_a_group_that_fails_to_read_refuses_a_groups_only_retrieval(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    # Nothing but groups to search: an unreadable group is the
    # caller's error, never an empty result that looks complete.
    fake_server.fail_groups = {"gid-childg"}
    retriever = TaguruRetriever(
        group_ids=["gid-parent"], client=sync_client, async_client=async_client
    )
    with pytest.raises(TaguruError):
        retriever.invoke("青嶺酒造")
    assert not [path for path, _ in fake_server.calls if path == "/sources/search"]


async def test_async_a_group_that_fails_to_read_refuses_a_groups_only_retrieval(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_groups = {"gid-parent"}
    retriever = TaguruRetriever(
        group_ids=["gid-parent"], client=sync_client, async_client=async_client
    )
    with pytest.raises(TaguruError):
        await retriever.ainvoke("青嶺酒造")


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_a_walk_failing_partway_keeps_the_members_reached_beside_direct_targets(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    # gid-parent reads; its child gid-childg fails. The members already
    # reached (sake) still get a graph lane beside the direct target, and
    # the text lane hands the group itself to the server to expand.
    fake_server.fail_groups = {"gid-childg"}
    retriever = TaguruRetriever(
        context_ids=["id-tea"],
        group_ids=["gid-parent"],
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        retriever.invoke("青嶺酒造")
    else:
        await retriever.ainvoke("青嶺酒造")
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-tea"], "group_ids": ["gid-parent"], "query": "青嶺酒造", "limit": 5}
    ]
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_a_failed_group_keeps_its_siblings_members_in_the_same_storey(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    # gid-brewery fails and is named first; its sibling gid-parent still
    # reads, and its member (sake) gets a graph lane beside the direct target.
    fake_server.fail_groups = {"gid-brewery"}
    retriever = TaguruRetriever(
        context_ids=["id-tea"],
        group_ids=["gid-brewery", "gid-parent"],
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        retriever.invoke("青嶺酒造")
    else:
        await retriever.ainvoke("青嶺酒造")
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {
            "context_ids": ["id-tea"],
            "group_ids": ["gid-brewery", "gid-parent"],
            "query": "青嶺酒造",
            "limit": 5,
        }
    ]
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]


# ``context_id`` combined with the cross fields: it leads the target list —
# pinned identically in the TypeScript suite so the twins cannot drift again.
@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_context_id_leads_when_combined_with_context_ids(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    retriever = TaguruRetriever(
        context_id="id-tea",
        context_ids=["id-sake", "id-tea"],
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        retriever.invoke("青嶺酒造")
    else:
        await retriever.ainvoke("青嶺酒造")
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-tea", "id-sake"], "query": "青嶺酒造", "limit": 5}
    ]


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_context_id_is_searched_beside_a_groups_members(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    retriever = TaguruRetriever(
        context_id="id-sake",
        group_ids=["gid-childg"],
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        retriever.invoke("青嶺酒造")
    else:
        await retriever.ainvoke("青嶺酒造")
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert sorted(resolves) == ["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-sake"], "group_ids": ["gid-childg"], "query": "青嶺酒造", "limit": 5}
    ]


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_context_id_is_the_fallback_when_the_group_fails_to_read(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    fake_server.fail_groups = {"gid-brewery"}
    retriever = TaguruRetriever(
        context_id="id-sake",
        group_ids=["gid-brewery"],
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        retriever.invoke("青嶺酒造")
    else:
        await retriever.ainvoke("青嶺酒造")
    resolves = [path for path, _ in fake_server.calls if path.endswith("/resolve")]
    assert resolves == ["/contexts/id-sake/resolve"]
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [
        {"context_ids": ["id-sake"], "group_ids": ["gid-brewery"], "query": "青嶺酒造", "limit": 5}
    ]


def test_keeps_a_healthy_targets_graph_docs_when_another_targets_graph_lane_errors(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    # The graph lane addresses tea by its id (#964).
    fake_server.fail_contexts.add("id-tea")
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    documents = retriever.invoke("青嶺酒造")

    # sake's graph lane never touched the failing context, so its docs
    # still show up.
    graph_docs = [d for d in documents if "graph" in d.metadata["lane"]]
    assert graph_docs
    assert all(d.metadata["context"] == "id-sake" for d in graph_docs)
    # tea's cross-context text hit isn't a per-context call, so it
    # still shows up despite tea's graph lane failing.
    assert any(d.metadata["context"] == "id-tea" for d in documents)


async def test_async_keeps_a_healthy_targets_graph_docs_when_another_targets_graph_lane_errors(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    # The graph lane addresses tea by its id (#964).
    fake_server.fail_contexts.add("id-tea")
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    documents = await retriever.ainvoke("青嶺酒造")

    graph_docs = [d for d in documents if "graph" in d.metadata["lane"]]
    assert graph_docs
    assert all(d.metadata["context"] == "id-sake" for d in graph_docs)
    assert any(d.metadata["context"] == "id-tea" for d in documents)


def test_keeps_the_graph_lanes_docs_when_the_text_lane_errors(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_text_search = True
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    documents = retriever.invoke("青嶺酒造")

    # The one cross-context /sources/search call 500s, but it is not a
    # per-target call — both targets' already-fetched graph lanes must
    # survive it rather than being wiped out along with the text hits.
    assert documents
    assert all("graph" in d.metadata["lane"] for d in documents)
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}


async def test_async_keeps_the_graph_lanes_docs_when_the_text_lane_errors(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_text_search = True
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    documents = await retriever.ainvoke("青嶺酒造")

    assert documents
    assert all("graph" in d.metadata["lane"] for d in documents)
    assert {d.metadata["context"] for d in documents} == {"id-sake", "id-tea"}


# -- single-context (bare `context_id=...`) lane isolation ------------------------
# The multi-context branch above already isolates one target's graph lane
# from another's, and the text lane from the graph lane; a bare
# `context_id=...` retriever used to have NO such isolation at all — either
# lane raising took the whole call down with it.


def test_bare_context_graph_failure_still_returns_the_text_lanes_hits(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_contexts.add("sake")  # kills resolve/activate, not search_passages
    retriever = make_retriever(sync_client, async_client)
    documents = retriever.invoke("青嶺酒造")

    assert documents
    assert all(d.metadata["lane"] == "text" for d in documents)


async def test_async_bare_context_graph_failure_still_returns_the_text_lanes_hits(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_contexts.add("sake")
    retriever = make_retriever(sync_client, async_client)
    documents = await retriever.ainvoke("青嶺酒造")

    assert documents
    assert all(d.metadata["lane"] == "text" for d in documents)


def test_bare_context_both_lanes_failing_raises_instead_of_returning_nothing(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_contexts.add("sake")
    fake_server.fail_text_search = True
    retriever = make_retriever(sync_client, async_client)

    with pytest.raises(Exception, match="simulated failure"):
        retriever.invoke("青嶺酒造")


async def test_async_bare_context_both_lanes_failing_raises_instead_of_returning_nothing(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_contexts.add("sake")
    fake_server.fail_text_search = True
    retriever = make_retriever(sync_client, async_client)

    with pytest.raises(Exception, match="simulated failure"):
        await retriever.ainvoke("青嶺酒造")


def test_bare_context_sole_graph_lane_failing_raises(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A disabled lane is not a healthy one: with a single lane enabled,
    its failure alone must surface as "retrieval is broken", never as an
    empty "nothing found"."""
    fake_server.fail_contexts.add("sake")
    retriever = make_retriever(sync_client, async_client, include_text=False)

    with pytest.raises(Exception, match="simulated failure"):
        retriever.invoke("青嶺酒造")


def test_bare_context_sole_text_lane_failing_raises(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_text_search = True
    retriever = make_retriever(sync_client, async_client, include_graph=False)

    with pytest.raises(Exception, match="simulated failure"):
        retriever.invoke("青嶺酒造")


async def test_async_bare_context_sole_graph_lane_failing_raises(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_contexts.add("sake")
    retriever = make_retriever(sync_client, async_client, include_text=False)

    with pytest.raises(Exception, match="simulated failure"):
        await retriever.ainvoke("青嶺酒造")


async def test_async_bare_context_sole_text_lane_failing_raises(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_text_search = True
    retriever = make_retriever(sync_client, async_client, include_graph=False)

    with pytest.raises(Exception, match="simulated failure"):
        await retriever.ainvoke("青嶺酒造")


# -- multi-target: the same "every lane failed" rule ----------------------------
# Per-target isolation keeps one failing target from blanking the rest; it
# is not a licence to answer [] when NOTHING answered.


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_multi_target_every_lane_failing_raises_instead_of_returning_nothing(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    fake_server.fail_contexts.update({"id-sake", "id-tea"})
    fake_server.fail_text_search = True
    retriever = TaguruRetriever(
        context_ids=["id-sake", "id-tea"], client=sync_client, async_client=async_client
    )
    with pytest.raises(TaguruError, match="simulated failure"):
        if lane == "sync":
            retriever.invoke("青嶺酒造")
        else:
            await retriever.ainvoke("青嶺酒造")


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_multi_target_sole_text_lane_failing_raises(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, lane: str
) -> None:
    fake_server.fail_text_search = True
    retriever = TaguruRetriever(
        group_ids=["gid-brewery"],
        include_graph=False,
        client=sync_client,
        async_client=async_client,
    )
    with pytest.raises(TaguruError, match="simulated failure"):
        if lane == "sync":
            retriever.invoke("青嶺酒造")
        else:
            await retriever.ainvoke("青嶺酒造")


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_an_empty_group_does_not_mask_a_text_lane_failure(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    monkeypatch: pytest.MonkeyPatch,
    lane: str,
) -> None:
    """No member means no graph request ran: the graph lane did nothing
    and must not count as healthy beside the one search that failed."""
    empty = {"id": "gid-empty", "name": "empty", "description": ""}
    monkeypatch.setitem(GROUP_ROWS, "gid-empty", {**empty, "context_ids": [], "group_ids": []})
    fake_server.fail_text_search = True
    retriever = TaguruRetriever(
        group_ids=["gid-empty"],
        client=sync_client,
        async_client=async_client,
    )
    with pytest.raises(TaguruError, match="simulated failure"):
        if lane == "sync":
            retriever.invoke("青嶺酒造")
        else:
            await retriever.ainvoke("青嶺酒造")


@pytest.mark.parametrize("lane", ["sync", "async"])
async def test_a_group_past_the_context_ids_cap_still_feeds_the_text_lane(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    monkeypatch: pytest.MonkeyPatch,
    lane: str,
) -> None:
    """A group may reach more contexts than one request may list (the
    server's 1000-item cap): expanded client-side into `context_ids`, the
    search was a 400 and the text lane came back silently empty. Named as
    a group, the server expands it."""
    members = [f"id-m{index:04}" for index in range(1001)]
    huge = {"id": "gid-huge", "name": "huge", "description": "", "group_ids": []}
    monkeypatch.setitem(GROUP_ROWS, "gid-huge", {**huge, "context_ids": members})
    retriever = TaguruRetriever(
        group_ids=["gid-huge"],
        include_graph=False,
        k=2000,
        client=sync_client,
        async_client=async_client,
    )
    if lane == "sync":
        documents = retriever.invoke("青嶺酒造")
    else:
        documents = await retriever.ainvoke("青嶺酒造")
    cross_searches = [body for path, body in fake_server.calls if path == "/sources/search"]
    assert cross_searches == [{"group_ids": ["gid-huge"], "query": "青嶺酒造", "limit": 5}]
    assert len(documents) == 1001


# -- async citation fetches run concurrently, not sequentially ------------------


class _ConcurrencyProbeContext:
    """A minimal fake `Context` exposing just enough of the graph-lane
    surface (`resolve`/`activate`/`cite_passage`) to drive `_agraph_lane`
    with TWO citable attributions — the shared FakeServer fixture's own
    activation fixture never surfaces more than one, so a purpose-built
    fake is what actually lets this prove overlap, not just a call count.
    """

    def __init__(self) -> None:
        self.max_concurrent = 0
        self._current = 0
        self.cite_calls: list[tuple[str, int]] = []

    async def resolve(self, *args: Any, **kwargs: Any) -> list[TieredResolution]:
        return [TieredResolution(name="青嶺酒造", score=1.0, tier="lexical", kind="exact")]

    async def activate(self, *args: Any, **kwargs: Any) -> ActivationPage:
        association = Association(
            subject="青嶺酒造",
            label="杜氏",
            object="高瀬",
            weight=1.0,
            count=1,
            attributions=[
                Attribution(source_id="docs/a.md", weight=1.0, count=1, paragraph=0),
                Attribution(source_id="docs/b.md", weight=1.0, count=1, paragraph=0),
            ],
        )
        activation = Activation(strength=1.0, path=["青嶺酒造"], association=association)
        return ActivationPage(total=1, matches=[activation])

    async def cite_passage(self, source_id: str, paragraph: int) -> Citation:
        self.cite_calls.append((source_id, paragraph))
        self._current += 1
        self.max_concurrent = max(self.max_concurrent, self._current)
        await asyncio.sleep(0.01)  # long enough for a truly concurrent sibling to overlap
        self._current -= 1
        return Citation(text=f"text of {source_id}", source_id=source_id)


async def test_agraph_lane_fetches_citations_concurrently_not_sequentially(
    sync_client: Taguru, async_client: AsyncTaguru, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe = _ConcurrencyProbeContext()
    monkeypatch.setattr(async_client, "context", lambda name: probe)
    retriever = TaguruRetriever(
        context_id="sake", client=sync_client, async_client=async_client, include_text=False
    )

    documents = await retriever.ainvoke("青嶺酒造")

    # Both citations were in flight at once — the sequential for-loop this
    # replaces could never reach max_concurrent > 1.
    assert probe.max_concurrent == 2
    assert set(probe.cite_calls) == {("docs/a.md", 0), ("docs/b.md", 0)}
    # Ordering survives the switch to gather: identical to what a
    # sequential fetch over the same wanted-pairs order would have
    # produced.
    assert [d.metadata["source"] for d in documents] == ["docs/a.md", "docs/b.md"]


class _FailingCiteContext(_ConcurrencyProbeContext):
    """Like the concurrency probe, but the FIRST citation lookup raises a
    non-404 error while the second is still sleeping — the shape that
    proves the lane cancels its siblings instead of orphaning them."""

    def __init__(self) -> None:
        super().__init__()
        self.started = 0
        self.cancelled = 0

    async def cite_passage(self, source_id: str, paragraph: int) -> Citation:
        self.started += 1
        if source_id == "docs/a.md":
            raise ValueError("boom")  # a non-NotFoundError, must propagate
        try:
            await asyncio.sleep(1.0)  # long; a live sibling would outlast the raise
        except asyncio.CancelledError:
            self.cancelled += 1
            raise
        return Citation(text="unreached", source_id=source_id)


async def test_agraph_lane_cancels_sibling_fetches_when_one_raises(
    sync_client: Taguru, async_client: AsyncTaguru, monkeypatch: pytest.MonkeyPatch
) -> None:
    probe = _FailingCiteContext()
    monkeypatch.setattr(async_client, "context", lambda name: probe)
    retriever = TaguruRetriever(
        context_id="sake", client=sync_client, async_client=async_client, include_text=False
    )

    # Driven at the lane directly: `_aget_relevant_documents`'s bare-context
    # path deliberately tolerates a graph-lane failure (that isolation has
    # its own tests), which would hide the cancellation behavior under test.
    with pytest.raises(ValueError, match="boom"):
        await retriever._agraph_lane(async_client, "sake", "青嶺酒造")

    # The error propagates (not swallowed as a 404 would be), and the still
    # in-flight sibling is cancelled rather than left to run on as an
    # orphaned "Task exception was never retrieved" task.
    assert probe.started == 2
    assert probe.cancelled == 1


async def test_async_cross_matches_sync(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    retriever = TaguruRetriever(
        context_ids=["id-sake"],
        group_ids=["gid-childg"],
        client=sync_client,
        async_client=async_client,
    )
    sync_documents = retriever.invoke("青嶺酒造")
    async_documents = await retriever.ainvoke("青嶺酒造")
    assert [d.page_content for d in async_documents] == [d.page_content for d in sync_documents]
    assert [d.metadata["context"] for d in async_documents] == [
        d.metadata["context"] for d in sync_documents
    ]


def test_close_leaves_a_caller_supplied_client_open(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = make_retriever(sync_client, async_client)
    retriever.close()
    assert not sync_client._http.is_closed


async def test_aclose_leaves_caller_supplied_clients_open(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    retriever = make_retriever(sync_client, async_client)
    await retriever.aclose()
    assert not sync_client._http.is_closed
    assert not async_client._http.is_closed


def test_close_closes_a_self_built_client() -> None:
    retriever = TaguruRetriever(context_id="sake", base_url="http://test")
    client = retriever.client
    assert client is not None
    retriever.close()
    assert client._http.is_closed


def test_close_also_closes_the_self_built_async_client() -> None:
    """close() has no event loop to await aclose() with, but must not leak
    the async client's connections when ainvoke was ever used before it."""
    retriever = TaguruRetriever(context_id="sake", base_url="http://test")
    async_client_ = retriever.async_client
    assert async_client_ is not None
    retriever.close()
    assert async_client_._http.is_closed


async def test_aclose_closes_both_self_built_clients() -> None:
    retriever = TaguruRetriever(context_id="sake", base_url="http://test")
    client, async_client_ = retriever.client, retriever.async_client
    assert client is not None
    assert async_client_ is not None
    await retriever.aclose()
    assert client._http.is_closed
    assert async_client_._http.is_closed


def test_sync_context_manager_closes_the_self_built_client_on_exit() -> None:
    with TaguruRetriever(context_id="sake", base_url="http://test") as retriever:
        client, async_client_ = retriever.client, retriever.async_client
        assert client is not None
        assert async_client_ is not None
        assert not client._http.is_closed
    assert client._http.is_closed
    assert async_client_._http.is_closed


async def test_async_context_manager_closes_self_built_clients_on_exit() -> None:
    async with TaguruRetriever(context_id="sake", base_url="http://test") as retriever:
        client, async_client_ = retriever.client, retriever.async_client
        assert client is not None
        assert async_client_ is not None
    assert client._http.is_closed
    assert async_client_._http.is_closed


def test_interleave_breaks_rank_ties_by_target_order() -> None:
    """Issue #736: ``_interleave``'s comparator is (rank, target index) —
    every target's rank-0 document outranks every rank-1 document, and
    WITHIN one rank the targets' own listing order decides, so the merge
    is deterministic across runs."""
    from langchain_core.documents import Document

    from taguru_langchain.retrievers import _interleave

    a0, a1 = Document(page_content="a0"), Document(page_content="a1")
    b0, b1 = Document(page_content="b0"), Document(page_content="b1")
    c0 = Document(page_content="c0")
    merged = _interleave([[a0, a1], [b0, b1], [c0]])
    assert [document.page_content for document in merged] == ["a0", "b0", "c0", "a1", "b1"]
