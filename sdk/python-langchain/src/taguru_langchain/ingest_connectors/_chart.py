"""A DrawingML chart part (``chartN.xml``) as one table-shaped paragraph
(ADR 0059, issue #1117).

Shared by every connector whose format stores charts as DrawingML chart parts:
``pptx.py`` and ``xlsx.py`` (ADR 0061 §2.9). The caller resolves the
chart part and supplies its bytes and the locator; this module only turns the
part's XML into text. The TypeScript twin is ``chart.ts``. The two must produce
the same text for the same bytes, so every value is the part's own cached
``c:v`` text, never a re-formatted number.

The paragraph is, in order, with empty lines left out: the chart title, each
axis title, then the data rows. The rows use the row format PPTX, DOCX and
HTML tables use (``_structure.table_row``: ``| a | b |``). When every series
has the same category labels, the series share one table (a header row of
``""`` and the series names, then one row per category). Otherwise each series
gets its own table in turn.
"""

from __future__ import annotations

import re
import xml.etree.ElementTree as ET
from bisect import bisect_right
from collections.abc import Iterable
from dataclasses import dataclass
from typing import Final

from ._structure import parse_xml, table_row

_C: Final = "{http://schemas.openxmlformats.org/drawingml/2006/chart}"
_A: Final = "{http://schemas.openxmlformats.org/drawingml/2006/main}"

CHART_GRAPHIC_DATA_URI: Final = "http://schemas.openxmlformats.org/drawingml/2006/chart"

DEFAULT_MAX_CHART_ROWS: Final = 1000

_AXIS_TAGS: Final = frozenset({f"{_C}catAx", f"{_C}valAx", f"{_C}dateAx", f"{_C}serAx"})

# The caches a category/value/name element can hold its points in, in the
# order they are looked for. A `*Ref` wraps its cache; a `*Lit` is the cache.
_POINT_CONTAINERS: Final = (
    (f"{_C}strRef", f"{_C}strCache"),
    (f"{_C}numRef", f"{_C}numCache"),
    (f"{_C}strLit", None),
    (f"{_C}numLit", None),
)


@dataclass(frozen=True)
class ChartText:
    """One chart's paragraph text, and how many data rows the row cap cut."""

    text: str
    total_rows: int
    kept_rows: int

    @property
    def truncated(self) -> bool:
        return self.kept_rows < self.total_rows


def _paragraph_text(paragraph: ET.Element) -> str:
    # Mirrors a slide paragraph's text: `a:r`/`a:fld` contribute their `a:t`,
    # `a:br` a vertical tab (PowerPoint's soft line break).
    parts: list[str] = []
    for child in paragraph:
        if child.tag in (f"{_A}r", f"{_A}fld"):
            t = child.find(f"{_A}t")
            parts.append(t.text or "" if t is not None else "")
        elif child.tag == f"{_A}br":
            parts.append("\v")
    return "".join(parts)


# An `idx` is usable when it is plain ASCII decimal digits (ASCII
# whitespace around them allowed) no larger than 2**53 - 1, the largest
# integer the TypeScript twin holds exactly. Python's `int()` alone would
# also take `1_0`, non-ASCII digits, and signs, which the twin does not.
_INDEX_RE: Final = re.compile(r"[0-9]+")
_MAX_INDEX: Final = 2**53 - 1


def _parse_index(value: str | None) -> int | None:
    if value is None:
        return None
    digits = value.strip(" \t\r\n")
    if not _INDEX_RE.fullmatch(digits):
        return None
    idx = int(digits)
    return idx if idx <= _MAX_INDEX else None


def _indexed_points(container: ET.Element) -> dict[int, str]:
    """The points a cache holds, keyed by their own ``idx``. Never a list
    sized from ``idx`` or ``c:ptCount``: both are numbers the file states,
    and a small file can state two billion (ADR 0059 §2.3)."""
    indexed: dict[int, str] = {}
    for pt in container.findall(f"{_C}pt"):
        idx = _parse_index(pt.get("idx"))
        if idx is None:
            continue
        v = pt.find(f"{_C}v")
        indexed[idx] = (v.text or "") if v is not None else ""
    return indexed


def _multi_level_points(cache: ET.Element, extra_indexes: Iterable[int] = ()) -> dict[int, str]:
    levels = [_indexed_points(level) for level in cache.findall(f"{_C}lvl")]
    if not levels:
        return {}
    # The first `c:lvl` is the innermost and is read at each index exactly.
    # An outer level holds a point only where its label starts, so each
    # outer label carries forward to the next index its level has a point
    # at (ADR 0059 §2.3). `extra_indexes` are the indexes the chart's values
    # hold a point at: a value whose index no level names still takes the
    # outer labels in force there.
    innermost = levels[0]
    outer = [(sorted(level), level) for level in reversed(levels[1:])]
    labels: dict[int, str] = {}
    for i in sorted(set(extra_indexes).union(*levels)):
        parts = []
        for keys, level in outer:
            at = bisect_right(keys, i)
            if at:
                parts.append(level[keys[at - 1]])
        parts.append(innermost.get(i, ""))
        labels[i] = " / ".join(part for part in parts if part)
    return labels


def _point_list(
    element: ET.Element | None, extra_indexes: Iterable[int] = ()
) -> dict[int, str] | None:
    """The points an element (`c:cat`, `c:val`, `c:xVal`, `c:yVal`, `c:tx`)
    holds, or ``None`` when it holds no recognized cache. ``extra_indexes``
    matters only to a multi-level category (see `_multi_level_points`)."""
    if element is None:
        return None
    multi = element.find(f"{_C}multiLvlStrRef/{_C}multiLvlStrCache")
    if multi is not None:
        return _multi_level_points(multi, extra_indexes)
    for outer, inner in _POINT_CONTAINERS:
        found = element.find(outer)
        if found is None:
            continue
        cache = found.find(inner) if inner is not None else found
        if cache is not None:
            return _indexed_points(cache)
    return None


def _joined(points: dict[int, str]) -> str:
    return " ".join(points[i] for i in sorted(points))


def _title_text(title: ET.Element | None) -> str:
    if title is None:
        return ""
    tx = title.find(f"{_C}tx")
    if tx is None:
        return ""
    rich = tx.find(f"{_C}rich")
    if rich is not None:
        return "\n".join(_paragraph_text(p) for p in rich.findall(f"{_A}p"))
    points = _point_list(tx)
    return _joined(points) if points is not None else ""


def _series_name(series: ET.Element) -> str:
    tx = series.find(f"{_C}tx")
    if tx is None:
        return ""
    points = _point_list(tx)
    if points is not None:
        return _joined(points)
    v = tx.find(f"{_C}v")
    return (v.text or "") if v is not None else ""


# The whitespace both twins treat as blank: Python's `str.strip()` and
# JavaScript's `trim()` disagree on U+0085, U+FEFF and U+001C-U+001F, so
# neither is used for the blank checks below.
_BLANK: Final = (
    " \t\n\v\f\r\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005"
    "\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
)


def _is_blank(text: str) -> bool:
    return not text.strip(_BLANK)


def _labels(points: dict[int, str]) -> dict[int, str]:
    return {i: label for i, label in points.items() if label}


@dataclass(frozen=True)
class _Block:
    """One table: its header, and the lists its rows are read from at
    ``indexes``, the indexes where some list holds a non-blank point (a row
    of nothing but blank cells is left out). Rows are built only for the
    indexes the row cap keeps, so a chart that states millions of points
    costs its points, never its rows times its series."""

    header: list[str]
    categories: dict[int, str]
    values: list[dict[int, str]]
    indexes: list[int]

    def row(self, i: int) -> list[str]:
        return [self.categories.get(i, ""), *(v.get(i, "") for v in self.values)]


def _block(header: list[str], categories: dict[int, str], values: list[dict[int, str]]) -> _Block:
    filled = {i for i, label in categories.items() if not _is_blank(label)}
    for points in values:
        filled.update(i for i, value in points.items() if not _is_blank(value))
    return _Block(header, categories, values, sorted(filled))


def chart_text(part_xml: bytes, *, max_rows: int = DEFAULT_MAX_CHART_ROWS) -> ChartText:
    """The paragraph ADR 0059 §2 defines for one chart part. Raises
    ``ET.ParseError`` for bytes that are not well-formed XML (or nest past
    the depth cap) and ``ValueError`` for XML that is not a chart part. The
    XLSX caller names either chart in ``partial_extraction``; the PPTX
    caller does so only for ``ValueError`` (ADR 0059 §2.7)."""
    root = parse_xml(part_xml)
    if root.tag != f"{_C}chartSpace":
        raise ValueError(f"not a chart part (root element {root.tag!r})")
    chart = root.find(f"{_C}chart")
    lines: list[str] = []
    if chart is None:
        return ChartText(text="", total_rows=0, kept_rows=0)
    title = _title_text(chart.find(f"{_C}title"))
    if not _is_blank(title):
        lines.append(title)
    plot_area = chart.find(f"{_C}plotArea")
    series_list: list[ET.Element] = []
    if plot_area is not None:
        for child in plot_area:
            if child.tag in _AXIS_TAGS:
                axis_title = _title_text(child.find(f"{_C}title"))
                if not _is_blank(axis_title):
                    lines.append(axis_title)
        for child in plot_area:
            if child.tag.startswith(_C) and child.tag.endswith("Chart"):
                series_list.extend(child.findall(f"{_C}ser"))

    names = [_series_name(s) for s in series_list]
    values = [
        _point_list(s.find(f"{_C}val")) or _point_list(s.find(f"{_C}yVal")) or {}
        for s in series_list
    ]
    # Each series' category element: `c:cat`, or `c:xVal` when `c:cat`
    # holds no point.
    category_elements = [
        cat if _point_list(cat := s.find(f"{_C}cat")) else s.find(f"{_C}xVal") for s in series_list
    ]
    categories = [_point_list(e) or {} for e in category_elements]

    blocks: list[_Block] = []
    if series_list:
        # A series with no categories never splits the table: it simply
        # sits under whichever labels the others share.
        # Two lists name the same categories when their non-empty labels
        # sit at the same indexes.
        labelled = [i for i, c in enumerate(categories) if _labels(c)]
        if all(_labels(categories[i]) == _labels(categories[labelled[0]]) for i in labelled):
            # The labels are read again with the values' indexes, so a value
            # at an index no category level names still takes the outer
            # labels of a multi-level category (ADR 0059 §2.3).
            common = (
                _point_list(category_elements[labelled[0]], set().union(*values)) or {}
                if labelled
                else {}
            )
            blocks.append(_block(["", *names], common, values))
        else:
            for name, element, vals in zip(names, category_elements, values, strict=True):
                blocks.append(_block(["", name], _point_list(element, vals) or {}, [vals]))

    total_rows = sum(len(block.indexes) for block in blocks)
    kept_rows = 0
    for block in blocks:
        room = max(0, max_rows - kept_rows)
        kept = block.indexes[:room]
        kept_rows += len(kept)
        # A block the cap cut entirely is left out, header and all; a
        # named series with no points still shows its name.
        if kept or (not block.indexes and not all(_is_blank(cell) for cell in block.header)):
            lines.append(table_row(block.header))
            lines.extend(table_row(block.row(i)) for i in kept)
    return ChartText(text="\n".join(lines), total_rows=total_rows, kept_rows=kept_rows)
