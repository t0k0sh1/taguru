"""Markdown pipe tables (taguru ADR 0060, issue #1114): a table in a ``.md``
document becomes its own paragraph — :func:`separate_tables` inserts the
blank lines it is missing — and carries a ``table`` locator
(:func:`table_paragraphs`). The paragraph split itself
(:func:`~taguru_langchain._extract.split_paragraphs`) is untouched.

The mirror of src/extract/tables.rs and the TypeScript SDK's
``markdown-tables.ts``; all three read the shared fixture file
``tests/fixtures/markdown_tables/cases.json``.
"""

from __future__ import annotations

from ._extract import _is_unicode_whitespace


def separate_tables(text: str) -> str:
    """``text`` with one empty line inserted before every table whose header
    follows a non-blank line, and after every table followed by a non-blank
    line (ADR 0060 §2.3). The inserted line ends the way the line before it
    ends. Idempotent."""
    lines = _lines(text)
    tables = _table_ranges(lines)
    firsts = {first for first, _ in tables}
    lasts = {last for _, last in tables}
    out: list[str] = []
    for index, (content, terminator) in enumerate(lines):
        if index in firsts and index > 0 and not _is_blank(lines[index - 1][0]):
            out.append(lines[index - 1][1])
        out.append(content)
        out.append(terminator)
        if index in lasts and index + 1 < len(lines) and not _is_blank(lines[index + 1][0]):
            out.append(terminator)
    return "".join(out)


def table_paragraphs(text: str) -> list[int]:
    """The paragraph index (``split_paragraphs``'s) of every table in
    ``text``, in document order — the ``table`` locator's value is a table's
    1-based position in this list (ADR 0060 §2.5). Only a table that starts a
    paragraph is listed, which every table in :func:`separate_tables`'s
    output does."""
    lines = _lines(text)
    paragraph_of: dict[int, int] = {}
    paragraphs = 0
    previous_blank = True
    for index, (content, _) in enumerate(lines):
        blank = _is_blank(content)
        if not blank and previous_blank:
            paragraph_of[index] = paragraphs
            paragraphs += 1
        previous_blank = blank
    return [paragraph_of[first] for first, _ in _table_ranges(lines) if first in paragraph_of]


def table_header(paragraph: str) -> str | None:
    """The lines a paragraph repeats at the head of every later piece when it
    is cut (ADR 0060 §2.6), terminators included: its header and delimiter
    lines when it opens with a Markdown table, its first line when that line
    starts and ends with ``|`` (the rows the DOCX, PPTX and HTML connectors
    write, with no delimiter line), and ``None`` for any other paragraph. Only
    the first line is read for the second shape, so a row cut mid-line or a
    cell holding a line break keeps the header."""
    lines = _lines(paragraph)
    if not lines:
        return None
    first_length = len(lines[0][0]) + len(lines[0][1])
    if len(lines) > 1 and _starts_table(lines[0][0], lines[1][0]):
        return paragraph[: first_length + len(lines[1][0]) + len(lines[1][1])]
    if _is_closed_row(lines[0][0]):
        return paragraph[:first_length]
    return None


def has_table(text: str) -> bool:
    """Whether ``text`` holds a table: a Markdown table (a header directly
    followed by its delimiter line, outside a code fence) or a line closed by
    ``|`` at both ends (the rows the connectors write, with no delimiter
    line). The extraction prompt states its table rule only for such a
    segment (ADR 0066). The mirror of tables.rs ``has_table``."""
    lines = _lines(text)
    return any(_is_closed_row(content) for content, _ in lines) or bool(_table_ranges(lines))


def _is_closed_row(content: str) -> bool:
    """A line that starts and ends with ``|``: a table row whether or not a
    delimiter line follows it."""
    return content.startswith("|") and content.endswith("|")


def header_cells(segment: str) -> set[str]:
    """Every cell of every table header line in ``segment``, the labeled text
    the model reads (ADR 0063, issue #1147): a line opening a block
    (``[N] ``) whose content is a row closed by ``|`` at both ends, or a
    header directly followed by its delimiter line. A piece of a cut table
    repeats its header under the same label (ADR 0060 §2.6). Cells are
    trimmed of spaces and tabs; empty ones are left out. The mirror of
    tables.rs ``header_cells``."""
    lines = _lines(segment)
    headers: set[str] = set()
    for index, (line, _) in enumerate(lines):
        content = _strip_block_label(line)
        if content is None:
            continue
        closed = _is_closed_row(content)
        delimited = index + 1 < len(lines) and _starts_table(content, lines[index + 1][0])
        if closed or delimited:
            headers.update(
                cell for cell in (_trim_spaces(cell) for cell in _cells(content)) if cell
            )
    return headers


def _strip_block_label(content: str) -> str | None:
    """The line's content after a block label (``[12] ``), or ``None`` when
    the line does not open a block."""
    if not content.startswith("["):
        return None
    close = content.find("] ", 1)
    digits = content[1:close] if close != -1 else ""
    if not digits or any(char not in "0123456789" for char in digits):
        return None
    return content[close + 2 :]


def _lines(text: str) -> list[tuple[str, str]]:
    """Each line's content and terminator, read the way ``split_paragraphs``
    reads lines: the ``\\n``, and a ``\\r`` before it, are the terminator (a
    last line with no ``\\n`` sheds a final ``\\r`` too)."""
    lines: list[tuple[str, str]] = []
    offset = 0
    length = len(text)
    while offset < length:
        newline = text.find("\n", offset)
        end = length if newline == -1 else newline + 1
        line = text[offset:end]
        content = line.removesuffix("\n")
        content = content.removesuffix("\r")
        lines.append((content, line[len(content) :]))
        offset = end
    return lines


def _is_blank(content: str) -> bool:
    return all(_is_unicode_whitespace(char) for char in content)


def _table_ranges(lines: list[tuple[str, str]]) -> list[tuple[int, int]]:
    """Every table's first and last line index, inclusive (ADR 0060 §2.2)."""
    ranges: list[tuple[int, int]] = []
    fence: tuple[str, int] | None = None
    in_table = False
    for index, (content, _) in enumerate(lines):
        if fence is not None:
            if _closes_fence(content, *fence):
                fence = None
            continue
        if in_table:
            # The delimiter line is itself a row, so it extends the table
            # the header opened.
            if _is_row(content):
                ranges[-1] = (ranges[-1][0], index)
                continue
            in_table = False
        opened = _opens_fence(content)
        if opened is not None:
            fence = opened
            continue
        following = lines[index + 1 : index + 2]
        if following and _starts_table(content, following[0][0]):
            ranges.append((index, index))
            in_table = True
    return ranges


def _starts_table(header: str, delimiter: str) -> bool:
    if not _unescaped_pipes(header) or not _unescaped_pipes(delimiter):
        return False
    delimiter_cells = _cells(delimiter)
    return all(_is_delimiter_cell(cell) for cell in delimiter_cells) and len(
        delimiter_cells
    ) == len(_cells(header))


def _is_row(content: str) -> bool:
    return (
        not _is_blank(content) and bool(_unescaped_pipes(content)) and _opens_fence(content) is None
    )


def _is_delimiter_cell(cell: str) -> bool:
    cell = _trim_spaces(cell).removeprefix(":").removesuffix(":")
    return cell != "" and all(char == "-" for char in cell)


def _cells(row: str) -> list[str]:
    row = _trim_spaces(row)
    pipes = _unescaped_pipes(row)
    start = 0
    if pipes and pipes[0] == 0:
        pipes.pop(0)
        start = 1
    end = len(row)
    if pipes and pipes[-1] + 1 == len(row):
        pipes.pop()
        end = len(row) - 1
    cells: list[str] = []
    for pipe in pipes:
        cells.append(row[start:pipe])
        start = pipe + 1
    cells.append(row[start:end])
    return cells


def _unescaped_pipes(content: str) -> list[int]:
    pipes: list[int] = []
    escaped = False
    for offset, char in enumerate(content):
        if escaped:
            escaped = False
        elif char == "\\":
            escaped = True
        elif char == "|":
            pipes.append(offset)
    return pipes


def _trim_spaces(text: str) -> str:
    return text.strip(" \t")


def _opens_fence(content: str) -> tuple[str, int] | None:
    rest = _strip_fence_indent(content)
    if rest is None or not rest or rest[0] not in "`~":
        return None
    marker = rest[0]
    length = len(rest) - len(rest.lstrip(marker))
    if length < 3:
        return None
    if marker == "`" and "`" in rest[length:]:
        return None
    return marker, length


def _closes_fence(content: str, marker: str, length: int) -> bool:
    rest = _strip_fence_indent(content)
    if rest is None:
        return False
    run = len(rest) - len(rest.lstrip(marker))
    return run >= length and _trim_spaces(rest[run:]) == ""


def _strip_fence_indent(content: str) -> str | None:
    indent = len(content) - len(content.lstrip(" "))
    return content[indent:] if indent <= 3 else None
