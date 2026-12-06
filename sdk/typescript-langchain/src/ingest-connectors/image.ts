/**
 * The image connector (taguru ADR 0062, issue #1116): `.png`/`.jpg`/`.jpeg`
 * files into `ConnectorDocument`, their text recovered by an OCR adapter.
 * The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors.image` module; both read the shared
 * fixture `tests/fixtures/image/cases.json`.
 *
 * An image has no text layer of its own, so this connector reads one only
 * through a configured `OcrAdapter` (ADR 0007 §10.1): it checks the file's
 * size and signature, hands the raw bytes to the adapter as one
 * `{"kind": "image", "value": "1"}` unit, and keeps the recovered text only
 * if it clears `minChars` non-whitespace characters, as `PdfConnector` does
 * per page. Every paragraph of that text carries
 * `{"kind": "ocr_image", "value": "1"}`, so a citation shows the text is OCR
 * output (ADR 0062 §2.7). Without an adapter, or when the adapter recovers
 * nothing usable, the document is `ocr_required`.
 *
 * Not in `defaultConnectors()`: without an adapter every image would come
 * back `ocr_required` (ADR 0062 §2.6). Pass
 * `new ImageConnector({ ocrAdapter })` in the list given to a sync.
 */

import type { Locator } from "taguru";

import { MAX_PASSAGE_BYTES, splitParagraphs } from "../extract.js";
import {
  ConnectorDocument,
  ConnectorMetadata,
  Diagnostic,
  type DiagnosticCode,
  FingerprintInputs,
  LocatorEntry,
  optionsDigest,
} from "./document.js";
import { OcrRequest, type OcrAdapter, type OcrResult } from "./ocr.js";
import type { Connector } from "./protocol.js";
import { checkSourceId, fileSourceId } from "./sources.js";

export const PARSER_NAME = "taguru-image-connector";
export const PARSER_VERSION = "1.0.0";

// The suffixes this connector reads, each with the signature its bytes must
// start with and the content type the adapter is told (ADR 0062 §2.5.2).
const PNG = { contentType: "image/png", signature: [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] };
const JPEG = { contentType: "image/jpeg", signature: [0xff, 0xd8, 0xff] };
const FORMATS: ReadonlyMap<string, typeof PNG> = new Map([
  [".png", PNG],
  [".jpg", JPEG],
  [".jpeg", JPEG],
]);

const DEFAULT_MAX_FILE_BYTES = 64 * 1024 * 1024;
// The same bar PdfConnector's `minCharsPerPage` sets for one page.
const DEFAULT_MIN_CHARS = 16;

// The one unit an image is asked about, and the kind its text is cited by.
const REQUEST_LOCATOR: Locator = { kind: "image", value: "1" };
const TEXT_LOCATOR: Locator = { kind: "ocr_image", value: "1" };

// The whitespace both twins skip when counting characters: Python's
// `str.isspace` and JavaScript's `\s` disagree on U+001C-U+001F, U+0085 and
// U+FEFF, so neither is used.
const BLANK: ReadonlySet<string> = new Set(
  " \t\n\v\f\r        " +
    "         　",
);

function charCount(text: string): number {
  let count = 0;
  for (const char of text) {
    if (!BLANK.has(char)) {
      count += 1;
    }
  }
  return count;
}

function byteLen(text: string): number {
  return new TextEncoder().encode(text).length;
}

async function sha256HexBytes(data: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new Uint8Array(data));
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join(
    "",
  );
}

/** The final path component, as `pathlib.Path(...).name` reads it. */
function pathBasename(reference: string): string {
  const trimmed = reference.replace(/[/\\]+$/, "");
  const index = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return index === -1 ? trimmed : trimmed.slice(index + 1);
}

/** The final path component's extension, dot included, as
 * `pathlib.Path(...).suffix` reads it. */
function pathSuffix(reference: string): string {
  const name = pathBasename(reference);
  const dotIndex = name.lastIndexOf(".");
  return dotIndex <= 0 ? "" : name.slice(dotIndex);
}

/** The file's bytes, or `null` once more than `cap` of them are read: one
 * capped read, since a size checked first and read after could change in
 * between. */
async function readCapped(path: string, cap: number): Promise<Uint8Array | null> {
  const { open } = await import("node:fs/promises");
  const handle = await open(path, "r");
  try {
    const chunks: Uint8Array[] = [];
    let total = 0;
    for (;;) {
      const chunk = new Uint8Array(Math.min(1 << 20, cap + 1 - total));
      const { bytesRead } = await handle.read(chunk, 0, chunk.length, null);
      if (bytesRead === 0) {
        break;
      }
      chunks.push(chunk.subarray(0, bytesRead));
      total += bytesRead;
      if (total > cap) {
        return null;
      }
    }
    const raw = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      raw.set(chunk, offset);
      offset += chunk.length;
    }
    return raw;
  } finally {
    await handle.close();
  }
}

export interface ImageConnectorOptions {
  /** The OCR engine the image's text is recovered through; without one,
   * every image is `ocr_required`. */
  ocrAdapter?: OcrAdapter | null;
  /** The non-whitespace characters the recovered text must reach (default
   * 16). */
  minChars?: number;
  /** The file cap (default 64 MiB), enforced by the read itself. */
  maxFileBytes?: number;
}

/** `.png`/`.jpg`/`.jpeg` files, read through `ocrAdapter` (ADR 0062). */
export class ImageConnector implements Connector {
  readonly parser: string = PARSER_NAME;
  readonly parserVersion: string = PARSER_VERSION;

  private readonly ocrAdapter: OcrAdapter | null;
  private readonly minChars: number;
  private readonly maxFileBytes: number;

  constructor(options: ImageConnectorOptions = {}) {
    this.ocrAdapter = options.ocrAdapter ?? null;
    this.minChars = options.minChars ?? DEFAULT_MIN_CHARS;
    this.maxFileBytes = options.maxFileBytes ?? DEFAULT_MAX_FILE_BYTES;
  }

  supports(reference: string): boolean {
    return FORMATS.has(pathSuffix(reference).toLowerCase());
  }

  private async optionsDigestValue(): Promise<string> {
    return optionsDigest({
      min_chars: this.minChars,
      max_file_bytes: this.maxFileBytes,
      // The adapter's declared identity, as PdfConnector folds it in
      // (ADR 0007 §10.1).
      ocr_adapter:
        this.ocrAdapter === null ? null : `${this.ocrAdapter.name}@${this.ocrAdapter.version}`,
    });
  }

  /** The digest `read` stamps into `fingerprint_inputs.parse_options_digest`,
   * computable without reading anything (ADR 0007 §6.3). */
  async parseOptionsDigest(): Promise<string> {
    return this.optionsDigestValue();
  }

  private async fingerprint(rawContentSha256: string): Promise<FingerprintInputs> {
    return new FingerprintInputs({
      rawContentSha256,
      parser: this.parser,
      parserVersion: this.parserVersion,
      parseOptionsDigest: await this.optionsDigestValue(),
    });
  }

  async read(reference: string): Promise<ConnectorDocument> {
    const source = fileSourceId(reference);
    const displayName = pathBasename(reference);
    const suffix = pathSuffix(reference);
    const format = FORMATS.get(suffix.toLowerCase());
    const contentType = format?.contentType ?? null;
    const emptySha256 = await sha256HexBytes(new Uint8Array(0));

    const failure = async (
      code: DiagnosticCode,
      message: string,
      rawContentSha256: string = emptySha256,
    ): Promise<ConnectorDocument> =>
      new ConnectorDocument({
        source,
        text: "",
        metadata: new ConnectorMetadata({ originUri: source, displayName, contentType }),
        fingerprintInputs: await this.fingerprint(rawContentSha256),
        diagnostics: [new Diagnostic({ code, message, source })],
      });

    const sourceDiagnostic = checkSourceId(source);
    if (sourceDiagnostic !== null) {
      return failure(sourceDiagnostic.code, sourceDiagnostic.message);
    }
    if (format === undefined) {
      // Quoted as the Python twin's `repr` quotes it.
      return failure(
        "unsupported_format",
        `unsupported extension '${suffix}' (only .png/.jpg/.jpeg)`,
      );
    }

    let raw: Uint8Array | null;
    try {
      raw = await readCapped(reference, this.maxFileBytes);
    } catch (error) {
      return failure("unreadable", String(error));
    }
    if (raw === null) {
      return failure("content_too_large", `the file exceeds the ${this.maxFileBytes}-byte file cap`);
    }
    // The raw bytes, before parsing (ADR 0007 §6.2).
    const rawContentSha256 = await sha256HexBytes(raw);
    const bytes = raw;

    if (!format.signature.every((byte, index) => bytes[index] === byte)) {
      return failure(
        "corrupt",
        `the file does not start with a ${suffix.toLowerCase()} signature`,
        rawContentSha256,
      );
    }
    if (this.ocrAdapter === null) {
      return failure(
        "ocr_required",
        "an image has no text layer; no OCR adapter is configured",
        rawContentSha256,
      );
    }

    const request = new OcrRequest({
      source,
      content: raw,
      contentType: format.contentType,
      locators: [REQUEST_LOCATOR],
    });
    let result: OcrResult;
    try {
      result = await this.ocrAdapter.recognize(request);
    } catch (error) {
      // An adapter is arbitrary external code; its own failure leaves the
      // image unrecovered, as PdfConnector leaves a page (ADR 0007 §10.1).
      // `error.message` mirrors Python's `str(error)`.
      const message = error instanceof Error ? error.message : String(error);
      return failure(
        "ocr_required",
        `no text recovered from the image (OCR adapter failed: ${message})`,
        rawContentSha256,
      );
    }
    // Only a unit for the one requested locator counts, and only once it
    // clears the threshold; anything else the adapter returns is ignored.
    const recovered = result.texts.find(
      (unit) =>
        unit.locator.kind === REQUEST_LOCATOR.kind &&
        unit.locator.value === REQUEST_LOCATOR.value &&
        charCount(unit.text) >= this.minChars,
    );
    // With `minChars` at 0 an empty or blank text clears the threshold, but
    // it still yields no paragraph to keep.
    const paragraphs = recovered !== undefined ? splitParagraphs(recovered.text) : [];
    if (paragraphs.length === 0) {
      // A failure carries one diagnostic, so the adapter's own reasons (a
      // bound it hit, a page it could not read) join its message.
      return failure(
        "ocr_required",
        ["no text recovered from the image", ...result.diagnostics.map((d) => d.message)].join("; "),
        rawContentSha256,
      );
    }

    const text = paragraphs.join("\n\n");
    if (byteLen(text) > MAX_PASSAGE_BYTES) {
      return failure(
        "content_too_large",
        `the recovered text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
        rawContentSha256,
      );
    }
    return new ConnectorDocument({
      source,
      text,
      locators: paragraphs.map(
        (_, index) => new LocatorEntry({ paragraph: index, locator: TEXT_LOCATOR }),
      ),
      metadata: new ConnectorMetadata({ originUri: source, displayName, contentType }),
      fingerprintInputs: await this.fingerprint(rawContentSha256),
      diagnostics: [...result.diagnostics],
    });
  }
}
