"""A flow diagram's steps, read from the connectors glued to its shapes, as
one table paragraph (ADR 0064 §2.2–§2.6, issue #1118).

Shared by the connectors whose formats draw with DrawingML: ``xlsx.py``
passes a drawing part, ``pptx.py`` a slide part. The caller supplies the
part's bytes and the locator; this module only turns the part's XML into
text. The TypeScript twin is ``flow.ts``; the two must write the same text
for the same part.

A connector (``cxnSp``) becomes a step when it is glued at both ends
(``a:stCxn``, ``a:endCxn``), has an arrowhead in its own line properties,
and each end names one step: the glued shape's own text, or the text of the
nearest group around it holding exactly one shape with text. No geometry is
read. Every other line is counted, so the caller can name what was not read.
"""

from __future__ import annotations

import re
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from typing import Final

from .._extract import _is_unicode_whitespace
from ._structure import table_row

_MC: Final = "{http://schemas.openxmlformats.org/markup-compatibility/2006}"
_MC_ALTERNATE: Final = f"{_MC}AlternateContent"
_MC_CHOICE: Final = f"{_MC}Choice"
_MC_FALLBACK: Final = f"{_MC}Fallback"

# The shapes a connector can be glued to, and that hold an id.
_SHAPES: Final = frozenset({"sp", "pic", "grpSp", "cxnSp", "graphicFrame"})
# A shape (`sp`) drawn as a line is a line too, though it can glue nothing.
_LINE_GEOMETRIES: Final = frozenset(
    {
        "line",
        "straightConnector1",
        "bentConnector2",
        "bentConnector3",
        "bentConnector4",
        "bentConnector5",
        "curvedConnector2",
        "curvedConnector3",
        "curvedConnector4",
        "curvedConnector5",
    }
)

HEADER: Final = ("Step", "Next step")
_DELIMITER: Final = ("---", "---")
_PIPE_RE: Final = re.compile(r"(\\*)\|")
_LINE_BREAK_RE: Final = re.compile(r"\r\n|\r|\n")


@dataclass(frozen=True, slots=True)
class FlowText:
    """The paragraph (``""`` when no connector is a step, or when it would
    pass the byte cap: then ``oversized``), how many lines (connectors and
    line shapes) the part draws, and how many of them did not become a
    step. A part with no connector glued at either end counts none."""

    text: str
    lines: int
    unread: int
    oversized: bool = False


def _local(tag: object) -> str:
    return tag.rsplit("}", 1)[-1] if isinstance(tag, str) else ""


def _child(element: ET.Element, name: str) -> ET.Element | None:
    for child in element:
        if _local(child.tag) == name:
            return child
    return None


def _properties(shape: ET.Element) -> ET.Element | None:
    """A shape's `cNvPr`, under its non-visual properties (`nvSpPr`,
    `nvGrpSpPr`, …)."""
    for child in shape:
        if _local(child.tag).startswith("nv"):
            return _child(child, "cNvPr")
    return None


def _is_hidden(shape: ET.Element) -> bool:
    properties = _properties(shape)
    return properties is not None and properties.get("hidden") in ("1", "true")


def _strip(text: str) -> str:
    start, end = 0, len(text)
    while start < end and _is_unicode_whitespace(text[start]):
        start += 1
    while end > start and _is_unicode_whitespace(text[end - 1]):
        end -= 1
    return text[start:end]


# Where a line break between two characters is dropped rather than turned
# into a space: CJK punctuation, kana, ideographs and full-width forms, as
# CSS Text 3 §4.1.3 drops a break between two East Asian wide characters.
# Hangul is left out (Korean is written with spaces). Code point ranges, so
# the TypeScript twin decides the same way.
_NO_SPACE_RANGES: Final = (
    (0x3000, 0x303F),
    (0x3040, 0x30FF),
    (0x31F0, 0x31FF),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xF900, 0xFAFF),
    (0xFF00, 0xFFEF),
    (0x20000, 0x3FFFF),
)


def _no_space(char: str) -> bool:
    code = ord(char)
    return any(low <= code <= high for low, high in _NO_SPACE_RANGES)


def _name(shape: ET.Element) -> str:
    """ADR 0064 §2.4: a shape's text as a step name. Its lines (each `a:p`,
    split again at a line break, `a:br` or one inside a run) are trimmed and
    the blank ones dropped; two lines join with a space, or with nothing
    when both characters at the break are CJK. Then it is written as a
    table cell: ``|`` as ``\\|``, a backslash before it doubled."""
    body = _child(shape, "txBody")
    lines: list[str] = []
    for paragraph in body if body is not None else []:
        if _local(paragraph.tag) != "p":
            continue
        parts: list[str] = []
        for child in paragraph:
            name = _local(child.tag)
            if name in ("r", "fld"):
                run = _child(child, "t")
                parts.append((run.text or "") if run is not None else "")
            elif name == "br":
                parts.append("\n")
        for line in _LINE_BREAK_RE.split("".join(parts)):
            line = _strip(line)
            if line:
                lines.append(line)
    pieces: list[str] = []
    for index, line in enumerate(lines):
        if index and not (_no_space(lines[index - 1][-1]) and _no_space(line[0])):
            pieces.append(" ")
        pieces.append(line)
    return _PIPE_RE.sub(lambda match: match.group(1) * 2 + "\\|", "".join(pieces))


def _arrow(connector: ET.Element) -> tuple[bool, bool]:
    """Whether the connector's own line has an arrowhead at its start
    (`a:headEnd`) and at its end (`a:tailEnd`)."""
    properties = _child(connector, "spPr")
    line = _child(properties, "ln") if properties is not None else None
    if line is None:
        return False, False

    def has(name: str) -> bool:
        end = _child(line, name)
        return end is not None and (end.get("type") or "none") != "none"

    return has("headEnd"), has("tailEnd")


def _glued(connector: ET.Element) -> tuple[str | None, str | None]:
    """The ids a connector's start and end are glued to."""
    for child in connector:
        if _local(child.tag).startswith("nv"):
            inner = _child(child, "cNvCxnSpPr")
            if inner is None:
                return None, None
            start = _child(inner, "stCxn")
            end = _child(inner, "endCxn")
            return (
                start.get("id") if start is not None else None,
                end.get("id") if end is not None else None,
            )
    return None, None


class _Group:
    """A group, its parent, and its shapes with text: the first one's name
    and how many, counted to two (a group holding two or more names
    nothing, ADR 0064 §2.4). An ancestor holds every shape its descendants
    do, so its count is never below theirs."""

    __slots__ = ("parent", "first", "count", "resolved", "name")

    def __init__(self, parent: _Group | None) -> None:
        self.parent = parent
        self.first = ""
        self.count = 0
        self.resolved = False
        self.name: str | None = None

    def add(self, text: str) -> None:
        """Counts a shape with text in this group and the groups around
        it, stopping at the first already at two: each group is passed at
        most twice, so counting stays linear in the part."""
        group: _Group | None = self
        while group is not None and group.count < 2:
            if group.count == 0:
                group.first = text
            group.count += 1
            group = group.parent

    def step(self) -> str | None:
        """The name this group gives a textless shape inside it: its one
        text, none for two or more, or its parent's when it has none.
        Resolved once per group, iteratively, so a deep chain of groups
        costs its depth once, not once per shape."""
        chain: list[_Group] = []
        group: _Group | None = self
        while group is not None and not group.resolved and group.count == 0:
            chain.append(group)
            group = group.parent
        if group is None:
            name = None
        elif group.resolved:
            name = group.name
        else:
            name = group.first if group.count == 1 else None
            group.resolved, group.name = True, name
        for passed in chain:
            passed.resolved, passed.name = True, name
        return name


@dataclass(slots=True)
class _Shape:
    name: str
    group: _Group | None
    hidden: bool


def _row_bytes(row: tuple[str, str]) -> int:
    """The UTF-8 bytes `table_row` writes for one row."""
    return sum(len(cell.encode("utf-8")) + 3 if cell else 2 for cell in row) + 1


def flow_text(part_xml: bytes, *, max_bytes: int) -> FlowText:
    """The step paragraph ADR 0064 §2.5 defines for one drawing or slide
    part. A paragraph that would pass ``max_bytes`` is not built: its
    ``text`` is empty and ``oversized`` is set, so the caller names it as
    left out. Raises ``ET.ParseError`` for XML that does not parse."""
    root = ET.fromstring(part_xml)
    shapes: dict[str, list[_Shape]] = {}
    connectors: list[ET.Element] = []
    lines = 0
    # Walked with a stack, so nesting depth costs no recursion. Each entry
    # carries the innermost group around the element and whether it is
    # hidden or inside a hidden group.
    stack: list[tuple[ET.Element, _Group | None, bool]] = [
        (child, None, False) for child in reversed(list(root))
    ]
    while stack:
        element, group, hidden = stack.pop()
        if element.tag == _MC_ALTERNATE:
            # Office shows one alternative: the first choice, or the
            # fallback when there is none (ADR 0064 §2.1).
            choices = [child for child in element if child.tag == _MC_CHOICE]
            fallbacks = [child for child in element if child.tag == _MC_FALLBACK]
            stack.extend(
                (child, group, hidden)
                for chosen in (choices or fallbacks)[:1]
                for child in reversed(list(chosen))
            )
            continue
        name = _local(element.tag)
        if name not in _SHAPES:
            stack.extend((child, group, hidden) for child in reversed(list(element)))
            continue
        hidden = hidden or _is_hidden(element)
        properties = _properties(element)
        shape_id = properties.get("id") if properties is not None else None
        text = _name(element) if name == "sp" and not hidden else ""
        if shape_id is not None:
            shapes.setdefault(shape_id, []).append(_Shape(text, group, hidden))
        if text and group is not None:
            group.add(text)
        if name == "grpSp":
            inner = _Group(group)
            stack.extend((child, inner, hidden) for child in reversed(list(element)))
        elif hidden:
            continue
        elif name == "cxnSp":
            lines += 1
            connectors.append(element)
        elif name == "sp":
            properties_element = _child(element, "spPr")
            geometry = (
                _child(properties_element, "prstGeom") if properties_element is not None else None
            )
            if geometry is not None and geometry.get("prst") in _LINE_GEOMETRIES:
                lines += 1

    def step(shape_id: str) -> str | None:
        """ADR 0064 §2.4: the name an end glued to ``shape_id`` gives."""
        found = shapes.get(shape_id)
        if found is None or len(found) != 1 or found[0].hidden:
            return None
        shape = found[0]
        if shape.name:
            return shape.name
        return shape.group.step() if shape.group is not None else None

    rows: list[tuple[str, str]] = []
    seen: set[tuple[str, str]] = set()
    read = 0
    size = len(table_row(HEADER).encode("utf-8")) + len(table_row(_DELIMITER)) + 1
    oversized = False
    for connector in connectors:
        head, tail = _arrow(connector)
        start_id, end_id = _glued(connector)
        if not (head or tail) or start_id is None or end_id is None:
            continue
        start, end = step(start_id), step(end_id)
        # An end pair naming one step (a frame glued to its own label) is
        # not a step either.
        if start is None or end is None or start == end:
            continue
        read += 1
        pairs = ([(start, end)] if tail else []) + ([(end, start)] if head else [])
        for pair in pairs:
            if pair not in seen:
                seen.add(pair)
                rows.append(pair)
                # Counted before anything is joined: one long name glued to
                # many steps would otherwise build gigabytes to throw away.
                size += _row_bytes(pair) + 1
                oversized = oversized or size > max_bytes
    # ADR 0064 §2.6: a part where no connector is glued at either end draws
    # no flow (dividers, borders), and its lines are not counted.
    if not any(_glued(connector) != (None, None) for connector in connectors):
        lines = 0
    text = ""
    if rows and not oversized:
        text = "\n".join(
            [table_row(HEADER), table_row(_DELIMITER), *(table_row(row) for row in rows)]
        )
    return FlowText(text=text, lines=lines, unread=lines - read, oversized=oversized)
