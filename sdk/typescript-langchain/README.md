# langchain-taguru (TypeScript/JavaScript)

Official LangChain.js integration for the [Taguru](https://github.com/t0k0sh1/taguru)
long-term semantic memory server. The Python twin (`langchain-taguru` on PyPI)
exposes the identical surface — method names differ only by casing convention;
configuration fields are snake_case in both.

```sh
npm install langchain-taguru @langchain/core
```

```typescript
import { ChatOpenAI } from "@langchain/openai";
import { Taguru } from "taguru";
import { TaguruIngester, TaguruRetriever } from "langchain-taguru";

// Write: an LLM decomposes documents into the association graph
// (the LangChain twin of `taguru extract`; per-source replace, idempotent).
const ingester = new TaguruIngester({
  context: "sake",
  llm: new ChatOpenAI({ model: "gpt-4.1", temperature: 0 }),
  create_context: true,
  context_description: "青嶺酒造という架空の酒蔵の知識",
});
await ingester.ingestDocuments(docs); // docs[*].metadata.source required

// Read: graph lane (resolve → activate → citations) + text lane
// (searchPassages), merged by Reciprocal Rank Fusion.
// The retriever takes the context's id (names are not unique); look it up once.
const client = new Taguru();
const contextIds: string[] = [];
for await (const row of client.contexts.iter()) {
  if (row.name === "sake") contextIds.push(row.id);
}
const [contextId] = contextIds;
if (contextId === undefined || contextIds.length > 1) {
  throw new Error(`expected exactly one context named "sake", found ${contextIds.length}`);
}
const retriever = new TaguruRetriever({ context_id: contextId, client, k: 8 });
const documents = await retriever.invoke("青嶺酒造");
```

Readers' notes on a passage (`annotatePassage`) ride in each document's
metadata, never in `pageContent`, which stays the verbatim paragraph:
`metadata.annotations` lists the notes on the paragraph and on its whole
source (`id`, `body`, `paragraph`, `author`, `stale`, `created_at`; newest
first, at most 10) and `metadata.annotations_omitted` counts the rest.
LangChain's stock chains pass only `pageContent` to the model, so render
the notes yourself (a `documentPrompt`, say) if the model should see them.

Runnable use-case examples (RAG QA with citations, governed ingestion,
conversational long-term memory — each mirrored in Python) live in
[examples/langchain](https://github.com/t0k0sh1/taguru/tree/main/examples/langchain);
they work offline, no API key needed.

`TaguruIngester` takes an optional `on_event` callback for live progress —
document/chunk/attempt/import/embedding-refresh events, including *why* a
corrective attempt fired. Useful with slow local models, where a single
`ingestText()` call can otherwise look like one long silent block:

```typescript
const ingester = new TaguruIngester({
  ...,
  on_event: (event) => console.log(event.kind),
});
```

## Checkpoint/resume for spot and preemptible instances

Pass `checkpoint_store` to survive an interruption mid-document (a killed
process, a reclaimed spot instance) without losing every chunk already
extracted for it:

```typescript
import { FilesystemCheckpointStore, TaguruIngester } from "langchain-taguru";

const checkpointStore = new FilesystemCheckpointStore(".taguru-checkpoints");
const ingester = new TaguruIngester({
  ...,
  checkpoint_store: checkpointStore,
});
```

Each chunk's accepted output is durably persisted (keyed by the chunk's own
content hash) before the next chunk starts; rerunning the same
`ingestText()`/`ingestDocuments()` call after an interruption resumes
without re-calling the model for chunks already completed. Changing the
document's content, the model, or any output-shaping setting (`fact_budget`,
`structured_output`, `questions`, ...) invalidates the whole cache rather
than risking a silent reuse of an incompatible output. The checkpoint is
cleared once the source file actually lands in `/import`, and kept if
the document ultimately fails — so a `dry_run: true` call, which never
imports, still records checkpoints but never deletes them. Pass
`should_stop` (a zero-argument function, or an `AbortSignal`) to stop
cooperatively between chunks; `IngestOutcome.interrupted` reports whether
that happened.

`checkpoint_store` accepts anything implementing the three-method
`CheckpointStore` interface (`load`/`save`/`delete`, keyed by source id), so
object storage or a database work as a drop-in replacement for
`FilesystemCheckpointStore` on an ephemeral instance with no durable local
disk:

```typescript
interface S3CheckpointStore extends CheckpointStore {
  load(source: string): Promise<Uint8Array | null>;
  save(source: string, data: Uint8Array): Promise<void>; // must be atomic
  delete(source: string): Promise<void>;
}
```

To force a full re-extraction ignoring whatever is cached, delete that
source's checkpoint yourself — `await checkpointStore.delete(source)`, or
remove the file at `await checkpointStore.pathFor(source)`.

For composing this with a bounded, resumable runner (time/item windows,
signal handling, torn-import repair), see
[long-running ingestion](https://t0k0sh1.github.io/taguru/long-running.html).

`TaguruIngester` also takes an optional `structured_output` flag (default
`false`) that asks the chat model for JSON-schema-constrained generation —
`llm.withStructuredOutput(MODEL_OUTPUT_JSON_SCHEMA, { includeRaw: true })`
— instead of parsing a free-text answer. Strictly opt-in and provider/model
dependent: a chat model that cannot bind tools raises out of the
constructor immediately, before any document is ingested, rather than
surfacing later as a per-attempt failure. Either way the answer still goes
through the same lenient validation walk and business-rule checks a
free-text answer gets — a schema only narrows what shape a well-behaved
provider can return.

By default, a business-rule-invalid item (a bad weight, an out-of-range
question, a schema domain/range violation, ...) never gets silently dropped
and reported as a success: it earns one targeted, path-addressed corrective
turn naming exactly which fields are wrong, and the segment fails outright
(no `/import` call) if it's still invalid afterward. Alias issues are the one
exception, described below: an alias records a spelling, never a fact, so one
still wrong after its corrective turn is removed and the segment imports.
Pass `lossy: true` to restore the old drop-and-proceed behavior instead — the
source still imports, and `IngestOutcome.invalid_dropped` counts what got
silently discarded.

Some items carry nothing a correction could save, so they are removed, as
`taguru extract` removes them (ADR 0013). Within each chunk's answer, before
any corrective turn:

- an array element that is not an object
- an association or alias with a required field missing, null or empty
- an alias whose spelling equals its canonical
- an association whose label is a single character (a bare particle such
  as `の` relates nothing)
- a redaction placeholder (`«redacted …»`) as a subject, object or alias
  spelling: a mask copied out of the text, not an entity
- a label, subject, object or alias spelling written with an ideograph
  outside JIS X 0208 that the text itself never uses (`适用法律` for text
  that says `適用法律`, ADR 0039): a second spelling of one term
- an association whose subject or object the chunk's text never states
  (ADR 0013 §4, ADR 0036): a fabrication a correction cannot un-invent.
  Spacing and letter case do not matter, and a name built from the text's
  own words still counts (`プール最大接続数` from `プールの最大接続数`). The
  source path is not part of the text. Labels and aliases are not checked

Across the segment's chunks, after the cross-chunk corrective turns:

- an alias whose canonical names nothing any chunk's associations contain
  (it could not import)
- an alias that still shadows an association name, or still conflicts with
  an earlier mapping, after its one cross-chunk corrective turn (ADR 0022)

Every removal is listed in `IngestOutcome.removed_items`, worded as `taguru
extract` reports it (`aliases[0]: alias equals its canonical`). A chunk's
`chunk_completed` event lists that chunk's own removals; the cross-chunk
ones happen after every chunk has completed, so they are in
`IngestOutcome.removed_items` only. If the same answer also has an item a
correction can fix, the whole answer still goes back for correction, and
only the removals in the answer finally accepted are listed.

`TaguruIngester` also takes the same bounded structured-output controls as
`taguru extract` and the Python SDK, all defaulting to today's unbounded,
2-attempt, full-replay behavior:

- `fact_budget` — ask the model to keep each chunk's answer to at most N
  associations, folded into the system prompt (default: unbounded).
- `max_attempts` — total attempts (1 initial + corrections) at getting the
  model to answer with the JSON object asked for, `1..=10` (default `2`;
  `1` skips the corrective turn entirely).
- `corrective_replay_bytes` — how much of the model's own prior bad
  answer is replayed back to it in the next attempt's corrective turn:
  unset replays it in full (default), `0` omits it behind a placeholder,
  any other value truncates it to that many bytes.

When the provider's `AIMessage.response_metadata` says a malformed answer
was cut off at its output-length cap (`finish_reason`/`done_reason`
`"length"`, or Anthropic's `stop_reason: "max_tokens"`), the corrective
ask switches from "try again" to "try again shorter," naming
`fact_budget` when one is set.

## Standard ingest connectors (ADR 0007)

The `ingest-connectors` modules (issue #415, the mechanical mirror of the
Python package's `taguru_langchain.ingest_connectors`) normalize a source
document — plain text plus paragraph-indexed section headings and typed
citation locators (page/slide/sheet/table) — into the one shape
`TaguruIngester` consumes, instead of a bare `pageContent` string. The
reference connector reads `.md`/`.txt`, extracting ATX headings as
sections:

```ts
import { TextFileConnector, ingestConnectorDocument } from "langchain-taguru";

const document = await new TextFileConnector().read("docs/manual.md");
if (document.diagnostics.length > 0) {
  // encrypted, corrupt, unsupported format, OCR required, ... — never a
  // silently empty passage
}
const outcome = await ingestConnectorDocument(ingester, document);
```

`ConnectorDocument.sections`/`.locators` round-trip losslessly through
`/import` into `Citation.section`/`.locator` on every
`recall`/`explore`/`activate`/`citePassage` response, and onto a
passage-search hit whose paragraph has them (a hit leaves out each key its
paragraph lacks). `TaguruRetriever` puts them in every document's metadata,
on the text and graph lanes alike: `metadata.section` is the section label
or `null`, and `metadata.locator` is `{kind, value}` or `null`. A connector's own
fetch/parse work is independently resumable via `ConnectorCheckpoint`,
layered over the same `CheckpointStore` `checkpoint_store` already uses
above — a distinct `namespace` keeps the two from colliding when they
share one `FilesystemCheckpointStore` directory.

The format connectors mirror their Python twins connector for connector,
with each parser dependency an optional npm peer kept out of the default
install per ADR 0007 §3/§4 — a caller ingesting nothing but `.md`/`.txt`
never pays for a PDF parser:

- `PdfConnector` (issue #348; `npm install pdfjs-dist`) — one
  `{"kind": "page", "value": ...}` locator per paragraph from the PDF's
  own page boundaries; the outline (bookmarks) becomes `sections` and the
  document `title`. A page whose text layer is under `minCharsPerPage`
  (default 16) non-whitespace characters is named in an `ocr_required`
  diagnostic; encrypted and corrupt PDFs are `encrypted`/`corrupt` —
  never a thrown exception.
- `HtmlConnector` (issue #349; no extra install — the tolerant HTML
  tokenizer is built in) — local `.html`/`.htm`/`.xhtml` files and
  `http(s)://` URLs. Boilerplate is stripped, the heading hierarchy
  becomes a breadcrumb `section` (`"Guide > Installation"`), and each
  heading's `id` becomes a `{"kind": "fragment", "value": ...}` locator.
  The source id is the final, fragment-stripped, canonicalized URL (ADR
  0007 §6.1). A URL fetch refuses private/loopback/link-local
  destinations (including via redirects) unless `allowPrivateNetworks`
  is set.
- `DocxConnector` (issue #350; `npm install fast-xml-parser`) —
  body walked in real document order; heading breadcrumbs become
  `sections`; each table becomes exactly one paragraph (each row written
  `| a | b |`) carrying a `{"kind": "table", "value": ...}` locator.
  The text is the final document's: a tracked insertion, a content
  control, a simple field's result, a smart tag, custom XML and a
  bidirectional run are read where they stand, a tracked deletion and a
  table row marked deleted are not, a tracked move is read where it went,
  and of an `mc:AlternateContent` the first choice, or the fallback when
  there is none. Password-protected packages
  are `encrypted`, unreachable footnote/comment/text-box content, and
  run text the walk does not reach (`unrecognized markup`), is
  one `partial_extraction` diagnostic, and `.doc`/`.docm` are
  `unsupported_format`.
- `PptxConnector` (issue #352; same package as `DocxConnector`) —
  shapes walked in document order, those of the first choice (or of the
  fallback when there is none) in place of an `mc:AlternateContent`; every body paragraph carries a
  `{"kind": "slide", "value": ...}` locator, speaker notes carry
  `{"kind": "speaker_notes", ...}`, and slide titles double as
  `sections`. A table becomes one paragraph, each row written `| a | b |`.
  A chart becomes one paragraph on its slide (ADR 0059): its title, its
  axis titles, then table rows (`| | 売上 | 利益 |`) of series names,
  categories and the chart's cached values, with number formats not
  applied. `extractCharts: false` turns this off; `maxChartRows`
  (default 1000) caps one chart's rows. A chart that cannot be read,
  holds no data, is cut, or is left out to keep the deck under the
  passage cap is named in `partial_extraction`. A flow diagram becomes
  one paragraph per slide, after its body (ADR 0064): a
  `| Step | Next step |` table with a row per connector glued to a shape
  at both ends and carrying an arrowhead (a second arrow between the same
  two steps the same way adds none), each end named by the glued
  shape's text, or, for a textless frame or icon, by the one shape with
  text in the group around it. No position is read; the lines that are
  not rows are counted in `partial_extraction`, except on a slide where
  no connector is glued at all. `extractFlows: false` turns this off.
- `XlsxConnector` (issue #1115, ADR 0061; same package as
  `DocxConnector`) — `.xlsx`/`.xlsm` read straight from their XML, the
  same text as the Python twin. Each visible worksheet is cut into blocks
  at blank rows; a block becomes one paragraph of `| a | b |` rows
  carrying a `{"kind": "sheet", "value": "売上!A1:F30"}` locator, and a
  sheet's first paragraph starts a `section` named after it. Values are
  copied as stored, except that a date- or time-formatted number is
  written in ISO form. After the blocks, each shape's text and each chart
  (worksheet or chartsheet, in the PPTX chart format) becomes one
  paragraph, in the drawing's order, its locator naming the cells it is
  drawn over, or the sheet alone for a chart on a chartsheet or one with
  no cell anchor. Each drawing's connectors become one flow paragraph in
  the PPTX flow format, on the sheet alone. `extractCharts`,
  `maxChartRows` and `extractFlows` work as for a deck. Hidden sheets,
  hidden rows and columns that hold values, hidden shapes, uncached
  formulas, lines not read as flow steps and unreadable
  charts are named in `partial_extraction`; `.xls`/`.csv` are
  `unsupported_format`.

No connector runs an OCR engine itself (ADR 0007 §10):
`OcrAdapter` is the external boundary `PdfConnector` calls out to when one
is configured (`ocrAdapter`), offered exactly the pages its own threshold
found unusable and the pages whose text could not be extracted; an adapter's failure leaves those pages `ocr_required`, as
if none had been configured. A recovered page is cited by
`{"kind": "ocr_page", ...}` rather than `page` (ADR 0062).
`ImageConnector` reads `.png`/`.jpg`/`.jpeg` files only through an
adapter, citing their text by `ocr_image`; it is not in the default
connector list, so add it to the list you pass.

`TesseractOcrAdapter` is the reference adapter, used only when passed. It
runs tesseract.js offline, reading its language data from the installed
`@tesseract.js-data/<lang>` packages, never downloading it; `jpn`'s data
loads `jpn_vert` with it, so install both. PDFs also need `pdfjs-dist` and
`@napi-rs/canvas`:

```sh
npm install tesseract.js @tesseract.js-data/jpn @tesseract.js-data/jpn_vert @tesseract.js-data/eng pdfjs-dist @napi-rs/canvas
```

```ts
import { ImageConnector, PdfConnector, TesseractOcrAdapter } from "langchain-taguru";

const ocr = new TesseractOcrAdapter(); // languages "jpn+eng", dpi 300
const scan = await new PdfConnector({ ocrAdapter: ocr }).read("scans/invoice.pdf");
const photo = await new ImageConnector({ ocrAdapter: ocr }).read("scans/receipt.jpg");
```

`maxPixels` (default 40 million) per image or rendered page and
`maxPages` (default 100) per document are checked before anything is
rendered or decoded, and the pages past `maxPages` are not read at all;
`pageTimeout` (default 60 seconds) terminates the worker when recognition
of one page takes too long, and does not cover rendering or starting the
worker, so it is no limit on a whole document. A page past a bound, or
one the engine fails on, is named in a `partial_extraction` diagnostic
and the other pages are still read; when no page yields text, the
document is `ocr_required` and those reasons join its message. A missing
package or language fails the adapter's call, which the connector names
in its `ocr_required` message — except for a PDF whose every page failed
text extraction rather than being empty, which is `corrupt` without the
adapter's reasons. A space between two Han, kana or CJK-punctuation
characters (full-width forms included; not Hangul) is removed
(tesseract.js puts one between nearly every Japanese word); tables are
not rebuilt. The Python twin runs the operating system's Tesseract, so the
two SDKs can read the same scan slightly differently (ADR 0062).

Object storage (issues #351/#414) mirrors `src/ship.rs`'s scheme set:
`openObjectStore("s3://...")`/`"gs://..."`/`"az://..."`/`"file://..."`
returns an `ObjectStore` scoped to one bucket/prefix. Each cloud store
dynamically imports its own optional peer (`@aws-sdk/client-s3`,
`@google-cloud/storage`, `@azure/storage-blob`) and reads only that
cloud's standard credential chain — no parameter anywhere in this path
accepts a key or secret directly, and no credential ever reaches a
checkpoint, source file, log line, or `metadata`. `FileObjectStore` (no
dependency at all) is the test/air-gapped backend.

`syncObjectStorage` lists a bucket/prefix and dispatches each object to
whichever connector its extension (or content-type) names. Re-running is
cheap twice over: an object whose listing metadata (version id / content
hash / size+last-modified, `ETag` only as a last resort) is unchanged is
never fetched; one whose bytes are unchanged despite a metadata bump is
fetched but never re-ingested. Deleted objects are never retracted by
default — `report.deletedDetected` names them; `deletionPolicy:
"retract"` and `"mirror"` are explicit opt-ins, and `dryRun: true`
touches nothing. One document that cannot be ingested costs only itself:
it counts one `failed` event carrying the error's message, it is not
recorded as done (the next run tries it again), it is never taken for a
deleted object, and the run — or a `watchDirectory` watch — goes on. That
covers an object whose read fails, a document the model would not extract
and an import the server rejects or times out on (400, 408, 409, 413, 415,
422). `AuthenticationError`, `PermissionDeniedError`, `NotFoundError` (the
context is missing), `IncompatibleServerError`, `StorageFullError` and
`UnexpectedStatusError` still throw at the first document. Any other error
from the ingest (a rate limit, a 5xx, a transport failure, an exception
from the model provider) fails its document too, but the fifth in a row —
counting only documents that reached the ingest, with none imported in
between — is thrown instead, so a server or provider that is down ends the
run rather than failing every document left. A document whose import was
applied before a later step threw (the embedding refresh, for example) is
`imported`, not `failed`: it is recorded as done and its `imported` event
carries a diagnostic naming the failure. `syncReferences` follows the
same rule;
it is the non-S3 twin for local-file and
`http(s)://` reference lists, and `watchDirectory` (issue #414) runs the
same sync over a local directory on an interval. Both drivers return the
same `RunReport` (ADR 0007 §11): last-phase-only counts over
`discovered`/`unchanged`/`parsed`/`extracted`/`imported`/`skipped`/
`failed`, the full per-source `SourceEvent` history, and an optional
`eventsOut` JSONL sidecar streamed as the run happens.

Not provided, deliberately: a VectorStore facade (Taguru's retrieval is
structural-first — `similaritySearch` would misrepresent it), a Memory class
(deprecated upstream in favor of LangGraph state), and agent Tools (the MCP
bridge `taguru-mcp` already serves the identical tools).

The behavioral contract is the server's protocol document (`GET /protocol`);
the ingestion prompt/validation mirror `taguru extract` (PROMPT_VERSION kept
in sync with `src/extract.rs`).
