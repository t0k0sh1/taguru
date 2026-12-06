"""The XLSX connector (taguru ADR 0061, issue #1115): ``.xlsx``/``.xlsm``
workbooks into :class:`~taguru_langchain.ingest_connectors.document.ConnectorDocument`.

The workbook's OOXML is read directly with ``zipfile`` and ``xml.etree`` —
no spreadsheet library, so the text is exactly what the TypeScript twin
(``xlsx.ts``) writes for the same file; both read the shared fixture
``tests/fixtures/xlsx/cases.json``. A library would re-format cell values
(a date-formatted number into a ``datetime``, every number into an ``int``
or ``float``), the drift ADR 0059 already avoided for charts.

Each worksheet is cut into blocks at blank rows; each block becomes one
table paragraph (``| a | b |`` rows) carrying a ``sheet`` locator naming its
range (``売上!A1:F30``), and a sheet's first block starts a section named
after the sheet. Values are copied verbatim from the file, except that a
date-formatted number becomes an ISO date. Hidden sheets, rows and columns
are not read and are named in ``partial_extraction``, as are formulas with
no cached result and sheets holding charts (read in a later step).
"""

from __future__ import annotations

import hashlib
import io
import math
import posixpath
import re
import xml.etree.ElementTree as ET
import zipfile
from dataclasses import dataclass, field
from datetime import date, timedelta
from pathlib import Path
from typing import Final

from taguru import Locator

from .._extract import MAX_PASSAGE_BYTES
from ._structure import byte_len, decompressed_size_within, table_row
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

PARSER_NAME: Final = "taguru-xlsx-connector"
PARSER_VERSION: Final = "1.0.0"

_CONTENT_TYPES: Final = {
    ".xlsx": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ".xlsm": "application/vnd.ms-excel.sheet.macroEnabled.12",
}
_WORKBOOK_CONTENT_TYPES: Final = frozenset(
    {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        "application/vnd.ms-excel.sheet.macroenabled.main+xml",
    }
)

# Same caps as the TypeScript twin: the raw file, then its parts as really
# decompressed (a zip bomb passes the first and not the second).
_DEFAULT_MAX_FILE_BYTES: Final = 64 * 1024 * 1024
_DEFAULT_MAX_DECOMPRESSED_BYTES: Final = 256 * 1024 * 1024

# MS-OFFCRYPTO password-protected Office files are OLE2/CFB containers, not
# zips — the same magic `docx.py`/`pptx.py` check.
_OLE2_MAGIC: Final = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()

# Relationship types end the same way in Transitional and Strict packages.
_OFFICE_DOCUMENT: Final = "/officeDocument"
_CORE_PROPERTIES: Final = "/metadata/core-properties"
_WORKSHEET: Final = "/worksheet"
_CHARTSHEET: Final = "/chartsheet"
_SHARED_STRINGS: Final = "/sharedStrings"
_STYLES: Final = "/styles"
_DRAWING: Final = "/drawing"
_CHART: Final = "/chart"

_DTD_RE: Final = re.compile(rb"<!DOCTYPE", re.IGNORECASE)
_ESCAPE_RE: Final = re.compile(r"_x([0-9A-Fa-f]{4})_")
_CELL_REF_RE: Final = re.compile(r"^\$?([A-Za-z]{1,3})\$?([0-9]+)$")
_NUMBER_RE: Final = re.compile(r"^-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?$")
_DIGITS_RE: Final = re.compile(r"^[0-9]+$")

# ADR 0061 §2.8.2: the built-in number formats that are dates or times.
_BUILTIN_DATE_ONLY: Final = frozenset(
    {14, 15, 16, 17, 27, 28, 29, 30, 31, 34, 35, 36, 50, 51, 52, 53, 54, 55, 56, 57, 58}
)
_BUILTIN_TIME_ONLY: Final = frozenset({18, 19, 20, 21, 32, 33, 45, 46, 47})
_BUILTIN_DATE_AND_TIME: Final = frozenset({22})
_FORMAT_NOISE_RE: Final = re.compile(r'"[^"]*"|\\.|\[[^\]]*\]|[Ee][+-]|[_*].')

_SECONDS_PER_DAY: Final = 86400
_LAST_DATE: Final = date(9999, 12, 31)


class _CorruptError(Exception):
    """The package is not a workbook this connector can read."""


@dataclass(frozen=True, slots=True)
class _DateKind:
    has_date: bool
    has_time: bool


def _local(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def _attribute(element: ET.Element, name: str) -> str | None:
    """An attribute by local name, in whatever namespace (``r:id`` is in a
    different namespace in Strict packages)."""
    for key, value in element.attrib.items():
        if _local(key) == name:
            return value
    return None


def _children(element: ET.Element, name: str) -> list[ET.Element]:
    return [child for child in element if _local(child.tag) == name]


def _child(element: ET.Element, name: str) -> ET.Element | None:
    for child in element:
        if _local(child.tag) == name:
            return child
    return None


def _is_digits(value: str | None) -> bool:
    """ASCII digits only — ``str.isdigit`` also takes other scripts' digits,
    which the TypeScript twin's ``/^[0-9]+$/`` does not."""
    return value is not None and _DIGITS_RE.match(value) is not None


def _is_true(value: str | None) -> bool:
    return value in ("1", "true")


class _Package:
    """The zip's parts, looked up case-insensitively as OPC names are."""

    def __init__(self, raw: bytes) -> None:
        try:
            self._archive = zipfile.ZipFile(io.BytesIO(raw))
        except zipfile.BadZipFile as error:
            raise _CorruptError(f"not a zip package: {error}") from error
        self._names = {info.filename.lower(): info.filename for info in self._archive.infolist()}

    def has(self, part: str) -> bool:
        return part.lower() in self._names

    def read(self, part: str) -> bytes:
        name = self._names.get(part.lower())
        if name is None:
            raise _CorruptError(f"missing part {part}")
        return self._archive.read(name)

    def xml(self, part: str) -> ET.Element:
        data = self.read(part)
        if _DTD_RE.search(_xml_text(data).encode("utf-8")):
            raise _CorruptError(f"part {part} declares a DTD")
        try:
            return ET.fromstring(data)
        except ET.ParseError as error:
            raise _CorruptError(f"part {part} is not well-formed XML: {error}") from error

    def relationships(self, part: str) -> list[tuple[str, str, str]]:
        """``(id, type, target part)`` for each internal relationship of
        ``part`` (``""`` for the package), in document order."""
        directory, name = posixpath.split(part)
        rels = posixpath.join(directory, "_rels", f"{name}.rels") if part else "_rels/.rels"
        if not self.has(rels):
            return []
        result: list[tuple[str, str, str]] = []
        for relationship in self.xml(rels):
            if _local(relationship.tag) != "Relationship":
                continue
            if (relationship.get("TargetMode") or "").lower() == "external":
                continue
            target = relationship.get("Target") or ""
            if target.startswith("/"):
                resolved = target[1:]
            else:
                resolved = posixpath.normpath(posixpath.join(directory, target))
            result.append((relationship.get("Id") or "", relationship.get("Type") or "", resolved))
        return result

    def content_type(self, part: str) -> str | None:
        """The part's content type: its Override, else its extension's
        Default, matched case-insensitively, the last entry winning."""
        root = self.xml("[Content_Types].xml")
        found: str | None = None
        extension = posixpath.splitext(part)[1].lstrip(".").lower()
        for entry in root:
            kind = _local(entry.tag)
            if kind == "Default" and (entry.get("Extension") or "").lower() == extension:
                found = entry.get("ContentType")
        for entry in root:
            if (
                _local(entry.tag) == "Override"
                and (entry.get("PartName") or "").lstrip("/").lower() == part.lower()
            ):
                found = entry.get("ContentType")
        return found


def _xml_text(data: bytes) -> str:
    """A part's text as the TypeScript twin decodes it: UTF-16 after a
    UTF-16 byte order mark, UTF-8 (lossily) otherwise — only used to look
    for a DTD, which must be found whatever the part's encoding."""
    if data.startswith((b"\xff\xfe", b"\xfe\xff")):
        return data.decode("utf-16", errors="replace")
    return data.decode("utf-8", errors="replace")


def _decode_escapes(text: str) -> str:
    return _ESCAPE_RE.sub(lambda match: chr(int(match.group(1), 16)), text)


def _string_item(item: ET.Element) -> str:
    """A shared or inline string's text: its runs in order, the phonetic
    guide (``rPh``) left out."""
    parts: list[str] = []
    for child in item:
        name = _local(child.tag)
        if name == "t":
            parts.append(child.text or "")
        elif name == "r":
            text = _child(child, "t")
            if text is not None:
                parts.append(text.text or "")
    return _decode_escapes("".join(parts))


def _column_number(letters: str) -> int:
    number = 0
    for letter in letters.upper():
        number = number * 26 + (ord(letter) - ord("A") + 1)
    return number


def _column_letters(number: int) -> str:
    letters = ""
    while number > 0:
        number, remainder = divmod(number - 1, 26)
        letters = chr(ord("A") + remainder) + letters
    return letters


def _format_kind(code: str) -> _DateKind | None:
    """ADR 0061 §2.8.1–2: whether a custom format code is a date or time
    format, and which parts it writes."""
    if code.strip().lower() == "general":
        return None
    letters = _FORMAT_NOISE_RE.sub("", code).lower()
    has_y, has_m, has_d = "y" in letters, "m" in letters, "d" in letters
    has_h, has_s = "h" in letters, "s" in letters
    if not (has_y or has_m or has_d or has_h or has_s):
        return None
    has_time = has_h or has_s
    return _DateKind(has_date=has_y or has_d or (has_m and not has_time), has_time=has_time)


def _builtin_kind(format_id: int) -> _DateKind | None:
    if format_id in _BUILTIN_DATE_ONLY:
        return _DateKind(has_date=True, has_time=False)
    if format_id in _BUILTIN_TIME_ONLY:
        return _DateKind(has_date=False, has_time=True)
    if format_id in _BUILTIN_DATE_AND_TIME:
        return _DateKind(has_date=True, has_time=True)
    return None


def _date_text(raw: str, kind: _DateKind, date1904: bool) -> str:
    """ADR 0061 §2.8.3–5: a date serial as ISO text, or ``raw`` when it is
    not one this connector writes as a date."""
    if not _NUMBER_RE.match(raw):
        return raw
    serial = float(raw)
    if not math.isfinite(serial) or serial < 0:
        return raw
    days = math.floor(serial)
    seconds = math.floor((serial - days) * _SECONDS_PER_DAY + 0.5)
    if seconds >= _SECONDS_PER_DAY:
        days += 1
        seconds -= _SECONDS_PER_DAY
    if not kind.has_date and days >= 1:
        return raw
    clock = f"{seconds // 3600:02d}:{seconds // 60 % 60:02d}:{seconds % 60:02d}"
    if not kind.has_date:
        return clock
    if date1904:
        day_text = _day_from(date(1904, 1, 1), days)
    elif days == 60:
        day_text = "1900-02-29"
    elif days < 60:
        day_text = _day_from(date(1899, 12, 31), days)
    else:
        day_text = _day_from(date(1899, 12, 30), days)
    if day_text is None:
        return raw
    return f"{day_text} {clock}" if kind.has_time else day_text


def _day_from(epoch: date, days: int) -> str | None:
    if days > (_LAST_DATE - epoch).days:
        return None
    return (epoch + timedelta(days=days)).isoformat()


def _cell_text(text: str) -> str:
    """ADR 0061 §2.7.6: a line break becomes a space and ``|`` becomes
    ``\\|``, so a cell never reads as more rows or columns; spaces and tabs
    at the edges are trimmed."""
    text = text.replace("\r\n", " ").replace("\r", " ").replace("\n", " ")
    return text.replace("|", "\\|").strip(" \t")


@dataclass(slots=True)
class _Styles:
    date_kinds: list[_DateKind | None] = field(default_factory=list)

    def kind(self, style: str | None) -> _DateKind | None:
        if not _is_digits(style):
            return None
        index = int(style or "")
        return self.date_kinds[index] if index < len(self.date_kinds) else None


def _read_styles(root: ET.Element) -> _Styles:
    custom: dict[int, str] = {}
    formats = _child(root, "numFmts")
    if formats is not None:
        for entry in _children(formats, "numFmt"):
            custom_id = entry.get("numFmtId") or ""
            if _is_digits(custom_id):
                custom[int(custom_id)] = entry.get("formatCode") or ""
    styles = _Styles()
    cell_formats = _child(root, "cellXfs")
    if cell_formats is not None:
        for entry in _children(cell_formats, "xf"):
            format_id_text = entry.get("numFmtId") or "0"
            if not _is_digits(format_id_text):
                styles.date_kinds.append(None)
                continue
            format_id = int(format_id_text)
            styles.date_kinds.append(
                _format_kind(custom[format_id]) if format_id in custom else _builtin_kind(format_id)
            )
    return styles


@dataclass(slots=True)
class _Sheet:
    """One worksheet's visible values and what was left out of it."""

    cells: dict[int, dict[int, str]] = field(default_factory=dict)
    hidden_rows: set[int] = field(default_factory=set)
    hidden_columns: set[int] = field(default_factory=set)
    hidden_row_values: set[int] = field(default_factory=set)
    hidden_column_values: set[int] = field(default_factory=set)
    uncached_formulas: int = 0


def _hidden_columns(root: ET.Element) -> set[int]:
    hidden: set[int] = set()
    for columns in _children(root, "cols"):
        for column in _children(columns, "col"):
            if not _is_true(column.get("hidden")):
                continue
            low, high = column.get("min") or "", column.get("max") or ""
            if _is_digits(low) and _is_digits(high):
                hidden.update(range(int(low), int(high) + 1))
    return hidden


def _read_sheet(root: ET.Element, shared: list[str], styles: _Styles, date1904: bool) -> _Sheet:
    sheet = _Sheet(hidden_columns=_hidden_columns(root))
    data = _child(root, "sheetData")
    if data is None:
        return sheet
    row_number = 0
    for row in _children(data, "row"):
        row_ref = row.get("r")
        row_number = int(row_ref) if _is_digits(row_ref) and row_ref else row_number + 1
        row_hidden = _is_true(row.get("hidden"))
        if row_hidden:
            sheet.hidden_rows.add(row_number)
        column = 0
        for cell in _children(row, "c"):
            reference = _CELL_REF_RE.match(cell.get("r") or "")
            column = _column_number(reference.group(1)) if reference else column + 1
            value = _cell_value(cell, shared, styles, date1904, sheet)
            if not value:
                continue
            if row_hidden:
                sheet.hidden_row_values.add(row_number)
                continue
            if column in sheet.hidden_columns:
                sheet.hidden_column_values.add(column)
                continue
            sheet.cells.setdefault(row_number, {})[column] = value
    return sheet


def _cell_value(
    cell: ET.Element, shared: list[str], styles: _Styles, date1904: bool, sheet: _Sheet
) -> str:
    kind = cell.get("t") or "n"
    value_element = _child(cell, "v")
    raw = value_element.text if value_element is not None else None
    if kind == "inlineStr":
        inline = _child(cell, "is")
        return _cell_text(_string_item(inline)) if inline is not None else ""
    if raw is None:
        if _child(cell, "f") is not None:
            sheet.uncached_formulas += 1
        return ""
    if kind == "s":
        if not _is_digits(raw) or int(raw) >= len(shared):
            raise _CorruptError(f"shared string index {raw!r} out of range")
        text = shared[int(raw)]
    elif kind == "b":
        text = "TRUE" if raw == "1" else "FALSE"
    elif kind in ("str", "e", "d"):
        text = _decode_escapes(raw) if kind == "str" else raw
    else:
        date_kind = styles.kind(cell.get("s"))
        text = _date_text(raw, date_kind, date1904) if date_kind is not None else raw
    return _cell_text(text)


def _quoted_sheet(name: str) -> str:
    plain = all(not char.isascii() or char.isalnum() or char in "_." for char in name)
    return name if plain else "'" + name.replace("'", "''") + "'"


def _blocks(sheet: _Sheet) -> list[list[int]]:
    """ADR 0061 §2.4: the visible rows holding a value, cut where a visible
    row between two of them is missing or empty."""
    blocks: list[list[int]] = []
    previous: int | None = None
    for row in sorted(sheet.cells):
        joined = previous is not None and all(
            between in sheet.hidden_rows for between in range(previous + 1, row)
        )
        if joined:
            blocks[-1].append(row)
        else:
            blocks.append([row])
        previous = row
    return blocks


@dataclass(slots=True)
class _Workbook:
    paragraphs: list[str] = field(default_factory=list)
    locators: list[LocatorEntry] = field(default_factory=list)
    sections: list[SectionEntry] = field(default_factory=list)
    skipped: list[str] = field(default_factory=list)


def _add_sheet(workbook: _Workbook, name: str, sheet: _Sheet) -> None:
    first = True
    for rows in _blocks(sheet):
        columns = sorted({column for row in rows for column in sheet.cells[row]})
        low, high = columns[0], columns[-1]
        visible = [column for column in range(low, high + 1) if column not in sheet.hidden_columns]
        lines = [
            table_row([sheet.cells[row].get(column, "") for column in visible]) for row in rows
        ]
        start = f"{_column_letters(low)}{rows[0]}"
        end = f"{_column_letters(high)}{rows[-1]}"
        reference = start if start == end else f"{start}:{end}"
        index = len(workbook.paragraphs)
        workbook.paragraphs.append("\n".join(lines))
        workbook.locators.append(
            LocatorEntry(
                paragraph=index,
                locator=Locator(kind="sheet", value=f"{_quoted_sheet(name)}!{reference}"),
            )
        )
        if first and byte_len(name) <= MAX_SECTION_BYTES:
            workbook.sections.append(SectionEntry(paragraph=index, section=name))
        first = False


def _drawing_has_chart(package: _Package, sheet_part: str) -> bool:
    for _, kind, drawing in package.relationships(sheet_part):
        if kind.endswith(_DRAWING) and package.has(drawing):
            if any(
                chart_kind.endswith(_CHART) for _, chart_kind, _ in package.relationships(drawing)
            ):
                return True
    return False


def _read_workbook(package: _Package) -> tuple[_Workbook, str | None]:
    document_part: str | None = None
    core_part: str | None = None
    for _, kind, target in package.relationships(""):
        if kind.endswith(_OFFICE_DOCUMENT) and document_part is None:
            document_part = target
        elif kind.endswith(_CORE_PROPERTIES) and core_part is None:
            core_part = target
    if document_part is None or not package.has(document_part):
        raise _CorruptError("the package names no workbook part")
    content_type = (package.content_type(document_part) or "").lower()
    if content_type not in _WORKBOOK_CONTENT_TYPES:
        raise _CorruptError(f"the main part's content type {content_type!r} is not a workbook's")

    root = package.xml(document_part)
    properties = _child(root, "workbookPr")
    date1904 = properties is not None and _is_true(properties.get("date1904"))
    relationships = {
        rel_id: (kind, target) for rel_id, kind, target in package.relationships(document_part)
    }
    shared: list[str] = []
    styles = _Styles()
    for kind, target in relationships.values():
        if kind.endswith(_SHARED_STRINGS) and package.has(target):
            shared = [_string_item(item) for item in _children(package.xml(target), "si")]
        elif kind.endswith(_STYLES) and package.has(target):
            styles = _read_styles(package.xml(target))

    workbook = _Workbook()
    sheets = _child(root, "sheets")
    for entry in _children(sheets, "sheet") if sheets is not None else []:
        name = entry.get("name") or ""
        if (entry.get("state") or "visible") != "visible":
            workbook.skipped.append(f"{name}: hidden sheet")
            continue
        kind, target = relationships.get(_attribute(entry, "id") or "", ("", ""))
        if kind.endswith(_CHARTSHEET):
            workbook.skipped.append(f"{name}: chartsheet")
            continue
        if not kind.endswith(_WORKSHEET) or not package.has(target):
            workbook.skipped.append(f"{name}: not a worksheet")
            continue
        sheet = _read_sheet(package.xml(target), shared, styles, date1904)
        _add_sheet(workbook, name, sheet)
        if sheet.hidden_row_values:
            workbook.skipped.append(f"{name}: {len(sheet.hidden_row_values)} hidden row(s)")
        if sheet.hidden_column_values:
            workbook.skipped.append(f"{name}: {len(sheet.hidden_column_values)} hidden column(s)")
        if sheet.uncached_formulas:
            workbook.skipped.append(
                f"{name}: {sheet.uncached_formulas} formula cell(s) with no cached value"
            )
        if _drawing_has_chart(package, target):
            workbook.skipped.append(f"{name}: chart(s)")

    title: str | None = None
    if core_part is not None and package.has(core_part):
        for element in package.xml(core_part):
            if _local(element.tag) == "title":
                # Spaces, tabs and line breaks only: `str.strip` and the
                # TypeScript twin's `trim` disagree on other characters.
                title = (element.text or "").strip(" \t\r\n") or None
                break
    return workbook, title


class XlsxConnector:
    """``.xlsx``/``.xlsm`` workbooks (ADR 0061). Stdlib only — no extra to
    install."""

    def __init__(
        self,
        *,
        max_file_bytes: int = _DEFAULT_MAX_FILE_BYTES,
        max_decompressed_bytes: int = _DEFAULT_MAX_DECOMPRESSED_BYTES,
    ) -> None:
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
        """The digest :meth:`read` stamps into
        ``fingerprint_inputs.parse_options_digest``, computable without
        reading anything (ADR 0007 §6.3)."""
        return self._options_digest()

    def supports(self, reference: str) -> bool:
        return Path(reference).suffix.lower() in _CONTENT_TYPES

    def _options_digest(self) -> str:
        return options_digest(
            {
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

    def read(self, reference: str) -> ConnectorDocument:
        # As in the other connectors, `reference` itself is the source id
        # (ADR 0007 §6.1); `Path` is only used for filesystem access.
        path = Path(reference)
        source = file_source_id(reference)
        display_name = path.name
        content_type = _CONTENT_TYPES.get(path.suffix.lower())

        def failure(
            code: DiagnosticCode, message: str, raw_content_sha256: str = _EMPTY_SHA256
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

        source_diagnostic = check_source_id(source)
        if source_diagnostic is not None:
            return failure(source_diagnostic.code, source_diagnostic.message)
        if content_type is None:
            return failure(
                "unsupported_format", f"unsupported extension {path.suffix!r} (only .xlsx/.xlsm)"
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
        # The raw bytes, before parsing (ADR 0007 §6.2).
        raw_content_sha256 = hashlib.sha256(raw).hexdigest()

        if raw.startswith(_OLE2_MAGIC):
            return failure(
                "encrypted",
                "the workbook requires a password this connector does not have",
                raw_content_sha256,
            )
        decompressed = decompressed_size_within(raw, self._max_decompressed_bytes)
        if decompressed is not None and decompressed > self._max_decompressed_bytes:
            return failure(
                "content_too_large",
                f"{decompressed} decompressed bytes exceeds the "
                f"{self._max_decompressed_bytes}-byte decompressed-size cap",
                raw_content_sha256,
            )
        try:
            workbook, title = _read_workbook(_Package(raw))
        except (_CorruptError, zipfile.BadZipFile, KeyError, ValueError, OSError) as error:
            return failure("corrupt", str(error), raw_content_sha256)

        if not workbook.paragraphs:
            return failure(
                "ocr_required",
                "; ".join(
                    [
                        "no extractable text (an image-only workbook, or a genuinely empty one)",
                        *workbook.skipped,
                    ]
                ),
                raw_content_sha256,
            )
        text = "\n\n".join(workbook.paragraphs)
        if byte_len(text) > MAX_PASSAGE_BYTES:
            return failure(
                "content_too_large",
                f"{byte_len(text)} bytes of extracted text exceeds the "
                f"{MAX_PASSAGE_BYTES}-byte passage cap",
                raw_content_sha256,
            )
        diagnostics: tuple[Diagnostic, ...] = ()
        if workbook.skipped:
            diagnostics = (
                Diagnostic(
                    code="partial_extraction",
                    message="not read: " + "; ".join(workbook.skipped),
                    source=source,
                ),
            )
        return ConnectorDocument(
            source=source,
            text=text,
            locators=tuple(workbook.locators),
            sections=tuple(workbook.sections),
            metadata=ConnectorMetadata(
                origin_uri=source,
                display_name=display_name,
                title=title,
                content_type=content_type,
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
            diagnostics=diagnostics,
        )
