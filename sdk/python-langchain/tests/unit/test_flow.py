"""The shared flow reader (ADR 0064, issue #1118), read from the fixture the
TypeScript twin reads too (``tests/fixtures/flow/cases.json``)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from taguru_langchain._extract import MAX_PASSAGE_BYTES
from taguru_langchain.ingest_connectors._flow import flow_text

_REPO = Path(__file__).resolve().parents[4]
_CASES: list[dict[str, Any]] = json.loads(
    (_REPO / "tests" / "fixtures" / "flow" / "cases.json").read_text(encoding="utf-8")
)


def test_the_fixture_keeps_its_cases() -> None:
    assert len(_CASES) >= 10


@pytest.mark.parametrize("case", _CASES, ids=[case["name"] for case in _CASES])
def test_the_shared_fixture_cases_read_as_written(case: dict[str, Any]) -> None:
    flow = flow_text(case["part"].encode("utf-8"), max_bytes=MAX_PASSAGE_BYTES)
    assert {"text": flow.text, "lines": flow.lines, "unread": flow.unread} == case["expected"]


_NS = (
    'xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" '
    'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"'
)


def _sp(shape_id: int, text: str = "", paragraphs: str = "") -> str:
    body = paragraphs or (f"<a:p><a:r><a:t>{text}</a:t></a:r></a:p>" if text else "")
    return (
        f'<xdr:sp><xdr:nvSpPr><xdr:cNvPr id="{shape_id}" name="s"/></xdr:nvSpPr>'
        f"<xdr:txBody>{body}</xdr:txBody></xdr:sp>"
    )


def _cxn(shape_id: int, start: int, end: int) -> str:
    return (
        f'<xdr:cxnSp><xdr:nvCxnSpPr><xdr:cNvPr id="{shape_id}" name="c"/><xdr:cNvCxnSpPr>'
        f'<a:stCxn id="{start}"/><a:endCxn id="{end}"/></xdr:cNvCxnSpPr></xdr:nvCxnSpPr>'
        '<xdr:spPr><a:ln><a:tailEnd type="triangle"/></a:ln></xdr:spPr></xdr:cxnSp>'
    )


def test_a_deep_chain_of_groups_names_every_frame_in_it_once() -> None:
    # 3,000 nested groups, a textless frame in each and the one text at the
    # top: every frame takes the top's text, each glued to the step B.
    depth = 3000
    opened = "".join(
        f'<xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="{10_000 + level}" name="g"/>'
        f"</xdr:nvGrpSpPr>{_sp(20_000 + level)}"
        for level in range(depth)
    )
    part = (
        f'<xdr:wsDr {_NS}><xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="1" name="top"/>'
        f"</xdr:nvGrpSpPr>{_sp(2, 'Top')}{opened}{'</xdr:grpSp>' * depth}</xdr:grpSp>"
        f"{_sp(3, 'B')}{''.join(_cxn(30_000 + level, 20_000 + level, 3) for level in range(depth))}"
        "</xdr:wsDr>"
    )
    flow = flow_text(part.encode("utf-8"), max_bytes=MAX_PASSAGE_BYTES)
    assert flow.text == "| Step | Next step |\n| --- | --- |\n| Top | B |"
    assert (flow.lines, flow.unread) == (depth, 0)


def test_one_long_name_glued_to_many_steps_is_refused_before_it_is_built() -> None:
    # A quarter-cap name glued to 2,000 steps would build ~4 GB of rows.
    hub = "x" * (MAX_PASSAGE_BYTES // 4)
    part = (
        f"<xdr:wsDr {_NS}>{_sp(1, hub)}"
        + "".join(
            _sp(100 + index, f"s{index}") + _cxn(5000 + index, 1, 100 + index)
            for index in range(2000)
        )
        + "</xdr:wsDr>"
    )
    flow = flow_text(part.encode("utf-8"), max_bytes=MAX_PASSAGE_BYTES)
    assert flow.oversized
    assert flow.text == ""
    assert (flow.lines, flow.unread) == (2000, 0)


def test_a_name_of_many_lines_joins_in_one_pass() -> None:
    lines = 50_000
    paragraphs = "<a:p><a:r><a:t>x</a:t></a:r></a:p>" * lines
    part = f"<xdr:wsDr {_NS}>{_sp(1, paragraphs=paragraphs)}{_sp(2, 'B')}{_cxn(3, 1, 2)}</xdr:wsDr>"
    flow = flow_text(part.encode("utf-8"), max_bytes=MAX_PASSAGE_BYTES)
    assert flow.text.endswith(f"| {' '.join(['x'] * lines)} | B |")
