# 0060. A Markdown table is its own paragraph, cited as a table

- **Status**: Accepted
- **Date**: 2026-12-05
- **Issue**: #1114
- **Related**: ADR 0003 §7 (the one paragraph split every lane shares),
  ADR 0007 §5 and §7 (the text connector; one locator per paragraph),
  ADR 0013 (the occurrence check), ADR 0059 (the `| a | b |` row shape
  connector tables and charts already write), #1115 (the Excel connector,
  which builds on this decision)
- **Supersedes**: — / **Superseded by**: ADR 0063 (§2.7 only — a prompt rule
  for table cells is now added)

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

`taguru extract` and the SDK's `TextFileConnector` read a Markdown pipe table
as ordinary text. Paragraphs are separated by blank lines alone
(`src/paragraph.rs`), so a table with no blank line before or after it
shares a paragraph with the surrounding prose. A table larger than one chunk
(`CHUNK_BYTES`, 24 KiB) is cut at line breaks, and only the first piece
carries the column header row. Nothing cites a Markdown table as a table,
and passage-search hits return neither a section nor a locator.

A trial on three made-up product documents (one model, one run each) read
small tables correctly, but a support matrix written with `○`/`×`/`△`
lost 11 of its 15 cells: the model rewrote the symbols as `yes`/`no`/
`limited`, and the occurrence check removed the words the document never
uses.

The paragraph split cannot simply change. It is recomputed whenever a
passage is loaded, while paragraph numbers are stored: association
locators (`AssocOp.paragraph`), the passage store's questions, sections
and locators, exports, and extract batches. A split that started a new
paragraph at a table would make every stored number after the first such
table point at a different paragraph, with no version stamp to detect it.

## 2. Decision

**The split stays as it is. The two Markdown readers insert the blank lines
a table is missing when they read a `.md` file, so a table becomes its own
paragraph in newly ingested text and carries a `table` locator. When a
table paragraph is cut into chunk pieces, every later piece repeats its
header. Passage-search hits return the paragraph's section and locator.**

1. **Where blank lines are inserted.** `taguru extract`'s
   `read_segment` (which `taguru benchmark` shares) and the SDK's
   `TextFileConnector.read` (Python and TypeScript). Only files whose
   extension is `.md`, compared case-insensitively — the same files whose
   ATX headings the connector reads as sections. A `.txt` file is read as
   before.
2. **What a table is.** One rule, implemented three times (Rust, Python,
   TypeScript) and pinned by one shared fixture file
   (`tests/fixtures/markdown_tables/cases.json`):
   1. Lines inside a fenced code block are never part of a table. A fence
      opens on a line indented by at most three spaces that starts with at
      least three backticks or tildes (a backtick fence's info string has
      no backtick), and closes on a line of the same character, at least
      as long, indented by at most three spaces, with only whitespace
      after it. An unclosed fence runs to the end of the text.
   2. A table starts at a header line, followed directly by a delimiter
      line. Both hold an unescaped `|`. Each delimiter cell, trimmed, is
      `-`s with an optional `:` at either end. The header and the
      delimiter have the same number of cells (a leading and a trailing
      unescaped `|` open and close the row; they do not add cells).
   3. The table goes on over each next line that is not blank, holds an
      unescaped `|`, and does not open a fence. It ends before the first
      line that fails one of these. Unlike GitHub's renderer, a line with
      no pipe ends the table rather than becoming a row, so a note written
      directly under a table stays prose.
   4. Indentation is not otherwise read. A table inside a list item or an
      indented code block is still a table.
3. **What is inserted.** If the line before a table's header is not blank,
   one empty line is inserted before the header. If the line after its
   last row is not blank, one empty line is inserted after the last row.
   The inserted line ends the way the line before it ends (`\r\n` or
   `\n`). Inserting is idempotent: a second pass inserts nothing.
4. **What changes for stored data.** Only text read after this change.
   A passage already stored keeps its text and its paragraph numbers. A
   document ingested again gets the new text, and its source is replaced
   whole, which renumbers its paragraphs as any edit to the document
   already does. The stored passage of a `.md` file is no longer
   byte-for-byte the file: it is the file with these blank lines. The
   connector's fingerprint still hashes the raw bytes, so the
   `TextFileConnector` parser version is raised (1.0.0 → 1.1.0) to make a
   checkpointed sync read every Markdown file again.
5. **The locator.** Every table paragraph gets a `table` locator whose
   value is the table's 1-based position among the document's Markdown
   tables (`"1"`, `"2"`). This is the value `DocxConnector` gives a
   top-level table; Markdown has no nested tables. `TextFileConnector`
   emits it as a `LocatorEntry`. `taguru extract` writes it as a locator
   line (`{"paragraph": N, "locator": {"kind": "table", "value": "1"}}`),
   the first locator lines `extract` writes, and only when the batch
   carries its passage — as for a fact's paragraph, `--no-passage` leaves
   nothing to locate into.
6. **The header repeated in later pieces.** This changes prompt input
   only; the stored passage is never cut. When a paragraph larger than one
   piece is cut at line breaks — or inside a line longer than the room,
   as any oversized paragraph is (`labeled_segment` and
   `split_labeled_piece` in `taguru extract`, `labeled_document` /
   `labeledDocument` in the SDKs) — each piece after the first starts
   with the paragraph's header, after the `[N] ` label. The header is
   read from the paragraph's own shape, never from the fence or file
   type item 2 looks at, so a table-shaped paragraph inside a fenced code
   block repeats its header too:
   1. A paragraph whose first two lines are a header and a delimiter
      (item 2.2) repeats those two lines.
   2. Otherwise, a paragraph whose first line starts and ends with `|`
      (the rows `DocxConnector`, `PptxConnector` and `HtmlConnector`
      write, which have no delimiter line) repeats that line. Only the
      first line is read, so a piece whose last row was cut mid-line,
      or a row whose cell holds a line break, still names its header
      when the ladder cuts it again.
   3. Any other paragraph repeats nothing.
   4. Each piece's room is reduced by the header's length, so a piece
      with its label and header still fits the chunk. If the header takes
      half the room or more, nothing is repeated, so a cut always makes
      progress and stays as it is today.
   5. The extraction prompt revision (`PROMPT_VERSION`) goes from 8 to 9,
      in all three producers at once.
7. **Symbol cells.** No prompt rule is added for now. A rule asking for
   a cell's value as the document writes it (`○`, `×`, `△`) was measured
   on the trial's support matrix (15 cells, two models; each setting gave
   the same output on every run). Without the rule, one model got 0 cells
   right and the other 11. With the rule, the first rose to 9 and the
   second fell to 1: it kept the symbol but dropped the column (the
   version) the cell belongs to. A second wording, asking for both the
   row and the column, did not bring the second model back. The rule is
   reworked in #1147. The occurrence check needs no change either way: a
   name found verbatim in the segment passes, whatever its length (ADR
   0013).
8. **Search hits.** A passage-search hit (`PassageHit`) gains `section`
   and `locator`, resolved for the hit's paragraph exactly as
   `attributions[]` resolves them. Each is left out when the paragraph has
   none. The SDK retrievers put both on the documents they return
   (`metadata["section"]`, and `metadata["locator"]` as
   `{"kind", "value"}`), text lane and graph lane alike.

## 3. Consequences

- A table written directly under a heading or a sentence no longer shares
  that paragraph, so a fact cited to the table cites the table alone.
- A Markdown table is cited the way a DOCX table is, and a search hit says
  which table it fell in. The column a hit's row sits under is still read
  from the paragraph's header row, which every piece of a large table now
  carries in the prompt but a search hit does not carry on its own.
- A document ingested before this change and one ingested after differ in
  paragraph count if it holds a table without blank lines around it.
  Comparing citations across that boundary needs both read the same way.
- `taguru extract` reruns every Markdown segment holding such a table: its
  text, and so its manifest hash, changed. The prompt revision (item 6.5)
  reruns every segment anyway.
- Excel (#1115) writes its sheets as `| a | b |` rows, which item 6.2
  already covers.
- A cell whose own text holds ` | ` or a line break is still written as is
  by the DOCX, PPTX and HTML connectors (ADR 0059's consequence). This
  decision does not change that.
- What a GitHub-flavored renderer counts as a table and what this rule
  counts can differ at the edges (a pipeless row, a mismatched cell count,
  a table inside an HTML block). The difference only decides where a
  blank line is inserted and which paragraph is labeled a table; no text
  is removed or reordered.

## 4. Rollout

Three pull requests, in this order:

1. Items 1–5: blank lines and the `table` locator, in `taguru extract` and
   both `TextFileConnector`s.
2. Items 6–7: the repeated header in all three producers, and the
   measurement that kept the prompt rule out.
3. Item 8: the wire change to `PassageHit`, its SDK types and fixtures,
   and the retrievers.
