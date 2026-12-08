# 0064. A flow diagram becomes step rows, read from attached connectors

- **Status**: Proposed
- **Date**: 2026-12-08
- **Issue**: #1118
- **Related**: ADR 0007 (ingest connectors; §7's one locator per
  paragraph), ADR 0059 (the chart paragraph, the `| a | b |` row, charts
  left out over the passage cap), ADR 0061 (the XLSX connector), ADR 0063
  (a table cell is one fact: the row's name, the column's header, the cell)
- **Supersedes**: ADR 0061 §2.9.1's `mc:Choice` rule (every choice
  entered) / **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

Business flows are often drawn in Excel or PowerPoint as shapes joined by
arrows. Neither connector reads the arrows. The PPTX connector reads each
shape's text but not which shape leads to which. The XLSX connector
(ADR 0061) reads cells and charts only: the text of a worksheet's shapes
is dropped, and `partial_extraction` does not name it.

Both formats draw with DrawingML. A connector line (`cxnSp`) can be glued
to the shapes at its ends: `a:stCxn` and `a:endCxn` then name those shapes'
ids, so "shape A leads to shape B" can be read with no geometry. A line
whose ends only lie near shapes says nothing without coordinates.

Before deciding, #1118 counted lines in two public business-flow workbooks
from one ministry (the 人口動態調査 and 国民年金 standard specifications;
an older 国民年金 edition was a near copy and is not counted separately).
No real PowerPoint flow was found to measure.

| | 人口動態 | 国民年金 |
|---|---|---|
| lines (connectors and line shapes) | 88 | 692 |
| glued at both ends | 34 | 395 |
| …with an arrowhead | 28 | 285 |
| …and both ends named (item 4) | 6 (7%) | 92 (13%) |

The usual node is a group: a text rectangle, a textless frame and an icon,
with the connector glued to the frame. Of the lines not read, most are
glued at one end only, or end at a textless symbol (a decision diamond, a
database icon, a junction circle); in 国民年金, 26 glued ends name a shape
id that is not in the drawing. Of the lines glued at both ends with no
arrowhead (6 and 110), some lead to a bracketed note, others join steps
whose direction is shown by a separate arrow shape or a junction: without
an arrowhead the line itself does not say which way it runs.

How an edge is written was measured with `qwen3:30b-a3b-instruct-2507`
and `qwen3-coder:30b` on six edges of one 国民年金 flow:

| written as | qwen3 instruct | qwen3-coder |
|---|---|---|
| `[A] → [B]` lines | 6 of 6, plus one invented | 0 of 6: the label `→` is one character and is removed (#759) |
| `A → B` lines under a caption | 6 of 6, plus one invented | 6 of 6 |
| `「A」の次は「B」。` | 6 of 6 | 6 of 6 |
| `"A" leads to "B".` | 6 of 6 | 6 of 6 |
| a table, `\| Step \| Next step \|` | 6 of 6 | 6 of 6 |

## 2. Decision

**A worksheet's shapes are read for their text. A connector glued at both
ends, with an arrowhead, whose two ends each name one step, becomes a row
of one table paragraph per drawing or slide, `| Step | Next step |`. Every
other line is counted in `partial_extraction`. No coordinates are used.**

1. **Shape text in a worksheet.** Each shape (`xdr:sp`) in a worksheet's
   drawings, or in a chartsheet's when its charts are read, that holds
   text becomes one paragraph, a line per `a:p` (empty lines dropped):
   the text of its runs and fields in order, a line break (`a:br`) as a
   line break. A box whose label wraps over two `a:p` stays one
   paragraph. A shape
   hidden in the drawing (`cNvPr hidden`), or inside a hidden group, is
   not read, and the count of such shapes that hold text is named in
   `partial_extraction` (`業務: 2 hidden shape(s)`), as hidden rows and
   columns are (ADR 0061 §2.3). Drawings are walked in relationship
   order, and each drawing in document order with group shapes entered;
   shapes and charts come in that order, after the sheet's cell blocks. Of
   an `mc:AlternateContent`, only the first `mc:Choice` is entered, or its
   `mc:Fallback` when it has no choice: Office shows one alternative, and
   entering every choice would read the same shape or chart twice. This
   applies to charts too, replacing ADR 0061 §2.9.1's rule that every
   `mc:Choice` is entered. Each paragraph carries
   the `sheet` locator of the anchor it sits in, as a chart's does
   (ADR 0061 §2.9). Shapes are read whether charts are or not, so a
   drawing that does not parse is named either way. Shape text counts
   toward the passage cap as cell text does: a workbook over it is
   `content_too_large`. Text in legacy VML drawings (comments, form
   controls) is not read.
2. **Which lines are steps.** A `cxnSp` with both `a:stCxn` and
   `a:endCxn`, and an arrowhead (`a:headEnd` or `a:tailEnd` in its own
   `a:ln` whose `type` is not `none`). Arrowheads set only by a theme's
   line style are not seen.
3. **Direction.** An arrow at the end (`tailEnd`) reads start → end; at
   the start (`headEnd`), end → start; at both, one row each way.
4. **Naming an end.** The glued id must name exactly one shape in the
   same drawing part or slide, among the alternatives item 1 reads; a
   missing or repeated id names nothing, and so does a hidden shape or a
   shape inside a hidden group, whose text item 1 does not read. The
   shape's own text is its name: its lines (each `a:p`, split again at a
   line break) trimmed of white space, blank ones dropped, and joined by
   one space, or by nothing when the characters on both sides of the
   break are CJK (kana, ideographs, CJK punctuation and full-width forms,
   by code point range; Hangul is not), as CSS Text 3 §4.1.3 drops a
   segment break between East Asian wide characters, so a label wrapped
   as 届書データ / の抽出 is the step 届書データの抽出. In the row, `|` is
   written `\|` and a backslash before it doubled, as ADR 0061 §2.7.6
   writes a cell. A shape with no text takes the text of the nearest
   group around it that holds exactly one shape with text; a group holding
   two or more names nothing, and a group with none passes the question to
   the group around it; a hidden shape's text does not count there
   either. A connector with an end that names nothing is not a row, nor
   is one whose two ends name the same step (a frame glued to its own
   label). Junction circles and other textless symbols are not followed
   through.
5. **The paragraph.** One per drawing part (XLSX) or slide (PPTX) that
   has at least one row: the header `| Step | Next step |`, the delimiter
   row `| --- | --- |`, and one row per step in connector document order,
   written by the shared `table_row`, with a repeated row left out. The
   table form was chosen from the measurement in §1: both models read
   every edge, ADR 0063 already states how a table row becomes facts, and
   the paragraph does not depend on the document's language. The
   delimiter row is there because, without it, `qwen3:30b-a3b-instruct`
   still read the six steps but added seven facts the rows do not state
   (`内容確認 | procedure | 1`, the `1` taken from the heading); with it, it
   added none. Read in context, as the connector writes one 国民年金 sheet
   (its 42 shape paragraphs, then the flow paragraph), both models stated
   all four of that sheet's steps. In a workbook it follows the
   drawing's shapes and charts and carries the sheet's `sheet` locator
   with no range; in a deck it follows the slide's body paragraphs,
   before its speaker notes, and carries the slide's `slide` locator.
6. **Not read.** For each sheet or slide, the lines that are not rows are
   counted in one `partial_extraction` part: connectors not glued at both
   ends, connectors with no arrowhead, connectors with an end that names
   nothing, and line shapes (`sp` drawn as a line or a connector
   geometry), e.g. `業務: 12 of 30 line(s) not read as flow steps`, or
   `12 of 30 line(s) on slide 3 not read as flow steps` in a deck. Hidden
   lines are not counted, and neither are the lines of a drawing part or
   slide where no connector is glued at either end: that is not a flow
   but dividers or borders (the 人口動態 cover sheet drew six such
   lines), and naming them would be noise.
7. **Options and the cap.** Both connectors take `extract_flows`
   (`extractFlows`), default on; off, no rows are written and no lines
   are counted. A flow paragraph is left out over the passage cap as a
   chart is (ADR 0059 §2.6), largest first, and named
   (`業務: flow 1 left out: …`, `flow on slide 3 left out: …`).
8. **One reader.** The rows are read from the part's XML by a shared
   module in each language (`_flow.py`, `flow.ts`), as charts are
   (`_chart.py`, `chart.ts`). `python-pptx` has no way to read a
   connector's glued shapes, so the Python PPTX connector passes the slide
   part's bytes to it too. Both languages write the same text for the same
   file, checked by a shared fixture.
9. **Versions.** Each connector's parser version takes its next minor
   version with each step: XLSX shape text is 1.1.0 in Python and 1.2.0
   in TypeScript (whose 1.1.0 was #1152); flows take XLSX to 1.2.0 and
   1.3.0, and PPTX to 1.5.0 in Python and 1.11.0 in TypeScript (after the
   shared blank-line fix took them to 1.4.0 and 1.10.0). A source read by
   an older version is re-read.

## 3. Consequences

- In the measured workbooks only 7% and 13% of lines become rows. Every
  row is an arrow the author glued to both steps: no row is inferred from
  where lines lie. The rest are counted, not silently lost.
- Steps are matched by name within a drawing or slide: two boxes with
  the same text are one step in the rows.
- Branch labels (はい/いいえ) and swimlanes are not read as such: tying a
  label to a connector, or a step to a lane, needs coordinates. Their
  text is still read as shape paragraphs.
- Reading a worksheet's shape text changes the text of every workbook
  that has text shapes, flows or not, and the version bump re-reads them.
- A diagram drawn with lines that only lie near the shapes yields no rows,
  only the count. An image of a diagram is ADR 0062's territory (OCR).
- The sample is one ministry's template. A deck or a workbook drawn
  another way may glue more or fewer of its lines.

## 4. Rollout

1. XLSX shape text (item 1), both languages; XLSX parser version 1.1.0
   in Python and 1.2.0 in TypeScript.
2. The shared flow reader and its use in the XLSX and PPTX connectors,
   both languages, with the shared fixture.
3. Docs (the connectors page, both SDK READMEs) and CHANGELOG; this ADR
   to Accepted.
