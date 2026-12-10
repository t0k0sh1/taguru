"""Small text/heading helpers shared by more than one connector — first
extracted out of ``html.py`` (issue #349) when ``docx.py`` (issue #350)
needed the same paragraph-sanitization and breadcrumb-fitting behavior for
its own heading hierarchy. Not a connector itself, and not part of the
protocol (`protocol.py`) — purely internal plumbing.
"""

from __future__ import annotations

import io
import json
import posixpath
import re
import xml.etree.ElementTree as ET
import zipfile
import zlib
from collections.abc import Iterable, Sequence
from typing import Final

from .._extract import _is_unicode_whitespace


def byte_len(text: str) -> int:
    return len(text.encode("utf-8"))


def _strip_white_space(text: str) -> str:
    start, end = 0, len(text)
    while start < end and _is_unicode_whitespace(text[start]):
        start += 1
    while end > start and _is_unicode_whitespace(text[end - 1]):
        end -= 1
    return text[start:end]


def sanitize_paragraph_text(text: str) -> str:
    """One paragraph's text with its blank lines dropped and Unicode white
    space trimmed from its edges. A stray blank line INSIDE what a connector
    considers one paragraph (two consecutive `<br><br>`, a `<w:br/>` pair, a
    shape's empty `a:p`) would otherwise register as an extra paragraph
    boundary once :func:`taguru_langchain._extract.split_paragraphs`
    re-derives paragraphs from the final ``"\\n\\n".join(...)`` text,
    offsetting every locator and section index after it; and a paragraph of
    white space alone would vanish there the same way. Blank means what
    that splitter means (Unicode's White_Space, not ``str.isspace``), so the
    TypeScript twin, whose ``\\s`` differs from Python's, writes the same
    text (#1163)."""
    lines = [line for line in text.split("\n") if not all(map(_is_unicode_whitespace, line))]
    return _strip_white_space("\n".join(lines))


def table_row(cells: Sequence[str]) -> str:
    """One table row as text: each cell between ``|`` pipes, the row opened
    and closed by a pipe too (``| | 売上 | 利益 |``). Closing both ends means
    the paragraph-edge trim in :func:`sanitize_paragraph_text` can
    never eat an empty first or last cell's separator. A cell's own ``|``
    or line break is written as is, so such a cell still reads as more
    cells or rows (left to the Markdown table work, #1114). Shared by every
    table- and chart-shaped paragraph (DOCX, PPTX, HTML tables; ADR 0059
    charts)."""
    return "|" + "".join(f" {cell} |" if cell else " |" for cell in cells)


# A whole backslash run, with the ``|`` after it if there is one, or a bare
# ``|``: each run is one match, so the scan stays linear however long a run
# with no pipe after it is (``(\\*)\|`` retried it from every backslash).
_PIPE_RUN_RE: Final = re.compile(r"\\+\|?|\|")


def escape_pipes(text: str) -> str:
    """``text`` with each ``|`` written ``\\|`` and the backslashes right
    before it doubled, so text in a table cell cannot end the cell (ADR
    0060's table rule reads a backslash as escaping the next character).
    Backslashes with no ``|`` after them stay as they are."""
    return _PIPE_RUN_RE.sub(_escape_pipe_run, text)


def _escape_pipe_run(match: re.Match[str]) -> str:
    run = match.group()
    if not run.endswith("|"):
        return run
    return run[:-1] * 2 + "\\|"


# The bytes-to-text gate every OOXML part passes before it is parsed
# (issue #1171, ADR 0065): one rule set for both languages, since expat,
# lxml and the TypeScript twin's fast-xml-parser each decode and refuse
# differently. `xml-text.ts` applies the same rules.
_XML_ENCODINGS: Final = frozenset({"utf-8", "utf-16"})
# XML's own white space (`S`): the two languages' `\s` differ beyond it.
_DECLARED_ENCODING_RE: Final = re.compile(
    r"""^[ \t\r\n]*<\?xml[ \t\r\n][^>]*?encoding[ \t\r\n]*=[ \t\r\n]*["']([^"']*)["']"""
)
# What may come before a document's root element besides a DTD: white
# space, the XML declaration and other processing instructions, comments.
_PROLOG_ITEM_RE: Final = re.compile(r"[ \t\r\n]+|<\?.*?\?>|<!--.*?-->", re.DOTALL)
# Every character outside XML 1.0's `Char` production.
_NON_XML_CHAR_RE: Final = re.compile("[^\t\n\r\x20-\ud7ff\ue000-\ufffd\U00010000-\U0010ffff]")


class XmlTextError(ValueError):
    """The part fails the gate :func:`xml_text` applies."""


def _detect_encoding(data: bytes) -> tuple[str, int]:
    """The encoding the part's first bytes name, and where its text starts:
    a byte order mark's, else UTF-16 when a BOM-less part opens with ``<?``
    in UTF-16, else UTF-8."""
    if data.startswith(b"\xef\xbb\xbf"):
        return "utf-8", 3
    if data.startswith(b"\xff\xfe"):
        return "utf-16-le", 2
    if data.startswith(b"\xfe\xff"):
        return "utf-16-be", 2
    if data.startswith(b"<\x00?\x00"):
        return "utf-16-le", 0
    if data.startswith(b"\x00<\x00?"):
        return "utf-16-be", 0
    return "utf-8", 0


def _declares_dtd(text: str) -> bool:
    """Whether the document's prolog holds a ``<!DOCTYPE``. A DTD may stand
    only there, so the same characters inside a comment, a CDATA section or
    text are content, not a declaration."""
    position = 0
    while (item := _PROLOG_ITEM_RE.match(text, position)) is not None:
        position = item.end()
    return text[position : position + 9].upper() == "<!DOCTYPE"


def xml_text(data: bytes) -> str:
    """The part's text, refused with :class:`XmlTextError` when its bytes do
    not decode in the encoding they name, a second byte order mark follows
    the first, it holds a character XML does not
    allow, it declares an encoding other than UTF-8 or UTF-16 or one its
    bytes are not in, or its prolog declares a DTD."""
    encoding, start = _detect_encoding(data)
    label = encoding.replace("-le", "le").replace("-be", "be").upper()
    try:
        text = data[start:].decode(encoding)
    except UnicodeDecodeError:
        raise XmlTextError(f"holds bytes {label} cannot decode") from None
    # The TypeScript twin's parser steps over a leading U+FEFF, so one left
    # after the byte order mark would hide a DTD behind it there.
    if text.startswith("\ufeff"):
        raise XmlTextError("holds a second byte order mark")
    forbidden = _NON_XML_CHAR_RE.search(text)
    if forbidden is not None:
        raise XmlTextError(f"holds U+{ord(forbidden.group()):04X}, which XML does not allow")
    declared = _DECLARED_ENCODING_RE.match(text)
    if declared is not None:
        name = declared.group(1).lower()
        if name not in _XML_ENCODINGS:
            raise XmlTextError(f"declares encoding {_quoted(declared.group(1))}")
        if (name == "utf-16") != encoding.startswith("utf-16"):
            raise XmlTextError(f"declares encoding {_quoted(declared.group(1))} but is {label}")
    if _declares_dtd(text):
        raise XmlTextError("declares a DTD")
    return text


def _quoted(value: str) -> str:
    """``value`` quoted as the TypeScript twin's ``JSON.stringify`` quotes it."""
    return json.dumps(value, ensure_ascii=False)


def check_loaded_parts(raw: bytes, parts: Iterable[tuple[str, bool]]) -> None:
    """Applies :func:`xml_text` to every part python-docx or python-pptx
    parsed while loading ``raw``: ``[Content_Types].xml``, the package's
    relationships, and for each loaded part (``(name, is_xml)``, the name
    without its leading ``/``) the part itself when it is XML and its
    relationships. Those libraries parse with lxml and keep no bytes, so
    the gate reads the members again, as the TypeScript twin parses every
    one of these parts itself. Raises :class:`XmlTextError` naming the
    part."""
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        # By exact name, as those libraries read members: a package holding
        # `word/styles.xml` and `WORD/STYLES.XML` is gated on the one lxml
        # parsed.
        members = set(archive.namelist())

        def gate(name: str) -> None:
            if name not in members:
                return
            try:
                xml_text(archive.read(name))
            except XmlTextError as error:
                raise XmlTextError(f"part {name} {error}") from None

        gate("[Content_Types].xml")
        gate("_rels/.rels")
        for name, is_xml in parts:
            if is_xml:
                gate(name)
            directory, base = posixpath.split(name)
            gate(posixpath.join(directory, "_rels", f"{base}.rels"))


MAX_XML_DEPTH: Final = 256


def parse_xml(data: bytes) -> ET.Element:
    """``data`` parsed, refused with ``ET.ParseError`` when its elements nest
    deeper than :data:`MAX_XML_DEPTH`: the libxml2 limit python-docx and
    python-pptx parse under, so every part reads to the same depth in both
    languages (#1164)."""
    root = ET.fromstring(data)
    pending = [(root, 1)]
    while pending:
        element, depth = pending.pop()
        if depth > MAX_XML_DEPTH:
            raise ET.ParseError(f"elements nested deeper than {MAX_XML_DEPTH}")
        pending.extend((child, depth + 1) for child in element)
    return root


def fit_breadcrumb(crumbs: list[str], *, separator: str, max_bytes: int) -> str | None:
    """Joins ``crumbs`` (outermost first) with ``separator``, dropping the
    outermost (least specific) ancestor first until the result fits within
    ``max_bytes`` — ``None`` if even the innermost crumb alone doesn't fit
    (or ``crumbs`` is empty)."""
    while crumbs:
        candidate = separator.join(crumbs)
        if byte_len(candidate) <= max_bytes:
            return candidate
        crumbs = crumbs[1:]
    return None


# Deflate decompression, streamed so a hostile ratio cannot exhaust memory.
# `zlib.decompressobj(-MAX_WBITS)` is raw deflate (no zlib/gzip header — the
# form zip members store), and `.decompress(data, max_length)` is the seam
# that keeps output bounded: it emits at most `max_length` bytes and stashes
# the still-compressed remainder in `.unconsumed_tail` for the next call.
_INFLATE_OUTPUT_CHUNK: Final = 1 << 18


def _member_data_offset(source: object, info: zipfile.ZipInfo) -> int | None:
    """Byte offset of ``info``'s compressed data, parsed from its LOCAL
    header (whose name/extra lengths can differ from the central
    directory's), or ``None`` if the local signature isn't there."""
    source.seek(info.header_offset)  # type: ignore[attr-defined]
    local = source.read(30)  # type: ignore[attr-defined]
    if local[:4] != b"PK\x03\x04":
        return None
    name_len = int.from_bytes(local[26:28], "little")
    extra_len = int.from_bytes(local[28:30], "little")
    return info.header_offset + 30 + name_len + extra_len


class UnreadableMemberError(Exception):
    """A package member whose size cannot be measured: compressed with
    neither stored nor deflate, the only methods the TypeScript twins read,
    or a deflate stream that does not inflate. The whole package is refused
    as `corrupt` before any parser reads it, whether or not the member is
    one a parser would read (#1169)."""


def _inflated_size(source: object, info: zipfile.ZipInfo, cap: int) -> int:
    """How many bytes one member decompresses to, stopping once that count
    exceeds ``cap`` (so the result past ``cap`` is a lower bound). Reads the
    compressed input bounded by ``compress_size`` (the true on-disk length),
    the exact bytes python-docx/-pptx would later feed their own parser, so
    the cost measured here is the cost the real read would incur. The
    output itself is counted and dropped, never kept.
    """
    if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
        if info.is_dir():
            return 0
        raise UnreadableMemberError(
            f"{info.filename!r} uses compression method {info.compress_type}, not stored or deflate"
        )
    offset = _member_data_offset(source, info)
    if offset is None:
        return 0
    if info.compress_type == zipfile.ZIP_STORED:
        return info.compress_size
    source.seek(offset)  # type: ignore[attr-defined]
    decompressor = zlib.decompressobj(-zlib.MAX_WBITS)
    produced = 0
    data = source.read(info.compress_size)  # type: ignore[attr-defined]
    while data:
        chunk = decompressor.decompress(data, _INFLATE_OUTPUT_CHUNK)
        produced += len(chunk)
        if produced > cap:
            return produced
        data = decompressor.unconsumed_tail
        if not chunk and not data:
            break
    return produced


def decompressed_size_within(raw: bytes, cap: int) -> int | None:
    """Total decompressed size across every zip member, computed by ACTUALLY
    decompressing each entry rather than trusting ``ZipInfo.file_size`` —
    central-directory metadata an attacker can forge to a small value while
    the deflate stream still expands to gigabytes. Stops the moment the
    running total exceeds ``cap`` and returns that partial total, so a
    decompression bomb is detected without ever being materialized.
    ``None`` when ``raw`` does not open as a zip — the ``corrupt`` path's
    business, not this cap's. Raises :class:`UnreadableMemberError` for a
    member it cannot measure, directories in another method aside.
    """
    try:
        archive = zipfile.ZipFile(io.BytesIO(raw))
    except (zipfile.BadZipFile, OSError, EOFError):
        return None
    with archive:
        source = archive.fp
        if source is None:
            return None
        total = 0
        for info in archive.infolist():
            try:
                total += _inflated_size(source, info, cap - total)
            except zlib.error as error:
                raise UnreadableMemberError(
                    f"{info.filename!r} does not inflate: {error}"
                ) from error
            if total > cap:
                return total
        return total
