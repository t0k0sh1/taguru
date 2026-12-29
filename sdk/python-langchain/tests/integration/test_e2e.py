"""Retriever + Ingester against the real server (LLM stays a deterministic fake)."""

from __future__ import annotations

import dataclasses
import io
import json
import zipfile
from pathlib import Path

import pytest
from langchain_core.documents import Document
from langchain_core.language_models.fake_chat_models import FakeListChatModel
from taguru import Locator, Taguru

from taguru_langchain import FilesystemCheckpointStore, TaguruIngester, TaguruRetriever
from taguru_langchain.ingest_connectors import (
    LocatorEntry,
    TextFileConnector,
    ingest_connector_document,
    open_object_store,
    sync_object_storage,
    sync_references,
)

from .conftest import context_id_of, try_context_id_of


def test_retriever_serves_both_lanes_from_the_seeded_context(
    client: Taguru, server: object, seeded: str
) -> None:
    retriever = TaguruRetriever(context_id=seeded, client=client, k=8)
    documents = retriever.invoke("青嶺酒造")

    assert documents
    graph_backed = [d for d in documents if "graph" in d.metadata["lane"]]
    assert graph_backed, "the graph lane must surface the seeded facts"
    # The 杜氏 fact is paragraph-located, so its Document carries the verbatim
    # paragraph text as page_content.
    located = [d for d in documents if d.metadata.get("paragraph") == 1]
    assert located
    assert "高瀬" in located[0].page_content
    assert located[0].metadata["source"] == "docs/aomine.md"
    labels = {a["label"] for d in graph_backed for a in d.metadata.get("associations", [])}
    assert "杜氏" in labels


async def test_retriever_async_lane(client: Taguru, seeded: str) -> None:
    # env-based connection; the retriever owns its clients, so it closes them
    async with TaguruRetriever(context_id=seeded, k=4) as retriever:
        documents = await retriever.ainvoke("青嶺酒造")
    assert documents
    assert len(documents) <= 4


def test_retriever_text_lane_catches_answer_shaped_queries(client: Taguru, seeded: str) -> None:
    with TaguruRetriever(context_id=seeded, include_graph=False, k=3) as retriever:
        documents = retriever.invoke("1907年に創業した")
    assert documents
    assert documents[0].metadata["lane"] == "text"
    assert "1907年" in documents[0].page_content


INGEST_ANSWER = json.dumps(
    {
        "associations": [
            {
                "subject": "月白堂",
                "label": "kind",
                "object": "和菓子屋",
                "weight": 1.0,
                "paragraph": 0,
            },
            {
                "subject": "月白堂",
                "label": "名物",
                "object": "栗きんとん",
                "weight": 1.0,
                "paragraph": 1,
            },
        ],
        "aliases": [{"alias": "Geppakudo", "canonical": "月白堂", "kind": "concept"}],
        "questions": [{"paragraph": 1, "question": "名物は何ですか?"}],
    },
    ensure_ascii=False,
)

SHOP_DOC = "月白堂は架空の和菓子屋である。\n\n名物は栗きんとんである。"


def test_ingester_end_to_end_and_idempotent(client: Taguru, server: object) -> None:
    llm = FakeListChatModel(responses=[INGEST_ANSWER, INGEST_ANSWER, INGEST_ANSWER])
    ingester = TaguruIngester(
        context="wagashi",
        llm=llm,
        client=client,
        create_context=True,
        context_description="和菓子屋の知識",
        questions=2,
    )

    # Dry run first: rendered, validated, nothing applied.
    dry = ingester.ingest_text(SHOP_DOC, source="docs/geppakudo.md", dry_run=True)
    assert dry.ok and dry.ndjson is not None
    assert try_context_id_of(client, "wagashi") is None

    outcomes = ingester.ingest_documents(
        [Document(page_content=SHOP_DOC, metadata={"source": "docs/geppakudo.md"})]
    )
    assert outcomes[0].ok
    assert outcomes[0].created
    assert outcomes[0].associations == 2
    assert outcomes[0].aliases == 1
    assert outcomes[0].passage_stored
    assert outcomes[0].questions_stored == 1
    # 501 (no embedding provider in tests) must stay silent.
    assert outcomes[0].embeddings_refresh_warning is None

    # The server registered the context under the id the ingester minted
    # client-side (the dry run's header carried the same one) and the
    # create block's name (#965).
    minted_id = json.loads(dry.ndjson.split("\n", 1)[0])["context_id"]
    assert context_id_of(client, "wagashi") == minted_id

    ctx = client.context(context_id_of(client, "wagashi"))
    match = ctx.query(subject="月白堂", label="名物").matches[0]
    assert match.object == "栗きんとん"
    assert match.attributions[0].paragraph == 1
    assert ctx.resolve("Geppakudo")[0].name == "月白堂"
    assert "栗きんとん" in ctx.lookup_passages(["docs/geppakudo.md"]).passages["docs/geppakudo.md"]

    # Re-ingesting the same document is a per-source replace, never a
    # double-count.
    before = ctx.query(subject="月白堂", label="名物").matches[0]
    again = ingester.ingest_text(SHOP_DOC, source="docs/geppakudo.md")
    assert again.ok and again.retracted > 0
    after = ctx.query(subject="月白堂", label="名物").matches[0]
    assert after.weight == before.weight
    assert after.count == before.count

    # The ingested knowledge is immediately retrievable through the retriever.
    retriever = TaguruRetriever(context_id=context_id_of(client, "wagashi"), client=client, k=4)
    documents = retriever.invoke("月白堂")
    assert any("栗きんとん" in d.page_content for d in documents)

    client.contexts.delete(context_id_of(client, "wagashi"))


def test_a_document_with_unicode_line_separators_is_stored_verbatim_under_the_servers_paragraphs(
    client: Taguru, server: object
) -> None:
    document = "月白堂は\u2028架空の\u2029和菓子屋\x85である。\n\u2028\n名物は栗きんとんである。"
    ingester = TaguruIngester(
        context="wagashi-separators",
        llm=FakeListChatModel(responses=[INGEST_ANSWER]),
        client=client,
        create_context=True,
        context_description="和菓子屋の知識",
        questions=2,
    )

    outcome = ingester.ingest_text(document, source="docs/geppakudo.md")

    assert outcome.ok and outcome.passage_stored
    assert outcome.associations == 2
    ctx = client.context(context_id_of(client, "wagashi-separators"))
    assert ctx.lookup_passages(["docs/geppakudo.md"]).passages["docs/geppakudo.md"] == document
    match = ctx.query(subject="月白堂", label="名物").matches[0]
    assert match.attributions[0].paragraph == 1

    client.contexts.delete(context_id_of(client, "wagashi-separators"))


def test_connector_document_round_trips_sections_and_locators_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """ADR 0007 (issue #347)'s own acceptance bar, against the real server
    rather than the unit-test FakeServer mock: a connector's normalized
    document reaches TaguruIngester end to end (``taguru_langchain.
    ingest_connectors.TextFileConnector`` -> ``ingest_connector_document``
    -> ``POST /import``), and both its section heading and a typed locator
    survive storage and the ``/citations`` response round trip (ADR 0007
    §7, landed by #346/PR #360)."""
    text = "# 藍染工房\n\n藍染めの技法を伝える工房である。\n\n代表作は暖簾である。\n"
    path = tmp_path / "aizome.md"
    path.write_text(text, encoding="utf-8")

    document = TextFileConnector().read(str(path))
    assert document.diagnostics == ()
    assert len(document.sections) == 1
    assert document.sections[0].paragraph == 0
    assert document.sections[0].section == "藍染工房"

    # TextFileConnector never produces a locator (no natural page/slide in
    # .md/.txt) — a synthetic one exercises the same wire path #348-#351's
    # real page/slide/sheet connectors will use.
    document = dataclasses.replace(
        document, locators=(LocatorEntry(paragraph=2, locator=Locator(kind="page", value="1")),)
    )

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="aizome",
        llm=llm,
        client=client,
        create_context=True,
        context_description="connector round trip (issue #347)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.sections_stored == 1
        assert outcome.locators_stored == 1

        ctx = client.context(context_id_of(client, "aizome"))
        heading_citation = ctx.cite_passage(document.source, 0)
        assert heading_citation.section == "藍染工房"

        located_citation = ctx.cite_passage(document.source, 2)
        assert located_citation.locator == Locator(kind="page", value="1")
    finally:
        # Guaranteed even if an assertion above fails — otherwise "aizome"
        # is left behind on the shared real server and the next run starts
        # from create_context=True colliding with an already-existing
        # context, turning one failure into a second, unrelated one.
        leftover = try_context_id_of(client, "aizome")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_pdf_connector_document_round_trips_page_locators_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """The PDF connector's own acceptance bar (issue #348), against the
    real server: unlike the synthetic locator #347's own round-trip test
    above attaches by hand, this locator comes straight from
    ``PdfConnector.read`` — the PDF's own page boundaries — and still
    reaches ``Citation.locator`` unchanged."""
    pytest.importorskip("pypdf")
    from taguru_langchain.ingest_connectors import PdfConnector

    from .._pdfs import text_pdf

    # ASCII only: the hand-built test PDF (tests/_pdfs.py) uses the base14
    # Helvetica font with no embedded CJK glyphs/ToUnicode CMap, unlike
    # this suite's other fixtures.
    path = tmp_path / "workshop.pdf"
    path.write_bytes(
        text_pdf(
            [
                "Indigo Workshop\n\nThe workshop preserves indigo dyeing techniques.",
                "Its best known product is a noren curtain.",
            ]
        )
    )

    document = PdfConnector().read(str(path))
    assert document.diagnostics == ()
    assert len(document.locators) == 3
    assert document.locators[2].locator == Locator(kind="page", value="2")

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="indigo-workshop",
        llm=llm,
        client=client,
        create_context=True,
        context_description="PDF connector round trip (issue #348)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.locators_stored == len(document.locators)

        ctx = client.context(context_id_of(client, "indigo-workshop"))
        located_citation = ctx.cite_passage(document.source, 2)
        assert located_citation.locator == Locator(kind="page", value="2")
    finally:
        leftover = try_context_id_of(client, "indigo-workshop")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_html_connector_document_round_trips_fragment_locators_to_citations(
    client: Taguru,
) -> None:
    """The HTML connector's own acceptance bar (issue #349), against the
    real server: a fetched page's own heading `id` becomes a `fragment`
    locator, and its heading hierarchy becomes a breadcrumb `section` —
    both surviving storage and the `/citations` response round trip
    unchanged, the same bar #348's PDF-page-locator test above clears for
    page numbers instead."""
    from taguru_langchain.ingest_connectors import HtmlConnector

    from .._httpd import Route, serve

    body = b"""<html><head><title>Weaving Studio</title></head><body><main>
    <h1 id="top">Weaving Studio</h1>
    <p>The studio preserves traditional loom weaving.</p>
    <h2 id="products">Products</h2>
    <p>Its best known product is an obi sash.</p>
    </main></body></html>"""

    with serve({"/studio": Route(body=body)}) as httpd:
        document = HtmlConnector(allow_private_networks=True).read(f"{httpd.base_url}/studio")

    assert document.diagnostics == ()
    assert [(s.paragraph, s.section) for s in document.sections] == [
        (0, "Weaving Studio"),
        (2, "Weaving Studio > Products"),
    ]
    assert document.locators[2].locator == Locator(kind="fragment", value="products")

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="weaving-studio",
        llm=llm,
        client=client,
        create_context=True,
        context_description="HTML connector round trip (issue #349)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.sections_stored == len(document.sections)
        assert outcome.locators_stored == len(document.locators)

        ctx = client.context(context_id_of(client, "weaving-studio"))
        heading_citation = ctx.cite_passage(document.source, 2)
        assert heading_citation.section == "Weaving Studio > Products"
        assert heading_citation.locator == Locator(kind="fragment", value="products")
    finally:
        leftover = try_context_id_of(client, "weaving-studio")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_docx_connector_document_round_trips_table_locators_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """The DOCX connector's own acceptance bar (issue #350), against the
    real server: a table's own document position becomes a `table`
    locator — unlike #349's HTML `fragment` locator (spent on the
    surrounding heading instead), this is the one DOCX has no page/anchor
    of its own to compete with (ADR 0007 §7.2) — and both it and the
    heading hierarchy's breadcrumb `section` survive storage and the
    `/citations` response round trip unchanged, the same bar #348's
    PDF-page-locator test above clears for page numbers instead."""
    pytest.importorskip("docx")
    from taguru_langchain.ingest_connectors import DocxConnector

    from .._docx import docx_bytes, heading, para, table

    body = (
        heading("Pottery Studio", 1)
        + para("The studio preserves traditional raku firing.")
        + heading("Products", 2)
        + table([["Item", "Price"], ["Tea bowl", "3000"]])
    )
    path = tmp_path / "pottery.docx"
    path.write_bytes(docx_bytes(body))

    document = DocxConnector().read(str(path))
    assert document.diagnostics == ()
    assert [(s.paragraph, s.section) for s in document.sections] == [
        (0, "Pottery Studio"),
        (2, "Pottery Studio > Products"),
    ]
    assert document.locators[0].locator == Locator(kind="table", value="1")

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="pottery-studio",
        llm=llm,
        client=client,
        create_context=True,
        context_description="DOCX connector round trip (issue #350)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.sections_stored == len(document.sections)
        assert outcome.locators_stored == len(document.locators)

        ctx = client.context(context_id_of(client, "pottery-studio"))
        table_paragraph = document.locators[0].paragraph
        table_citation = ctx.cite_passage(document.source, table_paragraph)
        assert table_citation.section == "Pottery Studio > Products"
        assert table_citation.locator == Locator(kind="table", value="1")
    finally:
        leftover = try_context_id_of(client, "pottery-studio")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_ocr_text_round_trips_its_own_locator_kinds_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """Text an OCR adapter recovered keeps its own locator kind through the
    real server (ADR 0062 §2.7): `ocr_page` for a scanned PDF page,
    `ocr_image` for an image file. A fake adapter stands in for the engine."""
    pytest.importorskip("pypdf")
    from taguru_langchain.ingest_connectors import ImageConnector, PdfConnector
    from taguru_langchain.ingest_connectors.ocr import OcrRecoveredText, OcrRequest, OcrResult

    from .._pdfs import scanned_pdf

    class _Adapter:
        name = "fake-ocr"
        version = "1.0.0"

        def recognize(self, request: OcrRequest) -> OcrResult:
            return OcrResult(
                texts=tuple(
                    OcrRecoveredText(
                        locator=locator,
                        text=f"Recovered by OCR for {locator.kind} {locator.value}.",
                    )
                    for locator in request.locators
                )
            )

    pdf_path = tmp_path / "scan.pdf"
    pdf_path.write_bytes(scanned_pdf(1))
    image_path = tmp_path / "receipt.png"
    image_path.write_bytes(b"\x89PNG\r\n\x1a\npixels")
    documents = [
        (
            PdfConnector(ocr_adapter=_Adapter()).read(str(pdf_path)),
            Locator(kind="ocr_page", value="1"),
        ),
        (
            ImageConnector(ocr_adapter=_Adapter()).read(str(image_path)),
            Locator(kind="ocr_image", value="1"),
        ),
    ]
    for document, _ in documents:
        assert document.diagnostics == ()

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})] * 2
    )
    ingester = TaguruIngester(
        context="ocr-scans",
        llm=llm,
        client=client,
        create_context=True,
        context_description="OCR locator round trip (issue #1116)",
    )
    try:
        for document, locator in documents:
            outcome = ingest_connector_document(ingester, document)
            assert outcome.ok
            assert outcome.locators_stored == 1
            ctx = client.context(context_id_of(client, "ocr-scans"))
            assert ctx.cite_passage(document.source, 0).locator == locator
    finally:
        leftover = try_context_id_of(client, "ocr-scans")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_xlsx_connector_document_round_trips_sheet_locators_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """The XLSX connector against the real server (issue #1115, ADR 0061):
    a block's range, a chart's anchored range and a chartsheet's sheet-only
    `sheet` locator, and each sheet's section, survive storage and the
    `/citations` round trip unchanged. The workbook is the shared fixture's
    chart case, so the text is the one both SDKs pin."""
    from taguru_langchain.ingest_connectors import XlsxConnector

    cases = json.loads(
        (Path(__file__).resolve().parents[4] / "tests/fixtures/xlsx/cases.json").read_text(
            encoding="utf-8"
        )
    )
    parts = next(
        case["parts"]
        for case in cases
        if case["name"] == "charts_on_a_worksheet_and_a_chartsheet_are_read"
    )
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, xml in parts.items():
            archive.writestr(name, xml.encode("utf-8"))
    path = tmp_path / "sales.xlsx"
    path.write_bytes(buffer.getvalue())

    document = XlsxConnector().read(str(path))
    assert document.diagnostics == ()
    assert [(e.paragraph, e.locator.value) for e in document.locators] == [
        (0, "S!A1"),
        (1, "S!C1:I16"),
        (2, "'C'"),
    ]

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="sales-workbook",
        llm=llm,
        client=client,
        create_context=True,
        context_description="XLSX connector round trip (issue #1115)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.sections_stored == len(document.sections)
        assert outcome.locators_stored == len(document.locators)

        ctx = client.context(context_id_of(client, "sales-workbook"))
        for paragraph, section, value in ((0, "S", "S!A1"), (1, "S", "S!C1:I16"), (2, "C", "'C'")):
            citation = ctx.cite_passage(document.source, paragraph)
            assert citation.section == section
            assert citation.locator == Locator(kind="sheet", value=value)
    finally:
        leftover = try_context_id_of(client, "sales-workbook")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_s3_connector_syncs_a_file_bucket_of_pdf_html_docx_pptx_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """The S3 connector's own acceptance bar (issue #351), against the real
    server, using a `file://` bucket in place of a real S3 endpoint — the
    same substitution issue #351 itself specifies ("minio/localstack を使
    わず file:// バケットでテスト"): PDF/HTML/DOCX/PPTX objects (the latter
    added for #352, whose entry `_CONTENT_TYPE_SUFFIXES` also gained
    alongside its extension, even though this object's own `.pptx`
    extension is what actually dispatches it here) are listed and
    dispatched by extension, each one's own citation locator survives sync,
    a second pass with nothing changed on disk re-fetches and re-ingests
    NEITHER checkpoint layer's own work (ADR 0007 §6.3), and deleting an
    object then syncing with `deletion_policy="retract"` withdraws exactly
    that source — the default `report` policy never would have (#217's
    explicit "default で破壊的同期を行わない")."""
    pytest.importorskip("pypdf")
    pytest.importorskip("docx")
    pytest.importorskip("pptx")
    from taguru_langchain.ingest_connectors import (
        DocxConnector,
        HtmlConnector,
        PdfConnector,
        PptxConnector,
    )

    from .._docx import docx_bytes, heading, table
    from .._pdfs import text_pdf
    from .._pptx import add_body, add_title_slide, blank_presentation, save_bytes

    bucket = tmp_path / "bucket"
    bucket.mkdir()
    pdf_bytes = text_pdf(["Ceramics Workshop\n\nThe workshop preserves raku firing techniques."])
    html_bytes = (
        b"<html><head><title>Ceramics</title></head><body><main>"
        b'<h1 id="top">Ceramics</h1><p>A page about ceramics.</p>'
        b"</main></body></html>"
    )
    docx_bytes_ = docx_bytes(heading("Catalog", 1) + table([["Item", "Price"], ["Bowl", "3000"]]))
    pptx_presentation = blank_presentation()
    pptx_slide = add_title_slide(pptx_presentation, "Kiln Schedule")
    add_body(pptx_slide, ["Fire the raku kiln at 1000C."])
    (bucket / "report.pdf").write_bytes(pdf_bytes)
    (bucket / "page.html").write_bytes(html_bytes)
    (bucket / "catalog.docx").write_bytes(docx_bytes_)
    (bucket / "schedule.pptx").write_bytes(save_bytes(pptx_presentation))

    # Independently parsed from the SAME bytes, purely to learn the
    # locators/paragraph indices this run's own citations must match — the
    # actual documents synced below are produced inside S3Connector, not
    # these.
    pdf_document = PdfConnector().read(str(bucket / "report.pdf"))
    html_document = HtmlConnector().read(str(bucket / "page.html"))
    docx_document = DocxConnector().read(str(bucket / "catalog.docx"))
    pptx_document = PptxConnector().read(str(bucket / "schedule.pptx"))

    store, prefix = open_object_store(f"file://{bucket}")
    checkpoints = FilesystemCheckpointStore(tmp_path / "checkpoints")
    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="ceramics-s3",
        llm=llm,
        client=client,
        create_context=True,
        context_description="S3 connector round trip (issue #351)",
    )
    try:
        report = sync_object_storage(store, prefix, ingester=ingester, checkpoints=checkpoints)
        assert report.imported == 4
        assert report.failed == 0

        ctx = client.context(context_id_of(client, "ceramics-s3"))
        pdf_source = f"{store.base_uri}/report.pdf"
        html_source = f"{store.base_uri}/page.html"
        docx_source = f"{store.base_uri}/catalog.docx"
        pptx_source = f"{store.base_uri}/schedule.pptx"

        pdf_citation = ctx.cite_passage(pdf_source, pdf_document.locators[0].paragraph)
        assert pdf_citation.locator == pdf_document.locators[0].locator

        html_citation = ctx.cite_passage(html_source, html_document.locators[0].paragraph)
        assert html_citation.locator == html_document.locators[0].locator

        docx_citation = ctx.cite_passage(docx_source, docx_document.locators[0].paragraph)
        assert docx_citation.locator == docx_document.locators[0].locator

        pptx_citation = ctx.cite_passage(pptx_source, pptx_document.locators[0].paragraph)
        assert pptx_citation.locator == pptx_document.locators[0].locator

        # A second pass with nothing changed on disk: both checkpoint
        # layers hit, so nothing is re-fetched or re-ingested.
        second = sync_object_storage(store, prefix, ingester=ingester, checkpoints=checkpoints)
        assert second.unchanged == 4
        assert second.imported == 0

        (bucket / "catalog.docx").unlink()
        third = sync_object_storage(
            store, prefix, ingester=ingester, checkpoints=checkpoints, deletion_policy="retract"
        )
        assert third.deleted_detected == 1
        assert third.retracted == 1
        assert docx_source in ctx.lookup_passages([docx_source]).missing
    finally:
        leftover = try_context_id_of(client, "ceramics-s3")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_sync_references_end_to_end_with_events_sidecar(client: Taguru, tmp_path: Path) -> None:
    """`sync_references` (issue #353) — the non-S3 twin of
    `sync_object_storage` above — against the real server: a local file
    imports, a second pass over the same file is `unchanged` (no re-fetch,
    no re-import), and `events_out` writes the same per-source phase
    trail `report.events` carries, on disk, as it happens."""
    reference = tmp_path / "manual.md"
    reference.write_text("The kiln reaches 1000C during raku firing.", encoding="utf-8")
    checkpoints = FilesystemCheckpointStore(tmp_path / "checkpoints")
    events_path = tmp_path / "sync.jsonl"
    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})] * 4
    )
    ingester = TaguruIngester(
        context="ceramics-references",
        llm=llm,
        client=client,
        create_context=True,
        context_description="sync_references round trip (issue #353)",
    )
    try:
        report = sync_references(
            [str(reference)],
            ingester=ingester,
            checkpoints=checkpoints,
            events_out=events_path,
        )
        assert report.imported == 1
        assert report.failed == 0
        assert report.events_path == str(events_path)

        on_disk_phases = [
            json.loads(line)["phase"]
            for line in events_path.read_text(encoding="utf-8").splitlines()
        ]
        assert on_disk_phases == ["discovered", "parsed", "extracted", "imported"]

        ctx = client.context(context_id_of(client, "ceramics-references"))
        assert str(reference) in ctx.lookup_passages([str(reference)]).passages

        second = sync_references([str(reference)], ingester=ingester, checkpoints=checkpoints)
        assert second.unchanged == 1
        assert second.imported == 0
    finally:
        leftover = try_context_id_of(client, "ceramics-references")

        if leftover is not None:
            client.contexts.delete(leftover)


def test_pptx_connector_document_round_trips_slide_and_notes_locators_to_citations(
    client: Taguru, tmp_path: Path
) -> None:
    """The PPTX connector's own acceptance bar (issue #352), against the
    real server: a slide's own body paragraphs (including a table) carry a
    `slide` locator, its speaker notes carry a distinct `speaker_notes`
    locator (ADR 0007 §7.3 — never the same locator a body paragraph on
    that slide gets), and its title becomes the section breadcrumb — all
    three surviving storage and the `/citations` response round trip
    unchanged, the same bar #348's PDF-page-locator test and #350's
    DOCX-table-locator test above clear for their own formats."""
    pytest.importorskip("pptx")
    from taguru_langchain.ingest_connectors import PptxConnector

    from .._pptx import add_body, add_notes, add_title_slide, blank_presentation, save_bytes

    presentation = blank_presentation()
    slide = add_title_slide(presentation, "Glassblowing Studio")
    add_body(slide, ["The studio preserves traditional glassblowing."])
    add_notes(slide, ["Mention the kiln temperature on stage."])
    path = tmp_path / "glassblowing.pptx"
    path.write_bytes(save_bytes(presentation))

    document = PptxConnector().read(str(path))
    assert document.diagnostics == ()
    assert [(s.paragraph, s.section) for s in document.sections] == [(0, "Glassblowing Studio")]
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="slide", value="1")),
        (1, Locator(kind="slide", value="1")),
        (2, Locator(kind="speaker_notes", value="1")),
    ]

    llm = FakeListChatModel(
        responses=[json.dumps({"associations": [], "aliases": [], "questions": []})]
    )
    ingester = TaguruIngester(
        context="glassblowing-studio",
        llm=llm,
        client=client,
        create_context=True,
        context_description="PPTX connector round trip (issue #352)",
    )
    try:
        outcome = ingest_connector_document(ingester, document)
        assert outcome.ok
        assert outcome.sections_stored == len(document.sections)
        assert outcome.locators_stored == len(document.locators)

        ctx = client.context(context_id_of(client, "glassblowing-studio"))
        body_citation = ctx.cite_passage(document.source, 1)
        assert body_citation.section == "Glassblowing Studio"
        assert body_citation.locator == Locator(kind="slide", value="1")

        notes_citation = ctx.cite_passage(document.source, 2)
        assert notes_citation.locator == Locator(kind="speaker_notes", value="1")
    finally:
        leftover = try_context_id_of(client, "glassblowing-studio")

        if leftover is not None:
            client.contexts.delete(leftover)
