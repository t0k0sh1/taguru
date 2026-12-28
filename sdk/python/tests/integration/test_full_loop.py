"""The full ingest → retrieval loop against the real server binary."""

from __future__ import annotations

import json

import pytest

from taguru import (
    ConflictError,
    EmbeddingUnavailableError,
    NotFoundError,
    Taguru,
    ValidationError,
    citation_key,
)

AOMINE_DOC = """青嶺酒造は1907年創業の架空の酒蔵である。代表銘柄は「青嶺」。

杜氏は高瀬である。高瀬は寒仕込みを重視する。

青嶺酒造は大量生産を行わない。"""


def seed(client: Taguru, name: str) -> str:
    """Creates and seeds a context named ``name``, returning its id."""
    row = client.contexts.create(name, description="青嶺酒造という架空の酒蔵の知識")
    ctx = client.context(row.id)
    ctx.add_associations(
        [
            {
                "subject": "青嶺酒造",
                "label": "創業年",
                "object": "1907年",
                "weight": 1.0,
                "source_id": "docs/aomine.md",
                "paragraph": 0,
            },
            {
                "subject": "青嶺酒造",
                "label": "代表銘柄",
                "object": "青嶺",
                "weight": 1.0,
                "source_id": "docs/aomine.md",
                "paragraph": 0,
            },
            {
                "subject": "青嶺酒造",
                "label": "杜氏",
                "object": "高瀬",
                "weight": 1.0,
                "source_id": "docs/aomine.md",
                "paragraph": 1,
            },
            {
                "subject": "高瀬",
                "label": "重視する",
                "object": "寒仕込み",
                "weight": 1.0,
                "source_id": "docs/aomine.md",
                "paragraph": 1,
            },
            {
                "subject": "青嶺酒造",
                "label": "行う",
                "object": "大量生産",
                "weight": -1.0,
                "source_id": "docs/aomine.md",
                "paragraph": 2,
            },
        ]
    )
    ctx.store_passages({"docs/aomine.md": AOMINE_DOC})
    return row.id


def test_context_lifecycle(client: Taguru, fresh_name: str) -> None:
    row = client.contexts.create(fresh_name, description="d", pinned=False)
    assert client.contexts.exists(row.id)
    assert row.name == fresh_name
    # Names are not unique (#964, issue #961 decision 1): a duplicate
    # create mints a second, distinct context rather than conflicting.
    twin = client.contexts.create(fresh_name)
    assert twin.id != row.id
    assert twin.name == fresh_name
    assert client.contexts.delete(twin.id)
    entry = client.contexts.get(row.id)
    assert entry.id == row.id
    assert entry.description == "d"

    meta = client.contexts.update(row.id, description="d2", dice_floor=0.25)
    assert meta.description == "d2"
    assert meta.dice_floor == 0.25

    ids = [e.id for e in client.contexts.iter(limit=2)]
    assert row.id in ids

    renamed = f"{fresh_name}-renamed"
    assert client.contexts.rename(row.id, renamed)
    # The id — and so the path — never moves; only the name column does.
    entry = client.contexts.get(row.id)
    assert entry.name == renamed
    assert entry.description == "d2"
    assert entry.dice_floor == 0.25

    assert client.contexts.delete(row.id)
    with pytest.raises(NotFoundError) as missing:
        client.contexts.get(row.id)
    assert missing.value.code == "no_context"


def test_associations_accumulate_weight_and_validate(client: Taguru, fresh_name: str) -> None:
    context_id = client.contexts.create(fresh_name).id
    ctx = client.context(context_id)
    op = {"subject": "s", "label": "l", "object": "o", "weight": 1.0, "source_id": "a"}
    assert ctx.add_associations([op]).applied == 1
    assert ctx.add_associations([{**op, "source_id": "b"}]).applied == 1

    page = ctx.query(subject="s", label="l")
    assert page.total == 1
    match = page.matches[0]
    # Two 1.0 assertions: averaged weight 1.0, count 2, two attributions.
    assert match.weight == 1.0
    assert match.count == 2
    assert {a.source_id for a in match.attributions} == {"a", "b"}

    with pytest.raises(ValidationError) as bad_weight:
        ctx.add_associations([{**op, "weight": float("1e300")}])
    assert bad_weight.value.code == "invalid_argument"
    with pytest.raises(ValidationError):
        ctx.add_associations([{**op, "subject": ""}])
    with pytest.raises(ValidationError) as too_many:
        ctx.add_associations([{**op, "subject": f"s{index}"} for index in range(10_001)])
    assert too_many.value.code == "over_limit"
    client.contexts.delete(context_id)


def test_graph_reads(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    recall = ctx.recall("青嶺酒造")
    assert recall.total >= 4

    both = ctx.query(subject="青嶺酒造", label=["杜氏", "代表銘柄"])
    assert {m.object for m in both.matches} == {"高瀬", "青嶺"}

    negated = ctx.query(subject="青嶺酒造", label="行う")
    assert negated.matches[0].weight == -1.0

    outline = ctx.describe("青嶺酒造")
    assert outline is not None
    assert any(usage.label == "杜氏" for usage in outline.as_subject)
    assert ctx.describe("存在しない概念") is None

    walked = ctx.explore(["青嶺酒造"], max_depth=2)
    assert any(rec.association.object == "寒仕込み" for rec in walked.matches)
    two_hop = next(rec for rec in walked.matches if rec.association.object == "寒仕込み")
    assert two_hop.distance == 2
    assert two_hop.path[0] == "青嶺酒造"

    activated = ctx.activate(["青嶺酒造"], limit=10)
    assert activated.matches
    strengths = [a.strength for a in activated.matches]
    assert strengths == sorted(strengths, reverse=True)

    threads = ctx.paths("青嶺酒造", "寒仕込み")
    assert threads.total == 1
    assert not threads.capped
    assert threads.matches[0].path == ["青嶺酒造", "高瀬", "寒仕込み"]
    assert [a.label for a in threads.matches[0].associations] == ["杜氏", "重視する"]

    audit = ctx.unreachable_from(["青嶺酒造"])
    assert audit.total == 0

    labels = ctx.list_labels()
    assert "杜氏" in labels.labels
    assert list(ctx.iter_labels()) == labels.labels

    tail = ctx.changes()
    assert tail.events == []
    ctx.add_associations(
        [{"subject": "青嶺酒造", "label": "所在地", "object": "霧沢町", "weight": 1.0}]
    )
    page = ctx.changes(since=tail.next)
    assert [(event.type, event.count) for event in page.events] == [("associations_added", 1)]
    assert not page.more
    assert ctx.changes(since=page.next).events == []

    client.contexts.delete(context_id)


def test_resolve_tiers_and_floors(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    exact = ctx.resolve("青嶺酒造")
    assert exact[0].name == "青嶺酒造"
    assert exact[0].kind == "exact"
    assert exact[0].tier == "lexical"
    assert exact[0].score == 1.0

    # Full-width/typo-ish entry still lands via the normalized bigram index.
    fuzzy = ctx.resolve("青嶺酒蔵")
    assert any(c.name == "青嶺酒造" for c in fuzzy)
    assert all(c.kind in {"exact", "alias", "containment", "fuzzy"} for c in fuzzy)

    # A lower dice_floor widens fuzzy matching for one call.
    assert len(ctx.resolve("青嶺", dice_floor=0.1)) >= len(ctx.resolve("青嶺", dice_floor=0.9))

    label = ctx.resolve_label("杜氏")
    assert label[0].name == "杜氏"
    client.contexts.delete(context_id)


def test_aliases_roundtrip_and_reregistration_semantics(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    assert ctx.add_aliases(concepts={"Aomine Brewery": "青嶺酒造"}, labels={"brewer": "杜氏"}) == 2
    page = ctx.get_aliases()
    assert page.concepts == {"Aomine Brewery": "青嶺酒造"}
    assert page.labels == {"brewer": "杜氏"}
    assert [e.namespace for e in ctx.iter_aliases()] == ["concept", "label"]

    resolved = ctx.resolve("Aomine Brewery")
    assert resolved[0].name == "青嶺酒造"  # aliases are entry-only
    assert resolved[0].kind == "alias"

    # Re-registering the identical pair succeeds as a no-op — this pins the
    # semantics that justify classifying add_aliases as retry-SAFE.
    assert ctx.add_aliases(concepts={"Aomine Brewery": "青嶺酒造"}) == 1
    assert ctx.get_aliases().concepts == {"Aomine Brewery": "青嶺酒造"}

    with pytest.raises(ConflictError):
        # An alias can never shadow an existing concept name.
        ctx.add_aliases(concepts={"高瀬": "青嶺酒造"})

    assert ctx.remove_aliases(concepts=["Aomine Brewery"], labels=["brewer"]) == 2
    assert ctx.get_aliases().concepts == {}
    client.contexts.delete(context_id)


def test_sources_and_citations(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    stored = ctx.store_passages(
        {"docs/extra.md": "第一段落。\n\n第二段落。"},
        questions={
            "docs/extra.md": [
                {"paragraph": 1, "question": "二番目は?"},
                {"paragraph": 9, "question": "範囲外"},
            ]
        },
        sections={
            "docs/extra.md": [
                {"paragraph": 0, "section": "冒頭"},
                {"paragraph": 8, "section": "範囲外"},
            ]
        },
    )
    assert stored.stored == 1
    assert stored.questions_stored == 1
    assert stored.questions_dropped == 1
    assert stored.sections_stored == 1
    assert stored.sections_dropped == 1

    sources = ctx.list_sources()
    assert {entry.id for entry in sources.entries} == {"docs/aomine.md", "docs/extra.md"}
    assert list(ctx.iter_sources()) == [entry.id for entry in sources.entries]

    lookup = ctx.lookup_passages(["docs/aomine.md", "missing.md"])
    assert lookup.passages["docs/aomine.md"] == AOMINE_DOC
    assert lookup.missing == ["missing.md"]

    page = ctx.search_passages("杜氏は高瀬である", limit=3)
    assert page.hits
    top = page.hits[0]
    assert top.source_id == "docs/aomine.md"
    assert "高瀬" in top.text
    assert top.lanes.bm25 is not None  # lexical lane evidence
    assert top.lanes.vector is None  # no embedding provider in tests
    # The plan (#151): response-level lane verdicts beside the hits.
    entry = page.plan.contexts[0]
    assert entry.lanes.bm25.ran is True
    assert entry.lanes.vector.ran is False
    assert entry.lanes.vector.reason == "no embedding provider is configured"

    cited = ctx.cite_passage("docs/aomine.md", 1)
    assert "杜氏は高瀬" in cited.text
    assert cited.source_id == "docs/aomine.md"
    with pytest.raises(NotFoundError):
        ctx.cite_passage("missing.md", 0)
    with pytest.raises(NotFoundError):
        ctx.cite_passage("docs/aomine.md", 99)

    retracted = ctx.retract_source("docs/extra.md")
    assert retracted.passage_removed
    assert "docs/extra.md" not in [entry.id for entry in ctx.list_sources().entries]
    client.contexts.delete(context_id)


def test_annotations_roundtrip_and_ride_on_the_read_surfaces(
    client: Taguru, fresh_name: str
) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    on_paragraph = ctx.annotate_passage("docs/aomine.md", "杜氏名は蔵の資料と一致", paragraph=1)
    assert on_paragraph.source_id == "docs/aomine.md"
    assert on_paragraph.paragraph == 1
    assert on_paragraph.body == "杜氏名は蔵の資料と一致"
    assert on_paragraph.stale is False
    whole = ctx.annotate_passage("docs/aomine.md", "架空の酒蔵")
    assert whole.paragraph is None

    listed = ctx.list_annotations("docs/aomine.md")
    assert [note.id for note in listed.annotations] == [on_paragraph.id, whole.id]

    cited = ctx.cite_passage("docs/aomine.md", 1)
    assert [note.id for note in cited.annotations] == [whole.id, on_paragraph.id]
    assert cited.annotations_omitted == 0
    assert [note.id for note in ctx.cite_passage("docs/aomine.md", 0).annotations] == [whole.id]

    lookup = ctx.lookup_passages(["docs/aomine.md"])
    assert [note.id for note in lookup.annotations["docs/aomine.md"]] == [
        whole.id,
        on_paragraph.id,
    ]

    top = ctx.search_passages("杜氏は高瀬である", limit=1).hits[0]
    assert top.paragraph == 1
    assert [note.id for note in top.annotations] == [whole.id, on_paragraph.id]

    with pytest.raises(NotFoundError):
        ctx.annotate_passage("missing.md", "note")
    with pytest.raises(NotFoundError):
        ctx.annotate_passage("docs/aomine.md", "note", paragraph=99)

    deleted = ctx.delete_annotation(on_paragraph.id)
    assert (deleted.deleted, deleted.source_id) == (True, "docs/aomine.md")
    again = ctx.delete_annotation(on_paragraph.id)
    assert (again.deleted, again.source_id) == (False, None)
    assert [note.id for note in ctx.list_annotations("docs/aomine.md").annotations] == [whole.id]
    client.contexts.delete(context_id)


def test_source_metadata_lists_back_and_filters_search(client: Taguru, fresh_name: str) -> None:
    """Source metadata (#167): tags/dates ride the store, list back
    under ``entries`` beside the server's stamp, and pre-filter search
    with an honest plan — including the ``filtered_out`` explain verdict."""
    context_id = client.contexts.create(fresh_name, description="metadata").id
    ctx = client.context(context_id)
    ctx.store_passages(
        {
            "a.md": "共通語の資料。\n\n酒の由来について。",
            "b.md": "共通語の資料。\n\n蔵開きの祭りについて。",
        },
        tags={"a.md": ["酒"]},
        dates={"a.md": 1000},
    )

    entries = {entry.id: entry for entry in ctx.list_sources().entries}
    assert entries["a.md"].tags == ["酒"]
    assert entries["a.md"].date == 1000
    assert entries["a.md"].stored_at is not None
    assert entries["b.md"].tags == [] and entries["b.md"].date is None

    page = ctx.search_passages("共通語の資料", tags=["酒"])
    assert {hit.source_id for hit in page.hits} == {"a.md"}
    plan = page.plan.contexts[0].filter
    assert plan is not None
    assert (plan.eligible_sources, plan.total_sources) == (1, 2)
    assert page.plan.contexts[0].lanes.bm25.ran is True

    # The half-open window over date ?? stored_at: b.md's only
    # timestamp is the stamp (now), far past the fixture date.
    dated = ctx.search_passages("共通語の資料", until=1500)
    assert {hit.source_id for hit in dated.hits} == {"a.md"}
    unfiltered = ctx.search_passages("共通語の資料")
    assert len(unfiltered.hits) == 2
    assert unfiltered.plan.contexts[0].filter is None

    explained = ctx.explain_search_passages("共通語の資料", "b.md", tags=["酒"])
    assert explained.verdict == "filtered_out"

    cross = client.search_passages("共通語の資料", context_ids=[context_id], tags=["酒"])
    assert {hit.source_id for hit in cross.hits} == {"a.md"}
    cross_plan = cross.plan.contexts[0].filter
    assert cross_plan is not None and cross_plan.eligible_sources == 1
    client.contexts.delete(context_id)


def test_embeddings_refresh_501_without_provider(client: Taguru, fresh_name: str) -> None:
    context_id = client.contexts.create(fresh_name).id
    with pytest.raises(EmbeddingUnavailableError) as excinfo:
        client.context(context_id).refresh_embeddings()
    assert excinfo.value.reason == "not_configured"
    assert excinfo.value.code == "embeddings_unconfigured"
    client.contexts.delete(context_id)


def test_embeddings_status_reports_no_provider_configured(client: Taguru, fresh_name: str) -> None:
    context_id = client.contexts.create(fresh_name).id
    status = client.context(context_id).embeddings_status()
    assert status.provider_model is None
    assert status.glosses is None
    assert status.passages is None
    client.contexts.delete(context_id)


def test_vocabulary_audit_surfaces_lexical_twins(client: Taguru, fresh_name: str) -> None:
    context_id = client.contexts.create(fresh_name).id
    ctx = client.context(context_id)
    ctx.add_associations(
        [
            {"subject": "株式会社青嶺", "label": "kind", "object": "会社", "weight": 1.0},
            {"subject": "青嶺株式会社", "label": "kind", "object": "会社", "weight": 1.0},
        ]
    )
    audit = ctx.audit_vocabulary(dice_floor=0.4)
    assert any(
        {pair.a, pair.b} == {"株式会社青嶺", "青嶺株式会社"} for pair in audit.lexical_concepts
    )
    client.contexts.delete(context_id)


def test_drift_audit_surfaces_unsourced_weight_and_dead_aliases(
    client: Taguru, fresh_name: str
) -> None:
    context_id = client.contexts.create(fresh_name).id
    ctx = client.context(context_id)
    # No `source`: this weight lands unexplained by any named source.
    ctx.add_associations(
        [{"subject": "青嶺酒造", "label": "kind", "object": "会社", "weight": 1.0}]
    )
    ctx.add_associations(
        [
            {
                "subject": "高瀬",
                "label": "kind",
                "object": "杜氏",
                "weight": 1.0,
                "source_id": "docs/a.md",
            }
        ]
    )
    ctx.retract_association("高瀬", "kind", "杜氏")
    assert ctx.add_aliases(concepts={"タカセ": "高瀬"}) == 1

    audit = ctx.audit_drift()
    assert audit.total == 1
    assert audit.unsourced[0].association.subject == "青嶺酒造"
    assert audit.unsourced[0].unsourced_weight == 1.0
    assert audit.dead_concept_aliases == {"タカセ": "高瀬"}
    assert audit.twins is None

    floored = ctx.audit_drift(unsourced_floor=10.0)
    assert floored.total == 0
    assert floored.unsourced == []

    with_twins = ctx.audit_drift(include_twins=True, dice_floor=0.4)
    assert with_twins.twins is not None
    client.contexts.delete(context_id)


def test_compact_reports_shed_bytes(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)
    ctx.retract_source("docs/aomine.md")
    outcome = ctx.compact()
    assert outcome.bytes_after <= outcome.bytes_before
    # A healthy disk publishes the rebuilt image durably.
    assert outcome.image_persisted is True
    client.contexts.delete(context_id)


def test_promote_moves_a_source_and_previews_with_dry_run(client: Taguru, fresh_name: str) -> None:
    destination = f"{fresh_name}-dest"
    context_id = seed(client, fresh_name)
    destination_id = client.contexts.create(destination).id
    scratch = client.context(context_id)

    preview = scratch.promote(destination_id, ["docs/aomine.md"], dry_run=True)
    assert len(preview.batches) == 1
    assert preview.audit is None
    # A dry run writes nothing.
    assert client.context(destination_id).list_sources().total == 0

    outcome = scratch.promote(destination_id, ["docs/aomine.md"])
    assert outcome.batches[0].source_id == "docs/aomine.md"
    assert outcome.batches[0].context_id == destination_id
    assert outcome.audit is not None
    assert outcome.audit["detector"] == "consolidation/1"
    assert client.context(destination_id).list_sources().total == 1

    client.contexts.delete(destination_id)
    client.contexts.delete(context_id)


def test_flush_names_dirty_contexts(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    flushed = client.flush()
    assert fresh_name in flushed
    client.contexts.delete(context_id)


def test_search_communities_verdicts_staleness_over_an_artifact(
    client: Taguru, fresh_name: str
) -> None:
    """The artifact is normally built by `taguru communities`; this builds
    the same shapes by hand through the API, which is exactly what makes
    them an ordinary context."""
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    # No artifact: a refusal naming the build command, not an empty page.
    with pytest.raises(NotFoundError) as refused:
        ctx.search_communities("何がテーマか")
    assert "taguru communities" in str(refused.value)

    derived = f"{fresh_name}::communities"
    derived_id = client.contexts.create(derived).id
    revision = client.contexts.get(context_id).revision
    manifest = {
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": context_id,
        "revision": {
            "graph": revision.graph,
            "passages": revision.passages,
            "config": revision.config,
        },
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 3},
        ],
    }
    dctx = client.context(derived_id)
    dctx.store_passages(
        {
            "community:L0-0": "青嶺酒造の造りと杜氏についての要約。",
            "communities:manifest": json.dumps(manifest),
        },
        # As `taguru communities` writes it: the summary names its own
        # fingerprint, which the hit reports (ADR 0056).
        tags={"community:L0-0": ["community-fingerprint:00aa00aa00aa00aa"]},
    )
    dctx.add_associations(
        [
            {"subject": "community:L0-0", "label": "contains", "object": "青嶺酒造", "weight": 3.0},
            {"subject": "community:L0-0", "label": "contains", "object": "高瀬", "weight": 2.0},
        ]
    )

    # The default artifact id derives from the source's id server-side,
    # so a hand-minted artifact is addressed with `derived_id`.
    page = ctx.search_communities("青嶺酒造", derived_id=derived_id)
    assert page.derived_id == derived_id
    assert page.derived_name == derived
    assert page.stale is False
    hit = page.hits[0]
    assert hit.community_id == "L0-0"
    assert hit.fingerprint == "00aa00aa00aa00aa"
    assert hit.level == 0
    assert hit.members[0].name == "青嶺酒造"

    # A source-graph write flips the verdict immediately.
    ctx.add_associations(
        [{"subject": "青嶺酒造", "label": "所在地", "object": "山あい", "weight": 1.0}]
    )
    page = ctx.search_communities("青嶺酒造", derived_id=derived_id)
    assert page.stale is True
    assert page.revision.current_graph > page.revision.recorded_graph

    client.contexts.delete(derived_id)
    client.contexts.delete(context_id)


def test_analyze_communities_returns_ndjson_with_a_header_line(
    client: Taguru, fresh_name: str
) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    body = ctx.analyze_communities()
    lines = body.splitlines()
    assert lines
    header = json.loads(lines[0])
    assert header["type"] == "communities"
    assert header["version"] == "2026-11-13"
    assert header["context_id"] == context_id

    client.contexts.delete(context_id)


def test_retrieve_end_to_end(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    result = ctx.retrieve("青嶺酒造", text_fallback_query="杜氏は高瀬である")
    assert result.resolved["青嶺酒造"][0].kind == "exact"
    assert result.outline["青嶺酒造"] is not None
    assert any(a.object == "高瀬" for a in result.associations)
    # Citations came back verbatim, keyed by (source, paragraph).
    assert result.citations
    key = citation_key("docs/aomine.md", 1)
    if key in result.citations:
        assert "高瀬" in result.citations[key].text
    # Graph answered → text lane stayed off by default.
    assert result.passage_hits == []

    # qa_recall-style question: who is the 杜氏? Answerable from the result.
    toji = [a for a in result.associations if a.label == "杜氏"]
    assert toji and toji[0].object == "高瀬"
    client.contexts.delete(context_id)


def test_assemble_evidence_end_to_end(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    package = ctx.assemble_evidence("青嶺酒造", text_fallback_query="杜氏は高瀬である")
    assert package.items
    kinds = {item.kind for item in package.items}
    assert "association" in kinds
    # Communities were never opted into.
    assert package.plan.lanes.communities.ran is False
    assert package.plan.reranker.configured is False
    assert package.budget.limits.max_items == 40
    assert package.budget.items_used == len(package.items)
    # `omitted` is capped; `omitted_total` never is (ADR 0006 §10).
    assert package.omitted_total >= len(package.omitted)

    # A tiny item budget forces omissions, observably (never an error).
    tight = ctx.assemble_evidence("青嶺酒造", budget={"max_items": 1})
    assert len(tight.items) <= 1
    if tight.omitted_total:
        assert sum(tight.omitted_by_reason.values()) == tight.omitted_total

    client.contexts.delete(context_id)


async def test_async_client_full_smoke(server, fresh_name: str) -> None:
    from taguru import AsyncTaguru

    from .conftest import ADMIN_TOKEN

    async with AsyncTaguru(server.base_url, ADMIN_TOKEN) as aclient:
        await aclient.wait_until_ready(timeout=30)
        row = await aclient.contexts.create(fresh_name, description="async smoke")
        ctx = aclient.context(row.id)
        await ctx.add_associations(
            [{"subject": "s", "label": "l", "object": "o", "weight": 1.0, "source_id": "a"}]
        )
        await ctx.store_passages({"a": "本文。"})
        page = await ctx.recall("s")
        assert page.total == 1
        names = [e.name async for e in aclient.contexts.iter()]
        assert fresh_name in names
        exported = await ctx.export()
        assert '"type":"source"' in exported
        await aclient.contexts.delete(row.id)


def test_retract_association_withdraws_one_edge(client: Taguru, fresh_name: str) -> None:
    context_id = seed(client, fresh_name)
    ctx = client.context(context_id)

    outcome = ctx.retract_association("青嶺酒造", "代表銘柄", "青嶺")
    assert outcome.retracted
    assert outcome.attributions_removed == 1

    # Found-nothing honesty on the second call; the document's other
    # facts are untouched.
    again = ctx.retract_association("青嶺酒造", "代表銘柄", "青嶺")
    assert not again.retracted
    assert again.attributions_removed == 0
    toji = ctx.query(subject="青嶺酒造", label="杜氏")
    assert toji.matches[0].object == "高瀬"
    dead = ctx.query(subject="青嶺酒造", label="代表銘柄")
    assert dead.matches[0].weight == 0.0
    assert dead.matches[0].count == 0
    client.contexts.delete(context_id)


TIMEOUTS = [16.1, 2.01, 0.57, float("inf"), 1e12, 2147483.648]


@pytest.mark.parametrize("timeout", TIMEOUTS)
def test_timeout_values_serve_requests(server, fresh_name: str, timeout: float) -> None:
    from .conftest import ADMIN_TOKEN

    with Taguru(server.base_url, ADMIN_TOKEN, timeout=timeout, retries=0) as timed:
        timed.wait_until_ready(timeout=16.1, interval=0.0105)
        row = timed.contexts.create(fresh_name, description="timeout values")
        ctx = timed.context(row.id)
        ctx.add_associations(
            [{"subject": "s", "label": "l", "object": "o", "weight": 1.0, "source_id": "t.md"}]
        )
        assert b"".join(ctx.export_stream()).decode("utf-8") == ctx.export()
        timed.contexts.delete(row.id)


@pytest.mark.parametrize("timeout", TIMEOUTS)
async def test_timeout_values_serve_requests_async(server, fresh_name: str, timeout: float) -> None:
    from taguru import AsyncTaguru

    from .conftest import ADMIN_TOKEN

    async with AsyncTaguru(server.base_url, ADMIN_TOKEN, timeout=timeout, retries=0) as timed:
        await timed.wait_until_ready(timeout=16.1, interval=0.0105)
        row = await timed.contexts.create(fresh_name, description="timeout values")
        ctx = timed.context(row.id)
        await ctx.add_associations(
            [{"subject": "s", "label": "l", "object": "o", "weight": 1.0, "source_id": "t.md"}]
        )
        streamed = b"".join([chunk async for chunk in ctx.export_stream()])
        assert streamed.decode("utf-8") == await ctx.export()
        await timed.contexts.delete(row.id)
