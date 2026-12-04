# 0059. A PPTX chart becomes one table-shaped paragraph

- **Status**: Accepted
- **Date**: 2026-12-01
- **Issue**: #1117
- **Related**: ADR 0007 (ingest connectors: §7.2's one locator per paragraph,
  the #352 ruling that PPTX spends it on `slide`), #1115 (the Excel connector,
  which reuses this paragraph shape for its own charts), #1114 (Markdown
  tables, whose table work this shape and row format stay compatible with)
- **Supersedes**: — / **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

`PptxConnector` (Python and TypeScript) walks a slide's shapes and never opens
the separate `ppt/charts/chartN.xml` part a chart lives in. A slide holding a
chart is named in the `partial_extraction` diagnostic, and the chart's title,
axis titles, series names, categories, and values reach no passage.

In a PPTX the chart's source data lives in an embedded workbook
(`ppt/embeddings/*.xlsx`), not in the slide text. The cached values inside the
chart part are the only place a connector can read the numbers from. So the
numbers are not a duplicate of anything already ingested.

`python-pptx`'s chart API is not usable as the reader. On a pie chart its axis
accessors raise `ValueError`, which inside the shape walk turns the whole deck
into `corrupt`. On a scatter chart it exposes no X values. It also
re-formats every number (`1` becomes `1.0`), so its output could not match the
TypeScript twin, which reads OOXML directly.

## 2. Decision

**Both connectors read the chart part's XML directly and turn each chart into
one paragraph: its title, its axis titles, then its data as table rows
(`| | 売上 | 利益 |`), with every value copied verbatim from the part's own
caches. The paragraph carries the slide's `slide` locator. Every table row,
a chart's or a DOCX, PPTX or HTML table's, is closed by a pipe at both
ends.**

1. **Which shapes.** A `p:graphicFrame` whose `a:graphicData/@uri` is
   `http://schemas.openxmlformats.org/drawingml/2006/chart`, in the walk's
   existing order (group shapes recursed into). Its `c:chart/@r:id` resolves
   through the slide's relationships to the chart part.
   Elements are matched by namespace, not by the prefix the part happens
   to use, so a part written with a default namespace or another prefix
   reads the same.
2. **The lines, in order.** Empty lines are left out.
   1. The chart title (`c:chart/c:title`).
   2. Each axis title (`c:catAx`, `c:valAx`, `c:dateAx`, `c:serAx` under
      `c:plotArea`, in document order), one line each.
   3. The data rows (item 4).

   A title's text is its rich text (each `a:p` read the way a slide paragraph
   is, the `a:p`s joined with `\n`) or, failing that, its `c:strRef`/
   `c:strCache` points joined with a space.
3. **Series and points.** Every `c:ser` under every chart-type child of
   `c:plotArea` (an element whose local name ends in `Chart`), in document
   order, so a combination chart lists all its series.
   - The name is `c:tx`'s string-cache points joined with a space, or its
     `c:v`; absent means `""`.
   - The categories are `c:cat`, or `c:xVal` for a scatter or bubble chart.
     The values are `c:val`, or `c:yVal`.
   - A point list is read from whichever cache the element holds:
     `c:strRef/c:strCache`, `c:numRef/c:numCache`,
     `c:multiLvlStrRef/c:multiLvlStrCache`, `c:strLit`, or `c:numLit`. It is
     the cache's `c:pt` elements keyed by their `idx`. An `idx` is usable
     when it is plain ASCII decimal digits (ASCII whitespace around them
     allowed) no larger than 2^53 − 1, the largest integer the TypeScript
     twin holds exactly; a point without a usable `idx` is skipped. Each point is its
     `c:v` text, verbatim. `c:ptCount` is not used, and nothing is sized
     from an `idx` or a count: both are numbers the file states, and a small
     file can state two billion.
   - A multi-level category reads its first `c:lvl` as the innermost level,
     read at each index exactly. An outer level holds a point only where its
     label starts, so each outer label carries forward to the next index its
     level has a point at. An index the innermost level has no point at has
     no innermost label (`West`, not the previous row's `West / Q2`). The
     carry-forward also reaches an index that only a value holds a point
     at (`East` for a value past the last category). A
     category's label is its levels joined with ` / `, outermost first
     (`East / Q1`).
4. **The data rows.** When every series has the same category labels (or
   none), the series share one table:
   - a header row: `""`, then each series name;
   - one row per index that the categories or any series hold a point at,
     in index order: the category label, then each series' value at that
     index (`""` where a list has no point there).

   Otherwise each series gets its own table in turn (a header row `""` and its
   name, then category and value per index). Two series have the same
   category labels when their non-empty labels sit at the same indexes. A
   row whose cells are all empty is left out; a cell counts as empty
   when it holds nothing but whitespace from one fixed set both languages
   share (ASCII whitespace and the Unicode space separators, not U+0085
   or U+FEFF), and the same test decides whether a title is empty. No
   fixed word is added; the paragraph holds only text the chart part
   itself contains. The rows are written in the table row format of
   item 10.
5. **Locator.** The paragraph carries `{"kind": "slide", "value": "N"}`, like
   every other body paragraph on the slide (ADR 0007 §7.2, the #352 ruling).
   No `chart` locator kind is introduced. What marks the paragraph as a chart
   is its shape, not its locator.
6. **Bounds.** `max_chart_rows` (default 1000) caps one chart's data rows.
   Rows past it are dropped, and the drop is named in `partial_extraction`.
   A per-series table the cap leaves no row of is dropped whole, header
   included.
   `max_chart_rows` must be a non-negative integer; anything else is refused
   when the connector is built. The row cap bounds rows, not series or
   bytes, so the document's passage cap (`MAX_PASSAGE_BYTES`) is also
   guarded: when the deck's text is over it, chart paragraphs are left out,
   largest first (the earlier one on a tie), until it fits, each named in
   `partial_extraction`, and locators and sections are renumbered. Charts
   never turn a deck that read before this change into `content_too_large`.
   A deck whose text is still over the cap with every chart left out is
   `content_too_large`, as before, and its message gives the size before
   any chart was left out; so is a deck of nothing but charts that
   are over the cap together.
7. **Failure stays local, except malformed XML.** A chart whose
   `c:chart` has no `r:id`, whose relationship dangles, whose relationship is not a chart relationship
   (its type does not end in `/chart`), whose part is missing, or whose part
   is well-formed XML but not a chart (its root is not `c:chartSpace`)
   contributes no paragraph and is named in `partial_extraction`; the rest
   of the deck is read. `python-pptx` follows a relationship whatever its
   type, so the Python connector checks the type itself. A chart that
   reads but yields no text (references with no cached points) is named
   too, since the marker scan does not name a chart the walk reached
   (item 8). When the deck has no paragraph left and fails `ocr_required`,
   these charts are named in that failure's message instead. A
   relationship target resolves against the slide part's own folder. A chart part that is not well-formed XML makes the deck `corrupt`:
   `python-pptx` parses every part when it opens the package, so the Python
   connector cannot get past it, and the TypeScript twin follows the same
   rule it already follows for a malformed `.rels` part.
8. **Diagnostics.** With chart extraction on, the slide-XML marker scan
   lists `chart` only when the slides hold more `c:chart` references than
   the shape walk tried to read (a chart inside `mc:AlternateContent`,
   which the walk does not enter). A walked frame counts the one reference
   it reads, the `c:chart` right under its `a:graphicData`, or none: a
   frame with no reference cannot cancel out an unread one, and a second
   reference inside a walked frame is still named (issue #1124). The single `partial_extraction` diagnostic joins its
   parts with `; `: the remaining marker kinds (SmartArt, embedded objects),
   then each chart that could not be read, held no data, or was cut, named
   by its position in the walk and its slide, in walk order
   (`chart 2 on slide 1 could not be read`,
   `chart 1 on slide 2 has no readable data`,
   `chart 1 on slide 3 truncated to 1000 of 4200 rows`), then each chart
   item 6 left out
   (`chart 1 on slide 4 left out: the deck's text is over the 8388608-byte passage cap`).
9. **Option and fingerprint.** `extract_charts` (default on; `extractCharts`
   in TypeScript) turns this off and restores the old behavior, `chart` marker
   included. `extract_charts` and `max_chart_rows` enter the options digest,
   and `PARSER_VERSION` moves from `1.0.0` to `1.1.0` in both languages, so a
   connector checkpoint re-reads a deck it read before this change.

10. **The table row format.** A row is written `|`, then each cell
    followed by ` |`, with a space before a non-empty cell's text:
    `| a | b |`, `| | 売上 | 利益 |`, `| c | |`. Rows are joined with `\n`.
    This applies to charts and to the tables the DOCX, PPTX and HTML
    connectors already wrote as `a | b` (Python and TypeScript alike).

    The old format broke at a paragraph's edges. Every paragraph's text is
    trimmed at both ends, so a header row ` | 売上 | 利益` whose first
    cell is empty (the corner above the category column) became
    `| 売上 | 利益`. Split on ` | `, that is two cells against the data
    rows' three, and the series names sit one column off. A last row
    ending in an empty cell (`c | `) lost that cell the same way. The
    corner cell stays empty rather than holding a fixed word, so the
    row format, not the cell, has to survive the trim: with a pipe at both
    ends, the trim never reaches a separator.

    The DOCX and HTML connectors' `PARSER_VERSION` moves from `1.0.0` to
    `1.1.0` in both languages, as PPTX's does in item 9, so a connector
    checkpoint re-reads a file whose table text changed.

## 3. Consequences

- A deck whose only content is a chart now yields a passage instead of
  `ocr_required`.
- Numeric questions about a chart ("2025 年の売上は?") can be answered from
  the passage.
- The values are the cache's raw values, not what the slide displays. The
  cache's `c:formatCode` is not applied, so a date category reads as its
  serial number (`45658.0` for 2025-01-01) and a value formatted `0%` reads
  as `0.25`, not `25%`. Applying number formats would mean implementing
  Excel's format language in both connectors.
- Reading the values from the cache, not from the embedded workbook, means a
  chart whose cache is stale (the workbook edited without the chart
  refreshing) is ingested as the chart last drew it, not as the workbook
  holds it.
- Interpretation (trends, "rising") stays with the model, as for every other
  paragraph.
- Excel charts (#1115) reuse items 2–4 and 10 unchanged, with Excel's own
  locator.
- A table passage ingested before this change reads `a | b`. It changes
  to `| a | b |` only when its file is read again; a checkpointed sync
  does that on its next run (item 10).
- The closing pipes add a few bytes per table row, so a table-heavy
  document that was just under the passage cap can now be
  `content_too_large`. Item 6's leave-out covers charts only; tables are
  not left out.
- A cell whose own text holds ` | ` or a line break is still written as
  is, so such a row reads as more cells or more rows than it has. That is
  unchanged by this decision and left to the Markdown table work (#1114).
