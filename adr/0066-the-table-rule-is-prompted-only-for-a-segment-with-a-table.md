# 0066. The table rule is prompted only for a segment that holds a table

- **Status**: Accepted
- **Date**: 2026-12-11
- **Issue**: #1190
- **Related**: ADR 0060 (Markdown tables), ADR 0013 (the occurrence check),
  ADR 0014 and ADR 0031 §3.6 (one system prompt per segment), issue #1147
- **Supersedes**: ADR 0063 §2.1's placement of the table rule (the rule
  itself, its example and §2.3–§2.6 stand) and §2.4's `PROMPT_VERSION` /
  **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

ADR 0063 added a table rule to the extraction discipline: every cell of a
row is one fact, and a symbol stays the symbol with weight 1.0, even one
that means no. A one-row example shows a plain value and a "no" symbol
side by side. The rule went into every segment's system prompt, and its
measurements were all on segments that hold a table.

A release check on segments with no table found a cost. The LangChain
`local_rag` example ingests the methods section of a short paper: three
sentences of prose, no table. Through the Python ingester, with
`qwen3:30b-a3b-instruct-2507-q4_K_M` at temperature 0:

- With the rule in the prompt, the model answered seven associations whose
  objects were all `yes` (`Strain A` —used to produce koji→ `yes`, and so
  on). `yes` does not occur in the segment, so the occurrence check
  (ADR 0013) removed all seven. The section kept **0 facts**, on three
  runs out of three.
- The same call with only the rule taken out of the prompt answered six
  associations whose objects were the segment's own words, and kept all
  six.
- Before #1147 the section kept 1 to 7 facts.

The TypeScript producer's prompt with the same section, sent through the
TypeScript LangChain Ollama client, gave the same result: seven `yes`
objects with the rule, and the segment's own words without it. The pull
toward yes/no objects was observed on one model and one section, so how
far it reaches is not known. The rule, on the other hand, does nothing
for a segment with no table.

## 2. Decision

**The system prompt states the table rule only for a segment that holds a
table, in all three producers.**

1. A segment holds a table when its text has a Markdown table (a header
   line directly followed by its delimiter line, outside a code fence,
   as ADR 0060 §2.2 finds one) or a line that starts and ends with `|`
   (the rows the SDK connectors write, with no delimiter line). The test
   is liberal on purpose: a false positive gives the prompt ADR 0063
   measured, while a false negative would drop the rule from a table.
2. The test reads the whole segment, the same text the candidate names
   come from, so every chunk of a segment keeps one system prompt
   (ADR 0014, ADR 0031 §3.6). A segment with one table states the rule to
   all its chunks.
3. With a table, the prompt is byte for byte ADR 0063's. Without one, it
   is that text minus the rule's bullet.
4. `PROMPT_VERSION` goes from 10 to 11 in all three producers.
5. The test is implemented beside each producer's table code
   (`tables.rs`, `_markdown_tables.py`, `markdown-tables.ts`) and pinned
   by one shared fixture, `tests/fixtures/markdown_tables/has_table.json`.

## 3. Consequences

- The prose section above keeps 6 facts through the Python ingester (0
  before).
- A segment with a table reads the same prompt as under ADR 0063, so ADR
  0063's measurements still describe it. The specification sheet with a
  13-line table kept 14 associations, as before.
- A segment without a table reads the prompt it read before #1147. The
  statute text in the release check (no table) kept 18 associations,
  against 17 with the rule.
- Prose chunks of a segment that also holds a table still read the rule.
  Avoiding that would take one prompt per chunk, which the one prompt per
  segment (ADR 0014, ADR 0031 §3.6) rules out.
- `taguru extract` re-extracts every segment on its next run, as for any
  prompt revision. An SDK connector sync keeps an unchanged object's
  earlier extraction (its checkpoint matches on bytes, parser and parser
  options).

## 4. Rollout

One pull request, in all three producers:

- the table test, the rule moved behind it, and `PROMPT_VERSION` 11;
- the shared fixture, and tests that pin the prompt with and without a
  table, at the unit and the ingest level.
