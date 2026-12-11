"""Markdown pipe tables (taguru ADR 0060) against the fixture file the Rust
and TypeScript implementations read too."""

from __future__ import annotations

import json
from pathlib import Path

from taguru_langchain._extract import labeled_document
from taguru_langchain._markdown_tables import (
    has_table,
    header_cells,
    separate_tables,
    table_paragraphs,
)

_REPO = Path(__file__).resolve().parents[4]
_FIXTURES = _REPO / "tests" / "fixtures" / "markdown_tables"
_CASES = _FIXTURES / "cases.json"


def test_the_shared_fixture_cases_separate_and_locate_as_written() -> None:
    cases = json.loads(_CASES.read_text(encoding="utf-8"))
    assert len(cases) >= 20, "the fixture file lost its cases"
    for case in cases:
        separated = separate_tables(case["input"])
        assert separated == case["separated"], case["name"]
        assert separate_tables(separated) == separated, case["name"]
        assert table_paragraphs(separated) == case["table_paragraphs"], case["name"]


def test_the_shared_has_table_cases_judge_as_written() -> None:
    """Port of tables.rs the_shared_has_table_cases_judge_as_written."""
    cases = json.loads((_FIXTURES / "has_table.json").read_text(encoding="utf-8"))
    assert len(cases) >= 12, "the fixture file lost its cases"
    for case in cases:
        assert has_table(case["text"]) == case["has_table"], case["name"]


def test_the_shared_header_repeat_cases_label_as_written() -> None:
    cases = json.loads((_FIXTURES / "header_repeat.json").read_text(encoding="utf-8"))
    assert len(cases) >= 7, "the fixture file lost its cases"
    for case in cases:
        assert labeled_document(case["text"], case["cap"]) == case["labeled"], case["name"]


def test_header_cells_reads_only_the_header_line_of_each_labeled_block() -> None:
    """Port of tables.rs header_cells_reads_only_the_header_line_of_each_labeled_block."""
    segment = (
        "[0] 部品 | 幅\n--- | ---\nQuill | 12 mm\n\n"
        "[1] |  色 |\t| 重 |\n| 赤 | 3 |\n\n"
        "[x] | 偽 |\n\n[] | 無 |\n\n"
        "[2] |\n\n"
        "[4] 片 | 側 |\n\n[5] | 左 | 右\n\n"
        "| 外 |\n\n"
        "[3] 本文 | 中"
    )
    assert sorted(header_cells(segment)) == sorted(["幅", "色", "部品", "重"])
