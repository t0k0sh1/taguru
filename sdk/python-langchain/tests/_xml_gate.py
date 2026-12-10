"""Part rewrites for the shared XML gate's connector tests (issue #1171):
one per gate rule, applied to a part's UTF-8 text. The TypeScript twin's
docx and pptx tests apply the same rewrites."""

from __future__ import annotations

import io
import re
import zipfile
from collections.abc import Callable


def _declared(xml: str, encoding: str) -> str:
    """``xml`` with its XML declaration naming ``encoding``."""
    body = re.sub(r"^<\?xml[^>]*\?>", "", xml)
    return f'<?xml version="1.0" encoding="{encoding}" standalone="yes"?>{body}'


GATE_REWRITES: dict[str, Callable[[str], bytes]] = {
    "dtd_entity": lambda xml: (
        re.sub(r"^(<\?xml[^>]*\?>)?", r'\1<!DOCTYPE x [<!ENTITY e "hello">]>', xml, count=1)
        .replace(">hello<", ">&e;<")
        .encode("utf-8")
    ),
    "shift_jis": lambda xml: _declared(xml, "Shift_JIS").encode("utf-8"),
    "utf8_name": lambda xml: _declared(xml, "utf8").encode("utf-8"),
    "control_char": lambda xml: (xml + "<!--\x01-->").encode("utf-8"),
    "utf16_over_utf8": lambda xml: _declared(xml, "UTF-16").encode("utf-8"),
    "invalid_utf8": lambda xml: xml.encode("utf-8") + b"<!--\xe9-->",
    "utf16_without_bom": lambda xml: _declared(xml, "UTF-16").encode("utf-16-le"),
}


def rewritten(raw: bytes, part: str, rewrite: str) -> bytes:
    """``raw`` with ``part`` rewritten by ``GATE_REWRITES[rewrite]``."""
    source = zipfile.ZipFile(io.BytesIO(raw))
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name in source.namelist():
            data = source.read(name)
            if name == part:
                data = GATE_REWRITES[rewrite](data.decode("utf-8"))
            archive.writestr(name, data)
    return buffer.getvalue()


def with_member(raw: bytes, name: str, data: bytes) -> bytes:
    """``raw`` with one more member, written after every other."""
    source = zipfile.ZipFile(io.BytesIO(raw))
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for member in source.namelist():
            archive.writestr(member, source.read(member))
        archive.writestr(name, data)
    return buffer.getvalue()


def with_shadowed_core_properties(raw: bytes, rewrite: str) -> bytes:
    """``raw`` with a second core-properties part, ``docProps/shadowed.xml``
    rewritten by ``GATE_REWRITES[rewrite]``, related from ``_rels/.rels``
    under the same ``Id`` as ``docProps/core.xml`` and before it. Both
    languages load it; a relationship map keyed by ``Id`` keeps only the
    later one."""
    source = zipfile.ZipFile(io.BytesIO(raw))
    core = source.read("docProps/core.xml").decode("utf-8")
    rels = source.read("_rels/.rels").decode("utf-8")
    match = re.search(r"<Relationship [^>]*Target=\"/?docProps/core\.xml\"[^>]*/>", rels)
    assert match is not None
    shadow = match.group().replace("docProps/core.xml", "docProps/shadowed.xml")
    types = source.read("[Content_Types].xml").decode("utf-8")
    override = re.search(r"<Override [^>]*PartName=\"/docProps/core\.xml\"[^>]*/>", types)
    assert override is not None
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
        for name in source.namelist():
            data = source.read(name)
            if name == "_rels/.rels":
                data = rels.replace(match.group(), shadow + match.group()).encode("utf-8")
            elif name == "[Content_Types].xml":
                extra = override.group().replace("core.xml", "shadowed.xml")
                data = types.replace(override.group(), override.group() + extra).encode("utf-8")
            archive.writestr(name, data)
        archive.writestr("docProps/shadowed.xml", GATE_REWRITES[rewrite](core))
    return buffer.getvalue()
