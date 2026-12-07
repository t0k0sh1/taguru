"""TaguruIngester checkpoint/resume (issue #211, the Python twin of #210):
durable per-chunk checkpoints, cooperative stop, and resume."""

from __future__ import annotations

import asyncio
import fcntl
import gc
import json
from pathlib import Path
from typing import Any

import pytest
from langchain_core.documents import Document
from taguru import AsyncTaguru, ServerError, Taguru

from taguru_langchain import TaguruIngester
from taguru_langchain.checkpoints import (
    CheckpointStore,
    FilesystemCheckpointStore,
    _CheckpointFingerprint,
)

from .conftest import FakeServer
from .test_ingester import (
    CHUNK1_ANSWER,
    CHUNK2_CORRECTED_ANSWER,
    CHUNK2_INVALID_CORRECTION,
    CHUNK2_SHADOWING_ANSWER,
    CROSS_CHUNK_BYTES,
    DOC_TEXT,
    MODEL_ANSWER,
    RecordingFakeChatModel,
    ToolCallingFakeChatModel,
    make_ingester,
    make_ingester_with_messages,
)

# Paragraph 2 gets one extra ASCII character relative to DOC_TEXT — still
# well inside CROSS_CHUNK_BYTES's 40-byte cap for either paragraph, so it
# stays a clean 2-chunk document, but its content hash (and therefore its
# checkpoint fingerprint) differs.
CHANGED_TEXT = "青嶺酒造は1907年創業。\n\n青嶺酒造の杜氏は高瀬x。"


class RecordingCheckpointStore:
    """In-memory CheckpointStore recording every call in order, seedable
    with a prior run's bytes — the double every checkpoint/resume test
    below is built on."""

    def __init__(self, seed: dict[str, bytes] | None = None) -> None:
        self.state: dict[str, bytes] = dict(seed or {})
        self.log: list[tuple[str, str]] = []

    def load(self, source: str) -> bytes | None:
        self.log.append(("load", source))
        return self.state.get(source)

    def save(self, source: str, data: bytes) -> None:
        self.log.append(("save", source))
        self.state[source] = data

    def delete(self, source: str) -> None:
        self.log.append(("delete", source))
        self.state.pop(source, None)


class FailingLoadStore(RecordingCheckpointStore):
    def load(self, source: str) -> bytes | None:
        self.log.append(("load", source))
        raise OSError("simulated load failure")


class FailingSaveStore(RecordingCheckpointStore):
    def save(self, source: str, data: bytes) -> None:
        self.log.append(("save", source))
        raise OSError("simulated save failure")


class FailingDeleteStore(RecordingCheckpointStore):
    def delete(self, source: str) -> None:
        self.log.append(("delete", source))
        raise OSError("simulated delete failure")


class KillPartwayThroughChatModel(RecordingFakeChatModel):
    """Answers normally up to (but not including) call number
    ``kill_at_call``, then raises — simulating a process kill/crash
    mid-document (an arbitrary uncaught exception escaping ingest_text/
    aingest_text with no cleanup, unlike the ordinary attempt-exhaustion
    failure path)."""

    kill_at_call: int = 1
    calls: int = 0

    def _generate(self, messages: list[Any], *args: Any, **kwargs: Any) -> Any:
        self.calls += 1
        if self.calls > self.kill_at_call:
            raise RuntimeError("simulated process kill")
        return super()._generate(messages, *args, **kwargs)


def _build_ingester(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    responses: list[str],
    *,
    checkpoint_store: CheckpointStore | None,
    checkpoint_model_id: str | None = "fake-model",
    **overrides: Any,
) -> tuple[TaguruIngester, RecordingFakeChatModel]:
    """Full-control ingester factory for checkpoint tests: unlike
    ``make_ingester`` (which hardcodes ``context``/``questions``), every
    field can be overridden — needed to exercise fingerprint mismatches on
    fields ``make_ingester`` fixes."""
    llm = RecordingFakeChatModel(responses=responses, seen_prompts=[])
    kwargs: dict[str, Any] = dict(
        context="sake",
        llm=llm,
        client=sync_client,
        async_client=async_client,
        questions=2,
        checkpoint_store=checkpoint_store,
        checkpoint_model_id=checkpoint_model_id,
    )
    kwargs.update(overrides)
    return TaguruIngester(**kwargs), llm


def _jsonl_pieces(data: bytes) -> dict[str, Any]:
    """Parses one ``_DocumentCheckpoints.to_bytes()``/``FilesystemCheckpointStore``
    JSONL payload into ``{piece_hash: record}`` for test assertions — the
    header line is skipped, later lines for the same ``"piece"`` overwrite
    earlier ones exactly like production's own reader."""
    pieces: dict[str, Any] = {}
    for line in data.decode("utf-8").splitlines()[1:]:
        if not line:
            continue
        record = json.loads(line)
        pieces[record["piece"]] = record
    return pieces


def _piece_count(store: RecordingCheckpointStore, source: str) -> int:
    data = store.state.get(source)
    if data is None:
        return 0
    return len(_jsonl_pieces(data))


def _seed_failed_run(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    store: CheckpointStore,
    *,
    source: str = "docs/aomine.md",
    **overrides: Any,
) -> str:
    """Runs a 2-chunk document where chunk 0 succeeds and chunk 1 never
    produces valid JSON, leaving exactly one checkpointed piece behind —
    the Python twin of extract.rs's test helper
    ``setup_one_checkpointed_chunk_and_one_failure``. Returns the source id."""
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
        **overrides,
    )
    with pytest.raises(ValueError):
        ingester.ingest_text(DOC_TEXT, source=source)
    return source


# -- reuse across a failed-then-resumed document ------------------------------


def test_checkpoint_reuses_a_completed_chunk_after_a_failed_document_without_recalling_the_model(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1
    assert fake_server.imported == []

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)

    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1
    # The one real call was for chunk index 1 (the second, never-cached
    # chunk) — chunk 0 was never re-asked.
    human_contents = [
        m.content for m in llm2.seen_prompts[0] if getattr(m, "type", None) == "human"
    ]
    assert any("chunk 2 of 2" in content for content in human_contents)
    assert len(fake_server.imported) == 1
    assert _piece_count(store, source) == 0  # cleared once the batch landed


async def test_acheckpoint_reuses_a_completed_chunk_without_recalling_the_model(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        await ingester.aingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = await ingester2.aingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1
    assert len(fake_server.imported) == 1


def test_no_checkpoint_store_means_no_reuse_and_unchanged_behavior(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    ingester, llm = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    assert ingester.checkpoint_store is None
    with pytest.raises(ValueError):
        ingester.ingest_text(DOC_TEXT, source="docs/aomine.md")
    assert len(llm.seen_prompts) == 3

    ingester2, llm2 = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        ingester2.ingest_text(DOC_TEXT, source="docs/aomine.md")
    # No reduction whatsoever — nothing was ever cached without a store.
    assert len(llm2.seen_prompts) == 3


def test_a_changed_fact_budget_invalidates_checkpoints_even_though_content_is_unchanged(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
        fact_budget=3,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 0
    assert len(llm2.seen_prompts) == 2  # both chunks re-extracted


def test_a_changed_schema_invalidates_checkpoints_even_though_content_is_unchanged(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """ADR 0009 §11.1's schema_digest, the checkpoint twin of
    extract.rs's own CheckpointFingerprint.schema_digest field: swapping
    in a different schema document re-extracts every chunk, exactly like
    any other computation input changing."""
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1

    fake_server.schema_document = {
        "type": "schema",
        "version": "2026-11-13",
        "mode": "warn",
        "closed_labels": False,
        "types": {"Brewery": {"is_a": []}},
        "relations": {},
    }
    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 0
    assert len(llm2.seen_prompts) == 2  # both chunks re-extracted


def test_checkpoint_resumes_a_killed_multi_chunk_document_without_recalling_completed_chunks(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    killer = KillPartwayThroughChatModel(responses=[CHUNK1_ANSWER], seen_prompts=[], kill_at_call=1)
    ingester = TaguruIngester(
        context="sake",
        llm=killer,
        client=sync_client,
        async_client=async_client,
        questions=2,
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.raises(RuntimeError, match="simulated process kill"):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1
    assert fake_server.imported == []

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1
    assert len(fake_server.imported) == 1


# -- cooperative stop ----------------------------------------------------------


def test_cooperative_stop_between_chunks_saves_checkpoints_and_skips_import(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    calls = {"n": 0}

    def should_stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 1  # let chunk 0 run, stop before chunk 1

    ingester, llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source, should_stop=should_stop)

    assert outcome.interrupted
    assert not outcome.ok
    assert outcome.ndjson is None
    assert len(llm.seen_prompts) == 1
    assert fake_server.imported == []
    assert _piece_count(store, source) == 1

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome2 = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome2.ok
    assert outcome2.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1
    assert len(fake_server.imported) == 1
    assert _piece_count(store, source) == 0


async def test_acooperative_stop_between_chunks_saves_checkpoints_and_skips_import(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    calls = {"n": 0}

    def should_stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 1

    ingester, llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = await ingester.aingest_text(DOC_TEXT, source=source, should_stop=should_stop)

    assert outcome.interrupted
    assert not outcome.ok
    assert len(llm.seen_prompts) == 1
    assert fake_server.imported == []
    assert _piece_count(store, source) == 1


def test_stop_before_the_first_chunk_makes_no_model_calls(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    events: list[Any] = []
    ingester, llm = make_ingester(sync_client, async_client, [MODEL_ANSWER], on_event=events.append)
    outcome = ingester.ingest_text(DOC_TEXT, source="docs/aomine.md", should_stop=lambda: True)
    assert outcome.interrupted
    assert not outcome.ok
    assert llm.seen_prompts == []
    assert [event.kind for event in events] == ["document_started"]


def test_ingest_documents_stops_between_documents_and_reports_only_attempted_ones(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    ingester, llm = make_ingester(sync_client, async_client, [MODEL_ANSWER, MODEL_ANSWER])
    calls = {"n": 0}

    def should_stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 2  # doc1's own document+chunk checks, then stop before doc2

    outcomes = ingester.ingest_documents(
        [
            Document(page_content=DOC_TEXT, metadata={"source": "docs/a.md"}),
            Document(page_content=DOC_TEXT, metadata={"source": "docs/b.md"}),
        ],
        should_stop=should_stop,
    )
    assert len(outcomes) == 1
    assert outcomes[0].ok
    assert outcomes[0].source == "docs/a.md"
    assert len(llm.seen_prompts) == 1


async def test_aingest_documents_stops_between_documents_and_reports_only_attempted_ones(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    ingester, llm = make_ingester(sync_client, async_client, [MODEL_ANSWER, MODEL_ANSWER])
    calls = {"n": 0}

    def should_stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 2

    outcomes = await ingester.aingest_documents(
        [
            Document(page_content=DOC_TEXT, metadata={"source": "docs/a.md"}),
            Document(page_content=DOC_TEXT, metadata={"source": "docs/b.md"}),
        ],
        should_stop=should_stop,
    )
    assert len(outcomes) == 1
    assert outcomes[0].ok


def test_ingest_documents_interruption_bypasses_raise_on_error(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    calls = {"n": 0}

    def should_stop() -> bool:
        calls["n"] += 1
        return calls["n"] > 5

    ingester, llm = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER, CHUNK1_ANSWER],
        chunk_bytes=CROSS_CHUNK_BYTES,
        raise_on_error=True,
    )
    outcomes = ingester.ingest_documents(
        [
            Document(page_content=DOC_TEXT, metadata={"source": "docs/a.md"}),
            Document(page_content=DOC_TEXT, metadata={"source": "docs/b.md"}),
        ],
        should_stop=should_stop,
    )
    # No exception, despite raise_on_error=True: an interruption is not a
    # failure, so it never enters the except-Exception/raise_on_error path.
    assert len(outcomes) == 2
    assert outcomes[0].ok
    assert outcomes[1].interrupted
    assert not outcomes[1].ok


# -- dry-run interaction --------------------------------------------------------


def test_dry_run_records_checkpoints_but_never_deletes_them(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source, dry_run=True)
    assert outcome.ok
    assert fake_server.imported == []
    assert _piece_count(store, source) == 2

    # A second dry run reuses both chunks — real model work already
    # happened once, and dry-run recording is what makes that not wasted.
    ingester2, llm2 = _build_ingester(
        sync_client, async_client, [], checkpoint_store=store, chunk_bytes=CROSS_CHUNK_BYTES
    )
    outcome2 = ingester2.ingest_text(DOC_TEXT, source=source, dry_run=True)
    assert outcome2.ok
    assert outcome2.chunks_reused == 2
    assert llm2.seen_prompts == []
    assert fake_server.imported == []
    assert _piece_count(store, source) == 2  # still not deleted

    # A real (non-dry) run also reuses both chunks, then finally clears
    # the checkpoint once the batch actually lands.
    ingester3, llm3 = _build_ingester(
        sync_client, async_client, [], checkpoint_store=store, chunk_bytes=CROSS_CHUNK_BYTES
    )
    outcome3 = ingester3.ingest_text(DOC_TEXT, source=source)
    assert outcome3.ok
    assert outcome3.chunks_reused == 2
    assert llm3.seen_prompts == []
    assert len(fake_server.imported) == 1
    assert _piece_count(store, source) == 0


# -- fingerprint gate and on-disk degradation -----------------------------------


FINGERPRINT_MISMATCH_CASES = [
    pytest.param({}, CHANGED_TEXT, id="content_changed"),
    pytest.param({"questions": 1}, None, id="questions_changed"),
    pytest.param({"include_passage": False}, None, id="include_passage_changed"),
    pytest.param({"lossy": True}, None, id="lossy_changed"),
    pytest.param({"context": "tea"}, None, id="context_changed"),
    pytest.param(
        {"create_context": True, "context_description": "蔵元一式"}, None, id="description_changed"
    ),
    pytest.param({"checkpoint_model_id": "a-different-model"}, None, id="model_changed"),
]


@pytest.mark.parametrize("overrides,text_override", FINGERPRINT_MISMATCH_CASES)
def test_fingerprint_mismatch_on_each_field_invalidates(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    overrides: dict[str, Any],
    text_override: str | None,
) -> None:
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
        **overrides,
    )
    text = text_override if text_override is not None else DOC_TEXT
    outcome = ingester2.ingest_text(text, source=source)

    assert outcome.ok
    assert outcome.chunks_reused == 0
    assert len(llm2.seen_prompts) == 2  # nothing reused — a settings mismatch invalidates all


def test_checkpoint_fingerprint_defaults_schema_digest_for_pre_existing_files() -> None:
    """A checkpoint file written before ``--schema``/schema fetching
    existed carries no ``schema_digest`` key at all — it must still
    parse (not be treated as unreadable/corrupt) and default to ``""``,
    the same "no schema" value a fresh schema-less run resolves to.
    Port of extract.rs
    checkpoint_fingerprints_default_the_schema_digest_for_pre_existing_files."""
    data = {
        "sha256": "h",
        "model": "m",
        "prompt_version": 3,
        "context": "sake",
        "questions_n": 0,
        "no_passage": False,
        "description": "",
        "fact_budget": 0,
        "structured_output": "",
        "lossy": False,
    }
    fingerprint = _CheckpointFingerprint.from_dict(data)
    assert fingerprint is not None
    assert fingerprint.schema_digest == ""


def test_a_changed_structured_output_mode_invalidates_checkpoints(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    """The one fingerprint field ``FINGERPRINT_MISMATCH_CASES`` can't cover
    generically: turning on ``structured_output`` needs a tool-calling fake
    model (``RecordingFakeChatModel``'s inherited ``bind_tools()`` raises
    ``NotImplementedError``), not the plain chat fake every other case in
    that matrix shares."""
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1

    llm = ToolCallingFakeChatModel(
        tool_call_args=[json.loads(CHUNK1_ANSWER), json.loads(CHUNK2_CORRECTED_ANSWER)]
    )
    ingester = TaguruIngester(
        context="sake",
        llm=llm,
        client=sync_client,
        async_client=async_client,
        questions=2,
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
        structured_output=True,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source)

    assert outcome.ok
    assert outcome.chunks_reused == 0  # the structured_output mismatch invalidated everything
    assert outcome.llm_calls == 2


def test_a_corrupt_checkpoint_file_on_disk_silently_degrades_to_empty(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, tmp_path: Path
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    source = "docs/aomine.md"
    store.path_for(source).parent.mkdir(parents=True, exist_ok=True)
    store.path_for(source).write_bytes(b"{not-valid-json-at-all")

    ingester, llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        ingester.ingest_text(DOC_TEXT, source=source)

    # Both chunks were attempted in full — nothing was reused from the
    # unreadable file.
    assert len(llm.seen_prompts) == 3

    # The file now holds valid, parseable state with the one piece this
    # run actually completed.
    assert len(_jsonl_pieces(store.path_for(source).read_bytes())) == 1


def test_a_stale_filesystem_store_is_reused_across_store_instances(
    sync_client: Taguru, async_client: AsyncTaguru, tmp_path: Path
) -> None:
    """A FilesystemCheckpointStore is a thin view over a directory, not a
    process-lifetime cache — a fresh instance pointed at the same
    directory (a new process after a kill/restart) resumes identically."""
    source = "docs/aomine.md"
    store1 = FilesystemCheckpointStore(tmp_path)
    ingester1, _llm1 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        checkpoint_store=store1,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        ingester1.ingest_text(DOC_TEXT, source=source)
    # A real process restart closes every fd (and with it, store1's
    # advisory lock on `source`) for free; store1 stays a reachable local
    # here, so this close() is what actually simulates that exit.
    store1.close()

    store2 = FilesystemCheckpointStore(tmp_path)  # a brand new instance, same directory
    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store2,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1


# -- semantics interlocks -------------------------------------------------------


def test_a_reused_chunk_still_participates_in_cross_chunk_correction(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """The money test: a checkpointed piece's STORED user/answer, not a
    recomputed one, is what Stage 2 replays — proving `_ChunkRecord`
    reconstruction from a checkpoint is faithful enough for cross-chunk
    correction to work exactly like it does on a freshly-extracted chunk."""
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    # Both chunks pass Stage 1, but chunk 1's alias shadows chunk 0's
    # object — Stage 2 flags chunk 1, and its ONE corrective reply is
    # itself invalid, so the whole document fails.
    # Both Stage-1-valid pieces are still checkpointed: checkpointing
    # happens in the Stage 1 loop, never touched by Stage 2's outcome.
    ingester1, _llm1 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_SHADOWING_ANSWER, CHUNK2_INVALID_CORRECTION],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError, match="cross-chunk"):
        ingester1.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 2

    # Rerun: BOTH chunks are satisfied from checkpoint (zero Stage 1
    # calls), and Stage 2 still correctly rebuilds chunk 1's conversation
    # from its stored user/answer to fix the (still-cached) shadowing.
    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)

    assert outcome.ok
    assert outcome.chunks_reused == 2
    assert outcome.correction_attempts == 1
    assert len(llm2.seen_prompts) == 1  # only the Stage 2 corrective call

    stage2_messages = llm2.seen_prompts[0]
    human_contents = [m.content for m in stage2_messages if getattr(m, "type", None) == "human"]
    ai_contents = [m.content for m in stage2_messages if getattr(m, "type", None) == "ai"]
    assert any("chunk 2 of 2" in content for content in human_contents)
    # The replayed prior-answer turn is the STORED (checkpointed) answer,
    # verbatim — proof the reused record's own conversation was rebuilt
    # from checkpoint data, not re-derived some other way.
    assert CHUNK2_SHADOWING_ANSWER in ai_contents

    assert len(fake_server.imported) == 1
    assert _piece_count(store, source) == 0


async def test_a_reused_chunk_still_participates_in_cross_chunk_correction_async(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester1, _llm1 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_SHADOWING_ANSWER, CHUNK2_INVALID_CORRECTION],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError, match="cross-chunk"):
        await ingester1.aingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 2

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = await ingester2.aingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 2
    assert len(llm2.seen_prompts) == 1
    assert len(fake_server.imported) == 1


def test_checkpoints_survive_a_refusal(sync_client: Taguru, async_client: AsyncTaguru) -> None:
    from langchain_core.messages import AIMessage

    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    refused = AIMessage(content="", response_metadata={"done_reason": "content_filter"})
    ingester, _llm = make_ingester_with_messages(
        sync_client,
        async_client,
        [AIMessage(content=CHUNK1_ANSWER), refused],
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.raises(ValueError, match="policy refusal is terminal"):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1


def test_checkpoints_survive_an_empty_terminal_failure(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "", ""],
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.raises(ValueError):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1


def test_checkpoints_survive_a_stage_2_residual_issue(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_SHADOWING_ANSWER, CHUNK2_INVALID_CORRECTION],
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.raises(ValueError, match="cross-chunk"):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 2


def test_checkpoints_survive_an_import_failure(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.fail_import = True
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        chunk_bytes=CROSS_CHUNK_BYTES,
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.raises(ServerError):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 2
    assert fake_server.imported == []
    assert ("delete", source) not in store.log


def test_checkpoint_deletion_happens_before_embeddings_refresh_and_a_warning_does_not_resurrect_it(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    fake_server.embeddings_refresh_status = 502
    store = RecordingCheckpointStore()
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [MODEL_ANSWER],
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
        on_event=lambda event: store.log.append(("event", event.kind)),
    )
    outcome = ingester.ingest_text(DOC_TEXT, source="docs/aomine.md")
    assert outcome.ok
    assert outcome.embeddings_refresh_warning is not None

    delete_index = store.log.index(("delete", "docs/aomine.md"))
    warning_index = store.log.index(("event", "embedding_refresh_warning"))
    assert delete_index < warning_index
    assert store.state == {}


def test_a_checkpoint_save_failure_warns_but_the_unit_still_counts_this_run(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FailingSaveStore()
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [MODEL_ANSWER],
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.warns(RuntimeWarning, match="failed to save a checkpoint"):
        outcome = ingester.ingest_text(DOC_TEXT, source="docs/aomine.md")
    assert outcome.ok
    assert len(fake_server.imported) == 1


def test_a_checkpoint_delete_failure_is_silently_ignored(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, recwarn: Any
) -> None:
    # Only this test's own warnings count. An earlier test's unclosed HTTP
    # client (the integration tests' env-built retrievers) can be collected,
    # and warn ResourceWarning, at any later point; collect it here first.
    gc.collect()
    recwarn.clear()
    store = FailingDeleteStore()
    ingester, _llm = make_ingester(
        sync_client,
        async_client,
        [MODEL_ANSWER],
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    outcome = ingester.ingest_text(DOC_TEXT, source="docs/aomine.md")
    assert outcome.ok
    assert len(fake_server.imported) == 1
    # Each warning's category, text and origin, so a failure says which.
    assert [
        f"{w.category.__name__}: {w.message} ({w.filename}:{w.lineno})" for w in recwarn.list
    ] == []


def test_a_checkpoint_load_failure_warns_and_starts_without_any_cached_chunks(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FailingLoadStore()
    ingester, llm = make_ingester(
        sync_client,
        async_client,
        [MODEL_ANSWER],
        checkpoint_store=store,
        checkpoint_model_id="fake-model",
    )
    with pytest.warns(RuntimeWarning, match="failed to load"):
        outcome = ingester.ingest_text(DOC_TEXT, source="docs/aomine.md")
    assert outcome.ok
    assert len(llm.seen_prompts) == 1


# -- JSON Lines checkpoints: append instead of a full rewrite (O(N^2) fix) ------


class RecordingAppendCheckpointStore(RecordingCheckpointStore):
    """``RecordingCheckpointStore`` plus the optional ``append`` capability
    — lets a test assert the ingester actually prefers ``append`` after a
    document's first piece, instead of repeating a full ``save()`` (the
    whole accumulated state) on every chunk."""

    def append(self, source: str, record: bytes) -> None:
        self.log.append(("append", source))
        self.state[source] = self.state.get(source, b"") + record


def test_only_the_first_piece_of_a_document_pays_a_full_save_later_pieces_only_append(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = RecordingAppendCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok

    # Only chunk 0 (the first piece recorded this run) pays a full
    # `save()`, establishing the file; chunk 1 streams via `append()`
    # instead of repeating a rewrite of the whole (by-then-larger) state
    # — the fix for the O(N^2) total-bytes-written an N-chunk document
    # used to pay.
    kinds = [call[0] for call in store.log if call[0] in ("save", "append")]
    assert kinds == ["save", "append"]


def test_a_store_without_append_keeps_using_a_full_save_for_every_unit(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A custom store that only ever implements the base 3-method contract
    (no ``append``) keeps working exactly as before `append` existed —
    correct, just without the perf win."""
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert [call[0] for call in store.log if call[0] == "save"] == ["save", "save"]


def test_resuming_from_a_torn_trailing_jsonl_line_only_recalls_the_torn_chunk(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, tmp_path: Path
) -> None:
    """A crash mid-``append`` can leave the checkpoint file's last line torn
    — the resumed run must still reuse every piece whose own line landed
    cleanly, and only recall the (never durably completed) torn one."""
    store = FilesystemCheckpointStore(tmp_path)
    source = "docs/aomine.md"
    fake_server.fail_import = True  # keep the checkpoint on disk past this run
    ingester1, _llm1 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ServerError):
        ingester1.ingest_text(DOC_TEXT, source=source)
    assert len(_jsonl_pieces(store.path_for(source).read_bytes())) == 2

    # Simulate a crash mid-`append` on some earlier run: tear off the last
    # few bytes (the second piece's own trailing newline included).
    path = store.path_for(source)
    torn = path.read_bytes()[:-6]
    assert not torn.endswith(b"\n")
    path.write_bytes(torn)

    fake_server.fail_import = False
    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)

    assert outcome.ok
    assert outcome.chunks_reused == 1  # chunk 0's complete line survived
    assert len(llm2.seen_prompts) == 1  # chunk 1 (the torn one) was recalled
    assert len(fake_server.imported) == 1


# -- concurrent-run clobber: an advisory per-source lock ------------------------


def test_a_concurrent_run_holding_the_lock_warns_and_this_run_skips_checkpointing(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, tmp_path: Path
) -> None:
    store = FilesystemCheckpointStore(tmp_path)
    source = "docs/aomine.md"
    # Seed a PRIOR run's checkpoint so this test can prove the contended
    # run below neither clobbers nor deletes it.
    ingester0, _llm0 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        ingester0.ingest_text(DOC_TEXT, source=source)
    store.close()  # release ingester0's own hold, like a real process exit
    prior_state = store.path_for(source).read_bytes()

    lock_path = Path(f"{store.path_for(source)}.lock")
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    external = open(lock_path, "a+b")
    fcntl.flock(external.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        # Chunk 1 is reused from the prior run's checkpoint, so the one
        # model call answers chunk 2.
        ingester, llm = _build_ingester(
            sync_client,
            async_client,
            [CHUNK2_CORRECTED_ANSWER],
            checkpoint_store=store,
            chunk_bytes=CROSS_CHUNK_BYTES,
        )
        with pytest.warns(RuntimeWarning, match="another run holds the checkpoint"):
            outcome = ingester.ingest_text(DOC_TEXT, source=source)
        assert outcome.ok
        assert len(fake_server.imported) == 1
        # Neither clobbered NOR deleted: the file on disk is still exactly
        # whatever the OTHER (lock-holding) run left behind.
        assert store.path_for(source).read_bytes() == prior_state
    finally:
        external.close()


# -- model-identity fail-fast ----------------------------------------------------


def test_checkpoint_store_without_a_derivable_model_identity_requires_checkpoint_model_id(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    llm = RecordingFakeChatModel(responses=[], seen_prompts=[])
    with pytest.raises(ValueError, match="checkpoint_model_id"):
        TaguruIngester(
            context="sake",
            llm=llm,
            client=sync_client,
            async_client=async_client,
            checkpoint_store=RecordingCheckpointStore(),
        )


def test_checkpoint_store_with_an_explicit_model_id_does_not_require_derivation(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    llm = RecordingFakeChatModel(responses=[], seen_prompts=[])
    TaguruIngester(
        context="sake",
        llm=llm,
        client=sync_client,
        async_client=async_client,
        checkpoint_store=RecordingCheckpointStore(),
        checkpoint_model_id="fake-model",
    )  # must not raise


class _NamedFakeChatModel(RecordingFakeChatModel):
    model: str = "demo-v1"


def test_model_identity_is_derived_from_a_model_attribute_when_present(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    llm = _NamedFakeChatModel(responses=[], seen_prompts=[])
    ingester = TaguruIngester(
        context="sake",
        llm=llm,
        client=sync_client,
        async_client=async_client,
        checkpoint_store=RecordingCheckpointStore(),
    )  # must not raise — model identity derived from llm.model
    fingerprint = ingester._checkpoint_fingerprint("some text", "")  # noqa: SLF001
    assert fingerprint.model == "_NamedFakeChatModel:demo-v1"


# -- mechanical removals ride the checkpoint (ADR 0013, issue #1098) -----------


def test_a_reused_chunk_keeps_its_removals(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    chunk1_self_alias = json.dumps(
        {
            "associations": [
                {"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0}
            ],
            "aliases": [{"alias": "1907年", "canonical": "1907年", "kind": "concept"}],
        },
        ensure_ascii=False,
    )
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [chunk1_self_alias, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        ingester.ingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1

    ingester2, llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester2.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert len(llm2.seen_prompts) == 1
    assert outcome.removed_items == ["chunk 1/2 aliases[0]: alias equals its canonical"]


def test_a_checkpoint_piece_written_before_removals_existed_still_loads() -> None:
    from taguru_langchain.checkpoints import _CheckpointPiece

    piece = _CheckpointPiece.from_dict(
        {
            "chunk_index": 0,
            "output": {"associations": [], "aliases": [], "questions": []},
            "user": "u",
            "answer": "{}",
        }
    )
    assert piece is not None
    assert piece.removed == []
    # A malformed removal list is a corrupt piece, like any other bad field.
    assert (
        _CheckpointPiece.from_dict(
            {
                "chunk_index": 0,
                "output": {"associations": [], "aliases": [], "questions": []},
                "user": "u",
                "answer": "{}",
                "removed": [{"path": 1}],
            }
        )
        is None
    )


async def test_a_reused_chunk_keeps_its_removals_async(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    chunk1_self_alias = json.dumps(
        {
            "associations": [
                {"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0}
            ],
            "aliases": [{"alias": "1907年", "canonical": "1907年", "kind": "concept"}],
        },
        ensure_ascii=False,
    )
    store = RecordingCheckpointStore()
    source = "docs/aomine.md"
    ingester, _llm = _build_ingester(
        sync_client,
        async_client,
        [chunk1_self_alias, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    with pytest.raises(ValueError):
        await ingester.aingest_text(DOC_TEXT, source=source)
    assert _piece_count(store, source) == 1

    ingester2, _llm2 = _build_ingester(
        sync_client,
        async_client,
        [CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = await ingester2.aingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 1
    assert outcome.removed_items == ["chunk 1/2 aliases[0]: alias equals its canonical"]


def test_a_reused_chunks_removals_name_its_current_position(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A piece reused under a different chunking keeps the chunk_index of the
    run that wrote it; the removal is still labelled by where the chunk sits
    in THIS run. Run 1 (26 bytes) chunks the text [ab, c]; run 2 (16 bytes)
    chunks it [a, b, c] and reuses c, written as chunk 2 of 2. Every chunk
    spells both names, so the occurrence check keeps the associations."""
    text = "xyxyxyxy\n\nyxyxyxyx\n\nxyxyxyxyxyxy"
    plain = json.dumps({"associations": [{"subject": "x", "label": "is", "object": "y"}]})
    self_alias = json.dumps(
        {
            "associations": [{"subject": "x", "label": "is", "object": "y"}],
            "aliases": [{"alias": "x", "canonical": "x", "kind": "concept"}],
        }
    )
    store = RecordingCheckpointStore()
    first, _llm = _build_ingester(
        sync_client, async_client, [plain, self_alias], checkpoint_store=store, chunk_bytes=26
    )
    assert first.ingest_text(text, source="docs/xy.md", dry_run=True).removed_items == [
        "chunk 2/2 aliases[0]: alias equals its canonical"
    ]
    second, _llm2 = _build_ingester(
        sync_client, async_client, [plain, plain], checkpoint_store=store, chunk_bytes=16
    )
    outcome = second.ingest_text(text, source="docs/xy.md", dry_run=True)
    assert outcome.chunks_reused == 1
    assert outcome.removed_items == ["chunk 3/3 aliases[0]: alias equals its canonical"]


def test_an_interrupted_ingest_reports_the_removals_of_its_completed_chunks(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    chunk1_self_alias = json.dumps(
        {
            "associations": [
                {"subject": "青嶺酒造", "label": "創業年", "object": "1907年", "weight": 1.0}
            ],
            "aliases": [{"alias": "1907年", "canonical": "1907年", "kind": "concept"}],
        },
        ensure_ascii=False,
    )
    for run in ("sync", "async"):
        checks = iter([False, True])
        ingester, _llm = _build_ingester(
            sync_client,
            async_client,
            [chunk1_self_alias],
            checkpoint_store=None,
            chunk_bytes=CROSS_CHUNK_BYTES,
        )
        stop = lambda checks=checks: next(checks)  # noqa: E731
        outcome = (
            ingester.ingest_text(DOC_TEXT, source="docs/aomine.md", should_stop=stop)
            if run == "sync"
            else asyncio.run(
                ingester.aingest_text(DOC_TEXT, source="docs/aomine.md", should_stop=stop)
            )
        )
        assert outcome.interrupted, run
        assert outcome.removed_items == ["chunk 1/2 aliases[0]: alias equals its canonical"], run


def test_a_checkpoint_from_an_older_rule_set_is_not_reused(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A reused piece skips the mechanical pass, so a piece accepted under
    fewer removal rules is re-extracted rather than reused unjudged. A file
    written before the rule set was recorded reads as version 0."""
    store = RecordingCheckpointStore()
    source = _seed_failed_run(sync_client, async_client, store)
    assert _piece_count(store, source) == 1
    lines = store.state[source].split(b"\n")
    header = json.loads(lines[0])
    del header["fingerprint"]["mechanical_rules"]
    store.state[source] = b"\n".join([json.dumps(header).encode(), *lines[1:]])

    ingester, llm = _build_ingester(
        sync_client,
        async_client,
        [CHUNK1_ANSWER, CHUNK2_CORRECTED_ANSWER],
        checkpoint_store=store,
        chunk_bytes=CROSS_CHUNK_BYTES,
    )
    outcome = ingester.ingest_text(DOC_TEXT, source=source)
    assert outcome.ok
    assert outcome.chunks_reused == 0
    assert len(llm.seen_prompts) == 2


def test_chunks_sharing_one_checkpoint_piece_are_pruned_independently(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A long paragraph of repeated text splits into identical pieces, and
    identical pieces reuse one checkpoint piece. Each record gets its own
    copy: chunk 3's correction makes "cd" an association name, so both reused
    chunks' "cd" alias is removed and nothing else. On a shared output the
    second removal would take "Aomine" instead, and a shared ``removed``
    would list every removal under both chunks."""
    text = "ab。" * 16 + "\n\ncd ab。"
    repeated = json.dumps(
        {
            "associations": [{"subject": "ab", "label": "is", "object": "ab。ab", "weight": 1.0}],
            "aliases": [
                {"alias": "cd", "canonical": "ab", "kind": "concept"},
                {"alias": "Aomine", "canonical": "ab", "kind": "concept"},
            ],
        }
    )
    third = json.dumps(
        {"associations": [], "aliases": [{"alias": "ab", "canonical": "ab。ab", "kind": "concept"}]}
    )
    third_corrected = json.dumps(
        {"associations": [{"subject": "cd", "label": "is", "object": "ab", "weight": 1.0}]}
    )
    store = RecordingCheckpointStore()
    # Run 1 checkpoints the repeated piece (chunk 2 already reuses it), then
    # fails on chunk 3.
    first, _llm = _build_ingester(
        sync_client,
        async_client,
        [repeated, "not json", "not json"],
        checkpoint_store=store,
        chunk_bytes=44,
    )
    with pytest.raises(ValueError):
        first.ingest_text(text, source="docs/repeated.md")
    # Run 2 reuses that one piece for chunks 1 and 2.
    ingester, llm = _build_ingester(
        sync_client,
        async_client,
        [third, third_corrected],
        checkpoint_store=store,
        chunk_bytes=44,
    )
    outcome = ingester.ingest_text(text, source="docs/repeated.md")
    assert outcome.ok
    assert outcome.chunks_reused == 2
    assert len(llm.seen_prompts) == 2
    assert outcome.removed_items == [
        "chunk 1/3 aliases[0].alias: names something the associations already contain — "
        "still so after the corrective turn; removed",
        "chunk 2/3 aliases[0].alias: names something the associations already contain — "
        "still so after the corrective turn; removed",
    ]
    assert '"alias":"Aomine"' in fake_server.imported[0]


def test_a_stage_two_failure_names_a_reused_chunk_by_its_position_in_this_run(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A reused piece carries the chunk_index of the run that wrote it. Run 1
    (26 bytes) chunks the text [ab, c]; run 2 (16 bytes) chunks it [a, b, c]
    and reuses c, written as chunk 2 of 2. Its standing schema violation must
    fail the segment as chunk 3/3, where it sits now."""
    fake_server.schema_document = {
        "type": "schema",
        "version": "2026-11-13",
        "mode": "warn",
        "closed_labels": False,
        "types": {"xy": {"is_a": []}, "yx": {"is_a": []}},
        "relations": {"is": {"domain": ["xy"], "range": ["yx"]}},
    }
    text = "xyxyxyxy\n\nyxyxyxyx\n\nxyxyxyxyxyxy"
    plain = json.dumps({"associations": [{"subject": "x", "label": "near", "object": "y"}]})
    violation = json.dumps(
        {
            "associations": [
                {"subject": "x", "label": "schema:type", "object": "yx"},
                {"subject": "y", "label": "schema:type", "object": "yx"},
                {"subject": "x", "label": "is", "object": "y"},
            ]
        }
    )
    store = RecordingCheckpointStore()
    first, _llm = _build_ingester(
        sync_client,
        async_client,
        [plain, violation, violation],
        checkpoint_store=store,
        chunk_bytes=26,
    )
    with pytest.raises(ValueError, match="chunk 2/2: still has 1 cross-chunk"):
        first.ingest_text(text, source="docs/xy.md")
    second, _llm2 = _build_ingester(
        sync_client,
        async_client,
        [plain, plain, violation],
        checkpoint_store=store,
        chunk_bytes=16,
    )
    with pytest.raises(ValueError, match="chunk 3/3: still has 1 cross-chunk"):
        second.ingest_text(text, source="docs/xy.md")
