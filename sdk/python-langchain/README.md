# langchain-taguru (Python)

Official LangChain integration for the [Taguru](https://github.com/t0k0sh1/taguru)
long-term semantic memory server. The TypeScript twin (`langchain-taguru` on
npm) exposes the identical surface.

```sh
pip install langchain-taguru
```

```python
from langchain_openai import ChatOpenAI
from taguru import Taguru
from taguru_langchain import TaguruIngester, TaguruRetriever

# Write: an LLM decomposes documents into the association graph
# (the LangChain twin of `taguru extract`; per-source replace, idempotent).
ingester = TaguruIngester(
    context="sake",
    llm=ChatOpenAI(model="gpt-4.1", temperature=0),
    create_context=True,
    context_description="青嶺酒造という架空の酒蔵の知識",
)
ingester.ingest_documents(docs)          # docs[*].metadata["source"] required

# Read: graph lane (resolve → activate → citations) + text lane
# (search_passages), merged by Reciprocal Rank Fusion.
# The retriever takes the context's id (names are not unique); look it up once.
client = Taguru()
matches = [row.id for row in client.contexts.iter() if row.name == "sake"]
if len(matches) != 1:
    raise RuntimeError(f"expected exactly one context named 'sake', found {len(matches)}")
(context_id,) = matches
retriever = TaguruRetriever(context_id=context_id, client=client, k=8)
documents = retriever.invoke("青嶺酒造")
```

Readers' notes on a passage (`annotate_passage`) ride in each document's
metadata, never in `page_content`, which stays the verbatim paragraph:
`metadata["annotations"]` lists the notes on the paragraph and on its whole
source (`id`, `body`, `paragraph`, `author`, `stale`, `created_at`; newest
first, at most 10) and `metadata["annotations_omitted"]` counts the rest.
LangChain's stock chains pass only `page_content` to the model, so render
the notes yourself (a `document_prompt`, say) if the model should see them.

Runnable use-case examples (RAG QA with citations, governed ingestion,
conversational long-term memory — each mirrored in TypeScript) live in
[examples/langchain](https://github.com/t0k0sh1/taguru/tree/main/examples/langchain);
they work offline, no API key needed.

`TaguruIngester` takes an optional `on_event` callback for live progress —
document/chunk/attempt/import/embedding-refresh events, including *why* a
corrective attempt fired. Useful with slow local models, where a single
`ingest_text()` call can otherwise look like one long silent block:

```python
ingester = TaguruIngester(..., on_event=lambda event: print(event.kind))
```

## Checkpoint/resume for spot and preemptible instances

Pass `checkpoint_store` to survive an interruption mid-document (a killed
process, a reclaimed spot instance) without losing every chunk already
extracted for it:

```python
from taguru_langchain import FilesystemCheckpointStore

ingester = TaguruIngester(
    ...,
    checkpoint_store=FilesystemCheckpointStore(".taguru-checkpoints"),
)
```

Each chunk's accepted output is durably persisted (keyed by the chunk's own
content hash) before the next chunk starts; rerunning the same
`ingest_text()`/`ingest_documents()` call after an interruption resumes
without re-calling the model for chunks already completed. Changing the
document's content, the model, or any output-shaping setting (`fact_budget`,
`structured_output`, `questions`, ...) invalidates the whole cache rather
than risking a silent reuse of an incompatible output. The checkpoint is
cleared once the source file actually lands in `/import`, and kept if
the document ultimately fails — so a `dry_run=True` call, which never
imports, still records checkpoints but never deletes them. Pass
`should_stop` (a zero-argument callable, or a `threading.Event`) to stop
cooperatively between chunks; `IngestOutcome.interrupted` reports whether
that happened.

`checkpoint_store` accepts anything implementing the three-method
`CheckpointStore` protocol (`load`/`save`/`delete`, keyed by source id), so
object storage or a database work as a drop-in replacement for
`FilesystemCheckpointStore` on an ephemeral instance with no durable local
disk:

```python
class S3CheckpointStore:
    def load(self, source: str) -> bytes | None: ...
    def save(self, source: str, data: bytes) -> None: ...  # must be atomic
    def delete(self, source: str) -> None: ...
```

To force a full re-extraction ignoring whatever is cached, delete that
source's checkpoint yourself — `store.delete(source)`, or
`FilesystemCheckpointStore.path_for(source).unlink()`.

For composing this with a bounded, resumable runner (time/item windows,
signal handling, torn-import repair), see
[long-running ingestion](https://t0k0sh1.github.io/taguru/long-running.html).

## Standard ingest connectors (ADR 0007)

`taguru_langchain.ingest_connectors` normalizes a source document — plain
text plus paragraph-indexed section headings and typed citation locators
(page/slide/sheet/table) — into the one shape `TaguruIngester` consumes,
instead of a bare `page_content` string. The reference connector reads
`.md`/`.txt`, extracting ATX headings as sections:

```python
from taguru_langchain.ingest_connectors import TextFileConnector, ingest_connector_document

document = TextFileConnector().read("docs/manual.md")
if document.diagnostics:
    ...  # encrypted, corrupt, unsupported format, OCR required, ... — never a silently empty passage
outcome = ingest_connector_document(ingester, document)
```

`ConnectorDocument.sections`/`.locators` round-trip losslessly through
`/import` into `Citation.section`/`.locator` on every
`recall`/`explore`/`activate`/`cite_passage` response, and onto a
passage-search hit whose paragraph has them (`PassageHit.section` /
`.locator` are `None` when it does not). `TaguruRetriever` puts them in
every document's metadata, on the text and graph lanes alike:
`metadata["section"]` is the section label or `None`, and
`metadata["locator"]` is `{"kind": ..., "value": ...}` or `None`. A connector's own
fetch/parse work is independently resumable via `ConnectorCheckpoint`,
layered over the same `CheckpointStore` `checkpoint_store=` already uses
above — a distinct `namespace=` keeps the two from colliding when they
share one `FilesystemCheckpointStore` directory:

```python
from taguru_langchain.ingest_connectors import ConnectorCheckpoint

checkpoint = ConnectorCheckpoint(
    FilesystemCheckpointStore(".taguru-checkpoints"), namespace="connector"
)
cached = checkpoint.load(source, fresh_fingerprint)  # None on any mismatch — never a false hit
if cached is None:
    document = TextFileConnector().read(path)
    checkpoint.save(document)
```

`PdfConnector` (issue #348) reads `.pdf` files the same way — `pip install
"langchain-taguru[pdf]"` for its `pypdf` dependency, kept out of the
default install per ADR 0007 §3/§4 so a caller ingesting nothing but
`.md`/`.txt` never pays for a PDF parser. One `{"kind": "page", "value":
...}` locator is emitted per paragraph, derived from the PDF's own page
boundaries; its outline (bookmarks), if any, becomes `sections` and the
document `title`. The connector runs no OCR itself: a page whose extracted text
has fewer than `min_chars_per_page` (default 16) non-whitespace characters
is named in an `ocr_required` diagnostic instead of silently passed
through as low-quality text — raise the threshold for a corpus of
mostly-image PDFs, or configure `ocr_adapter=` (issue #352, see below) to
recover exactly the pages it names. Encrypted and corrupt PDFs are
reported the same structured way
(`encrypted`/`corrupt`), never a raised exception:

```python
from taguru_langchain.ingest_connectors import PdfConnector

document = PdfConnector().read("docs/manual.pdf")
if document.diagnostics:
    ...  # encrypted, corrupt, ocr_required, ... — never a silently empty passage
outcome = ingest_connector_document(ingester, document)
```

`HtmlConnector` (issue #349) reads both a local `.html`/`.htm`/`.xhtml` file
and an `http(s)://` URL — no extra to install, parsing is stdlib
`html.parser` only. Boilerplate (script/style/nav/aside, and a page's own
header/footer when nothing scopes the content to a `<main>`/`<article>`) is
stripped before `text` is built; the heading hierarchy survives as a
breadcrumb `section` per paragraph (`"Guide > Installation"`, since
`sections` is flat); and each heading's own `id` (or its nearest
`id`-bearing ancestor's) becomes a `{"kind": "fragment", "value": ...}`
locator on every paragraph up to the next heading — combined with
`metadata.canonical_url`, a citation can point at a real in-page deep link.
A URL fetch's source id is the *final*, fragment-stripped, canonicalized
URL (ADR 0007 §6.1) — `<link rel="canonical">`, when present, only ever
populates `metadata.canonical_url`, never the source id itself. A page with
no extractable text after boilerplate removal (image-only, an unrendered
JS-shell SPA) is `ocr_required` with empty `text`, and a 4xx/5xx response,
a non-HTML `Content-Type`, or a raw body over `max_file_bytes` are each
their own diagnostic — never a raised exception. By default, a URL fetch
also refuses any destination (including one reached only via a redirect)
that resolves to a private, loopback, link-local, or multicast address —
`HtmlConnector` still assumes the caller controls or trusts the URL itself,
but this stops an otherwise-trusted URL from being turned into a probe of
`localhost` or a cloud metadata endpoint by a redirect the origin server
controls. Pass `allow_private_networks=True` to fetch one intentionally
(a local test server, an internal document server on a private network):

```python
from taguru_langchain.ingest_connectors import HtmlConnector

document = HtmlConnector().read("https://example.com/guide")
if document.diagnostics:
    ...  # unreadable, unsupported_format, ocr_required, ... — never a silently empty passage
outcome = ingest_connector_document(ingester, document)
```

`DocxConnector` (issue #350) reads `.docx` files — `pip install
"langchain-taguru[docx]"` for its `python-docx` dependency, kept out of the
default install per ADR 0007 §3/§4 for the same reason `PdfConnector`'s
`pypdf` is. The document body is walked in real document order (paragraphs
and tables interleaved, never `document.paragraphs`/`.tables` separately);
a heading's breadcrumb becomes a `section`, the same `"Guide >
Installation"` convention `HtmlConnector` uses. A table — top-level or
nested inside another table's cell — becomes exactly one paragraph (rows
joined with `\n`, each row written `| a | b |`) carrying a `{"kind": "table", "value":
...}` locator (`"3"`, or `"3.1"` for a table nested inside table 3's own
cell); an ordinary body paragraph never carries a locator, which is what
makes "this paragraph has a locator" mean "this paragraph is a table" when
reading this connector's `locators`. No OCR engine ships: a document left
with no extractable text (an image-only `.docx`) is `ocr_required` with
empty `text`. A password-protected `.docx` is recognized by its container's
own signature and reported `encrypted` before ever being opened as a zip; a
merely corrupt/truncated package is `corrupt`. The text is the final
document's: a tracked insertion, a content control, a simple field's
result, a smart tag, custom XML and a bidirectional run are read where they
stand, a tracked deletion and a table row marked deleted are not, a tracked
move is read where it went, and of an `mc:AlternateContent` the first
choice, or the fallback when there is none. Footnote/endnote/comment
text and text-box content are each unreachable through this connector's own
paragraph walk — named in a single `partial_extraction` diagnostic rather
than silently short-changed, as is run text the walk does not reach (a ruby
annotation and its base text, named `unrecognized markup`). Only `.docx` is read; `.doc` (legacy binary)
and `.docm` (macro-enabled) are both `unsupported_format`:

```python
from taguru_langchain.ingest_connectors import DocxConnector

document = DocxConnector().read("docs/manual.docx")
if document.diagnostics:
    ...  # encrypted, corrupt, ocr_required, partial_extraction, ... — never a silently empty passage
outcome = ingest_connector_document(ingester, document)
```

`PptxConnector` (issue #352) reads `.pptx` files — `pip install
"langchain-taguru[pptx]"` for its `python-pptx` dependency, kept out of the
default install per ADR 0007 §3/§4 for the same reason `DocxConnector`'s
`python-docx` is. A slide's shapes are walked in document order, recursing
into a group shape's own nested shapes, and of an `mc:AlternateContent`
among them the shapes of its first choice are read, or of its fallback when
there is none; every non-empty text-frame
paragraph and every table (rows joined with `\n`, each row written `| a | b |`, one
paragraph per table) carries a `{"kind": "slide", "value": ...}` locator —
unlike `DocxConnector` (whose one-locator-per-paragraph budget goes to
tables, since a DOCX has no page-like structure of its own to spend it on
instead), a slide already has a number to spend that budget naming, so
here it goes to distinguishing a slide's body from its speaker notes
instead: a slide's notes are read as their own paragraph(s), each carrying
`{"kind": "speaker_notes", "value": ...}`. A slide's title is read like any
other paragraph (same `slide` locator as its neighbors) and additionally
becomes the paragraph-anchored `section`. No OCR engine, no rasterizer: a
presentation left with no extractable text (an image-only deck) is
`ocr_required` with empty `text`. A chart becomes one paragraph on the
slide's `slide` locator (ADR 0059): its title, its axis titles, then table
rows (`| | 売上 | 利益 |`) of series names, categories and the chart's cached
values. Number formats are not applied, so a date category reads as its
serial number and a `0%` value as `0.25`. `extract_charts=False` turns this
off; `max_chart_rows` (default 1000) caps one chart's rows. A chart that
cannot be read, holds no data, is cut, or is left out to keep the deck under
the passage cap is named in `partial_extraction`. A flow diagram drawn with
shapes and arrows becomes one paragraph per slide, after the slide's body
and before its notes (ADR 0064): a `| Step | Next step |` table with one row
per connector glued to a shape at both ends and carrying an arrowhead (a
second arrow between the same two steps the same way adds none), each
end named by the glued shape's text, or, for a textless frame or icon, by
the one shape with text in the group around it. Steps are matched by
name, so two shapes with the same text are one step, and no position is
read, so a line only drawn near a shape is not a row. The lines that are not rows are counted in
`partial_extraction` (`12 of 30 line(s) on slide 3 not read as flow
steps`), except on a slide where no connector is glued at all. Like a
chart, the paragraph is left out first over the passage cap;
`extract_flows=False` turns it off. A SmartArt diagram and an
embedded/linked OLE object are each unreachable through this connector's
own shape walk — named in a single `partial_extraction` diagnostic rather
than silently short-changed. Only `.pptx` is read; `.ppt` (legacy binary)
and `.pptm` (macro-enabled) are both `unsupported_format`:

```python
from taguru_langchain.ingest_connectors import PptxConnector

document = PptxConnector().read("docs/deck.pptx")
if document.diagnostics:
    ...  # encrypted, corrupt, ocr_required, partial_extraction, ... — never a silently empty passage
outcome = ingest_connector_document(ingester, document)
```

`XlsxConnector` (issue #1115, ADR 0061) reads `.xlsx` and `.xlsm` workbooks
with the standard library alone (no extra to install), straight from their
XML, so it and the TypeScript twin produce the same text. Each visible
worksheet is cut into blocks at blank rows; each block becomes one
paragraph of `| a | b |` rows carrying a `{"kind": "sheet", "value":
"売上!A1:F30"}` locator, and a sheet's first paragraph starts a `section`
named after it. Values are copied as the file stores them, except that a
date- or time-formatted number is written in ISO form (`2025-01-01`,
`09:30:00`, `2025-01-01 09:30:00`); no other number format is applied.
After the blocks, each shape's text (text boxes, flowchart boxes, inside
groups too) becomes one paragraph, and each chart, on a worksheet or a
chartsheet, one paragraph in the PPTX chart format above, in the drawing's
order; their `sheet` locator names the cells they are drawn over
(`売上!C1:I16`), or the sheet alone (`売上`) for a chart on a chartsheet or
one with no cell anchor. Each drawing's connectors become one flow
paragraph in the PPTX flow format above, after its shapes and charts, on
the sheet alone (`業務`). `extract_charts`, `max_chart_rows` and
`extract_flows` work as they do for a deck. Hidden sheets, hidden rows and
columns that hold values, hidden shapes, formulas with no cached result,
lines not read as flow steps, and charts that cannot be read are named in
`partial_extraction`.
`.xls` and `.csv` are `unsupported_format`:

```python
from taguru_langchain.ingest_connectors import XlsxConnector

document = XlsxConnector().read("docs/sales.xlsx")
outcome = ingest_connector_document(ingester, document)
```

No connector runs an OCR engine itself (ADR 0007 §10).
`OcrAdapter` (issue #352) is the external boundary a connector calls out to
when one is configured — given the raw document bytes and the locators
naming which pages are unusable, an adapter returns whatever text it
could recover for them, each tagged with the locator it was asked about.
`PdfConnector` (`ocr_adapter=`) offers it exactly the pages its own
`min_chars_per_page` threshold found unusable and the pages whose text
could not be extracted, never the whole document, and cites a recovered page by `{"kind": "ocr_page", ...}` rather than
`page` (ADR 0062). `ImageConnector` reads `.png`/`.jpg`/`.jpeg` files only
through an adapter, citing their text by `ocr_image`; it is not in the
default connector list, so add it to the list you pass.

`TesseractOcrAdapter` is the reference adapter, used only when passed:
`pip install "langchain-taguru[ocr,pdf]"` (`pytesseract`, `pypdfium2`,
`Pillow`, and `pypdf` for `PdfConnector` itself), plus the `tesseract` program and its language data from the
operating system (`apt install tesseract-ocr tesseract-ocr-jpn`, or `brew
install tesseract tesseract-lang`):

```python
from taguru_langchain.ingest_connectors import ImageConnector, PdfConnector, TesseractOcrAdapter

ocr = TesseractOcrAdapter()  # languages="jpn+eng", dpi=300
scan = PdfConnector(ocr_adapter=ocr).read("scans/invoice.pdf")
photo = ImageConnector(ocr_adapter=ocr).read("scans/receipt.jpg")
```

`max_pixels` (default 40 million) per image or rendered page and
`max_pages` (default 100) per document are checked before anything is
rendered or decoded, and the pages past `max_pages` are not read at all;
`page_timeout` (default 60 seconds) ends the `tesseract` run on one page
that takes too long, and does not cover rendering or decoding, so it is no
limit on a whole document. A page past a bound, or one the engine fails
on, is named in a `partial_extraction` diagnostic and the other pages are
still read; when no page yields text, the document is `ocr_required` and
those reasons join its message. A missing package, program or language
fails the adapter's call, which the connector names in its `ocr_required`
message — except for a PDF whose every page failed text extraction rather
than being empty, which is `corrupt` without the adapter's reasons. A
space between two Han, kana or CJK-punctuation characters (full-width
forms included; not Hangul) is removed; tables are not rebuilt. The TypeScript
twin runs tesseract.js, so the two SDKs can read the same scan slightly
differently.

An adapter's own failure — an exception, or simply recovering nothing for
a page — leaves that page exactly `ocr_required`, as if no adapter had
been configured at all. Any other engine plugs in the same way:

```python
from taguru_langchain.ingest_connectors import OcrRecoveredText, OcrRequest, OcrResult

class MyOcrAdapter:
    name = "my-ocr-engine"
    version = "1.0"

    def recognize(self, request: OcrRequest) -> OcrResult:
        texts = tuple(
            OcrRecoveredText(locator=locator, text=my_engine.recognize(request.content, locator))
            for locator in request.locators
        )
        return OcrResult(texts=texts)

document = PdfConnector(ocr_adapter=MyOcrAdapter()).read("docs/scanned.pdf")
```

`S3Connector`/`sync_object_storage` (issue #351) list an S3 bucket/prefix
and dispatch each object to whichever installed connector above its
extension (or, failing that, its content-type) names — `pip install
"langchain-taguru[s3]"` for its `boto3` dependency, the same opt-in extra
`PdfConnector`/`DocxConnector` already use. Credentials always come from
`boto3`'s own standard chain (environment, shared config/credentials file,
an EC2/ECS/Lambda role, ...); there is no parameter anywhere in this path
that accepts an access key or secret directly:

```python
from taguru_langchain import FilesystemCheckpointStore
from taguru_langchain.ingest_connectors import open_object_store, sync_object_storage

store, prefix = open_object_store("s3://my-bucket/reports/")
report = sync_object_storage(
    store,
    prefix,
    ingester=ingester,
    checkpoints=FilesystemCheckpointStore(".taguru-checkpoints"),
)
print(report.discovered, report.imported, report.failed, report.deleted_detected)
```

Re-running the same call is cheap twice over: an object whose bucket-listing
metadata (version id / content hash / size+last-modified, with a bare
`ETag` only as the last resort — some S3-compatible stores compute it in a
way that isn't a reliable content hash) is unchanged from last time is
never even fetched; one whose bytes are unchanged despite a metadata bump
(a tag edit, a copy-in-place) is fetched but never re-ingested. Both
checkpoints live in the same `checkpoints` store passed above — no second
store to configure.

Deleted objects are never retracted by default — `report.deleted_detected`
names them, but nothing changes in `taguru` until you opt in explicitly:
`sync_object_storage(..., deletion_policy="retract")` withdraws exactly the
objects this connector's own prior listing no longer sees; `"mirror"` goes
further and reconciles against the context's actual source list too, so it
self-heals even the first time it runs, with no prior listing to diff
against. `dry_run=True` reports what a real pass would discover/fetch/skip
— including an honest `unchanged` verdict, since S3's own listing already
carries every fingerprint field needed — without ever touching the network,
`taguru`, or the checkpoint/inventory store.

One document that cannot be ingested costs only itself: it counts one
`failed` event carrying the error's message, it is not recorded as done
(the next run tries it again), it is never taken for a deleted object, and
the run — or a `watch_directory` watch — goes on. That covers an object
whose read fails, a document the model would not extract and an import the
server rejects or times out on (400, 408, 409, 413, 415, 422).
`AuthenticationError`, `PermissionDeniedError`, `NotFoundError` (the
context is missing), `IncompatibleServerError`, `StorageFullError` and
`UnexpectedStatusError` still raise at the first document. Any other error
from the ingest (a rate limit, a 5xx, a transport failure, an exception
from the model provider) fails its document too, but the fifth in a row —
counting only documents that reached the ingest, with none imported in
between — is raised instead, so a server or provider that is down ends the
run rather than failing every document left. A document whose import was
applied before a later step raised (the embedding refresh, for example) is
`imported`, not `failed`: it is recorded as done and its `imported` event
carries a diagnostic naming the failure. `sync_references` follows the
same rule.

An S3-compatible endpoint (MinIO, Cloudflare R2, ...) works the same way —
pass `endpoint_url`/`region_name`/`profile_name` to `open_object_store`, or
build `S3ObjectStore` directly. This package's own tests use a `file://`
bucket (`FileObjectStore`, stdlib-only — no `boto3` needed at all) in place
of a live bucket; point at a real MinIO container the same way for an
end-to-end check outside CI:

```sh
docker run -d -p 9000:9000 -e MINIO_ROOT_USER=test -e MINIO_ROOT_PASSWORD=testtest quay.io/minio/minio server /data
export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=testtest AWS_DEFAULT_REGION=us-east-1
python -c "
import boto3
c = boto3.client('s3', endpoint_url='http://localhost:9000')
c.create_bucket(Bucket='reports')
c.put_object(Bucket='reports', Key='q1.pdf', Body=open('q1.pdf', 'rb').read())
"
python -c "
from taguru_langchain.ingest_connectors import open_object_store, sync_object_storage
store, prefix = open_object_store('s3://reports/', endpoint_url='http://localhost:9000')
# ... sync_object_storage(store, prefix, ingester=..., checkpoints=...)
"
```

### Observability (ADR 0007 §11)

`sync_object_storage` and `sync_references` (issue #353's cross-connector
driver for every local-file/`http(s)://` reference — `.md`/`.txt`/PDF/
HTML/DOCX/PPTX/XLSX, the non-S3 twin of `sync_object_storage` above) both
return the same `RunReport`: `discovered`/`unchanged`/`parsed`/
`extracted`/`imported`/`skipped`/`failed` counts (each source tallied
once, under its LAST phase only — never separately under every phase it
passed through), plus `duration_ms` and `interrupted`. `report.events` is
the full per-source phase history when you need it (`SourceEvent`:
`source`, `phase`, `elapsed_ms`, `bytes`, `parser`, `diagnostic`); pass
`events_out=` a path (or an already-open text stream) to also stream it as
JSONL — one line per phase transition, written the moment it happens — as
the run happens. "Append-only" describes the sidecar within ONE run: a
path is opened fresh (truncating any prior content) every call, so it
records exactly that run's own events, never a log accumulated across
multiple calls; pass an already-open stream instead if you want to
control that yourself (e.g. to append across runs). Written even under
`dry_run=True`, since the sidecar is a dry run's whole product and the
path is one you named explicitly:

```python
from taguru_langchain.ingest_connectors import sync_references

report = sync_references(
    ["docs/manual.md", "docs/manual.pdf", "https://example.com/notes.html"],
    ingester=ingester,
    checkpoints=FilesystemCheckpointStore(".taguru-checkpoints"),
    events_out="sync.jsonl",
)
print(report.to_dict())  # one JSON object: counts, duration_ms, an events_path reference
```

`sync_references`'s own `dry_run=True` means exactly "no fetch beyond a
local file's cheap `stat`, no write anywhere, including the checkpoint
stores" — a stricter, driver-level meaning than `TaguruIngester.
ingest_text`'s own `dry_run` (which still calls the model and only skips
`import_batches`); a local file reports `unchanged` only when its `size`,
`mtime_ns`, `parser`, `parser_version`, AND `parse_options_digest` all
still match what the last real run recorded — a changed parser or parsing
option is enough to report `parsed` even with byte-identical file
metadata — `parsed` on any of the five mismatching (never a false
`unchanged`), and a URL is always `parsed` — no `HEAD`, no network access
at all under `dry_run`. `S3SyncReport` is now a deprecated alias of
`RunReport` — `sync_object_storage`'s own
`tags_dropped`/`deleted_detected`/`retracted` counters are part of that
one shared shape, present (structurally zero) on every driver's report.

Three more constructor arguments bound how a chunk's structured-output
retry behaves, all optional and all unchanged by default: `fact_budget`
asks the model to keep a chunk's answer to at most N associations;
`max_attempts` (default 2, 1-10) raises or lowers the total attempts at
valid JSON per chunk before the document fails; and
`corrective_replay_bytes` caps how much of a malformed answer gets
replayed back on the next attempt (`0` omits it behind a placeholder;
left unset, the default, replays it in full). Worth raising
`max_attempts` or setting `fact_budget`/`corrective_replay_bytes` on slow
local models, where a large malformed answer near the output cap can
otherwise stall a chunk for minutes.

`TaguruIngester` also takes an optional `structured_output` flag (default
`False`) that asks the chat model for JSON-schema-constrained generation —
`llm.with_structured_output(MODEL_OUTPUT_JSON_SCHEMA, include_raw=True)` —
instead of parsing a free-text answer. Strictly opt-in and provider/model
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
Pass `lossy=True` to restore the old drop-and-proceed behavior instead — the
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

Not provided, deliberately: a VectorStore facade (Taguru's retrieval is
structural-first — `similarity_search` would misrepresent it), a Memory class
(deprecated upstream in favor of LangGraph state), and agent Tools (the MCP
bridge `taguru-mcp` already serves the identical tools; pair it with
`langchain-mcp-adapters`).

The behavioral contract is the server's protocol document (`GET /protocol`);
the ingestion prompt/validation mirror `taguru extract` (PROMPT_VERSION is
kept in sync with `src/extract.rs`).
