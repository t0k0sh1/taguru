"""S3Connector/sync_object_storage (ADR 0007 §9, issue #351): dispatch by
extension/content-type, S3 identity re-stamping, tag mapping, the
two-layer checkpoint (fetch-skip + ingest-skip), deletion policy, and
``dry_run`` — exercised against :class:`~tests._s3.FakeObjectStore` (no
filesystem, no network) and the same in-memory ``FakeServer`` every other
bridge test in this suite already uses."""

from __future__ import annotations

import dataclasses
import hashlib
import io
import json
import zipfile
from datetime import UTC, datetime
from pathlib import Path

import pytest
from langchain_core.language_models.fake_chat_models import FakeListChatModel
from taguru import (
    AsyncTaguru,
    AuthenticationError,
    NotFoundError,
    PermissionDeniedError,
    ServerError,
    StorageFullError,
    Taguru,
    TaguruError,
    UnexpectedStatusError,
)

from taguru_langchain import TaguruIngester
from taguru_langchain.ingest_connectors import (
    DeletionPolicy,
    FileObjectStore,
    ImageConnector,
    ObjectNotFoundError,
    PermanentStoreError,
    RunReport,
    S3Connector,
    S3ObjectCheckpoint,
    TransientStoreError,
    default_connectors,
    sync_object_storage,
)
from taguru_langchain.ingest_connectors.document import MAX_NAME_BYTES, MAX_TAG_BYTES
from taguru_langchain.ingest_connectors.ocr import OcrRecoveredText, OcrRequest, OcrResult

from .._s3 import FakeObjectStore, write_bucket
from .conftest import FakeServer
from .test_checkpoints import RecordingCheckpointStore

EMPTY_ANSWER = json.dumps({"associations": [], "aliases": [], "questions": []})


def _ingester(
    sync_client: Taguru | None, async_client: AsyncTaguru | None, **overrides: object
) -> TaguruIngester:
    return TaguruIngester(
        context="sake",
        llm=FakeListChatModel(responses=[EMPTY_ANSWER]),
        client=sync_client,
        async_client=async_client,
        **overrides,  # type: ignore[arg-type]
    )


def test_phase_and_source_event_still_import_from_the_s3_submodule() -> None:
    """Issue #351/#352 published `Phase`/`SourceEvent` from this module;
    issue #353 moved their canonical definition to `observability.py` but
    keeps them importable from here too (`S3SyncReport` already was)."""
    from taguru_langchain.ingest_connectors import observability
    from taguru_langchain.ingest_connectors.s3 import Phase, S3SyncReport, SourceEvent

    assert Phase is observability.Phase
    assert SourceEvent is observability.SourceEvent
    assert S3SyncReport is observability.RunReport


# ---------------------------------------------------------------------------
# S3Connector — dispatch, identity re-stamping, size/source-id/tag handling
# ---------------------------------------------------------------------------


def test_dispatches_a_text_object_and_restamps_its_identity() -> None:
    store = FakeObjectStore("reports")
    store.put("notes.md", b"paragraph one.\n\nparagraph two.")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.source == "s3://reports/notes.md"
    assert document.metadata.origin_uri == "s3://reports/notes.md"
    assert document.metadata.display_name == "notes.md"
    assert document.fingerprint_inputs.parser == "taguru-text-connector"
    assert document.diagnostics == ()


def test_dispatches_an_html_object() -> None:
    store = FakeObjectStore("reports")
    store.put("page.html", b"<html><body><p>hello world</p></body></html>")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == "hello world"
    assert document.fingerprint_inputs.parser == "taguru-html-connector"


def test_dispatches_a_pdf_object() -> None:
    pytest.importorskip("pypdf")
    from .._pdfs import text_pdf  # noqa: E402

    store = FakeObjectStore("reports")
    store.put("q1.pdf", text_pdf(["quarterly results"]))
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == "quarterly results"
    assert document.fingerprint_inputs.parser == "taguru-pdf-connector"
    assert document.locators[0].locator.kind == "page"


def test_dispatches_a_docx_object() -> None:
    pytest.importorskip("docx")
    from .._docx import docx_bytes, para  # noqa: E402

    store = FakeObjectStore("reports")
    store.put("q1.docx", docx_bytes(para("quarterly results")))
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == "quarterly results"
    assert document.fingerprint_inputs.parser == "taguru-docx-connector"


def _workbook_bytes() -> bytes:
    """The shared XLSX fixture's first workbook (ADR 0061)."""
    cases = json.loads(
        (Path(__file__).resolve().parents[4] / "tests/fixtures/xlsx/cases.json").read_text(
            encoding="utf-8"
        )
    )
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, xml in cases[0]["parts"].items():
            archive.writestr(name, xml.encode("utf-8"))
    return buffer.getvalue()


@pytest.mark.parametrize(
    ("key", "content_type"),
    [
        ("sales.XLSX", None),
        ("sales", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ("sales", "application/vnd.ms-excel.sheet.macroEnabled.12"),
    ],
)
def test_dispatches_a_workbook_object(key: str, content_type: str | None) -> None:
    store = FakeObjectStore()
    store.put(key, _workbook_bytes(), content_type=content_type)
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == "| 品目 | 数量 |\n| りんご | 10 |\n\n| 備考 |"
    assert document.fingerprint_inputs.parser == "taguru-xlsx-connector"


@dataclasses.dataclass
class _OneTextAdapter:
    """Recovers the same text for every requested unit (ADR 0062)."""

    name: str = "one-text-ocr"
    version: str = "1.0.0"

    def recognize(self, request: OcrRequest) -> OcrResult:
        return OcrResult(
            texts=tuple(
                OcrRecoveredText(locator=locator, text="Text recovered from the scanned image.")
                for locator in request.locators
            )
        )


@pytest.mark.parametrize(
    ("key", "content_type"),
    [("receipt.PNG", None), ("receipt", "image/png"), ("receipt", "image/jpeg")],
)
def test_dispatches_an_image_to_an_image_connector_the_caller_passes(
    key: str, content_type: str | None
) -> None:
    """Images are dispatched only to an ImageConnector in the caller's own
    list (ADR 0062 §2.6), by extension or by content type."""
    signature = b"\xff\xd8\xff" if content_type == "image/jpeg" else b"\x89PNG\r\n\x1a\n"
    store = FakeObjectStore()
    store.put(key, signature + b"pixels", content_type=content_type)
    connector = S3Connector(store, connectors=[ImageConnector(ocr_adapter=_OneTextAdapter())])

    document = connector.read_object(next(store.list("")))

    assert document.text == "Text recovered from the scanned image."
    assert document.fingerprint_inputs.parser == "taguru-image-connector"
    assert [entry.locator.kind for entry in document.locators] == ["ocr_image"]


def test_an_image_is_unsupported_under_the_default_connectors() -> None:
    store = FakeObjectStore()
    store.put("receipt.png", b"\x89PNG\r\n\x1a\npixels")

    document = S3Connector(store).read_object(next(store.list("")))

    assert [d.code for d in document.diagnostics] == ["unsupported_format"]


def test_unsupported_extension_still_gets_one_content_type_check() -> None:
    """A key whose extension names no installed connector still gets ONE
    fetch to consult content-type (ADR 0007 §9's fallback) before giving
    up — a mislabeled key legitimately might be something else; the size
    cap (checked from the LISTING, before any fetch) is what actually
    bounds the cost of that one attempt."""
    store = FakeObjectStore()
    store.put("archive.zip", b"PK\x03\x04...")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == ""
    assert document.diagnostics[0].code == "unsupported_format"
    assert store.get_calls == {"archive.zip": 1}


def test_missing_extension_falls_back_to_content_type() -> None:
    store = FakeObjectStore()
    store.put("data", b"plain body", content_type="text/plain")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.text == "plain body"
    assert document.fingerprint_inputs.parser == "taguru-text-connector"
    assert store.get_calls == {"data": 1}


def test_missing_extension_and_unresolvable_content_type_is_unsupported() -> None:
    store = FakeObjectStore()
    store.put("data", b"\x00\x01binary", content_type="application/octet-stream")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.diagnostics[0].code == "unsupported_format"
    assert store.get_calls == {"data": 1}  # fetched once to consult content-type, never again


def test_size_cap_still_applies_on_the_content_type_fallback_fetch() -> None:
    """The content-type-fallback path (no extension match) fetches BEFORE
    a connector is even chosen — that fetch must still respect
    `max_file_bytes`, the same as the listing-driven pre-fetch check and
    `read()`'s own post-fetch check. A prior fix only guarded the LATTER
    two call sites, silently reading an oversized, extension-and-
    content-type-unresolvable object fully into memory before reporting
    `unsupported_format`. Uses `read()` (size=-1, no listing) so the
    listing-driven pre-fetch check — which would otherwise catch this
    100-byte object on its own — cannot mask the fallback-fetch site's own
    gap."""
    store = FakeObjectStore("reports")
    store.put("data", b"x" * 100, content_type="application/octet-stream")
    connector = S3Connector(store, max_file_bytes=10)

    document = connector.read("s3://reports/data")

    assert document.diagnostics[0].code == "content_too_large"


def test_content_too_large_is_reported_without_any_fetch() -> None:
    store = FakeObjectStore()
    store.put("big.txt", b"x" * 100)
    connector = S3Connector(store, max_file_bytes=10)

    document = connector.read_object(next(store.list("")))

    assert document.diagnostics[0].code == "content_too_large"
    assert store.get_calls == {}


def test_oversized_source_id_is_reported_without_any_fetch() -> None:
    store = FakeObjectStore("b")
    long_key = "x" * (MAX_NAME_BYTES + 10) + ".txt"
    store.put(long_key, b"hello")
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.diagnostics[0].code == "source_id_too_long"
    assert store.get_calls == {}


def test_object_tags_are_mapped_onto_metadata_sorted() -> None:
    store = FakeObjectStore()
    store.put("a.md", b"hello", tags={"team": "", "project": "quarterly"})
    connector = S3Connector(store)

    document = connector.read_object(next(store.list("")))

    assert document.metadata.tags == ("project=quarterly", "team")


def test_excess_tags_are_dropped_and_counted() -> None:
    store = FakeObjectStore()
    tags = {f"tag{i:03d}": "v" for i in range(35)}
    store.put("a.md", b"hello", tags=tags)
    connector = S3Connector(store)

    result = connector.read_object_result(next(store.list("")))

    assert len(result.document.metadata.tags) == 32
    assert result.tags_dropped == 3


def test_oversized_tag_value_is_dropped_and_counted() -> None:
    store = FakeObjectStore()
    store.put("a.md", b"hello", tags={"ok": "fine", "huge": "v" * MAX_TAG_BYTES})
    connector = S3Connector(store)

    result = connector.read_object_result(next(store.list("")))

    assert result.document.metadata.tags == ("ok=fine",)
    assert result.tags_dropped == 1


def test_read_via_the_plain_connector_protocol_entry_point() -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"hello")
    connector = S3Connector(store)

    assert connector.supports("s3://reports/a.md")
    assert not connector.supports("s3://other-bucket/a.md")
    document = connector.read("s3://reports/a.md")
    assert document.source == "s3://reports/a.md"


def test_read_enforces_max_file_bytes_even_without_a_listing() -> None:
    """`read()` synthesizes `size=-1` (no `ObjectMeta` from a real listing),
    which skips the pre-fetch size check entirely — the cap must still
    hold via a post-fetch check, or `read()` could pull an object of any
    size fully into memory."""
    store = FakeObjectStore("reports")
    store.put("big.txt", b"x" * 100)
    connector = S3Connector(store, max_file_bytes=10)

    document = connector.read("s3://reports/big.txt")

    assert document.diagnostics[0].code == "content_too_large"


def test_parse_options_digest_is_stable_and_reflects_config() -> None:
    store = FakeObjectStore()
    a = S3Connector(store, max_file_bytes=1024)
    b = S3Connector(store, max_file_bytes=1024)
    c = S3Connector(store, max_file_bytes=2048)
    assert a.parse_options_digest == b.parse_options_digest
    assert a.parse_options_digest != c.parse_options_digest


# ---------------------------------------------------------------------------
# sync_object_storage — orchestration: checkpoint layers, deletion, dry_run
# ---------------------------------------------------------------------------


def test_a_full_pass_imports_every_discovered_object(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content")
    store.put("b.md", b"beta content")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    # Counts tally each source's LAST phase only (ADR 0007 §11) — a source
    # that reached "imported" never counts under "discovered" too.
    assert report.imported == 2
    assert report.discovered == 0
    assert report.failed == 0
    assert len(fake_server.imported) == 2


def test_a_second_pass_with_no_change_skips_the_fetch_entirely(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content", etag="e1")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    assert store.get_calls == {"a.md": 1}

    report = sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    assert report.unchanged == 1
    assert report.imported == 0
    assert store.get_calls == {"a.md": 1}  # no second fetch at all
    assert len(fake_server.imported) == 1  # no second import either


def test_a_metadata_only_change_skips_the_re_import_but_not_the_fetch(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A listing-metadata bump (e.g. a tag/touch) with byte-identical
    content re-fetches (Layer 1 misses) but does not re-ingest (Layer 2,
    ConnectorCheckpoint, still hits) — ADR 0007 §6.3."""
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content", etag="e1")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    store.put("a.md", b"alpha content", etag="e2")  # same bytes, new etag
    report = sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    assert report.unchanged == 1
    assert store.get_calls == {"a.md": 2}  # re-fetched
    assert len(fake_server.imported) == 1  # but not re-imported


def test_genuinely_changed_content_is_re_imported(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content", etag="e1")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    store.put("a.md", b"alpha content, revised", etag="e2")
    report = sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    assert report.imported == 1
    assert len(fake_server.imported) == 2


def test_deletion_default_policy_only_reports_never_retracts(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    store.delete("b.md")
    report = sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    assert report.deleted_detected == 1
    assert report.retracted == 0
    assert fake_server.retracted == []


def test_deletion_retract_policy_withdraws_only_the_detected_deletion(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    store.delete("b.md")
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy="retract"
    )

    assert report.deleted_detected == 1
    assert report.retracted == 1
    assert fake_server.retracted == ["s3://reports/b.md"]


def test_retract_clears_both_checkpoints_so_a_recreated_object_is_reimported(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """Without clearing `S3ObjectCheckpoint`/`ConnectorCheckpoint` on
    retract, a non-versioned bucket's object deleted then recreated
    elsewhere with the SAME (size, last_modified) — the fingerprint tier
    that combination falls back to — would read as `unchanged` on the
    very next pass and never be re-ingested, even though the server no
    longer has its passage at all."""
    store = FakeObjectStore("reports")
    same_when = datetime(2026, 1, 1, tzinfo=UTC)
    store.put("a.md", b"alpha", last_modified=same_when)
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    store.delete("a.md")
    sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy="retract"
    )
    assert fake_server.retracted == ["s3://reports/a.md"]

    # Recreated with the exact same size and last_modified a non-versioned
    # bucket's fingerprint falls back to — the false-"unchanged" scenario.
    store.put("a.md", b"alpha", last_modified=same_when)
    report = sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    assert report.imported == 1
    assert len(fake_server.imported) == 2


def test_deletion_mirror_policy_self_heals_even_without_a_prior_inventory(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """`mirror` reconciles against the server's own source list under this
    prefix even on the FIRST pass, when no inventory has ever been written
    yet — a phantom source the connector's own listing never even
    mentions still gets retracted (ADR 0007 §9)."""
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    fake_server.sources = ["s3://reports/a.md", "s3://reports/phantom.md"]
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        deletion_policy="mirror",
    )

    assert report.retracted == 1
    assert fake_server.retracted == ["s3://reports/phantom.md"]


def test_mirror_sweep_reports_a_failed_context_listing_not_a_missing_context(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """A context directory that refuses to list (here 403) is the sweep's
    real failure — never "does not resolve to a context", which would send
    the operator hunting for a context that exists."""
    store = FakeObjectStore("reports")  # empty: only the mirror sweep runs
    fake_server.contexts_listing_status = 403
    with pytest.raises(PermissionDeniedError):
        sync_object_storage(
            store,
            "",
            ingester=_ingester(sync_client, async_client),
            checkpoints=RecordingCheckpointStore(),
            deletion_policy="mirror",
        )
    assert fake_server.retracted == []


def test_retract_without_a_sync_client_raises_instead_of_guessing(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()
    # The first pass needs a real sync client to ingest "a.md" at all.
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    store.delete("a.md")

    # The second pass has nothing left to fetch/ingest (the store is now
    # empty) — only `_handle_deletions` runs, and it is what must refuse an
    # async-only ingester rather than silently skipping the retract.
    with pytest.raises(ValueError, match="requires ingester.client"):
        sync_object_storage(
            store,
            "",
            ingester=_ingester(None, async_client),
            checkpoints=checkpoints,
            deletion_policy="retract",
        )


def test_events_out_is_closed_even_when_the_pass_raises(
    tmp_path: Path, sync_client: Taguru, async_client: AsyncTaguru, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`sync_object_storage` manages its `RunRecorder` with a `with` block
    specifically so an exception anywhere in the pass (here,
    `_handle_deletions`'s own `ValueError` for `deletion_policy="retract"`
    without a sync client) still closes the `events_out` file handle,
    instead of leaking it."""
    import taguru_langchain.ingest_connectors.s3 as s3_module

    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    store.delete("a.md")

    closed = []
    original_close = s3_module.RunRecorder.close

    def recording_close(self: object) -> None:
        closed.append(True)
        original_close(self)  # type: ignore[arg-type]

    monkeypatch.setattr(s3_module.RunRecorder, "close", recording_close)

    with pytest.raises(ValueError, match="requires ingester.client"):
        sync_object_storage(
            store,
            "",
            ingester=_ingester(None, async_client),
            checkpoints=checkpoints,
            deletion_policy="retract",
            events_out=tmp_path / "events.jsonl",
        )
    assert closed == [True]


def test_dry_run_touches_nothing(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        dry_run=True,
    )

    assert report.parsed == 1  # "would fetch/parse," ADR 0007 §11
    assert store.get_calls == {}
    assert fake_server.imported == []
    assert checkpoints.state == {}  # no checkpoint and no inventory written


def test_dry_run_reports_unchanged_when_the_listing_metadata_already_matches(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="e1")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)

    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, dry_run=True
    )

    assert report.unchanged == 1
    assert report.parsed == 0


def test_a_permanent_fetch_failure_fails_only_that_object(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()

    # Only the FIRST object listed ("a.md", alphabetically first) should
    # fail — the real (unpatched) FakeObjectStore.get behavior backs every
    # later call, proving one object's permanent failure doesn't abort the
    # rest of the enumeration.
    real_get = FakeObjectStore.get
    calls = {"n": 0}

    def flaky_get(key: str, *, version_id: str | None = None) -> object:
        calls["n"] += 1
        if calls["n"] == 1:
            raise PermanentStoreError("access denied")
        return real_get(store, key, version_id=version_id)

    store.get = flaky_get  # type: ignore[method-assign]

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert report.failed == 1
    assert report.imported == 1


def _ingester_answering(sync_client: Taguru, answers: list[str]) -> TaguruIngester:
    return TaguruIngester(
        context="sake", llm=FakeListChatModel(responses=answers), client=sync_client
    )


def _import_attempts(fake_server: FakeServer) -> int:
    return sum(1 for path, _ in fake_server.calls if path == "/import")


def test_a_document_the_model_cannot_extract_fails_only_that_document(
    sync_client: Taguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    store.put("b.md", b"beta", etag="b1")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester_answering(sync_client, ["not json", "not json", EMPTY_ANSWER]),
        checkpoints=checkpoints,
    )

    assert report.failed == 1
    assert report.imported == 1
    failed = [event for event in report.events if event.phase == "failed"]
    assert [event.source for event in failed] == ["s3://reports/a.md"]
    assert failed[0].diagnostic is not None
    assert failed[0].diagnostic.code == "unreadable"
    assert "the model would not produce the JSON object" in failed[0].diagnostic.message
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/a.md") is None
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/b.md") is not None

    retried = sync_object_storage(
        store,
        "",
        ingester=_ingester_answering(sync_client, [EMPTY_ANSWER]),
        checkpoints=checkpoints,
    )

    assert retried.imported == 1
    assert retried.unchanged == 1
    assert store.get_calls == {"a.md": 2, "b.md": 1}


@pytest.mark.parametrize("status", [400, 408, 409, 413, 422])
def test_an_import_the_server_rejects_fails_only_that_document(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, status: int
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    store.put("b.md", b"beta", etag="b1")
    checkpoints = RecordingCheckpointStore()
    fake_server.import_status_by_source = {"s3://reports/a.md": status}

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert report.failed == 1
    assert report.imported == 1
    failed = [event for event in report.events if event.phase == "failed"]
    assert [event.source for event in failed] == ["s3://reports/a.md"]
    assert failed[0].diagnostic is not None
    assert failed[0].diagnostic.message == f"simulated {status}"

    fake_server.import_status_by_source = {}
    retried = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert retried.imported == 1
    assert retried.unchanged == 1


def test_document_scoped_failures_never_stop_the_run_however_many_follow_each_other(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(8):
        store.put(f"{index}.md", b"content %d" % index)
    fake_server.import_status_by_source = {f"s3://reports/{index}.md": 422 for index in range(7)}

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )

    assert report.failed == 7
    assert report.imported == 1


def test_documents_the_model_cannot_extract_never_stop_the_run_however_many_follow_each_other(
    sync_client: Taguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(8):
        store.put(f"{index}.md", b"content %d" % index)

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester_answering(sync_client, ["not json"] * 14 + [EMPTY_ANSWER]),
        checkpoints=RecordingCheckpointStore(),
    )

    assert report.failed == 7
    assert report.imported == 1


@pytest.mark.parametrize(
    ("status", "error_type"),
    [
        (401, AuthenticationError),
        (403, PermissionDeniedError),
        (404, NotFoundError),
        (405, UnexpectedStatusError),
        (507, StorageFullError),
    ],
)
def test_an_error_no_document_can_get_past_stops_the_run_at_the_first_document(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    status: int,
    error_type: type[TaguruError],
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    fake_server.import_status_by_source = {
        "s3://reports/a.md": status,
        "s3://reports/b.md": status,
    }

    with pytest.raises(error_type):
        sync_object_storage(
            store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
        )

    assert _import_attempts(fake_server) == 1
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/a.md") is None


def test_a_server_that_keeps_failing_stops_the_run_at_the_fifth_document_in_a_row(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(8):
        store.put(f"{index}.md", b"content %d" % index)
    checkpoints = RecordingCheckpointStore()
    fake_server.fail_import = True

    with pytest.raises(ServerError, match="simulated import failure"):
        sync_object_storage(
            store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
        )

    assert _import_attempts(fake_server) == 5
    assert all(
        S3ObjectCheckpoint(checkpoints).load(f"s3://reports/{index}.md") is None
        for index in range(8)
    )


def test_an_imported_document_ends_a_run_of_failures(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(9):
        store.put(f"{index}.md", b"content %d" % index)
    fake_server.import_status_by_source = {
        f"s3://reports/{index}.md": 500 for index in range(9) if index != 4
    }

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )

    assert report.failed == 8
    assert report.imported == 1


def test_documents_the_server_keeps_rejecting_do_not_stop_a_later_run_of_unchanged_neighbours(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(12):
        store.put(f"{index:02}.md", b"content %d" % index, etag=f"e{index}")
    checkpoints = RecordingCheckpointStore()
    fake_server.import_status_by_source = {
        f"s3://reports/{index:02}.md": 409 for index in (1, 3, 5, 7, 9)
    }
    first = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    assert (first.failed, first.imported) == (5, 7)
    store.put("99-new.md", b"new content", etag="new")

    second = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert second.failed == 5
    assert second.unchanged == 7
    assert second.imported == 1


def _imported_diagnostics(report: RunReport) -> list[str | None]:
    return [
        event.diagnostic.message if event.diagnostic is not None else None
        for event in report.events
        if event.phase == "imported"
    ]


def test_a_refresh_that_fails_after_the_import_leaves_the_document_imported(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(6):
        store.put(f"{index}.md", b"content %d" % index, etag=f"e{index}")
    checkpoints = RecordingCheckpointStore()
    fake_server.embeddings_refresh_status = 500

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert (report.imported, report.failed) == (6, 0)
    assert (
        _imported_diagnostics(report)
        == ["imported, but a step after the import failed: provider failed"] * 6
    )
    assert len(fake_server.imported) == 6

    again = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert (again.unchanged, again.imported, again.failed) == (6, 0, 0)
    assert len(fake_server.imported) == 6


def test_a_document_imported_before_its_refresh_fails_ends_a_run_of_failures(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    for index in range(9):
        store.put(f"{index}.md", b"content %d" % index)
    fake_server.embeddings_refresh_status = 500
    fake_server.import_status_by_source = {
        f"s3://reports/{index}.md": 500 for index in range(9) if index != 4
    }

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )

    assert (report.failed, report.imported) == (8, 1)


def test_a_refresh_no_document_can_get_past_stops_the_run_with_the_document_imported(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer, tmp_path: Path
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    store.put("b.md", b"beta", etag="b1")
    checkpoints = RecordingCheckpointStore()
    fake_server.embeddings_refresh_status = 403
    events_path = tmp_path / "events.jsonl"

    with pytest.raises(PermissionDeniedError):
        sync_object_storage(
            store,
            "",
            ingester=_ingester(sync_client, async_client),
            checkpoints=checkpoints,
            events_out=events_path,
        )

    assert _import_attempts(fake_server) == 1
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/a.md") is not None
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/b.md") is None
    events = [json.loads(line) for line in events_path.read_text().splitlines()]
    assert [
        (event["source"], event["diagnostic"]["message"])
        for event in events
        if event["phase"] == "imported"
    ] == [("s3://reports/a.md", "imported, but a step after the import failed: provider failed")]


def test_a_refresh_the_provider_fails_is_named_on_the_imported_event(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    fake_server.embeddings_refresh_status = 502

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )

    assert (report.imported, report.failed) == (1, 0)
    assert _imported_diagnostics(report) == [
        "imported, but a step after the import failed: provider failed"
    ]


def test_an_import_without_a_later_failure_carries_no_diagnostic(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )

    assert _imported_diagnostics(report) == [None]


def test_mirror_returns_the_report_when_the_context_does_not_exist_yet(
    sync_client: Taguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store,
        "",
        ingester=TaguruIngester(
            context="not-created-yet",
            llm=FakeListChatModel(responses=["not json"]),
            client=sync_client,
        ),
        checkpoints=checkpoints,
        deletion_policy="mirror",
    )

    assert (report.failed, report.retracted, report.deleted_detected) == (1, 0, 0)
    assert fake_server.retracted == []


def test_mirror_still_raises_when_an_unchanged_document_has_no_context_to_be_in(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    checkpoints = RecordingCheckpointStore()
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    fake_server.sources = ["s3://reports/a.md", "s3://reports/stale.md"]

    with pytest.raises(ValueError, match="does not resolve to a context"):
        sync_object_storage(
            store,
            "",
            ingester=TaguruIngester(
                context="not-created-yet",
                llm=FakeListChatModel(responses=[EMPTY_ANSWER]),
                client=sync_client,
            ),
            checkpoints=checkpoints,
            deletion_policy="mirror",
        )

    assert fake_server.retracted == []


@pytest.mark.parametrize("deletion_policy", ["retract", "mirror"])
def test_a_deletion_still_raises_when_the_context_it_was_imported_into_is_gone(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    deletion_policy: DeletionPolicy,
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    store.delete("a.md")

    with pytest.raises(ValueError, match="does not resolve to a context"):
        sync_object_storage(
            store,
            "",
            ingester=TaguruIngester(
                context="not-created-yet",
                llm=FakeListChatModel(responses=[EMPTY_ANSWER]),
                client=sync_client,
            ),
            checkpoints=checkpoints,
            deletion_policy=deletion_policy,
        )

    assert fake_server.retracted == []


@pytest.mark.parametrize("deletion_policy", ["retract", "mirror"])
def test_a_document_that_fails_to_ingest_is_never_retracted(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    deletion_policy: DeletionPolicy,
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    store.put("b.md", b"beta", etag="b1")
    checkpoints = RecordingCheckpointStore()
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    fake_server.sources = ["s3://reports/a.md", "s3://reports/b.md"]
    store.put("a.md", b"alpha, edited", etag="a2")
    fake_server.import_status_by_source = {"s3://reports/a.md": 500}

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        deletion_policy=deletion_policy,
    )

    assert report.failed == 1
    assert report.deleted_detected == 0
    assert report.retracted == 0
    assert fake_server.retracted == []

    fake_server.import_status_by_source = {}
    retried = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        deletion_policy=deletion_policy,
    )

    assert retried.imported == 1
    assert retried.deleted_detected == 0
    assert fake_server.retracted == []


@pytest.mark.parametrize("deletion_policy", ["retract", "mirror"])
def test_an_object_whose_read_fails_in_an_unforeseen_way_fails_alone_and_is_never_retracted(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    deletion_policy: DeletionPolicy,
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", etag="a1")
    store.put("b.md", b"beta", etag="b1")
    checkpoints = RecordingCheckpointStore()
    sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )
    fake_server.sources = ["s3://reports/a.md", "s3://reports/b.md"]
    remembered = S3ObjectCheckpoint(checkpoints).load("s3://reports/a.md")
    store.put("a.md", b"alpha, edited", etag="a2")
    store.put("b.md", b"beta, edited", etag="b2")
    real_get = FakeObjectStore.get

    def cut_off_get(key: str, *, version_id: str | None = None) -> object:
        if key == "a.md":
            raise RuntimeError("body ended after 3 of 13 bytes")
        return real_get(store, key, version_id=version_id)

    store.get = cut_off_get  # type: ignore[method-assign]

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        deletion_policy=deletion_policy,
    )

    assert report.failed == 1
    assert report.imported == 1
    failed = [event for event in report.events if event.phase == "failed"]
    assert [event.source for event in failed] == ["s3://reports/a.md"]
    assert failed[0].diagnostic is not None
    assert failed[0].diagnostic.message == "body ended after 3 of 13 bytes"
    assert report.deleted_detected == 0
    assert fake_server.retracted == []
    assert remembered is not None
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/a.md") == remembered


def test_tags_that_fail_to_read_in_an_unforeseen_way_leave_the_object_untagged() -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha", tags={"team": "ingest"})

    def broken_tags(key: str) -> object:
        raise RuntimeError("connection reset while reading tags")

    store.object_tags = broken_tags  # type: ignore[method-assign]

    result = S3Connector(store).read_object_result(next(store.list("")))

    assert result.document.text == "alpha"
    assert result.document.metadata.tags == ()
    assert result.tags_dropped == 0


class _MissingDependencyConnector:
    """A `.pdf` connector whose optional package cannot load — what the
    TypeScript PdfConnector does without pdfjs-dist (issue #1151)."""

    parser = "missing-dependency"
    parser_version = "1.0.0"

    def parse_options_digest(self) -> str:
        return ""

    def supports(self, reference: str) -> bool:
        return reference.endswith(".pdf")

    def read(self, reference: str) -> object:
        raise ImportError("PdfConnector requires pypdf — install with pip install pypdf")


def test_a_raising_connector_fails_only_that_object(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.pdf", b"%PDF-1.7 scanned")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    connectors = [_MissingDependencyConnector(), *default_connectors()]
    connector = S3Connector(store, connectors=connectors)  # type: ignore[list-item]

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        connector=connector,
    )

    assert report.failed == 1
    assert report.imported == 1
    failed = [event for event in report.events if event.phase == "failed"]
    assert [event.source for event in failed] == ["s3://reports/a.pdf"]
    assert failed[0].diagnostic is not None
    assert failed[0].diagnostic.code == "unreadable"
    assert failed[0].diagnostic.message == (
        "PdfConnector requires pypdf — install with pip install pypdf"
    )
    # Not remembered: installing the package reads it on the next pass.
    assert S3ObjectCheckpoint(checkpoints).load("s3://reports/a.pdf") is None


def test_a_raising_connector_yields_an_unreadable_document_from_read() -> None:
    store = FakeObjectStore()
    store.put("a.pdf", b"%PDF-1.7 scanned", content_type="application/pdf")
    connector = S3Connector(store, connectors=[_MissingDependencyConnector()])  # type: ignore[list-item]

    document = connector.read_object(next(store.list("")))

    assert document.text == ""
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("unreadable", "PdfConnector requires pypdf — install with pip install pypdf")
    ]
    assert document.metadata.content_type == "application/pdf"
    assert document.fingerprint_inputs.parser == "taguru-s3-connector"
    assert document.fingerprint_inputs.raw_content_sha256 == (
        hashlib.sha256(b"%PDF-1.7 scanned").hexdigest()
    )


def test_a_vanished_object_is_skipped_not_failed(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    checkpoints = RecordingCheckpointStore()

    def missing(key: str, *, version_id: str | None = None) -> object:
        raise ObjectNotFoundError("gone")

    store.get = missing  # type: ignore[method-assign]

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert report.skipped == 1
    assert report.failed == 0


def test_a_listing_failure_fails_the_pass_and_never_writes_the_inventory(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.fail_list_with = TransientStoreError("timeout")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store, "", ingester=_ingester(sync_client, async_client), checkpoints=checkpoints
    )

    assert report.failed == 1
    assert not any(key.startswith("s3-inventory:") for key in checkpoints.state)


@pytest.mark.parametrize("policy", ["report", "retract", "mirror"])
@pytest.mark.parametrize(
    "error", [TransientStoreError("503 SlowDown"), PermanentStoreError("ExpiredToken")]
)
def test_a_listing_failure_after_a_good_pass_deletes_nothing(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    policy: DeletionPolicy,
    error: Exception,
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)
    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    fake_server.sources = ["s3://reports/a.md", "s3://reports/b.md"]
    before = dict(checkpoints.state)

    store.fail_list_with = error
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy=policy
    )

    assert report.failed == 1
    assert report.deleted_detected == 0
    assert report.retracted == 0
    assert fake_server.retracted == []
    assert checkpoints.state == before


def test_a_deletion_is_still_detected_once_the_listing_recovers(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)
    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    store.delete("b.md")
    store.fail_list_with = TransientStoreError("503 SlowDown")
    sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy="retract"
    )
    store.fail_list_with = None
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy="retract"
    )

    assert report.unchanged == 1
    assert report.deleted_detected == 1
    assert report.retracted == 1
    assert fake_server.retracted == ["s3://reports/b.md"]


@pytest.mark.parametrize("policy", ["retract", "mirror"])
def test_an_unreadable_subdirectory_pauses_deletions_only_below_it(
    tmp_path: Path,
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    policy: DeletionPolicy,
) -> None:
    write_bucket(tmp_path, {"gone.md": b"gone", "locked/kept.md": b"kept"})
    store = FileObjectStore(tmp_path)
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)
    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    fake_server.sources = [
        f"{store.base_uri}/gone.md",
        f"{store.base_uri}/locked/kept.md",
        f"{store.base_uri}/locked/never-listed.md",
    ]

    (tmp_path / "gone.md").unlink()
    write_bucket(tmp_path, {"new.md": b"new"})
    locked = tmp_path / "locked"
    locked.chmod(0o000)
    try:
        report = sync_object_storage(
            store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy=policy
        )
    finally:
        locked.chmod(0o755)

    assert fake_server.retracted == [f"{store.base_uri}/gone.md"]
    assert report.deleted_detected == 1
    assert report.imported == 1
    assert report.failed == 1

    fake_server.retracted.clear()
    fake_server.sources = [f"{store.base_uri}/new.md", f"{store.base_uri}/locked/kept.md"]
    (locked / "kept.md").unlink()
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy=policy
    )

    assert fake_server.retracted == [f"{store.base_uri}/locked/kept.md"]
    assert report.deleted_detected == 1
    assert report.unchanged == 1
    assert report.failed == 0


@pytest.mark.parametrize("policy", ["report", "retract", "mirror"])
def test_an_object_imported_by_an_incomplete_pass_is_detected_when_it_disappears(
    tmp_path: Path,
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    policy: DeletionPolicy,
) -> None:
    write_bucket(tmp_path, {"locked/kept.md": b"kept"})
    store = FileObjectStore(tmp_path)
    checkpoints = RecordingCheckpointStore()
    ingester = _ingester(sync_client, async_client)
    sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)

    write_bucket(tmp_path, {"brief.md": b"brief"})
    locked = tmp_path / "locked"
    locked.chmod(0o000)
    try:
        sync_object_storage(store, "", ingester=ingester, checkpoints=checkpoints)
    finally:
        locked.chmod(0o755)
    fake_server.sources = [f"{store.base_uri}/brief.md", f"{store.base_uri}/locked/kept.md"]
    (tmp_path / "brief.md").unlink()
    report = sync_object_storage(
        store, "", ingester=ingester, checkpoints=checkpoints, deletion_policy=policy
    )

    assert report.deleted_detected == 1
    expected = [] if policy == "report" else [f"{store.base_uri}/brief.md"]
    assert fake_server.retracted == expected


def test_an_incomplete_listing_stays_failed_when_an_object_key_equals_the_prefix(
    tmp_path: Path, sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    write_bucket(tmp_path, {"notes.md": b"notes", "notes.md.d/secret.md": b"secret"})
    locked = tmp_path / "notes.md.d"
    locked.chmod(0o000)
    try:
        report = sync_object_storage(
            FileObjectStore(tmp_path),
            "notes.md",
            ingester=_ingester(sync_client, async_client),
            checkpoints=RecordingCheckpointStore(),
        )
    finally:
        locked.chmod(0o755)

    assert report.imported == 1
    assert report.failed == 1


def test_should_stop_before_any_fetch_still_discovers_everything_and_writes_the_inventory(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    """Issue #353 (ADR 0007 §11) changed this: the full listing is now
    always drained and every object reported `discovered` BEFORE
    `should_stop` is consulted at all — so an immediate stop no longer
    leaves the listing itself incomplete. Because the listing (and
    therefore `seen_sources`) is always complete regardless of where
    fetch/import got interrupted, the inventory this run leaves behind is
    trustworthy and gets saved, unlike the pre-#353 behavior this test
    used to pin (interleaved listing+fetch, where a stop this early meant
    the listing was itself incomplete and had to skip saving the
    inventory to avoid manufacturing false deletions next run)."""
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha")
    store.put("b.md", b"beta")
    checkpoints = RecordingCheckpointStore()

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=checkpoints,
        should_stop=lambda: True,
    )

    assert report.interrupted is True
    assert report.discovered == 2
    assert report.imported == 0
    assert store.get_calls == {}  # every discover landed before the first fetch
    assert any(key.startswith("s3-inventory:") for key in checkpoints.state)


# ---------------------------------------------------------------------------
# Cross-connector observability (ADR 0007 §11, issue #353) — the pieces
# S3's own report now shares with sync_references's.
# ---------------------------------------------------------------------------


def test_events_out_writes_the_same_shape_as_the_returned_events(
    tmp_path: Path, sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content")
    events_path = tmp_path / "events.jsonl"

    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
        events_out=events_path,
    )

    on_disk = [json.loads(line) for line in events_path.read_text(encoding="utf-8").splitlines()]
    from_report = [event.to_dict() for event in report.events]
    assert on_disk == from_report
    assert report.events_path == str(events_path)
    phases = [line["phase"] for line in on_disk if line["source"] == "s3://reports/a.md"]
    assert phases == ["discovered", "parsed", "extracted", "imported"]


def test_duration_ms_is_non_negative_on_a_real_run(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    """A monotonic clock's own resolution can make a fast run measure
    `0.0` — only non-negativity is a guaranteed property, never a strict
    positive."""
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content")
    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )
    assert report.duration_ms >= 0.0


def test_parsed_bytes_is_the_objects_own_size_not_the_parsed_texts(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    """Issue #353 changed this: `parsed`'s `bytes` used to be the PARSED
    TEXT's byte length (`len(document.text.encode())`); it is now the raw
    object's own size, matching every other connector driver's convention
    (`SourceEvent.bytes` is "the source's own bytes, never the parsed
    text's" — a sum over that column would otherwise be meaningless for
    phases that carry no text)."""
    store = FakeObjectStore("reports")
    body = b"alpha content, deliberately longer than the parsed text will be"
    store.put("a.md", body)
    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )
    parsed_event = next(e for e in report.events if e.phase == "parsed")
    assert parsed_event.bytes == len(body)


def test_duplicate_listing_key_does_not_disturb_the_winning_occurrences_tally(
    sync_client: Taguru, async_client: AsyncTaguru
) -> None:
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content")

    class _DuplicateListingStore:
        """Wraps a real `FakeObjectStore`, yielding its one object TWICE
        from `list()` — simulating a store bug/quirk (ADR 0007 §11.1); a
        real S3-compatible listing should never do this, but the driver
        must not corrupt its own tally if one does."""

        def __init__(self, inner: FakeObjectStore) -> None:
            self._inner = inner

        @property
        def base_uri(self) -> str:
            return self._inner.base_uri

        def list(self, prefix: str) -> object:
            metas = list(self._inner.list(prefix))
            return iter(metas + metas)

        def get(self, key: str, *, version_id: str | None = None) -> object:
            return self._inner.get(key, version_id=version_id)

        def object_tags(self, key: str) -> object:
            return self._inner.object_tags(key)

    report = sync_object_storage(
        _DuplicateListingStore(store),  # type: ignore[arg-type]
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )
    assert report.imported == 1
    assert store.get_calls == {"a.md": 1}
    assert any(
        e.diagnostic is not None and e.diagnostic.code == "duplicate_source" for e in report.events
    )


def test_locators_and_sections_dropped_are_surfaced_on_the_report(
    sync_client: Taguru, async_client: AsyncTaguru, fake_server: FakeServer
) -> None:
    """ADR 0007 §5's `locators_dropped`/`sections_dropped` were previously
    unreachable from `sync_object_storage` (it discarded `IngestOutcome`
    entirely) — issue #353 wires them into the run report. The server (not
    the connector) is what actually computes a drop count, so this drives
    it the same way `test_ingester.py::
    test_ingest_text_propagates_section_and_locator_counts_from_the_server`
    does: `fake_server.import_result_override`."""
    fake_server.import_result_override = {
        "context_id": "sake",
        "source_id": "s3://reports/a.md",
        "created": True,
        "retracted": 0,
        "associations": 0,
        "aliases": 0,
        "passage_stored": True,
        "passage_dropped": False,
        "questions_stored": 0,
        "questions_dropped": 0,
        "sections_stored": 0,
        "sections_dropped": 2,
        "locators_stored": 0,
        "locators_dropped": 4,
        "association_paragraphs_dropped": 0,
    }
    store = FakeObjectStore("reports")
    store.put("a.md", b"alpha content")
    report = sync_object_storage(
        store,
        "",
        ingester=_ingester(sync_client, async_client),
        checkpoints=RecordingCheckpointStore(),
    )
    assert report.imported == 1
    assert report.locators_dropped == 4
    assert report.sections_dropped == 2


# ---------------------------------------------------------------------------
# S3ObjectCheckpoint — the cheap "skip the fetch" layer, on its own
# ---------------------------------------------------------------------------


def test_s3_object_checkpoint_round_trips() -> None:
    checkpoint = S3ObjectCheckpoint(RecordingCheckpointStore())
    checkpoint.save("s3://b/k", ("etag", "abc"))
    assert checkpoint.load("s3://b/k") == ("etag", "abc")


def test_s3_object_checkpoint_is_none_when_never_saved() -> None:
    checkpoint = S3ObjectCheckpoint(RecordingCheckpointStore())
    assert checkpoint.load("s3://b/never-seen") is None


def test_s3_object_checkpoint_is_none_on_corrupt_bytes() -> None:
    store = RecordingCheckpointStore(seed={"s3-object:s3://b/k": b"not json {"})
    checkpoint = S3ObjectCheckpoint(store)
    assert checkpoint.load("s3://b/k") is None


def test_s3_object_checkpoint_delete_removes_the_entry() -> None:
    checkpoint = S3ObjectCheckpoint(RecordingCheckpointStore())
    checkpoint.save("s3://b/k", ("etag", "abc"))
    checkpoint.delete("s3://b/k")
    assert checkpoint.load("s3://b/k") is None


# ---------------------------------------------------------------------------
# Credential boundary (ADR 0007 §9): never checkpoint, batch, log, or
# metadata — a real boto3 client, built from fake-but-distinctive env-chain
# credentials, stubbed at the HTTP layer (never a live bucket).
# ---------------------------------------------------------------------------


def test_credentials_never_appear_in_checkpoint_report_or_document_bytes(
    sync_client: Taguru,
    async_client: AsyncTaguru,
    fake_server: FakeServer,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pytest.importorskip("boto3")
    import boto3
    from botocore.response import StreamingBody
    from botocore.stub import Stubber

    fake_access_key = "AKIAFAKEFAKEFAKEFAKE"
    fake_secret = "Fake/Secret+Access+Key+Value+Never+Persisted"
    fake_session_token = "fake-session-token-never-persisted"
    monkeypatch.setenv("AWS_ACCESS_KEY_ID", fake_access_key)
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", fake_secret)
    monkeypatch.setenv("AWS_SESSION_TOKEN", fake_session_token)
    monkeypatch.setenv("AWS_DEFAULT_REGION", "us-east-1")

    # Built via `boto3.Session()` with NO explicit credential arguments —
    # exactly the standard chain S3ObjectStore itself uses — so the fake
    # secrets above flow through the same path a real deployment's env
    # vars would, not a shortcut that bypasses credential resolution.
    client = boto3.client("s3")
    stubber = Stubber(client)
    stubber.add_response("get_bucket_versioning", {}, {"Bucket": "reports"})
    stubber.add_response(
        "list_objects_v2",
        {
            "Contents": [{"Key": "a.md", "Size": 5, "ETag": '"abc"'}],
            "IsTruncated": False,
        },
        {"Bucket": "reports", "Prefix": ""},
    )
    stubber.add_response(
        "get_object",
        {
            "Body": StreamingBody(io.BytesIO(b"hello world"), 11),
            "ContentType": "text/markdown",
        },
        {"Bucket": "reports", "Key": "a.md"},
    )
    stubber.add_response("get_object_tagging", {"TagSet": []}, {"Bucket": "reports", "Key": "a.md"})

    from taguru_langchain.ingest_connectors import S3ObjectStore

    store = S3ObjectStore("reports", client=client)
    checkpoints = RecordingCheckpointStore()

    with stubber:
        report = sync_object_storage(
            store,
            "",
            ingester=_ingester(sync_client, async_client),
            checkpoints=checkpoints,
        )

    assert report.imported == 1
    haystacks: list[str] = [
        json.dumps(str(checkpoints.state)),
        json.dumps([dataclasses.asdict(event) for event in report.events], default=str),
        *fake_server.imported,
    ]
    for secret in (fake_access_key, fake_secret, fake_session_token):
        for haystack in haystacks:
            assert secret not in haystack
