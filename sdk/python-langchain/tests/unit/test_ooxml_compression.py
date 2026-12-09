"""The OOXML connectors read stored and deflate members only, as the
TypeScript twins do: any other compression method, or a deflate member
that does not inflate, refuses the whole package as `corrupt` before a
parser inflates it (#1169)."""

from __future__ import annotations

import io
import json
import struct
import zipfile
from collections.abc import Callable
from pathlib import Path

import pytest

from taguru_langchain.ingest_connectors.document import ConnectorDocument
from taguru_langchain.ingest_connectors.docx import DocxConnector
from taguru_langchain.ingest_connectors.pptx import PptxConnector
from taguru_langchain.ingest_connectors.xlsx import XlsxConnector

from .. import _pptx
from .._docx import docx_bytes, para

_REPO = Path(__file__).resolve().parents[4]


def _xlsx_bytes() -> bytes:
    case = json.loads((_REPO / "tests" / "fixtures" / "xlsx" / "cases.json").read_text())[0]
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, xml in case["parts"].items():
            archive.writestr(name, xml.encode("utf-8"))
    return buffer.getvalue()


_Connector = type[XlsxConnector] | type[DocxConnector] | type[PptxConnector]
_PACKAGES: dict[str, tuple[Callable[[], bytes], str, _Connector]] = {
    "xlsx": (_xlsx_bytes, "xl/workbook.xml", XlsxConnector),
    "docx": (lambda: docx_bytes(para("Body.")), "word/document.xml", DocxConnector),
    "pptx": (lambda: _pptx.pptx_bytes(bodies=["Body."]), "ppt/slides/slide1.xml", PptxConnector),
}
_METHODS = {"bzip2": zipfile.ZIP_BZIP2, "lzma": zipfile.ZIP_LZMA}
_BROKEN = "customXml/broken.xml"


def _rewritten(raw: bytes, member: str, data: bytes | None, method: int) -> bytes:
    """``raw`` with ``member`` written in ``method``, holding ``data`` (its
    current bytes when ``None``); a name the package lacks is added."""
    with zipfile.ZipFile(io.BytesIO(raw)) as source:
        entries = {name: source.read(name) for name in source.namelist()}
    entries[member] = entries[member] if data is None else data
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, content in entries.items():
            archive.writestr(name, content, compress_type=method if name == member else None)
    return buffer.getvalue()


def _forge_declared_size(raw: bytes, member: str, size: int) -> bytes:
    forged = bytearray(raw)
    header_offset = zipfile.ZipFile(io.BytesIO(raw)).getinfo(member).header_offset
    struct.pack_into("<I", forged, header_offset + 22, size)
    central = forged.find(b"PK\x01\x02")
    while central != -1:
        name_length = int.from_bytes(forged[central + 28 : central + 30], "little")
        if forged[central + 46 : central + 46 + name_length] == member.encode():
            struct.pack_into("<I", forged, central + 24, size)
        central = forged.find(b"PK\x01\x02", central + 4)
    return bytes(forged)


def _with_broken_member_first(raw: bytes) -> bytes:
    """``raw`` led by a member no relationship names, whose deflate stream
    opens with an invalid block type."""
    with zipfile.ZipFile(io.BytesIO(raw)) as source:
        entries = {name: source.read(name) for name in source.namelist()}
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        archive.writestr(_BROKEN, b"<x>" + b"y" * 1000 + b"</x>")
        for name, content in entries.items():
            archive.writestr(name, content)
    return buffer.getvalue()


def _break_first_member(raw: bytes) -> bytes:
    broken = bytearray(raw)
    name_length = int.from_bytes(broken[26:28], "little")
    extra_length = int.from_bytes(broken[28:30], "little")
    broken[30 + name_length + extra_length] = 0xFF
    return bytes(broken)


def _read(tmp_path: Path, kind: str, raw: bytes) -> ConnectorDocument:
    path = tmp_path / f"package.{kind}"
    path.write_bytes(raw)
    return _PACKAGES[kind][2]().read(str(path))


@pytest.mark.parametrize("kind", _PACKAGES)
def test_the_unaltered_package_reads(tmp_path: Path, kind: str) -> None:
    document = _read(tmp_path, kind, _PACKAGES[kind][0]())
    assert list(document.diagnostics) == []
    assert document.text


@pytest.mark.parametrize("method", _METHODS)
@pytest.mark.parametrize("kind", _PACKAGES)
def test_a_read_part_in_another_method_is_corrupt(tmp_path: Path, kind: str, method: str) -> None:
    build, part, _ = _PACKAGES[kind]
    raw = _rewritten(build(), part, None, _METHODS[method])
    document = _read(tmp_path, kind, raw)
    assert [(d.code, d.message) for d in document.diagnostics] == [
        ("corrupt", f"{part!r} uses compression method {_METHODS[method]}, not stored or deflate")
    ]
    assert document.text == ""


@pytest.mark.parametrize("kind", _PACKAGES)
def test_an_unread_member_in_another_method_is_corrupt(tmp_path: Path, kind: str) -> None:
    raw = _rewritten(_PACKAGES[kind][0](), "customXml/item1.xml", b"<x/>", zipfile.ZIP_BZIP2)
    document = _read(tmp_path, kind, raw)
    assert [d.code for d in document.diagnostics] == ["corrupt"]


@pytest.mark.parametrize("kind", _PACKAGES)
def test_a_directory_entry_in_another_method_is_ignored(tmp_path: Path, kind: str) -> None:
    buffer = io.BytesIO(_PACKAGES[kind][0]())
    with zipfile.ZipFile(buffer, "a") as archive:
        directory = zipfile.ZipInfo("customXml/")
        directory.compress_type = zipfile.ZIP_BZIP2
        archive.writestr(directory, b"")
    document = _read(tmp_path, kind, buffer.getvalue())
    assert list(document.diagnostics) == []


@pytest.mark.parametrize("kind", _PACKAGES)
def test_a_bzip2_bomb_under_a_forged_size_is_refused_without_inflating(
    tmp_path: Path, kind: str
) -> None:
    build, part, _ = _PACKAGES[kind]
    raw = _forge_declared_size(
        _rewritten(build(), part, bytes(8 << 20), zipfile.ZIP_BZIP2), part, 10
    )
    document = _read(tmp_path, kind, raw)
    assert [d.code for d in document.diagnostics] == ["corrupt"]
    assert "compression method 12" in document.diagnostics[0].message


@pytest.mark.parametrize("method", [zipfile.ZIP_BZIP2, zipfile.ZIP_DEFLATED])
@pytest.mark.parametrize("kind", _PACKAGES)
def test_a_bomb_behind_a_member_that_does_not_inflate_is_refused(
    tmp_path: Path, kind: str, method: int
) -> None:
    build, part, _ = _PACKAGES[kind]
    bomb = _rewritten(_with_broken_member_first(build()), part, bytes(8 << 20), method)
    raw = _break_first_member(_forge_declared_size(bomb, part, 10))
    document = _read(tmp_path, kind, raw)
    assert [d.code for d in document.diagnostics] == ["corrupt"]
    assert document.diagnostics[0].message.startswith(f"{_BROKEN!r} does not inflate: ")
