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


def _parts(name: str) -> dict[str, str]:
    return dict(next(case for case in _CASES if case["name"] == name)["parts"])


def _read(tmp_path: Path, parts: dict[str, str], **options: Any) -> Any:
    path = tmp_path / "book.xlsx"
    path.write_bytes(_package(parts))
    return XlsxConnector(**options).read(str(path))


_CHARTS = "charts_on_a_worksheet_and_a_chartsheet_are_read"
_ONLY_A_CHART = "a_sheet_of_only_a_chart_starts_its_section_at_the_chart"


def test_charts_off_only_names_the_sheets_holding_them(tmp_path: Path) -> None:
    document = _read(tmp_path, _parts(_CHARTS), extract_charts=False)
    assert document.text == "| a |"
    assert [[d.code, d.message] for d in document.diagnostics] == [
        ["partial_extraction", "not read: S: chart(s); C: chartsheet"]
    ]


def test_the_row_cap_cuts_a_chart_and_names_the_cut(tmp_path: Path) -> None:
    document = _read(tmp_path, _parts(_CHARTS), max_chart_rows=1)
    assert document.text == "| a |\n\n売上\n| | 2024 |\n| 東 | 10 |\n\n| | |\n| 1月 | 5 |"
    assert [d.message for d in document.diagnostics] == [
        "not read: S: chart 1 truncated to 1 of 2 rows"
    ]


@pytest.mark.parametrize(
    ("value", "error"), [(-1, ValueError), (True, TypeError), (1.5, TypeError)]
)
def test_max_chart_rows_must_be_a_non_negative_int(value: object, error: type) -> None:
    with pytest.raises(error):
        XlsxConnector(max_chart_rows=value)  # type: ignore[arg-type]


def test_the_chart_options_enter_the_options_digest() -> None:
    digests = {
        XlsxConnector().parse_options_digest,
        XlsxConnector(extract_charts=False).parse_options_digest,
        XlsxConnector(max_chart_rows=5).parse_options_digest,
        XlsxConnector(extract_flows=False).parse_options_digest,
    }
    assert len(digests) == 4


def test_a_chart_over_the_passage_cap_is_left_out_and_named(tmp_path: Path) -> None:
    parts = _parts(_CHARTS)
    parts["xl/charts/chart1.xml"] = parts["xl/charts/chart1.xml"].replace(
        "20.5", "9" * MAX_PASSAGE_BYTES
    )
    document = _read(tmp_path, parts)
    assert document.text == "| a |\n\n| | |\n| 1月 | 5 |"
    assert [[e.paragraph, e.locator.value] for e in document.locators] == [[0, "S!A1"], [1, "'C'"]]
    assert [[e.paragraph, e.section] for e in document.sections] == [[0, "S"], [1, "C"]]
    assert [d.message for d in document.diagnostics] == [
        "not read: S: chart 1 left out: the workbook's text is over the "
        f"{MAX_PASSAGE_BYTES}-byte passage cap"
    ]


def test_a_section_moves_to_its_sheet_s_next_paragraph_when_its_chart_is_left_out(
    tmp_path: Path,
) -> None:
    # The chartsheet C holds two charts; the first, which starts C's
    # section, is over the cap. The section moves to C's second chart, not
    # away with the first.
    parts = _parts(_CHARTS)
    parts["xl/drawings/drawing2.xml"] = parts["xl/drawings/drawing2.xml"].replace(
        "</xdr:wsDr>",
        '<xdr:absoluteAnchor><xdr:pos x="0" y="0"/><xdr:ext cx="1" cy="1"/>'
        '<xdr:graphicFrame macro=""><a:graphic>'
        '<a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart">'
        '<c:chart r:id="rId2"/></a:graphicData></a:graphic></xdr:graphicFrame>'
        "<xdr:clientData/></xdr:absoluteAnchor></xdr:wsDr>",
    )
    parts["xl/drawings/_rels/drawing2.xml.rels"] = parts[
        "xl/drawings/_rels/drawing2.xml.rels"
    ].replace(
        "</Relationships>",
        '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/'
        'relationships/chart" Target="../charts/chart3.xml"/></Relationships>',
    )
    parts["xl/charts/chart3.xml"] = parts["xl/charts/chart1.xml"]
    parts["xl/charts/chart2.xml"] = parts["xl/charts/chart2.xml"].replace(
        "<c:v>5</c:v>", f"<c:v>{'9' * MAX_PASSAGE_BYTES}</c:v>"
    )
    document = _read(tmp_path, parts)
    assert [[e.paragraph, e.locator.value] for e in document.locators] == [
        [0, "S!A1"],
        [1, "S!C1:I16"],
        [2, "'C'"],
    ]
    assert [[e.paragraph, e.section] for e in document.sections] == [[0, "S"], [2, "C"]]
    assert [d.message for d in document.diagnostics] == [
        "not read: C: chart 1 left out: the workbook's text is over the "
        f"{MAX_PASSAGE_BYTES}-byte passage cap"
    ]


def test_a_workbook_of_one_chart_over_the_cap_is_content_too_large(tmp_path: Path) -> None:
    parts = _parts(_ONLY_A_CHART)
    parts["xl/charts/chart1.xml"] = parts["xl/charts/chart1.xml"].replace(
        "<c:v>1</c:v>", f"<c:v>{'9' * MAX_PASSAGE_BYTES}</c:v>"
    )
    document = _read(tmp_path, parts)
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


_SHAPES = "shapes_are_read_with_charts_in_drawing_order"
_ONLY_SHAPES = "a_sheet_of_only_shapes_starts_its_section_at_its_first_shape"


def test_shapes_are_read_with_charts_off(tmp_path: Path) -> None:
    document = _read(tmp_path, _parts(_SHAPES), extract_charts=False)
    assert document.text == (
        "| a |\n\n届書\nの受領\n受付 | 1\nA B & 月\n\n内容 確認\n\n審査"
        "\n\n選択\n\n見える\n\n代替のみ\n\n| Step | Next step |\n| --- | --- |\n"
        "| 届書の受領受付 \\| 1 A B & 月 | 内容 確認 |"
    )
    assert [[d.code, d.message] for d in document.diagnostics] == [
        ["partial_extraction", "not read: S: 2 hidden shape(s); S: chart(s); C: chartsheet"]
    ]


def test_a_drawing_that_does_not_parse_is_named_with_charts_off(tmp_path: Path) -> None:
    parts = _parts(_SHAPES)
    parts["xl/drawings/drawing1.xml"] = "<xdr:wsDr"
    document = _read(tmp_path, parts, extract_charts=False)
    assert document.text == "| a |"
    assert [d.message for d in document.diagnostics] == [
        "not read: S: drawing 1 could not be read; S: chart(s); C: chartsheet"
    ]


@pytest.mark.parametrize(
    ("cell", "over", "reads"), [(False, 0, True), (True, 0, True), (True, 1, False)]
)
def test_shape_text_counts_toward_the_passage_cap_exactly(
    tmp_path: Path, cell: bool, over: int, reads: bool
) -> None:
    # With a cell, "| x |" and a blank line come before the shape: 7 bytes.
    parts = _parts(_ONLY_SHAPES)
    if cell:
        parts["xl/worksheets/sheet1.xml"] = parts["xl/worksheets/sheet1.xml"].replace(
            "<sheetData/>",
            '<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>x</t></is></c></row></sheetData>',
        )
    shape = "あ" + "a" * (MAX_PASSAGE_BYTES - (7 if cell else 0) + over - 3)
    parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"].replace("開始", shape)
    document = _read(tmp_path, parts)
    if reads:
        assert len(document.text.encode("utf-8")) == MAX_PASSAGE_BYTES
        # The chartsheet's chart is what no longer fits, and is left out.
        assert [d.message for d in document.diagnostics] == [
            "not read: C: chart 1 left out: the workbook's text is over the "
            f"{MAX_PASSAGE_BYTES}-byte passage cap"
        ]
    else:
        assert [d.code for d in document.diagnostics] == ["content_too_large"]


_FLOW = "connectors_become_a_flow_paragraph_after_the_drawing"


def test_flows_off_write_no_flow_paragraph_and_count_no_lines(tmp_path: Path) -> None:
    document = _read(tmp_path, _parts(_FLOW), extract_flows=False)
    assert document.text == "| a |\n\n受付\n\n審査\n\n| | |\n| 1月 | 5 |"
    assert document.diagnostics == ()


def test_a_flow_over_the_passage_cap_is_left_out_and_named(tmp_path: Path) -> None:
    # A step name of ~55% of the cap: the shape fits, the flow repeating
    # it does not, and is left out rather than refusing the file.
    parts = _parts(_FLOW)
    long_name = "x" * (MAX_PASSAGE_BYTES * 11 // 20)
    parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"].replace("受付", long_name)
    document = _read(tmp_path, parts)
    assert "| Step | Next step |" not in document.text
    assert [e.locator.value for e in document.locators] == ["S!A1", "S!B3:C4", "S!B6:C7", "'C'"]
    assert [d.message for d in document.diagnostics] == [
        "not read: S: 1 of 2 line(s) not read as flow steps; S: flow 1 left out: the "
        f"workbook's text is over the {MAX_PASSAGE_BYTES}-byte passage cap"
    ]


def test_anchor_digits_with_leading_zeros_name_the_same_cells(tmp_path: Path) -> None:
    parts = _parts(_ONLY_A_CHART)
    parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"].replace(
        "<xdr:col>5</xdr:col>", "<xdr:col>00000000005</xdr:col>"
    )
    document = _read(tmp_path, parts)
    assert [e.locator.value for e in document.locators] == ["Only!B2:F11"]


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
    assert document.fingerprint_inputs.parser_version == PARSER_VERSION == "1.4.0"
