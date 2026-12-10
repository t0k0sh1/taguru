/**
 * The external OCR adapter boundary (ADR 0007 §10, issue #352). The
 * mechanical mirror of the Python `taguru_langchain.ingest_connectors.ocr`
 * module (issue #415).
 *
 * No connector runs an OCR engine itself. A page (or, for a future
 * connector, any other locator-shaped unit) whose text layer is empty or
 * near-empty is diagnosed `ocr_required` with empty `text` in its
 * `ConnectorDocument` (§5, §8, §10); an adapter is how an OCR engine plugs
 * in. `TesseractOcrAdapter` (tesseract.ts, ADR 0062) is the reference one,
 * its engine an optional peer used only when the adapter is passed; any
 * other engine plugs in the same way.
 *
 * The interface is deliberately narrow, per §10's own wording: "given the raw
 * document bytes (or a rendered page image), return recovered text plus the
 * same locator shape (§7) any other connector produces — i.e., an OCR adapter
 * is itself just another producer of §5's normalized-document contract for
 * the pages it recovers." `OcrAdapter` is a structural interface — the same
 * structural-typing convention `Connector` (protocol.ts) and
 * `CheckpointStore` (checkpoints.ts) already use: no forced base class, no
 * runtime marker, nothing here needs an `instanceof` check.
 *
 * Two connectors call out to a configured adapter: `PdfConnector` (pdf.ts)
 * offers it the pages with no usable text layer (`page` locators), and
 * `ImageConnector` (image.ts, ADR 0062) the whole image (one `image`
 * locator). The interface is keyed on `Locator`, the same open
 * `kind`/`value` shape every connector's own `locators` already use, so
 * another connector can adopt the same adapter without a shape change here.
 * The connector, not the adapter, decides how the recovered text is cited:
 * both give it an OCR locator kind (`ocr_page`, `ocr_image`; ADR 0062 §2.7).
 */

import type { Locator } from "taguru";

import type { Diagnostic } from "./document.js";

// The whitespace both twins skip when counting characters: Python's
// `str.isspace` and JavaScript's `\s` disagree on U+001C-U+001F, U+0085 and
// U+FEFF, so neither is used.
const BLANK: ReadonlySet<string> = new Set(
  " \t\n\v\f\r        " +
    "         　",
);

export function nonBlankCount(text: string): number {
  let count = 0;
  for (const char of text) {
    if (!BLANK.has(char)) {
      count += 1;
    }
  }
  return count;
}

/**
 * One call to an `OcrAdapter`: the raw bytes a connector could not extract a
 * usable text layer from, plus which locators need recovering.
 *
 * `content` is the same raw, pre-parse bytes a connector hashes into its own
 * `fingerprintInputs.rawContentSha256` (§5) — never a re-rendered or
 * re-encoded copy, so an adapter that itself rasterizes pages (rather than
 * reading an embedded image) can do so from the exact bytes the connector
 * fetched. `locators` names each unit recovery is wanted for (e.g. one
 * `Locator` per unusable page); an empty tuple asks for the whole document,
 * for a future connector kind with no finer-grained unit to name.
 */
export class OcrRequest {
  readonly source: string;
  readonly content: Uint8Array;
  readonly contentType: string | null;
  readonly locators: readonly Locator[];

  constructor(fields: {
    source: string;
    content: Uint8Array;
    contentType: string | null;
    locators?: readonly Locator[];
  }) {
    this.source = fields.source;
    this.content = fields.content;
    this.contentType = fields.contentType;
    this.locators = Object.freeze([...(fields.locators ?? [])]);
  }
}

/**
 * Recovered text for exactly one requested locator — the adapter's own twin
 * of a connector's `{"paragraph": N, "locator": {...}}` line, minus the
 * paragraph index a connector assigns only after splicing this text back
 * into its own document (§7.4: a locator is derived from the source
 * document's own structure, never from anything chunk-shaped).
 */
export class OcrRecoveredText {
  readonly locator: Locator;
  readonly text: string;

  constructor(fields: { locator: Locator; text: string }) {
    this.locator = fields.locator;
    this.text = fields.text;
  }
}

/**
 * An adapter's answer to one `OcrRequest`.
 *
 * `texts` covers whatever the adapter could recover — a subset of the
 * requested locators is expected and normal (some pages may still have no
 * usable text even after OCR); the calling connector decides what to do
 * with a locator it asked for but did not get back. `diagnostics` lets an
 * adapter report its own failures (§8's shared vocabulary, e.g.
 * `partial_extraction` for a page it could not process) without raising —
 * the same never-raise-for-an-ordinary-failure posture `Connector.read`
 * itself takes.
 */
export class OcrResult {
  readonly texts: readonly OcrRecoveredText[];
  readonly diagnostics: readonly Diagnostic[];

  constructor(fields?: { texts?: readonly OcrRecoveredText[]; diagnostics?: readonly Diagnostic[] }) {
    // #1069 renamed `units` to `texts`. Refused, never ignored: a JavaScript
    // (or `any`-typed) caller still passing `units` would otherwise get an
    // empty result and every page it recovered would stay ocr_required.
    if (fields !== undefined && Object.prototype.hasOwnProperty.call(fields, "units")) {
      throw new TypeError("OcrResult takes `texts`, not `units` (renamed in #1069)");
    }
    this.texts = Object.freeze([...(fields?.texts ?? [])]);
    this.diagnostics = Object.freeze([...(fields?.diagnostics ?? [])]);
  }
}

/**
 * The external OCR engine boundary a connector calls out to when one is
 * configured (§10). Structural typing, no forced base class — an adapter is
 * anything with this shape, including a fake built purely for tests.
 */
export interface OcrAdapter {
  /**
   * The adapter's own identity, folded into the calling connector's
   * `parseOptionsDigest` (alongside its own options) so that configuring,
   * swapping, or removing an adapter changes the connector's effective
   * fingerprint — the same reason `Connector.parser` exists, applied to an
   * adapter instead of a connector.
   */
  readonly name: string;

  /**
   * The adapter's own version, folded into the calling connector's
   * `parseOptionsDigest` the same way `name` is.
   */
  readonly version: string;

  /**
   * Recovers whatever `request` names.
   *
   * Never expected to reject for an ordinary recognition failure — an
   * adapter that cannot process a page reports it via `OcrResult.diagnostics`
   * instead of an exception, the same posture `Connector.read` documents for
   * itself. A calling connector treats any rejection here as this adapter's
   * own failure, not a reason to fail the whole document: the pages it named
   * stay `ocr_required`, exactly as if no adapter had been configured at
   * all. `Promise`-returning (unlike the Python twin's plain method) since a
   * real adapter is expected to call out to an external engine.
   */
  recognize(request: OcrRequest): Promise<OcrResult>;
}
