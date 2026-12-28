"""A zip writer for the package reader's tests (issue #1306): archives the
standard library does not write, such as one whose directory disagrees
with its members. The TypeScript twin's ``tests/zip.ts`` writes the same
layout."""

from __future__ import annotations

import dataclasses
import io
import struct
import zipfile
import zlib

STORED = 0
DEFLATED = 8
DATA_DESCRIPTOR_FLAG = 0x0008
UTF8_NAME_FLAG = 0x0800


@dataclasses.dataclass
class Member:
    """One member. ``streamed`` writes its sizes and CRC-32 after its data,
    as a writer that cannot seek does. The fields that default to ``None``
    replace what the writer would work out itself: ``compressed`` the bytes
    stored as data, ``local_name`` and ``local_flags`` the local header's,
    the others what the central directory entry declares."""

    name: str | bytes
    data: bytes = b""
    method: int = DEFLATED
    streamed: bool = False
    flags: int | None = None
    version_needed: int = 20
    extra: bytes = b""
    compressed: bytes | None = None
    local_name: bytes | None = None
    local_flags: int | None = None
    crc: int | None = None
    size: int | None = None
    compressed_size: int | None = None
    header_offset: int | None = None


def deflated(data: bytes) -> bytes:
    compressor = zlib.compressobj(9, zlib.DEFLATED, -zlib.MAX_WBITS)
    return compressor.compress(data) + compressor.flush()


def zip_bytes(
    members: list[Member],
    *,
    comment: bytes = b"",
    zip64: bool = False,
    prefix: bytes = b"",
    suffix: bytes = b"",
) -> bytes:
    """The archive holding ``members`` in order, after ``prefix`` and before
    ``suffix``. ``zip64`` writes the zip64 end record and its locator, and
    leaves the plain end record's counts, size and offset at their
    maximum."""
    body = bytearray()
    directory = bytearray()
    for member in members:
        name = member.name.encode("utf-8") if isinstance(member.name, str) else member.name
        flags = member.flags
        if flags is None:
            flags = (0 if name.isascii() else UTF8_NAME_FLAG) | (
                DATA_DESCRIPTOR_FLAG if member.streamed else 0
            )
        compressed = member.compressed
        if compressed is None:
            compressed = deflated(member.data) if member.method == DEFLATED else member.data
        crc = zlib.crc32(member.data) if member.crc is None else member.crc
        size = len(member.data) if member.size is None else member.size
        compressed_size = (
            len(compressed) if member.compressed_size is None else member.compressed_size
        )
        header_offset = len(body) if member.header_offset is None else member.header_offset
        local_name = name if member.local_name is None else member.local_name
        in_header = (0, 0, 0) if member.streamed else (crc, compressed_size, size)
        body += struct.pack(
            "<IHHHHHIIIHH",
            0x04034B50,
            member.version_needed,
            flags if member.local_flags is None else member.local_flags,
            member.method,
            0,
            0x21,
            *in_header,
            len(local_name),
            0,
        )
        body += local_name + compressed
        if member.streamed:
            body += struct.pack("<IIII", 0x08074B50, crc, compressed_size, size)
        directory += struct.pack(
            "<IHHHHHHIIIHHHHHII",
            0x02014B50,
            20,
            member.version_needed,
            flags,
            member.method,
            0,
            0x21,
            crc,
            compressed_size,
            size,
            len(name),
            len(member.extra),
            0,
            0,
            0,
            0,
            header_offset,
        )
        directory += name + member.extra
    end = bytearray()
    if zip64:
        end += struct.pack(
            "<IQHHIIQQQQ",
            0x06064B50,
            44,
            45,
            45,
            0,
            0,
            len(members),
            len(members),
            len(directory),
            len(body),
        )
        end += struct.pack("<IIQI", 0x07064B50, 0, len(body) + len(directory), 1)
        end += struct.pack(
            "<IHHHHIIH", 0x06054B50, 0, 0, 0xFFFF, 0xFFFF, 0xFFFFFFFF, 0xFFFFFFFF, len(comment)
        )
    else:
        count = min(len(members), 0xFFFF)
        end += struct.pack(
            "<IHHHHIIH", 0x06054B50, 0, 0, count, count, len(directory), len(body), len(comment)
        )
    return prefix + bytes(body) + bytes(directory) + bytes(end) + comment + suffix


def members_of(raw: bytes) -> list[Member]:
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        return [Member(info.filename, archive.read(info)) for info in archive.infolist()]


def patched(raw: bytes, offset: int, field: bytes) -> bytes:
    return raw[:offset] + field + raw[offset + len(field) :]
