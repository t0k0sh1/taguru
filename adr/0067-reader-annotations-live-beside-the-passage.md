# 0067. Reader annotations live beside the passage

- **Status**: Proposed
- **Date**: 2026-12-16
- **Issue**: #1208
- **Related**: ADR 0018 (graph-path promotion), ADR 0057 (the export is
  migration input), ADR 0009 §5.1 (naming a downgrade hazard)
- **Supersedes**: —
- **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

An LLM that reads passages through retrieval learns things the passage
does not say: that a paragraph is outdated, that a figure is easy to
misread, that another source contradicts it. Until now it could keep that
only by writing a new source into some context. The note was then
unconnected to the paragraph it was about, and nothing showed it to the
next reader of that paragraph.

The passage itself cannot carry the note. `store_passages` replaces a
source wholesale, and every re-import retracts the source before applying
it (`retract_source_unmarked`), so anything stored inside the passage
record is gone on the next update. The next update is exactly when the
note matters most.

## 2. Decision

**An annotation is a reader's comment on one source, or on one of its
paragraphs. It is stored in the context's passage store beside the
passage record, never inside it, and writing one changes no passage
text.**

1. **Shape.** An annotation has a server-minted id, the source, an
   optional 0-based paragraph (none means the whole source), a body of at
   most 4096 bytes, the creation time, and the API key that wrote it
   (none when auth is off). It also keeps the SHA-256 of the annotated
   text (the paragraph, or the whole passage) at writing time. Writing an
   annotation requires the source to have a passage and the paragraph to
   exist.
2. **Staleness.** A read compares that hash with the current text. When
   they differ, or the paragraph no longer exists, the annotation reads
   back `stale: true`. It is never dropped for being stale: a note on
   wording that has since changed is still knowledge.
3. **Lifetime.** An explicit `retract_source` and context deletion
   delete the source's annotations. An import's retract-then-apply keeps
   them when the batch carries a replacement passage, and deletes them
   when it leaves the source with no passage. `promote` copies them,
   keeping id, hash, time, and author, into the destination after the
   source's passage and associations apply and before the batch's
   import marker clears, so a copy that fails leaves the marker open
   like any other partly applied batch. The copy does not pass the
   destination's storage-quota gate: the batch it belongs to was
   already admitted, and a refusal after its passage landed would leave
   that batch half-applied. It writes nothing when the destination
   source has no passage. A copy with an existing id
   replaces it, so a re-promotion is idempotent.
4. **Operations.** Add, list (one source at a time), and delete by id.
   There is no edit: a correction is a delete and a new annotation.
   Deleting an id that does not exist answers `deleted: false`, as
   `retract_source` answers `passage_removed: false`.
5. **Access.** Adding and deleting need the write role, like
   `store_passages`; listing needs read. Annotations are shown to every
   later reader of the context, so writing one is a write to shared data,
   and a read-only key must not be able to put text in front of other
   readers.
6. **Storage.** The passage store's write-ahead log gains `annotate` and
   `unannotate` ops, and its `retract` op gains `keep_annotations`
   (absent means false, which is what every pre-annotation log meant).
   A snapshot that holds annotations is written as `TAGURUS7`:
   `TAGURUS6` plus a trailing annotation table. A snapshot with none is
   still written as `TAGURUS6`. Annotations count toward the resident
   footprint, and a new one passes the same storage-quota gate and log
   backstop as passage writes.
   Because they live in the passage store's own files, replication,
   shipping, hydration and context deletion cover them with no new file
   kind.
7. **Not searched, not exported.** Annotation bodies are not indexed for
   BM25 or embedded. The export does not carry them, so an export →
   import round trip loses them; changing the export, which ADR 0057
   treats as migration input, is its own decision.

## 3. Consequences

- A reader's note now outlives the passage updates it is most useful
  across, and says when the text under it has changed.
- **Downgrade hazard** (ADR 0009 §5.1): a binary older than this change
  refuses, as corruption, a passage store whose log still holds an
  `annotate` or `unannotate` op, or whose snapshot holds annotations. A
  context that never had an annotation stays readable by an older
  release; one that had annotations becomes readable again only after
  they are all deleted, the store is compacted, and the compaction's
  log truncation succeeded. A failed truncation is only logged as a
  warning, and the `annotate`/`unannotate` ops it leaves in the log
  still make an older binary refuse the store.
- The read surfaces that return paragraphs (`cite_passage`,
  `lookup_passages`, `search_passages`, `retrieve`, `assemble_evidence`)
  do not show annotations yet; that is the next step of #1208. Writing or
  deleting an annotation does not advance the passage revision. That
  revision is the log watermark, and it would also publish a concurrent
  passage write whose search index is not updated yet.
- The SDKs gain annotation methods in their own change.
