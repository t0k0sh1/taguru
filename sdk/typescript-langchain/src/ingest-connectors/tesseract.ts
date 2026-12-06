/**
 * The reference OCR adapter (taguru ADR 0062, issue #1116): Tesseract,
 * offline, behind the `OcrAdapter` interface. The twin of the Python
 * `taguru_langchain.ingest_connectors.tesseract` module; both read the shared
 * fixture `tests/fixtures/ocr/normalize.json`.
 *
 * `TesseractOcrAdapter` runs `tesseract.js` (Tesseract compiled to
 * WebAssembly) with its language data read from the installed
 * `@tesseract.js-data/<lang>` packages (their `4.0.0_best_int` data), never
 * downloaded: tesseract.js fetches from a CDN unless `langPath` names a
 * local folder, so each request links the packages' files into a temporary
 * folder and turns tesseract.js's own data cache off. Scanned PDF pages are
 * rendered by `pdfjs-dist` onto an `@napi-rs/canvas` canvas. All of these are
 * optional peers, loaded only when a request needs them, so a missing one —
 * like a missing language package — rejects `recognize`, which the calling
 * connector reports in its `ocr_required` message instead of failing the
 * read (ADR 0062 §2.10).
 *
 * It is used only when passed:
 * `new PdfConnector({ ocrAdapter: new TesseractOcrAdapter() })` or
 * `new ImageConnector({ ocrAdapter: new TesseractOcrAdapter() })` (§2.2).
 *
 * Each bound is checked before the work it limits (§2.9): an image's pixel
 * count is read from its PNG or JPEG header before it is decoded, a PDF
 * page's from its size and the DPI before it is rendered, and only the
 * first `maxPages` pages a request names are rendered. A unit that takes
 * longer than `pageTimeout` seconds has its worker terminated; the next unit
 * gets a new one. The timeout covers tesseract.js's job, which decodes an
 * image itself; rendering a PDF page is bounded by the pixel limit, not
 * timed. A unit past a bound, or one the engine fails on, yields no text and
 * a `partial_extraction` diagnostic, and the other units are still read.
 *
 * tesseract.js with its Japanese data puts a space between nearly every CJK
 * word, which `normalizeOcrText` removes (§2.4). The operating system's
 * Tesseract that the Python twin runs is a different build with different
 * data, so the two can recognize the same image differently (§2.11).
 */

import { readFileSync } from "node:fs";
import { mkdtemp, rm, symlink, copyFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join, sep } from "node:path";
import { gunzipSync } from "node:zlib";

import type { Locator } from "taguru";
import type * as PdfjsLib from "pdfjs-dist/legacy/build/pdf.mjs";
import type * as Tesseract from "tesseract.js";

import { Diagnostic, type DiagnosticCode } from "./document.js";
import { OcrRecoveredText, OcrResult, type OcrAdapter, type OcrRequest } from "./ocr.js";

// tsup's esbuild leaves `import.meta` empty in the CJS bundle, where
// `require` exists instead (see taguru's own testing.ts).
const nodeRequire = import.meta.url ? createRequire(import.meta.url) : require;

const DEFAULT_LANGUAGES = "jpn+eng";
const DEFAULT_DPI = 300;
// A3 at 300 DPI is about 17.5 million pixels; this leaves room for larger
// scans while keeping one page's RGBA canvas near 160 MiB.
const DEFAULT_MAX_PIXELS = 40_000_000;
const DEFAULT_MAX_PAGES = 100;
const DEFAULT_PAGE_TIMEOUT = 60;
// Node's timers hold at most 2^31 - 1 milliseconds and fire at once past it;
// the Python twin refuses the same values.
const MAX_PAGE_TIMEOUT = 2_147_483;
// How many skipped pages a diagnostic names before it counts the rest.
const MAX_LISTED_PAGES = 10;
// The data each `@tesseract.js-data/<lang>` package carries that this
// adapter reads: the integer-quantized LSTM models of tessdata_best.
const LANGUAGE_DATA = "4.0.0_best_int";
// tesseract.js's `OEM.LSTM_ONLY`, the engine the `best_int` data is for.
const LSTM_ONLY = 1;
// More components than any .traineddata format has (Tesseract 5 defines 24).
const MAX_COMPONENTS = 64;

const LANGUAGES = /^[A-Za-z0-9_]+(?:\+[A-Za-z0-9_]+)*$/;
const PAGE_NUMBER = /^[0-9]{1,9}$/;

const PNG_SIGNATURE = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
const JPEG_SIGNATURE = [0xff, 0xd8, 0xff];
const PDF_SIGNATURE = [0x25, 0x50, 0x44, 0x46, 0x2d]; // "%PDF-"

// Han (with its radicals, extensions and compatibility block), kana, CJK
// punctuation and the half-width/full-width forms (ADR 0062 §2.4); the same
// code points as tesseract.py.
const CJK_RANGES: readonly (readonly [number, number])[] = [
  [0x2e80, 0x2fdf],
  [0x3000, 0x303f],
  [0x3040, 0x309f],
  [0x30a0, 0x30ff],
  [0x31f0, 0x31ff],
  [0x3400, 0x4dbf],
  [0x4e00, 0x9fff],
  [0xf900, 0xfaff],
  [0xff00, 0xffef],
  [0x20000, 0x3ffff],
];
const CJK = CJK_RANGES.map(([first, last]) => `\\u{${first.toString(16)}}-\\u{${last.toString(16)}}`).join("");
const CJK_SPACES = new RegExp(`(?<=[${CJK}]) +(?=[${CJK}])`, "gu");
// Not the `m` flag: JavaScript's `$` would then also end a line at U+2028
// and U+2029, which Python's does not.
const TRAILING_SPACES = /[ \t]+(?=\n|$)/g;

/**
 * Tesseract's output as the adapter returns it (ADR 0062 §2.4): line breaks
 * unified to `\n`, form feeds dropped, spaces and tabs at a line's end
 * dropped, a run of spaces between two CJK characters removed, and line
 * breaks at either end dropped. Lines, and the blank lines between them,
 * are otherwise kept as Tesseract gave them.
 */
export function normalizeOcrText(text: string): string {
  return text
    .replace(/\r\n?/g, "\n")
    .replace(/\f/g, "")
    .replace(TRAILING_SPACES, "")
    .replace(CJK_SPACES, "")
    .replace(/^\n+|\n+$/g, "");
}

function startsWith(content: Uint8Array, signature: readonly number[]): boolean {
  return signature.every((byte, index) => content[index] === byte);
}

function listPages(pages: readonly number[]): string {
  let shown = pages.slice(0, MAX_LISTED_PAGES).join(", ");
  const remainder = pages.length - MAX_LISTED_PAGES;
  if (remainder > 0) shown += `, … and ${remainder} more`;
  return shown;
}

/** `"pdf"` or `"image"`: the declared content type when it is one of the
 * three this adapter reads, otherwise the bytes' own signature. */
function contentKind(request: OcrRequest): "pdf" | "image" | null {
  if (request.contentType === "application/pdf") return "pdf";
  if (request.contentType === "image/png" || request.contentType === "image/jpeg") return "image";
  if (request.contentType !== null) return null;
  if (startsWith(request.content, PDF_SIGNATURE)) return "pdf";
  if (startsWith(request.content, PNG_SIGNATURE) || startsWith(request.content, JPEG_SIGNATURE)) {
    return "image";
  }
  return null;
}

/**
 * The width and height a PNG or JPEG header declares, read without decoding
 * any pixels; `null` when the header cannot be read. PNG keeps them in its
 * first chunk (IHDR); JPEG in its start-of-frame segment, found by walking
 * the segments before it.
 */
export function imageSize(content: Uint8Array): { width: number; height: number } | null {
  const view = new DataView(content.buffer, content.byteOffset, content.byteLength);
  if (startsWith(content, PNG_SIGNATURE)) {
    // Signature (8), chunk length (4), "IHDR" (4), width (4), height (4).
    if (content.length < 24 || view.getUint32(12) !== 0x49484452) return null;
    return { width: view.getUint32(16), height: view.getUint32(20) };
  }
  if (!startsWith(content, JPEG_SIGNATURE)) return null;
  let offset = 2;
  while (offset + 4 <= content.length) {
    if (content[offset] !== 0xff) return null;
    const marker = content[offset + 1] ?? 0;
    if (marker === 0xff) {
      offset += 1; // fill byte
      continue;
    }
    if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) {
      offset += 2; // a marker with no segment
      continue;
    }
    if (marker === 0xd9 || marker === 0xda) return null; // end of image, or scan data
    const length = view.getUint16(offset + 2);
    // Start-of-frame markers C0-CF, but for DHT (C4), JPG (C8) and DAC (CC).
    if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
      if (offset + 9 > content.length) return null;
      return { width: view.getUint16(offset + 7), height: view.getUint16(offset + 5) };
    }
    if (length < 2) return null;
    offset += 2 + length;
  }
  return null;
}

/** One image to recognize: the locator its text answers, its pixel count
 * (known before any decoding or rendering), and how to produce it. */
interface Unit {
  readonly locator: Locator;
  readonly pixels: number;
  readonly label: string;
  readonly produce: () => Promise<Buffer>;
}

type Diagnose = (code: DiagnosticCode, message: string) => void;

export interface TesseractOcrAdapterOptions {
  /** Tesseract's language codes joined by `+`; each needs its
   * `@tesseract.js-data/<code>` package installed. Default `"jpn+eng"`. */
  languages?: string;
  /** The resolution PDF pages are rendered at. Default 300. */
  dpi?: number;
  /** Caps one image or rendered page. Default 40 million pixels. */
  maxPixels?: number;
  /** Caps the pages one request renders. Default 100. */
  maxPages?: number;
  /** The seconds one unit's recognition may take. Default 60. */
  pageTimeout?: number;
}

/** An installed package's version, or `null` when it cannot be found
 * (recognize() reports why). `from` resolves a dependency of another
 * package, as tesseract.js-core is of tesseract.js. */
function packageVersion(name: string, from?: string): string | null {
  try {
    const resolver = from === undefined ? nodeRequire : createRequire(nodeRequire.resolve(`${from}/package.json`));
    const manifest = resolver(`${name}/package.json`) as { version?: unknown };
    return typeof manifest.version === "string" ? manifest.version : "unknown";
  } catch {
    return null;
  }
}

/** What each language's data loads with it, by data file, so a worker
 * does not decompress the same file again for every request. */
const sublanguagesByFile = new Map<string, readonly string[]>();

async function loadTesseract(): Promise<typeof Tesseract> {
  try {
    const module = (await import("tesseract.js")) as typeof Tesseract & { default?: typeof Tesseract };
    return module.default ?? module;
  } catch (error) {
    throw new Error("TesseractOcrAdapter requires tesseract.js — install with npm install tesseract.js", {
      cause: error,
    });
  }
}

async function loadPdfjs(): Promise<typeof PdfjsLib> {
  try {
    return (await import("pdfjs-dist/legacy/build/pdf.mjs")) as typeof PdfjsLib;
  } catch (error) {
    throw new Error("TesseractOcrAdapter renders PDF pages with pdfjs-dist — install with npm install pdfjs-dist", {
      cause: error,
    });
  }
}

interface NapiCanvas {
  createCanvas(width: number, height: number): {
    getContext(type: "2d"): unknown;
    toBuffer(mime: "image/png"): Buffer;
  };
}

async function loadCanvas(): Promise<NapiCanvas> {
  try {
    return (await import("@napi-rs/canvas")) as unknown as NapiCanvas;
  } catch (error) {
    throw new Error(
      "TesseractOcrAdapter renders PDF pages on @napi-rs/canvas — install with npm install @napi-rs/canvas",
      { cause: error },
    );
  }
}

function languageFile(code: string): string {
  try {
    const manifest = nodeRequire.resolve(`@tesseract.js-data/${code}/package.json`);
    return join(dirname(manifest), LANGUAGE_DATA, `${code}.traineddata.gz`);
  } catch (error) {
    throw new Error(
      `TesseractOcrAdapter reads '${code}' from @tesseract.js-data/${code} — install with npm install @tesseract.js-data/${code}`,
      { cause: error },
    );
  }
}

/**
 * The languages a `.traineddata` file's own config asks Tesseract to load
 * with it (`tessedit_load_sublangs`; `jpn`'s best data names `jpn_vert`).
 * tesseract.js writes only the files it is asked for into its engine's file
 * system, so a language named there but never requested is missing; the
 * engine then stops loading the rest of the list, and in `jpn+eng` drops
 * `eng` without an error. A `.traineddata` file starts with its component
 * count and their offsets; the config is component 0.
 */
export function sublanguages(traineddata: Uint8Array): string[] | null {
  // `null` when the bytes are not language data at all: a header whose
  // count or offsets do not fit the file. Checked here, before tesseract.js
  // sees the file, because tesseract.js 7 answers a failed initialization
  // with both a rejection and a resolution, and the second throws inside
  // its own message listener, where nothing can catch it: the process ends.
  const view = new DataView(traineddata.buffer, traineddata.byteOffset, traineddata.byteLength);
  if (traineddata.length < 12) return null;
  const count = view.getInt32(0, true);
  if (count < 1 || count > MAX_COMPONENTS || 4 + count * 8 > traineddata.length) return null;
  const headerEnd = 4 + count * 8;
  const offsets = Array.from({ length: count }, (_, index) => Number(view.getBigInt64(4 + index * 8, true)));
  if (!offsets.every((offset) => offset === -1 || (offset >= headerEnd && offset < traineddata.length))) return null;
  if (!offsets.some((offset) => offset >= 0)) return null;
  const start = offsets[0]!;
  if (start < 0) return [];
  const end = offsets.slice(1).find((offset) => offset > start) ?? traineddata.length;
  const config = new TextDecoder().decode(traineddata.subarray(start, end));
  const line = /^[ \t]*tessedit_load_sublangs[ \t]+(\S+)/m.exec(config);
  return line?.[1]?.split("+").filter((code) => LANGUAGES.test(code)) ?? [];
}

/**
 * The data file of `code`'s installed package and the languages its config
 * loads with it, read once per file. Throws when the package is missing or
 * its file is not readable language data.
 */
function languageData(code: string): { file: string; sublanguages: readonly string[] } {
  const file = languageFile(code);
  let extras = sublanguagesByFile.get(file);
  if (extras === undefined) {
    let parsed: string[] | null;
    try {
      parsed = sublanguages(gunzipSync(readFileSync(file)));
    } catch (error) {
      throw new Error(`TesseractOcrAdapter cannot read ${file} — reinstall @tesseract.js-data/${code}`, {
        cause: error,
      });
    }
    if (parsed === null) {
      throw new Error(`${file} is not Tesseract language data — reinstall @tesseract.js-data/${code}`);
    }
    extras = parsed;
    sublanguagesByFile.set(file, extras);
  }
  return { file, sublanguages: extras };
}

/** Each language in `languages`, then each one their data loads with them,
 * with its data file. Throws as `languageData` does. */
function languageFiles(languages: string): Map<string, string> {
  const codes = languages.split("+");
  const files = new Map<string, string>();
  for (let index = 0; index < codes.length; index += 1) {
    const code = codes[index]!;
    if (files.has(code)) continue;
    const { file, sublanguages: extras } = languageData(code);
    files.set(code, file);
    for (const extra of extras) {
      if (!codes.includes(extra)) codes.push(extra);
    }
  }
  return files;
}

/**
 * A temporary folder holding the data file of each language in `languages`
 * and of each language their configs load with them, linked (or, where
 * links are not allowed, copied) from the installed packages, and the
 * language list to start the worker with: `languages` followed by those
 * others.
 */
async function languageFolder(languages: string): Promise<{ folder: string; workerLanguages: string }> {
  const files = languageFiles(languages);
  const folder = await mkdtemp(join(tmpdir(), "taguru-tessdata-"));
  try {
    for (const [code, file] of files) {
      const target = join(folder, `${code}.traineddata.gz`);
      await symlink(file, target).catch(() => copyFile(file, target));
    }
  } catch (error) {
    await rm(folder, { recursive: true, force: true });
    throw error;
  }
  return { folder, workerLanguages: [...files.keys()].join("+") };
}

/**
 * Recognizes scanned PDF pages and PNG/JPEG images with tesseract.js (ADR
 * 0062).
 */
export class TesseractOcrAdapter implements OcrAdapter {
  readonly name = "taguru-tesseract";
  private readonly languages: string;
  private readonly dpi: number;
  private readonly maxPixels: number;
  private readonly maxPages: number;
  private readonly pageTimeout: number;

  constructor(options: TesseractOcrAdapterOptions = {}) {
    const languages = options.languages ?? DEFAULT_LANGUAGES;
    if (!LANGUAGES.test(languages)) {
      throw new RangeError(`languages must be codes joined by '+', got ${JSON.stringify(languages)}`);
    }
    this.languages = languages;
    this.dpi = options.dpi ?? DEFAULT_DPI;
    this.maxPixels = options.maxPixels ?? DEFAULT_MAX_PIXELS;
    this.maxPages = options.maxPages ?? DEFAULT_MAX_PAGES;
    this.pageTimeout = options.pageTimeout ?? DEFAULT_PAGE_TIMEOUT;
    if (![this.dpi, this.maxPixels, this.maxPages, this.pageTimeout].every((value) => value > 0)) {
      throw new RangeError("dpi, maxPixels, maxPages and pageTimeout must be positive");
    }
    if (!(this.pageTimeout <= MAX_PAGE_TIMEOUT)) {
      throw new RangeError(`pageTimeout must be at most ${MAX_PAGE_TIMEOUT} seconds`);
    }
  }

  /**
   * The installed tesseract.js's version and its WebAssembly core's, each
   * language data package's, every option that changes the recovered text,
   * and whatever the adapter needs but cannot find, so that upgrading any of
   * them, changing an option or installing what was missing re-reads what it
   * recovered (ADR 0007 §10.1). Never throws: a connector reads it for its
   * options digest, outside the adapter call, and `recognize` reports why
   * something is missing.
   */
  get version(): string {
    const missing: string[] = [];
    const versionOf = (name: string, from?: string) => {
      const found = packageVersion(name, from);
      if (found === null) missing.push(name);
      return found ?? "unavailable";
    };
    const engine = `tesseract.js ${versionOf("tesseract.js")} (core ${versionOf("tesseract.js-core", "tesseract.js")})`;
    // Each language asked for, then each one their data loads with them
    // (jpn's names jpn_vert), so that installing one of those changes the
    // version too.
    const codes = this.languages.split("+");
    const entries: string[] = [];
    for (let index = 0; index < codes.length; index += 1) {
      const code = codes[index]!;
      const found = versionOf(`@tesseract.js-data/${code}`);
      if (found === "unavailable") {
        entries.push(`${code} unavailable`);
        continue;
      }
      let extras: readonly string[];
      try {
        extras = languageData(code).sublanguages;
      } catch {
        entries.push(`${code} ${found} unreadable`);
        missing.push(`@tesseract.js-data/${code}`);
        continue;
      }
      entries.push(`${code} ${found}`);
      for (const extra of extras) {
        if (!codes.includes(extra)) codes.push(extra);
      }
    }
    const data = entries.join(", ");
    for (const name of ["pdfjs-dist", "@napi-rs/canvas"]) {
      if (packageVersion(name) === null) missing.push(name);
    }
    return (
      `${engine}; data=${LANGUAGE_DATA} (${data}); lang=${this.languages}; dpi=${this.dpi}; ` +
      `max_pixels=${this.maxPixels}; max_pages=${this.maxPages}; page_timeout=${this.pageTimeout}` +
      (missing.length > 0 ? `; missing=${missing.join(",")}` : "")
    );
  }

  /**
   * Recognizes the pages or the image `request` names. Rejects only when
   * the engine cannot run at all (a missing package or language data); a
   * unit past a bound, too slow or undecodable becomes a diagnostic.
   */
  async recognize(request: OcrRequest): Promise<OcrResult> {
    const tesseract = await loadTesseract();
    const diagnostics: Diagnostic[] = [];
    const diagnose: Diagnose = (code, message) => {
      diagnostics.push(new Diagnostic({ code, message, source: request.source }));
    };
    const closers: (() => Promise<unknown>)[] = [];
    try {
      const kind = contentKind(request);
      let units: Unit[] = [];
      if (kind === "pdf") {
        units = await this.pdfUnits(request, closers, diagnose);
      } else if (kind === "image") {
        units = this.imageUnits(request, diagnose);
      } else {
        diagnose(
          "unsupported_format",
          `OCR reads PDF, PNG and JPEG; got ${request.contentType ?? "content with no known signature"}`,
        );
      }
      const texts = await this.recognizeUnits(tesseract, units, closers, diagnose);
      return new OcrResult({ texts, diagnostics });
    } finally {
      for (const close of closers.reverse()) {
        await close().catch(() => undefined);
      }
    }
  }

  private async recognizeUnits(
    tesseract: typeof Tesseract,
    units: readonly Unit[],
    closers: (() => Promise<unknown>)[],
    diagnose: Diagnose,
  ): Promise<OcrRecoveredText[]> {
    let worker: Tesseract.Worker | null = null;
    closers.push(async () => worker?.terminate());
    let languageData: { folder: string; workerLanguages: string } | null = null;
    const texts: OcrRecoveredText[] = [];
    for (const unit of units) {
      if (unit.pixels > this.maxPixels) {
        diagnose(
          "partial_extraction",
          `OCR skipped ${unit.label}: ${unit.pixels} pixels is over the ${this.maxPixels}-pixel limit`,
        );
        continue;
      }
      let image: Buffer;
      try {
        image = await unit.produce();
      } catch (error) {
        diagnose("partial_extraction", `OCR could not decode ${unit.label}: ${String(error)}`);
        continue;
      }
      if (languageData === null) {
        const data = await languageFolder(this.languages);
        closers.push(() => rm(data.folder, { recursive: true, force: true }));
        languageData = data;
      }
      // A worker that cannot start (its language data unreadable, say)
      // rejects recognize() as a whole, as a missing package does.
      worker ??= await tesseract.createWorker(languageData.workerLanguages, LSTM_ONLY, {
        langPath: languageData.folder,
        cacheMethod: "none",
        gzip: true,
        // Without a handler tesseract.js also throws each failed job's
        // error from its message listener, where nothing can catch it; the
        // job's own promise rejects either way.
        errorHandler: () => undefined,
      });
      const job = worker.recognize(image);
      // Terminating the worker on a timeout leaves this job unsettled or
      // rejected; either way nothing waits on it any more.
      job.catch(() => undefined);
      let timer: NodeJS.Timeout | undefined;
      const timeout = new Promise<null>((resolve) => {
        timer = setTimeout(() => resolve(null), this.pageTimeout * 1000);
      });
      let outcome: Tesseract.RecognizeResult | null;
      try {
        outcome = await Promise.race([job, timeout]);
      } catch (error) {
        // tesseract.js decodes the image itself, so an image it cannot
        // decode rejects here. The worker is not trusted after that.
        const failed: Tesseract.Worker = worker;
        worker = null;
        await failed.terminate().catch(() => undefined);
        diagnose("partial_extraction", `OCR could not decode ${unit.label}: ${String(error)}`);
        continue;
      } finally {
        clearTimeout(timer);
      }
      if (outcome === null) {
        const stale: Tesseract.Worker = worker;
        worker = null;
        await stale.terminate().catch(() => undefined);
        diagnose("partial_extraction", `OCR gave up on ${unit.label} after ${this.pageTimeout} seconds`);
        continue;
      }
      const text = normalizeOcrText(outcome.data.text);
      if (text) texts.push(new OcrRecoveredText({ locator: unit.locator, text }));
    }
    return texts;
  }

  private async pdfUnits(
    request: OcrRequest,
    closers: (() => Promise<unknown>)[],
    diagnose: Diagnose,
  ): Promise<Unit[]> {
    const pdfjs = await loadPdfjs();
    const canvas = await loadCanvas();
    // Rendering, unlike pdf.ts's text extraction, needs pdfjs-dist's own
    // data files: its WebAssembly decoders (a black-and-white scan is
    // usually CCITT or JBIG2, which it decodes only through them; without
    // them the page renders blank), the standard fonts and CMaps for any
    // text a page does draw, and the ICC profiles.
    const root = dirname(nodeRequire.resolve("pdfjs-dist/package.json"));
    const folder = (name: string) => join(root, name) + sep;
    // pdfjs-dist takes ownership of (and detaches) the array it is given.
    const loadingTask = pdfjs.getDocument({
      data: new Uint8Array(request.content),
      verbosity: pdfjs.VerbosityLevel.ERRORS,
      wasmUrl: folder("wasm"),
      standardFontDataUrl: folder("standard_fonts"),
      cMapUrl: folder("cmaps"),
      cMapPacked: true,
      iccUrl: folder("iccs"),
    });
    closers.push(() => loadingTask.destroy());
    let document: PdfjsLib.PDFDocumentProxy;
    try {
      document = await loadingTask.promise;
    } catch (error) {
      diagnose("corrupt", `OCR could not open the PDF: ${String(error)}`);
      return [];
    }

    let wanted = this.requestedPages(request, document.numPages, diagnose);
    if (wanted.length > this.maxPages) {
      diagnose(
        "partial_extraction",
        `OCR skipped page(s) ${listPages(wanted.slice(this.maxPages))}: over the ${this.maxPages}-page limit`,
      );
      wanted = wanted.slice(0, this.maxPages);
    }

    const scale = this.dpi / 72;
    const units: Unit[] = [];
    for (const number of wanted) {
      let page: PdfjsLib.PDFPageProxy;
      try {
        page = await document.getPage(number);
      } catch (error) {
        diagnose("partial_extraction", `OCR could not open page ${number}: ${String(error)}`);
        continue;
      }
      const viewport = page.getViewport({ scale });
      const width = Math.ceil(viewport.width);
      const height = Math.ceil(viewport.height);
      units.push({
        locator: { kind: "page", value: String(number) },
        pixels: width * height,
        label: `page ${number}`,
        produce: async () => {
          const target = canvas.createCanvas(width, height);
          const context = target.getContext("2d");
          await page.render({
            canvas: target as unknown as HTMLCanvasElement,
            canvasContext: context as CanvasRenderingContext2D,
            viewport,
            background: "white",
          }).promise;
          page.cleanup();
          return target.toBuffer("image/png");
        },
      });
    }
    return units;
  }

  /** The 1-based pages `request` names, in its order and once each; every
   * page when it names none (ADR 0007 §10.1). */
  private requestedPages(request: OcrRequest, pageCount: number, diagnose: Diagnose): number[] {
    if (request.locators.length === 0) {
      return Array.from({ length: pageCount }, (_, index) => index + 1);
    }
    const pages: number[] = [];
    const ignored: string[] = [];
    for (const locator of request.locators) {
      const number = PAGE_NUMBER.test(locator.value) ? Number(locator.value) : 0;
      if (locator.kind !== "page" || number < 1 || number > pageCount) {
        ignored.push(`${locator.kind} ${locator.value}`);
      } else if (!pages.includes(number)) {
        pages.push(number);
      }
    }
    if (ignored.length > 0) {
      diagnose(
        "partial_extraction",
        `OCR ignored locator(s) the ${pageCount}-page PDF has no page for: ${ignored.join(", ")}`,
      );
    }
    return pages;
  }

  private imageUnits(request: OcrRequest, diagnose: Diagnose): Unit[] {
    const locator: Locator = { kind: "image", value: "1" };
    if (
      request.locators.length > 0 &&
      !request.locators.some((asked) => asked.kind === locator.kind && asked.value === locator.value)
    ) {
      diagnose("partial_extraction", "OCR reads an image only as {kind: image, value: 1}");
      return [];
    }
    const size = imageSize(request.content);
    if (size === null) {
      diagnose("corrupt", "OCR could not open the image: its header gives no size");
      return [];
    }
    const content = request.content;
    return [
      {
        locator,
        pixels: size.width * size.height,
        label: "the image",
        produce: async () => Buffer.from(content),
      },
    ];
  }
}
