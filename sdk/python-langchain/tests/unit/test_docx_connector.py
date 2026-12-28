"""DocxConnector — the .docx connector (ADR 0007 §7/§8, issue #350)."""

from __future__ import annotations

import io
import re
import time
import zipfile
from pathlib import Path

import pytest
from taguru import Locator

pytest.importorskip("docx")

from taguru_langchain._extract import MAX_PASSAGE_BYTES, split_paragraphs  # noqa: E402
from taguru_langchain.ingest_connectors import DocxConnector  # noqa: E402

from .._docx import (  # noqa: E402
    alternate_content,
    anchor_link,
    cell_of,
    comment_reference_para,
    complex_field_link,
    content_control,
    corrupt_docx,
    docx_bytes,
    encrypted_docx,
    endnote_reference_para,
    external_link,
    footnote_reference_para,
    forged_size_zip_bomb_docx,
    heading,
    outline_heading,
    para,
    para_of,
    row_of,
    ruby,
    runs,
    table,
    table_from,
    table_of,
    table_with_nested_cell,
    table_with_nested_cells,
    textbox_para,
    tracked_deletion,
    with_relocated_parts,
    with_rewritten_prefixes,
    wrapped,
    zip_bomb_docx,
)
from .._xml_gate import (  # noqa: E402
    GATE_REWRITES,
    rewritten,
    with_member,
    with_shadowed_core_properties,
)


def _write(tmp_path: Path, name: str, data: bytes) -> Path:
    path = tmp_path / name
    path.write_bytes(data)
    return path


def test_headings_and_paragraphs_are_kept_and_sections_are_breadcrumbs(
    tmp_path: Path,
) -> None:
    body = (
        heading("Title Heading", 1)
        + para("Body para one.")
        + heading("Sub Heading", 2)
        + para("Body para two.")
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == ("Title Heading\n\nBody para one.\n\nSub Heading\n\nBody para two.")
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [
        (0, "Title Heading"),
        (2, "Title Heading > Sub Heading"),
    ]
    # An ordinary heading/body paragraph never carries a locator — only a
    # table does (§7.2's one-locator-per-paragraph budget is spent there).
    assert document.locators == ()


def test_outline_level_fallback_recognizes_a_non_heading_named_style(
    tmp_path: Path,
) -> None:
    body = outline_heading("Localized Heading", 2) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [
        (0, "Localized Heading")
    ]


def test_outline_level_9_is_body_text_not_a_heading(tmp_path: Path) -> None:
    """ECMA-376: ``w:outlineLvl`` value 9 explicitly means "no outline
    level". ``outline_heading(text, 10)`` emits ``w:val="9"`` (the helper
    is 1-based)."""
    body = outline_heading("Plain body paragraph", 10) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.sections == ()


def test_table_becomes_one_paragraph_with_a_table_locator(tmp_path: Path) -> None:
    body = para("Intro") + table([["A1", "B1"], ["A2", "B2"]]) + para("Outro")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Intro\n\n| A1 | B1 |\n| A2 | B2 |\n\nOutro"
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (1, Locator(kind="table", value="1"))
    ]


def test_empty_edge_cells_keep_their_columns_at_the_paragraph_edges(tmp_path: Path) -> None:
    """The paragraph's own edge strip used to eat an empty top-left cell's
    separator (`" | B1"` became `"| B1"`, one cell short). Closing each row
    with a pipe keeps every row's column count."""
    path = _write(tmp_path, "doc.docx", docx_bytes(table([["", "B1"], ["A2", ""]])))
    document = DocxConnector().read(str(path))

    assert document.text == "| | B1 |\n| A2 | |"


def test_nested_table_gets_its_own_paragraph_and_dotted_locator(tmp_path: Path) -> None:
    body = (
        para("Intro")
        + table_with_nested_cell(
            [["A1", "B1"], ["A2", "B2"]], at=(1, 0), nested_rows=[["N1", "N2"]]
        )
        + para("Outro")
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (1, Locator(kind="table", value="1")),
        (2, Locator(kind="table", value="1.1")),
    ]


def test_nested_tables_in_different_cells_of_the_same_parent_get_distinct_locators(
    tmp_path: Path,
) -> None:
    """Regression for a numbering bug: a nested table's ordinal must count
    across every cell of its parent table, not reset to 1 for each cell —
    otherwise two distinct nested tables can end up sharing one locator
    value, which would let a citation resolve to the wrong table."""
    body = para("Intro") + table_with_nested_cells(
        [["", "B1"], ["A2", ""]],
        nested={(0, 0): [["NA1"]], (1, 1): [["NB1"]]},
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    values = [entry.locator.value for entry in document.locators]
    assert len(values) == len(set(values)), f"duplicate locator values: {values}"
    assert values == ["1", "1.1", "1.2"]


def test_multiple_top_level_tables_are_numbered_in_document_order(tmp_path: Path) -> None:
    body = table([["A"]]) + para("Between") + table([["B"]])
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert [entry.locator.value for entry in document.locators] == ["1", "2"]


def test_built_text_resplits_into_exactly_the_paragraphs_the_locators_and_sections_index(
    tmp_path: Path,
) -> None:
    """The invariant this connector's correctness rests on, mirroring
    ``test_pdf_connector.py``'s own: re-running the server's own paragraph
    splitter over ``text`` must yield exactly as many paragraphs as there
    are, with locator/section indices still pointing at the right one."""
    body = (
        heading("Title", 1)
        + para("Body one.")
        + table([["A1", "B1"], ["A2", "B2"]])
        + para("Body two.\nsecond line.")
        + heading("Next", 2)
        + para("Body three.")
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    resplit = split_paragraphs(document.text)
    assert "\n\n".join(resplit) == document.text
    for entry in document.locators:
        assert 0 <= entry.paragraph < len(resplit)
    for entry in document.sections:
        assert 0 <= entry.paragraph < len(resplit)


def test_real_python_docx_writer_output_round_trips(tmp_path: Path) -> None:
    """Proves this connector reads real Word output, not only
    ``tests/_docx.py``'s own hand-rolled dialect: the fixture module never
    goes through ``python-docx``'s own writer (so it can place XML
    ``python-docx`` has no create-API for, like a footnote reference), but
    this one test builds a document the "normal" way."""
    from docx import Document

    writer = Document()
    writer.add_heading("Real Word Heading", level=1)
    writer.add_paragraph("Real Word body paragraph.")
    table_obj = writer.add_table(rows=1, cols=2)
    table_obj.cell(0, 0).text = "X1"
    table_obj.cell(0, 1).text = "Y1"
    path = tmp_path / "real.docx"
    writer.save(str(path))

    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert "Real Word Heading" in document.text
    assert "Real Word body paragraph." in document.text
    assert "| X1 | Y1 |" in document.text
    assert [(e.paragraph, e.section) for e in document.sections] == [(0, "Real Word Heading")]
    assert [e.locator for e in document.locators] == [Locator(kind="table", value="1")]


@pytest.mark.parametrize(
    ("builder", "expected_kind"),
    [
        (lambda: footnote_reference_para("See note."), "footnote"),
        (lambda: endnote_reference_para("See note."), "endnote"),
        (lambda: comment_reference_para("Commented."), "comment"),
        (lambda: textbox_para("Box text"), "text box"),
    ],
)
def test_unreachable_content_is_named_partial_extraction(
    tmp_path: Path, builder: object, expected_kind: str
) -> None:
    body = para("Intro") + builder()  # type: ignore[operator]
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert [d.code for d in document.diagnostics] == ["partial_extraction"]
    assert expected_kind in document.diagnostics[0].message


def _namespace_document() -> bytes:
    return docx_bytes(
        heading("Intro", 1)
        + para("hello")
        + outline_heading("Out", 2)
        + para("styled", style="Heading2")
        + table([["a", "b"], ["c", ""]])
        + table_with_nested_cell([["x", "y"]], at=(0, 1), nested_rows=[["n1", "n2"]]),
        title="Doc",
    )


def test_a_document_with_other_namespace_prefixes_reads_the_same(tmp_path: Path) -> None:
    # Issue #1119: the TypeScript twin matches elements and attributes by
    # namespace too, and its test pins the same text.
    usual = DocxConnector().read(str(_write(tmp_path, "usual.docx", _namespace_document())))
    document = DocxConnector().read(
        str(_write(tmp_path, "rewritten.docx", with_rewritten_prefixes(_namespace_document())))
    )

    assert document.text == (
        "Intro\n\nhello\n\nOut\n\nstyled\n\n| a | b |\n| c | |\n\n| x | |\n\n| n1 | n2 |"
    )
    assert document.metadata.title == "Doc"
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [
        (0, "Intro"),
        (2, "Intro > Out"),
        (3, "Intro > styled"),
    ]
    assert [(entry.paragraph, entry.locator.value) for entry in document.locators] == [
        (4, "1"),
        (5, "2"),
        (6, "2.1"),
    ]
    assert document.diagnostics == ()
    assert document.text == usual.text
    assert document.sections == usual.sections
    assert document.locators == usual.locators


def test_an_unbound_prefix_makes_the_document_corrupt(tmp_path: Path) -> None:
    # lxml refuses such a part; the TypeScript twin fails it the same way.
    with zipfile.ZipFile(io.BytesIO(docx_bytes(para("x")))) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    entries["word/document.xml"] = (
        b'<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>x</w:t>'
        b"</w:r></w:p></w:body></w:document>"
    )
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    raw = buf.getvalue()
    document = DocxConnector().read(str(_write(tmp_path, "unbound.docx", raw)))

    assert document.text == ""
    assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize(
    "changes",
    [
        [
            (
                b"http://schemas.openxmlformats.org/wordprocessingml/2006/main",
                b"http://purl.oclc.org/ooxml/wordprocessingml/main",
            )
        ],
        [(b"<w:body>", b""), (b"</w:body>", b"")],
        [(b"w:document", b"w:documentX")],
    ],
    ids=["an ISO Strict namespace", "no body", "another root"],
)
def test_a_document_part_without_a_body_is_corrupt_not_empty(
    tmp_path: Path, changes: list[tuple[bytes, bytes]]
) -> None:
    # python-docx finds no body to walk; the TypeScript twin has the same
    # cases.
    with zipfile.ZipFile(io.BytesIO(docx_bytes(para("hello")))) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    xml = entries["word/document.xml"]
    for before, after in changes:
        assert before in xml
        xml = xml.replace(before, after)
    entries["word/document.xml"] = xml
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", buf.getvalue())))

    assert document.text == ""
    assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


def test_content_the_walk_cannot_reach_is_named_under_other_prefixes(tmp_path: Path) -> None:
    # Issue #1122: markers are found by namespace, so a document written
    # with other prefixes names the same content. The TypeScript twin pins
    # the same message.
    raw = docx_bytes(
        footnote_reference_para("a")
        + endnote_reference_para("b")
        + comment_reference_para("c")
        + textbox_para("d")
    )
    usual = DocxConnector().read(str(_write(tmp_path, "usual.docx", raw)))
    rewritten = DocxConnector().read(
        str(_write(tmp_path, "rewritten.docx", with_rewritten_prefixes(raw)))
    )

    assert [diagnostic.message for diagnostic in usual.diagnostics] == [
        "footnote, endnote, comment, text box content is present "
        "but not extracted by this connector"
    ]
    assert [diagnostic.message for diagnostic in rewritten.diagnostics] == [
        diagnostic.message for diagnostic in usual.diagnostics
    ]


def test_parser_version_moved_when_unread_content_began_to_be_found_by_namespace() -> None:
    """1.1.0 changed the table row format; 1.2.0 names unread content under
    another prefix (issue #1122). A checkpoint recorded under either must
    not skip re-reading the file."""
    assert DocxConnector().parser_version == "1.6.0"


@pytest.mark.parametrize(
    ("body", "text"),
    [
        pytest.param(
            para_of(runs("Read ") + external_link("the handbook") + runs(" first.")),
            "Read the handbook first.",
            id="an external link between plain runs",
        ),
        pytest.param(
            para_of(runs("Jump to ") + anchor_link("chapter two") + runs(".")),
            "Jump to chapter two.",
            id="a link to a bookmark between plain runs",
        ),
        pytest.param(
            para_of(external_link("multi", "-run ", "link") + runs(" tail")),
            "multi-run link tail",
            id="a link of several runs",
        ),
        pytest.param(
            para_of(
                runs("a ") + external_link("one") + runs(" b ") + anchor_link("two") + runs(" c")
            ),
            "a one b two c",
            id="two links among plain runs",
        ),
        pytest.param(
            para("Before.") + para_of(external_link("Only a link")) + para("After."),
            "Before.\n\nOnly a link\n\nAfter.",
            id="a paragraph that is only a link",
        ),
        pytest.param(
            para_of(runs("See ") + complex_field_link("the field link") + runs(" too.")),
            "See the field link too.",
            id="a link written as a complex field",
        ),
    ],
)
def test_a_hyperlink_gives_its_visible_text_in_place(tmp_path: Path, body: str, text: str) -> None:
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == text


def test_a_link_in_a_table_cell_and_in_a_nested_tables_cell_is_part_of_the_cell(
    tmp_path: Path,
) -> None:
    nested = table_of([[para_of(anchor_link("inner link"))]])
    body = table_of(
        [
            [para_of(runs("Guide")), para_of(runs("see ") + external_link("the page"))],
            [para_of(runs("Nested")), nested + para_of("")],
        ]
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "| Guide | see the page |\n| Nested | |\n\n| inner link |"
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="table", value="1")),
        (1, Locator(kind="table", value="1.1")),
    ]


def test_a_heading_that_is_a_link_names_its_section_and_the_document(tmp_path: Path) -> None:
    body = para_of(external_link("Linked ", "Heading"), style="Heading1") + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Linked Heading\n\nBody."
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [
        (0, "Linked Heading")
    ]
    assert document.metadata.title == "Linked Heading"


def _relocation_deck() -> bytes:
    return docx_bytes(heading("H", 1) + para("hello") + footnote_reference_para("x"), title="T")


def test_parts_off_the_usual_paths_are_found_through_relationships(tmp_path: Path) -> None:
    # Issue #1125: python-docx finds the document, styles and core
    # properties through the package's relationships, wherever they sit.
    # The TypeScript twin pins the same output.
    raw = _relocation_deck()
    usual = DocxConnector().read(str(_write(tmp_path, "usual.docx", raw)))
    moved = DocxConnector().read(str(_write(tmp_path, "moved.docx", with_relocated_parts(raw))))

    assert moved.text == usual.text == "H\n\nhello\n\nx"
    assert moved.metadata.title == usual.metadata.title == "T"
    assert [s.section for s in moved.sections] == [s.section for s in usual.sections] == ["H"]
    assert [(d.code, d.message) for d in moved.diagnostics] == [
        ("partial_extraction", "footnote content is present but not extracted by this connector")
    ]


def test_a_package_with_no_document_relationship_is_corrupt(tmp_path: Path) -> None:
    # Issue #1125: the document part at `word/document.xml` is not read
    # unless the package relates to it. The TypeScript twin has the same
    # case.
    raw = _relocation_deck()
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    rels = entries["_rels/.rels"]
    entries["_rels/.rels"] = rels.replace(b"relationships/officeDocument", b"relationships/other")
    assert entries["_rels/.rels"] != rels
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    path = _write(tmp_path, "a.docx", buf.getvalue())

    assert [d.code for d in DocxConnector().read(str(path)).diagnostics] == ["corrupt"]


_WORD_MAIN = "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"
_NO_DOCUMENT_OVERRIDE = ('PartName="/word/document.xml"', 'PartName="/word/other.xml"')
_XML_DEFAULT = '<Default Extension="xml" ContentType="application/xml"/>'


def _with_content_types(raw: bytes, *replacements: tuple[str, str]) -> bytes:
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    types = entries["[Content_Types].xml"].decode()
    for old, new in replacements:
        assert old in types
        types = types.replace(old, new, 1)
    entries["[Content_Types].xml"] = types.encode()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    return buf.getvalue()


@pytest.mark.parametrize(
    "replacements",
    [
        pytest.param(
            [
                (
                    _WORD_MAIN,
                    "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
                )
            ],
            id="a presentation's",
        ),
        pytest.param(
            [(_WORD_MAIN, "application/vnd.ms-word.document.macroEnabled.main+xml")],
            id="a macro-enabled document's",
        ),
        pytest.param(
            [
                (
                    _WORD_MAIN,
                    "application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml",
                )
            ],
            id="a template's",
        ),
        pytest.param(
            [_NO_DOCUMENT_OVERRIDE, ('Extension="xml"', 'Extension="xmlx"')],
            id="no",
        ),
        pytest.param(
            [("</Types>", '<Override ContentType="a/b"/></Types>')],
            id="an Override with no PartName beside the",
        ),
        pytest.param(
            [("</Types>", '<Default ContentType="a/b"/></Types>')],
            id="a Default with no Extension beside the",
        ),
    ],
)
def test_a_document_part_of_another_content_type_is_corrupt(
    tmp_path: Path, replacements: list[tuple[str, str]]
) -> None:
    # Issue #1129: python-docx opens only a part whose content type is
    # WordprocessingML's document main type. The TypeScript twin pins the
    # same cases.
    raw = _with_content_types(docx_bytes(para("hello")), *replacements)

    assert [
        d.code for d in DocxConnector().read(str(_write(tmp_path, "a.docx", raw))).diagnostics
    ] == ["corrupt"]


@pytest.mark.parametrize(
    "replacements",
    [
        pytest.param(
            [('PartName="/word/document.xml"', 'PartName="/WORD/Document.XML"')],
            id="a part name in another case still matches its Override",
        ),
        pytest.param(
            [
                _NO_DOCUMENT_OVERRIDE,
                (_XML_DEFAULT, f'<Default Extension="xml" ContentType="{_WORD_MAIN}"/>'),
            ],
            id="the extension's Default types a part with no Override",
        ),
        pytest.param(
            [("</Types>", '<Override PartName="/x/y.xml"/></Types>')],
            id="another part's Override with no ContentType is let be",
        ),
    ],
)
def test_a_document_part_of_the_word_content_type_reads(
    tmp_path: Path, replacements: list[tuple[str, str]]
) -> None:
    raw = _with_content_types(docx_bytes(para("hello")), *replacements)
    document = DocxConnector().read(str(_write(tmp_path, "a.docx", raw)))

    assert document.text == "hello"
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
    return docx_bytes(heading("H", 1) + outline_heading("O", 2) + para("hello"), title="T")


def test_a_styles_part_of_another_type_leaves_only_outline_headings(tmp_path: Path) -> None:
    # Issue #1140: python-docx loads a styles part of another content type
    # as a plain part, so no paragraph gets a style name; a paragraph's own
    # outline level still makes it a heading. The TypeScript twin pins the
    # same output.
    raw = _retype(_part_type_deck(), "/word/styles.xml")
    document = DocxConnector().read(str(_write(tmp_path, "a.docx", raw)))

    assert document.text == "H\n\nO\n\nhello"
    assert [s.section for s in document.sections] == ["O"]
    assert document.metadata.title == "T"


def test_a_core_properties_part_of_another_type_gives_no_core_title(tmp_path: Path) -> None:
    raw = _retype(_part_type_deck(), "/docProps/core.xml")
    document = DocxConnector().read(str(_write(tmp_path, "a.docx", raw)))

    assert document.metadata.title == "H"
    assert [s.section for s in document.sections] == ["H", "H > O"]


@pytest.mark.parametrize(
    ("new_type", "codes"),
    [
        ("application/vnd.openxmlformats-package.core-properties+xml", ["corrupt"]),
        ("application/xml", []),
    ],
)
def test_a_broken_styles_part_is_corrupt_only_under_a_registered_type(
    tmp_path: Path, new_type: str, codes: list[str]
) -> None:
    # python-docx parses a part of any type it registers as XML, so a broken
    # one is corrupt even under the wrong one of those types, and read past
    # under a type it does not register. The TypeScript twin pins the same.
    raw = _retype(_part_type_deck(), "/word/styles.xml", new_type=new_type, broken=True)
    document = DocxConnector().read(str(_write(tmp_path, "a.docx", raw)))

    assert [d.code for d in document.diagnostics] == codes


def test_a_styles_part_with_no_content_type_is_corrupt(tmp_path: Path) -> None:
    raw = _with_content_types(
        _part_type_deck(),
        ('PartName="/word/styles.xml"', 'PartName="/word/other.xml"'),
        (_XML_DEFAULT, ""),
    )

    assert [
        d.code for d in DocxConnector().read(str(_write(tmp_path, "a.docx", raw))).diagnostics
    ] == ["corrupt"]


_HEADER_TYPE = "application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"
_HEADER_XML = (
    '<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
    "<w:p><w:r><w:t>h</w:t></w:r></w:p></w:hdr>"
)


def _with_header(
    *,
    rel_type: str = "header",
    content_type: str | None = _HEADER_TYPE,
    xml: str | None = _HEADER_XML,
    rels: str | None = None,
    xml_default: bool = True,
) -> bytes:
    with zipfile.ZipFile(io.BytesIO(docx_bytes(para("hello")))) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    entries["word/_rels/document.xml.rels"] = (
        entries["word/_rels/document.xml.rels"]
        .decode()
        .replace(
            "</Relationships>",
            '<Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/'
            f'2006/relationships/{rel_type}" Target="header1.xml"/></Relationships>',
        )
        .encode()
    )
    types = entries["[Content_Types].xml"].decode()
    if content_type is not None:
        types = types.replace(
            "</Types>",
            f'<Override PartName="/word/header1.xml" ContentType="{content_type}"/></Types>',
        )
    if not xml_default:
        types = types.replace(_XML_DEFAULT, "")
    entries["[Content_Types].xml"] = types.encode()
    if xml is not None:
        entries["word/header1.xml"] = xml.encode()
    if rels is not None:
        entries["word/_rels/header1.xml.rels"] = rels.encode()
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    return buf.getvalue()


@pytest.mark.parametrize(
    ("options", "codes"),
    [
        pytest.param({}, [], id="a well-formed, typed header reads"),
        pytest.param(
            {"content_type": None, "xml_default": False}, ["corrupt"], id="an untyped header"
        ),
        pytest.param({"xml": "<"}, ["corrupt"], id="a broken header"),
        pytest.param(
            {"content_type": "application/xml", "xml": "<"},
            [],
            id="a broken part of a type python-docx never parses",
        ),
        pytest.param(
            {"rel_type": "image", "xml": "<"}, [], id="a broken part behind an image relationship"
        ),
        pytest.param({"rels": "<"}, ["corrupt"], id="a broken .rels of the header"),
        pytest.param({"xml": None}, ["corrupt"], id="a relationship to a missing header"),
    ],
)
def test_a_part_the_connector_never_reads_is_checked_as_python_docx_loads_it(
    tmp_path: Path, options: dict[str, object], codes: list[str]
) -> None:
    # Issue #1141: python-docx loads every part it can reach through
    # relationships when it opens the package. The TypeScript twin pins the
    # same cases.
    raw = _with_header(**options)
    document = DocxConnector().read(str(_write(tmp_path, "a.docx", raw)))

    assert [d.code for d in document.diagnostics] == codes


_REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
_FOOTER_TYPE = "application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"


def _with_rels(rels: str, parts: dict[str, bytes], types: dict[str, str]) -> bytes:
    """The fixture document with ``rels`` added to its relationships and
    ``parts`` to the package, typed by ``types``."""
    with zipfile.ZipFile(io.BytesIO(docx_bytes(para("hello")))) as archive:
        entries = {part: archive.read(part) for part in archive.namelist()}
    name = "word/_rels/document.xml.rels"
    entries[name] = entries[name].replace(b"</Relationships>", rels.encode() + b"</Relationships>")
    overrides = "".join(
        f'<Override PartName="/{part}" ContentType="{ct}"/>' for part, ct in types.items()
    )
    entries["[Content_Types].xml"] = (
        entries["[Content_Types].xml"].decode().replace("</Types>", overrides + "</Types>").encode()
    )
    entries.update(parts)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for part, data in entries.items():
            archive.writestr(part, data)
    return buf.getvalue()


def _codes(tmp_path: Path, raw: bytes) -> list[str]:
    return [d.code for d in DocxConnector().read(str(_write(tmp_path, "a.docx", raw))).diagnostics]


def test_a_relationship_with_no_type_is_still_followed(tmp_path: Path) -> None:
    # Issue #1141: python-docx follows a relationship with no Type and
    # checks its target. The TypeScript twin pins the same.
    rel = '<Relationship Id="rId9" Target="header1.xml"/>'
    types = {"word/header1.xml": _HEADER_TYPE}

    assert (
        _codes(tmp_path, _with_rels(rel, {"word/header1.xml": _HEADER_XML.encode()}, types)) == []
    )
    assert _codes(tmp_path, _with_rels(rel, {"word/header1.xml": b"<"}, types)) == ["corrupt"]


def test_a_relationship_with_no_target_is_corrupt(tmp_path: Path) -> None:
    rel = f'<Relationship Id="rId9" Type="{_REL}/header"/>'

    assert _codes(tmp_path, _with_rels(rel, {}, {})) == ["corrupt"]


def test_a_part_is_checked_under_the_first_relationship_that_reaches_it(tmp_path: Path) -> None:
    # python-docx follows the header's own image relationship to
    # media/x.xml before the document's footer relationship to it, so the
    # broken part loads as an image and is never parsed.
    raw = _with_rels(
        f'<Relationship Id="rId8" Type="{_REL}/header" Target="header1.xml"/>'
        f'<Relationship Id="rId9" Type="{_REL}/footer" Target="media/x.xml"/>',
        {
            "word/header1.xml": _HEADER_XML.encode(),
            "word/media/x.xml": b"<",
            "word/_rels/header1.xml.rels": (
                '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                f'<Relationship Id="rId1" Type="{_REL}/image" Target="media/x.xml"/>'
                "</Relationships>"
            ).encode(),
        },
        {"word/header1.xml": _HEADER_TYPE, "word/media/x.xml": _FOOTER_TYPE},
    )

    assert _codes(tmp_path, raw) == []


def test_a_utf16_part_with_a_byte_order_mark_reads(tmp_path: Path) -> None:
    raw = _with_rels(
        f'<Relationship Id="rId9" Type="{_REL}/header" Target="header1.xml"/>',
        {"word/header1.xml": "﻿".encode("utf-16-le") + _HEADER_XML.encode("utf-16-le")},
        {"word/header1.xml": _HEADER_TYPE},
    )

    assert _codes(tmp_path, raw) == []


def test_corrupt_docx_variants_are_reported_as_corrupt(tmp_path: Path) -> None:
    for kind in ("not_zip", "missing_part", "malformed_xml"):
        path = _write(tmp_path, f"broken-{kind}.docx", corrupt_docx(kind))
        document = DocxConnector().read(str(path))

        assert document.text == ""
        assert [d.code for d in document.diagnostics] == ["corrupt"], kind


def test_encrypted_docx_is_reported_encrypted_without_being_opened(tmp_path: Path) -> None:
    path = _write(tmp_path, "enc.docx", encrypted_docx())
    document = DocxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["encrypted"]


def test_empty_document_is_reported_ocr_required(tmp_path: Path) -> None:
    path = _write(tmp_path, "empty.docx", docx_bytes(""))
    document = DocxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["ocr_required"]


def test_unsupported_extension_is_reported_without_touching_the_filesystem(
    tmp_path: Path,
) -> None:
    path = _write(tmp_path, "doc.doc", b"whatever")
    document = DocxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["unsupported_format"]
    # The extension mismatch is affirmative evidence the file isn't a DOCX
    # — content_type stays unclaimed rather than asserting a MIME type this
    # connector has no basis for (the same posture HtmlConnector's own
    # `_failure` already takes).
    assert document.metadata.content_type is None


def test_docm_extension_is_also_unsupported(tmp_path: Path) -> None:
    path = _write(tmp_path, "doc.docm", docx_bytes(para("x")))
    document = DocxConnector().read(str(path))

    assert [d.code for d in document.diagnostics] == ["unsupported_format"]
    assert document.metadata.content_type is None


def test_other_failure_codes_still_claim_the_docx_mime_type(tmp_path: Path) -> None:
    """Unlike `unsupported_format`, every other failure below happens AFTER
    the `.docx` extension already matched, so claiming the DOCX MIME type
    is a reasonable inference from a trusted extension, not asserted
    fact — kept unchanged by the `unsupported_format` fix above."""
    document = DocxConnector().read(str(tmp_path / "missing.docx"))

    assert [d.code for d in document.diagnostics] == ["unreadable"]
    assert document.metadata.content_type == (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    )


def test_oversized_file_is_reported_without_parsing(tmp_path: Path) -> None:
    path = tmp_path / "big.docx"
    with open(path, "wb") as handle:
        handle.seek(1024)
        handle.write(b"\0")
    document = DocxConnector(max_file_bytes=1023).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_oversized_extracted_text_is_reported_content_too_large(tmp_path: Path) -> None:
    huge_paragraph = "x" * (MAX_PASSAGE_BYTES + 1)
    path = _write(tmp_path, "huge.docx", docx_bytes(para(huge_paragraph)))
    document = DocxConnector().read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_zip_bomb_shaped_docx_is_refused_before_parsing(tmp_path: Path) -> None:
    """`max_file_bytes` bounds only the COMPRESSED size of the zip a .docx
    is; a small, high-ratio zip must still be refused via the separate
    `max_decompressed_bytes` cap before python-docx ever decompresses it."""
    path = _write(tmp_path, "bomb.docx", zip_bomb_docx())
    document = DocxConnector(max_decompressed_bytes=1024).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]
    assert "decompressed" in document.diagnostics[0].message


def test_normal_docx_still_parses_under_the_decompressed_size_cap(tmp_path: Path) -> None:
    path = _write(tmp_path, "doc.docx", docx_bytes(para("Body.")))
    document = DocxConnector().read(str(path))

    assert document.diagnostics == ()
    assert document.text == "Body."


def test_a_docx_with_forged_uncompressed_sizes_is_still_refused(tmp_path: Path) -> None:
    """A metadata-only cap (summing `ZipInfo.file_size`) is bypassable: the
    header can declare 50 bytes while the deflate stream expands to
    megabytes. The cap must measure the real, decompressed size — so this
    bomb, which reports `file_size == 50`, is still refused."""
    path = _write(tmp_path, "forged.docx", forged_size_zip_bomb_docx(payload_size=8 * 1024 * 1024))
    document = DocxConnector(max_decompressed_bytes=1024 * 1024).read(str(path))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["content_too_large"]
    assert "decompressed" in document.diagnostics[0].message


def test_oversized_source_id_is_reported_without_reading_the_file() -> None:
    long_reference = ("x" * 1025) + ".docx"
    document = DocxConnector().read(long_reference)

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["source_id_too_long"]


def test_missing_file_is_reported_unreadable(tmp_path: Path) -> None:
    document = DocxConnector().read(str(tmp_path / "missing.docx"))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["unreadable"]


def test_supports_matches_only_docx(tmp_path: Path) -> None:
    connector = DocxConnector()
    assert connector.supports("a.docx") is True
    assert connector.supports("a.DOCX") is True
    assert connector.supports("a.doc") is False
    assert connector.supports("a.docm") is False
    assert connector.supports("a.txt") is False


def test_parser_identity_is_stamped_into_the_fingerprint(tmp_path: Path) -> None:
    path = _write(tmp_path, "doc.docx", docx_bytes(para("Body.")))
    connector = DocxConnector()
    document = connector.read(str(path))

    assert document.fingerprint_inputs.parser == connector.parser
    assert document.fingerprint_inputs.parser_version == connector.parser_version


def test_fingerprint_hashes_the_raw_bytes_and_the_effective_options(tmp_path: Path) -> None:
    import hashlib

    data = docx_bytes(para("Body."))
    path = _write(tmp_path, "doc.docx", data)

    default_document = DocxConnector().read(str(path))
    assert (
        default_document.fingerprint_inputs.raw_content_sha256 == hashlib.sha256(data).hexdigest()
    )

    other_document = DocxConnector(heading_separator=" / ").read(str(path))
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


def test_extract_headings_false_keeps_paragraph_text_but_drops_sections(
    tmp_path: Path,
) -> None:
    body = heading("Title", 1) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))

    default_document = DocxConnector().read(str(path))
    document = DocxConnector(extract_headings=False).read(str(path))

    assert document.sections == ()
    assert document.text == default_document.text
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


def test_extract_tables_false_keeps_table_text_but_drops_the_locator(
    tmp_path: Path,
) -> None:
    body = para("Intro") + table([["A1", "B1"]])
    path = _write(tmp_path, "doc.docx", docx_bytes(body))

    default_document = DocxConnector().read(str(path))
    document = DocxConnector(extract_tables=False).read(str(path))

    assert document.locators == ()
    assert document.text == default_document.text
    assert (
        document.fingerprint_inputs.parse_options_digest
        != default_document.fingerprint_inputs.parse_options_digest
    )


def test_metadata_title_prefers_core_properties_over_first_heading(
    tmp_path: Path,
) -> None:
    body = heading("Heading Title", 1) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body, title="Explicit Title"))
    document = DocxConnector().read(str(path))

    assert document.metadata.title == "Explicit Title"


def test_metadata_title_falls_back_to_first_heading(tmp_path: Path) -> None:
    body = heading("Heading Title", 1) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector().read(str(path))

    assert document.metadata.title == "Heading Title"


def test_metadata_title_does_not_fall_back_to_a_heading_when_extract_headings_is_false(
    tmp_path: Path,
) -> None:
    """Matching TextFileConnector/PdfConnector/PptxConnector: disabling
    heading extraction must mean title derivation behaves as if the
    document had no headings at all, not merely that no SectionEntry is
    produced."""
    body = heading("Heading Title", 1) + para("Body.")
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    document = DocxConnector(extract_headings=False).read(str(path))

    assert document.metadata.title is None


def test_metadata_content_type_is_the_ooxml_wordprocessing_mime_type(
    tmp_path: Path,
) -> None:
    path = _write(tmp_path, "doc.docx", docx_bytes(para("Body.")))
    document = DocxConnector().read(str(path))

    assert document.metadata.content_type == (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    )


def test_missing_python_docx_raises_a_clear_error_at_construction(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import taguru_langchain.ingest_connectors.docx as docx_module

    monkeypatch.setattr(docx_module, "_DocxDocument", None)
    with pytest.raises(ImportError, match="python-docx"):
        DocxConnector()


@pytest.mark.parametrize(
    ("written", "text"),
    [
        ("&#26376;&#x6708;", "月月"),
        ("&#x1F600; &#65;", "😀 A"),
        # Decoded once: the escaped `&` stays.
        ("&amp;#26376; &#38;lt;", "&#26376; &lt;"),
        ("&#38;amp; &#x26;amp;", "&amp; &amp;"),
        ("&#x" + "0" * 40 + "41;", "A"),
        # A CDATA section holds no references, and joins the text after it.
        ("<![CDATA[&nbsp;&#0;]]>&#26376;", "&nbsp;&#0;月"),
    ],
)
def test_character_references_read_as_the_text_they_stand_for(
    tmp_path: Path, written: str, text: str
) -> None:
    # Issue #1152: the TypeScript twin has the same cases.
    body = f'<w:p><w:r><w:t xml:space="preserve">{written}</w:t></w:r></w:p>'
    document = DocxConnector().read(str(_write(tmp_path, "refs.docx", docx_bytes(body))))

    assert document.text == text
    assert document.diagnostics == ()


@pytest.mark.parametrize("written", ["&nbsp;", "&foo;", "&#0;", "&#xD800;", "&#x110000;"])
def test_a_reference_xml_forbids_makes_the_document_corrupt(tmp_path: Path, written: str) -> None:
    # Issue #1152: lxml refuses the part; the TypeScript twin has the same
    # cases.
    body = f"<w:p><w:r><w:t>{written}</w:t></w:r></w:p>"
    document = DocxConnector().read(str(_write(tmp_path, "refs.docx", docx_bytes(body))))

    assert document.text == ""
    assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize(("wrappers", "reads"), [(251, True), (252, False)])
def test_a_body_reads_256_elements_deep_and_is_corrupt_at_257(
    tmp_path: Path, wrappers: int, reads: bool
) -> None:
    body = para("shallow") + '<w:customXml w:element="x">' * wrappers + para("deep")
    body += "</w:customXml>" * wrappers
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    if reads:
        assert document.text == "shallow\n\ndeep"
        assert not document.diagnostics
    else:
        assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize(
    ("part", "rewrite", "message"),
    [
        # lxml read these; the shared gate refuses them.
        ("word/document.xml", "dtd_entity", "part word/document.xml declares a DTD"),
        ("word/styles.xml", "shift_jis", 'part word/styles.xml declares encoding "Shift_JIS"'),
        ("[Content_Types].xml", "utf8_name", 'part [Content_Types].xml declares encoding "utf8"'),
        # lxml already refused these, with its own message.
        ("word/_rels/document.xml.rels", "control_char", None),
        ("docProps/core.xml", "utf16_over_utf8", None),
        ("word/document.xml", "invalid_utf8", None),
    ],
)
def test_every_part_python_docx_parses_passes_the_shared_xml_gate(
    tmp_path: Path, part: str, rewrite: str, message: str | None
) -> None:
    raw = rewritten(docx_bytes(para("hello")), part, rewrite)
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["corrupt"]
    if message is not None:
        assert document.diagnostics[0].message == message


def test_a_bomless_utf16_part_opening_with_its_declaration_reads(tmp_path: Path) -> None:
    raw = rewritten(docx_bytes(para("hello")), "word/document.xml", "utf16_without_bom")
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert document.text == "hello"
    assert document.diagnostics == ()


# ADR 0065 §6: the gate runs on exactly the parts python-docx parses. The
# TypeScript twin pins the same four packages.
def test_the_package_relationships_pass_the_shared_xml_gate(tmp_path: Path) -> None:
    raw = rewritten(docx_bytes(para("hello")), "_rels/.rels", "shift_jis")
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("corrupt", 'part _rels/.rels declares encoding "Shift_JIS"')
    ]


def test_a_part_under_a_type_python_docx_does_not_parse_skips_the_gate(tmp_path: Path) -> None:
    raw = rewritten(_retype(_part_type_deck(), "/word/styles.xml"), "word/styles.xml", "shift_jis")
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert document.text == "H\n\nO\n\nhello"
    assert document.diagnostics == ()


def test_a_member_nothing_references_skips_the_gate(tmp_path: Path) -> None:
    unused = GATE_REWRITES["dtd_entity"]('<?xml version="1.0"?><x>hello</x>')
    raw = with_member(docx_bytes(para("hello")), "extra/unused.xml", unused)
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert document.text == "hello"
    assert document.diagnostics == ()


@pytest.mark.parametrize(
    ("bad", "codes"), [("word/styles.xml", ["corrupt"]), ("WORD/STYLES.XML", [])]
)
def test_the_gate_reads_the_member_python_docx_parses_by_its_exact_name(
    tmp_path: Path, bad: str, codes: list[str]
) -> None:
    raw = docx_bytes(para("hello"))
    styles = zipfile.ZipFile(io.BytesIO(raw)).read("word/styles.xml").decode("utf-8")
    if bad == "word/styles.xml":
        raw = with_member(
            rewritten(raw, "word/styles.xml", "shift_jis"), "WORD/STYLES.XML", styles.encode()
        )
    else:
        raw = with_member(raw, "WORD/STYLES.XML", GATE_REWRITES["shift_jis"](styles))
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert [d.code for d in document.diagnostics] == codes


def test_a_part_loaded_under_an_id_a_later_relationship_reuses_passes_the_gate(
    tmp_path: Path,
) -> None:
    raw = with_shadowed_core_properties(docx_bytes(para("hello")), "utf8_name")
    document = DocxConnector().read(str(_write(tmp_path, "gate.docx", raw)))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("corrupt", 'part docProps/shadowed.xml declares encoding "utf8"')
    ]


_WRAPPED_TEXT_CASES = [
    pytest.param(
        para_of(runs("Total: ") + wrapped("ins", runs("500 yen")))
        + content_control(para("Content control paragraph"))
        + para_of(runs("See ") + wrapped("fldSimple", runs("Table 1"))),
        "Total: 500 yen\n\nContent control paragraph\n\nSee Table 1",
        id="the document of issue 1307",
    ),
    pytest.param(
        para_of(runs("A ") + wrapped("moveFrom", runs("moved ")) + runs("B"))
        + para_of(wrapped("moveTo", runs("moved ")) + runs("C")),
        "A B\n\nmoved C",
        id="a move is read at its destination only",
    ),
    pytest.param(
        para_of(runs("Keep ") + tracked_deletion("gone ") + runs("this.")),
        "Keep this.",
        id="a tracked deletion is not read",
    ),
    pytest.param(
        para_of(wrapped("ins", tracked_deletion("typed, then deleted ")) + runs("stays")),
        "stays",
        id="a deletion inside an insertion is not read",
    ),
    pytest.param(
        para_of(runs("Name: ") + content_control(runs("Alice Example")) + runs(".")),
        "Name: Alice Example.",
        id="a content control around runs",
    ),
    pytest.param(
        para_of(
            wrapped("fldSimple", wrapped("fldSimple", runs("inner ")) + anchor_link("link"))
            + runs(" tail")
        ),
        "inner link tail",
        id="a field inside a field, with a link",
    ),
    pytest.param(
        para_of(anchor_link("old ") + wrapped("ins", anchor_link("new link"))),
        "old new link",
        id="a link inside an insertion",
    ),
    pytest.param(
        para_of(
            '<w:hyperlink w:anchor="chapter_two">'
            + wrapped("ins", runs("new "))
            + runs("old")
            + "</w:hyperlink>"
        ),
        "new old",
        id="an insertion inside a link",
    ),
    pytest.param(
        para_of(wrapped("smartTag", runs("smart ")) + wrapped("customXml", runs("custom")))
        + wrapped("customXml", para("custom block")),
        "smart custom\n\ncustom block",
        id="a smart tag and custom XML around runs and around a paragraph",
    ),
    pytest.param(
        para_of(wrapped("dir", runs("embedded ")) + wrapped("bdo", runs("overridden"))),
        "embedded overridden",
        id="bidirectional runs",
    ),
    pytest.param(
        content_control(
            para_of(
                wrapped("ins", content_control(runs("deep ")) + wrapped("fldSimple", runs("field")))
            )
        ),
        "deep field",
        id="wrappers inside one another",
    ),
    pytest.param(
        para_of(runs("x ") + alternate_content(runs("choice"), runs("fallback")))
        + alternate_content(para("choice paragraph"), para("fallback paragraph")),
        "x choice\n\nchoice paragraph",
        id="alternate content gives its first choice",
    ),
    pytest.param(
        para_of(
            alternate_content(None, runs("only a fallback"))
            + alternate_content(None, None)
            + alternate_content(alternate_content(runs(" inner choice"), None), runs("unseen"))
        ),
        "only a fallback inner choice",
        id="alternate content without a choice gives its fallback",
    ),
]


@pytest.mark.parametrize(("body", "text"), _WRAPPED_TEXT_CASES)
def test_text_inside_a_wrapper_is_read_where_it_stands(
    tmp_path: Path, body: str, text: str
) -> None:
    # Issue #1307: the TypeScript twin has the same cases.
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text == text


def test_wrappers_under_another_prefix_are_read_too(tmp_path: Path) -> None:
    body = para_of(runs("Total: ") + wrapped("ins", runs("500 yen"))) + content_control(
        para_of(wrapped("fldSimple", runs("Table 1")))
    )
    document = DocxConnector().read(
        str(_write(tmp_path, "doc.docx", with_rewritten_prefixes(docx_bytes(body))))
    )

    assert document.diagnostics == ()
    assert document.text == "Total: 500 yen\n\nTable 1"


def test_content_controls_around_tables_rows_and_cells_keep_the_table_whole(
    tmp_path: Path,
) -> None:
    first = content_control(
        table_from(
            row_of(cell_of(para("h1")) + cell_of(para("h2")))
            + content_control(row_of(cell_of(para("r1")) + content_control(cell_of(para("r2")))))
        )
    )
    nested = content_control(table_of([[para("inner")]]))
    second = table_from(
        row_of(cell_of(content_control(para("c1")) + para("c1b")) + cell_of(nested + para("")))
    )
    document = DocxConnector().read(
        str(_write(tmp_path, "doc.docx", docx_bytes(first + para("between") + second)))
    )

    assert document.diagnostics == ()
    assert document.text == ("| h1 | h2 |\n| r1 | r2 |\n\nbetween\n\n| c1\nc1b | |\n\n| inner |")
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="table", value="1")),
        (2, Locator(kind="table", value="2")),
        (3, Locator(kind="table", value="2.1")),
    ]


def test_a_heading_inside_a_content_control_names_its_section_and_the_document(
    tmp_path: Path,
) -> None:
    body = content_control(
        para_of(wrapped("ins", runs("Chapter ")) + runs("One"), style="Heading1")
    ) + para("Body.")
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == "Chapter One\n\nBody."
    assert [(entry.paragraph, entry.section) for entry in document.sections] == [(0, "Chapter One")]
    assert document.metadata.title == "Chapter One"


def test_a_text_box_in_alternate_content_is_named_once_and_its_text_not_read(
    tmp_path: Path,
) -> None:
    box = textbox_para("Boxed.")
    inner = box.removeprefix("<w:p><w:r>").removesuffix("</w:r></w:p>")
    assert inner != box
    body = para_of(runs("Anchor.") + f"<w:r>{alternate_content(inner, inner)}</w:r>")
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == "Anchor."
    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "partial_extraction",
            "text box content is present but not extracted by this connector",
        )
    ]


@pytest.mark.parametrize(
    ("body", "text", "kinds"),
    [
        pytest.param(
            para_of(ruby("漢字", "かんじ") + runs("を読む")),
            "を読む",
            "unrecognized markup",
            id="a ruby annotation",
        ),
        pytest.param(
            footnote_reference_para("Noted.") + wrapped("ins", runs("a run outside a paragraph")),
            "Noted.",
            "footnote, unrecognized markup",
            id="a run right under the body, after a footnote",
        ),
        pytest.param(
            para("Kept.") + table_from(para("a paragraph right under a table")),
            "Kept.",
            "unrecognized markup",
            id="a paragraph right under a table",
        ),
        pytest.param(
            para_of(runs("Kept.") + f"<w:r>{runs('a run inside a run')}</w:r>"),
            "Kept.",
            "unrecognized markup",
            id="a run inside a run",
        ),
        pytest.param(
            para_of(runs("Kept.") + alternate_content(ruby("選", "えら"), runs("unseen"))),
            "Kept.",
            "unrecognized markup",
            id="unread text in the shown alternative",
        ),
        pytest.param(
            para_of(runs("Kept.") + f"<w:r>{wrapped('ins', '<w:t>in a run</w:t>')}</w:r>"),
            "Kept.",
            "unrecognized markup",
            id="a wrapper inside a run",
        ),
        pytest.param(
            para("Kept.") + f"<w:sdt>{para('outside the content')}</w:sdt>",
            "Kept.",
            "unrecognized markup",
            id="a paragraph in a content control but not in its content",
        ),
        pytest.param(
            para_of(
                runs("Kept.")
                + alternate_content(None, None).replace(
                    "</mc:AlternateContent>", runs("in no alternative") + "</mc:AlternateContent>"
                )
            ),
            "Kept.",
            "unrecognized markup",
            id="a run in alternate content but in no alternative",
        ),
    ],
)
def test_text_in_markup_the_walk_does_not_know_is_named(
    tmp_path: Path, body: str, text: str, kinds: str
) -> None:
    # Issue #1307: the TypeScript twin has the same cases.
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == text
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("partial_extraction", f"{kinds} content is present but not extracted by this connector")
    ]


@pytest.mark.parametrize(
    "body",
    [
        pytest.param(
            para_of(runs("Kept.") + alternate_content(runs(""), ruby("選", "えら"))),
            id="unread text in the alternative that is not shown",
        ),
        pytest.param(
            para_of(runs("Kept.") + wrapped("moveFrom", ruby("選", "えら"))),
            id="unread text in a move's origin",
        ),
        pytest.param(
            para_of(runs("Kept.") + ruby("", "")),
            id="markup the walk does not know that holds no text",
        ),
    ],
)
def test_text_a_reader_of_the_final_document_does_not_see_is_not_named(
    tmp_path: Path, body: str
) -> None:
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == "Kept."
    assert document.diagnostics == ()


def test_a_wrapper_inside_text_is_not_read_through(tmp_path: Path) -> None:
    body = para_of(f"<w:r><w:t>Pay 100{wrapped('ins', '')}0000</w:t></w:r>")
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == "Pay 100"
    assert document.diagnostics == ()


def test_a_table_row_marked_deleted_is_not_read_and_one_marked_inserted_is(
    tmp_path: Path,
) -> None:
    nested = table_of([[para("in a deleted row")]])
    body = table_from(
        row_of(cell_of(para("kept")) + cell_of(para("a")))
        + row_of(cell_of(para("gone")) + cell_of(nested + para("")), marked="del")
        + row_of(
            cell_of(para("new")) + cell_of(table_of([[para("inner")]]) + para("")), marked="ins"
        )
    )
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text == "| kept | a |\n| new | |\n\n| inner |"
    assert [(entry.paragraph, entry.locator) for entry in document.locators] == [
        (0, Locator(kind="table", value="1")),
        (1, Locator(kind="table", value="1.1")),
    ]


def _merged_cell(text: str, *, span: int | None = None, merge: str | None = None) -> str:
    properties = "" if span is None else f'<w:gridSpan w:val="{span}"/>'
    if merge is not None:
        properties += "<w:vMerge/>" if merge == "continue" else f'<w:vMerge w:val="{merge}"/>'
    return f"<w:tc><w:tcPr>{properties}</w:tcPr>{para(text)}</w:tc>"


def test_properties_inside_a_wrapper_are_not_the_row_s_or_the_paragraph_s(
    tmp_path: Path,
) -> None:
    deleted_mark = '<w:trPr><w:del w:id="1" w:author="a"/></w:trPr>'
    heading_style = '<w:pPr><w:pStyle w:val="Heading1"/></w:pPr>'
    body = table_from(
        row_of(cell_of(para("kept")))
        + f"<w:tr>{wrapped('ins', deleted_mark)}{cell_of(para('also kept'))}</w:tr>"
    ) + para_of(wrapped("ins", heading_style) + runs("Not a heading"))
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text == "| kept |\n| also kept |\n\nNot a heading"
    assert document.sections == ()
    assert document.metadata.title is None


def test_a_cell_merged_into_a_deleted_row_reads_as_itself(tmp_path: Path) -> None:
    body = table_from(
        row_of(_merged_cell("deleted top", merge="restart"), marked="del")
        + row_of(_merged_cell("below", merge="continue"))
        + row_of(_merged_cell("", merge="continue"))
    )
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text == "| below |\n| below |"


def test_many_wrappers_deep_and_wide_are_each_read_once(tmp_path: Path) -> None:
    fields = "".join(
        wrapped("fldSimple", wrapped("ins", content_control(runs("x")))) for _ in range(10_000)
    )
    deep = "<w:ins>" * 200 + runs(*("y" * 5_000)) + "</w:ins>" * 200
    blocks = "".join(
        content_control(wrapped("customXml", content_control(para(f"block {number}"))))
        for number in range(1_000)
    )
    not_shown = alternate_content(
        runs("shown"), "".join(wrapped("ins", runs("not shown")) for _ in range(10_000))
    )
    body = para_of(fields) + para_of(deep) + para_of(not_shown) + blocks
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text.split("\n\n") == [
        "x" * 10_000,
        "y" * 5_000,
        "shown",
        *(f"block {number}" for number in range(1_000)),
    ]


def _merged_table() -> str:
    return table_from(
        row_of(
            _merged_cell("wide", span=2, merge="restart") + _merged_cell("tall", merge="restart")
        )
        + row_of(
            _merged_cell("under wide", span=2, merge="continue")
            + _merged_cell("under tall", merge="continue")
        )
        + '<w:tr><w:trPr><w:gridBefore w:val="2"/></w:trPr>'
        + _merged_cell("still under tall", merge="continue")
        + "</w:tr>"
        + row_of(_merged_cell("a") + content_control(_merged_cell("b")) + _merged_cell("c"))
    )


def test_merged_cells_read_as_python_docx_gives_them(tmp_path: Path) -> None:
    import docx

    from taguru_langchain.ingest_connectors._structure import table_row

    plain = _merged_table().replace(content_control(_merged_cell("b")), _merged_cell("b"))
    assert plain != _merged_table()
    rows = docx.Document(io.BytesIO(docx_bytes(plain))).tables[0].rows
    expected = "\n".join(table_row([cell.text for cell in row.cells]) for row in rows)
    assert expected == ("| wide | wide | tall |\n| wide | wide | tall |\n| tall |\n| a | b | c |")

    for body in (plain, _merged_table()):
        document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

        assert document.diagnostics == ()
        assert document.text == expected


@pytest.mark.parametrize(
    "rows",
    [
        pytest.param(row_of(_merged_cell("a", merge="continue")), id="in the first row"),
        pytest.param(
            row_of(_merged_cell("a", span=2))
            + row_of(cell_of(para("b")) + _merged_cell("c", merge="continue")),
            id="under the middle of a wider cell",
        ),
    ],
)
def test_a_vertical_merge_that_continues_no_cell_is_corrupt_as_in_python_docx(
    tmp_path: Path, rows: str
) -> None:
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(table_from(rows)))))

    assert [diagnostic.code for diagnostic in document.diagnostics] == ["corrupt"]


def test_a_long_vertical_merge_is_read(tmp_path: Path) -> None:
    rows = (
        row_of(_merged_cell("top", merge="restart"))
        + row_of(_merged_cell("", merge="continue")) * 1_500
    )
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(table_from(rows)))))

    assert document.diagnostics == ()
    assert document.text.split("\n") == ["| top |"] * 1_501


def test_a_wide_row_of_vertically_merged_cells_is_read_in_one_pass(tmp_path: Path) -> None:
    rows = row_of(_merged_cell("top", merge="restart") * 8_000) + row_of(
        _merged_cell("", merge="continue") * 8_000
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(table_from(rows)))
    started = time.perf_counter()
    document = DocxConnector().read(str(path))

    assert time.perf_counter() - started < 10
    assert document.diagnostics == ()
    assert document.text.split("\n") == ["|" + " top |" * 8_000] * 2


def test_table_text_over_the_passage_cap_is_refused_without_being_built(
    tmp_path: Path,
) -> None:
    body = table_from(row_of(_merged_cell("wide", span=2_000_000_000)))
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == ""
    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "content_too_large",
            f"at least 14000000001 bytes of table text exceeds the {MAX_PASSAGE_BYTES}-byte "
            "passage cap",
        )
    ]


def test_elements_in_a_long_namespace_cost_nothing_by_its_length(tmp_path: Path) -> None:
    body = para("Kept.") + "<q:b/>" * 20_000 + f"<q:w>{para('unread')}</q:w>" * 2_000
    raw = docx_bytes(body)
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        document_xml = archive.read("word/document.xml")
    long_namespace = b'<w:document xmlns:q="urn:' + b"a" * 1_000_000 + b'" '
    patched = document_xml.replace(b"<w:document ", long_namespace, 1)
    assert patched != document_xml
    buffer = io.BytesIO()
    with (
        zipfile.ZipFile(io.BytesIO(raw)) as source,
        zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive,
    ):
        for member in source.namelist():
            data = patched if member == "word/document.xml" else source.read(member)
            archive.writestr(member, data)
    path = _write(tmp_path, "doc.docx", buffer.getvalue())
    started = time.perf_counter()
    document = DocxConnector().read(str(path))

    assert time.perf_counter() - started < 10
    assert document.text == "Kept."
    assert [d.message for d in document.diagnostics] == [
        "unrecognized markup content is present but not extracted by this connector"
    ]


def test_cells_with_a_span_below_one_are_left_out_as_python_docx_leaves_them_out(
    tmp_path: Path,
) -> None:
    import docx

    from taguru_langchain.ingest_connectors._structure import table_row

    nested = table_of([[para("nested")]])
    body = table_from(
        row_of(
            _merged_cell("zero", span=0).replace("</w:tc>", nested + "<w:p/></w:tc>")
            + _merged_cell("kept")
            + _merged_cell("negative", span=-1)
        )
        + row_of(_merged_cell("only a zero span", span=0))
    )
    rows = docx.Document(io.BytesIO(docx_bytes(body))).tables[0].rows
    assert [table_row([cell.text for cell in row.cells]) for row in rows] == ["| kept |", "|"]
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.diagnostics == ()
    assert document.text == "| kept |"
    assert [entry.locator for entry in document.locators] == [Locator(kind="table", value="1")]


def test_a_negative_span_does_not_put_the_row_lookup_back_to_one_walk_per_cell(
    tmp_path: Path,
) -> None:
    import docx

    from taguru_langchain.ingest_connectors._structure import table_row

    def table_of_width(width: int) -> str:
        return table_from(
            row_of(
                _merged_cell("back", span=-1, merge="restart")
                + _merged_cell("top", merge="restart") * (width + 2)
            )
            + row_of(_merged_cell("", merge="continue") * width)
        )

    small = docx_bytes(table_of_width(6))
    rows = docx.Document(io.BytesIO(small)).tables[0].rows
    expected = "\n".join(table_row([cell.text for cell in row.cells]) for row in rows)
    assert expected == "|" + " top |" * 8 + "\n|" + " top |" * 5
    assert DocxConnector().read(str(_write(tmp_path, "small.docx", small))).text == expected

    path = _write(tmp_path, "doc.docx", docx_bytes(table_of_width(8_000)))
    started = time.perf_counter()
    document = DocxConnector().read(str(path))

    assert time.perf_counter() - started < 10
    assert document.diagnostics == ()
    assert document.text == "|" + " top |" * 8_002 + "\n|" + " top |" * 7_999


def test_text_repeated_down_a_long_merge_is_refused_once_it_cannot_fit(tmp_path: Path) -> None:
    rows = (
        row_of(_merged_cell("x" * 100_000, merge="restart"))
        + row_of(_merged_cell("", merge="continue")) * 4_000
    )
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(table_from(rows)))))

    assert [(d.code, d.message) for d in document.diagnostics] == [
        (
            "content_too_large",
            f"at least 8400336 bytes of table text exceeds the {MAX_PASSAGE_BYTES}-byte "
            "passage cap",
        )
    ]


def test_blank_lines_inside_a_cell_are_dropped_as_before(tmp_path: Path) -> None:
    cell = cell_of(para("first") + para("  ") + para("") + para("last") + para(""))
    body = table_from(row_of(cell + cell_of(para(""))))
    document = DocxConnector().read(str(_write(tmp_path, "doc.docx", docx_bytes(body))))

    assert document.text == "| first\nlast\n | |"


def test_a_text_element_full_of_children_is_looked_at_once(tmp_path: Path) -> None:
    children = "<w:x/>t" * 20_000 + "<!-- c -->t" * 20_000
    body = para_of(
        runs("Kept.")
        + f"<w:r><w:t>{children}</w:t></w:r>"
        + f"<w:r><w:ruby><w:rubyBase><w:r><w:t>{children}</w:t></w:r></w:rubyBase></w:ruby></w:r>"
    )
    path = _write(tmp_path, "doc.docx", docx_bytes(body))
    started = time.perf_counter()
    document = DocxConnector().read(str(path))

    assert time.perf_counter() - started < 10
    assert document.text == "Kept."
    assert document.diagnostics == ()
