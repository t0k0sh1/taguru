"""``_chart.chart_text`` — a DrawingML chart part as one table-shaped
paragraph (ADR 0059, issue #1117). Hand-written chart XML, so each case pins
exactly the elements it is about; ``test_pptx_connector.py`` covers real
``python-pptx`` output end to end."""

from __future__ import annotations

import xml.etree.ElementTree as ET

import pytest

from taguru_langchain.ingest_connectors._chart import ChartText, chart_text

_NS = (
    'xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" '
    'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"'
)


def _part(chart_body: str) -> bytes:
    return f"<c:chartSpace {_NS}><c:chart>{chart_body}</c:chart></c:chartSpace>".encode()


def _str_cache(*values: str | None, count: int | None = None) -> str:
    n = len(values) if count is None else count
    pts = "".join(
        f'<c:pt idx="{i}"><c:v>{v}</c:v></c:pt>' for i, v in enumerate(values) if v is not None
    )
    return f'<c:ptCount val="{n}"/>{pts}'


def _ser(
    name: str | None,
    cats: list[str | None] | None,
    vals: list[str | None],
    *,
    scatter: bool = False,
) -> str:
    tx = (
        f"<c:tx><c:strRef><c:f>S!$B$1</c:f><c:strCache>{_str_cache(name)}</c:strCache>"
        "</c:strRef></c:tx>"
        if name is not None
        else ""
    )
    cat_tag, val_tag = ("c:xVal", "c:yVal") if scatter else ("c:cat", "c:val")
    cat = (
        f"<{cat_tag}><c:strRef><c:f>S!$A$2</c:f><c:strCache>{_str_cache(*cats)}"
        f"</c:strCache></c:strRef></{cat_tag}>"
        if cats is not None
        else ""
    )
    val = (
        f"<{val_tag}><c:numRef><c:f>S!$B$2</c:f><c:numCache><c:formatCode>General</c:formatCode>"
        f"{_str_cache(*vals)}</c:numCache></c:numRef></{val_tag}>"
    )
    return f'<c:ser><c:idx val="0"/>{tx}{cat}{val}</c:ser>'


def _rich_title(*paragraphs: str) -> str:
    ps = "".join(f"<a:p><a:r><a:t>{p}</a:t></a:r></a:p>" for p in paragraphs)
    return f"<c:title><c:tx><c:rich><a:bodyPr/>{ps}</c:rich></c:tx></c:title>"


def test_title_axis_title_and_shared_category_table() -> None:
    part = _part(
        _rich_title("年度別売上")
        + "<c:plotArea><c:barChart>"
        + _ser("売上", ["2024", "2025"], ["1", "2"])
        + _ser("利益", ["2024", "2025"], ["3", "4.5"])
        + "</c:barChart>"
        + "<c:catAx/>"
        + f"<c:valAx>{_rich_title('百万円')}</c:valAx>"
        + "</c:plotArea>"
    )

    assert chart_text(part) == ChartText(
        text="年度別売上\n百万円\n| | 売上 | 利益 |\n| 2024 | 1 | 3 |\n| 2025 | 2 | 4.5 |",
        total_rows=2,
        kept_rows=2,
    )


def test_values_are_copied_verbatim_never_reformatted() -> None:
    part = _part(
        "<c:plotArea><c:lineChart>"
        + _ser("s", ["a"], ["1.0E+3"])
        + _ser("t", ["a"], ["007"])
        + "</c:lineChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | s | t |\n| a | 1.0E+3 | 007 |"


def test_axis_titles_follow_document_order_and_every_axis_kind() -> None:
    part = _part(
        "<c:plotArea>"
        + f"<c:dateAx>{_rich_title('日付')}</c:dateAx>"
        + f"<c:serAx>{_rich_title('系列軸')}</c:serAx>"
        + f"<c:catAx>{_rich_title('区分')}</c:catAx>"
        + f"<c:valAx>{_rich_title('金額')}</c:valAx>"
        + "</c:plotArea>"
    )

    assert chart_text(part).text == "日付\n系列軸\n区分\n金額"


def test_multi_paragraph_rich_title_joins_with_newline_and_reads_fields_and_breaks() -> None:
    title = (
        "<c:title><c:tx><c:rich><a:bodyPr/>"
        "<a:p><a:r><a:t>上</a:t></a:r><a:br/><a:fld><a:t>F</a:t></a:fld></a:p>"
        "<a:p><a:r><a:t>下</a:t></a:r></a:p>"
        "</c:rich></c:tx></c:title>"
    )

    assert chart_text(_part(title)).text == "上\vF\n下"


def test_title_from_a_string_reference_cache() -> None:
    title = (
        f"<c:title><c:tx><c:strRef><c:f>S!$A$1</c:f><c:strCache>{_str_cache('参照', '題')}"
        "</c:strCache></c:strRef></c:tx></c:title>"
    )

    assert chart_text(_part(title)).text == "参照 題"


@pytest.mark.parametrize(
    "title",
    [
        "<c:title/>",  # no c:tx at all
        "<c:title><c:tx/></c:title>",  # neither rich text nor a cache
        "<c:title><c:tx><c:rich><a:bodyPr/><a:p/></c:rich></c:tx></c:title>",  # blank
    ],
)
def test_a_title_without_text_adds_no_line(title: str) -> None:
    part = _part(
        title + "<c:plotArea><c:barChart>" + _ser("s", ["a"], ["1"]) + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | s |\n| a | 1 |"


def test_series_name_from_a_literal_value() -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser><c:tx><c:v>直書き</c:v></c:tx>"
        f"<c:val><c:numLit>{_str_cache('9')}</c:numLit></c:val>"
        "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | 直書き |\n| | 9 |"


def test_series_without_a_name_gets_an_empty_header_cell() -> None:
    part = _part(
        "<c:plotArea><c:barChart>" + _ser(None, ["a"], ["1"]) + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| a | 1 |"


def test_literal_category_caches_are_read() -> None:
    part = _part(
        "<c:plotArea><c:pieChart><c:ser>"
        f"<c:cat><c:strLit>{_str_cache('x', 'y')}</c:strLit></c:cat>"
        f"<c:val><c:numLit>{_str_cache('1', '2')}</c:numLit></c:val>"
        "</c:ser></c:pieChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| x | 1 |\n| y | 2 |"


def test_numeric_category_reference_is_read() -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        f"<c:cat><c:numRef><c:f>S!$A$2</c:f><c:numCache>{_str_cache('2024', '2025')}"
        "</c:numCache></c:numRef></c:cat>"
        f"<c:val><c:numRef><c:f>S!$B$2</c:f><c:numCache>{_str_cache('5', '6')}"
        "</c:numCache></c:numRef></c:val>"
        "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| 2024 | 5 |\n| 2025 | 6 |"


def test_a_missing_point_index_is_an_empty_cell() -> None:
    part = _part(
        "<c:plotArea><c:barChart>"
        + _ser("s", ["a", None, "c"], ["1", "2", None])
        + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | s |\n| a | 1 |\n| | 2 |\n| c | |"


def test_rows_exist_only_where_a_point_does() -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        '<c:val><c:numLit><c:pt idx="2"><c:v>7</c:v></c:pt></c:numLit></c:val>'
        "</c:ser></c:barChart></c:plotArea>"
    )

    # Indexes 0 and 1 are empty rows and are left out.
    assert chart_text(part) == ChartText(text="| | |\n| | 7 |", total_rows=1, kept_rows=1)


@pytest.mark.parametrize("idx", ["x", "-1"])
def test_an_unusable_point_index_is_skipped(idx: str) -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        f'<c:val><c:numLit><c:pt idx="{idx}"><c:v>7</c:v></c:pt>'
        '<c:pt idx="0"><c:v>8</c:v></c:pt></c:numLit></c:val>'
        "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| | 8 |"


def test_the_point_count_is_not_used() -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        '<c:val><c:numLit><c:ptCount val="many"/><c:pt idx="1"><c:v>7</c:v></c:pt>'
        "</c:numLit></c:val></c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| | 7 |"


def test_a_point_without_a_value_element_is_empty() -> None:
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        '<c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"/><c:pt idx="1"><c:v>3</c:v></c:pt>'
        "</c:numLit></c:val></c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| | 3 |"


def test_multi_level_categories_carry_outer_labels_forward() -> None:
    cat = (
        "<c:cat><c:multiLvlStrRef><c:f>S!$A$2:$B$5</c:f><c:multiLvlStrCache>"
        '<c:ptCount val="4"/>'
        '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt>'
        '<c:pt idx="2"><c:v>Q1</c:v></c:pt><c:pt idx="3"><c:v>Q2</c:v></c:pt></c:lvl>'
        '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt><c:pt idx="2"><c:v>West</c:v></c:pt></c:lvl>'
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        + cat
        + f"<c:val><c:numLit>{_str_cache('1', '2', '3', '4')}</c:numLit></c:val>"
        + "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == (
        "| | |\n| East / Q1 | 1 |\n| East / Q2 | 2 |\n| West / Q1 | 3 |\n| West / Q2 | 4 |"
    )


def test_multi_level_innermost_label_is_never_carried_forward() -> None:
    """ADR 0059 §2.3: only an outer level carries its label forward. An
    index the innermost level holds no point at has no innermost label."""
    cat = (
        "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>"
        '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt></c:lvl>'
        '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt><c:pt idx="2"><c:v>West</c:v></c:pt></c:lvl>'
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        + cat
        + f"<c:val><c:numLit>{_str_cache('1', '2', '3')}</c:numLit></c:val>"
        + "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| East / Q1 | 1 |\n| East / Q2 | 2 |\n| West | 3 |"


def test_a_value_past_every_category_level_still_takes_the_outer_label() -> None:
    """A value at an index no category level names keeps the outer label in
    force there; the innermost label is not carried (ADR 0059 §2.3)."""
    cat = (
        "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>"
        '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt></c:lvl>'
        '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt></c:lvl>'
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    shared = _part(
        "<c:plotArea><c:barChart>"
        + f"<c:ser>{cat}<c:val><c:numLit>{_str_cache('1', '2')}</c:numLit></c:val></c:ser>"
        + f"<c:ser>{cat}<c:val><c:numLit>{_str_cache('3')}</c:numLit></c:val></c:ser>"
        + "</c:barChart></c:plotArea>"
    )

    assert chart_text(shared).text == "| | | |\n| East / Q1 | 1 | 3 |\n| East | 2 | |"

    other = _ser("t", ["x"], ["9"])
    split = _part(
        "<c:plotArea><c:barChart>"
        + f"<c:ser>{cat}<c:val><c:numLit>{_str_cache('1', '2')}</c:numLit></c:val></c:ser>"
        + other
        + "</c:barChart></c:plotArea>"
    )

    assert chart_text(split).text == ("| | |\n| East / Q1 | 1 |\n| East | 2 |\n| | t |\n| x | 9 |")


def test_multi_level_without_point_count_skips_bad_indexes() -> None:
    cat = (
        "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>"
        '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt><c:pt idx="1"/><c:pt idx="z"><c:v>q</c:v></c:pt>'
        '<c:pt idx="-3"><c:v>q</c:v></c:pt></c:lvl>'
        '<c:lvl><c:pt idx="0"><c:v>G</c:v></c:pt></c:lvl>'
        "<c:lvl/>"
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        + cat
        + f"<c:val><c:numLit>{_str_cache('1', '2')}</c:numLit></c:val>"
        + "</c:ser></c:barChart></c:plotArea>"
    )

    # Index 1's own innermost label is empty, so only the carried outer
    # label is left.
    assert chart_text(part).text == "| | |\n| G / a | 1 |\n| G | 2 |"


def test_multi_level_ignores_the_point_count() -> None:
    cat = (
        '<c:cat><c:multiLvlStrRef><c:multiLvlStrCache><c:ptCount val="?"/>'
        '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt></c:lvl>'
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        + cat
        + f"<c:val><c:numLit>{_str_cache('1')}</c:numLit></c:val>"
        + "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| a | 1 |"


def test_series_with_different_categories_each_get_their_own_table() -> None:
    part = _part(
        "<c:plotArea><c:scatterChart>"
        + _ser("p1", ["1", "3"], ["2", "4"], scatter=True)
        + _ser("p2", ["5"], ["6"], scatter=True)
        + "</c:scatterChart></c:plotArea>"
    )

    assert chart_text(part) == ChartText(
        text="| | p1 |\n| 1 | 2 |\n| 3 | 4 |\n| | p2 |\n| 5 | 6 |", total_rows=3, kept_rows=3
    )


def test_a_series_without_categories_shares_the_others_table() -> None:
    part = _part(
        "<c:plotArea><c:barChart>"
        + _ser("s", ["a", "b"], ["1", "2"])
        + _ser("t", None, ["3", "4"])
        + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | s | t |\n| a | 1 | 3 |\n| b | 2 | 4 |"


def test_combination_chart_lists_every_plot_s_series_in_order() -> None:
    part = _part(
        "<c:plotArea><c:layout/>"
        + "<c:barChart>"
        + _ser("棒", ["a"], ["1"])
        + "</c:barChart><c:lineChart>"
        + _ser("線", ["a"], ["2"])
        + "</c:lineChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | 棒 | 線 |\n| a | 1 | 2 |"


def test_row_cap_keeps_the_first_rows_across_tables_and_reports_the_cut() -> None:
    part = _part(
        "<c:plotArea><c:scatterChart>"
        + _ser("p1", ["1", "3"], ["2", "4"], scatter=True)
        + _ser("p2", ["5"], ["6"], scatter=True)
        + "</c:scatterChart></c:plotArea>"
    )

    capped = chart_text(part, max_rows=2)

    assert capped == ChartText(text="| | p1 |\n| 1 | 2 |\n| 3 | 4 |", total_rows=3, kept_rows=2)
    assert capped.truncated
    assert not chart_text(part, max_rows=3).truncated


def test_row_cap_drops_an_unnamed_table_s_header_once_no_rows_fit() -> None:
    part = _part(
        "<c:plotArea><c:scatterChart>"
        + _ser("p1", ["1"], ["2"], scatter=True)
        + _ser(None, ["5"], ["6"], scatter=True)
        + "</c:scatterChart></c:plotArea>"
    )

    assert chart_text(part, max_rows=1).text == "| | p1 |\n| 1 | 2 |"


def test_row_cap_drops_every_table_it_leaves_no_row_of() -> None:
    """Past the cap, a per-series table is dropped whole, so thousands of
    series do not leave a run of header-only rows."""
    part = _part(
        "<c:plotArea><c:scatterChart>"
        + "".join(_ser(f"p{i}", [str(i)], [str(i)], scatter=True) for i in range(1, 6))
        + "</c:scatterChart></c:plotArea>"
    )

    assert chart_text(part, max_rows=1) == ChartText(
        text="| | p1 |\n| 1 | 1 |", total_rows=5, kept_rows=1
    )


def test_row_cap_builds_only_the_rows_it_keeps() -> None:
    """200 series sharing one table, each holding 500 points at its own
    indexes: 100,000 rows of 201 cells if every row were built before the
    cut. Only the kept row is built; the rest are counted."""
    series = "".join(
        f'<c:ser><c:idx val="{s}"/><c:val><c:numRef><c:numCache>'
        + "".join(f'<c:pt idx="{s * 500 + i}"><c:v>{s}</c:v></c:pt>' for i in range(500))
        + "</c:numCache></c:numRef></c:val></c:ser>"
        for s in range(200)
    )
    part = _part(f"<c:plotArea><c:barChart>{series}</c:barChart></c:plotArea>")

    capped = chart_text(part, max_rows=1)

    assert (capped.total_rows, capped.kept_rows) == (100_000, 1)
    assert capped.text.split("\n")[1] == "| | 0 |" + " |" * 199


def test_a_named_series_with_no_points_still_shows_its_name() -> None:
    part = _part("<c:plotArea><c:barChart>" + _ser("s", None, []) + "</c:barChart></c:plotArea>")

    assert chart_text(part).text == "| | s |"


@pytest.mark.parametrize(
    ("cell", "kept"),
    [
        ("\u3000", False),
        ("\u00a0 \t", False),
        ("\u0085", True),
        ("\ufeff", True),
    ],
)
def test_blank_cells_use_one_whitespace_set_shared_with_typescript(cell: str, kept: bool) -> None:
    """Python's strip() and JavaScript's trim() disagree on U+0085 and
    U+FEFF; both twins use one fixed set instead."""
    part = _part(
        "<c:plotArea><c:barChart>" + _ser(None, [cell], [None]) + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == (f"| | |\n| {cell} | |" if kept else "")


def test_a_chart_with_no_plot_area_or_no_chart_element_is_empty() -> None:
    assert chart_text(_part("")) == ChartText(text="", total_rows=0, kept_rows=0)
    empty_space = f"<c:chartSpace {_NS}/>".encode()
    assert chart_text(empty_space) == ChartText(text="", total_rows=0, kept_rows=0)


def test_non_chart_elements_in_the_plot_area_are_ignored() -> None:
    part = _part(
        "<c:plotArea><c:spPr/><c:dTable/>"
        + "<c:barChart>"
        + _ser("s", ["a"], ["1"])
        + "</c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | s |\n| a | 1 |"


def test_a_part_that_is_not_a_chart_raises() -> None:
    with pytest.raises(ValueError, match="not a chart part"):
        chart_text(b"<x/>")
    with pytest.raises(ET.ParseError):
        chart_text(b"<not-xml")


@pytest.mark.parametrize(
    "points",
    [
        # A stated count far past the points the file holds.
        '<c:ptCount val="2000000000"/><c:pt idx="0"><c:v>1</c:v></c:pt>',
        # A point at an index far past the others.
        '<c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="2000000000"><c:v>2</c:v></c:pt>',
    ],
)
def test_huge_stated_indexes_cost_only_the_points_present(points: str) -> None:
    """ADR 0059 §2.3: ``idx`` and ``c:ptCount`` are numbers the file
    states; nothing is sized from them, so a small file stating two
    billion costs two points, not two billion."""
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        f"<c:val><c:numLit>{points}</c:numLit></c:val>"
        "</c:ser></c:barChart></c:plotArea>"
    )

    text = chart_text(part).text
    assert text.startswith("| | |\n| | 1 |")
    assert len(text) < 32


def test_only_plain_decimal_indexes_up_to_2_53_are_used() -> None:
    """The TypeScript twin holds an index as a double, so both readers use
    an ``idx`` only when it is plain ASCII digits no larger than 2**53 - 1;
    ``int()`` alone would also take ``1_0``, signs and non-ASCII digits."""
    points = "".join(
        [
            '<c:pt idx="0"><c:v>a</c:v></c:pt>',
            '<c:pt idx=" 1 "><c:v>b</c:v></c:pt>',
            '<c:pt idx="1_0"><c:v>x</c:v></c:pt>',
            '<c:pt idx="+2"><c:v>x</c:v></c:pt>',
            '<c:pt idx="３"><c:v>x</c:v></c:pt>',
            '<c:pt idx="9007199254740991"><c:v>z</c:v></c:pt>',
            '<c:pt idx="9007199254740992"><c:v>x</c:v></c:pt>',
            '<c:pt idx="99999999999999999998"><c:v>x</c:v></c:pt>',
            '<c:pt idx="99999999999999999999"><c:v>x</c:v></c:pt>',
        ]
    )
    part = _part(
        "<c:plotArea><c:barChart><c:ser>"
        f"<c:val><c:numLit>{points}</c:numLit></c:val>"
        "</c:ser></c:barChart></c:plotArea>"
    )

    assert chart_text(part).text == "| | |\n| | a |\n| | b |\n| | z |"


def test_huge_multi_level_indexes_cost_only_the_points_present() -> None:
    cat = (
        '<c:cat><c:multiLvlStrRef><c:multiLvlStrCache><c:ptCount val="2000000000"/>'
        '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt><c:pt idx="2000000000"><c:v>b</c:v></c:pt></c:lvl>'
        '<c:lvl><c:pt idx="0"><c:v>G</c:v></c:pt></c:lvl>'
        "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>"
    )
    part = _part("<c:plotArea><c:barChart><c:ser>" + cat + "</c:ser></c:barChart></c:plotArea>")

    assert chart_text(part).text == "| | |\n| G / a | |\n| G / b | |"
