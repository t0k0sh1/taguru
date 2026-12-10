"""The XML gate every OOXML part passes (issue #1171), against the fixture
the TypeScript twin's ``xml-text.test.ts`` reads too."""

from __future__ import annotations

import base64
import json
from pathlib import Path
from typing import Any

import pytest

from taguru_langchain.ingest_connectors._structure import XmlTextError, xml_text

_REPO = Path(__file__).resolve().parents[4]
_CASES: list[dict[str, Any]] = json.loads(
    (_REPO / "tests" / "fixtures" / "xml_text" / "cases.json").read_text(encoding="utf-8")
)


def test_the_fixture_keeps_its_cases() -> None:
    assert len(_CASES) >= 30


@pytest.mark.parametrize("case", _CASES, ids=[case["name"] for case in _CASES])
def test_the_gate_answers_each_fixture_case(case: dict[str, Any]) -> None:
    data = base64.b64decode(case["bytes"])
    expected = case["expected"]
    if "text" in expected:
        assert xml_text(data) == expected["text"]
    else:
        with pytest.raises(XmlTextError) as raised:
            xml_text(data)
        assert str(raised.value) == expected["error"]
