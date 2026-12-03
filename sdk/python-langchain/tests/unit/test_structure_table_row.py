from __future__ import annotations

from taguru_langchain.ingest_connectors._structure import sanitize_paragraph_text, table_row


def test_table_row_closes_both_ends_and_marks_empty_cells() -> None:
    assert table_row(["a", "b"]) == "| a | b |"
    assert table_row(["", "売上", "利益"]) == "| | 売上 | 利益 |"
    assert table_row(["c", ""]) == "| c | |"
    assert table_row(["only"]) == "| only |"


def test_table_row_survives_the_paragraph_edge_strip() -> None:
    text = "\n".join([table_row(["", "s"]), table_row(["c", ""])])
    assert sanitize_paragraph_text(text) == text
