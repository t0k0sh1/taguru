"""PptxConnector — the .pptx connector (ADR 0007 §5/§7/§8/§10, issue #352)."""

from __future__ import annotations

import io
import json
import re
import zipfile
from pathlib import Path

import pytest
from taguru import Locator

pytest.importorskip("pptx")

from taguru_langchain._extract import MAX_PASSAGE_BYTES, split_paragraphs  # noqa: E402
from taguru_langchain.ingest_connectors import PptxConnector  # noqa: E402
from taguru_langchain.ingest_connectors import pptx as pptx_module  # noqa: E402
from taguru_langchain.ingest_connectors.document import (  # noqa: E402
    MAX_SECTION_BYTES,
    LocatorEntry,
)

from .. import _pptx  # noqa: E402
from .._xml_gate import rewritten, with_shadowed_core_properties  # noqa: E402


def _write(tmp_path: Path, name: str, data: bytes) -> Path:
    path = tmp_path / name
    path.write_bytes(data)
    return path


def test_title_and_body_paragraphs_carry_the_same_slide_locator(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(title="Slide Title", bodies=["Body one.", "Body two."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Slide Title\n\nBody one.\n\nBody two."
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [(0, "Slide Title")]
    # Unlike DocxConnector (whose one-locator-per-paragraph budget goes to
    # tables), every body paragraph on a slide — title included — carries
    # the SAME `slide` locator (ADR 0007 §7.2's budget spent on
    # distinguishing body from speaker notes instead).
    assert [entry.locator for entry in document.locators] == [
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="1"),
    ]


def test_table_becomes_one_paragraph_with_a_slide_locator(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(bodies=["Intro"], table=[["A1", "B1"], ["A2", "B2"]])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Intro\n\n| A1 | B1 |\n| A2 | B2 |"
    assert [entry.locator for entry in document.locators] == [
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="1"),
    ]


def test_speaker_notes_get_their_own_locator_after_the_slide_body(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."], notes=["Notes one.", "Notes two."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Body.\n\nNotes one.\n\nNotes two."
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="slide", value="1")),
        (1, Locator(kind="speaker_notes", value="1")),
        (2, Locator(kind="speaker_notes", value="1")),
    ]


def test_multiple_slides_are_numbered_in_document_order(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    slide1 = _pptx.add_title_slide(presentation, None)
    _pptx.add_body(slide1, ["Slide one body."])
    slide2 = _pptx.add_title_slide(presentation, None)
    _pptx.add_body(slide2, ["Slide two body."])
    _pptx.add_notes(slide2, ["Slide two notes."])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert [entry.locator for entry in document.locators] == [
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="2"),
        Locator(kind="speaker_notes", value="2"),
    ]


def test_group_shape_is_walked_recursively(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, None)
    _pptx.add_group(slide, ["Grouped one.", "Grouped two."])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Grouped one.\n\nGrouped two."
    assert [entry.locator for entry in document.locators] == [
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="1"),
    ]


def test_empty_title_placeholder_creates_no_section(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(title="", bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.sections == ()
    assert document.text == "Body."


def test_oversized_title_keeps_the_paragraph_but_creates_no_section(tmp_path: Path) -> None:
    huge_title = "x" * (MAX_SECTION_BYTES + 1)
    raw = _pptx.pptx_bytes(title=huge_title, bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.sections == ()
    assert document.text == f"{huge_title}\n\nBody."


def test_built_text_resplits_into_exactly_the_paragraphs_the_locators_and_sections_index(
    tmp_path: Path,
) -> None:
    """The invariant this connector's correctness rests on, mirroring
    ``test_docx_connector.py``'s/``test_pdf_connector.py``'s own:
    re-running the server's own paragraph splitter over ``text`` must
    yield exactly as many paragraphs as there are, with locator/section
    indices still pointing at the right one."""
    presentation = _pptx.blank_presentation()
    slide1 = _pptx.add_title_slide(presentation, "First Slide")
    _pptx.add_body(slide1, ["Body one.\nsecond line.", "Body two."])
    _pptx.add_table(slide1, [["A1", "B1"], ["A2", "B2"]])
    _pptx.add_notes(slide1, ["Notes."])
    # A chart paragraph spans several lines and must stay one paragraph.
    _pptx.add_category_chart(slide1, ["a", "b"], [("s", (1, 2))], title="Chart")
    slide2 = _pptx.add_title_slide(presentation, "Second Slide")
    _pptx.add_body(slide2, ["More body."])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert "Chart\n| | s |\n| a | 1 |\n| b | 2 |" in document.text
    resplit = split_paragraphs(document.text)
    assert "\n\n".join(resplit) == document.text
    for entry in document.locators:
        assert 0 <= entry.paragraph < len(resplit)
    for entry in document.sections:
        assert 0 <= entry.paragraph < len(resplit)


def test_real_content_placeholder_round_trips(tmp_path: Path) -> None:
    """Proves this connector reads an ordinary ``Title and Content``
    layout's real placeholders, not only the plain textboxes every other
    fixture in this module uses."""
    presentation = _pptx.blank_presentation()
    _pptx.add_title_and_content_slide(presentation, title="Real Title", body="Real body text.")
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Real Title\n\nReal body text."
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [(0, "Real Title")]


@pytest.mark.parametrize(
    ("build", "expected_kind"),
    [
        (lambda raw: _pptx.with_smartart(raw), "SmartArt diagram"),
        (lambda raw: _pptx.with_ole_object(raw), "embedded object"),
    ],
)
def test_unreachable_shape_content_is_named_partial_extraction(
    tmp_path: Path, build: object, expected_kind: str
) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."])
    raw = build(raw)  # type: ignore[operator]
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert [d.code for d in document.diagnostics] == ["partial_extraction"]
    assert expected_kind in document.diagnostics[0].message


def test_chart_becomes_one_table_paragraph_with_the_slide_locator(tmp_path: Path) -> None:
    """ADR 0059: a chart is read from its own chart part — title, axis
    title, then `"| | |"` rows — and carries the slide's locator like every
    other body paragraph on the slide."""
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, "業績")
    _pptx.add_category_chart(
        slide,
        ["2024", "2025"],
        [("売上", (1, 2)), ("利益", (3, 4.5))],
        title="年度別売上",
        value_axis_title="百万円",
    )
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == (
        "業績\n\n年度別売上\n百万円\n| | 売上 | 利益 |\n| 2024 | 1 | 3 |\n| 2025 | 2 | 4.5 |"
    )
    assert [entry.locator for entry in document.locators] == [
        Locator(kind="slide", value="1"),
        Locator(kind="slide", value="1"),
    ]


def test_chart_inside_a_group_is_read(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, None)
    group = slide.shapes.add_group_shape()
    _pptx.add_category_chart(group, ["a"], [("s", (1,))])  # type: ignore[arg-type]
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))

    assert PptxConnector().read(str(path)).text == "| | s |\n| a | 1 |"


def test_chart_only_deck_is_no_longer_ocr_required(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    # A paragraph's leading space is stripped like any other paragraph's.
    assert document.text == "| | Series 1 |\n| a | 1 |\n| b | 2 |"
    assert document.diagnostics == ()


@pytest.mark.parametrize(
    "value",
    [b"4<?keep x?>2", b"4<![CDATA[2]]>"],
    ids=["a processing instruction", "a CDATA section"],
)
def test_a_chart_value_split_by_markup_reads_whole(tmp_path: Path, value: bytes) -> None:
    # Issue #1152: ElementTree drops the processing instruction and joins
    # the CDATA section to the text around it. The TypeScript twin has the
    # same cases.
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    raw = _pptx.save_bytes(presentation)
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        name = next(part for part in archive.namelist() if part.startswith("ppt/charts/"))
        xml = archive.read(name)
    assert b"<c:v>1</c:v>" in xml
    changed = xml.replace(b"<c:v>1</c:v>", b"<c:v>" + value + b"</c:v>")
    path = _write(tmp_path, "deck.pptx", _pptx.replace_part(raw, name, changed))
    document = PptxConnector().read(str(path))

    assert document.text == "| | Series 1 |\n| a | 42 |\n| b | 2 |"
    assert document.diagnostics == ()


def test_extract_charts_false_names_the_chart_as_before(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."], chart=True)
    path = _write(tmp_path, "deck.pptx", raw)

    default_document = PptxConnector().read(str(path))
    document = PptxConnector(extract_charts=False).read(str(path))

    assert document.text == "Body."
    assert [d.code for d in document.diagnostics] == ["partial_extraction"]
    assert document.diagnostics[0].message == (
        "chart content is present but not extracted by this connector"
    )
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


def test_chart_rows_past_the_cap_are_dropped_and_named(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, None)
    _pptx.add_category_chart(slide, ["a", "b", "c"], [("s", (1, 2, 3))])
    _pptx.add_category_chart(slide, ["x"], [("t", (9,))])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))

    default_document = PptxConnector().read(str(path))
    document = PptxConnector(max_chart_rows=2).read(str(path))

    assert document.text == "| | s |\n| a | 1 |\n| b | 2 |\n\n| | t |\n| x | 9 |"
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", "chart 1 on slide 1 truncated to 2 of 3 rows")
    ]
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


@pytest.mark.parametrize(
    "replacement",
    [
        None,  # the part is gone: the relationship dangles
        b'<?xml version="1.0"?><x/>',  # well-formed, but not a chart part
    ],
)
def test_an_unreadable_chart_is_named_and_the_rest_is_kept(
    tmp_path: Path, replacement: bytes | None
) -> None:
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, None)
    _pptx.add_body(slide, ["Body."])
    _pptx.add_chart(slide)
    _pptx.add_chart(slide)
    raw = _pptx.replace_part(_pptx.save_bytes(presentation), "ppt/charts/chart2.xml", replacement)
    path = _write(tmp_path, "deck.pptx", _pptx.with_smartart(raw))
    document = PptxConnector().read(str(path))

    assert document.text == "Body.\n\n| | Series 1 |\n| a | 1 |\n| b | 2 |"
    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "partial_extraction",
            "SmartArt diagram content is present but not extracted by this connector; "
            "chart 2 on slide 1 could not be read",
        )
    ]


def test_a_chart_with_no_readable_data_is_named(tmp_path: Path) -> None:
    """With chart extraction on, the marker scan does not name a chart the
    walk reached, so a chart that yields no text is named by the chart
    path itself."""
    empty_chart = (
        b'<?xml version="1.0"?>'
        b'<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"/>'
    )
    raw = _pptx.replace_part(
        _pptx.pptx_bytes(bodies=["Body."], chart=True), "ppt/charts/chart1.xml", empty_chart
    )
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.text == "Body."
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", "chart 1 on slide 1 has no readable data")
    ]


def test_a_chart_whose_relationship_is_not_a_chart_relationship_could_not_be_read(
    tmp_path: Path,
) -> None:
    """python-pptx follows the rId whatever its type; the connector checks
    the type, as the TypeScript twin does, so both read the same text."""
    raw = _pptx.pptx_bytes(bodies=["Body."], chart=True)
    rels_name = "ppt/slides/_rels/slide1.xml.rels"
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        rels = archive.read(rels_name)
    chart_type = b"http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart"
    image_type = b"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image"
    assert chart_type in rels
    raw = _pptx.replace_part(raw, rels_name, rels.replace(chart_type, image_type))
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.text == "Body."
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", "chart 1 on slide 1 could not be read")
    ]


def test_a_chart_reference_with_no_r_id_could_not_be_read(tmp_path: Path) -> None:
    """python-pptx raises its own InvalidXmlError for a `c:chart` with no
    `r:id`; that fails this chart only, not the deck (ADR 0059 §2.7)."""
    raw = _pptx.pptx_bytes(bodies=["Body."], chart=True)
    slide_name = "ppt/slides/slide1.xml"
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        slide = archive.read(slide_name)
    patched = re.sub(rb'(<c:chart\b[^>]*?) r:id="[^"]*"', rb"\1", slide)
    assert patched != slide
    path = _write(tmp_path, "deck.pptx", _pptx.replace_part(raw, slide_name, patched))
    document = PptxConnector().read(str(path))

    assert document.text == "Body."
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", "chart 1 on slide 1 could not be read")
    ]


def test_a_deck_of_only_unreadable_charts_names_them_in_ocr_required(tmp_path: Path) -> None:
    """With no paragraph left, the read fails `ocr_required`; the charts
    that could not be read are still named, in its message."""
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    raw = _pptx.replace_part(
        _pptx.save_bytes(presentation),
        "ppt/charts/chart1.xml",
        b'<?xml version="1.0"?><not-a-chart/>',
    )
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "ocr_required",
            "no extractable text (an image-only presentation, or a genuinely empty one); "
            "chart 1 on slide 1 could not be read",
        )
    ]


def test_a_chart_the_walk_never_reaches_is_still_named(tmp_path: Path) -> None:
    """A chart reference inside `mc:AlternateContent` below a frame's
    `a:graphicData` gets no paragraph; the marker scan names it because the
    slides hold more chart references than the walk reached (ADR 0059
    §2.8)."""
    raw = _pptx.pptx_bytes(bodies=["Body."], chart=True)
    path = _write(tmp_path, "deck.pptx", _pptx.with_alternate_content_chart(raw))
    document = PptxConnector().read(str(path))

    assert "Body." in document.text
    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "partial_extraction",
            "chart content is present but not extracted by this connector",
        )
    ]


def test_charts_over_the_passage_cap_are_left_out_largest_first(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """ADR 0059 §2.6: charts never push a deck that used to read into
    content_too_large; the largest are left out and named instead."""
    presentation = _pptx.blank_presentation()
    first = _pptx.add_title_slide(presentation, "One")
    _pptx.add_category_chart(first, ["a"], [("s", (1,))])
    second = _pptx.add_title_slide(presentation, "Two")
    _pptx.add_category_chart(second, ["a", "b", "c", "d"], [("big", (1, 2, 3, 4))])
    _pptx.add_body(second, ["Body."])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    full = PptxConnector().read(str(path))
    big = "| | big |\n| a | 1 |\n| b | 2 |\n| c | 3 |\n| d | 4 |"
    assert big in full.text
    monkeypatch.setattr(pptx_module, "MAX_PASSAGE_BYTES", len(full.text.encode()) - 1)

    document = PptxConnector().read(str(path))

    assert document.text == "One\n\n| | s |\n| a | 1 |\n\nTwo\n\nBody."
    assert [(e.paragraph, e.locator.value) for e in document.locators] == [
        (0, "1"),
        (1, "1"),
        (2, "2"),
        (3, "2"),
    ]
    assert [(e.paragraph, e.section) for e in document.sections] == [(0, "One"), (2, "Two")]
    cap = len(full.text.encode()) - 1
    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "partial_extraction",
            f"chart 1 on slide 2 left out: the deck's text is over the {cap}-byte passage cap",
        )
    ]
    paragraphs = split_paragraphs(document.text)
    assert [paragraphs[e.paragraph] for e in document.sections] == ["One", "Two"]


def test_a_deck_over_the_cap_without_its_charts_reports_its_full_size(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """When leaving every chart out still leaves the deck over the cap, the
    message gives the deck's text size before any chart was left out."""
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, "Deck")
    _pptx.add_category_chart(slide, ["a"], [("s", (1,))])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    full = PptxConnector().read(str(path))
    monkeypatch.setattr(pptx_module, "MAX_PASSAGE_BYTES", 2)

    document = PptxConnector().read(str(path))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "content_too_large",
            f"{len(full.text.encode())} bytes of extracted text exceeds the 2-byte passage cap",
        )
    ]


def test_a_deck_of_only_charts_over_the_cap_is_content_too_large(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    monkeypatch.setattr(pptx_module, "MAX_PASSAGE_BYTES", 4)

    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


@pytest.mark.parametrize("value", [2.5, True, "3"])
def test_max_chart_rows_must_be_an_int(value: object) -> None:
    with pytest.raises(TypeError):
        PptxConnector(max_chart_rows=value)  # type: ignore[arg-type]


def test_max_chart_rows_must_not_be_negative() -> None:
    with pytest.raises(ValueError):
        PptxConnector(max_chart_rows=-1)


def test_a_malformed_chart_part_makes_the_deck_corrupt(tmp_path: Path) -> None:
    """ADR 0059 §2.7: python-pptx parses every part when it opens the
    package, so a chart part that is not well-formed XML fails the deck."""
    raw = _pptx.replace_part(
        _pptx.pptx_bytes(bodies=["Body."], chart=True), "ppt/charts/chart1.xml", b"<not-xml"
    )
    path = _write(tmp_path, "deck.pptx", raw)

    assert [d.code for d in PptxConnector().read(str(path)).diagnostics] == ["corrupt"]


def test_parser_version_moved_when_walked_charts_began_to_count_by_reference() -> None:
    """1.1.0 read charts (ADR 0059 §2.9); 1.2.0 names unread content under
    another prefix (issue #1122); 1.3.0 counts a walked chart frame by the
    chart references it holds (issue #1124). A checkpoint recorded under
    any of them must not skip re-reading the deck."""
    assert PptxConnector().parser_version == "1.9.0"


def _namespace_deck() -> bytes:
    presentation = _pptx.blank_presentation()
    _pptx.set_core_title(presentation, "Deck")
    slide = _pptx.add_title_slide(presentation, "Title")
    _pptx.add_body(slide, ["body one", "body two"])
    _pptx.add_table(slide, [["h1", "h2"], ["x", ""]])
    _pptx.add_group(slide, ["g1", "g2"])
    _pptx.add_category_chart(
        slide, ["2024", "2025"], [("売上", [1, 2])], title="T", value_axis_title="円"
    )
    _pptx.add_notes(slide, ["note"])
    return _pptx.save_bytes(presentation)


def test_a_deck_with_other_namespace_prefixes_reads_the_same(tmp_path: Path) -> None:
    # Issue #1119: the TypeScript twin matches elements by namespace too,
    # and its test pins the same text.
    raw = _namespace_deck()
    usual = PptxConnector().read(str(_write(tmp_path, "usual.pptx", raw)))
    document = PptxConnector().read(
        str(_write(tmp_path, "rewritten.pptx", _pptx.with_rewritten_prefixes(raw)))
    )

    assert document.text == (
        "Title\n\nbody one\n\nbody two\n\n| h1 | h2 |\n| x | |\n\ng1\n\ng2\n\n"
        "T\n円\n| | 売上 |\n| 2024 | 1 |\n| 2025 | 2 |\n\nnote"
    )
    assert document.metadata.title == "Deck"
    assert document.diagnostics == ()
    assert document.text == usual.text
    assert document.sections == usual.sections
    assert document.locators == usual.locators


@pytest.mark.parametrize(
    ("before", "after", "error"),
    [
        (b"<a:t>Title</a:t>", b'<a:t xmlns:a="urn:x">Other</a:t><a:t>Title</a:t>', None),
        (b"<p:cSld>", b"<p:cSld><q:x/>", "Namespace prefix q on x is not defined"),
        (b"<p:cSld>", b'<p:cSld q:x="1">', "Namespace prefix q for x on cSld is not defined"),
    ],
    ids=["another namespace's prefix", "an unbound element prefix", "an unbound attribute prefix"],
)
def test_a_prefix_matches_by_its_namespace(
    tmp_path: Path, before: bytes, after: bytes, error: str | None
) -> None:
    # A prefix bound to another namespace never matches; an unbound one
    # makes the deck corrupt (lxml refuses the part). The TypeScript twin
    # has the same cases.
    raw = _pptx.pptx_bytes(title="Title")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read("ppt/slides/slide1.xml")
    assert before in xml
    path = _write(
        tmp_path,
        "deck.pptx",
        _pptx.replace_part(raw, "ppt/slides/slide1.xml", xml.replace(before, after, 1)),
    )
    document = PptxConnector().read(str(path))

    if error is None:
        assert document.text == "Title"
        assert document.diagnostics == ()
    else:
        assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]
        assert error in document.diagnostics[0].message


@pytest.mark.parametrize(
    ("written", "text"),
    [
        (b"&#26376;&#x6708;", "月月"),
        # Decoded once: the escaped `&` stays.
        (b"&amp;#26376; &#38;lt;", "&#26376; &lt;"),
        # A CDATA section holds no references, and joins the text after it.
        (b"<![CDATA[&nbsp;&#0;]]>&#26376;", "&nbsp;&#0;月"),
        (b"&nbsp;", None),
        (b"&#0;", None),
        (b"&#x110000;", None),
    ],
)
def test_a_title_written_with_character_references(
    tmp_path: Path, written: bytes, text: str | None
) -> None:
    # Issue #1152: numeric references are decoded and those XML forbids
    # make the deck corrupt (lxml refuses the part). The TypeScript twin has
    # the same cases.
    raw = _pptx.pptx_bytes(title="Title")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read("ppt/slides/slide1.xml")
    assert b">Title<" in xml
    path = _write(
        tmp_path,
        "deck.pptx",
        _pptx.replace_part(
            raw, "ppt/slides/slide1.xml", xml.replace(b">Title<", b">" + written + b"<")
        ),
    )
    document = PptxConnector().read(str(path))

    if text is not None:
        assert document.text == text
        assert document.diagnostics == ()
    else:
        assert document.text == ""
        assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize(
    "rels_name", ["ppt/_rels/presentation.xml.rels", "ppt/slides/_rels/slide1.xml.rels"]
)
def test_a_relationships_part_in_another_namespace_makes_the_deck_corrupt(
    tmp_path: Path, rels_name: str
) -> None:
    # python-pptx cannot load it; the TypeScript twin has the same cases.
    raw = _pptx.pptx_bytes(title="Title", notes=["Note."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read(rels_name)
    foreign = xml.replace(b"http://schemas.openxmlformats.org/package/2006/relationships", b"urn:x")
    assert foreign != xml
    path = _write(tmp_path, "deck.pptx", _pptx.replace_part(raw, rels_name, foreign))
    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


def _messages(tmp_path: Path, raw: bytes) -> list[str]:
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))
    return [f"{diagnostic.code}: {diagnostic.message}" for diagnostic in document.diagnostics]


def test_content_the_walk_cannot_reach_is_named_under_other_prefixes(tmp_path: Path) -> None:
    # Issue #1122: markers are found by namespace, so a deck written with
    # other prefixes names the same content. The TypeScript twin pins the
    # same message.
    raw = _pptx.with_alternate_content_chart(
        _pptx.with_ole_object(_pptx.with_smartart(_pptx.pptx_bytes(bodies=["Body."], chart=True)))
    )

    usual = _messages(tmp_path, raw)
    assert usual == [
        "partial_extraction: chart, SmartArt diagram, embedded object content is present "
        "but not extracted by this connector"
    ]
    assert _messages(tmp_path, _pptx.with_rewritten_prefixes(raw)) == usual


def test_only_the_slides_the_presentation_lists_are_checked(tmp_path: Path) -> None:
    # A slide part no `p:sldIdLst` entry reaches is never read, so the
    # embedded object on it is not named. The TypeScript twin has the same
    # case.
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(_pptx.with_ole_object(raw))) as archive:
        orphan = archive.read("ppt/slides/slide1.xml")
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    entries["ppt/slides/slide99.xml"] = orphan
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)

    assert _messages(tmp_path, buf.getvalue()) == []
    assert _messages(tmp_path, _pptx.with_ole_object(raw)) == [
        "partial_extraction: embedded object content is present but not extracted by this connector"
    ]


def test_a_chart_read_under_another_prefix_does_not_hide_one_never_reached(
    tmp_path: Path,
) -> None:
    # One walked chart is written `ch:chart`, the unwalked one (inside
    # `mc:AlternateContent` below another frame's `a:graphicData`)
    # `c:chart`: counted by namespace, the slide holds two references
    # against one walked chart.
    raw = _pptx.with_alternate_content_chart(_pptx.pptx_bytes(bodies=["Body."], chart=True))
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read("ppt/slides/slide1.xml")
    walked = b'<c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"'
    assert -1 < xml.index(walked) < xml.index(b"mc:AlternateContent")
    mixed = xml.replace(
        walked, b'<ch:chart xmlns:ch="http://schemas.openxmlformats.org/drawingml/2006/chart"', 1
    )

    assert _messages(tmp_path, _pptx.replace_part(raw, "ppt/slides/slide1.xml", mixed)) == [
        "partial_extraction: chart content is present but not extracted by this connector"
    ]


def test_a_walked_chart_frame_with_no_reference_does_not_hide_one_never_reached(
    tmp_path: Path,
) -> None:
    # Issue #1124: the walked frame keeps its chart URI but loses its
    # `c:chart`, so it cannot be read; the reference inside
    # `mc:AlternateContent` below another frame's `a:graphicData` is still
    # named, because a walked frame counts
    # by the chart references it holds, not as one chart. The TypeScript
    # twin pins the same messages.
    raw = _pptx.with_alternate_content_chart(_pptx.pptx_bytes(bodies=["Body."], chart=True))
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read("ppt/slides/slide1.xml")
    walked = re.search(rb"<c:chart\b[^>]*/>", xml)
    assert walked is not None and walked.start() < xml.index(b"mc:AlternateContent")
    stripped = xml[: walked.start()] + xml[walked.end() :]

    assert _messages(tmp_path, _pptx.replace_part(raw, "ppt/slides/slide1.xml", stripped)) == [
        "partial_extraction: chart content is present but not extracted by this connector; "
        "chart 1 on slide 1 could not be read"
    ]


def test_a_second_reference_inside_a_walked_chart_frame_is_still_named(
    tmp_path: Path,
) -> None:
    # Issue #1124 review: the walked frame keeps its own `c:chart`, read as
    # usual, and holds a second one inside `mc:AlternateContent`, which is
    # never read. A walked frame counts only the reference it reads, so the
    # second is named. The TypeScript twin pins the same messages.
    raw = _pptx.pptx_bytes(bodies=["Body."], chart=True)
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        xml = archive.read("ppt/slides/slide1.xml")
    walked = re.search(rb"<c:chart\b[^>]*/>", xml)
    assert walked is not None
    second = (
        b'<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">'
        b'<mc:Choice Requires="c14"><c:chart '
        b'xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" r:id="rId9003"/>'
        b"</mc:Choice><mc:Fallback/></mc:AlternateContent>"
    )
    patched = xml[: walked.end()] + second + xml[walked.end() :]
    path = _write(tmp_path, "deck.pptx", _pptx.replace_part(raw, "ppt/slides/slide1.xml", patched))
    document = PptxConnector().read(str(path))

    assert document.text == PptxConnector().read(str(_write(tmp_path, "plain.pptx", raw))).text
    assert [f"{d.code}: {d.message}" for d in document.diagnostics] == [
        "partial_extraction: chart content is present but not extracted by this connector"
    ]


def test_parts_off_the_usual_paths_are_found_through_relationships(tmp_path: Path) -> None:
    # Issue #1128: python-pptx finds the presentation and core properties
    # through the package's relationships, wherever they sit. The
    # TypeScript twin pins the same output.
    raw = _namespace_deck()
    usual = PptxConnector().read(str(_write(tmp_path, "usual.pptx", raw)))
    moved = PptxConnector().read(
        str(_write(tmp_path, "moved.pptx", _pptx.with_relocated_presentation(raw)))
    )

    assert moved.text == usual.text
    assert "body one" in moved.text
    assert moved.metadata.title == usual.metadata.title == "Deck"
    assert moved.sections == usual.sections
    assert moved.locators == usual.locators
    assert moved.diagnostics == usual.diagnostics == ()


def test_a_package_with_no_presentation_relationship_is_corrupt(tmp_path: Path) -> None:
    # Issue #1128: the presentation part at `ppt/presentation.xml` is not
    # read unless the package relates to it. The TypeScript twin has the
    # same case.
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        rels = archive.read("_rels/.rels")
    unrelated = rels.replace(b"relationships/officeDocument", b"relationships/other")
    assert unrelated != rels
    path = _write(tmp_path, "a.pptx", _pptx.replace_part(raw, "_rels/.rels", unrelated))

    assert [d.code for d in PptxConnector().read(str(path)).diagnostics] == ["corrupt"]


def test_a_relationship_to_a_missing_part_is_skipped(tmp_path: Path) -> None:
    # Issue #1128 review: python-pptx skips an internal relationship whose
    # target part is not in the package (a plugin "removes" one by pointing
    # it at `/ppt/NULL`), so a second, voided officeDocument or
    # core-properties relationship changes nothing. The TypeScript twin has
    # the same case.
    raw = _namespace_deck()
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        rels = archive.read("_rels/.rels")
    voided = rels.replace(
        b"</Relationships>",
        b'<Relationship Id="rId90" Type="http://schemas.openxmlformats.org/officeDocument/'
        b'2006/relationships/officeDocument" Target="/ppt/NULL"/>'
        b'<Relationship Id="rId91" Type="http://schemas.openxmlformats.org/package/2006/'
        b'relationships/metadata/core-properties" Target="/docProps/NULL"/>'
        b"</Relationships>",
    )
    assert voided != rels
    usual = PptxConnector().read(str(_write(tmp_path, "usual.pptx", raw)))
    document = PptxConnector().read(
        str(_write(tmp_path, "a.pptx", _pptx.replace_part(raw, "_rels/.rels", voided)))
    )

    assert document.text == usual.text
    assert document.metadata.title == "Deck"
    assert document.diagnostics == ()


def _with_external_package_relationship(raw: bytes, target: bytes) -> bytes:
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        rels = archive.read("_rels/.rels")
    marked = rels.replace(
        b'Target="' + target + b'"', b'Target="' + target + b'" TargetMode="External"'
    )
    assert marked != rels
    return _pptx.replace_part(raw, "_rels/.rels", marked)


def test_an_external_presentation_relationship_is_corrupt(tmp_path: Path) -> None:
    # Issue #1128 review: python-pptx keeps an external relationship but
    # cannot open its target as a part, so the deck is corrupt even though
    # the zip holds a part at that path. The TypeScript twin has the same
    # case.
    raw = _pptx.with_relocated_presentation(_namespace_deck())
    path = _write(tmp_path, "a.pptx", _with_external_package_relationship(raw, b"/deck/main.xml"))

    assert [d.code for d in PptxConnector().read(str(path)).diagnostics] == ["corrupt"]


def test_an_external_core_properties_relationship_gives_no_core_title(tmp_path: Path) -> None:
    # Issue #1128 review: python-pptx raises looking the external part up,
    # which reads as "no core title", so the first slide's title is used.
    # The TypeScript twin has the same case.
    raw = _with_external_package_relationship(_namespace_deck(), b"docProps/core.xml")
    document = PptxConnector().read(str(_write(tmp_path, "a.pptx", raw)))

    assert document.metadata.title == "Title"
    assert "body one" in document.text


_PRESENTATION_MAIN = (
    "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"
)


_NO_PRESENTATION_OVERRIDE = ('PartName="/ppt/presentation.xml"', 'PartName="/ppt/other.xml"')
_XML_DEFAULT = '<Default Extension="xml" ContentType="application/xml"/>'


def _read_with_content_types(tmp_path: Path, replacements: list[tuple[str, str]]):
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        types = archive.read("[Content_Types].xml").decode()
    for old, new in replacements:
        assert old in types
        types = types.replace(old, new, 1)
    raw = _pptx.replace_part(raw, "[Content_Types].xml", types.encode())
    return PptxConnector().read(str(_write(tmp_path, "a.pptx", raw)))


@pytest.mark.parametrize(
    "replacements",
    [
        pytest.param(
            [
                (
                    _PRESENTATION_MAIN,
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
                )
            ],
            id="a Word document's",
        ),
        pytest.param(
            [
                (
                    _PRESENTATION_MAIN,
                    "application/vnd.openxmlformats-officedocument.presentationml.template.main+xml",
                )
            ],
            id="a template's",
        ),
        pytest.param(
            [
                (
                    _PRESENTATION_MAIN,
                    "application/vnd.openxmlformats-officedocument.presentationml.slideshow.main+xml",
                )
            ],
            id="a slide show's",
        ),
        pytest.param([_NO_PRESENTATION_OVERRIDE, ('Extension="xml"', 'Extension="xmlx"')], id="no"),
        pytest.param(
            [("</Types>", '<Override ContentType="a/b"/></Types>')],
            id="an Override with no PartName beside the",
        ),
        pytest.param(
            [("</Types>", '<Override PartName="/x/y.xml"/></Types>')],
            id="an Override with no ContentType beside the",
        ),
        pytest.param(
            [("</Types>", '<Default ContentType="a/b"/></Types>')],
            id="a Default with no Extension beside the",
        ),
    ],
)
def test_a_presentation_part_of_another_content_type_is_corrupt(
    tmp_path: Path, replacements: list[tuple[str, str]]
) -> None:
    # Issue #1129: python-pptx opens only a part whose content type is a
    # presentation's or a macro-enabled one's. The TypeScript twin pins the
    # same cases.
    document = _read_with_content_types(tmp_path, replacements)

    assert [d.code for d in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize(
    "replacements",
    [
        pytest.param(
            [
                (
                    _PRESENTATION_MAIN,
                    "application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml",
                )
            ],
            id="a macro-enabled presentation reads",
        ),
        pytest.param(
            [('PartName="/ppt/presentation.xml"', 'PartName="/PPT/Presentation.XML"')],
            id="a part name in another case still matches its Override",
        ),
        pytest.param(
            [
                _NO_PRESENTATION_OVERRIDE,
                (_XML_DEFAULT, f'<Default Extension="xml" ContentType="{_PRESENTATION_MAIN}"/>'),
            ],
            id="the extension's Default types a part with no Override",
        ),
    ],
)
def test_a_presentation_part_of_a_presentation_content_type_reads(
    tmp_path: Path, replacements: list[tuple[str, str]]
) -> None:
    document = _read_with_content_types(tmp_path, replacements)

    assert document.text == "Body."
    assert document.diagnostics == ()


def _retype(
    raw: bytes, part_name: str, *, new_type: str = "application/xml", broken: bool = False
) -> bytes:
    """``raw`` with one part's Override retyped, as a tool that mislabels it
    would (issue #1140): by default to a type no part class claims.
    ``broken`` also makes the part itself not well-formed."""
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    pattern = r'(<Override\s+PartName="' + re.escape(part_name) + r'"\s+ContentType=)\s*"[^"]*"'
    types, count = re.subn(
        pattern, r'\1"' + new_type + '"', entries["[Content_Types].xml"].decode()
    )
    assert count == 1
    entries["[Content_Types].xml"] = types.encode()
    if broken:
        entries[part_name.lstrip("/")] = b"<"
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    return buf.getvalue()


def _part_type_deck() -> bytes:
    presentation = _pptx.blank_presentation()
    _pptx.set_core_title(presentation, "Deck")
    slide = _pptx.add_title_slide(presentation, "Title")
    _pptx.add_body(slide, ["body"])
    _pptx.add_notes(slide, ["note"])
    _pptx.add_body(_pptx.add_title_slide(presentation, "Two"), ["more"])
    return _pptx.save_bytes(presentation)


@pytest.mark.parametrize("part_name", ["/ppt/slides/slide1.xml", "/ppt/slides/slide2.xml"])
def test_a_slide_part_of_another_type_makes_the_deck_corrupt(
    tmp_path: Path, part_name: str
) -> None:
    # Issue #1140: python-pptx loads a part of another content type as a
    # plain part, with no slide, notes or core properties to give. The
    # TypeScript twin pins the same cases.
    raw = _retype(_part_type_deck(), part_name)

    assert [
        d.code for d in PptxConnector().read(str(_write(tmp_path, "a.pptx", raw))).diagnostics
    ] == ["corrupt"]


_SLIDE_TYPE = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml"


@pytest.mark.parametrize(
    ("part_name", "new_type", "codes"),
    [
        ("/ppt/notesSlides/notesSlide1.xml", _SLIDE_TYPE, ["corrupt"]),
        ("/docProps/core.xml", _SLIDE_TYPE, ["corrupt"]),
        ("/ppt/notesSlides/notesSlide1.xml", "application/xml", []),
        ("/docProps/core.xml", "application/xml", []),
    ],
)
def test_a_broken_part_is_corrupt_only_under_a_registered_type(
    tmp_path: Path, part_name: str, new_type: str, codes: list[str]
) -> None:
    # python-pptx parses a part of any type it registers as XML, so a broken
    # one is corrupt even under the wrong one of those types, and read past
    # under a type it does not register. The TypeScript twin pins the same.
    raw = _retype(_part_type_deck(), part_name, new_type=new_type, broken=True)
    document = PptxConnector().read(str(_write(tmp_path, "a.pptx", raw)))

    assert [d.code for d in document.diagnostics] == codes


def test_a_notes_part_of_another_type_gives_no_notes(tmp_path: Path) -> None:
    raw = _retype(_part_type_deck(), "/ppt/notesSlides/notesSlide1.xml")
    document = PptxConnector().read(str(_write(tmp_path, "a.pptx", raw)))

    assert document.text == "Title\n\nbody\n\nTwo\n\nmore"
    assert document.diagnostics == ()


def test_a_core_properties_part_of_another_type_gives_no_core_title(tmp_path: Path) -> None:
    raw = _retype(_part_type_deck(), "/docProps/core.xml")
    document = PptxConnector().read(str(_write(tmp_path, "a.pptx", raw)))

    assert document.metadata.title == "Title"
    assert document.text == "Title\n\nbody\n\nnote\n\nTwo\n\nmore"


@pytest.mark.parametrize("extract_speaker_notes", [True, False])
def test_a_notes_part_with_no_content_type_is_corrupt(
    tmp_path: Path, extract_speaker_notes: bool
) -> None:
    # python-pptx looks up every part's content type when it opens the
    # package, so the notes options make no difference.
    raw = _part_type_deck()
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        types = archive.read("[Content_Types].xml").decode()
    untyped = types.replace(
        'PartName="/ppt/notesSlides/notesSlide1.xml"', 'PartName="/ppt/notesSlides/other.xml"'
    ).replace(_XML_DEFAULT, "")
    assert 'Extension="xml"' not in untyped
    raw = _pptx.replace_part(raw, "[Content_Types].xml", untyped.encode())
    connector = PptxConnector(extract_speaker_notes=extract_speaker_notes)

    assert [d.code for d in connector.read(str(_write(tmp_path, "a.pptx", raw))).diagnostics] == [
        "corrupt"
    ]


_LAYOUT = "ppt/slideLayouts/slideLayout1.xml"


def _with_layout_changed(
    *,
    untyped: bool = False,
    broken: str | None = None,
    broken_rels: bool = False,
    dangling: bool = False,
) -> bytes:
    """The fixture deck with its first slide layout (a part python-pptx
    loads and this connector never reads) changed one way."""
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    if untyped:
        types = entries["[Content_Types].xml"].decode()
        types = re.sub(r'<Override PartName="/' + re.escape(_LAYOUT) + r'"[^>]*/>', "", types)
        entries["[Content_Types].xml"] = types.replace(_XML_DEFAULT, "").encode()
    if broken is not None:
        entries[broken] = b"<"
    if broken_rels:
        entries["ppt/slideLayouts/_rels/slideLayout1.xml.rels"] = b"<"
    if dangling:
        name = "ppt/slideLayouts/_rels/slideLayout1.xml.rels"
        entries[name] = entries[name].replace(
            b"</Relationships>",
            b'<Relationship Id="rId999" Type="http://schemas.openxmlformats.org/officeDocument/'
            b'2006/relationships/image" Target="../media/missing.png"/></Relationships>',
        )
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    return buf.getvalue()


@pytest.mark.parametrize(
    ("options", "codes"),
    [
        pytest.param({}, [], id="a well-formed, typed layout reads"),
        pytest.param({"untyped": True}, ["corrupt"], id="an untyped layout"),
        pytest.param({"broken": _LAYOUT}, ["corrupt"], id="a broken layout"),
        pytest.param(
            {"broken": "ppt/theme/theme1.xml"},
            [],
            id="a broken part of a type python-pptx never parses",
        ),
        pytest.param({"broken_rels": True}, ["corrupt"], id="a broken .rels of the layout"),
        pytest.param({"dangling": True}, [], id="a relationship to a missing part"),
    ],
)
def test_a_part_the_connector_never_reads_is_checked_as_python_pptx_loads_it(
    tmp_path: Path, options: dict[str, object], codes: list[str]
) -> None:
    # Issue #1141: python-pptx loads every part it can reach through
    # relationships when it opens the package, passing over a target it
    # does not hold. The TypeScript twin pins the same cases.
    document = PptxConnector().read(
        str(_write(tmp_path, "a.pptx", _with_layout_changed(**options)))
    )

    assert [d.code for d in document.diagnostics] == codes
    if not codes:
        assert document.text == "Body."


_REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
_MASTER_TYPE = "application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"


@pytest.mark.parametrize(
    "rel",
    [
        pytest.param(
            '<Relationship Id="rIdX" Target="../slideMasters/slideMaster1.xml"/>', id="no Type"
        ),
        pytest.param(
            f'<Relationship Type="{_REL}/slideMaster" Target="../slideMasters/slideMaster1.xml"/>',
            id="no Id",
        ),
        pytest.param(f'<Relationship Id="rIdX" Type="{_REL}/slideMaster"/>', id="no Target"),
        pytest.param(
            f'<Relationship Id="rId1" Type="{_REL}/slideMaster"'
            ' Target="../slideMasters/slideMaster2.xml"/>',
            id="an Id shared with another, whose target is broken",
        ),
    ],
)
def test_a_relationship_python_pptx_refuses_is_corrupt(tmp_path: Path, rel: str) -> None:
    # Issue #1141: python-pptx requires a relationship's Id, Type and
    # Target, and follows every Relationship element, even two that share
    # an Id. The TypeScript twin pins the same cases.
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    name = "ppt/slideLayouts/_rels/slideLayout1.xml.rels"
    entries[name] = re.sub(
        rb"(<Relationships[^>]*>)", lambda m: m.group(1) + rel.encode(), entries[name], count=1
    )
    entries["ppt/slideMasters/slideMaster2.xml"] = b"<"
    entries["[Content_Types].xml"] = entries["[Content_Types].xml"].replace(
        b"</Types>",
        f'<Override PartName="/ppt/slideMasters/slideMaster2.xml" ContentType="{_MASTER_TYPE}"/>'
        "</Types>".encode(),
    )
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    document = PptxConnector().read(str(_write(tmp_path, "a.pptx", buf.getvalue())))

    assert [d.code for d in document.diagnostics] == ["corrupt"]


def test_corrupt_pptx_variants_are_reported_as_corrupt(tmp_path: Path) -> None:
    for kind in ("not_zip", "missing_part", "malformed_xml"):
        path = _write(tmp_path, f"broken-{kind}.pptx", _pptx.corrupt_pptx(kind))
        document = PptxConnector().read(str(path))

        assert document.text == ""
        assert [d.code for d in document.diagnostics] == ["corrupt"], kind


def test_encrypted_pptx_is_reported_encrypted_without_being_opened(tmp_path: Path) -> None:
    path = _write(tmp_path, "enc.pptx", _pptx.encrypted_pptx())
    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["encrypted"]


def test_empty_presentation_is_reported_ocr_required(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes()
    path = _write(tmp_path, "empty.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["ocr_required"]


def test_unsupported_extension_is_reported_without_touching_the_filesystem(
    tmp_path: Path,
) -> None:
    path = _write(tmp_path, "deck.ppt", b"whatever")
    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["unsupported_format"]
    # The extension mismatch is affirmative evidence the file isn't a PPTX
    # — content_type stays unclaimed rather than asserting a MIME type this
    # connector has no basis for (the same posture DocxConnector's own
    # `read` already takes).
    assert document.metadata.content_type is None


def test_pptm_extension_is_also_unsupported(tmp_path: Path) -> None:
    path = _write(tmp_path, "deck.pptm", _pptx.pptx_bytes(bodies=["x"]))
    document = PptxConnector().read(str(path))

    assert [d.code for d in document.diagnostics] == ["unsupported_format"]
    assert document.metadata.content_type is None


def test_other_failure_codes_still_claim_the_pptx_mime_type(tmp_path: Path) -> None:
    """Unlike `unsupported_format`, every other failure below happens AFTER
    the `.pptx` extension already matched, so claiming the PPTX MIME type
    is a reasonable inference from a trusted extension, not asserted
    fact — kept unchanged by the `unsupported_format` case above."""
    document = PptxConnector().read(str(tmp_path / "missing.pptx"))

    assert [d.code for d in document.diagnostics] == ["unreadable"]
    assert document.metadata.content_type == (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation"
    )


def test_oversized_file_is_reported_without_parsing(tmp_path: Path) -> None:
    path = tmp_path / "big.pptx"
    with open(path, "wb") as handle:
        handle.seek(1024)
        handle.write(b"\0")
    document = PptxConnector(max_file_bytes=1023).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_oversized_extracted_text_is_reported_content_too_large(tmp_path: Path) -> None:
    huge_paragraph = "x" * (MAX_PASSAGE_BYTES + 1)
    raw = _pptx.pptx_bytes(bodies=[huge_paragraph])
    path = _write(tmp_path, "huge.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_zip_bomb_shaped_pptx_is_refused_before_parsing(tmp_path: Path) -> None:
    """`max_file_bytes` bounds only the COMPRESSED size of the zip a .pptx
    is; a small, high-ratio zip must still be refused via the separate
    `max_decompressed_bytes` cap before python-pptx ever decompresses it."""
    path = _write(tmp_path, "bomb.pptx", _pptx.zip_bomb_pptx())
    document = PptxConnector(max_decompressed_bytes=1024).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]
    assert "decompressed" in document.diagnostics[0].message


def test_normal_pptx_still_parses_under_the_decompressed_size_cap(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(title="Slide Title", bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Slide Title\n\nBody."


def test_a_pptx_with_forged_uncompressed_sizes_is_still_refused(tmp_path: Path) -> None:
    """A metadata-only cap (summing `ZipInfo.file_size`) is bypassable: the
    header can declare 50 bytes while the deflate stream expands to
    megabytes. The cap must measure the real, decompressed size."""
    raw = _pptx.forged_size_zip_bomb_pptx(payload_size=8 * 1024 * 1024)
    path = _write(tmp_path, "forged.pptx", raw)
    document = PptxConnector(max_decompressed_bytes=1024 * 1024).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]
    assert "decompressed" in document.diagnostics[0].message


def test_oversized_source_id_is_reported_without_reading_the_file() -> None:
    long_reference = ("x" * 1025) + ".pptx"
    document = PptxConnector().read(long_reference)

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["source_id_too_long"]


def test_missing_file_is_reported_unreadable(tmp_path: Path) -> None:
    document = PptxConnector().read(str(tmp_path / "missing.pptx"))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["unreadable"]


def test_supports_matches_only_pptx() -> None:
    connector = PptxConnector()
    assert connector.supports("a.pptx") is True
    assert connector.supports("a.PPTX") is True
    assert connector.supports("a.ppt") is False
    assert connector.supports("a.pptm") is False
    assert connector.supports("a.txt") is False


def test_parser_identity_is_stamped_into_the_fingerprint(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    connector = PptxConnector()
    document = connector.read(str(path))

    assert document.fingerprint_inputs.parser == connector.parser
    assert document.fingerprint_inputs.parser_version == connector.parser_version


def test_fingerprint_hashes_the_raw_bytes_and_the_effective_options(tmp_path: Path) -> None:
    import hashlib

    data = _pptx.pptx_bytes(bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", data)

    default_document = PptxConnector().read(str(path))
    assert (
        default_document.fingerprint_inputs.raw_content_sha256 == hashlib.sha256(data).hexdigest()
    )

    other_document = PptxConnector(extract_titles=False).read(str(path))
    assert (
        other_document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )
    # Changing an option never touches the raw-bytes hash — the two
    # fingerprint fields answer independent questions (ADR 0007 §5/§6.2).
    assert (
        other_document.fingerprint_inputs.raw_content_sha256
        == default_document.fingerprint_inputs.raw_content_sha256
    )


def test_extract_titles_false_keeps_paragraph_text_but_drops_sections(
    tmp_path: Path,
) -> None:
    raw = _pptx.pptx_bytes(title="Title.", bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)

    default_document = PptxConnector().read(str(path))
    document = PptxConnector(extract_titles=False).read(str(path))

    assert document.sections == ()
    assert document.text == default_document.text
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


def test_extract_speaker_notes_false_drops_notes_entirely(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."], notes=["Notes."])
    path = _write(tmp_path, "deck.pptx", raw)

    document = PptxConnector(extract_speaker_notes=False).read(str(path))

    assert document.text == "Body."
    assert document.locators == (
        LocatorEntry(paragraph=0, locator=Locator(kind="slide", value="1")),
    )


def test_extract_tables_false_drops_the_table_entirely(tmp_path: Path) -> None:
    """Unlike ``DocxConnector`` (whose ``extract_tables=False`` keeps a
    table's text but drops only its locator, since the text still needs
    *some* paragraph to live in), a PPTX table has no locator of its own to
    drop independently — dropping the locator would leave an ordinary body
    paragraph indistinguishable from one, so this connector drops the
    table's paragraph entirely instead (its own module docstring: "never
    folded into a neighboring shape's text")."""
    raw = _pptx.pptx_bytes(bodies=["Intro"], table=[["A1", "B1"]])
    path = _write(tmp_path, "deck.pptx", raw)

    default_document = PptxConnector().read(str(path))
    document = PptxConnector(extract_tables=False).read(str(path))

    assert "| A1 | B1 |" in default_document.text
    assert document.text == "Intro"
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


def test_metadata_title_prefers_core_properties_over_first_slide_title(
    tmp_path: Path,
) -> None:
    presentation = _pptx.blank_presentation()
    _pptx.set_core_title(presentation, "Explicit Title")
    slide = _pptx.add_title_slide(presentation, "Slide Title")
    _pptx.add_body(slide, ["Body."])
    path = _write(tmp_path, "deck.pptx", _pptx.save_bytes(presentation))
    document = PptxConnector().read(str(path))

    assert document.metadata.title == "Explicit Title"


def test_metadata_title_falls_back_to_first_slide_title(tmp_path: Path) -> None:
    raw = _pptx.pptx_bytes(title="Slide Title", bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.metadata.title == "Slide Title"


def test_metadata_content_type_is_the_ooxml_presentation_mime_type(
    tmp_path: Path,
) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."])
    path = _write(tmp_path, "deck.pptx", raw)
    document = PptxConnector().read(str(path))

    assert document.metadata.content_type == (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation"
    )


def test_missing_python_pptx_raises_a_clear_error_at_construction(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import taguru_langchain.ingest_connectors.pptx as pptx_module

    monkeypatch.setattr(pptx_module, "_Presentation", None)
    with pytest.raises(ImportError, match="python-pptx"):
        PptxConnector()


def _flow_slide() -> bytes:
    """The slide part of the shared flow fixture (ADR 0064): 申請 → 承認, and
    one connector glued to nothing."""
    repo = Path(__file__).resolve().parents[4]
    cases = json.loads((repo / "tests" / "fixtures" / "flow" / "cases.json").read_text("utf-8"))
    part = next(case["part"] for case in cases if case["name"] == "a_slide_part_reads_the_same")
    return part.encode("utf-8")


def test_a_slide_s_flow_follows_its_body_and_precedes_its_notes(tmp_path: Path) -> None:
    raw = _pptx.replace_part(
        _pptx.pptx_bytes(notes=["メモ"]), "ppt/slides/slide1.xml", _flow_slide()
    )
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))
    assert document.text == (
        "申請\n\n承認\n\n| Step | Next step |\n| --- | --- |\n| 申請 | 承認 |\n\nメモ"
    )
    assert [(entry.paragraph, entry.locator.kind) for entry in document.locators] == [
        (0, "slide"),
        (1, "slide"),
        (2, "slide"),
        (3, "speaker_notes"),
    ]
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", "1 of 2 line(s) on slide 1 not read as flow steps")
    ]


def test_flows_off_read_no_flow_and_count_no_lines(tmp_path: Path) -> None:
    raw = _pptx.replace_part(_pptx.pptx_bytes(), "ppt/slides/slide1.xml", _flow_slide())
    document = PptxConnector(extract_flows=False).read(str(_write(tmp_path, "deck.pptx", raw)))
    assert document.text == "申請\n\n承認"
    assert document.diagnostics == ()
    assert document.fingerprint_inputs.parse_options_digest != PptxConnector().parse_options_digest


def _nested_groups(groups: int) -> bytes:
    opened = "".join(
        f'<p:grpSp><p:nvGrpSpPr><p:cNvPr id="{1000 + level}" name="g"/><p:cNvGrpSpPr/><p:nvPr/>'
        "</p:nvGrpSpPr><p:grpSpPr/>"
        for level in range(groups)
    )
    shape = (
        '<p:sp><p:nvSpPr><p:cNvPr id="999" name="s"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>'
        "<p:txBody><a:bodyPr/><a:p><a:r><a:t>deep text</a:t></a:r></a:p></p:txBody></p:sp>"
    )
    return (opened + shape + "</p:grpSp>" * groups).encode()


@pytest.mark.parametrize(("groups", "reads"), [(248, True), (249, False)])
def test_a_slide_reads_256_elements_deep_and_is_corrupt_at_257(
    tmp_path: Path, groups: int, reads: bool
) -> None:
    raw = _pptx.pptx_bytes(bodies=["Body."])
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        slide = archive.read("ppt/slides/slide1.xml")
    deep = slide.replace(b"</p:spTree>", _nested_groups(groups) + b"</p:spTree>")
    path = _write(tmp_path, "deck.pptx", _pptx.replace_part(raw, "ppt/slides/slide1.xml", deep))
    document = PptxConnector().read(str(path))

    if reads:
        assert document.text.endswith("deep text")
        assert not document.diagnostics
    else:
        assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


def _hello_deck() -> bytes:
    presentation = _pptx.blank_presentation()
    _pptx.add_body(_pptx.add_title_slide(presentation, None), ["hello"])
    return _pptx.save_bytes(presentation)


@pytest.mark.parametrize(
    ("part", "rewrite", "message"),
    [
        # Issue #1171: lxml read these; the shared gate refuses them.
        (
            "ppt/presentation.xml",
            "shift_jis",
            'part ppt/presentation.xml declares encoding "Shift_JIS"',
        ),
        (
            "ppt/_rels/presentation.xml.rels",
            "utf8_name",
            'part ppt/_rels/presentation.xml.rels declares encoding "utf8"',
        ),
        # lxml already refused these, with its own message.
        ("ppt/slides/slide1.xml", "dtd_entity", None),
        ("[Content_Types].xml", "control_char", None),
        ("docProps/core.xml", "utf16_over_utf8", None),
        ("ppt/slides/slide1.xml", "invalid_utf8", None),
    ],
)
def test_every_part_python_pptx_parses_passes_the_shared_xml_gate(
    tmp_path: Path, part: str, rewrite: str, message: str | None
) -> None:
    raw = rewritten(_hello_deck(), part, rewrite)
    document = PptxConnector().read(str(_write(tmp_path, "gate.pptx", raw)))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["corrupt"]
    if message is not None:
        assert document.diagnostics[0].message == message


def test_a_bomless_utf16_slide_opening_with_its_declaration_reads(tmp_path: Path) -> None:
    raw = rewritten(_hello_deck(), "ppt/slides/slide1.xml", "utf16_without_bom")
    document = PptxConnector().read(str(_write(tmp_path, "gate.pptx", raw)))

    assert document.text == "hello"
    assert document.diagnostics == ()


def test_a_part_loaded_under_an_id_a_later_relationship_reuses_passes_the_gate(
    tmp_path: Path,
) -> None:
    raw = with_shadowed_core_properties(_hello_deck(), "utf8_name")
    document = PptxConnector().read(str(_write(tmp_path, "gate.pptx", raw)))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("corrupt", 'part docProps/shadowed.xml declares encoding "utf8"')
    ]


def test_a_chart_part_python_pptx_loads_as_a_plain_part_passes_the_gate(
    tmp_path: Path,
) -> None:
    # python-pptx loads a chart under an unregistered type as a plain part,
    # which `check_loaded_parts` skips, yet its bytes are parsed as a chart.
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    raw = rewritten(
        _retype(_pptx.save_bytes(presentation), "/ppt/charts/chart1.xml"),
        "ppt/charts/chart1.xml",
        "utf8_name",
    )
    document = PptxConnector().read(str(_write(tmp_path, "gate.pptx", raw)))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("corrupt", 'part ppt/charts/chart1.xml declares encoding "utf8"')
    ]


def test_a_chart_part_loaded_as_a_plain_part_still_reads(tmp_path: Path) -> None:
    presentation = _pptx.blank_presentation()
    _pptx.add_chart(_pptx.add_title_slide(presentation, None))
    raw = _retype(_pptx.save_bytes(presentation), "/ppt/charts/chart1.xml")
    document = PptxConnector().read(str(_write(tmp_path, "plain.pptx", raw)))

    assert document.text == "| | Series 1 |\n| a | 1 |\n| b | 2 |"
    assert document.diagnostics == ()


@pytest.mark.parametrize(
    "body",
    [b"<", b"<a>" * 300 + b"</a>" * 300],
    ids=["not well-formed", "nested past the depth cap"],
)
def test_a_malformed_chart_part_loaded_as_a_plain_part_makes_the_deck_corrupt(
    tmp_path: Path, body: bytes
) -> None:
    # Issue #1178: python-pptx does not parse a chart under an unregistered
    # type, so this connector's own parse is the one that fails, and it
    # fails the deck as python-pptx's would (ADR 0059 §2.7). The TypeScript
    # twin pins the same two decks.
    presentation = _pptx.blank_presentation()
    slide = _pptx.add_title_slide(presentation, None)
    _pptx.add_body(slide, ["Body."])
    _pptx.add_chart(slide)
    raw = _pptx.replace_part(
        _retype(_pptx.save_bytes(presentation), "/ppt/charts/chart1.xml"),
        "ppt/charts/chart1.xml",
        body,
    )
    document = PptxConnector().read(str(_write(tmp_path, "malformed.pptx", raw)))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["corrupt"]
    assert document.diagnostics[0].message.startswith(
        "part ppt/charts/chart1.xml is not well-formed XML: "
    )


@pytest.mark.parametrize(
    ("shapes", "text"),
    [
        pytest.param(
            _pptx.alternate_content(
                _pptx.text_shape("Shown.", 9101), fallback=_pptx.text_shape("Not shown.", 9101)
            ),
            "Body.\n\nShown.",
            id="a choice and a fallback",
        ),
        pytest.param(
            _pptx.alternate_content(
                _pptx.text_shape("First.", 9101), _pptx.text_shape("Second.", 9101)
            ),
            "Body.\n\nFirst.",
            id="two choices",
        ),
        pytest.param(
            _pptx.alternate_content(fallback=_pptx.text_shape("Only a fallback.", 9101))
            + _pptx.alternate_content()
            + _pptx.text_shape("After.", 9102),
            "Body.\n\nOnly a fallback.\n\nAfter.",
            id="no choice",
        ),
        pytest.param(
            _pptx.alternate_content(
                '<p:contentPart xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/'
                'relationships" r:id="rId99"/>',
                fallback=_pptx.text_shape("A picture of the ink.", 9190),
            )
            + _pptx.text_shape("After.", 9191),
            "Body.\n\nAfter.",
            id="ink, as PowerPoint writes it",
        ),
        pytest.param(
            '<p:contentPart xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/'
            'relationships" r:id="rId99"/>' + _pptx.text_shape("After.", 9191),
            "Body.\n\nAfter.",
            id="ink right in the shape tree",
        ),
        pytest.param(
            _pptx.group_of(
                _pptx.text_shape("First in the group.", 9111)
                + _pptx.alternate_content(
                    _pptx.text_shape("Shown in the group.", 9112),
                    fallback=_pptx.text_shape("Not shown.", 9112),
                ),
                9110,
            ),
            "Body.\n\nFirst in the group.\n\nShown in the group.",
            id="inside a group",
        ),
        pytest.param(
            _pptx.alternate_content(
                _pptx.group_of(_pptx.alternate_content(_pptx.text_shape("Grouped.", 9121)), 9120),
                fallback=_pptx.group_of(_pptx.text_shape("Not shown.", 9121), 9120),
            ),
            "Body.\n\nGrouped.",
            id="around a group that holds another",
        ),
        pytest.param(
            _pptx.alternate_content(
                _pptx.alternate_content(
                    _pptx.text_shape("Inner choice.", 9131),
                    fallback=_pptx.text_shape("Inner fallback.", 9131),
                )
                + _pptx.text_shape("Beside it.", 9132),
                fallback=_pptx.text_shape("Outer fallback.", 9131),
            ),
            "Body.\n\nInner choice.\n\nBeside it.",
            id="one right inside another",
        ),
    ],
)
def test_a_shape_inside_alternate_content_is_read_from_the_shown_alternative(
    tmp_path: Path, shapes: str, text: str
) -> None:
    # Issue #1307: the TypeScript twin has the same cases.
    raw = _pptx.with_shapes(_pptx.pptx_bytes(bodies=["Body."]), shapes)
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.diagnostics == ()
    assert document.text == text
    assert {entry.locator for entry in document.locators} == {Locator(kind="slide", value="1")}


def test_a_title_inside_alternate_content_names_its_slide(tmp_path: Path) -> None:
    title = _pptx.text_shape("Wrapped title", 9150, placeholder='<p:ph type="title"/>')
    raw = _pptx.with_shapes(
        _pptx.pptx_bytes(bodies=["Body."]), _pptx.alternate_content(title, fallback=title)
    )
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.text == "Body.\n\nWrapped title"
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [
        (1, "Wrapped title")
    ]
    assert document.metadata.title == "Wrapped title"


@pytest.mark.parametrize(
    ("deck", "part"),
    [
        pytest.param({"table": [["a", "b"], ["c", "d"]]}, "ppt/slides/slide1.xml", id="a table"),
        pytest.param({"chart": True}, "ppt/slides/slide1.xml", id="a chart"),
    ],
)
def test_a_frame_inside_alternate_content_reads_as_it_does_outside(
    tmp_path: Path, deck: dict[str, object], part: str
) -> None:
    plain = _pptx.pptx_bytes(bodies=["Body."], **deck)  # type: ignore[arg-type]
    wrapped = _pptx.with_wrapped_in_alternate_content(
        plain,
        part,
        r"<p:graphicFrame>.*</p:graphicFrame>",
        fallback=_pptx.text_shape("A picture of it.", 9160),
    )
    expected = PptxConnector().read(str(_write(tmp_path, "plain.pptx", plain)))
    document = PptxConnector().read(str(_write(tmp_path, "wrapped.pptx", wrapped)))

    assert len(expected.text.split("\n\n")) == 2
    assert document.text == expected.text
    assert document.diagnostics == ()


def test_notes_inside_alternate_content_are_read(tmp_path: Path) -> None:
    plain = _pptx.pptx_bytes(bodies=["Body."], notes=["Say this.", "Then that."])
    wrapped = _pptx.with_wrapped_in_alternate_content(
        plain, "ppt/notesSlides/notesSlide1.xml", r"<p:sp>.*</p:sp>"
    )
    document = PptxConnector().read(str(_write(tmp_path, "wrapped.pptx", wrapped)))

    assert document.diagnostics == ()
    assert document.text == "Body.\n\nSay this.\n\nThen that."
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="slide", value="1")),
        (1, Locator(kind="speaker_notes", value="1")),
        (2, Locator(kind="speaker_notes", value="1")),
    ]


def test_alternate_content_outside_a_shape_tree_is_left_as_it_is(tmp_path: Path) -> None:
    paragraph = "<a:p><a:r><a:t>Unseen.</a:t></a:r></a:p>"
    shape = _pptx.text_shape("Shape.", 9170).replace(
        "</p:txBody>", _pptx.alternate_content(paragraph, fallback=paragraph) + "</p:txBody>"
    )
    raw = _pptx.with_shapes(_pptx.pptx_bytes(bodies=["Body."]), shape)
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.diagnostics == ()
    assert document.text == "Body.\n\nShape."


@pytest.mark.parametrize(
    ("around", "messages"),
    [
        pytest.param("{}", [], id="in the slide's shape tree"),
        pytest.param(
            '<p:extLst><p:ext uri="urn:example">{}</p:ext></p:extLst>',
            [
                "partial_extraction: SmartArt diagram content is present but not extracted by this "
                "connector"
            ],
            id="in a group the shape walk never enters",
        ),
    ],
)
def test_a_marker_is_left_out_only_in_an_alternative_the_walk_does_not_show(
    tmp_path: Path, around: str, messages: list[str]
) -> None:
    group = _pptx.group_of(_pptx.alternate_content("", fallback=_pptx.smartart_frame()), 9180)
    raw = _pptx.with_shapes(_pptx.pptx_bytes(bodies=["Body."]), around.format(group))
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.text == "Body."
    assert [f"{d.code}: {d.message}" for d in document.diagnostics] == messages


def test_a_marker_in_alternate_content_but_in_no_alternative_is_named(tmp_path: Path) -> None:
    outside = _pptx.alternate_content(_pptx.text_shape("Shown.", 9185)).replace(
        "</mc:AlternateContent>", _pptx.smartart_frame() + "</mc:AlternateContent>"
    )
    raw = _pptx.with_shapes(_pptx.pptx_bytes(bodies=["Body."]), outside)
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.text == "Body.\n\nShown."
    assert [f"{d.code}: {d.message}" for d in document.diagnostics] == [
        "partial_extraction: SmartArt diagram content is present but not extracted by this "
        "connector"
    ]


def test_many_alternate_contents_deep_and_wide_are_each_read_once(tmp_path: Path) -> None:
    deep = _pptx.text_shape("Deep.", 9300)
    for level in range(60):
        deep = _pptx.alternate_content(
            _pptx.group_of(deep, 9200 + level), fallback=_pptx.text_shape("Not shown.", 9300)
        )
    wide = "".join(
        _pptx.alternate_content(
            _pptx.alternate_content(_pptx.text_shape(f"Shape {number}.", 10_000 + number)),
            fallback=_pptx.text_shape("Not shown.", 10_000 + number),
        )
        for number in range(2_000)
    )
    not_shown = _pptx.alternate_content(
        _pptx.text_shape("Shown.", 9400),
        fallback=_pptx.group_of(
            "".join(
                _pptx.alternate_content(_pptx.text_shape("Not shown.", 9401)) for _ in range(2_000)
            ),
            9402,
        ),
    )
    raw = _pptx.with_shapes(_pptx.pptx_bytes(bodies=["Body."]), deep + wide + not_shown)
    document = PptxConnector().read(str(_write(tmp_path, "deck.pptx", raw)))

    assert document.diagnostics == ()
    assert document.text.split("\n\n") == [
        "Body.",
        "Deep.",
        *(f"Shape {number}." for number in range(2_000)),
        "Shown.",
    ]
