//! ADR 0060 (#1114): Markdown pipe tables. A table in a `.md` segment
//! becomes its own paragraph — [`separate_tables`] inserts the blank
//! lines it is missing — and carries a `table` locator
//! ([`table_paragraphs`]). The paragraph split itself
//! ([`crate::paragraph::split`]) is untouched: stored paragraph numbers
//! of text read before this change keep pointing where they did.
//!
//! The rule is implemented three times — here, in the Python SDK's
//! `_markdown_tables.py`, and in the TypeScript SDK's
//! `markdown-tables.ts` — and pinned by one shared fixture file,
//! `tests/fixtures/markdown_tables/cases.json`.

use std::path::Path;

/// Whether `path` is read as Markdown: a `.md` extension, compared
/// case-insensitively — the files whose ATX headings the SDK's text
/// connector reads as sections (ADR 0060 §2.1).
pub(crate) fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// `text` with one empty line inserted before every table whose header
/// follows a non-blank line, and after every table followed by a
/// non-blank line (ADR 0060 §2.3). The inserted line ends the way the
/// line before it ends. Idempotent.
pub(crate) fn separate_tables(text: &str) -> String {
    let lines = lines(text);
    let tables = table_ranges(&lines);
    let mut out = String::with_capacity(text.len() + tables.len() * 4);
    let mut tables = tables.iter().peekable();
    for (index, line) in lines.iter().enumerate() {
        let current = tables.peek().copied();
        if let Some(&(first, _)) = current
            && first == index
            && index > 0
            && !is_blank(lines[index - 1].content)
        {
            out.push_str(lines[index - 1].terminator);
        }
        out.push_str(line.content);
        out.push_str(line.terminator);
        if let Some(&(_, last)) = current
            && last == index
        {
            if index + 1 < lines.len() && !is_blank(lines[index + 1].content) {
                out.push_str(line.terminator);
            }
            tables.next();
        }
    }
    out
}

/// The paragraph index ([`crate::paragraph::split`]'s) of every table in
/// `text`, in document order — the `table` locator's value is a
/// table's 1-based position in this list (ADR 0060 §2.5). Only a table
/// that starts a paragraph is listed, which every table in
/// [`separate_tables`]'s output does.
pub(crate) fn table_paragraphs(text: &str) -> Vec<u32> {
    let lines = lines(text);
    let mut starts = Vec::with_capacity(lines.len());
    let mut offset = 0usize;
    for line in &lines {
        starts.push(offset);
        offset += line.content.len() + line.terminator.len();
    }
    let spans = crate::paragraph::split(text);
    table_ranges(&lines)
        .into_iter()
        .filter_map(|(first, _)| {
            let start = starts[first] as u32;
            spans
                .binary_search_by_key(&start, |span| span.start)
                .ok()
                .map(|position| spans[position].index)
        })
        .collect()
}

/// The lines a paragraph repeats at the head of every later piece when
/// it is cut (ADR 0060 §2.6), terminators included: its header and
/// delimiter lines when it opens with a Markdown table, its first line
/// when that line starts and ends with `|` (the rows the SDK's DOCX,
/// PPTX and HTML connectors write, with no delimiter line), and `None`
/// for any other paragraph. Only the first line is read for the second
/// shape, so a piece whose last row was cut mid-line — or a row whose
/// cell holds a line break — still names its header when the ladder
/// cuts it again.
pub(super) fn table_header(paragraph: &str) -> Option<&str> {
    let lines = lines(paragraph);
    let first = lines.first()?;
    let first_length = first.content.len() + first.terminator.len();
    if let Some(second) = lines.get(1)
        && starts_table(first.content, second.content)
    {
        return Some(&paragraph[..first_length + second.content.len() + second.terminator.len()]);
    }
    is_closed_row(first.content).then(|| &paragraph[..first_length])
}

/// Whether `text` holds a table: a Markdown table (a header directly
/// followed by its delimiter line, outside a code fence) or a line
/// closed by `|` at both ends (the rows the SDK's connectors write,
/// with no delimiter line). The extraction prompt states its table rule
/// only for such a segment (ADR 0066).
pub(crate) fn has_table(text: &str) -> bool {
    let lines = lines(text);
    lines.iter().any(|line| is_closed_row(line.content)) || !table_ranges(&lines).is_empty()
}

/// A line that starts and ends with `|`: a table row whether or not a
/// delimiter line follows it.
fn is_closed_row(content: &str) -> bool {
    content.starts_with('|') && content.ends_with('|')
}

/// Every cell of every table header line in `segment`, the labeled text
/// the model reads (ADR 0063, #1147): a line opening a block (`[N] `)
/// whose content is a row closed by `|` at both ends, or a header
/// directly followed by its delimiter line. A piece of a cut table
/// repeats its header under the same label (ADR 0060 §2.6), so every
/// piece names its headers. Cells are trimmed of spaces and tabs; empty
/// ones are left out.
pub(super) fn header_cells(segment: &str) -> std::collections::HashSet<String> {
    let lines = lines(segment);
    let mut headers = std::collections::HashSet::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(content) = strip_block_label(line.content) else {
            continue;
        };
        let closed = is_closed_row(content);
        let delimited = lines
            .get(index + 1)
            .is_some_and(|next| starts_table(content, next.content));
        if closed || delimited {
            headers.extend(
                cells(content)
                    .into_iter()
                    .map(trim_spaces)
                    .filter(|cell| !cell.is_empty())
                    .map(str::to_string),
            );
        }
    }
    headers
}

/// The line's content after a block label (`[12] `), or `None` when the
/// line does not open a block.
fn strip_block_label(content: &str) -> Option<&str> {
    let rest = content.strip_prefix('[')?;
    let close = rest.find("] ")?;
    let digits = &rest[..close];
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| &rest[close + 2..])
}

/// One line of the text: its content, and the terminator after it
/// (`"\r\n"`, `"\n"`, or `""` for a last line with no newline).
struct Line<'a> {
    content: &'a str,
    terminator: &'a str,
}

/// Splits on `\n` exactly as [`crate::paragraph::split`] reads lines:
/// the `\n`, and a `\r` before it, are the terminator.
fn lines(text: &str) -> Vec<Line<'_>> {
    text.split_inclusive('\n')
        .map(|line| {
            let content = line.strip_suffix('\n').unwrap_or(line);
            let content = content.strip_suffix('\r').unwrap_or(content);
            Line {
                content,
                terminator: &line[content.len()..],
            }
        })
        .collect()
}

/// A blank line as [`crate::paragraph::split`] judges one.
fn is_blank(content: &str) -> bool {
    content.chars().all(char::is_whitespace)
}

/// Every table's first and last line index, inclusive (ADR 0060 §2.2).
fn table_ranges(lines: &[Line<'_>]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut in_table = false;
    for (index, line) in lines.iter().enumerate() {
        let content = line.content;
        if let Some((marker, length)) = fence {
            if closes_fence(content, marker, length) {
                fence = None;
            }
            continue;
        }
        if in_table {
            // The delimiter line is itself a row, so it extends the
            // table the header opened.
            if is_row(content) {
                if let Some(range) = ranges.last_mut() {
                    range.1 = index;
                }
                continue;
            }
            in_table = false;
        }
        if let Some(opened) = opens_fence(content) {
            fence = Some(opened);
            continue;
        }
        if lines
            .get(index + 1)
            .is_some_and(|next| starts_table(content, next.content))
        {
            ranges.push((index, index));
            in_table = true;
        }
    }
    ranges
}

/// A header line directly followed by a delimiter line with the same
/// number of cells.
fn starts_table(header: &str, delimiter: &str) -> bool {
    if !has_unescaped_pipe(header) || !has_unescaped_pipe(delimiter) {
        return false;
    }
    let delimiter_cells = cells(delimiter);
    delimiter_cells.iter().all(|cell| is_delimiter_cell(cell))
        && delimiter_cells.len() == cells(header).len()
}

/// A row that continues a table: not blank, an unescaped pipe, and not
/// a fence opener.
fn is_row(content: &str) -> bool {
    !is_blank(content) && has_unescaped_pipe(content) && opens_fence(content).is_none()
}

/// `-`s with an optional `:` at either end, once spaces and tabs around
/// it are trimmed.
fn is_delimiter_cell(cell: &str) -> bool {
    let cell = trim_spaces(cell);
    let cell = cell.strip_prefix(':').unwrap_or(cell);
    let cell = cell.strip_suffix(':').unwrap_or(cell);
    !cell.is_empty() && cell.chars().all(|c| c == '-')
}

/// The row's cells: split on unescaped pipes, after a leading and a
/// trailing unescaped pipe (which open and close the row) are dropped.
fn cells(row: &str) -> Vec<&str> {
    let row = trim_spaces(row);
    let mut pipes = unescaped_pipes(row);
    let mut start = 0;
    if pipes.first() == Some(&0) {
        pipes.remove(0);
        start = 1;
    }
    let mut end = row.len();
    if pipes.last().is_some_and(|&last| last + 1 == row.len()) {
        pipes.pop();
        end = row.len() - 1;
    }
    let mut cells = Vec::with_capacity(pipes.len() + 1);
    for pipe in pipes {
        cells.push(&row[start..pipe]);
        start = pipe + 1;
    }
    cells.push(&row[start..end]);
    cells
}

/// The byte offset of every `|` not escaped by a backslash.
fn unescaped_pipes(content: &str) -> Vec<usize> {
    let mut pipes = Vec::new();
    let mut escaped = false;
    for (offset, c) in content.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '|' {
            pipes.push(offset);
        }
    }
    pipes
}

/// Whether the line holds a `|` not escaped by a backslash.
fn has_unescaped_pipe(content: &str) -> bool {
    !unescaped_pipes(content).is_empty()
}

/// Spaces and tabs only — the whitespace a Markdown row is written
/// with, the same in all three implementations whatever each
/// language's own `trim` counts.
fn trim_spaces(text: &str) -> &str {
    text.trim_matches(|c| c == ' ' || c == '\t')
}

/// The fence a line opens — its marker and length — if it does: at
/// most three spaces of indentation, then three or more backticks or
/// tildes; a backtick fence's info string holds no backtick.
fn opens_fence(content: &str) -> Option<(char, usize)> {
    let rest = strip_fence_indent(content)?;
    let marker = rest.chars().next().filter(|&c| c == '`' || c == '~')?;
    let length = rest.chars().take_while(|&c| c == marker).count();
    if length < 3 {
        return None;
    }
    let info = &rest[length..];
    (marker == '~' || !info.contains('`')).then_some((marker, length))
}

/// Whether a line closes the fence `marker`×`length` opened: at most
/// three spaces of indentation, at least `length` of the same marker,
/// then only spaces and tabs.
fn closes_fence(content: &str, marker: char, length: usize) -> bool {
    let Some(rest) = strip_fence_indent(content) else {
        return false;
    };
    let run = rest.chars().take_while(|&c| c == marker).count();
    run >= length && trim_spaces(&rest[run..]).is_empty()
}

/// The line after up to three leading spaces; `None` for four or more.
fn strip_fence_indent(content: &str) -> Option<&str> {
    let indent = content.len() - content.trim_start_matches(' ').len();
    (indent <= 3).then(|| &content[indent..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One case of the shared fixture file every implementation reads.
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        input: String,
        separated: String,
        table_paragraphs: Vec<u32>,
    }

    fn cases() -> Vec<Case> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/markdown_tables/cases.json"
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn header_cells_reads_only_the_header_line_of_each_labeled_block() {
        let segment = "[0] 部品 | 幅\n--- | ---\nQuill | 12 mm\n\n\
                       [1] |  色 |\t| 重 |\n| 赤 | 3 |\n\n\
                       [x] | 偽 |\n\n[] | 無 |\n\n\
                       [2] |\n\n\
                       [4] 片 | 側 |\n\n[5] | 左 | 右\n\n\
                       | 外 |\n\n\
                       [3] 本文 | 中";
        let mut cells: Vec<String> = header_cells(segment).into_iter().collect();
        cells.sort();
        // [0]: a header followed by its delimiter, no outer pipes. [1]: a
        // connector row, trimmed of spaces and tabs, its empty cell left
        // out; its data row (`赤`) is not a header. `[x]`, `[]` and an
        // unlabeled line open no block; a lone `|` has no cell; a pipe on
        // one side only closes no row; prose with a pipe and no delimiter
        // is no table.
        assert_eq!(cells, ["幅", "色", "部品", "重"]);
    }

    #[test]
    fn the_shared_fixture_cases_separate_and_locate_as_written() {
        let cases = cases();
        assert!(cases.len() >= 20, "the fixture file lost its cases");
        for case in cases {
            let separated = separate_tables(&case.input);
            assert_eq!(separated, case.separated, "{}: separated", case.name);
            assert_eq!(
                separate_tables(&separated),
                separated,
                "{}: a second pass inserts nothing",
                case.name
            );
            assert_eq!(
                table_paragraphs(&separated),
                case.table_paragraphs,
                "{}: table paragraphs",
                case.name
            );
        }
    }

    /// One case of the shared header-repeat fixture (ADR 0060 §2.6),
    /// read through the labeled rendering every implementation has.
    #[derive(serde::Deserialize)]
    struct HeaderCase {
        name: String,
        text: String,
        cap: usize,
        labeled: String,
    }

    #[test]
    fn the_shared_header_repeat_cases_label_as_written() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/markdown_tables/header_repeat.json"
        );
        let cases: Vec<HeaderCase> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(cases.len() >= 7, "the fixture file lost its cases");
        for case in cases {
            assert_eq!(
                super::super::run::labeled_segment(&case.text, case.cap),
                case.labeled,
                "{}",
                case.name
            );
        }
    }

    #[derive(serde::Deserialize)]
    struct HasTableCase {
        name: String,
        text: String,
        has_table: bool,
    }

    #[test]
    fn the_shared_has_table_cases_judge_as_written() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/markdown_tables/has_table.json"
        );
        let cases: Vec<HasTableCase> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(cases.len() >= 12, "the fixture file lost its cases");
        for case in cases {
            assert_eq!(has_table(&case.text), case.has_table, "{}", case.name);
        }
    }

    #[test]
    fn only_a_dot_md_path_is_read_as_markdown() {
        assert!(is_markdown_path(Path::new("docs/a.md")));
        assert!(is_markdown_path(Path::new("docs/A.MD")));
        assert!(!is_markdown_path(Path::new("docs/a.txt")));
        assert!(!is_markdown_path(Path::new("docs/md")));
        assert!(!is_markdown_path(Path::new("docs/a.markdown")));
    }
}
