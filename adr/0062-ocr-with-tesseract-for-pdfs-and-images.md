# 0062. OCR: a Tesseract adapter for scanned PDFs and image files

- **Status**: Accepted
- **Date**: 2026-12-06
- **Issue**: #1116
- **Related**: ADR 0007 §7 (citation locators), §8 (diagnostics), §10.1 (the
  `OcrAdapter` interface), ADR 0060 (a Markdown table is its own paragraph)
- **Supersedes**: ADR 0007 §10 (partially — "no OCR engine ships": an
  optional reference adapter now does) / **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

ADR 0007 §10 ships no OCR engine. It defines an `OcrAdapter` interface
(§10.1) and wires only `PdfConnector` to it: a page whose text layer is
empty or nearly empty is offered to a configured adapter, and without one
it stays `ocr_required` and its text is not ingested. No adapter exists,
so a scanned PDF, or a document that is mostly images, cannot be ingested
unless the user writes one. Image files are not read at all.

Four questions were settled on #1116: which engine, which formats, what
happens to tables in OCR output, and whether a cited paragraph shows that
it came from OCR.

## 2. Decision

**An optional reference adapter runs Tesseract in both SDKs and is used
only when the caller passes it. A new `ImageConnector` reads PNG and JPEG
files through the same adapter. A paragraph recovered by OCR carries its
own locator kind (`ocr_page`, `ocr_image`), so a citation shows where its
text came from. OCR text is never rebuilt into tables.**

1. **The engine.** `TesseractOcrAdapter` in both SDKs (offline, and
   every piece under a permissive license: Apache-2.0, MIT, BSD or HPND):
   - Python: `pytesseract` calling the `tesseract` program installed on the
     machine, with its language data; `pypdfium2` renders PDF pages and
     `Pillow` decodes images. All three are in a new `ocr` extra
     (`pip install "langchain-taguru[ocr]"`); the `tesseract` program itself
     comes from the operating system.
   - TypeScript: `tesseract.js` (WASM), its language data read from the
     installed `@tesseract.js-data/<lang>` packages (their
     `4.0.0_best_int` data) and never downloaded: tesseract.js fetches
     from a CDN unless `langPath` names a local folder, so the adapter
     always gives it one (a temporary folder linking each package's file)
     and turns its data cache off (`cacheMethod: "none"`). A language's
     data can name others to load with it (`jpn`'s names `jpn_vert`);
     tesseract.js writes only the files it is asked for, and the engine,
     missing one, silently stops loading the rest (`jpn+eng` read without
     `eng`). The adapter reads each file's config and asks for those
     languages too, so `jpn` needs `@tesseract.js-data/jpn_vert`. PDF pages
     are rendered by `pdfjs-dist` on `@napi-rs/canvas`, given pdfjs-dist's
     own WebAssembly decoders, fonts and CMaps: without the decoders a
     black-and-white scan (CCITT, JBIG2) renders blank. All of these are
     optional peers, as `fflate` is for DOCX.
   - The default languages are `jpn+eng`, configurable. PDF pages render at
     300 DPI by default.
2. **Opt-in only.** An adapter is used when it is passed:
   `PdfConnector(ocr_adapter=TesseractOcrAdapter())`. Having the extra
   installed changes nothing, so a document's text and fingerprint never
   depend on what a machine happens to have. The adapter's `name` and
   `version` enter the connector's options digest, as ADR 0007 §10.1
   already says. `version` names the engine's version (the `tesseract`
   program's in Python; in TypeScript `tesseract.js`'s, its WebAssembly
   core's and each language data package's), the languages, the DPI and
   the bounds of §2.9, since each changes what is recovered, and whatever
   the adapter needs but cannot find (a package, the program, a language).
   So installing what was missing changes the digest, and a document left
   `ocr_required` for want of it is read again. It never raises: when the
   engine is missing it says `unavailable`, and the call reports why.
3. **The interface does not change.** `OcrAdapter`, `OcrRequest` and
   `OcrResult` (§10.1) stay as they are. The adapter receives the raw bytes
   and their content type and renders or decodes them itself, which §10
   already allowed ("the raw document bytes (or a rendered page image)").
4. **The text.** Tesseract's lines are kept, its blank lines separate
   paragraphs, and a run of spaces between two CJK characters (Han, kana,
   CJK punctuation, half-width and full-width forms) is removed by one rule
   both SDKs share. tesseract.js with its Japanese data puts one between
   nearly every word (`請求 書 の 合計`) where the operating system's
   Tesseract 5.5 put none on the same image; the rule makes either read as
   written. Besides that, line breaks become `\n`, form feeds and the
   spaces at a line's end are dropped, and so are line breaks at either
   end. Nothing else is rewritten. The shared fixture
   `tests/fixtures/ocr/normalize.json` pins the rule.
5. **Formats.**
   1. PDF: unchanged in scope. The pages `PdfConnector` already finds
      unusable (`min_chars_per_page`) are the ones offered, and a page's
      recovered text must clear the same threshold. Both thresholds count
      non-whitespace characters by the fixed set image files use (2.), not
      each language's own notion of whitespace (issue #1182).
   2. Image files: a new `ImageConnector` reads `.png`, `.jpg` and `.jpeg`.
      It checks the file's signature and size, asks the adapter for the
      whole image (one `{"kind": "image", "value": "1"}` locator), and
      applies the same threshold value (`min_chars`, default 16), counting
      non-whitespace characters by one fixed set both SDKs share rather
      than each language's own notion of whitespace. Without an adapter, or when nothing
      clears the threshold, the document is `ocr_required`. A file whose
      signature does not match its extension is `corrupt`.
   3. Images inside DOCX and PPTX, and TIFF files, are not read. Each needs
      its own decision (reading order for embedded images; a TIFF decoder
      in TypeScript) and is left to later issues.
6. **Not in the default list.** `ImageConnector` is not added to
   `default_connectors()`: without an adapter it can only answer
   `ocr_required`, and in a synced bucket or a watched directory every
   photo would become a failure. A caller adds
   `ImageConnector(ocr_adapter=...)` to the list it passes. The
   object-storage sync's content-type fallback learns `image/png` and
   `image/jpeg`, so a list that includes it dispatches extensionless keys
   too.
7. **Locators.** A paragraph whose text came from OCR carries
   `{"kind": "ocr_page", "value": "N"}` (a PDF page) or
   `{"kind": "ocr_image", "value": "1"}` (an image file) instead of `page`.
   The kind is an open string (ADR 0007 §7), so the server, the import
   contract and citations need no change, and a reader sees at citation
   time that the text is OCR output and may hold recognition errors. A
   caller that collects `page` locators must now also collect `ocr_page`.
   `PdfConnector`'s `PARSER_VERSION` moves from `1.0.0` to `1.1.0` in both
   SDKs, since a page an existing adapter recovered changes kind.
8. **Tables.** OCR text is not rebuilt into tables: Tesseract's layout
   analysis does not recover columns reliably. A table arrives as its
   recognized lines. The OCR path splits paragraphs at the blank lines
   the adapter returns and inserts none, so a Markdown pipe table from
   another engine is a table paragraph (ADR 0060's header repeat when it
   is cut) only when the adapter itself puts blank lines around it;
   `TextFileConnector`'s insertion of those lines does not apply here.
9. **Bounds, before the work.** The adapter checks each bound before it
   renders or decodes, never after: the pixel count of an image or of a
   rendered page (DPI × page size), the number of pages one request
   renders, and a time limit per page (pytesseract's `timeout` ends the
   `tesseract` process; the TypeScript adapter terminates its worker). The
   time limit covers recognition (in TypeScript, tesseract.js's job, which
   decodes an image itself); rendering a page, and decoding an image in
   Python, are bounded by the pixel limit instead. Both SDKs take a time
   limit of at most 2,147,483 seconds, the longest a Node timer holds. A
   request past a bound yields no text for those units and a diagnostic,
   and the connector reports them as it reports any unrecovered page:
   when nothing is recovered, the adapter's diagnostics join the
   `ocr_required` message, since a failure carries one diagnostic. `ImageConnector` caps the file size
   as the other connectors do.
10. **Failures stay per document.** A missing `tesseract` program, a
    missing language pack or a missing optional package fails the
    adapter's call, not the read: the connector names the adapter failure
    in its `ocr_required` message, as ADR 0007 §10.1 already does for an
    adapter that raises. A unit the engine cannot use (an image it cannot
    decode, a page that will not load, a page the engine fails on, a page
    past a bound or out of time, a locator the document has no unit for)
    is a diagnostic instead, and the other units are still read. Both
    adapters check the language data before any work, because neither
    engine reports a problem with it on its own: the `tesseract` program
    skips a language it has no data for and still succeeds, and
    tesseract.js 7, when its engine fails to initialize, throws inside its
    own message listener and ends the process. Python asks `tesseract`
    which languages it has; TypeScript checks that each data file's header
    is that of language data. Content that is neither PDF, PNG nor JPEG is
    `unsupported_format`; content that does not open is `corrupt`.
11. **Parity.** Both SDKs share this ADR, the request and locator shapes,
    the CJK-space rule and the bounds, and the handling around the engine
    is tested on shared cases with a fake adapter. The recognized text
    itself can differ between them: the operating system's Tesseract and
    the one inside tesseract.js are different builds with different
    language data. This is the one connector path where ADR 0061 §2.11's
    rule (the same text for the same file) does not hold, and the docs say
    so.

## 3. Consequences

- A scanned PDF or an image can be ingested offline with a free engine,
  once the caller installs it and passes the adapter.
- A citation to OCR text says so in its locator kind; a consumer that
  treats `page` specially must learn `ocr_page`.
- Japanese recognition is usable on clean scans and weak on small,
  vertical or low-contrast text. A caller who needs better can pass any
  other adapter; the interface is unchanged.
- Tables in scans arrive as lines, not as table paragraphs.
- Python and TypeScript can read the same scan into slightly different
  text.

## 4. Rollout

1. This ADR; `ocr_page` / `ocr_image` and `ImageConnector` in both SDKs,
   tested with a fake adapter; the content-type fallback; ADR 0007's
   header names this ADR.
2. `TesseractOcrAdapter` in both SDKs, the `ocr` extra and peers, the
   bounds, real-engine tests on a generated image (CI installs Tesseract).
3. Docs: the connectors page's OCR section and the READMEs.
