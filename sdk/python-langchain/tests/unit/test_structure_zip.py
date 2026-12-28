"""``_structure.decompressed_size_within`` refuses the packages the
TypeScript twins' ``unzipWithinCap`` refuses, and accepts only ones in which
``zipfile`` finds the members that reader finds (issue #1306). The cases are
the TypeScript twin's ``tests/unit/structure.test.ts``."""

from __future__ import annotations

import io
import struct
import zipfile
import zlib
from collections.abc import Callable

import pytest

from taguru_langchain.ingest_connectors._structure import (
    UnreadableMemberError,
    decompressed_size_within,
)

from .._zip import (
    DATA_DESCRIPTOR_FLAG,
    STORED,
    UTF8_NAME_FLAG,
    Member,
    deflated,
    patched,
    zip_bytes,
)

_CAP = 1 << 20
_END_RECORD = b"PK\x05\x06"
_ZIP64_LOCATOR = b"PK\x06\x07"
_ZIP64_END_RECORD = b"PK\x06\x06"
_CENTRAL_ENTRY = b"PK\x01\x02"
_UINT32_MAX = 0xFFFFFFFF


def _members(archive: bytes) -> dict[str, bytes]:
    assert decompressed_size_within(archive, _CAP) <= _CAP
    with zipfile.ZipFile(io.BytesIO(archive)) as opened:
        return {name: opened.read(name) for name in opened.NameToInfo if not name.endswith("/")}


def _extra_field(field_id: int, content: bytes = b"") -> bytes:
    return struct.pack("<HH", field_id, len(content)) + content


def _unicode_path(name: str, unicode_name: str) -> bytes:
    return _extra_field(
        0x7075, struct.pack("<BI", 1, zlib.crc32(name.encode())) + unicode_name.encode()
    )


_OUTER = Member("word/document.xml", b"OUTER", streamed=True)
_INNER_ARCHIVE = zip_bytes([Member("word/document.xml", b"INNER")])


@pytest.mark.parametrize("method", [STORED, 8], ids=["stored", "deflated"])
def test_the_members_of_an_embedded_archive_are_not_taken_for_its_own(method: int) -> None:
    archive = zip_bytes(
        [_OUTER, Member("word/embeddings/inner.docx", _INNER_ARCHIVE, method=method, streamed=True)]
    )
    assert _members(archive) == {
        "word/document.xml": b"OUTER",
        "word/embeddings/inner.docx": _INNER_ARCHIVE,
    }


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
def test_an_archive_reads_with(options: dict[str, object]) -> None:
    archive = zip_bytes([_OUTER, Member("b.xml", b"B")], **options)  # type: ignore[arg-type]
    assert _members(archive) == {"word/document.xml": b"OUTER", "b.xml": b"B"}


def test_sizes_and_the_header_offset_are_read_from_a_zip64_extra_field() -> None:
    first = Member("first.xml", b"FIRST", method=STORED)
    header_offset = len(zip_bytes([first])) - len(zip_bytes([])) - 46 - len("first.xml")
    archive = zip_bytes(
        [
            first,
            Member(
                "big.xml",
                b"BIG",
                method=STORED,
                size=_UINT32_MAX,
                compressed_size=_UINT32_MAX,
                header_offset=_UINT32_MAX,
                extra=_extra_field(1, struct.pack("<QQQ", 3, 3, header_offset)),
            ),
        ]
    )
    assert _members(archive) == {"first.xml": b"FIRST", "big.xml": b"BIG"}


def test_the_last_of_the_members_that_share_a_name_is_kept() -> None:
    archive = zip_bytes(
        [Member("a.xml", b"first"), Member("b.xml", b"B"), Member("a.xml", b"last")]
    )
    assert _members(archive) == {"a.xml": b"last", "b.xml": b"B"}


def test_more_members_than_the_plain_end_record_can_count_are_read() -> None:
    archive = zip_bytes([Member(f"m{index}", method=STORED) for index in range(70_000)], zip64=True)
    assert len(_members(archive)) == 70_000


def test_names_are_decoded_as_zipfile_decodes_them() -> None:
    upper_half = bytes(range(0x80, 0x100))
    archive = zip_bytes(
        [
            Member(b"a" + upper_half, b"437", flags=0),
            Member("caf\u00e9/\ufeff\u65e5\u672c.xml", b"UTF-8"),
        ]
    )
    assert list(_members(archive)) == [
        "a" + upper_half.decode("cp437"),
        "caf\u00e9/\ufeff\u65e5\u672c.xml",
    ]


def test_directories_are_left_out_whatever_their_method() -> None:
    archive = zip_bytes(
        [
            Member("plain/", method=STORED),
            Member("odd/", method=12, compressed=b"not read"),
            Member("plain/a.xml", b"A"),
        ]
    )
    assert _members(archive) == {"plain/a.xml": b"A"}


def test_what_zipfile_accepts_in_an_otherwise_sound_member_is_accepted() -> None:
    data = b"made-up text " * 20
    archive = zip_bytes(
        [
            Member("tail.xml", data, compressed=deflated(data) + b"bytes after the stream"),
            Member("ascii.xml", b"A", local_flags=UTF8_NAME_FLAG),
            Member("same.xml", b"S", extra=_unicode_path("same.xml", "same.xml")),
            Member("empty.xml", compressed=deflated(b"")),
        ]
    )
    assert list(_members(archive)) == ["tail.xml", "ascii.xml", "same.xml", "empty.xml"]


def _with_end_record_field(archive: bytes, offset: int, field: bytes) -> bytes:
    return patched(archive, archive.index(_END_RECORD) + offset, field)


_SOUND = zip_bytes([Member("a.xml", b"AAAA"), Member("b.xml", b"BBBB")])
_SOUND_ZIP64 = zip_bytes([Member("a.xml", b"AAAA")], zip64=True)
_SOME_TEXT = b"made-up text " * 20

_MALFORMED: list[tuple[str, Callable[[], bytes], str]] = [
    (
        "shorter than an end record",
        lambda: b"PK",
        r"too short for an end of central directory",
    ),
    (
        "without an end record",
        lambda: b"not an archive" * 4,
        r"no end of central directory",
    ),
    ("cut inside its end record", lambda: _SOUND[:-4], r"record is cut short"),
    (
        "whose comment holds the tag of an end record",
        lambda: zip_bytes([], comment=b"PK\x05\x06 in a comment"),
        r"record is cut short",
    ),
    (
        "followed by more data than a comment can hold",
        lambda: zip_bytes([], suffix=bytes(70_000)),
        r"no end of central directory",
    ),
    (
        "whose directory is larger than the archive",
        lambda: _with_end_record_field(_SOUND, 12, struct.pack("<I", 0x00FFFFFF)),
        r"central directory is larger than the archive",
    ),
    (
        "whose directory does not start with an entry",
        lambda: _with_end_record_field(_SOUND, 12, struct.pack("<I", 90)),
        r"holds something that is not an entry",
    ),
    (
        "whose last entry runs past the directory",
        lambda: patched(_SOUND, _SOUND.index(_CENTRAL_ENTRY) + 30, struct.pack("<H", 0xFFFF)),
        r"central directory is cut short",
    ),
    (
        "that needs a newer zip version",
        lambda: zip_bytes([Member("a.xml", version_needed=64)]),
        r"zip version 6\.4 is not supported",
    ),
    (
        "with a NUL in a member name",
        lambda: zip_bytes([Member(b"a.xml\x00b")]),
        r"holds a NUL character",
    ),
    (
        "with a member name that is not UTF-8",
        lambda: zip_bytes([Member(b"a\xff", flags=UTF8_NAME_FLAG)]),
        r"not valid UTF-8",
    ),
    (
        "with an encrypted member",
        lambda: zip_bytes([Member("a.xml", b"A", flags=1)]),
        r"'a\.xml' is encrypted",
    ),
    (
        "with a strongly encrypted member",
        lambda: zip_bytes([Member("a.xml", b"A", flags=0x40)]),
        r"uses a zip feature that is not supported",
    ),
    (
        "with patched data",
        lambda: zip_bytes([Member("a.xml", b"A", flags=0x20)]),
        r"uses a zip feature that is not supported",
    ),
    (
        "with a member in another method",
        lambda: zip_bytes([Member("a.xml", method=12, compressed=b"A")]),
        r"'a\.xml' uses compression method 12, not stored or deflate",
    ),
    (
        "whose entry points past the archive",
        lambda: zip_bytes([Member("a.xml", header_offset=1_000_000)]),
        r"no local header inside the archive",
    ),
    (
        "whose entry points before the archive",
        lambda: _with_end_record_field(_SOUND, 16, struct.pack("<I", 0x00FFFFFF)),
        r"no local header inside the archive",
    ),
    (
        "whose entry points at something else",
        lambda: zip_bytes([Member("a.xml", _SOME_TEXT, header_offset=7)]),
        r"no local header where its entry says",
    ),
    (
        "whose local header names another member",
        lambda: zip_bytes([Member("a.xml", local_name=b"b.xml")]),
        r"'a\.xml' is named differently by its local header",
    ),
    (
        "whose local header reads the name in another encoding",
        lambda: zip_bytes([Member("caf\u00e9.xml", local_flags=0)]),
        r"is named differently by its local header",
    ),
    (
        "with a member that runs into the next one",
        lambda: zip_bytes(
            [
                Member("a.xml", b"AAAA", method=STORED, size=40, compressed_size=40),
                Member("b.xml", _SOME_TEXT, method=STORED),
            ]
        ),
        r"'a\.xml' overlaps what follows it",
    ),
    (
        "with a member that runs into the directory",
        lambda: zip_bytes([Member("a.xml", b"AAAA", method=STORED, compressed_size=5)]),
        r"'a\.xml' overlaps what follows it",
    ),
    (
        "with two entries for one local header",
        lambda: zip_bytes([Member("a.xml", b"AAAA"), Member("a.xml", b"AAAA", header_offset=0)]),
        r"two entries of the central directory share a local header",
    ),
    (
        "with a stored member of another size than declared",
        lambda: zip_bytes([Member("a.xml", b"AAAA", method=STORED, size=5)]),
        r"'a\.xml' holds 4 bytes, not the 5 declared",
    ),
    (
        "with a member that inflates to more than declared",
        lambda: zip_bytes([Member("a.xml", _SOME_TEXT, size=10, crc=zlib.crc32(_SOME_TEXT[:10]))]),
        r"'a\.xml' holds 260 bytes, not the 10 declared",
    ),
    (
        "with a member that inflates to less than declared",
        lambda: zip_bytes([Member("a.xml", _SOME_TEXT, size=261)]),
        r"'a\.xml' holds 260 bytes, not the 261 declared",
    ),
    (
        "with a member that does not match its checksum",
        lambda: zip_bytes([Member("a.xml", b"AAAA", crc=1)]),
        r"'a\.xml' does not match its CRC-32",
    ),
    (
        "with a deflate stream cut short",
        lambda: zip_bytes([Member("a.xml", _SOME_TEXT, compressed=deflated(_SOME_TEXT)[:12])]),
        r"'a\.xml' does not inflate",
    ),
    (
        "with a member that is not a deflate stream",
        lambda: zip_bytes([Member("a.xml", _SOME_TEXT, compressed=b"\xff\xff\xff")]),
        r"'a\.xml' does not inflate",
    ),
    (
        "with a deflated member of no bytes",
        lambda: zip_bytes([Member("a.xml", compressed=b"")]),
        r"'a\.xml' does not inflate",
    ),
    (
        "whose zip64 locator points elsewhere",
        lambda: patched(_SOUND_ZIP64, _SOUND_ZIP64.index(_ZIP64_LOCATOR) + 8, struct.pack("<Q", 3)),
        r"zip64 end of central directory record is not where its locator says",
    ),
    (
        "whose zip64 end record carries more data",
        lambda: patched(
            _SOUND_ZIP64, _SOUND_ZIP64.index(_ZIP64_END_RECORD) + 4, struct.pack("<Q", 45)
        ),
        r"zip64 end of central directory record is not where its locator says",
    ),
    (
        "spanning several disks",
        lambda: patched(
            _SOUND_ZIP64, _SOUND_ZIP64.index(_ZIP64_LOCATOR) + 16, struct.pack("<I", 2)
        ),
        r"span several disks",
    ),
    (
        "whose zip64 directory does not end at its end record",
        lambda: patched(
            _SOUND_ZIP64, _SOUND_ZIP64.index(_ZIP64_END_RECORD) + 40, struct.pack("<Q", 1)
        ),
        r"does not end at the zip64 end record",
    ),
    (
        "whose zip64 extra field is too short",
        lambda: zip_bytes(
            [Member("a.xml", size=_UINT32_MAX, extra=_extra_field(1, struct.pack("<I", 0)))]
        ),
        r"'a\.xml' has a corrupt zip64 extra field",
    ),
    (
        "with two zip64 extra fields",
        lambda: zip_bytes([Member("a.xml", extra=_extra_field(1) + _extra_field(1))]),
        r"'a\.xml' has two zip64 extra fields",
    ),
    (
        "whose zip64 size is beyond any file",
        lambda: zip_bytes(
            [Member("a.xml", size=_UINT32_MAX, extra=_extra_field(1, struct.pack("<Q", 2**60)))]
        ),
        r"the size of 'a\.xml' is out of range",
    ),
    (
        "whose extra field runs past its entry",
        lambda: zip_bytes([Member("a.xml", extra=struct.pack("<HH", 0x9999, 50))]),
        r"'a\.xml' has a corrupt extra field",
    ),
    (
        "whose unicode path extra field renames the member",
        lambda: zip_bytes([Member("a.xml", extra=_unicode_path("a.xml", "b.xml"))]),
        r"'a\.xml' is given another name by its extra field",
    ),
    (
        "whose unicode path extra field is empty",
        lambda: zip_bytes([Member("a.xml", extra=_unicode_path("a.xml", ""))]),
        r"'a\.xml' is given another name by its extra field",
    ),
    (
        "whose unicode path extra field is too short",
        lambda: zip_bytes([Member("a.xml", extra=_extra_field(0x7075, b"\x01"))]),
        r"'a\.xml' has a corrupt unicode path extra field",
    ),
    (
        "whose unicode path extra field is not UTF-8",
        lambda: zip_bytes(
            [
                Member(
                    "a.xml",
                    extra=_extra_field(
                        0x7075, struct.pack("<BI", 1, zlib.crc32(b"a.xml")) + b"\xff"
                    ),
                )
            ]
        ),
        r"'a\.xml' has a corrupt unicode path extra field",
    ),
]


@pytest.mark.parametrize(
    ("build", "message"),
    [case[1:] for case in _MALFORMED],
    ids=[case[0] for case in _MALFORMED],
)
def test_an_archive_is_refused(build: Callable[[], bytes], message: str) -> None:
    with pytest.raises(UnreadableMemberError, match=message):
        decompressed_size_within(build(), _CAP)


def test_a_malformed_member_is_refused_even_when_no_reader_would_ask_for_it() -> None:
    archive = zip_bytes(
        [Member("word/document.xml", b"OUTER"), Member("never/read.bin", b"AAAA", crc=1)]
    )
    with pytest.raises(UnreadableMemberError, match=r"'never/read\.bin' does not match"):
        decompressed_size_within(archive, _CAP)


def test_a_streamed_member_is_read_by_its_entry_whatever_its_local_header_declares() -> None:
    archive = zip_bytes([Member("a.xml", b"AAAA", streamed=True, flags=DATA_DESCRIPTOR_FLAG)])
    assert _members(archive) == {"a.xml": b"AAAA"}


def test_stored_members_and_every_member_of_a_repeated_name_are_counted() -> None:
    archive = zip_bytes(
        [Member("a.bin", bytes(600), method=STORED), Member("a.bin", bytes(600), method=STORED)]
    )
    assert decompressed_size_within(archive, 1199) > 1199
    assert decompressed_size_within(archive, 1200) == 1200


def test_the_first_byte_past_the_cap_is_counted() -> None:
    archive = zip_bytes([Member("a.bin", bytes(100_000))])
    assert decompressed_size_within(archive, 99_999) > 99_999
    assert decompressed_size_within(archive, 100_000) == 100_000


def test_a_member_past_a_cap_the_members_before_it_have_used_up_is_counted() -> None:
    archive = zip_bytes([Member("a.bin", bytes(100), method=STORED), Member("b.bin", b"B")])
    assert decompressed_size_within(archive, 100) == 101


def test_a_bomb_is_over_the_cap_before_what_it_declares_is_looked_at() -> None:
    archive = zip_bytes([Member("a.bin", bytes(8 << 20), size=10, crc=1)])
    total = decompressed_size_within(archive, _CAP)
    assert _CAP < total <= _CAP + (1 << 16)
