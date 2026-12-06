"""XlsxConnector (taguru ADR 0061, issue #1115) against the shared fixture the
TypeScript twin reads too, plus the file-level failures a fixture of parts
cannot express."""

from __future__ import annotations

import io
import json
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path
from typing import Any

import pytest

from taguru_langchain._extract import MAX_PASSAGE_BYTES
from taguru_langchain.ingest_connectors.xlsx import (
    PARSER_VERSION,
    XlsxConnector,
    _read_sheet,
    _Styles,
)

_REPO = Path(__file__).resolve().parents[4]
_CASES: list[dict[str, Any]] = json.loads(
    (_REPO / "tests" / "fixtures" / "xlsx" / "cases.json").read_text(encoding="utf-8")
)


def _column(number: int) -> str:
    letters = ""
    while number:
        number, remainder = divmod(number - 1, 26)
        letters = chr(ord("A") + remainder) + letters
    return letters


def _package(parts: dict[str, str]) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, xml in parts.items():
            archive.writestr(name, xml.encode("utf-8"))
    return buffer.getvalue()


def test_the_fixture_keeps_its_cases() -> None:
    assert len(_CASES) >= 20


@pytest.mark.parametrize("case", _CASES, ids=[case["name"] for case in _CASES])
def test_the_shared_fixture_cases_read_as_written(tmp_path: Path, case: dict[str, Any]) -> None:
    path = tmp_path / case["file_name"]
    path.write_bytes(_package(case["parts"]))
    document = XlsxConnector().read(str(path))
    expected = case["expected"]

    assert [[diagnostic.code, diagnostic.message] for diagnostic in document.diagnostics] == [
        [code, message if message is not None else document.diagnostics[index].message]
        for index, (code, message) in enumerate(expected["diagnostics"])
    ]
    assert document.text == (expected["text"] or "")
    assert [
        [entry.paragraph, entry.locator.kind, entry.locator.value] for entry in document.locators
    ] == expected["locators"]
    assert [[entry.paragraph, entry.section] for entry in document.sections] == expected["sections"]
    assert document.metadata.title == expected["title"]
    assert document.metadata.content_type == expected["content_type"]


def test_an_encrypted_workbook_is_reported_encrypted(tmp_path: Path) -> None:
    path = tmp_path / "locked.xlsx"
    path.write_bytes(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1" + b"\0" * 64)
    document = XlsxConnector().read(str(path))
    assert [d.code for d in document.diagnostics] == ["encrypted"]


def test_a_file_that_is_not_a_zip_is_corrupt(tmp_path: Path) -> None:
    path = tmp_path / "plain.xlsx"
    path.write_bytes(b"not a workbook")
    assert [d.code for d in XlsxConnector().read(str(path)).diagnostics] == ["corrupt"]


def test_a_damaged_member_is_corrupt_not_an_exception(tmp_path: Path) -> None:
    # A flipped byte inside a deflate stream makes zipfile raise zlib.error
    # (or a CRC error) on reading the member: still this workbook's own
    # structure failing to read.
    raw = bytearray(_package(_CASES[0]["parts"]))
    header = raw.index(b"PK\x03\x04")
    name_length = int.from_bytes(raw[header + 26 : header + 28], "little")
    extra_length = int.from_bytes(raw[header + 28 : header + 30], "little")
    data = header + 30 + name_length + extra_length
    raw[data + 2] ^= 0xFF
    raw[data + 3] ^= 0xFF
    path = tmp_path / "damaged.xlsx"
    path.write_bytes(bytes(raw))
    assert [d.code for d in XlsxConnector().read(str(path)).diagnostics] == ["corrupt"]


def test_the_caps_report_content_too_large(tmp_path: Path) -> None:
    path = tmp_path / "book.xlsx"
    path.write_bytes(_package(_CASES[0]["parts"]))
    small_file = XlsxConnector(max_file_bytes=10).read(str(path))
    assert [d.code for d in small_file.diagnostics] == ["content_too_large"]
    small_inflate = XlsxConnector(max_decompressed_bytes=100).read(str(path))
    assert [d.code for d in small_inflate.diagnostics] == ["content_too_large"]
    assert "decompressed-size cap" in small_inflate.diagnostics[0].message


def test_a_sparse_sheet_wider_than_the_passage_cap_is_content_too_large(tmp_path: Path) -> None:
    # Values only in A and XFD: each row writes 16,384 cells, ~32 KiB, so
    # 300 rows pass the 8 MiB cap from a sheet part of a few kilobytes.
    rows = "".join(
        f'<row r="{row}"><c r="A{row}"><v>1</v></c><c r="XFD{row}"><v>2</v></c></row>'
        for row in range(1, 301)
    )
    parts = dict(_CASES[0]["parts"])
    parts["xl/worksheets/sheet1.xml"] = (
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        f"<sheetData>{rows}</sheetData></worksheet>"
    )
    path = tmp_path / "wide.xlsx"
    path.write_bytes(_package(parts))
    document = XlsxConnector().read(str(path))
    assert [d.code for d in document.diagnostics] == ["content_too_large"]
    assert "passage cap" in document.diagnostics[0].message
    assert document.text == ""


def test_one_row_of_a_repeated_shared_string_stops_at_the_cap(tmp_path: Path) -> None:
    # 16,384 cells referencing one 600-character shared string: ~10 MB of
    # row from a few hundred kilobytes of XML, refused before it is written.
    cells = "".join(f'<c r="{_column(column)}1" t="s"><v>0</v></c>' for column in range(1, 16385))
    parts = dict(_CASES[0]["parts"])
    parts["xl/worksheets/sheet1.xml"] = (
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        f'<sheetData><row r="1">{cells}</row></sheetData></worksheet>'
    )
    parts["xl/sharedStrings.xml"] = (
        '<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
        f"<si><t>{'x' * 600}</t></si></sst>"
    )
    parts["xl/_rels/workbook.xml.rels"] = (
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/'
        'relationships/worksheet" Target="worksheets/sheet1.xml"/>'
        '<Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/'
        'relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>'
    )
    path = tmp_path / "repeated.xlsx"
    path.write_bytes(_package(parts))
    document = XlsxConnector().read(str(path))
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


@pytest.mark.parametrize(("over", "reads"), [(0, True), (1, False)])
def test_the_passage_cap_counts_the_text_exactly(tmp_path: Path, over: int, reads: bool) -> None:
    # "| x | | z |\n| S | | |\n\n| y |": an empty cell, a row break and a
    # block break around one long, partly multibyte cell, 27 bytes besides S.
    long_cell = "あ" + "a" * (MAX_PASSAGE_BYTES - 27 + over - 3)
    parts = dict(_CASES[0]["parts"])
    parts["xl/worksheets/sheet1.xml"] = (
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>'
        '<row r="1"><c r="A1" t="inlineStr"><is><t>x</t></is></c>'
        '<c r="C1" t="inlineStr"><is><t>z</t></is></c></row>'
        f'<row r="2"><c r="A2" t="inlineStr"><is><t>{long_cell}</t></is></c></row>'
        '<row r="4"><c r="A4" t="inlineStr"><is><t>y</t></is></c></row>'
        "</sheetData></worksheet>"
    )
    path = tmp_path / "edge.xlsx"
    path.write_bytes(_package(parts))
    document = XlsxConnector().read(str(path))
    if reads:
        assert document.diagnostics == ()
        assert len(document.text.encode("utf-8")) == MAX_PASSAGE_BYTES
    else:
        assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_cells_referencing_a_shared_string_share_it_rather_than_copy_it() -> None:
    # A string referenced by millions of cells must not be rewritten (and
    # so copied) once per cell; the shared list already holds cell text.
    shared = ["a\\|b"]
    root = ET.fromstring(
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>'
        '<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>0</v></c></row>'
        "</sheetData></worksheet>"
    )
    sheet = _read_sheet(root, shared, _Styles(), False)
    assert sheet.cells[1][1] is shared[0]
    assert sheet.cells[1][2] is shared[0]


def test_only_xlsx_and_xlsm_are_supported(tmp_path: Path) -> None:
    connector = XlsxConnector()
    assert connector.supports("a.XLSX") and connector.supports("a.xlsm")
    assert not connector.supports("a.xls") and not connector.supports("a.csv")
    document = connector.read(str(tmp_path / "old.xls"))
    assert [d.code for d in document.diagnostics] == ["unsupported_format"]
    assert document.metadata.content_type is None


def test_the_parser_identity_is_stamped_into_the_fingerprint(tmp_path: Path) -> None:
    path = tmp_path / "book.xlsx"
    path.write_bytes(_package(_CASES[0]["parts"]))
    document = XlsxConnector().read(str(path))
    assert document.fingerprint_inputs.parser == "taguru-xlsx-connector"
    assert document.fingerprint_inputs.parser_version == PARSER_VERSION == "1.0.0"
