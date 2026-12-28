"""The Office connectors read the members a package's central directory
lists, as the TypeScript twins do (issue #1306): never the members of an
archive embedded in it. The TypeScript twin is
``tests/unit/package-members.test.ts``."""

from __future__ import annotations

import dataclasses
import io
import json
import zipfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest

pytest.importorskip("docx")
pytest.importorskip("pptx")

from taguru_langchain.ingest_connectors import (  # noqa: E402
    DocxConnector,
    PptxConnector,
    XlsxConnector,
)

from .._docx import docx_bytes, para  # noqa: E402
from .._pptx import pptx_bytes  # noqa: E402
from .._zip import DEFLATED, STORED, Member, members_of, zip_bytes  # noqa: E402

_WORKBOOK_PARTS: dict[str, str] = next(
    case
    for case in json.loads(
        (
            Path(__file__).resolve().parents[4] / "tests" / "fixtures" / "xlsx" / "cases.json"
        ).read_text(encoding="utf-8")
    )
    if case["name"] == "a_blank_row_splits_a_sheet_into_two_blocks"
)["parts"]


def _xlsx_bytes(text: str) -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, xml in _WORKBOOK_PARTS.items():
            archive.writestr(name, xml.replace("りんご", text).encode("utf-8"))
    return buffer.getvalue()


@dataclasses.dataclass(frozen=True)
class _Format:
    extension: str
    build: Callable[[str], bytes]
    connector: Callable[[], Any]
    embedded: str

    def read(self, tmp_path: Path, raw: bytes) -> tuple[str, list[str]]:
        path = tmp_path / f"file.{self.extension}"
        path.write_bytes(raw)
        document = self.connector().read(str(path))
        return document.text, [diagnostic.code for diagnostic in document.diagnostics]

    def outer(self) -> bytes:
        return self.build("OUTER DOCUMENT TEXT")

    def streamed(self) -> list[Member]:
        return [dataclasses.replace(member, streamed=True) for member in members_of(self.outer())]


_FORMATS = [
    _Format(
        "docx", lambda text: docx_bytes(para(text)), DocxConnector, "word/embeddings/embedded.docx"
    ),
    _Format(
        "pptx",
        lambda text: pptx_bytes(bodies=[text]),
        PptxConnector,
        "ppt/embeddings/embedded.pptx",
    ),
    _Format("xlsx", _xlsx_bytes, XlsxConnector, "xl/embeddings/embedded.xlsx"),
]


@pytest.fixture(params=_FORMATS, ids=[package.extension for package in _FORMATS])
def package(request: pytest.FixtureRequest) -> _Format:
    return request.param  # type: ignore[no-any-return]


@pytest.mark.parametrize("method", [STORED, DEFLATED], ids=["stored", "deflated"])
def test_a_package_is_read_not_the_package_embedded_in_it(
    tmp_path: Path, package: _Format, method: int
) -> None:
    plain = package.read(tmp_path, package.outer())
    assert "OUTER DOCUMENT TEXT" in plain[0]

    inner = package.build("INNER ATTACHMENT TEXT")
    with_embedded = zip_bytes(
        [*package.streamed(), Member(package.embedded, inner, method=method, streamed=True)]
    )
    assert package.read(tmp_path, with_embedded) == plain


@pytest.mark.parametrize(
    "options",
    [
        {"zip64": True},
        {"comment": b"made-up comment"},
        {"suffix": bytes(1000)},
        {"prefix": b"PK\x03\x04 a made-up stub"},
    ],
    ids=[
        "a zip64 end record",
        "a comment",
        "data after the end record",
        "data before the first member",
    ],
)
def test_a_package_reads_the_same_with(
    tmp_path: Path, package: _Format, options: dict[str, Any]
) -> None:
    repacked = zip_bytes(package.streamed(), **options)
    assert package.read(tmp_path, repacked) == package.read(tmp_path, package.outer())


def test_a_package_is_read_from_the_last_of_the_members_that_share_a_name(
    tmp_path: Path, package: _Format
) -> None:
    inner = package.build("INNER ATTACHMENT TEXT")
    doubled = zip_bytes([*members_of(inner), *members_of(package.outer())])
    assert package.read(tmp_path, doubled) == package.read(tmp_path, package.outer())


_DAMAGE: dict[str, Callable[[list[Member]], list[Member]]] = {
    "a member that does not match its checksum": lambda members: [
        dataclasses.replace(members[0], crc=1),
        *members[1:],
    ],
    "an encrypted member": lambda members: [*members, Member("never/read.bin", flags=1)],
    "a member its local header names differently": lambda members: [
        *members,
        Member("never/read.bin", local_name=b"other/name.bin"),
    ],
    "two entries for one local header": lambda members: [
        *members,
        dataclasses.replace(members[0], header_offset=0),
    ],
}


@pytest.mark.parametrize("damage", list(_DAMAGE.values()), ids=list(_DAMAGE))
def test_a_package_is_corrupt_with(
    tmp_path: Path, package: _Format, damage: Callable[[list[Member]], list[Member]]
) -> None:
    damaged = zip_bytes(damage(members_of(package.outer())))
    assert package.read(tmp_path, damaged) == ("", ["corrupt"])


def test_an_xlsx_package_is_read_from_the_last_of_the_members_whose_names_differ_only_in_case(
    tmp_path: Path,
) -> None:
    strings = "xl/sharedStrings.xml"

    def strings_of(text: str) -> Member:
        return next(member for member in members_of(_xlsx_bytes(text)) if member.name == strings)

    archive = zip_bytes(
        [
            *(
                member
                for member in members_of(_xlsx_bytes("LISTED LAST"))
                if member.name != strings
            ),
            strings_of("LISTED FIRST"),
            dataclasses.replace(strings_of("LISTED SECOND"), name=strings.upper()),
            strings_of("LISTED LAST"),
        ]
    )
    path = tmp_path / "book.xlsx"
    path.write_bytes(archive)
    document = XlsxConnector().read(str(path))
    assert list(document.diagnostics) == []
    assert "LISTED LAST" in document.text
    assert "LISTED SECOND" not in document.text
