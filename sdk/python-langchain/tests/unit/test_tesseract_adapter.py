"""TesseractOcrAdapter (taguru ADR 0062, issue #1116).

The text rule runs the shared fixture the TypeScript twin reads too. The
bounds and failure paths stub the engine, so they pin what happens around
it. The real-engine tests at the end recognize committed images and skip
when the `tesseract` program or its Japanese data is not installed; they
check words, never a whole recognition result, since Tesseract builds and
language data differ between machines.
"""

from __future__ import annotations

import json
import os
import shutil
import sys
from pathlib import Path
from typing import Any

import pypdfium2
import pytesseract
import pytest
from PIL import Image as PILImage
from PIL import ImageFile
from taguru import Locator

from taguru_langchain.ingest_connectors import ImageConnector, PdfConnector
from taguru_langchain.ingest_connectors.ocr import OcrRequest
from taguru_langchain.ingest_connectors.tesseract import TesseractOcrAdapter, normalize_ocr_text

_REPO = Path(__file__).resolve().parents[4]
_FIXTURES = _REPO / "tests" / "fixtures" / "ocr"
_NORMALIZE: list[dict[str, str]] = json.loads(
    (_FIXTURES / "normalize.json").read_text(encoding="utf-8")
)["cases"]
_PNG = (_FIXTURES / "invoice.png").read_bytes()
_JPEG = (_FIXTURES / "invoice.jpg").read_bytes()
_PDF = (_FIXTURES / "scanned.pdf").read_bytes()
# The committed images are 1400 x 400; each PDF page renders to 2800 x 800
# at the default 300 DPI.
_IMAGE_PIXELS = 1400 * 400
_PAGE_PIXELS = 2800 * 800


def _request(
    content: bytes, content_type: str | None, locators: tuple[Locator, ...] = ()
) -> OcrRequest:
    return OcrRequest(source="doc", content=content, content_type=content_type, locators=locators)


def _page(number: int) -> Locator:
    return Locator(kind="page", value=str(number))


@pytest.fixture(autouse=True)
def languages_installed(monkeypatch: pytest.MonkeyPatch) -> None:
    """jpn and eng installed, whatever this machine has; a test that needs
    otherwise patches it again."""
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng", "jpn", "osd"])


@pytest.fixture
def engine(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    """Replaces the engine call with one that records the image it is given
    and answers ``"認識 結果"``."""
    calls: list[Any] = []

    def image_to_string(image: Any, *, lang: str, timeout: float) -> str:
        calls.append(image)
        return "認識 結果\n\f"

    monkeypatch.setattr(pytesseract, "image_to_string", image_to_string)
    return calls


@pytest.fixture
def no_decoding(monkeypatch: pytest.MonkeyPatch) -> None:
    """Fails the test if any image is decoded or any PDF page rendered."""

    def refuse(*_: Any, **__: Any) -> Any:
        raise AssertionError("decoded or rendered before the bound was checked")

    monkeypatch.setattr(ImageFile.ImageFile, "load", refuse)
    monkeypatch.setattr(pypdfium2.PdfPage, "render", refuse)


# --- the text rule ---------------------------------------------------------


def test_the_normalize_fixture_keeps_its_cases() -> None:
    assert len(_NORMALIZE) >= 15


@pytest.mark.parametrize("case", _NORMALIZE, ids=[case["name"] for case in _NORMALIZE])
def test_normalize_ocr_text(case: dict[str, str]) -> None:
    assert normalize_ocr_text(case["input"]) == case["expected"]


# --- options and identity --------------------------------------------------


@pytest.mark.parametrize("languages", ["", "jpn+", "+eng", "jpn eng", "jpn;rm", "../eng"])
def test_languages_must_be_codes_joined_by_plus(languages: str) -> None:
    with pytest.raises(ValueError, match="languages"):
        TesseractOcrAdapter(languages=languages)


@pytest.mark.parametrize(
    "option", [{"dpi": 0}, {"max_pixels": 0}, {"max_pages": 0}, {"page_timeout": 0}]
)
def test_bounds_must_be_positive(option: dict[str, Any]) -> None:
    with pytest.raises(ValueError, match="positive"):
        TesseractOcrAdapter(**option)


def test_a_timeout_that_is_not_a_number_is_refused() -> None:
    with pytest.raises(ValueError, match="positive"):
        TesseractOcrAdapter(page_timeout=float("nan"))


@pytest.mark.parametrize("page_timeout", [2_147_483.5, float("inf")])
def test_the_timeout_must_fit_both_sdks(page_timeout: float) -> None:
    with pytest.raises(ValueError, match="at most 2147483 seconds"):
        TesseractOcrAdapter(page_timeout=page_timeout)
    TesseractOcrAdapter(page_timeout=2_147_483)


@pytest.fixture
def installed(monkeypatch: pytest.MonkeyPatch) -> None:
    """Tesseract 5.5.5, whatever this machine has (with jpn and eng, as
    every test here has)."""
    monkeypatch.setattr(pytesseract, "get_tesseract_version", lambda: "5.5.5")


@pytest.mark.usefixtures("installed")
def test_version_names_every_option_that_changes_the_text() -> None:
    adapter = TesseractOcrAdapter(
        languages="eng", dpi=200, max_pixels=1000, max_pages=3, page_timeout=1.5
    )
    assert adapter.name == "taguru-tesseract"
    assert adapter.version == (
        "tesseract 5.5.5; lang=eng; dpi=200; max_pixels=1000; max_pages=3; page_timeout=1.5"
    )
    assert TesseractOcrAdapter().version == (
        "tesseract 5.5.5; lang=jpn+eng; dpi=300; max_pixels=40000000; max_pages=100; "
        "page_timeout=60"
    )


def test_version_never_raises_without_the_program_and_does_not_cache_that(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(pytesseract.pytesseract, "tesseract_cmd", "/nonexistent/tesseract")
    adapter = TesseractOcrAdapter()
    assert adapter.version.startswith("tesseract unavailable; ")
    monkeypatch.setattr(pytesseract, "get_tesseract_version", lambda: "5.5.5")
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng", "jpn"])
    assert adapter.version.startswith("tesseract 5.5.5; ")


def test_version_names_what_is_missing_until_it_is_installed(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(pytesseract, "get_tesseract_version", lambda: "5.5.5")
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng"])
    monkeypatch.setitem(sys.modules, "pypdfium2", None)
    adapter = TesseractOcrAdapter()
    assert adapter.version.endswith("; page_timeout=60; missing=pypdfium2,jpn")
    monkeypatch.delitem(sys.modules, "pypdfium2")
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng", "jpn"])
    complete = adapter.version
    assert complete.endswith("; page_timeout=60")
    # Cached once complete: the engine is not asked again.
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": [])
    assert adapter.version == complete


def test_version_survives_a_version_pytesseract_cannot_parse(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def unparsable() -> str:
        raise SystemExit('Invalid tesseract version: "x"')

    monkeypatch.setattr(pytesseract, "get_tesseract_version", unparsable)
    assert TesseractOcrAdapter().version.startswith("tesseract unavailable; ")


# --- missing packages (ADR 0062 §2.10) -------------------------------------


@pytest.mark.parametrize(
    ("module", "content", "content_type"),
    [
        ("pytesseract", _PNG, "image/png"),
        ("pypdfium2", _PDF, "application/pdf"),
        ("PIL", _PNG, "image/png"),
    ],
)
def test_a_missing_package_fails_the_call_with_an_install_hint(
    module: str, content: bytes, content_type: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setitem(sys.modules, module, None)
    adapter = TesseractOcrAdapter()
    with pytest.raises(ImportError, match=r'pip install "langchain-taguru\[ocr\]"'):
        adapter.recognize(_request(content, content_type))
    if module == "pytesseract":
        assert adapter.version.startswith("tesseract unavailable; ")


def test_the_connector_names_a_missing_package(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setitem(sys.modules, "pytesseract", None)
    image = tmp_path / "invoice.png"
    image.write_bytes(_PNG)
    document = ImageConnector(ocr_adapter=TesseractOcrAdapter()).read(str(image))
    assert [d.code for d in document.diagnostics] == ["ocr_required"]
    assert 'pip install "langchain-taguru[ocr]"' in document.diagnostics[0].message


# --- dispatch --------------------------------------------------------------


def test_an_unknown_content_type_is_unsupported(engine: list[Any]) -> None:
    result = TesseractOcrAdapter().recognize(_request(_PNG, "image/gif"))
    assert result.texts == ()
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("unsupported_format", "OCR reads PDF, PNG and JPEG; got image/gif")
    ]
    assert engine == []


def test_content_without_a_type_is_dispatched_by_its_signature(engine: list[Any]) -> None:
    adapter = TesseractOcrAdapter()
    for content in (_PNG, _JPEG):
        result = adapter.recognize(_request(content, None))
        assert [(t.locator, t.text) for t in result.texts] == [
            (Locator(kind="image", value="1"), "認識結果")
        ]
    result = adapter.recognize(_request(_PDF, None))
    assert [t.locator for t in result.texts] == [_page(1), _page(2)]
    result = adapter.recognize(_request(b"GIF89a", None))
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("unsupported_format", "OCR reads PDF, PNG and JPEG; got content with no known signature")
    ]


def test_an_image_answers_its_one_locator(engine: list[Any]) -> None:
    result = TesseractOcrAdapter().recognize(
        _request(_PNG, "image/png", (Locator(kind="image", value="1"),))
    )
    assert [(t.locator, t.text) for t in result.texts] == [
        (Locator(kind="image", value="1"), "認識結果")
    ]
    assert result.diagnostics == ()
    assert engine[0].size == (1400, 400)


def test_an_image_asked_for_another_locator_is_not_read(engine: list[Any]) -> None:
    result = TesseractOcrAdapter().recognize(_request(_PNG, "image/png", (_page(1),)))
    assert result.texts == ()
    assert [d.code for d in result.diagnostics] == ["partial_extraction"]
    assert engine == []


def test_a_pdf_answers_the_pages_it_is_asked_for(engine: list[Any]) -> None:
    result = TesseractOcrAdapter().recognize(_request(_PDF, "application/pdf", (_page(2),)))
    assert [t.locator for t in result.texts] == [_page(2)]
    assert [image.size for image in engine] == [(2800, 800)]


def test_a_pdf_ignores_locators_it_has_no_page_for(engine: list[Any]) -> None:
    locators = (
        _page(3),
        Locator(kind="image", value="1"),
        _page(0),
        Locator(kind="page", value="x"),
        _page(1),
        _page(1),
    )
    result = TesseractOcrAdapter().recognize(_request(_PDF, "application/pdf", locators))
    assert [t.locator for t in result.texts] == [_page(1)]
    assert [(d.code, d.message) for d in result.diagnostics] == [
        (
            "partial_extraction",
            "OCR ignored locator(s) the 2-page PDF has no page for: "
            "page 3, image 1, page 0, page x",
        )
    ]
    assert len(engine) == 1


def test_undecodable_content_is_corrupt(engine: list[Any]) -> None:
    adapter = TesseractOcrAdapter()
    image = adapter.recognize(_request(b"\x89PNG\r\n\x1a\nbroken", "image/png"))
    pdf = adapter.recognize(_request(b"%PDF-1.7 broken", "application/pdf"))
    assert [d.code for d in image.diagnostics] == ["corrupt"]
    assert [d.code for d in pdf.diagnostics] == ["corrupt"]
    assert image.texts == pdf.texts == ()
    assert engine == []


@pytest.mark.parametrize("content_type", ["image/png", "image/jpeg"])
@pytest.mark.parametrize("suffix", ["gif", "bmp", "tiff", "webp"])
@pytest.mark.usefixtures("no_decoding")
def test_an_image_that_is_neither_png_nor_jpeg_is_corrupt(
    suffix: str, content_type: str, engine: list[Any]
) -> None:
    content = (_FIXTURES / "not-png-or-jpeg" / f"image.{suffix}").read_bytes()
    result = TesseractOcrAdapter().recognize(_request(content, content_type))
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("corrupt", "OCR could not open the image: its header gives no size")
    ]
    assert result.texts == ()
    assert engine == []


@pytest.mark.parametrize("signature", [b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff"])
def test_an_image_another_format_hides_behind_a_png_or_jpeg_signature_is_corrupt(
    signature: bytes, engine: list[Any]
) -> None:
    content = bytearray(786432)
    content[: len(signature)] = signature
    content[2048:2052] = b"PCD_"
    result = TesseractOcrAdapter().recognize(_request(bytes(content), "image/png"))
    assert [d.code for d in result.diagnostics] == ["corrupt"]
    assert result.texts == ()
    assert engine == []


def test_an_image_whose_pixels_fail_to_decode_is_a_diagnostic(engine: list[Any]) -> None:
    truncated = _PNG[: len(_PNG) // 2]
    result = TesseractOcrAdapter().recognize(_request(truncated, "image/png"))
    assert result.texts == ()
    assert [d.code for d in result.diagnostics] == ["partial_extraction"]
    assert result.diagnostics[0].message.startswith("OCR could not decode the image: ")
    assert engine == []


def test_a_blank_recognition_is_no_text(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(pytesseract, "image_to_string", lambda *_, **__: " \n\f")
    result = TesseractOcrAdapter().recognize(_request(_PNG, "image/png"))
    assert result.texts == ()
    assert result.diagnostics == ()


# --- bounds, before the work -----------------------------------------------


@pytest.mark.usefixtures("no_decoding")
def test_an_image_over_the_pixel_bound_is_never_decoded(engine: list[Any]) -> None:
    adapter = TesseractOcrAdapter(max_pixels=_IMAGE_PIXELS - 1)
    result = adapter.recognize(_request(_PNG, "image/png"))
    assert result.texts == ()
    assert [(d.code, d.message) for d in result.diagnostics] == [
        (
            "partial_extraction",
            f"OCR skipped the image: {_IMAGE_PIXELS} pixels is over the "
            f"{_IMAGE_PIXELS - 1}-pixel limit",
        )
    ]
    assert engine == []


def test_an_image_pillow_refuses_as_a_bomb_is_a_bound(
    engine: list[Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(PILImage, "MAX_IMAGE_PIXELS", 1000)
    result = TesseractOcrAdapter().recognize(_request(_PNG, "image/png"))
    assert result.texts == ()
    assert [d.code for d in result.diagnostics] == ["partial_extraction"]
    assert result.diagnostics[0].message.startswith("OCR skipped the image: ")
    assert engine == []


def test_an_image_at_the_pixel_bound_is_read(engine: list[Any]) -> None:
    result = TesseractOcrAdapter(max_pixels=_IMAGE_PIXELS).recognize(_request(_PNG, "image/png"))
    assert len(result.texts) == 1


@pytest.mark.usefixtures("no_decoding")
def test_a_page_over_the_pixel_bound_is_never_rendered(engine: list[Any]) -> None:
    adapter = TesseractOcrAdapter(max_pixels=_PAGE_PIXELS - 1)
    result = adapter.recognize(_request(_PDF, "application/pdf", (_page(1),)))
    assert result.texts == ()
    assert [(d.code, d.message) for d in result.diagnostics] == [
        (
            "partial_extraction",
            f"OCR skipped page 1: {_PAGE_PIXELS} pixels is over the {_PAGE_PIXELS - 1}-pixel limit",
        )
    ]
    assert engine == []


def test_the_dpi_sets_a_page_s_pixels(engine: list[Any]) -> None:
    # 150 DPI renders a 672 x 192-point page at 1400 x 400.
    adapter = TesseractOcrAdapter(dpi=150, max_pixels=_IMAGE_PIXELS)
    result = adapter.recognize(_request(_PDF, "application/pdf", (_page(1),)))
    assert len(result.texts) == 1
    assert engine[0].size == (1400, 400)


def test_pages_past_the_page_bound_are_never_rendered(
    engine: list[Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    rendered: list[int] = []
    render = pypdfium2.PdfPage.render

    def counting_render(page: Any, **kwargs: Any) -> Any:
        rendered.append(1)
        return render(page, **kwargs)

    monkeypatch.setattr(pypdfium2.PdfPage, "render", counting_render)
    result = TesseractOcrAdapter(max_pages=1).recognize(_request(_PDF, "application/pdf"))
    assert [t.locator for t in result.texts] == [_page(1)]
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("partial_extraction", "OCR skipped page(s) 2: over the 1-page limit")
    ]
    assert len(rendered) == 1


def test_the_page_bound_follows_the_request_s_order(engine: list[Any]) -> None:
    result = TesseractOcrAdapter(max_pages=1).recognize(
        _request(_PDF, "application/pdf", (_page(2), _page(1)))
    )
    assert [t.locator for t in result.texts] == [_page(2)]
    assert result.diagnostics[0].message == "OCR skipped page(s) 1: over the 1-page limit"


def test_a_unit_that_times_out_is_a_diagnostic_and_the_next_one_runs(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    timeouts: list[float] = []

    def image_to_string(image: Any, *, lang: str, timeout: float) -> str:
        timeouts.append(timeout)
        if len(timeouts) == 1:
            raise RuntimeError("Tesseract process timeout")
        return "二 ページ 目"

    monkeypatch.setattr(pytesseract, "image_to_string", image_to_string)
    result = TesseractOcrAdapter(page_timeout=2.5).recognize(_request(_PDF, "application/pdf"))
    assert [(t.locator, t.text) for t in result.texts] == [(_page(2), "二ページ目")]
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("partial_extraction", "OCR gave up on page 1 after 2.5 seconds")
    ]
    assert timeouts == [2.5, 2.5]


@pytest.mark.parametrize(
    "message",
    [
        "Failed loading language 'xyz'",
        "Error opening data file /usr/share/tessdata/xyz.traineddata",
    ],
)
def test_an_engine_that_cannot_start_fails_the_call(
    message: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    def image_to_string(*_: Any, **__: Any) -> str:
        raise pytesseract.TesseractError(1, message)

    monkeypatch.setattr(pytesseract, "image_to_string", image_to_string)
    with pytest.raises(pytesseract.TesseractError):
        TesseractOcrAdapter().recognize(_request(_PNG, "image/png"))


def test_a_language_without_data_fails_the_call_before_any_work(
    engine: list[Any], tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # tesseract itself would skip jpn with a warning and exit 0.
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng", "osd"])
    adapter = TesseractOcrAdapter()
    with pytest.raises(RuntimeError, match="tesseract has no data for jpn — install"):
        adapter.recognize(_request(_PNG, "image/png"))
    assert engine == []
    image = tmp_path / "invoice.png"
    image.write_bytes(_PNG)
    document = ImageConnector(ocr_adapter=adapter).read(str(image))
    assert [d.code for d in document.diagnostics] == ["ocr_required"]
    assert "tesseract has no data for jpn" in document.diagnostics[0].message


@pytest.mark.parametrize(
    ("options", "request_"),
    [
        pytest.param(
            {"max_pixels": 1}, _request(_PNG, "image/png"), id="image over the pixel limit"
        ),
        pytest.param({}, _request(_PNG, "image/gif"), id="content it does not read"),
        pytest.param({}, _request(_PDF, "application/pdf"), id="pdf"),
    ],
)
@pytest.mark.usefixtures("no_decoding")
def test_a_language_without_data_fails_the_call_before_reading_the_content(
    options: dict[str, Any],
    request_: OcrRequest,
    engine: list[Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(pytesseract, "get_languages", lambda config="": ["eng", "osd"])
    with pytest.raises(RuntimeError, match="tesseract has no data for xyz — install"):
        TesseractOcrAdapter(languages="xyz", **options).recognize(request_)
    assert engine == []


@pytest.mark.parametrize(
    ("error", "shown"),
    [
        (pytesseract.TesseractError(1, "Image too small to scale!!"), "Image too small"),
        (OSError("cannot write mode P as JPEG"), "cannot write mode P"),
    ],
)
def test_a_page_the_engine_fails_on_is_a_diagnostic_and_the_next_one_runs(
    error: Exception, shown: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[int] = []

    def image_to_string(*_: Any, **__: Any) -> str:
        calls.append(1)
        if len(calls) == 1:
            raise error
        return "二 ページ 目"

    monkeypatch.setattr(pytesseract, "image_to_string", image_to_string)
    result = TesseractOcrAdapter().recognize(_request(_PDF, "application/pdf"))
    assert [(t.locator, t.text) for t in result.texts] == [(_page(2), "二ページ目")]
    assert [d.code for d in result.diagnostics] == ["partial_extraction"]
    assert result.diagnostics[0].message.startswith("OCR failed on page 1: ")
    assert shown in result.diagnostics[0].message


def test_a_page_that_will_not_load_is_a_diagnostic_and_the_next_one_runs(
    engine: list[Any], monkeypatch: pytest.MonkeyPatch
) -> None:
    get_item = pypdfium2.PdfDocument.__getitem__

    def failing_get_item(document: Any, index: int) -> Any:
        if index == 0:
            raise pypdfium2.PdfiumError("Failed to load page.")
        return get_item(document, index)

    monkeypatch.setattr(pypdfium2.PdfDocument, "__getitem__", failing_get_item)
    result = TesseractOcrAdapter().recognize(_request(_PDF, "application/pdf"))
    assert [t.locator for t in result.texts] == [_page(2)]
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("partial_extraction", "OCR could not open page 1: Failed to load page.")
    ]


def test_a_missing_program_fails_the_call_and_the_connector_names_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(pytesseract.pytesseract, "tesseract_cmd", "/nonexistent/tesseract")
    adapter = TesseractOcrAdapter()
    with pytest.raises(pytesseract.TesseractNotFoundError):
        adapter.recognize(_request(_PNG, "image/png"))
    image = tmp_path / "invoice.png"
    image.write_bytes(_PNG)
    document = ImageConnector(ocr_adapter=adapter).read(str(image))
    assert document.text == ""
    assert [d.code for d in document.diagnostics] == ["ocr_required"]
    assert "OCR adapter failed: " in document.diagnostics[0].message


# --- the real engine -------------------------------------------------------


def _has_japanese_engine() -> bool:
    if shutil.which("tesseract") is None:
        return False
    try:
        return {"jpn", "eng"} <= set(pytesseract.get_languages(config=""))
    except Exception:  # noqa: BLE001 - any failure means no usable engine
        return False


# CI installs the engine and sets this, so a broken install fails there
# instead of skipping.
if os.environ.get("TAGURU_REQUIRE_TESSERACT") == "1" and not _has_japanese_engine():
    raise RuntimeError("TAGURU_REQUIRE_TESSERACT is set but tesseract with jpn and eng is missing")

real_engine = pytest.mark.skipif(
    not _has_japanese_engine(), reason="tesseract with jpn and eng data is not installed"
)


@real_engine
@pytest.mark.parametrize("name", ["invoice.png", "invoice.jpg"])
def test_the_engine_reads_a_japanese_image(name: str) -> None:
    document = ImageConnector(ocr_adapter=TesseractOcrAdapter()).read(str(_FIXTURES / name))
    assert document.diagnostics == ()
    assert "請求書" in document.text
    assert "期限" in document.text
    assert {entry.locator for entry in document.locators} == {Locator(kind="ocr_image", value="1")}


@real_engine
def test_the_engine_s_own_timeout_is_a_diagnostic_per_page() -> None:
    adapter = TesseractOcrAdapter(page_timeout=0.001)
    result = adapter.recognize(_request(_PDF, "application/pdf"))
    assert result.texts == ()
    assert [(d.code, d.message) for d in result.diagnostics] == [
        ("partial_extraction", "OCR gave up on page 1 after 0.001 seconds"),
        ("partial_extraction", "OCR gave up on page 2 after 0.001 seconds"),
    ]
    document = PdfConnector(ocr_adapter=adapter).read(str(_FIXTURES / "scanned.pdf"))
    assert [d.code for d in document.diagnostics] == ["ocr_required"]
    assert "OCR gave up on page 2 after 0.001 seconds" in document.diagnostics[0].message


@real_engine
def test_the_engine_reads_a_scanned_pdf_page_by_page() -> None:
    document = PdfConnector(ocr_adapter=TesseractOcrAdapter()).read(str(_FIXTURES / "scanned.pdf"))
    assert document.diagnostics == ()
    by_page: dict[str, list[str]] = {}
    paragraphs = document.text.split("\n\n")
    for entry in document.locators:
        assert entry.locator.kind == "ocr_page"
        by_page.setdefault(entry.locator.value, []).append(paragraphs[entry.paragraph])
    assert set(by_page) == {"1", "2"}
    assert "請求書" in "\n".join(by_page["1"])
    assert "Payment" in "\n".join(by_page["2"])


@real_engine
def test_the_engine_reads_a_black_and_white_scan() -> None:
    document = PdfConnector(ocr_adapter=TesseractOcrAdapter()).read(
        str(_FIXTURES / "scanned-bilevel.pdf")
    )
    assert document.diagnostics == ()
    assert "請求書" in document.text
