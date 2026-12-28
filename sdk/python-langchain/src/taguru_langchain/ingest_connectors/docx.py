"""The DOCX connector (ADR 0007 §7/§8, issue #350): ``.docx`` files into
:class:`~taguru_langchain.ingest_connectors.document.ConnectorDocument`,
preserving paragraphs, heading hierarchy, and tables.

``python-docx`` is kept behind a new optional ``docx`` extra (ADR 0007 §3/§4's
packaging decision, the same one ``pdf.py`` already applies to ``pypdf``) — no
dependency forced on a caller who never ingests DOCX.

The document body's children are walked in document order, paragraphs and
top-level tables interleaved (``document.paragraphs``/``document.tables``
are each individually ordered, but not against each other). Headers and
footers are never visited: they are separate parts, not children of
``w:body``, so nothing needs to filter them out.

A heading is a paragraph whose style name matches ``Heading N`` (the
`BabelFish`-translated UI name ``python-docx`` gives every localized
``heading N`` style, case-insensitively, so a non-English Word install still
resolves) — or, when a document uses a custom style with no such name at
all, a paragraph carrying its own ``w:pPr/w:outlineLvl`` (0-based; mapped to
1-based levels the same way Word's own UI numbers them). Each heading is its
own paragraph in ``text``, and its breadcrumb (``"Guide > Installation"``,
since ``sections`` is flat — the same convention ``html.py`` already uses)
becomes a :class:`~.document.SectionEntry`.

A table (top-level or nested) becomes exactly ONE paragraph — its rows
joined with ``\\n``, each row ``| a | b |`` (``table_row``) — carrying a
``{"kind": "table", "value": "N"}`` locator, ``N`` the table's 1-based
position among its document-order siblings (a nested table gets a dotted
path, ``"3.1"``, under its parent's own number). This is the opposite
trade-off from ``html.py``'s ``fragment`` locator (attached to every ordinary
paragraph so a citation can reach a real in-page anchor): a DOCX has no page
boundary of its own to spend that one-locator-per-paragraph budget on (ADR
0007 §7.2), so this connector spends it on tables instead — an ordinary body
paragraph never carries a locator, which is exactly what makes "this
paragraph has a locator" mean "this paragraph is a table" for a citation
reading this document's `locators`.

No OCR engine, no rasterizer: a document left with no extractable text after
the walk (e.g. an image-only DOCX) degrades to `ocr_required` with empty
text — the same code, and the same "not literally a scan" reuse, `html.py`
already applies to a boilerplate-only page. Encrypted (password-protected)
DOCX files use a different container entirely — MS-OFFCRYPTO wraps the whole
package in an OLE2/CFB structure, not a plain zip — so this connector
recognizes that container's own magic bytes and reports `encrypted` before
ever handing the bytes to ``python-docx``, rather than letting them fail as
`corrupt`. A *restricted-editing* password (``w:documentProtection``, stored
in ``word/settings.xml``) is a different, weaker mechanism that leaves the
package a normal, readable zip; this connector does not — and should not —
treat it as `encrypted`.

``python-docx`` reads only what sits directly in the body, a cell, a row, a
table, a paragraph or a hyperlink, so this module walks those itself and
reads through the wrappers among their children to the content a reader of
the final document sees (issue #1307): a tracked insertion or move
destination (``w:ins``, ``w:moveTo``), a content control (``w:sdt``, around
blocks, rows, cells or runs), a simple field's result (``w:fldSimple``), a
smart tag, custom XML, a bidirectional run (``w:smartTag``,
``w:customXml``, ``w:dir``, ``w:bdo``), and of an ``mc:AlternateContent``
the one alternative Word shows: the first choice, or the fallback when
there is none. A tracked deletion and a move's origin (``w:del``,
``w:moveFrom``) and a table row marked deleted are not part of the final
document and are not read. A run's own text, a paragraph's style and a
cell's grid span and vertical merge are still ``python-docx``'s; the rule
that turns them into a row's cells is repeated here from its ``_Row.cells``.

Footnote/endnote text, comment text, and text-box content are none of them
reachable through a paragraph's own ``.text`` (``python-docx`` has no read
API for the first three at all, and text-box content lives in a nested
``w:txbxContent`` a paragraph's own run text never descends into) — a
document whose body references any of them is named in a single
`partial_extraction` diagnostic rather than silently short-changed, and so
is a ``w:t`` in the body that the walk does not reach (a ruby annotation
and its base text, for one), as ``unrecognized markup``. Nested
``<table>``-in-``<table>`` content the reader cannot express any other way
(a merged cell spanning columns, for instance) is read the way row-major
text naturally reads it: repeated once per spanned position, the same
"no attempt at fully faithful merge-cell layout" trade-off ``html.py``'s own
`_handle_table` already accepts.

``.doc`` (legacy binary) and ``.docm`` (macro-enabled) are both
`unsupported_format` — only the plain ``.docx`` OOXML format is read.
"""

from __future__ import annotations

import bisect
import hashlib
import io
import re
from collections.abc import Iterable, Iterator
from pathlib import Path
from typing import Any, Final

from taguru import Locator

try:
    from docx import Document as _DocxDocument
    from docx.document import Document as _DocxDocumentType
    from docx.opc.part import PartFactory as _DocxPartFactory
    from docx.opc.part import XmlPart as _DocxXmlPart
    from docx.opc.pkgreader import PackageReader as _DocxPackageReader
    from docx.text.paragraph import Paragraph as _DocxParagraph
    from lxml import etree as _etree  # type: ignore[import-untyped]
except ImportError as _python_docx_import_error:  # pragma: no cover - exercised only
    # without python-docx installed
    _DocxDocument = None  # type: ignore[assignment]
    _etree = None
    _DocxXmlPart = None  # type: ignore[assignment, misc]
    _DocxPartFactory = None  # type: ignore[assignment, misc]
    _DocxPackageReader = None  # type: ignore[assignment, misc]
    _DocxDocumentType = None  # type: ignore[assignment, misc]
    _DocxParagraph = None  # type: ignore[assignment, misc]
    _PYTHON_DOCX_IMPORT_ERROR: ImportError | None = _python_docx_import_error
else:
    _PYTHON_DOCX_IMPORT_ERROR = None

from .._extract import MAX_PASSAGE_BYTES, _is_unicode_whitespace
from ._structure import (
    UnreadableMemberError,
    byte_len,
    check_loaded_parts,
    decompressed_size_within,
    fit_breadcrumb,
    sanitize_paragraph_text,
    table_row,
)
from ._wrappers import (
    MC_ALTERNATE_CONTENT,
    MC_ALTERNATIVE_TAGS,
    shown_alternative,
    shown_children,
)
from .document import (
    MAX_SECTION_BYTES,
    ConnectorDocument,
    ConnectorMetadata,
    Diagnostic,
    DiagnosticCode,
    FingerprintInputs,
    LocatorEntry,
    SectionEntry,
    options_digest,
)
from .sources import check_source_id, file_source_id

PARSER_NAME: Final = "taguru-docx-connector"
# 1.1.0: table rows are closed by a pipe at both ends (ADR 0059).
# 1.2.0: unread content (footnotes, endnotes, comments, text boxes) is
# found by namespace, whatever prefix the part binds it to (issue #1122).
# 1.3.0: blank lines and a paragraph's edges are judged by Unicode's
# White_Space, as the paragraph splitter judges them (PR #1163).
# 1.4.0: every part passes the XML gate both languages share: a DTD, an
# encoding other than UTF-8 or UTF-16, a declaration its bytes disagree
# with or a character XML forbids makes it corrupt (ADR 0065).
# 1.5.0: a package whose central directory, a member's local header, size or
# CRC-32 contradict each other is corrupt, as the TypeScript twin refuses it,
# also when the member is one no parser reads (issue #1306).
# 1.6.0: text inside a tracked insertion or move destination, a content
# control, a simple field, a smart tag, custom XML, a bidirectional run and
# the shown alternative of `mc:AlternateContent` is read, a table row marked
# deleted is not, and a `w:t` the walk does not reach is named in
# `partial_extraction` (issue #1307).
PARSER_VERSION: Final = "1.6.0"

_SUPPORTED_SUFFIXES: Final = frozenset({".docx"})
_CONTENT_TYPE: Final = "application/vnd.openxmlformats-officedocument.wordprocessingml.document"

# The raw-file cap, checked before any parsing — same two-cap shape
# PdfConnector/HtmlConnector use for the same reason: markup/XML overhead
# means a large-but-sparse document can stay well under the extracted-text
# cap, and a heavily-styled small document's raw bytes can still exceed a
# naive per-file cap.
_DEFAULT_MAX_FILE_BYTES: Final = 64 * 1024 * 1024

# `max_file_bytes` bounds only the COMPRESSED size of the zip a .docx
# actually is; a small, high-ratio zip can still decompress to something
# large enough to exhaust memory in python-docx's own parsing. 8x the
# default raw-file cap is generous enough for any legitimate document's own
# XML/markup expansion ratio while still bounding the worst case a hostile
# file could demand.
_DEFAULT_MAX_DECOMPRESSED_BYTES: Final = 8 * _DEFAULT_MAX_FILE_BYTES

# MS-OFFCRYPTO password-protected Office documents (including .docx) are
# re-packaged as a whole OLE2/Compound File Binary container, not a zip —
# this is that container format's own magic number (the first 8 bytes of
# every CFB file, regardless of what it holds). Checked BEFORE any zip/XML
# parsing is attempted, so a password-protected file is reported `encrypted`
# rather than falling through to python-docx's own zip-open failure and
# being misreported as `corrupt`.
_OLE2_MAGIC: Final = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"

# `BabelFish.internal2ui` (python-docx) already translates a built-in
# style's internal name ("heading 1") to its UI name ("Heading 1") — this
# matches that UI name, case-insensitively (a defensive margin for a custom
# style authored directly under a name python-docx's own translation table
# doesn't happen to cover). `[1-9]` alone is enough: `w:outlineLvl` (the
# fallback below) tops out at 8 (0-based), i.e. heading level 9.
_HEADING_STYLE_RE: Final = re.compile(r"^heading\s*([1-9])$", re.IGNORECASE)

# Content this connector's own paragraph walk cannot reach at all — named in
# a single `partial_extraction` diagnostic rather than silently omitted.
# Every marker is an element looked up by namespace in the document part
# python-docx already parsed (issue #1122), whatever prefix the part binds
# it to: a footnote/endnote/comment REFERENCE lives in the body even though
# its own text lives in a separate part this connector never reads, and a
# text box's content lives in a nested `w:txbxContent` a paragraph's own
# `.text` never descends into.
_W_NS: Final = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
_PARTIAL_CONTENT_MARKERS: Final = (
    (f"{{{_W_NS}}}footnoteReference", "footnote"),
    (f"{{{_W_NS}}}endnoteReference", "endnote"),
    (f"{{{_W_NS}}}commentReference", "comment"),
    (f"{{{_W_NS}}}txbxContent", "text box"),
)

_UNREAD_TEXT_KIND: Final = "unrecognized markup"


def _w(name: str) -> str:
    return f"{{{_W_NS}}}{name}"


_SDT_TAG: Final = _w("sdt")
_SDT_CONTENT_TAG: Final = _w("sdtContent")
_WRAPPER_TAGS: Final = frozenset(
    {
        _w("ins"),
        _w("moveTo"),
        _w("fldSimple"),
        _w("smartTag"),
        _w("customXml"),
        _w("dir"),
        _w("bdo"),
        _SDT_TAG,
        MC_ALTERNATE_CONTENT,
    }
)
_P_TAG: Final = _w("p")
_TBL_TAG: Final = _w("tbl")
_TR_TAG: Final = _w("tr")
_TC_TAG: Final = _w("tc")
_R_TAG: Final = _w("r")
_HYPERLINK_TAG: Final = _w("hyperlink")
_TEXT_TAG: Final = _w("t")
_TR_PROPERTIES_TAG: Final = _w("trPr")
_DELETED_TAG: Final = _w("del")
_NOT_IN_THE_FINAL_DOCUMENT_OR_NAMED_BY_A_MARKER: Final = frozenset(
    {_DELETED_TAG, _w("moveFrom"), _w("txbxContent")}
)
_BLOCK_TAGS: Final = frozenset({_P_TAG, _TBL_TAG})
_CHILDREN_THE_WALK_READS: Final = {
    _w("body"): _BLOCK_TAGS,
    _TC_TAG: _BLOCK_TAGS,
    _TBL_TAG: frozenset({_TR_TAG}),
    _TR_TAG: frozenset({_TC_TAG}),
    _P_TAG: frozenset({_R_TAG, _HYPERLINK_TAG}),
    _HYPERLINK_TAG: frozenset({_R_TAG}),
    _R_TAG: frozenset({_TEXT_TAG}),
}

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()


def _holders_of_content(wrapper: Any) -> Iterable[Any]:
    if wrapper.tag == _SDT_TAG:
        return wrapper.iterchildren(_SDT_CONTENT_TAG)  # type: ignore[no-any-return]
    if wrapper.tag == MC_ALTERNATE_CONTENT:
        shown = shown_alternative(wrapper)
        return () if shown is None else (shown,)
    return (wrapper,)


def _shown(parent: Any, *tags: str) -> Iterator[Any]:
    return shown_children(parent, tags, _WRAPPER_TAGS, _holders_of_content)


_HAS_TEXT_BEFORE_ITS_FIRST_ELEMENT: Any = (
    None
    if _etree is None
    else _etree.XPath(
        "boolean(text()[not(preceding-sibling::*)"
        " and not(preceding-sibling::processing-instruction())])"
    )
)


def _holds_text(text_element: Any) -> bool:
    """Whether a ``w:t`` holds text before its first child that is not a
    comment; the TypeScript twin's parser drops comments. Asked inside
    lxml: looking at a child from Python costs the length of a namespace
    the file chose."""
    if text_element.text:
        return True
    return bool(len(text_element)) and bool(_HAS_TEXT_BEFORE_ITS_FIRST_ELEMENT(text_element))


def _texts_that_could_be_read(root: Any) -> int:
    """How many ``w:t`` at or below ``root`` hold text, leaving out those
    in a deletion, a move's origin or a text box."""
    count = sum(1 for text in root.iter(_TEXT_TAG) if _holds_text(text))
    left_out = root.iter(*_NOT_IN_THE_FINAL_DOCUMENT_OR_NAMED_BY_A_MARKER)
    for outermost in left_out:
        count -= sum(1 for text in outermost.iter(_TEXT_TAG) if _holds_text(text))
        inside = sum(1 for _ in outermost.iter(*_NOT_IN_THE_FINAL_DOCUMENT_OR_NAMED_BY_A_MARKER))
        for _ in range(inside - 1):
            next(left_out)
    return count


def _holds_text_the_walk_does_not_read(body: Any) -> bool:
    unread = _texts_that_could_be_read(body)
    pending = [(body, body.tag)]
    while pending:
        holder, read_as = pending.pop()
        wanted = _CHILDREN_THE_WALK_READS[read_as]
        if read_as == _R_TAG:
            unread -= sum(1 for text in holder.iterchildren(*wanted) if _holds_text(text))
            continue
        for child in holder.iterchildren(*wanted, *_WRAPPER_TAGS):
            tag = child.tag
            if not len(child):
                continue
            if tag in wanted:
                pending.append((child, tag))
            elif tag == MC_ALTERNATE_CONTENT:
                shown = shown_alternative(child)
                for alternative in child.iterchildren(*MC_ALTERNATIVE_TAGS):
                    if alternative is shown:
                        pending.append((alternative, read_as))
                    else:
                        unread -= _texts_that_could_be_read(alternative)
            else:
                pending.extend((part, read_as) for part in _holders_of_content(child))
    return unread > 0


def _paragraph_text(paragraph: Any) -> str:
    parts: list[str] = []
    for child in _shown(paragraph, _R_TAG, _HYPERLINK_TAG):
        if child.tag == _R_TAG:
            parts.append(child.text)
        else:
            parts.extend(run.text for run in _shown(child, _R_TAG))
    return "".join(parts)


def _cell_text(cell: Any) -> str:
    return "\n".join(_paragraph_text(paragraph) for paragraph in _shown(cell, _P_TAG))


def _is_deleted(row: Any) -> bool:
    properties = row.find(_TR_PROPERTIES_TAG)
    return properties is not None and properties.find(_DELETED_TAG) is not None


def _without_blank_inner_lines(text: str) -> str:
    """``text`` as :func:`sanitize_paragraph_text` leaves it inside a table
    row: its first and last line share a line with the row's pipes and stay,
    a blank line between them goes."""
    if "\n" not in text:
        return text
    first, *inner, last = text.split("\n")
    kept = [line for line in inner if not all(map(_is_unicode_whitespace, line))]
    return "\n".join([first, *kept, last])


class _TableTextTooLargeError(Exception):
    pass


class _Row:
    """One ``w:tr`` and its cells, answering ``python-docx``'s
    ``CT_Row.tc_at_grid_offset`` with one pass over the row for all
    questions. That method walks the cells in order and stops at the first
    whose grid offset is the one asked for, or past it: the first cell whose
    offset is higher than every offset before it and not below the one
    asked for. It reads ``grid_before`` and each ``grid_span`` no sooner
    than ``python-docx`` does, so a value that makes it raise fails the
    same documents."""

    __slots__ = (
        "element",
        "cells",
        "is_deleted",
        "_before",
        "_spans",
        "_highest_offsets",
        "_cells_there",
        "_next",
        "_offset",
    )

    def __init__(self, element: Any) -> None:
        self.element = element
        self.cells = list(_shown(element, _TC_TAG))
        self.is_deleted = _is_deleted(element)
        self._before: int | None = None
        self._spans: dict[Any, int] = {}
        self._highest_offsets: list[int] = []
        self._cells_there: list[Any] = []
        self._next = 0
        self._offset = 0

    @property
    def grid_before(self) -> int:
        if self._before is None:
            self._before = self.element.grid_before
        return self._before

    def grid_span(self, cell: Any) -> int:
        span = self._spans.get(cell)
        if span is None:
            span = self._spans[cell] = cell.grid_span
        return span

    def cell_at_grid_offset(self, grid_offset: int) -> Any:
        wanted = grid_offset - self.grid_before
        highest = self._highest_offsets
        while (not highest or highest[-1] < wanted) and self._next < len(self.cells):
            cell = self.cells[self._next]
            if not highest or self._offset > highest[-1]:
                highest.append(self._offset)
                self._cells_there.append(cell)
                if self._offset >= wanted:
                    break
            self._offset += self.grid_span(cell)
            self._next += 1
        found = bisect.bisect_left(highest, wanted)
        if found < len(self._highest_offsets) and self._highest_offsets[found] == wanted:
            return self._cells_there[found]
        raise ValueError(f"no `tc` element at grid_offset={grid_offset}")


def _rows_as_python_docx_gives_them(table: Any) -> list[list[tuple[Any, int]]]:
    """The cells of each ``w:tr`` of ``table`` that is not marked deleted,
    as ``python-docx``'s ``_Row.cells`` gives them: each cell with the number
    of grid columns it spans, none for a span below one, and the cell that
    starts a vertical merge in the place of each one continuing it.
    ``python-docx`` finds a row's cells and the row above only where they
    sit directly in their parent. A cell continuing a merge that starts in a
    deleted row stands for itself."""
    rows = [_Row(row) for row in _shown(table, _TR_TAG)]
    merge_start: dict[Any, tuple[_Row, Any]] = {}
    given: list[list[tuple[Any, int]]] = []
    for index, row in enumerate(rows):
        row_cells: list[tuple[Any, int]] = []
        offset = 0
        summed = 0
        for position, cell in enumerate(row.cells):
            start = (row, cell)
            if cell.vMerge == "continue":
                if index == 0:
                    raise ValueError("no tr above topmost tr in w:tbl")
                while summed < position:
                    offset += row.grid_span(row.cells[summed])
                    summed += 1
                above = rows[index - 1].cell_at_grid_offset(row.grid_before + offset)
                if not merge_start[above][0].is_deleted:
                    start = merge_start[above]
            merge_start[cell] = start
            span = start[0].grid_span(start[1])
            if span > 0:
                row_cells.append((start[1], span))
        if not row.is_deleted:
            given.append(row_cells)
    return given


def _heading_level(paragraph: _DocxParagraph) -> int | None:
    """The 1-based heading level `paragraph` represents, or `None` if it
    isn't a heading — style name first, `w:outlineLvl` fallback, `None` on
    any lookup failure (a malformed/missing style reference degrades to
    "not a heading", never raises; `python-docx` itself already falls back
    to its own "Normal" style for a `w:pStyle` referencing an undefined
    style, so this rarely needs to matter)."""
    try:
        style = paragraph.style
        style_name = style.name if style is not None else None
    except Exception:  # noqa: BLE001 - a malformed style part degrades to
        # "not a heading" like every other lookup here, never raised.
        style_name = None
    if style_name:
        match = _HEADING_STYLE_RE.match(style_name.strip())
        if match:
            return int(match.group(1))
    try:
        paragraph_properties = paragraph._p.pPr  # noqa: SLF001 - python-docx
        # exposes no public API for `w:outlineLvl`; this is the documented
        # escape hatch every python-docx-based tool uses for the handful of
        # properties the high-level API doesn't wrap.
        outline = paragraph_properties.outlineLvl if paragraph_properties is not None else None
    except Exception:  # noqa: BLE001 - degrades to "not a heading"
        outline = None
    # ECMA-376: ``w:outlineLvl`` values 0-8 are outline levels 1-9; the
    # value 9 explicitly means "body text, no outline level" and must not
    # read as a level-10 heading.
    if outline is not None and outline.val is not None and 0 <= int(outline.val) <= 8:
        return int(outline.val) + 1
    return None


class _BodyResult:
    """The one pass over a document's body builds all
    three at once — mirrors `html.py`'s `_Extractor`, one paragraph-indexed
    pass producing `text` plus paragraph-indexed `locators`/`sections`
    together, so they can never drift out of sync with each other."""

    __slots__ = ("paragraphs", "locators", "sections", "first_heading", "holds_unread_text")

    def __init__(self) -> None:
        self.paragraphs: list[str] = []
        self.locators: list[LocatorEntry] = []
        self.sections: list[SectionEntry] = []
        self.first_heading: str | None = None
        self.holds_unread_text = False


def _build_body(
    document: _DocxDocumentType,
    *,
    extract_headings: bool,
    heading_separator: str,
    extract_tables: bool,
) -> _BodyResult:
    result = _BodyResult()
    heading_stack: list[tuple[int, str]] = []
    table_bytes = 0
    body = document.element.body
    if body is None:
        raise ValueError("the document part has no w:body")

    def commit(text: str) -> int | None:
        text = sanitize_paragraph_text(text)
        if not text:
            return None
        index = len(result.paragraphs)
        result.paragraphs.append(text)
        return index

    def handle_heading(text: str, level: int) -> None:
        label = text.strip()
        index = commit(text)
        if index is None:
            return
        if not extract_headings:
            # Disabled heading extraction must mean "as if this document had
            # no headings" for title derivation too (matching
            # TextFileConnector/PdfConnector/PptxConnector), not merely "no
            # SectionEntry" — first_heading feeds `_document_title` below.
            return
        if result.first_heading is None:
            result.first_heading = label
        while heading_stack and heading_stack[-1][0] >= level:
            heading_stack.pop()
        heading_stack.append((level, label))
        breadcrumb = fit_breadcrumb(
            [crumb for _, crumb in heading_stack],
            separator=heading_separator,
            max_bytes=MAX_SECTION_BYTES,
        )
        if breadcrumb is not None:
            result.sections.append(SectionEntry(paragraph=index, section=breadcrumb))

    def handle_table(table: Any, path: list[int]) -> None:
        nonlocal table_bytes
        cell_texts: dict[Any, str] = {}
        cell_bytes: dict[Any, int] = {}
        rows_text = []
        for row_cells in _rows_as_python_docx_gives_them(table):
            for cell, _ in row_cells:
                if cell not in cell_texts:
                    text = _without_blank_inner_lines(_cell_text(cell))
                    cell_texts[cell] = text
                    cell_bytes[cell] = byte_len(text) + (3 if text else 2)
            if not any(cell_texts[cell].strip() for cell, _ in row_cells):
                continue
            table_bytes += 1 + sum(span * cell_bytes[cell] for cell, span in row_cells)
            if table_bytes > MAX_PASSAGE_BYTES:
                raise _TableTextTooLargeError(
                    f"at least {table_bytes} bytes of table text exceeds the "
                    f"{MAX_PASSAGE_BYTES}-byte passage cap"
                )
            rows_text.append(
                table_row([cell_texts[cell] for cell, span in row_cells for _ in range(span)])
            )
        if rows_text:
            index = commit("\n".join(rows_text))
            if index is not None and extract_tables:
                result.locators.append(
                    LocatorEntry(
                        paragraph=index,
                        locator=Locator(kind="table", value=".".join(map(str, path))),
                    )
                )

        # Nested tables (a table inside one of this table's own cells) each
        # become their own separate paragraph+locator, dotted under this
        # table's own path — never inlined into this table's one paragraph
        # of text (§7.3: a table's position must stay distinguishable from
        # its container's). A horizontally-merged cell is repeated verbatim
        # across every column position it spans (the same simplification
        # `_handle_table` above accepts for row text); `cell_texts` holds
        # each cell once, in the order the rows first give it, so a merged
        # cell's own nested table isn't walked — and counted — more than
        # once.
        nested_index = 0
        for cell in cell_texts:
            for nested in _shown(cell, _TBL_TAG):
                nested_index += 1
                handle_table(nested, [*path, nested_index])

    table_counter = 0
    for item in _shown(body, _P_TAG, _TBL_TAG):
        if item.tag == _P_TAG:
            level = _heading_level(_DocxParagraph(item, document))
            text = _paragraph_text(item)
            if level is not None:
                handle_heading(text, level)
            else:
                commit(text)
        else:
            table_counter += 1
            handle_table(item, [table_counter])

    result.holds_unread_text = _holds_text_the_walk_does_not_read(body)
    return result


def _marker_kinds(document: _DocxDocumentType) -> list[str]:
    tags = dict(_PARTIAL_CONTENT_MARKERS)
    found = {tags[element.tag] for element in document.element.iter(*tags)}
    return [name for _, name in _PARTIAL_CONTENT_MARKERS if name in found]


def _partial_extraction_message(kinds: list[str]) -> str | None:
    if not kinds:
        return None
    return f"{', '.join(kinds)} content is present but not extracted by this connector"


def _document_title(document: _DocxDocumentType, first_heading: str | None) -> str | None:
    try:
        title = document.core_properties.title
    except Exception:  # noqa: BLE001 - malformed core properties degrades
        # to "no title", never raised — the same posture
        # PdfConnector._document_title takes for a malformed `/Info`.
        title = None
    if isinstance(title, str) and title.strip():
        return title.strip()
    return first_heading


def _loaded_parts(raw: bytes) -> Iterator[tuple[str, bool]]:
    """Every part python-docx loaded from ``raw``, as ``(name, is_xml)``
    for :func:`check_loaded_parts`. It walks every relationship, so a part
    related under an ``Id`` a later relationship reuses is loaded too, then
    dropped from the relationship map ``iter_parts`` walks; the walk is
    repeated here with python-docx's own reader, and each part's class
    chosen as python-docx chooses it."""
    reader = _DocxPackageReader.from_file(io.BytesIO(raw))  # type: ignore[no-untyped-call]
    selector = _DocxPartFactory.part_class_selector
    for partname, content_type, reltype, _blob in reader.iter_sparts():
        part_class = selector(content_type, reltype) if selector is not None else None
        if part_class is None:
            part_class = _DocxPartFactory._part_cls_for(content_type)
        yield str(partname).lstrip("/"), issubclass(part_class, _DocxXmlPart)


class DocxConnector:
    """Reference connector for ``.docx`` files (issue #350).

    ``extract_headings`` (default ``True``) controls whether a detected
    heading paragraph's breadcrumb becomes a `SectionEntry` — the heading's
    own text is always kept as an ordinary paragraph in `text` either way.
    ``extract_tables`` (default ``True``) controls whether a table paragraph
    carries its `{"kind": "table"}` locator — the table's row/cell text is
    always extracted as its own paragraph either way, same posture.
    ``heading_separator`` (default ``" > "``) joins a breadcrumb's levels.
    ``max_file_bytes`` (default 64 MiB) caps the raw (compressed) file size
    checked before any parsing. ``max_decompressed_bytes`` (default 8x
    ``max_file_bytes``) separately caps the SUM of every zip entry's own
    declared uncompressed size — a small, high-ratio zip can stay well
    under ``max_file_bytes`` while still decompressing to something large
    enough to exhaust memory in ``python-docx``'s own parsing.
    """

    def __init__(
        self,
        *,
        extract_headings: bool = True,
        heading_separator: str = " > ",
        extract_tables: bool = True,
        max_file_bytes: int = _DEFAULT_MAX_FILE_BYTES,
        max_decompressed_bytes: int = _DEFAULT_MAX_DECOMPRESSED_BYTES,
    ) -> None:
        if _DocxDocument is None:
            raise ImportError(
                "DocxConnector requires python-docx — install with pip install "
                '"langchain-taguru[docx]"'
            ) from _PYTHON_DOCX_IMPORT_ERROR
        self._extract_headings = extract_headings
        self._heading_separator = heading_separator
        self._extract_tables = extract_tables
        self._max_file_bytes = max_file_bytes
        self._max_decompressed_bytes = max_decompressed_bytes

    @property
    def parser(self) -> str:
        return PARSER_NAME

    @property
    def parser_version(self) -> str:
        return PARSER_VERSION

    @property
    def parse_options_digest(self) -> str:
        """The digest :meth:`read` would stamp into
        ``fingerprint_inputs.parse_options_digest`` for THIS instance's
        effective config, computable without reading anything (ADR 0007
        §6.3, added for issue #351's connector-level checkpoint: it gates
        skipping a re-parse before ever calling :meth:`read`, which needs
        the full candidate fingerprint up front)."""
        return self._options_digest()

    def supports(self, reference: str) -> bool:
        return Path(reference).suffix.lower() in _SUPPORTED_SUFFIXES

    def _options_digest(self) -> str:
        return options_digest(
            {
                "extract_headings": self._extract_headings,
                "heading_separator": self._heading_separator,
                "extract_tables": self._extract_tables,
                "max_file_bytes": self._max_file_bytes,
                "max_decompressed_bytes": self._max_decompressed_bytes,
            }
        )

    def _fingerprint(self, raw_content_sha256: str) -> FingerprintInputs:
        return FingerprintInputs(
            raw_content_sha256=raw_content_sha256,
            parser=self.parser,
            parser_version=self.parser_version,
            parse_options_digest=self._options_digest(),
        )

    def _failure(
        self,
        *,
        source: str,
        display_name: str,
        code: DiagnosticCode,
        message: str,
        raw_content_sha256: str,
        content_type: str | None = _CONTENT_TYPE,
    ) -> ConnectorDocument:
        return ConnectorDocument(
            source=source,
            text="",
            metadata=ConnectorMetadata(
                origin_uri=source, display_name=display_name, content_type=content_type
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
            diagnostics=(Diagnostic(code=code, message=message, source=source),),
        )

    def read(self, reference: str) -> ConnectorDocument:
        # As in TextFileConnector/PdfConnector: `reference` itself is the
        # source id (ADR 0007 §6.1); `Path` is only ever used for
        # filesystem access below, never for identity.
        path = Path(reference)
        source = file_source_id(reference)
        display_name = path.name

        def failure(
            code: DiagnosticCode,
            message: str,
            raw_content_sha256: str = _EMPTY_SHA256,
            *,
            content_type: str | None = _CONTENT_TYPE,
        ) -> ConnectorDocument:
            return self._failure(
                source=source,
                display_name=display_name,
                code=code,
                message=message,
                raw_content_sha256=raw_content_sha256,
                content_type=content_type,
            )

        source_diagnostic = check_source_id(source)
        if source_diagnostic is not None:
            return failure(source_diagnostic.code, source_diagnostic.message)

        if not self.supports(reference):
            # Unlike every other failure below, the extension mismatch here
            # is affirmative evidence the file is NOT a DOCX — content_type
            # stays unclaimed (None), the same posture HtmlConnector's own
            # `_failure` takes for its own unsupported-format case, rather
            # than asserting a MIME type this connector has no basis for.
            return failure(
                "unsupported_format",
                f"unsupported extension {path.suffix!r} (only .docx)",
                content_type=None,
            )

        try:
            size = path.stat().st_size
        except OSError as error:
            return failure("unreadable", str(error))
        if size > self._max_file_bytes:
            return failure(
                "content_too_large",
                f"{size} bytes exceeds the {self._max_file_bytes}-byte file cap",
            )

        try:
            raw = path.read_bytes()
        except OSError as error:
            return failure("unreadable", str(error))
        # The raw bytes, before parsing — ADR 0007 §5's connector-native
        # checkpoint fingerprint, deliberately distinct from any hash of
        # the extracted text (§6.2).
        raw_content_sha256 = hashlib.sha256(raw).hexdigest()

        if raw.startswith(_OLE2_MAGIC):
            return failure(
                "encrypted",
                "the document requires a password this connector does not have",
                raw_content_sha256,
            )

        # Checked before python-docx ever touches the bytes: a small,
        # high-ratio zip can pass `max_file_bytes` (a cap on the COMPRESSED
        # size) and still exhaust memory decompressing during parsing. The
        # size is measured by real (bounded) decompression, not the
        # forgeable `file_size` header — see `_structure`.
        try:
            decompressed_size = decompressed_size_within(raw, self._max_decompressed_bytes)
        except UnreadableMemberError as error:
            return failure("corrupt", str(error), raw_content_sha256)
        if decompressed_size > self._max_decompressed_bytes:
            return failure(
                "content_too_large",
                f"{decompressed_size} decompressed bytes exceeds the "
                f"{self._max_decompressed_bytes}-byte decompressed-size cap",
                raw_content_sha256,
            )

        try:
            document = _DocxDocument(io.BytesIO(raw))
            # lxml under python-docx decodes and refuses parts its own
            # way; every part it parsed passes the gate both languages share
            # (issue #1171).
            check_loaded_parts(raw, _loaded_parts(raw))
            unread_kinds = _marker_kinds(document)
            body = _build_body(
                document,
                extract_headings=self._extract_headings,
                heading_separator=self._heading_separator,
                extract_tables=self._extract_tables,
            )
        except _TableTextTooLargeError as error:
            return failure("content_too_large", str(error), raw_content_sha256)
        except Exception as error:  # noqa: BLE001 - python-docx raises a
            # grab-bag of zipfile/lxml/KeyError/ValueError for a malformed
            # package, none sharing a common base — every such failure is
            # still this document's own structure failing to parse.
            return failure("corrupt", str(error), raw_content_sha256)

        if not body.paragraphs:
            return failure(
                "ocr_required",
                "no extractable text (an image-only document, or a genuinely empty one)",
                raw_content_sha256,
            )

        text = "\n\n".join(body.paragraphs)
        if byte_len(text) > MAX_PASSAGE_BYTES:
            return failure(
                "content_too_large",
                f"{byte_len(text)} bytes of extracted text exceeds the "
                f"{MAX_PASSAGE_BYTES}-byte passage cap",
                raw_content_sha256,
            )

        diagnostics: list[Diagnostic] = []
        if body.holds_unread_text:
            unread_kinds.append(_UNREAD_TEXT_KIND)
        partial_message = _partial_extraction_message(unread_kinds)
        if partial_message is not None:
            diagnostics.append(
                Diagnostic(code="partial_extraction", message=partial_message, source=source)
            )

        return ConnectorDocument(
            source=source,
            text=text,
            locators=tuple(body.locators),
            sections=tuple(body.sections),
            metadata=ConnectorMetadata(
                origin_uri=source,
                display_name=display_name,
                title=_document_title(document, body.first_heading),
                content_type=_CONTENT_TYPE,
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
            diagnostics=tuple(diagnostics),
        )
