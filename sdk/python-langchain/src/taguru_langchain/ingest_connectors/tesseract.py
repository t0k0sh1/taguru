"""The reference OCR adapter (taguru ADR 0062, issue #1116): Tesseract,
offline, behind the :class:`~.ocr.OcrAdapter` interface.

:class:`TesseractOcrAdapter` drives the ``tesseract`` program the operating
system installs, through ``pytesseract``; ``pypdfium2`` renders the pages of
a scanned PDF and ``Pillow`` decodes PNG and JPEG images. All three ride the
``ocr`` extra (``pip install "langchain-taguru[ocr]"``) and are imported only
when a request needs them, so a missing one — like a missing ``tesseract``
program or language pack — raises from :meth:`~TesseractOcrAdapter.recognize`,
which the calling connector reports in its ``ocr_required`` message instead
of failing the read (ADR 0062 §2.10).

It is used only when passed: ``PdfConnector(ocr_adapter=TesseractOcrAdapter())``
or ``ImageConnector(ocr_adapter=TesseractOcrAdapter())`` (§2.2).

Each bound is checked before the work it limits (§2.9): an image's pixel
count is read from its header before it is decoded, a PDF page's from its
size and the DPI before it is rendered, and only the first ``max_pages``
pages a request names are rendered. ``page_timeout`` seconds ends the
``tesseract`` process for one unit; decoding an image and rendering a page
are bounded by the pixel limit, not timed. A unit past a bound, or one the
engine fails on, yields no text and a ``partial_extraction`` diagnostic, and
the other units are still read.

The text keeps Tesseract's lines and blank lines; :func:`normalize_ocr_text`
removes a space between two CJK characters and little else (§2.4). The
TypeScript twin is ``tesseract.ts``; both read the shared fixture
``tests/fixtures/ocr/normalize.json``. The two run different Tesseract builds
with different language data, so they can recognize the same image
differently (§2.11).
"""

from __future__ import annotations

import importlib.util
import io
import math
import re
from collections.abc import Callable
from contextlib import ExitStack
from typing import TYPE_CHECKING, Any, Final

from taguru import Locator

from .document import Diagnostic, DiagnosticCode
from .ocr import OcrRecoveredText, OcrRequest, OcrResult

if TYPE_CHECKING:
    from PIL.Image import Image

_DEFAULT_LANGUAGES: Final = "jpn+eng"
_DEFAULT_DPI: Final = 300
# A3 at 300 DPI is about 17.5 million pixels; this leaves room for larger
# scans while keeping one page's RGB bitmap near 120 MiB.
_DEFAULT_MAX_PIXELS: Final = 40_000_000
_DEFAULT_MAX_PAGES: Final = 100
_DEFAULT_PAGE_TIMEOUT: Final = 60.0
# The longest timeout both SDKs can keep: Node's timers hold at most 2^31 - 1
# milliseconds and fire at once past it.
_MAX_PAGE_TIMEOUT: Final = 2_147_483
# What tesseract says when it cannot start at all, as opposed to failing on
# one image: a language's data is missing or unreadable.
_ENGINE_FAILURES: Final = ("Failed loading language", "Error opening data file")
# How many skipped pages a diagnostic names before it counts the rest.
_MAX_LISTED_PAGES: Final = 10

_PDF_SIGNATURE: Final = b"%PDF-"
_PNG_SIGNATURE: Final = b"\x89PNG\r\n\x1a\n"
_JPEG_SIGNATURE: Final = b"\xff\xd8\xff"
_IMAGE_TYPES: Final = frozenset({"image/png", "image/jpeg"})

_LANGUAGES: Final = re.compile(r"[A-Za-z0-9_]+(?:\+[A-Za-z0-9_]+)*")
_PAGE_NUMBER: Final = re.compile(r"[0-9]{1,9}")

# Han (with its radicals, extensions and compatibility block), kana, CJK
# punctuation and the half-width/full-width forms (ADR 0062 §2.4). Given as
# code points, so they read the same here and in tesseract.ts and no tool
# can turn them into the characters themselves.
_CJK_RANGES: Final = (
    (0x2E80, 0x2FDF),
    (0x3000, 0x303F),
    (0x3040, 0x309F),
    (0x30A0, 0x30FF),
    (0x31F0, 0x31FF),
    (0x3400, 0x4DBF),
    (0x4E00, 0x9FFF),
    (0xF900, 0xFAFF),
    (0xFF00, 0xFFEF),
    (0x20000, 0x3FFFF),
)
_CJK: Final = "".join(f"{chr(first)}-{chr(last)}" for first, last in _CJK_RANGES)
_CJK_SPACES: Final = re.compile(f"(?<=[{_CJK}]) +(?=[{_CJK}])")
_TRAILING_SPACES: Final = re.compile(r"[ \t]+$", re.MULTILINE)

_Diagnose = Callable[[DiagnosticCode, str], None]


def normalize_ocr_text(text: str) -> str:
    """Tesseract's output as the adapter returns it (ADR 0062 §2.4): line
    breaks unified to ``\\n``, form feeds dropped, spaces and tabs at a
    line's end dropped, a run of spaces between two CJK characters removed,
    and line breaks at either end dropped. Lines, and the blank lines between
    them, are otherwise kept as Tesseract gave them."""
    text = text.replace("\r\n", "\n").replace("\r", "\n").replace("\f", "")
    text = _TRAILING_SPACES.sub("", text)
    text = _CJK_SPACES.sub("", text)
    return text.strip("\n")


def _importable(module: str) -> bool:
    try:
        return importlib.util.find_spec(module) is not None
    except (ImportError, ValueError):
        # A module set to None in sys.modules, or one with no spec.
        return False


def _list(pages: list[int]) -> str:
    shown = ", ".join(str(page) for page in pages[:_MAX_LISTED_PAGES])
    remainder = len(pages) - _MAX_LISTED_PAGES
    if remainder > 0:
        shown += f", … and {remainder} more"
    return shown


def _content_kind(request: OcrRequest) -> str | None:
    """``"pdf"`` or ``"image"``: the declared content type when it is one of
    the three this adapter reads, otherwise the bytes' own signature."""
    if request.content_type == "application/pdf":
        return "pdf"
    if request.content_type in _IMAGE_TYPES:
        return "image"
    if request.content_type is not None:
        return None
    if request.content.startswith(_PDF_SIGNATURE):
        return "pdf"
    if request.content.startswith((_PNG_SIGNATURE, _JPEG_SIGNATURE)):
        return "image"
    return None


class _Unit:
    """One image to recognize: the locator its text answers, its pixel count
    (known before any decoding or rendering), and how to produce it."""

    __slots__ = ("label", "locator", "pixels", "produce")

    def __init__(
        self, locator: Locator, pixels: int, label: str, produce: Callable[[], Image]
    ) -> None:
        self.locator = locator
        self.pixels = pixels
        self.label = label
        self.produce = produce


class TesseractOcrAdapter:
    """Recognizes scanned PDF pages and PNG/JPEG images with Tesseract (ADR
    0062).

    ``languages`` (default ``"jpn+eng"``) is Tesseract's ``-l`` value;
    ``dpi`` (default 300) is the resolution PDF pages are rendered at.
    ``max_pixels`` (default 40 million) caps one image or rendered page,
    ``max_pages`` (default 100) the pages one request renders, and
    ``page_timeout`` (default 60 seconds) the time ``tesseract`` gets per
    unit. The ``tesseract`` program is found on ``PATH``, or where
    ``pytesseract.pytesseract.tesseract_cmd`` points.
    """

    def __init__(
        self,
        *,
        languages: str = _DEFAULT_LANGUAGES,
        dpi: int = _DEFAULT_DPI,
        max_pixels: int = _DEFAULT_MAX_PIXELS,
        max_pages: int = _DEFAULT_MAX_PAGES,
        page_timeout: float = _DEFAULT_PAGE_TIMEOUT,
    ) -> None:
        if _LANGUAGES.fullmatch(languages) is None:
            raise ValueError(f"languages must be codes joined by '+', got {languages!r}")
        # Written so that NaN fails it too, as in tesseract.ts.
        if not all(value > 0 for value in (dpi, max_pixels, max_pages, page_timeout)):
            raise ValueError("dpi, max_pixels, max_pages and page_timeout must be positive")
        if not page_timeout <= _MAX_PAGE_TIMEOUT:
            raise ValueError(f"page_timeout must be at most {_MAX_PAGE_TIMEOUT} seconds")
        self._languages = languages
        self._dpi = dpi
        self._max_pixels = max_pixels
        self._max_pages = max_pages
        self._page_timeout = page_timeout
        self._complete_version: str | None = None

    @property
    def name(self) -> str:
        return "taguru-tesseract"

    @property
    def version(self) -> str:
        """The installed Tesseract's version, every option that changes the
        recovered text, and whatever the adapter needs but cannot find, so
        that upgrading Tesseract, changing an option or installing what was
        missing re-reads what it recovered (ADR 0007 §10.1). Never raises: a
        connector reads it for its options digest, outside the adapter call,
        and :meth:`recognize` reports why something is missing. Cached once
        nothing is missing."""
        if self._complete_version is not None:
            return self._complete_version
        engine = "unavailable"
        missing = [module for module in ("pypdfium2", "PIL") if not _importable(module)]
        try:
            pytesseract = self._pytesseract()
            engine = str(pytesseract.get_tesseract_version())
            installed = set(pytesseract.get_languages(config=""))
            missing += [code for code in self._languages.split("+") if code not in installed]
        # pytesseract raises SystemExit, not an Exception, for a version it
        # cannot parse.
        except (Exception, SystemExit):  # noqa: BLE001 - recognize() reports the cause
            engine = "unavailable"
        version = (
            f"tesseract {engine}; lang={self._languages}; dpi={self._dpi}; "
            f"max_pixels={self._max_pixels}; max_pages={self._max_pages}; "
            f"page_timeout={self._page_timeout:g}"
        )
        if engine == "unavailable" or missing:
            # Not cached: once it is installed the version, and with it the
            # digest, changes.
            return version + (f"; missing={','.join(missing)}" if missing else "")
        self._complete_version = version
        return version

    def _pytesseract(self) -> Any:
        try:
            import pytesseract
        except ImportError as error:
            raise ImportError(
                "TesseractOcrAdapter requires pytesseract — "
                'install with pip install "langchain-taguru[ocr]"'
            ) from error
        return pytesseract

    def recognize(self, request: OcrRequest) -> OcrResult:
        """Recognizes the pages or the image ``request`` names. Raises only
        when the engine cannot run at all (a missing package, program or
        language pack); a unit past a bound, too slow or undecodable becomes
        a diagnostic."""
        pytesseract = self._pytesseract()
        # tesseract skips a language it has no data for, with a warning, and
        # still exits 0: jpn+eng with only eng installed would read Japanese
        # as English without a word. So the languages are checked first.
        installed = set(pytesseract.get_languages(config=""))
        missing = [code for code in self._languages.split("+") if code not in installed]
        if missing:
            raise RuntimeError(
                f"tesseract has no data for {', '.join(missing)} — install its language pack "
                "(tesseract-ocr-<lang> on Debian and Ubuntu)"
            )
        diagnostics: list[Diagnostic] = []

        def diagnose(code: DiagnosticCode, message: str) -> None:
            diagnostics.append(Diagnostic(code=code, message=message, source=request.source))

        texts: list[OcrRecoveredText] = []
        with ExitStack() as stack:
            kind = _content_kind(request)
            if kind == "pdf":
                units = self._pdf_units(request, stack, diagnose)
            elif kind == "image":
                units = self._image_units(request, stack, diagnose)
            else:
                diagnose(
                    "unsupported_format",
                    "OCR reads PDF, PNG and JPEG; got "
                    f"{request.content_type or 'content with no known signature'}",
                )
                units = []
            for unit in units:
                text = self._recognize_unit(pytesseract, unit, diagnose)
                if text:
                    texts.append(OcrRecoveredText(locator=unit.locator, text=text))
        return OcrResult(texts=tuple(texts), diagnostics=tuple(diagnostics))

    def _recognize_unit(self, pytesseract: Any, unit: _Unit, diagnose: _Diagnose) -> str:
        if unit.pixels > self._max_pixels:
            diagnose(
                "partial_extraction",
                f"OCR skipped {unit.label}: {unit.pixels} pixels "
                f"is over the {self._max_pixels}-pixel limit",
            )
            return ""
        try:
            image = unit.produce()
        except Exception as error:  # noqa: BLE001 - one unit's own decode or render
            diagnose("partial_extraction", f"OCR could not decode {unit.label}: {error}")
            return ""
        try:
            raw = pytesseract.image_to_string(
                image, lang=self._languages, timeout=self._page_timeout
            )
        except pytesseract.TesseractNotFoundError:
            raise
        except pytesseract.TesseractError as error:
            if any(failure in str(error) for failure in _ENGINE_FAILURES):
                raise
            diagnose("partial_extraction", f"OCR failed on {unit.label}: {error}")
            return ""
        except RuntimeError as error:
            # pytesseract's own timeout is a bare RuntimeError.
            if str(error) != "Tesseract process timeout":
                raise
            diagnose(
                "partial_extraction",
                f"OCR gave up on {unit.label} after {self._page_timeout:g} seconds",
            )
            return ""
        except Exception as error:  # noqa: BLE001 - pytesseract writing this image out
            diagnose("partial_extraction", f"OCR failed on {unit.label}: {error}")
            return ""
        return normalize_ocr_text(str(raw))

    def _pdf_units(self, request: OcrRequest, stack: ExitStack, diagnose: _Diagnose) -> list[_Unit]:
        try:
            import pypdfium2
        except ImportError as error:
            raise ImportError(
                "TesseractOcrAdapter renders PDF pages with pypdfium2 — "
                'install with pip install "langchain-taguru[ocr]"'
            ) from error
        try:
            document = pypdfium2.PdfDocument(request.content)
        except pypdfium2.PdfiumError as error:
            diagnose("corrupt", f"OCR could not open the PDF: {error}")
            return []
        stack.callback(document.close)

        page_count = len(document)
        wanted = self._requested_pages(request, page_count, diagnose)
        if len(wanted) > self._max_pages:
            diagnose(
                "partial_extraction",
                f"OCR skipped page(s) {_list(wanted[self._max_pages :])}: "
                f"over the {self._max_pages}-page limit",
            )
            wanted = wanted[: self._max_pages]

        scale = self._dpi / 72
        units: list[_Unit] = []
        for number in wanted:
            try:
                page = document[number - 1]
                stack.callback(page.close)
                width, height = page.get_size()
            except pypdfium2.PdfiumError as error:
                diagnose("partial_extraction", f"OCR could not open page {number}: {error}")
                continue
            pixels = math.ceil(width * scale) * math.ceil(height * scale)

            def produce(page: Any = page) -> Image:
                return page.render(scale=scale).to_pil()  # type: ignore[no-any-return]

            units.append(
                _Unit(Locator(kind="page", value=str(number)), pixels, f"page {number}", produce)
            )
        return units

    @staticmethod
    def _requested_pages(request: OcrRequest, page_count: int, diagnose: _Diagnose) -> list[int]:
        """The 1-based pages ``request`` names, in its order and once each;
        every page when it names none (ADR 0007 §10.1)."""
        if not request.locators:
            return list(range(1, page_count + 1))
        pages: list[int] = []
        ignored: list[str] = []
        for locator in request.locators:
            number = int(locator.value) if _PAGE_NUMBER.fullmatch(locator.value) else 0
            if locator.kind != "page" or not 1 <= number <= page_count:
                ignored.append(f"{locator.kind} {locator.value}")
            elif number not in pages:
                pages.append(number)
        if ignored:
            diagnose(
                "partial_extraction",
                f"OCR ignored locator(s) the {page_count}-page PDF has no page for: "
                + ", ".join(ignored),
            )
        return pages

    def _image_units(
        self, request: OcrRequest, stack: ExitStack, diagnose: _Diagnose
    ) -> list[_Unit]:
        try:
            from PIL import Image as PILImage
        except ImportError as error:
            raise ImportError(
                "TesseractOcrAdapter decodes images with Pillow — "
                'install with pip install "langchain-taguru[ocr]"'
            ) from error
        locator = Locator(kind="image", value="1")
        if request.locators and locator not in request.locators:
            diagnose("partial_extraction", "OCR reads an image only as {kind: image, value: 1}")
            return []
        if not request.content.startswith((_PNG_SIGNATURE, _JPEG_SIGNATURE)):
            diagnose("corrupt", "OCR could not open the image: its header gives no size")
            return []
        try:
            # Reads the header only: the pixels are decoded by load(), after
            # the bound has been checked.
            image = PILImage.open(io.BytesIO(request.content), formats=("PNG", "JPEG"))
        except PILImage.DecompressionBombError as error:
            # Pillow refuses to open an image far past its own limit before
            # this adapter sees the size; it is a bound, as in tesseract.ts.
            diagnose("partial_extraction", f"OCR skipped the image: {error}")
            return []
        except OSError as error:
            diagnose("corrupt", f"OCR could not open the image: {error}")
            return []
        stack.callback(image.close)
        width, height = image.size

        def produce() -> Image:
            image.load()
            return image

        return [_Unit(locator, width * height, "the image", produce)]
