"""The image connector (taguru ADR 0062, issue #1116): ``.png``/``.jpg``/
``.jpeg`` files into
:class:`~taguru_langchain.ingest_connectors.document.ConnectorDocument`,
their text recovered by an OCR adapter.

An image has no text layer of its own, so this connector reads one only
through a configured :class:`~.ocr.OcrAdapter` (ADR 0007 §10.1): it checks
the file's size and signature, hands the raw bytes to the adapter as one
``{"kind": "image", "value": "1"}`` unit, and keeps the recovered text only
if it clears ``min_chars`` non-whitespace characters, as ``PdfConnector``
does per page. Every paragraph of that text carries
``{"kind": "ocr_image", "value": "1"}``, so a citation shows the text is OCR
output (ADR 0062 §2.7). Without an adapter, or when the adapter recovers
nothing usable, the document is ``ocr_required``. The TypeScript twin is
``image.ts``; both read the shared fixture ``tests/fixtures/image/cases.json``.

Not in :func:`~.references.default_connectors`: without an adapter every
image would come back ``ocr_required`` (ADR 0062 §2.6). Pass
``ImageConnector(ocr_adapter=...)`` in the list given to a sync.
"""

from __future__ import annotations

import hashlib
from pathlib import Path
from typing import Final

from taguru import Locator

from .._extract import MAX_PASSAGE_BYTES, split_paragraphs
from .document import (
    ConnectorDocument,
    ConnectorMetadata,
    Diagnostic,
    DiagnosticCode,
    FingerprintInputs,
    LocatorEntry,
    options_digest,
)
from .ocr import OcrAdapter, OcrRequest
from .sources import check_source_id, file_source_id

PARSER_NAME: Final = "taguru-image-connector"
PARSER_VERSION: Final = "1.0.0"

# The suffixes this connector reads, each with the signature its bytes must
# start with and the content type the adapter is told (ADR 0062 §2.5.2).
_PNG: Final = ("image/png", b"\x89PNG\r\n\x1a\n")
_JPEG: Final = ("image/jpeg", b"\xff\xd8\xff")
_FORMATS: Final = {".png": _PNG, ".jpg": _JPEG, ".jpeg": _JPEG}

_DEFAULT_MAX_FILE_BYTES: Final = 64 * 1024 * 1024
# The same bar PdfConnector's `min_chars_per_page` sets for one page.
_DEFAULT_MIN_CHARS: Final = 16

# The one unit an image is asked about, and the kind its text is cited by.
_REQUEST_LOCATOR: Final = Locator(kind="image", value="1")
_TEXT_LOCATOR: Final = Locator(kind="ocr_image", value="1")

# The whitespace both twins skip when counting characters: Python's
# `str.isspace` and JavaScript's `\s` disagree on U+001C-U+001F, U+0085 and
# U+FEFF, so neither is used.
_BLANK: Final = frozenset(" \t\n\v\f\r                 　")

_EMPTY_SHA256: Final = hashlib.sha256(b"").hexdigest()


def _char_count(text: str) -> int:
    return sum(1 for char in text if char not in _BLANK)


class ImageConnector:
    """``.png``/``.jpg``/``.jpeg`` files, read through ``ocr_adapter``
    (ADR 0062). ``min_chars`` (default 16) is the non-whitespace character
    count the recovered text must reach; ``max_file_bytes`` (default 64 MiB)
    caps the file, checked by the read itself."""

    def __init__(
        self,
        *,
        ocr_adapter: OcrAdapter | None = None,
        min_chars: int = _DEFAULT_MIN_CHARS,
        max_file_bytes: int = _DEFAULT_MAX_FILE_BYTES,
    ) -> None:
        self._ocr_adapter = ocr_adapter
        self._min_chars = min_chars
        self._max_file_bytes = max_file_bytes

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
        return Path(reference).suffix.lower() in _FORMATS

    def _options_digest(self) -> str:
        return options_digest(
            {
                "min_chars": self._min_chars,
                "max_file_bytes": self._max_file_bytes,
                # The adapter's declared identity, as PdfConnector folds it
                # in (ADR 0007 §10.1).
                "ocr_adapter": (
                    None
                    if self._ocr_adapter is None
                    else f"{self._ocr_adapter.name}@{self._ocr_adapter.version}"
                ),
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
        image_format = _FORMATS.get(path.suffix.lower())
        content_type = image_format[0] if image_format is not None else None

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
        if image_format is None:
            return failure(
                "unsupported_format",
                f"unsupported extension {path.suffix!r} (only .png/.jpg/.jpeg)",
            )

        # One read capped at a byte past the limit: a size checked first and
        # read after could change in between.
        try:
            with path.open("rb") as handle:
                raw = handle.read(self._max_file_bytes + 1)
        except OSError as error:
            return failure("unreadable", str(error))
        if len(raw) > self._max_file_bytes:
            return failure(
                "content_too_large",
                f"the file exceeds the {self._max_file_bytes}-byte file cap",
            )
        # The raw bytes, before parsing (ADR 0007 §6.2).
        raw_content_sha256 = hashlib.sha256(raw).hexdigest()

        if not raw.startswith(image_format[1]):
            return failure(
                "corrupt",
                f"the file does not start with a {path.suffix.lower()} signature",
                raw_content_sha256,
            )
        if self._ocr_adapter is None:
            return failure(
                "ocr_required",
                "an image has no text layer; no OCR adapter is configured",
                raw_content_sha256,
            )

        request = OcrRequest(
            source=source,
            content=raw,
            content_type=image_format[0],
            locators=(_REQUEST_LOCATOR,),
        )
        try:
            result = self._ocr_adapter.recognize(request)
        except Exception as error:  # noqa: BLE001 - an adapter is arbitrary
            # external code; its own failure leaves the image unrecovered,
            # as PdfConnector leaves a page (ADR 0007 §10.1).
            return failure(
                "ocr_required",
                f"no text recovered from the image (OCR adapter failed: {error})",
                raw_content_sha256,
            )
        # Only a unit for the one requested locator counts, and only once it
        # clears the threshold; anything else the adapter returns is ignored.
        recovered = next(
            (
                unit.text
                for unit in result.texts
                if unit.locator == _REQUEST_LOCATOR and _char_count(unit.text) >= self._min_chars
            ),
            None,
        )
        # With `min_chars` at 0 an empty or blank text clears the threshold,
        # but it still yields no paragraph to keep.
        paragraphs = split_paragraphs(recovered) if recovered is not None else []
        if not paragraphs:
            # A failure carries one diagnostic, so the adapter's own reasons
            # (a bound it hit, a page it could not read) join its message.
            return failure(
                "ocr_required",
                "; ".join(
                    ["no text recovered from the image"]
                    + [diagnostic.message for diagnostic in result.diagnostics]
                ),
                raw_content_sha256,
            )

        text = "\n\n".join(paragraphs)
        if len(text.encode("utf-8")) > MAX_PASSAGE_BYTES:
            return failure(
                "content_too_large",
                f"the recovered text exceeds the {MAX_PASSAGE_BYTES}-byte passage cap",
                raw_content_sha256,
            )
        return ConnectorDocument(
            source=source,
            text=text,
            locators=tuple(
                LocatorEntry(paragraph=index, locator=_TEXT_LOCATOR)
                for index in range(len(paragraphs))
            ),
            metadata=ConnectorMetadata(
                origin_uri=source, display_name=display_name, content_type=content_type
            ),
            fingerprint_inputs=self._fingerprint(raw_content_sha256),
            diagnostics=tuple(result.diagnostics),
        )
