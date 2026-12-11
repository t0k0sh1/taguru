# 0063. A table cell is one fact, written as the table writes it

- **Status**: Accepted
- **Date**: 2026-12-08
- **Issue**: #1147
- **Related**: ADR 0013 (the occurrence check), ADR 0059 (the `| a | b |`
  row shape), ADR 0060 §2.6 (the header repeated on each piece of a table)
- **Supersedes**: ADR 0060 §2.7 ("no prompt rule is added for now") /
  **Superseded by**: ADR 0066 (§2.1's placement only — the rule is
  prompted only for a segment that holds a table — and §2.4's
  `PROMPT_VERSION`)

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

A support matrix written with `○`/`×`/`△` lost most of its cells in
extraction (#1114). Models rewrote the symbols as `yes`/`no`, which the
occurrence check removes, or kept the value but dropped the column the cell
sits under. ADR 0060 §2.7 measured one prompt rule on that matrix with two
models, saw it help one and hurt the other, and added no rule.

#1147 measured again, more widely:

- **Documents.** Three symbol tables: the support matrix (`○`/`×`/`△`,
  legend above it), a plan table (`✓`/`—`, legend below it) and a rating
  table (`◎`/`○`/`△`/`×`, legend in a sentence). Two ordinary tables guard
  against regressions: a product lineup (seven columns of values) and a
  two-column specification sheet.
- **Models.** Wording was tuned on `qwen3:30b-a3b-instruct-2507` and
  `qwen3-coder:30b`. `inkling-2-mini` and `qwen3-coder-next` were held out
  and run only on the final candidates.
- **Scoring.** A cell counts when one surviving association (after the
  occurrence check) names its row and its column and reads as its value:
  the symbol, or the legend's word for it. A negative weight on a symbol
  that already means no is a double negation and counts as wrong.
- **Setting.** Temperature is 0, so a setting gives the same answer on
  every run. Each document was run alone, and the five were also run
  together in one `taguru extract` run, the usual way.

The measurement also explained why #1114's numbers looked model-dependent.
One run accumulates its labels across documents and offers them to the
next one, and labels are not occurrence-checked. A label coined on an
earlier document (`利用可`) was reused on the matrix, so each model's score
depended on what it had read before.

Cells right out of 15 / 12 / 9 (support, plan, rating), each document run
alone:

| Prompt | qwen3-instruct | qwen3-coder | inkling (held out) | coder-next (held out) |
|---|---|---|---|---|
| no rule (PROMPT_VERSION 9) | 9 / 0 / 1 | 13 / 8 / 1 | 15 / 12 / 9 | 0 / 0 / 9 |
| a rule alone | 6–9 / 0 / 1 | 11–13 / 8 / 0 | — | — |
| a worked example alone | 15 / 12 / 5 | 15 / 8 / 9 | — | — |
| **the rule and the example** | **15 / 12 / 9** | **15 / 12 / 9** | **15 / 12 / 9** | **15 / 12 / 9** |

Run together, without the rule the support matrix scored 0 and 1 on the
two tuning models and 0 on `qwen3-coder-next`. With the rule and example
every model scored every cell. The example alone cut the lineup table to
two associations on `qwen3-coder` and left a double negation on the
rating table. The rule and example kept the lineup table (30 to 37
associations on every model).

## 2. Decision

**The extraction prompt's discipline gains one rule for tables, with a
worked example, in all three producers.**

1. The rule: every cell of a row is one fact. The row's name is the
   subject, the column's header is the label, and the cell as the table
   writes it is the object. A symbol stays the symbol, or its legend's
   word, with weight 1.0, even one that means no.
2. The example is one row of a made-up table: the legend
   `● fitted, ◇ not fitted`, the header `| Part | Mass | Mk1 | Mk2 |` and
   the row `| Quill | 12 kg | ● | ◇ |`, with its three associations. It
   shows a plain value and a "no" symbol side by side. Its names occur in
   no measured document, and none appeared in any answer.
3. A "no" is carried by the object, never also by the weight. The rule
   and example say so; a negative weight stays the way to state a
   negation the text writes in words.
4. `PROMPT_VERSION` goes from 9 to 10 in all three producers.
5. The occurrence check is unchanged: a symbol found verbatim in the
   segment passes (ADR 0013).
6. A one-character label is removed mechanically as too generic (#759),
   unless it is one of the segment's own table headers: a cell of a line
   that opens a block (`[N] `) and is a row closed by `|` at both ends, or
   a header followed by its delimiter line. The rule asks for the column's
   header as the label, and a header such as `幅` names a relation the
   segment itself states. A one-character label found anywhere else,
   including a table's data cells, is still removed. All three producers
   apply this, pinned by one shared fixture
   (`tests/fixtures/model_output/removed/association_single_character_table_header.json`).

## 3. Consequences

- A symbol table's cells survive extraction on every measured model, and
  each names the column it belongs to.
- Labels on tables are the document's own column headers, so a table's
  labels stay in the document's language.
- **A label vocabulary from outside the run still conflicts.** With
  `--vocabulary` pointing at labels from unrelated documents,
  `qwen3-coder` and `qwen3-coder-next` put a vocabulary-shaped label
  (`対応`) on the support matrix and dropped its column: 0 of 15.
  `qwen3:30b-a3b-instruct-2507` and `inkling-2-mini` were unaffected. One
  more clause in the vocabulary block ("a table cell still takes its
  column's header as label") did not change that, and cost one model the
  lineup table, so it was not added.
- A key/value block read as a table can be written more coarsely. On the
  specification sheet, `qwen3-coder-next` without the rule split
  `4GB DDR4(最大16GB)` into two facts and wrote the closing note as
  relations (`is upper model of`). With the rule it kept each cell whole
  and filed the note under the label `備考`. Its labels without the rule
  were English, against the discipline's "keep the segment's language".
- `taguru extract` extracts every segment again: the prompt revision
  invalidates cached answers. An SDK connector sync does not: its
  connector checkpoint matches on the object's bytes, parser and parser
  options, so an unchanged object keeps its earlier extraction.
- A one-character column header now survives as a label and joins the
  run's label vocabulary, which later chunks are offered.

## 4. Rollout

One pull request, in all three producers (`taguru extract` and both
LangChain SDKs):

- the rule and example in the system prompt, and `PROMPT_VERSION` 10;
- the header exception to the one-character label check, with a header
  reader beside each producer's table code;
- the tests that pin the version, the wording and the shared fixture.
