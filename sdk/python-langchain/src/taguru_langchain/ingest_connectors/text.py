"""The reference connector (ADR 0007 §5, issue #347): ``.md``/``.txt`` files into
:class:`~taguru_langchain.ingest_connectors.document.ConnectorDocument`.

The minimal implementation the issue asks for — proof that the normalized
document contract reaches ``TaguruIngester`` end to end, not a full Markdown
parser. Heading extraction is a single-line ATX-heading heuristic (``#`` to
``######``, plus an optional closing sequence per the CommonMark rule that
it must be preceded by a space); anything more (setext headings, headings
sharing a paragraph with body text because a blank line is missing) is
simply not recognized as a section boundary, which degrades quietly, never
incorrectly — a paragraph that doesn't parse as a heading just carries no
``section``, exactly like ``taguru extract`` itself has never emitted
sections.

A Markdown pipe table becomes its own paragraph, with the blank lines it is
missing inserted into the text, and carries a ``table`` locator whose value
is its 1-based position among the document's tables (taguru ADR 0060) — the
same text and locators ``taguru extract`` writes for the file.
"""

from __future__ import annotations

import hashlib
import re
from pathlib import Path
from typing import Final

from taguru import Locator

from .._extract import MAX_PASSAGE_BYTES, split_paragraphs
from .._markdown_tables import separate_tables, table_paragraphs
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

PARSER_NAME: Final = "taguru-text-connector"
# 1.1.0 (ADR 0060): a .md file's tables are separated by blank lines and
# carry ``table`` locators.
PARSER_VERSION: Final = "1.1.0"

_SUPPORTED_SUFFIXES: Final = frozenset({".md", ".txt"})

# A single-line ATX heading: 1-6 '#', required whitespace, the title, and an
# optional closing '#' run that (per CommonMark) must itself be preceded by
# whitespace to count as a closer rather than literal trailing text (so
# "# C#" keeps its trailing '#', but "## Heading ##" does not).
_HEADING_RE = re.compile(r"^(#{1,6})[ \t]+(.*?)(?:[ \t]+#+)?$")

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()


def _byte_len(text: str) -> int:
    return len(text.encode("utf-8"))


class TextFileConnector:
    """Reference connector for ``.md``/``.txt`` files.

    ``extract_headings`` (default ``True``) controls whether ``.md`` ATX
    headings are emitted as ``sections`` — set ``False`` to reproduce a
    plain-text passage with no section metadata even for Markdown input.
    ``.txt`` never carries sections regardless of this flag: it has no
    heading syntax to extract.
    """

    def __init__(self, *, extract_headings: bool = True) -> None:
        self._extract_headings = extract_headings

    @property
    def parser(self) -> str:
        return PARSER_NAME

    @property
    def parser_version(self) -> str:
        return PARSER_VERSION

    @property
    def parse_options_digest(self) -> str:
        """The digest :meth:`read` would stamp into
        ``fingerprint_inputs.parse_options_digest`` for THIS instance's
        effective config, computable without reading anything (ADR 0007
        §6.3, added for issue #351's connector-level checkpoint: it gates
        skipping a re-parse before ever calling :meth:`read`, which needs
        the full candidate fingerprint up front)."""
        return self._options_digest()

    def supports(self, reference: str) -> bool:
        return Path(reference).suffix.lower() in _SUPPORTED_SUFFIXES

    def _options_digest(self) -> str:
        return options_digest({"extract_headings": self._extract_headings})

    def _fingerprint(self, raw_content_sha256: str) -> FingerprintInputs:
        return FingerprintInputs(
            raw_content_sha256=raw_content_sha256,
            parser=self.parser,
            parser_version=self.parser_version,
            parse_options_digest=self._options_digest(),
        )

    def _failure(
        self,
        *,
        source: str,
        display_name: str,
        content_type: str | None,
        code: DiagnosticCode,
        message: str,
        raw_content_sha256: str,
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

    def read(self, reference: str) -> ConnectorDocument:
        # `reference` itself is the source id — mirrors taguru extract's
        # `path.to_string_lossy()` verbatim (ADR 0007 §6.1), never a
        # `pathlib.Path`-normalized rewrite of it (Path silently drops a
        # leading "./", collapses "a//b", ...), which would make the same
        # caller-given reference mint two different source ids depending on
        # incidental spelling. `Path(reference)` is still used below, but
        # only for filesystem access (suffix/stat/read), never for identity.
        path = Path(reference)
        source = file_source_id(reference)
        display_name = path.name
        is_markdown = path.suffix.lower() == ".md"
        content_type = "text/markdown" if is_markdown else "text/plain"

        def failure(
            code: DiagnosticCode, message: str, raw_content_sha256: str = _EMPTY_SHA256
        ) -> ConnectorDocument:
            return self._failure(
                source=source,
                display_name=display_name,
                content_type=content_type,
                code=code,
                message=message,
                raw_content_sha256=raw_content_sha256,
            )

        source_diagnostic = check_source_id(source)
        if source_diagnostic is not None:
            return failure(source_diagnostic.code, source_diagnostic.message)

        if not self.supports(reference):
            return failure(
                "unsupported_format", f"unsupported extension {path.suffix!r} (only .md/.txt)"
            )

        try:
            size = path.stat().st_size
        except OSError as error:
            return failure("unreadable", str(error))
        if size > MAX_PASSAGE_BYTES:
            return failure(
                "content_too_large",
                f"{size} bytes exceeds the {MAX_PASSAGE_BYTES}-byte passage cap",
            )

        try:
            raw = path.read_bytes()
        except OSError as error:
            return failure("unreadable", str(error))
        raw_content_sha256 = hashlib.sha256(raw).hexdigest()

        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError as error:
            return failure("corrupt", str(error), raw_content_sha256)

        # paragraph.rs::split (and its Python twin, split_paragraphs) do no
        # normalization at all — a leading BOM would otherwise land inside
        # paragraph 0 verbatim. Mirrors src/extract.rs's read_document.
        text = text.removeprefix("﻿")

        locators: list[LocatorEntry] = []
        if is_markdown:
            # ADR 0060: a table becomes its own paragraph. The inserted
            # blank lines can carry a file just under the cap over it.
            text = separate_tables(text)
            if _byte_len(text) > MAX_PASSAGE_BYTES:
                return failure(
                    "content_too_large",
                    f"exceeds the {MAX_PASSAGE_BYTES}-byte passage cap once its tables "
                    "are separated by blank lines",
                    raw_content_sha256,
                )
            locators = [
                LocatorEntry(
                    paragraph=paragraph, locator=Locator(kind="table", value=str(position))
                )
                for position, paragraph in enumerate(table_paragraphs(text), start=1)
            ]

        sections: list[SectionEntry] = []
        title: str | None = None
        if is_markdown and self._extract_headings:
            sections, title = self._headings(text)

        return ConnectorDocument(
            source=source,
            text=text,
            locators=tuple(locators),
            sections=tuple(sections),
            metadata=ConnectorMetadata(
                origin_uri=source,
                display_name=display_name,
                title=title,
                content_type=content_type,
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
        )

    def _headings(self, text: str) -> tuple[list[SectionEntry], str | None]:
        """One pass over ``split_paragraphs(text)`` yielding both the
        section entries and the title, so a single-line-ATX-heading
        paragraph is matched against ``_HEADING_RE`` once rather than
        twice (previously two independent methods, one per result).

        A section entry is one per paragraph whose ENTIRE content is a
        single ATX heading line — never a heading sharing a paragraph
        with body text, since that would require guessing where the
        heading ends without a blank-line boundary to trust. Paragraph
        indices are ``split_paragraphs(text)``'s own indices, the exact
        contract ADR 0007 §5 requires (a connector never numbers its own
        paragraphs).

        The title is the first H1 (``# ...``) heading, if any — evaluated
        independently of a section entry's ``MAX_SECTION_BYTES`` cap,
        since a title is metadata, not a citation locator, and carries no
        wire-level size limit of its own.
        """
        entries: list[SectionEntry] = []
        title: str | None = None
        for index, paragraph in enumerate(split_paragraphs(text)):
            match = _HEADING_RE.match(paragraph)
            if match is None:
                continue
            label = match.group(2).strip()
            if title is None and len(match.group(1)) == 1 and label:
                title = label
            if label and _byte_len(label) <= MAX_SECTION_BYTES:
                entries.append(SectionEntry(paragraph=index, section=label))
        return entries, title
