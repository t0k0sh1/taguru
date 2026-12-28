"""The PPTX connector (ADR 0007 §5/§7/§8/§10, issue #352): ``.pptx`` files
into :class:`~taguru_langchain.ingest_connectors.document.ConnectorDocument`,
preserving slide number, slide title, and speaker notes.

``python-pptx`` is kept behind a new optional ``pptx`` extra (ADR 0007
§3/§4's packaging decision, the same one ``pdf.py``/``docx.py`` already
apply to ``pypdf``/``python-docx``) — no dependency forced on a caller who
never ingests PPTX.

A slide's shapes are walked in ``slide.shapes``'s own order (the slide
part's XML document order — the same "trust the format's own structure,
never re-sort by position" posture ``docx.py``'s ``iter_inner_content()``
walk already takes), recursing into a group shape's own nested shapes. Of
an ``mc:AlternateContent`` in a slide's or a group's shape tree, the shapes
of the one alternative PowerPoint shows are read in its place: the first
choice, or the fallback when there is none (issue #1307). Each
non-empty paragraph in a text-frame shape becomes its own paragraph in
``text`` — the same one-``<a:p>``-per-paragraph granularity ``docx.py``
keeps for ``<w:p>`` — and a table becomes exactly ONE paragraph, its rows
joined with ``\\n``, each row ``| a | b |`` (``table_row``), the same convention ``docx.py``
already uses for a ``<w:tbl>``.

ADR 0007 §7.2 allows at most one locator per paragraph; this connector
spends that budget distinguishing a slide's own body (including its
table(s)) from its speaker notes, rather than — as ``docx.py`` does for its
own, page-less format — distinguishing a table from ordinary body text.
Every body paragraph on slide N (an ordinary text-frame paragraph or a
table) carries ``{"kind": "slide", "value": "N"}``; a slide's speaker notes
are read as their own paragraph(s), each carrying
``{"kind": "speaker_notes", "value": "N"}`` (ADR 0007 §7.3: "never folded
into the paragraph next to it") — appended immediately after that slide's
own body paragraphs, never interleaved with the next slide's. A slide's
title placeholder is read like any other text-frame shape (its text stays
an ordinary body paragraph, carrying the same ``slide`` locator as
everything else on that slide) and, additionally, becomes a
:class:`~.document.SectionEntry` anchored at its own first paragraph — the
same "prose heading, unchanged meaning" ADR 0007 §7.1 keeps `section` to.

No OCR engine, no rasterizer: a presentation left with no extractable text
after the walk (e.g. an image-only deck) degrades to `ocr_required` with
empty text — the same code, and the same "not literally a scan" posture,
``docx.py``/``html.py`` already apply to their own all-image/
boilerplate-only documents. Wiring an external OCR adapter (§10, issue
#352's own other half) to THIS connector is left for a future issue —
:mod:`.ocr` defines the interface generically enough (keyed on
:class:`~taguru.Locator`, not on any one format) for a future connector to
adopt it without a shape change; only ``pdf.py`` calls out to one today.
Encrypted (password-protected) PPTX files use the same MS-OFFCRYPTO
OLE2/CFB container every other Office format does, recognized by its own
magic bytes and reported `encrypted` before ever handing the bytes to
``python-pptx``, the same posture ``docx.py`` already takes.

A chart's own data lives in a separate ``chartN.xml`` part, which this
connector opens and turns into one table-shaped paragraph carrying the
slide's ``slide`` locator (ADR 0059, issue #1117; see :mod:`._chart`) — a
chart that cannot be read, or whose rows pass ``max_chart_rows``, is named
in `partial_extraction` instead of failing the deck. The arrowed connectors
glued to two steps on a slide become one ``| Step | Next step |`` paragraph
after its body (ADR 0064; see :mod:`._flow`), read from the slide part's
XML since ``python-pptx`` does not expose a connector's glued shapes. A
SmartArt diagram's
own text lives in a separate diagram data part, and an embedded/linked OLE
object's content is opaque entirely — neither reachable through this
connector's own shape walk. A slide referencing either is named in a
single `partial_extraction` diagnostic rather than silently
short-changed, the same "structurally present but not walked" posture
``docx.py`` already takes for footnote/endnote/comment/text-box content. A
picture's own visual content (including any text baked into the image
itself) is simply not text this connector — or any connector short of an
OCR adapter — can read; a picture-only slide contributes no paragraphs of
its own, the same silent-omission posture ``docx.py`` already takes for an
image.

``.ppt`` (legacy binary) and ``.pptm`` (macro-enabled) are both
`unsupported_format` — only the plain ``.pptx`` OOXML format is read.
"""

from __future__ import annotations

import hashlib
import io
import xml.etree.ElementTree as ET
from collections import Counter
from collections.abc import Callable, Iterable, Iterator
from pathlib import Path
from typing import Any, Final

from taguru import Locator

try:
    from pptx import Presentation as _Presentation
    from pptx.enum.shapes import PP_PLACEHOLDER as _PP_PLACEHOLDER
    from pptx.exc import InvalidXmlError as _InvalidXmlError
    from pptx.opc.package import PartFactory as _PptxPartFactory
    from pptx.opc.package import XmlPart as _PptxXmlPart
    from pptx.opc.package import _PackageLoader as _PptxPackageLoader
    from pptx.presentation import Presentation as _PresentationType
    from pptx.shapes.group import GroupShape as _GroupShape
    from pptx.slide import Slide as _Slide
except ImportError as _python_pptx_import_error:  # pragma: no cover - exercised only
    # without python-pptx installed
    _Presentation = None  # type: ignore[assignment]
    _PP_PLACEHOLDER = None  # type: ignore[assignment, misc]
    _PptxXmlPart = None  # type: ignore[assignment, misc]
    _PptxPartFactory = None  # type: ignore[assignment, misc]
    _PptxPackageLoader = None  # type: ignore[assignment, misc]
    _PresentationType = None  # type: ignore[assignment, misc]
    _GroupShape = None  # type: ignore[assignment, misc]
    _Slide = None  # type: ignore[assignment, misc]

    class _InvalidXmlError(Exception):  # type: ignore[no-redef]
        pass

    _PYTHON_PPTX_IMPORT_ERROR: ImportError | None = _python_pptx_import_error
else:
    _PYTHON_PPTX_IMPORT_ERROR = None

from .._extract import MAX_PASSAGE_BYTES
from ._chart import DEFAULT_MAX_CHART_ROWS, chart_text
from ._flow import flow_text
from ._structure import (
    UnreadableMemberError,
    XmlTextError,
    byte_len,
    check_loaded_parts,
    decompressed_size_within,
    sanitize_paragraph_text,
    table_row,
    xml_text,
)
from ._wrappers import MC_ALTERNATE_CONTENT, shown_alternative, shown_children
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

PARSER_NAME: Final = "taguru-pptx-connector"
# 1.1.0: charts become table-shaped paragraphs (ADR 0059).
# 1.2.0: unread content (charts not walked, SmartArt, embedded objects) is
# found by namespace, whatever prefix a slide binds it to (issue #1122).
# 1.3.0: a chart frame the walk reached counts by the chart reference it
# reads, not as one chart, so a frame with none no longer hides an unread
# chart (issue #1124).
# 1.4.0: blank lines and a paragraph's edges are judged by Unicode's
# White_Space, as the paragraph splitter judges them (PR #1163).
# 1.5.0: connectors glued to two steps become a flow paragraph (ADR 0064).
# 1.6.0: every part passes the XML gate both languages share: a DTD, an
# encoding other than UTF-8 or UTF-16, a declaration its bytes disagree
# with or a character XML forbids makes it corrupt (ADR 0065).
# 1.7.0: a chart part that is not well-formed XML makes the deck corrupt
# under any content type, not only one python-pptx parses (issue #1178).
# 1.8.0: a package whose central directory, a member's local header, size or
# CRC-32 contradict each other is corrupt, as the TypeScript twin refuses it,
# also when the member is one no parser reads (issue #1306).
# 1.9.0: a shape inside `mc:AlternateContent` in a slide's, a group's or the
# notes' shape tree is read, from the one alternative PowerPoint shows (issue
# #1307).
PARSER_VERSION: Final = "1.9.0"

_SUPPORTED_SUFFIXES: Final = frozenset({".pptx"})
_CHART_RELATIONSHIP_SUFFIX: Final = "/chart"
_CONTENT_TYPE: Final = "application/vnd.openxmlformats-officedocument.presentationml.presentation"

# The raw-file cap, checked before any parsing — same two-cap shape
# PdfConnector/DocxConnector use for the same reason: markup/XML overhead
# means a large-but-sparse deck can stay well under the extracted-text cap,
# and a heavily-styled small deck's raw bytes can still exceed a naive
# per-file cap.
_DEFAULT_MAX_FILE_BYTES: Final = 64 * 1024 * 1024

# `max_file_bytes` bounds only the COMPRESSED size of the zip a .pptx
# actually is; a small, high-ratio zip can still decompress to something
# large enough to exhaust memory in python-pptx's own parsing. 8x the
# default raw-file cap — the same multiplier `docx.py` uses for the same
# reason — is generous enough for any legitimate deck's own XML/markup
# expansion ratio while still bounding the worst case a hostile file could
# demand.
_DEFAULT_MAX_DECOMPRESSED_BYTES: Final = 8 * _DEFAULT_MAX_FILE_BYTES

# MS-OFFCRYPTO password-protected Office documents (including .pptx) are
# re-packaged as a whole OLE2/Compound File Binary container, not a zip —
# this is that container format's own magic number, the same one
# `docx.py` already checks for the same reason. Checked BEFORE any zip/XML
# parsing is attempted, so a password-protected file is reported
# `encrypted` rather than falling through to python-pptx's own zip-open
# failure and being misreported as `corrupt`.
_OLE2_MAGIC: Final = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"

# Content this connector's own shape walk cannot reach at all — named in a
# single `partial_extraction` diagnostic rather than silently omitted.
# Every marker is an element looked up by namespace in the slides the walk
# read (issue #1122), whatever prefix the slide binds it to: a chart's own
# data lives in a separate `chartN.xml` part; a SmartArt diagram's own text
# lives in a separate diagram data part (`dgm:relIds` is the reference
# PowerPoint itself leaves in the slide, pointing at it); an
# embedded/linked OLE object's content is opaque to this connector
# entirely. With chart extraction on (ADR 0059), charts are read, so
# `chart` is named only for references the shape walk never reached.
_CHART_REFERENCE_TAG: Final = "{http://schemas.openxmlformats.org/drawingml/2006/chart}chart"
_PARTIAL_CONTENT_MARKERS: Final = (
    (_CHART_REFERENCE_TAG, "chart"),
    ("{http://schemas.openxmlformats.org/drawingml/2006/diagram}relIds", "SmartArt diagram"),
    ("{http://schemas.openxmlformats.org/presentationml/2006/main}oleObj", "embedded object"),
)

_P_NS: Final = "http://schemas.openxmlformats.org/presentationml/2006/main"
_GROUP_TAG: Final = f"{{{_P_NS}}}grpSp"
# python-pptx's own `_shape_tags` but for `p:contentPart` (ink): it has no
# shape class for one and fails the deck on it, where the TypeScript twin
# and PowerPoint's own `mc:Fallback` picture read on.
_SHAPE_TAGS: Final = frozenset(
    f"{{{_P_NS}}}{name}" for name in ("sp", "grpSp", "graphicFrame", "cxnSp", "pic")
)

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()


def _shown_alternative_holder(alternate_content: Any) -> Iterable[Any]:
    shown = shown_alternative(alternate_content)
    return () if shown is None else (shown,)


def _shown_shape_elements(shape_tree: Any) -> Iterator[Any]:
    """The shape elements of a ``p:spTree`` or ``p:grpSp`` in document
    order, as ``python-pptx``'s ``iter_shape_elms`` gives them, with those
    of the one alternative PowerPoint shows in the place of an
    ``mc:AlternateContent`` (issue #1307)."""
    return shown_children(
        shape_tree, _SHAPE_TAGS, (MC_ALTERNATE_CONTENT,), _shown_alternative_holder
    )


def _markers_in_alternatives_not_shown(shape_tree: Any, tags: Iterable[str]) -> Counter[str]:
    found: Counter[str] = Counter()
    pending = [shape_tree]
    while pending:
        for child in pending.pop().iterchildren(_GROUP_TAG, MC_ALTERNATE_CONTENT):
            if child.tag == _GROUP_TAG:
                pending.append(child)
                continue
            found.update(element.tag for element in child.iter(*tags))
            shown = shown_alternative(child)
            if shown is not None:
                found.subtract(element.tag for element in shown.iter(*tags))
                pending.append(shown)
    return found


class _BodyResult:
    """The one pass over every slide builds all three at once — mirrors
    `docx.py`'s own `_BodyResult`, one paragraph-indexed pass producing
    `text` plus paragraph-indexed `locators`/`sections` together, so they
    can never drift out of sync with each other."""

    __slots__ = (
        "paragraphs",
        "locators",
        "sections",
        "first_title",
        "chart_issues",
        "chart_paragraphs",
        "chart_refs_walked",
    )

    def __init__(self) -> None:
        self.paragraphs: list[str] = []
        self.locators: list[LocatorEntry] = []
        self.sections: list[SectionEntry] = []
        self.first_title: str | None = None
        # One `partial_extraction` part per chart that failed or was cut
        # (ADR 0059 §2.6/§2.7), in walk order.
        self.chart_issues: list[str] = []
        # Each committed chart paragraph's index and diagnostic label, so a
        # deck over the passage cap can leave charts out instead of failing
        # (ADR 0059 §2.6).
        self.chart_paragraphs: list[tuple[int, str]] = []
        # How many chart references (`c:chart` elements) the walk reached
        # and tried to read: the one right under each walked chart frame's
        # `a:graphicData`, read or not. The marker scan counts every
        # `c:chart` in the slides, so any excess is a reference never read
        # (one inside `mc:AlternateContent` below a frame's `a:graphicData`,
        # say).
        # Counting frames instead would let a frame with no reference cancel
        # out an unread one (issue #1124).
        self.chart_refs_walked = 0


def _handle_table(shape: object, commit: Callable[[str], int | None]) -> None:
    # `shape.table`: python-pptx dispatches a shape's runtime class by its
    # actual content (text, table, picture, chart, ...) — a content
    # placeholder holding a table becomes one of several table-capable
    # classes (`GraphicFrame`, `TablePlaceholder`, `PlaceholderGraphicFrame`
    # depending on how it was authored), none a stable common ancestor a
    # static isinstance check could narrow to. `has_table` is the library's
    # own documented duck-typed guard for exactly this, checked by the
    # caller before this function is ever called.
    table = shape.table  # type: ignore[attr-defined]
    rows_text = []
    for row in table.rows:
        cells = [cell.text for cell in row.cells]
        if any(cell.strip() for cell in cells):
            rows_text.append(table_row(cells))
    if rows_text:
        commit("\n".join(rows_text))


class _MalformedChartError(Exception):
    """A chart part fails the shared XML gate or is not well-formed XML.
    Not a ``ValueError``, as :class:`XmlTextError` is, so it passes
    `_handle_chart`'s per-chart handler and fails the deck."""


def _handle_chart(
    shape: object,
    label: str,
    max_chart_rows: int,
    result: _BodyResult,
    commit: Callable[[str], int | None],
) -> None:
    # `shape.chart_part`: the same duck-typed dispatch `_handle_table`'s
    # own comment explains; `has_chart` is the caller's guard. A dangling
    # relationship, a relationship that is not a chart relationship, or a
    # well-formed part that is not a chart fails only this chart (ADR 0059
    # §2.7); a part that is not well-formed fails the deck. python-pptx
    # follows the rId whatever the relationship's type, so the type is
    # checked here, as the TypeScript twin does. A
    # `c:chart` with no `r:id` raises python-pptx's `InvalidXmlError`.
    try:
        r_id = shape._element.chart_rId  # type: ignore[attr-defined]
        if not shape.part.rels[r_id].reltype.endswith(_CHART_RELATIONSHIP_SUFFIX):  # type: ignore[attr-defined]
            raise ValueError("not a chart relationship")
        chart_part = shape.chart_part  # type: ignore[attr-defined]
        blob = chart_part.blob
        # A chart part under a content type python-pptx does not register
        # loads as a plain part, unparsed and skipped by
        # `check_loaded_parts`, yet its bytes are parsed here. The shared
        # gate's refusal (issue #1171) and XML that is not well-formed
        # (issue #1178) fail the deck, as python-pptx's own parse does for
        # a registered chart and the TypeScript twin's does for any.
        name = str(chart_part.partname).lstrip("/")
        try:
            xml_text(blob)
            chart = chart_text(blob, max_rows=max_chart_rows)
        except XmlTextError as error:
            raise _MalformedChartError(f"part {name} {error}") from None
        except ET.ParseError as error:
            raise _MalformedChartError(f"part {name} is not well-formed XML: {error}") from None
    except (KeyError, ValueError, ET.ParseError, _InvalidXmlError):
        result.chart_issues.append(f"{label} could not be read")
        return
    index = commit(chart.text)
    if index is None:
        # A chart whose caches hold no text (a reference with no cached
        # points, or no `c:chart` at all) would otherwise vanish: with
        # chart extraction on, the marker scan no longer names charts.
        result.chart_issues.append(f"{label} has no readable data")
        return
    result.chart_paragraphs.append((index, label))
    if chart.truncated:
        result.chart_issues.append(
            f"{label} truncated to {chart.kept_rows} of {chart.total_rows} rows"
        )


def _notes_text_frame(notes_slide: Any) -> Any | None:
    """As python-pptx's ``NotesSlide.notes_text_frame``: the text frame of
    the first body placeholder in the notes' shape tree."""
    placeholders = notes_slide.placeholders
    for element in _shown_shape_elements(notes_slide.element.spTree):
        if element.has_ph_elm:
            placeholder = placeholders._shape_factory(element)
            if placeholder.placeholder_format.type == _PP_PLACEHOLDER.BODY:
                return placeholder.text_frame
    return None


def _build_slide(
    slide: _Slide,
    slide_number: int,
    result: _BodyResult,
    *,
    extract_titles: bool,
    extract_speaker_notes: bool,
    extract_tables: bool,
    extract_charts: bool,
    extract_flows: bool,
    max_chart_rows: int,
) -> None:
    body_locator = Locator(kind="slide", value=str(slide_number))
    shape_tree = slide.element.spTree

    def commit(text: str, locator: Locator) -> int | None:
        clean = sanitize_paragraph_text(text)
        if not clean:
            return None
        index = len(result.paragraphs)
        result.paragraphs.append(clean)
        result.locators.append(LocatorEntry(paragraph=index, locator=locator))
        return index

    # As python-pptx's `SlideShapes.title`: the first placeholder among the
    # shapes right in the slide's shape tree whose `idx` is 0. The element, not a shape built
    # around it, is what the walk below compares against.
    title_element = None
    try:
        if extract_titles:
            title_element = next(
                (
                    element
                    for element in _shown_shape_elements(shape_tree)
                    if element.has_ph_elm and element.ph_idx == 0
                ),
                None,
            )
    except Exception:  # noqa: BLE001 - a malformed layout reference degrades
        # to "no title", never raised — the same posture
        # DocxConnector._document_title takes for a malformed core
        # properties part.
        title_element = None

    title_index: int | None = None
    title_label: str | None = None
    # Charts counted in walk order, so a diagnostic names which chart on
    # the slide failed or was cut (`chart 2 on slide 1`).
    chart_count = 0

    def handle_shape(shape: object) -> None:
        nonlocal title_index, title_label, chart_count
        if isinstance(shape, _GroupShape):
            group_shapes = shape.shapes
            for element in _shown_shape_elements(shape.element):
                handle_shape(group_shapes._shape_factory(element))
            return
        if extract_tables and getattr(shape, "has_table", False):
            _handle_table(shape, lambda text: commit(text, body_locator))
            return
        if extract_charts and getattr(shape, "has_chart", False):
            chart_count += 1
            # The one reference `_handle_chart` reads (python-pptx's
            # `chart_rId`, a `c:chart` right under `a:graphicData`), or none.
            element = shape.element  # type: ignore[attr-defined]
            if element.xpath("./a:graphic/a:graphicData/c:chart"):
                result.chart_refs_walked += 1
            _handle_chart(
                shape,
                f"chart {chart_count} on slide {slide_number}",
                max_chart_rows,
                result,
                lambda text: commit(text, body_locator),
            )
            return
        if not getattr(shape, "has_text_frame", False):
            return
        is_title = title_element is not None and getattr(shape, "element", None) is title_element
        # `shape.text_frame`: same duck-typed dispatch `_handle_table`'s own
        # comment explains, for the text-carrying case instead of the
        # table-carrying one — `has_text_frame` is the caller's (this
        # function's own) guard for it, checked immediately above.
        text_frame = shape.text_frame  # type: ignore[attr-defined]
        for paragraph in text_frame.paragraphs:
            index = commit(paragraph.text, body_locator)
            if index is None:
                continue
            if is_title and title_index is None:
                # The committed (sanitized) paragraph text, not the raw
                # `paragraph.text` — `sanitize_paragraph_text` can collapse
                # an interior blank-line run, and the section label must
                # match what `result.paragraphs[index]` actually holds.
                label = result.paragraphs[index]
                if byte_len(label) <= MAX_SECTION_BYTES:
                    title_index = index
                    title_label = label

    slide_shapes = slide.shapes
    for element in _shown_shape_elements(shape_tree):
        handle_shape(slide_shapes._shape_factory(element))

    if extract_flows:
        # ADR 0064 §2.5: the slide's flow steps, after its body and before
        # its notes. python-pptx cannot say what a connector is glued to,
        # so the slide part's own XML is read; it parsed when the deck did.
        flow = flow_text(slide.part.blob, max_bytes=MAX_PASSAGE_BYTES)
        index = commit(flow.text, body_locator)
        if flow.oversized:
            result.chart_issues.append(
                f"flow on slide {slide_number} left out: the deck's text is over the "
                f"{MAX_PASSAGE_BYTES}-byte passage cap"
            )
        if index is not None:
            result.chart_paragraphs.append((index, f"flow on slide {slide_number}"))
        if flow.unread:
            result.chart_issues.append(
                f"{flow.unread} of {flow.lines} line(s) on slide {slide_number} "
                "not read as flow steps"
            )

    if title_index is not None and title_label is not None:
        result.sections.append(SectionEntry(paragraph=title_index, section=title_label))
        if result.first_title is None:
            result.first_title = title_label

    if not extract_speaker_notes:
        return
    try:
        has_notes = slide.has_notes_slide
    except Exception:  # noqa: BLE001 - a malformed notes relationship
        # degrades to "no notes", never raised.
        has_notes = False
    if not has_notes:
        return
    try:
        notes_text_frame = _notes_text_frame(slide.notes_slide)
    except Exception:  # noqa: BLE001 - a malformed notes part degrades to
        # "no notes", never raised.
        notes_text_frame = None
    if notes_text_frame is None:
        return
    notes_locator = Locator(kind="speaker_notes", value=str(slide_number))
    for paragraph in notes_text_frame.paragraphs:
        commit(paragraph.text, notes_locator)


def _build_presentation(
    presentation: _PresentationType,
    *,
    extract_titles: bool,
    extract_speaker_notes: bool,
    extract_tables: bool,
    extract_charts: bool,
    extract_flows: bool,
    max_chart_rows: int,
) -> _BodyResult:
    result = _BodyResult()
    for index, slide in enumerate(presentation.slides):
        _build_slide(
            slide,
            index + 1,
            result,
            extract_titles=extract_titles,
            extract_speaker_notes=extract_speaker_notes,
            extract_tables=extract_tables,
            extract_charts=extract_charts,
            extract_flows=extract_flows,
            max_chart_rows=max_chart_rows,
        )
    return result


def _leave_out_charts_over_the_passage_cap(body: _BodyResult) -> None:
    """Leaves chart paragraphs out, largest first, until the deck's text fits
    ``MAX_PASSAGE_BYTES`` (ADR 0059 §2.6). ``max_chart_rows`` bounds rows,
    not series or bytes, so charts alone could push a deck that used to read
    fine into ``content_too_large``. Each chart left out is named in
    ``partial_extraction``; locators and sections are renumbered."""
    sizes = [byte_len(p) for p in body.paragraphs]
    count = len(sizes)
    total = sum(sizes) + 2 * max(count - 1, 0)
    if total <= MAX_PASSAGE_BYTES:
        return
    left_out: dict[int, str] = {}
    for index, label in sorted(body.chart_paragraphs, key=lambda e: (-sizes[e[0]], e[0])):
        if total <= MAX_PASSAGE_BYTES:
            break
        left_out[index] = label
        total -= sizes[index] + (2 if count > 1 else 0)
        count -= 1
    if not left_out:
        return
    new_index: dict[int, int] = {}
    paragraphs: list[str] = []
    for index, paragraph in enumerate(body.paragraphs):
        if index not in left_out:
            new_index[index] = len(paragraphs)
            paragraphs.append(paragraph)
    body.paragraphs = paragraphs
    body.locators = [
        LocatorEntry(paragraph=new_index[e.paragraph], locator=e.locator)
        for e in body.locators
        if e.paragraph in new_index
    ]
    body.sections = [
        SectionEntry(paragraph=new_index[e.paragraph], section=e.section)
        for e in body.sections
        if e.paragraph in new_index
    ]
    body.chart_paragraphs = [
        (new_index[i], label) for i, label in body.chart_paragraphs if i in new_index
    ]
    body.chart_issues.extend(
        f"{left_out[i]} left out: the deck's text is over the {MAX_PASSAGE_BYTES}-byte passage cap"
        for i in sorted(left_out)
    )


def _partial_extraction_message(
    presentation: _PresentationType,
    *,
    extract_charts: bool,
    chart_refs_walked: int,
    chart_issues: list[str],
) -> str | None:
    parts: list[str] = []
    marker_message = _marker_message(
        presentation, extract_charts=extract_charts, chart_refs_walked=chart_refs_walked
    )
    if marker_message is not None:
        parts.append(marker_message)
    parts.extend(chart_issues)
    return "; ".join(parts) if parts else None


def _marker_message(
    presentation: _PresentationType, *, extract_charts: bool, chart_refs_walked: int
) -> str | None:
    tags = dict(_PARTIAL_CONTENT_MARKERS)
    counts = dict.fromkeys(tags.values(), 0)
    for slide in presentation.slides:
        for element in slide.element.iter(*tags):
            counts[tags[element.tag]] += 1
        not_shown = _markers_in_alternatives_not_shown(slide.element.spTree, tags)
        for tag, count in not_shown.items():
            counts[tags[tag]] -= count
    # With chart extraction on, `chart` is named only when the slides hold
    # more chart references than the walked chart frames do: a reference
    # inside `mc:AlternateContent` below a frame's `a:graphicData`, which the
    # walk does not enter, still gets named.
    kinds = [
        name
        for _, name in _PARTIAL_CONTENT_MARKERS
        if counts[name] > (chart_refs_walked if extract_charts and name == "chart" else 0)
    ]
    if not kinds:
        return None
    return f"{', '.join(kinds)} content is present but not extracted by this connector"


def _document_title(presentation: _PresentationType, first_slide_title: str | None) -> str | None:
    try:
        title = presentation.core_properties.title
    except Exception:  # noqa: BLE001 - malformed core properties degrades
        # to "no title", never raised — the same posture
        # DocxConnector._document_title takes for a malformed `/Info`.
        title = None
    if isinstance(title, str) and title.strip():
        return title.strip()
    return first_slide_title


def _loaded_parts(raw: bytes, package: object) -> Iterator[tuple[str, bool]]:
    """Every part python-pptx loaded from ``raw``, as ``(name, is_xml)``
    for :func:`check_loaded_parts`. It walks every relationship, so a part
    related under an ``Id`` a later relationship reuses is loaded too, then
    dropped from the relationship map ``iter_parts`` walks; the walk is
    repeated here with python-pptx's own loader, which reads only the
    relationships and content types, and each part's class chosen as
    python-pptx chooses it."""
    loader = _PptxPackageLoader(io.BytesIO(raw), package)  # type: ignore[arg-type]
    reader = loader._package_reader
    content_types = loader._content_types
    for partname in loader._xml_rels:
        # The same filter python-pptx's loader applies before it loads a part.
        if partname == "/" or partname not in reader:  # type: ignore[comparison-overlap]
            continue
        part_class = _PptxPartFactory._part_cls_for(content_types[partname])
        yield str(partname).lstrip("/"), issubclass(part_class, _PptxXmlPart)


class PptxConnector:
    """Reference connector for ``.pptx`` files (issue #352).

    ``extract_titles`` (default ``True``) controls whether a slide's title
    placeholder becomes a `SectionEntry` — the title's own text is always
    kept as an ordinary body paragraph in `text` either way.
    ``extract_speaker_notes`` (default ``True``) controls whether a slide's
    speaker notes are read at all; when ``False``, notes content is
    skipped entirely rather than folded into the slide's own body.
    ``extract_tables`` (default ``True``) controls whether a table's row/
    cell text is extracted as its own paragraph; when ``False``, a table
    contributes nothing (never folded into a neighboring shape's text).
    ``extract_charts`` (default ``True``) controls whether a chart becomes
    its own table-shaped paragraph (ADR 0059); when ``False``, a chart is
    only named in ``partial_extraction``, as before #1117.
    ``max_chart_rows`` (default 1000) caps one chart's data rows; rows past
    it are dropped and the cut is named in ``partial_extraction``.
    ``extract_flows`` (default ``True``) reads each slide's connectors glued
    to two steps as one ``| Step | Next step |`` paragraph after the
    slide's body, and counts the lines that are not (ADR 0064); like a
    chart, it is left out first when the deck is over the passage cap.
    ``max_file_bytes`` (default 64 MiB) caps the raw (compressed) file size
    checked before any parsing. ``max_decompressed_bytes`` (default 8x
    ``max_file_bytes``) separately caps the SUM of every zip entry's own
    declared uncompressed size — a small, high-ratio zip can stay well
    under ``max_file_bytes`` while still decompressing to something large
    enough to exhaust memory in ``python-pptx``'s own parsing.
    """

    def __init__(
        self,
        *,
        extract_titles: bool = True,
        extract_speaker_notes: bool = True,
        extract_tables: bool = True,
        extract_charts: bool = True,
        max_chart_rows: int = DEFAULT_MAX_CHART_ROWS,
        max_file_bytes: int = _DEFAULT_MAX_FILE_BYTES,
        max_decompressed_bytes: int = _DEFAULT_MAX_DECOMPRESSED_BYTES,
        extract_flows: bool = True,
    ) -> None:
        if _Presentation is None:
            raise ImportError(
                "PptxConnector requires python-pptx — install with pip install "
                '"langchain-taguru[pptx]"'
            ) from _PYTHON_PPTX_IMPORT_ERROR
        self._extract_titles = extract_titles
        self._extract_speaker_notes = extract_speaker_notes
        self._extract_tables = extract_tables
        self._extract_charts = extract_charts
        self._extract_flows = extract_flows
        if isinstance(max_chart_rows, bool) or not isinstance(max_chart_rows, int):
            raise TypeError(f"max_chart_rows must be an int, not {type(max_chart_rows).__name__}")
        if max_chart_rows < 0:
            raise ValueError(f"max_chart_rows must not be negative, got {max_chart_rows}")
        self._max_chart_rows = max_chart_rows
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
                "extract_titles": self._extract_titles,
                "extract_speaker_notes": self._extract_speaker_notes,
                "extract_tables": self._extract_tables,
                "extract_charts": self._extract_charts,
                "max_chart_rows": self._max_chart_rows,
                "max_file_bytes": self._max_file_bytes,
                "max_decompressed_bytes": self._max_decompressed_bytes,
                "extract_flows": self._extract_flows,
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
        # As in TextFileConnector/PdfConnector/DocxConnector: `reference`
        # itself is the source id (ADR 0007 §6.1); `Path` is only ever
        # used for filesystem access below, never for identity.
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
            # is affirmative evidence the file is NOT a PPTX — content_type
            # stays unclaimed (None), the same posture DocxConnector's own
            # `read` takes for its own unsupported-format case.
            return failure(
                "unsupported_format",
                f"unsupported extension {path.suffix!r} (only .pptx)",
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

        # Checked before python-pptx ever touches the bytes: a small,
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
            presentation = _Presentation(io.BytesIO(raw))
            # lxml under python-pptx decodes and refuses parts its own
            # way; every part it parsed passes the gate both languages share
            # (issue #1171).
            check_loaded_parts(raw, _loaded_parts(raw, presentation.part.package))
            body = _build_presentation(
                presentation,
                extract_titles=self._extract_titles,
                extract_speaker_notes=self._extract_speaker_notes,
                extract_tables=self._extract_tables,
                extract_charts=self._extract_charts,
                extract_flows=self._extract_flows,
                max_chart_rows=self._max_chart_rows,
            )
        except Exception as error:  # noqa: BLE001 - python-pptx raises a
            # grab-bag of zipfile/lxml/KeyError/ValueError for a malformed
            # package, none sharing a common base — every such failure is
            # still this document's own structure failing to parse.
            return failure("corrupt", str(error), raw_content_sha256)

        oversized = byte_len("\n\n".join(body.paragraphs))
        _leave_out_charts_over_the_passage_cap(body)
        if not body.paragraphs and oversized > MAX_PASSAGE_BYTES:
            # Only charts, and even one alone is over the cap.
            return failure(
                "content_too_large",
                f"{oversized} bytes of extracted text exceeds the "
                f"{MAX_PASSAGE_BYTES}-byte passage cap",
                raw_content_sha256,
            )

        if not body.paragraphs:
            # A failure carries one diagnostic, so the charts that could not
            # be read or held no data are named in its message.
            return failure(
                "ocr_required",
                "; ".join(
                    [
                        "no extractable text (an image-only presentation, "
                        "or a genuinely empty one)",
                        *body.chart_issues,
                    ]
                ),
                raw_content_sha256,
            )

        text = "\n\n".join(body.paragraphs)
        if byte_len(text) > MAX_PASSAGE_BYTES:
            # The size before any chart was left out: the deck's real text.
            return failure(
                "content_too_large",
                f"{oversized} bytes of extracted text exceeds the "
                f"{MAX_PASSAGE_BYTES}-byte passage cap",
                raw_content_sha256,
            )

        diagnostics: list[Diagnostic] = []
        partial_message = _partial_extraction_message(
            presentation,
            extract_charts=self._extract_charts,
            chart_refs_walked=body.chart_refs_walked,
            chart_issues=body.chart_issues,
        )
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
                title=_document_title(presentation, body.first_title),
                content_type=_CONTENT_TYPE,
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
            diagnostics=tuple(diagnostics),
        )
