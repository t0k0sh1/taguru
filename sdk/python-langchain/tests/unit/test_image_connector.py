"""ImageConnector (taguru ADR 0062, issue #1116) against the shared fixture the
TypeScript twin reads too. A fake adapter stands in for an OCR engine: these
cases pin the handling around the engine, never a recognition result."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import pytest
from taguru import Locator

from taguru_langchain.ingest_connectors import ImageConnector
from taguru_langchain.ingest_connectors.document import Diagnostic
from taguru_langchain.ingest_connectors.image import PARSER_VERSION
from taguru_langchain.ingest_connectors.ocr import OcrRecoveredText, OcrRequest, OcrResult

_REPO = Path(__file__).resolve().parents[4]
_CASES: list[dict[str, Any]] = json.loads(
    (_REPO / "tests" / "fixtures" / "image" / "cases.json").read_text(encoding="utf-8")
)


@dataclass
class _FixtureAdapter:
    """Answers as a case's ``adapter`` entry says: recover one text for the
    requested locator, return fixed units, or raise."""

    spec: dict[str, Any]
    name: str = "fixture-ocr"
    version: str = "1.0.0"
    requests: list[OcrRequest] = field(default_factory=list)

    def recognize(self, request: OcrRequest) -> OcrResult:
        self.requests.append(request)
        if "raise" in self.spec:
            raise RuntimeError(self.spec["raise"])
        if "texts" in self.spec:
            texts = tuple(
                OcrRecoveredText(locator=Locator(kind=kind, value=value), text=text)
                for kind, value, text in self.spec["texts"]
            )
        else:
            texts = tuple(
                OcrRecoveredText(locator=locator, text=self.spec["recover"])
                for locator in request.locators
            )
        diagnostics = tuple(
            Diagnostic(code=code, message=message, source=request.source)
            for code, message in self.spec.get("diagnostics", [])
        )
        return OcrResult(texts=texts, diagnostics=diagnostics)


def test_the_fixture_keeps_its_cases() -> None:
    assert len(_CASES) >= 12


@pytest.mark.parametrize("case", _CASES, ids=[case["name"] for case in _CASES])
def test_the_shared_fixture_cases_read_as_written(tmp_path: Path, case: dict[str, Any]) -> None:
    path = tmp_path / case["file_name"]
    path.write_bytes(bytes.fromhex(case["content_hex"]))
    adapter = _FixtureAdapter(case["adapter"]) if case["adapter"] is not None else None
    document = ImageConnector(ocr_adapter=adapter, **case["options"]).read(str(path))
    expected = case["expected"]

    assert [[d.code, d.message] for d in document.diagnostics] == expected["diagnostics"]
    assert document.text == expected["text"]
    assert [
        [entry.paragraph, entry.locator.kind, entry.locator.value] for entry in document.locators
    ] == expected["locators"]
    assert document.metadata.content_type == expected["content_type"]
    requests = adapter.requests if adapter is not None else []
    assert [
        {
            "content_type": request.content_type,
            "locators": [[locator.kind, locator.value] for locator in request.locators],
        }
        for request in requests
    ] == expected["requests"]
    for request in requests:
        assert request.content == path.read_bytes()
        assert request.source == document.source


def test_the_file_cap_is_content_too_large(tmp_path: Path) -> None:
    path = tmp_path / "big.png"
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + b"\0" * 100)
    document = ImageConnector(max_file_bytes=50).read(str(path))
    assert [d.code for d in document.diagnostics] == ["content_too_large"]


def test_a_missing_file_is_unreadable(tmp_path: Path) -> None:
    document = ImageConnector().read(str(tmp_path / "missing.png"))
    assert [d.code for d in document.diagnostics] == ["unreadable"]


def test_the_adapter_identity_enters_the_options_digest() -> None:
    first = _FixtureAdapter({"recover": "x"})
    second = _FixtureAdapter({"recover": "x"}, version="2.0.0")
    digests = {
        ImageConnector().parse_options_digest,
        ImageConnector(ocr_adapter=first).parse_options_digest,
        ImageConnector(ocr_adapter=second).parse_options_digest,
        ImageConnector(min_chars=5).parse_options_digest,
    }
    assert len(digests) == 4


def test_parser_identity() -> None:
    connector = ImageConnector()
    assert connector.parser == "taguru-image-connector"
    assert connector.parser_version == PARSER_VERSION == "1.0.0"
    assert connector.supports("a.png") and connector.supports("a.JPG")
    assert not connector.supports("a.tiff") and not connector.supports("a.gif")
