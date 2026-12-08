# 0061. An XLSX sheet becomes table paragraphs, one per block

- **Status**: Accepted
- **Date**: 2026-12-06
- **Issue**: #1115
- **Related**: ADR 0007 (ingest connectors; §7's one locator per
  paragraph), ADR 0059 (the chart paragraph and the `| a | b |` row),
  ADR 0060 (a table paragraph's header repeated when it is cut)
- **Supersedes**: — / **Superseded by**: ADR 0064 (§2.9.1's `mc:Choice`
  rule only — only the first choice is entered)

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

The ingest connectors read PDF, HTML, DOCX, PPTX, Markdown and plain text,
but not Excel. A workbook is almost entirely tables, so how a table becomes
text decides almost everything about how well a workbook can be searched
and cited. ADR 0060 settled how a table paragraph is handed to the model
(its header repeated when it is cut); this ADR settles how a sheet becomes
table paragraphs.

The Python and TypeScript connectors must produce the same text for the
same file. The DOCX and PPTX work (#1125–#1141) showed how a library that
reads a format one way in one language and the hand-written reader in the
other drift apart, and ADR 0059 already chose to read chart XML directly
because `python-pptx` re-formats numbers. A spreadsheet library does the
same to cell values (`openpyxl` turns a date-formatted number into a
`datetime` and every number into an `int` or a `float`).

## 2. Decision

**Both connectors read the workbook's OOXML directly. Each sheet is cut
into blocks at blank rows; each block becomes one table paragraph whose
rows are written `| a | b |`, under the sheet's name as its section and a
`sheet` locator naming the block's range. Cell values are copied verbatim
from the file, except that a date-formatted number becomes an ISO date.**

1. **Which files.** `.xlsx` and `.xlsm` (a macro-enabled workbook; the
   macros are not read), compared case-insensitively. The workbook part's
   content type must be a worksheet workbook's (`…spreadsheetml.sheet.
   main+xml` or `…ms-excel.sheet.macroEnabled.main+xml`); anything else is
   `corrupt`. `.xls` (the binary format) and `.csv` are not read:
   `unsupported_format`.
2. **How it is read.** Python with `zipfile` and `xml.etree`, TypeScript
   with `fflate` and `fast-xml-parser`, both following the package's
   relationships (`_rels/.rels` → workbook → its `.rels` → sheets, shared
   strings, styles) and matching elements by local name, so a Strict-
   conformance workbook reads the same. No new dependency. A password-
   protected workbook (an OLE2/CFB container) is `encrypted`; a file that
   is not a readable package, or whose XML does not parse, is `corrupt`.
   The file is capped at 64 MiB, enforced by the read itself (a size
   checked first and read after could change in between), and its
   decompressed parts at 256 MiB (`content_too_large`), measured by real
   decompression as the other OOXML connectors do. A part whose prolog
   declares a DTD (the same characters in a comment or a cell's text are
   content, not a declaration), declaring an encoding
   other than UTF-8 or UTF-16, holding bytes its encoding cannot decode,
   or using a namespace prefix it never binds is `corrupt`, as is a member
   whose compressed data does not inflate; both languages refuse the same
   parts, so neither reads text the other cannot.
3. **Which sheets, rows and columns.** Worksheets in workbook order. A
   hidden or very hidden sheet, a hidden row and a hidden column are not
   read; each sheet, and the count of hidden rows and columns that hold a
   value, is named in one `partial_extraction` diagnostic. A hidden column
   range is clamped to the sheet's last column (XFD, 16384), so a
   declared range costs no more than the sheet can hold. A chartsheet
   (a sheet that is one chart) is read for its charts (item 9).
4. **Blocks.** Only cells holding a value count; formatting alone never
   extends a sheet. Rows are walked in order, skipping hidden ones. Two
   visible rows belong to the same block when no visible row between them
   is missing or empty, so a blank row (or a run of them) ends a block. A
   row whose only values sit in hidden columns is not blank: it is left
   out of the block but does not split it. The rows between two blocks
   are counted, not walked, so a gap of a billion rows costs nothing. A
   block's columns run from its leftmost to its rightmost value, hidden
   columns left out, and every row in it writes every such column, empty
   cells included, so the columns line up.
5. **The paragraph.** A block's rows joined with `\n`, each written by the
   shared `table_row` (`| a | b |`). Nothing decides which row is the
   header: ADR 0060 §2.6.2 repeats a block's first line when the block is
   cut, so a title written directly above a table, with no blank row
   between, is what gets repeated.
6. **Section and locator.** Every block's paragraph carries a `sheet`
   locator whose value is the block's range in A1 notation with its sheet,
   `売上!A1:F30` — the sheet name in single quotes, a quote inside it
   doubled, when it holds an ASCII character other than a letter, a digit,
   `_` or `.`, is empty, starts with a digit, or reads as an A1 or R1C1
   cell reference (`A1`, `RC`), as Excel itself quotes it. A sheet's first
   block also starts a section named after the sheet, which covers the
   sheet's later blocks. A locator over ADR 0007's locator cap, and a
   section that is empty or over the section cap, is left off; the
   paragraph's text is kept.
7. **Cell values.**
   1. A shared string or an inline string is its text: the text runs in
      order, without the phonetic guide (`rPh`) Japanese workbooks carry,
      and with OOXML's `_xHHHH_` escapes decoded: an escaped surrogate
      pair joins into its character, and a lone surrogate becomes U+FFFD.
   2. A number is the `<v>` text exactly as written — never parsed and
      formatted again, so `1` stays `1` and `0.1` stays `0.1` in both
      languages. A boolean is `TRUE` or `FALSE`; an error is its code
      (`#N/A`); a formula's string result is its text.
   3. A number whose style's number format is a date or time format is
      written as an ISO date (`2025-01-01`), date and time
      (`2025-01-01 09:30:00`), or time (`09:30:00`), by the rules in
      item 8. Every other number format (thousands separators, percents,
      currencies) is not applied. A cell with no `s` attribute has style
      0, the workbook's first cell format, as OOXML defines.
   4. A formula with no cached result is empty, and the count of such
      cells is named in `partial_extraction`. A string formula whose
      cached result is the empty string (`t="str"` with an empty `<v>`)
      has a result, and is not counted.
   5. A merged range's value is the top-left cell's, as the file stores
      it; the range's other cells are empty.
   6. Inside a cell, a line break becomes a space and `|` becomes `\|`,
      so a cell can never read as more rows or more columns (ADR 0060's
      table rule does not split at `\|`). Backslashes standing right
      before a `|` are doubled first, since that rule reads a backslash
      as escaping the next character: the cell `a\|b` is written
      `a\\\|b`, not `a\\|b`. Spaces and tabs at a cell's
      edges are trimmed. Only this connector does this; the DOCX, PPTX and
      HTML connectors keep writing a cell as it is.
8. **Dates.**
   1. A number format is a date or time format when its id is a built-in
      date or time id (14–22, 27–36, 45–47, 50–58), or when its format
      code — with quoted text, `\`-escaped characters, `[…]` sections and
      `E+`/`E-` removed, and `General` excepted — contains `y`, `m`, `d`,
      `h` or `s` in either case.
   2. The date part is written when the format has `y` or `d`, or has `m`
      and neither `h` nor `s`; the time part when it has `h` or `s`. The
      built-in ids 18–21, 32, 33 and 45–47 are time only; 22 is both; the
      other built-in ids are date only.
   3. The serial counts days from the workbook's epoch: 1899-12-30, or
      1904-01-01 when the workbook says `date1904`. In the 1900 system a
      serial below 60 counts from 1899-12-31, and 60 itself is written
      `1900-02-29`, the day Excel shows for it.
   4. The fraction is rounded to the nearest second, a half second up; a
      time that rounds to 24:00:00 moves to the next day.
   5. A value that is not a number, is negative, falls after 9999-12-31,
      or is a time-only format's value of a day or more is written as the
      raw `<v>` text instead.
9. **Charts.** Each chart becomes one paragraph in ADR 0059's format
   (title, axis titles, then the data as table rows, every value the
   chart part's own cached text), read by the module the PPTX connector
   uses (`_chart.py`, `chart.ts`).
   1. **Which charts.** A worksheet's or a chartsheet's drawings, in their
      relationship order, and in each drawing every chart reference in
      document order: group shapes and `mc:Choice` are entered,
      `mc:Fallback` is not (it repeats a choice). A reference in the chart
      namespace is read; the newer `chartEx` kind (`cx:chart`) is named,
      not read. Charts are numbered per sheet in this order, counting every
      reference, read or not.
   2. **Where.** A worksheet's charts follow its blocks; a sheet whose
      first paragraph is a chart starts its section there. A chartsheet's
      charts start a section named after it. A chart's text is one
      paragraph: runs of blank lines inside it (an empty title paragraph,
      a value holding a blank line) collapse to one line break, as a
      deck's chart text does, so it never splits downstream and shifts the
      paragraphs after it.
   3. **Locator.** The `sheet` locator names the cells the chart is
      anchored over: a two-cell anchor's `from` to `to` (`売上!C1:I16`), a
      one-cell anchor's `from` cell (`売上!C1`). An absolute anchor, an
      anchor whose cell lies past the grid (XFD, row 1,048,576), and every
      chart on a chartsheet carry the sheet alone (`売上`, quoted as in
      item 6). The cap rules of item 6 apply.
   4. **Failure stays local.** A reference with no relationship, a
      relationship that is not a chart relationship, a missing part, or a
      part that fails the workbook's own XML checks (item 2) or is not a
      chart (its root is not `c:chartSpace`, which includes a Strict-
      conformance chart part, since the shared reader reads Transitional
      charts) is named as not read, and the rest of the workbook is read.
      Unlike a deck (ADR 0059 §2.7), a malformed chart part does not make
      the workbook `corrupt`: nothing here parses every part up front. A
      drawing part (or its relationships) that fails those checks is named
      by its position among the sheet's drawings
      (`売上: drawing 1 could not be read`); the sheet's cells, its other
      drawings and later sheets are still read. A chart that yields no
      text is named too, and a chartsheet with no chart reference (and no
      drawing that failed) is named.
   5. **Bounds.** `max_chart_rows` (default 1000; `maxChartRows`) caps one
      chart's rows, and a cut is named, as in ADR 0059 §2.6. The cell
      paragraphs keep the row-by-row passage-cap check of item 10; charts
      are then left out, largest first (the earlier on a tie), until the
      text fits, each named, with locators and sections renumbered. A
      section whose paragraph is left out starts at its sheet's next
      remaining paragraph, and is dropped only when none of the sheet's
      paragraphs remain. Charts never turn a workbook whose cells read into
      `content_too_large`. A workbook of nothing but charts is
      `content_too_large` only when every chart is left out, that is, when
      even the smallest is over the cap on its own; when only their total
      is over, the largest are left out until the rest fit.
   6. **Diagnostics.** Each chart is named in `partial_extraction` with its
      sheet and number: `売上: chart 2 could not be read`,
      `売上: chart 1 has no readable data`,
      `売上: chart 1 truncated to 1000 of 4200 rows`,
      `売上: chart 3 is a newer chart type (chartEx), not read`,
      `売上: drawing 2 could not be read`,
      `グラフ: chartsheet with no chart`, and, after every other part,
      `売上: chart 1 left out: the workbook's text is over the 8388608-byte
      passage cap`.
   7. **Option.** `extract_charts` (default on; `extractCharts`) turns this
      off: a worksheet holding a chart is then named `売上: chart(s)` and a
      chartsheet `グラフ: chartsheet`, as before charts were read. Both
      options enter the options digest. `PARSER_VERSION` stays `1.0.0`: no
      release has shipped the connector without charts.
10. **Title and failure.** The document title is the core properties'
    `dc:title` when present. A workbook with no value in any visible cell
    and no chart text (item 9) is `ocr_required`, as an empty deck is; one
    whose only text is charts that are all over the cap is
    `content_too_large` instead (item 9.5). Text over the passage cap is
    `content_too_large`, checked row by row as the text is built, so a
    sparse sheet whose blocks span thousands of empty columns stops at the
    cap instead of first writing them all.
11. **Parity.** A shared fixture file (`tests/fixtures/xlsx/cases.json`)
    holds each case's package parts as XML text and the expected text,
    locators, sections and diagnostics; both languages build the zip from
    it and read it.

## 3. Consequences

- A workbook's tables can be searched, cited by range and handed to the
  model a block at a time, with a large block's later pieces still under
  their column names.
- A date reads as a date. A chart in the same workbook still shows its
  date categories as serial numbers (ADR 0059 applies no number format),
  so the two can disagree in how they write the same day.
- Percentages, currencies and thousands separators are not applied:
  `0.25` reads as `0.25`, not `25%`, as in charts.
- A title row directly above its table is repeated as the table's header
  in later pieces. A blank row between the title and the table makes the
  title its own paragraph.
- A merged header cell spanning several columns names only its first
  column; the cells it covers read empty.
- Hidden content is never ingested silently: each hidden sheet, and the
  hidden rows and columns that hold values, is named.
- A chart is cited by where it sits on the sheet, so a block and the
  chart drawn beside it can be told apart, but the locator says nothing
  of which cells the chart plots; its series references (`c:f`) are not
  read.
- A chart of the newer `chartEx` kinds (waterfall, treemap, sunburst,
  histogram, box and whisker, funnel, map) is named but not read.

## 4. Rollout

1. Items 1–8, 10, 11: the connector in Python and TypeScript. It joins the
   default connector list, which the object-storage sync shares, so the
   same step adds the workbook content types to that sync's content-type
   fallback.
2. Item 9: charts.
3. Docs.
