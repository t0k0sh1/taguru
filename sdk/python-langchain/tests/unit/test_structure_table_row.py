from __future__ import annotations

import xml.etree.ElementTree as ET

import pytest

from taguru_langchain._extract import split_paragraphs
from taguru_langchain.ingest_connectors._structure import (
    MAX_XML_DEPTH,
    escape_pipes,
    parse_xml,
    sanitize_paragraph_text,
    table_row,
)


def test_table_row_closes_both_ends_and_marks_empty_cells() -> None:
    assert table_row(["a", "b"]) == "| a | b |"
    assert table_row(["", "売上", "利益"]) == "| | 売上 | 利益 |"
    assert table_row(["c", ""]) == "| c | |"
    assert table_row(["only"]) == "| only |"


def test_table_row_survives_the_paragraph_edge_strip() -> None:
    text = "\n".join([table_row(["", "s"]), table_row(["c", ""])])
    assert sanitize_paragraph_text(text) == text


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        # Blank means Unicode's White_Space, as `split_paragraphs` means it:
        # U+0085 alone is blank; an information separator (U+001C) is not.
        ("A\n\x85\nB", "A\nB"),
        ("\x85", ""),
        ("a\n \n\nb", "a\nb"),
        (" a ", "a"),
        ("　a　", "a"),
        ("a\n\x1c\nb", "a\n\x1c\nb"),
        ("\x1ca\x1c", "\x1ca\x1c"),
        ("﻿a", "﻿a"),
        ("a\r\n\r\nb", "a\r\nb"),
        ("a\n  b", "a\n  b"),
    ],
)
def test_sanitize_drops_the_lines_the_paragraph_splitter_reads_as_blank(
    text: str, expected: str
) -> None:
    assert sanitize_paragraph_text(text) == expected
    # What it returns is always one paragraph to the splitter, or none.
    assert split_paragraphs(sanitize_paragraph_text(text)) == ([expected] if expected else [])


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("a|b", "a\\|b"),
        ("a\\|b", "a\\\\\\|b"),
        ("a\\\\|b", "a\\\\\\\\\\|b"),
        ("a\\b", "a\\b"),
        ("\\\\", "\\\\"),
        ("||", "\\|\\|"),
        ("\\a|", "\\a\\|"),
        ("", ""),
    ],
)
def test_escape_pipes_doubles_only_the_backslashes_before_a_pipe(text: str, expected: str) -> None:
    assert escape_pipes(text) == expected


def test_escape_pipes_reads_a_long_backslash_run_once() -> None:
    # A million backslashes with no pipe after them: the old pattern retried
    # the run from each backslash (quadratic, minutes here); one pass is
    # instant.
    run = "\\" * 1_000_000
    assert escape_pipes(run + "a") == run + "a"
    assert escape_pipes(run + "|") == run * 2 + "\\|"


def test_parse_xml_reads_256_elements_deep_and_refuses_257() -> None:
    assert MAX_XML_DEPTH == 256
    assert parse_xml(("<a>" * 256 + "</a>" * 256).encode()).tag == "a"
    with pytest.raises(ET.ParseError, match="nested deeper than 256"):
        parse_xml(("<a>" * 257 + "</a>" * 257).encode())
    assert parse_xml(("<a>" * 255 + "<leaf/>" + "</a>" * 255).encode()).tag == "a"
    for leaf in ("<leaf/>", "<leaf></leaf>"):
        with pytest.raises(ET.ParseError, match="nested deeper than 256"):
            parse_xml(("<a>" * 256 + leaf + "</a>" * 256).encode())
