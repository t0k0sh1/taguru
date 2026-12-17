# 0068. Exports carry reader annotations, and import merges them by id

- **Status**: Accepted
- **Date**: 2026-12-17
- **Issue**: #1217
- **Related**: ADR 0057 (the export is migration input), ADR 0018
  (graph-path promotion), ADR 0009 §5.1 (naming a downgrade hazard)
- **Supersedes**: ADR 0067 §7's "not exported" (annotations stay
  unsearched) and §3's promotion copy (the copy now rides the export
  stream, and a standing id is kept rather than replaced)
- **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

ADR 0067 kept reader annotations out of the export and left that change
to its own decision. An export → import round trip therefore lost every
note, so a context restored from a backup, or moved to another instance,
came back without what its readers had learned. Promotion, which renders
the source through the export and applies it through import, needed a
separate path beside the stream to copy the notes.

## 2. Decision

**The export writes every annotation whole, and import adds only the
annotations whose id the context does not already hold.**

1. **Lines.** After a source's passage, section and locator lines, the
   export writes one `annotation` line per annotation, in write order:
   the body under `annotation`, then `id`, `paragraph` (absent for a
   whole-source note), `text_sha256`, `created_at` and `author` (absent
   when none). A source with no passage has no annotations to write.
2. **Fidelity.** Every field is kept as stored. The hash is the one taken
   when the note was written, so a note that was stale before the export
   is stale after the restore, and the restored stream is byte-for-byte
   the stream that was exported.
3. **Merge by id.** Import adds the annotations of a batch whose id no
   source of the context holds, after the batch's passage, associations
   and aliases apply and before its import marker clears. It never
   rewrites or deletes a standing annotation. A repeat import adds
   nothing, and a note deleted after the export comes back. A source
   file that brings a passage but no annotation lines leaves the
   source's notes as they are; one without a passage still removes them
   (ADR 0067 §3).
   Like ADR 0067's promotion copy, the write does not pass the storage
   quota gate again: the batch was already admitted.
4. **Validation.** A source file with an annotation line must also
   carry a passage line, in any order, as for question, section and
   locator lines. Its body is 1–4096 bytes, its id and author at most
   1024 bytes, its `text_sha256` 64 lowercase hex digits, and its id
   appears once per source file. Unknown keys are refused.
5. **Counting.** Each `POST /import` and `promote` batch row gains
   `annotations_stored`, the number of annotations added. A dry run
   leaves out ids the context or an earlier batch of the same stream
   already holds, and counts an id as gone once an earlier batch leaves
   its source with no passage. An offline `taguru import --dry-run`,
   which never opens the context, reports 0, like its other counts
   that need state.
6. **Always on, no version bump.** Every export carries annotations, and
   `FORMAT_VERSION` stays as it is. A context with no annotations
   exports the same stream as before.
7. **Promotion.** Promotion carries annotations through the same lines,
   so it merges by id like any import; the separate copy path is gone.

## 3. Consequences

- An export restores a context's notes, staleness included, and
  re-importing the same export is idempotent.
- A note edited by delete-and-recreate gets a new id, so importing an
  older export brings the old note back beside the new one.
- Promoting into a context that already holds a note with the same id
  keeps the destination's note instead of replacing it.
- **Downgrade hazard** (ADR 0009 §5.1): a binary older than this change
  refuses a stream that contains an annotation line, at that line,
  because op lines are parsed with unknown fields denied. Streams from
  contexts with no annotations stay readable.
