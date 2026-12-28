"""Small text/heading helpers shared by more than one connector — first
extracted out of ``html.py`` (issue #349) when ``docx.py`` (issue #350)
needed the same paragraph-sanitization and breadcrumb-fitting behavior for
its own heading hierarchy. Not a connector itself, and not part of the
protocol (`protocol.py`) — purely internal plumbing.
"""

from __future__ import annotations

import bisect
import dataclasses
import io
import json
import posixpath
import re
import xml.etree.ElementTree as ET
import zipfile
import zlib
from collections.abc import Iterable, Sequence
from typing import Final, NamedTuple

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


_END_RECORD_SIGNATURE: Final = b"PK\x05\x06"
_END_RECORD_BYTES: Final = 22
_MAX_ARCHIVE_COMMENT_BYTES: Final = 0xFFFF
_ZIP64_LOCATOR_SIGNATURE: Final = b"PK\x06\x07"
_ZIP64_LOCATOR_BYTES: Final = 20
_ZIP64_END_RECORD_SIGNATURE: Final = b"PK\x06\x06"
_ZIP64_END_RECORD_BYTES: Final = 56
_CENTRAL_ENTRY_SIGNATURE: Final = b"PK\x01\x02"
_CENTRAL_ENTRY_BYTES: Final = 46
_LOCAL_HEADER_SIGNATURE: Final = b"PK\x03\x04"
_LOCAL_HEADER_BYTES: Final = 30

_ENCRYPTED_FLAG: Final = 0x0001
_PATCHED_DATA_FLAG: Final = 0x0020
_STRONG_ENCRYPTION_FLAG: Final = 0x0040
_UTF8_NAME_FLAG: Final = 0x0800

_STORED: Final = 0
_DEFLATED: Final = 8
_MAX_VERSION_NEEDED: Final = 63
_ZIP64_EXTRA_FIELD: Final = 0x0001
_UNICODE_PATH_EXTRA_FIELD: Final = 0x7075
_UINT32_MAX: Final = 0xFFFFFFFF
_MAX_SAFE_INTEGER: Final = 2**53 - 1

_MIN_INFLATE_CHUNK_BYTES: Final = 64
_MAX_INFLATE_CHUNK_BYTES: Final = 1 << 16
_INFLATE_INPUT_BYTES: Final = 1 << 16


class UnreadableMemberError(Exception):
    """A package the TypeScript twins' reader (`unzipWithinCap`) refuses: it
    has no central directory, or an entry or member is malformed,
    encrypted, in a method other than stored or deflate, overlaps what
    follows it, or has another size or CRC-32 than its entry declares. The
    whole package is refused as `corrupt` before any parser reads it,
    whether or not the member is one a parser would read (#1169, #1306)."""


@dataclasses.dataclass
class _ZipEntry:
    name: str
    name_bytes: bytes
    flags: int
    method: int
    crc: int
    compressed_size: int
    size: int
    header_offset: int


def _uint(raw: bytes, at: int, size: int) -> int:
    return int.from_bytes(raw[at : at + size], "little")


def _safe_uint64(raw: bytes, at: int, what: str) -> int:
    value = _uint(raw, at, 8)
    if value > _MAX_SAFE_INTEGER:
        raise UnreadableMemberError(f"{what} is out of range")
    return value


def _end_record_offset(raw: bytes) -> int:
    last = len(raw) - _END_RECORD_BYTES
    if last < 0:
        raise UnreadableMemberError(
            "not a zip archive: too short for an end of central directory record"
        )
    if raw.startswith(_END_RECORD_SIGNATURE, last) and _uint(raw, last + 20, 2) == 0:
        return last
    at = raw.rfind(_END_RECORD_SIGNATURE, max(last - _MAX_ARCHIVE_COMMENT_BYTES, 0))
    if at < 0:
        raise UnreadableMemberError("not a zip archive: no end of central directory record")
    if at > last:
        raise UnreadableMemberError(
            "not a zip archive: the end of central directory record is cut short"
        )
    return at


class _CentralDirectory(NamedTuple):
    start: int
    end: int
    offset_shift: int


def _zip64_central_directory(raw: bytes, locator: int) -> _CentralDirectory:
    if _uint(raw, locator + 4, 4) != 0 or _uint(raw, locator + 16, 4) > 1:
        raise UnreadableMemberError("zip archives that span several disks are not supported")
    record = locator - _ZIP64_END_RECORD_BYTES
    if (
        record < 0
        or _safe_uint64(raw, locator + 8, "the zip64 end record offset") != record
        or not raw.startswith(_ZIP64_END_RECORD_SIGNATURE, record)
        or _safe_uint64(raw, record + 4, "the zip64 end record size")
        != _ZIP64_END_RECORD_BYTES - 12
    ):
        raise UnreadableMemberError(
            "the zip64 end of central directory record is not where its locator says"
        )
    size = _safe_uint64(raw, record + 40, "the central directory size")
    start = _safe_uint64(raw, record + 48, "the central directory offset")
    if start + size != record:
        raise UnreadableMemberError("the central directory does not end at the zip64 end record")
    return _CentralDirectory(start, record, 0)


def _central_directory(raw: bytes) -> _CentralDirectory:
    end_record = _end_record_offset(raw)
    locator = end_record - _ZIP64_LOCATOR_BYTES
    if locator >= 0 and raw.startswith(_ZIP64_LOCATOR_SIGNATURE, locator):
        return _zip64_central_directory(raw, locator)
    size = _uint(raw, end_record + 12, 4)
    declared_start = _uint(raw, end_record + 16, 4)
    start = end_record - size
    if start < 0:
        raise UnreadableMemberError("the central directory is larger than the archive")
    return _CentralDirectory(start, end_record, start - declared_start)


def _member_name(name_bytes: bytes, flags: int) -> str:
    if flags & _UTF8_NAME_FLAG:
        try:
            name = name_bytes.decode("utf-8")
        except UnicodeDecodeError:
            raise UnreadableMemberError("a member name is not valid UTF-8") from None
    else:
        name = name_bytes.decode("cp437")
    if "\x00" in name:
        raise UnreadableMemberError(f"member name {name!r} holds a NUL character")
    return name


def _check_unicode_path(field: bytes, entry: _ZipEntry) -> None:
    if len(field) < 5:
        raise UnreadableMemberError(f"{entry.name!r} has a corrupt unicode path extra field")
    if field[0] != 1 or _uint(field, 1, 4) != zlib.crc32(entry.name_bytes):
        return
    try:
        unicode_name = field[5:].decode("utf-8")
    except UnicodeDecodeError:
        raise UnreadableMemberError(
            f"{entry.name!r} has a corrupt unicode path extra field"
        ) from None
    if unicode_name != entry.name:
        raise UnreadableMemberError(f"{entry.name!r} is given another name by its extra field")


_ZIP64_FIELD_VALUES: Final = (
    ("size", "size"),
    ("compressed_size", "compressed size"),
    ("header_offset", "header offset"),
)


def _apply_zip64_field(field: bytes, entry: _ZipEntry) -> None:
    at = 0
    for attribute, what in _ZIP64_FIELD_VALUES:
        if getattr(entry, attribute) != _UINT32_MAX:
            continue
        if at + 8 > len(field):
            raise UnreadableMemberError(f"{entry.name!r} has a corrupt zip64 extra field")
        setattr(entry, attribute, _safe_uint64(field, at, f"the {what} of {entry.name!r}"))
        at += 8


def _apply_extra_fields(extra: bytes, entry: _ZipEntry) -> None:
    saw_zip64 = False
    at = 0
    while len(extra) - at >= 4:
        field_id = _uint(extra, at, 2)
        end = at + 4 + _uint(extra, at + 2, 2)
        if end > len(extra):
            raise UnreadableMemberError(f"{entry.name!r} has a corrupt extra field")
        if field_id == _ZIP64_EXTRA_FIELD:
            if saw_zip64:
                raise UnreadableMemberError(f"{entry.name!r} has two zip64 extra fields")
            saw_zip64 = True
            _apply_zip64_field(extra[at + 4 : end], entry)
        elif field_id == _UNICODE_PATH_EXTRA_FIELD:
            _check_unicode_path(extra[at + 4 : end], entry)
        at = end


def _central_entries(raw: bytes, directory: _CentralDirectory) -> list[_ZipEntry]:
    entries: list[_ZipEntry] = []
    at = directory.start
    while at < directory.end:
        if at + _CENTRAL_ENTRY_BYTES > directory.end:
            raise UnreadableMemberError("the central directory is cut short")
        if not raw.startswith(_CENTRAL_ENTRY_SIGNATURE, at):
            raise UnreadableMemberError(
                "the central directory holds something that is not an entry"
            )
        version_needed = _uint(raw, at + 6, 2)
        if version_needed > _MAX_VERSION_NEEDED:
            raise UnreadableMemberError(f"zip version {version_needed / 10:g} is not supported")
        name_start = at + _CENTRAL_ENTRY_BYTES
        extra_start = name_start + _uint(raw, at + 28, 2)
        comment_start = extra_start + _uint(raw, at + 30, 2)
        following = comment_start + _uint(raw, at + 32, 2)
        if following > directory.end:
            raise UnreadableMemberError("the central directory is cut short")
        flags = _uint(raw, at + 8, 2)
        name_bytes = raw[name_start:extra_start]
        entry = _ZipEntry(
            name=_member_name(name_bytes, flags),
            name_bytes=name_bytes,
            flags=flags,
            method=_uint(raw, at + 10, 2),
            crc=_uint(raw, at + 16, 4),
            compressed_size=_uint(raw, at + 20, 4),
            size=_uint(raw, at + 24, 4),
            header_offset=_uint(raw, at + 42, 4),
        )
        _apply_extra_fields(raw[extra_start:comment_start], entry)
        entry.header_offset += directory.offset_shift
        entries.append(entry)
        at = following
    return entries


def _compressed_data(
    raw: bytes, entry: _ZipEntry, offset_of_what_follows: int
) -> memoryview | None:
    quoted = repr(entry.name)
    if entry.flags & _ENCRYPTED_FLAG:
        raise UnreadableMemberError(f"{quoted} is encrypted")
    if entry.flags & (_PATCHED_DATA_FLAG | _STRONG_ENCRYPTION_FLAG):
        raise UnreadableMemberError(f"{quoted} uses a zip feature that is not supported")
    header = entry.header_offset
    if header < 0 or header + _LOCAL_HEADER_BYTES > len(raw):
        raise UnreadableMemberError(f"{quoted} has no local header inside the archive")
    if not raw.startswith(_LOCAL_HEADER_SIGNATURE, header):
        raise UnreadableMemberError(f"{quoted} has no local header where its entry says")
    name_start = header + _LOCAL_HEADER_BYTES
    name_end = name_start + _uint(raw, header + 26, 2)
    same_encoding = (
        (_uint(raw, header + 6, 2) ^ entry.flags) & _UTF8_NAME_FLAG
    ) == 0 or entry.name_bytes.isascii()
    if not same_encoding or raw[name_start:name_end] != entry.name_bytes:
        raise UnreadableMemberError(f"{quoted} is named differently by its local header")
    data_start = name_end + _uint(raw, header + 28, 2)
    data_end = data_start + entry.compressed_size
    if data_end > min(offset_of_what_follows, len(raw)):
        raise UnreadableMemberError(f"{quoted} overlaps what follows it")
    if entry.method not in (_STORED, _DEFLATED):
        if entry.name.endswith("/"):
            return None
        raise UnreadableMemberError(
            f"{quoted} uses compression method {entry.method}, not stored or deflate"
        )
    return memoryview(raw)[data_start:data_end]


def _inflated_size_and_crc(data: memoryview, limit: int, quoted: str) -> tuple[int, int]:
    """How many bytes the deflate stream ``data`` inflates to, and their
    CRC-32. Past ``limit`` the size is a lower bound and the stream is not
    read to its end. The output is checked against ``limit`` at its end and
    once per chunk, a chunk being as long as ``data`` within 64 bytes and
    64 KiB: where the TypeScript twin's ``inflateRawSync`` checks its
    ``maxOutputLength``, so a stream that is both over the limit and
    damaged is refused for the same reason in both languages."""
    chunk_bytes = min(max(len(data), _MIN_INFLATE_CHUNK_BYTES), _MAX_INFLATE_CHUNK_BYTES)
    inflater = zlib.decompressobj(-zlib.MAX_WBITS)
    produced = 0
    crc = 0
    position = 0
    pending: bytes | memoryview = b""
    while not inflater.eof:
        if not pending and position < len(data):
            pending = data[position : position + _INFLATE_INPUT_BYTES]
            position += len(pending)
        try:
            chunk = inflater.decompress(pending, chunk_bytes - produced % chunk_bytes)
        except zlib.error as error:
            raise UnreadableMemberError(f"{quoted} does not inflate: {error}") from error
        pending = inflater.unconsumed_tail
        exhausted = not chunk and not pending and position >= len(data)
        if exhausted and not inflater.eof:
            raise UnreadableMemberError(f"{quoted} does not inflate: unexpected end of file")
        produced += len(chunk)
        crc = zlib.crc32(chunk, crc)
        if produced % chunk_bytes == 0 and produced > limit:
            break
    return produced, crc


def decompressed_size_within(raw: bytes, cap: int) -> int:
    """Total decompressed size across every zip member, computed by ACTUALLY
    decompressing each entry rather than trusting its declared size —
    central-directory metadata an attacker can forge to a small value while
    the deflate stream still expands to gigabytes. Stops once the running
    total exceeds ``cap`` and returns that partial total, so a
    decompression bomb is detected without ever being materialized.

    The members are the ones the central directory lists, as ``zipfile``
    and the TypeScript twins' ``unzipWithinCap`` find them. Raises
    :class:`UnreadableMemberError` for a package that reader refuses, so a
    package the parsers go on to read holds the same members in both
    languages (#1306).
    """
    directory = _central_directory(raw)
    entries = _central_entries(raw, directory)
    sorted_header_offsets = sorted({entry.header_offset for entry in entries})
    if len(sorted_header_offsets) != len(entries):
        raise UnreadableMemberError("two entries of the central directory share a local header")
    total = 0
    for entry in entries:
        quoted = repr(entry.name)
        following = bisect.bisect_right(sorted_header_offsets, entry.header_offset)
        data = _compressed_data(
            raw,
            entry,
            sorted_header_offsets[following]
            if following < len(sorted_header_offsets)
            else directory.start,
        )
        if data is None:
            continue
        if entry.method == _STORED:
            size, crc = len(data), zlib.crc32(data)
        else:
            size, crc = _inflated_size_and_crc(data, cap - total, quoted)
        total += size
        if total > cap:
            return total
        if size != entry.size:
            raise UnreadableMemberError(
                f"{quoted} holds {size} bytes, not the {entry.size} declared"
            )
        if crc != entry.crc:
            raise UnreadableMemberError(f"{quoted} does not match its CRC-32")
    return total
