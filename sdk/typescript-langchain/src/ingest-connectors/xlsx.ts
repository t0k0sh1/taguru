/**
 * The XLSX connector (taguru ADR 0061, issue #1115): `.xlsx`/`.xlsm`
 * workbooks into `ConnectorDocument`. The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors.xlsx` module; both read the shared
 * fixture `tests/fixtures/xlsx/cases.json`.
 *
 * The workbook's OOXML is read directly (fflate + fast-xml-parser, the same
 * optional dependencies the DOCX/PPTX connectors use), elements and
 * attributes matched by local name, so a Strict-conformance workbook reads
 * the same. Each worksheet is cut into blocks at blank rows; each block
 * becomes one table paragraph (`| a | b |` rows) carrying a `sheet` locator
 * naming its range (`売上!A1:F30`), and a sheet's first block starts a
 * section named after the sheet. Values are copied verbatim from the file,
 * except that a date-formatted number becomes an ISO date. Each chart, on a
 * worksheet or a chartsheet, becomes one paragraph in ADR 0059's format
 * (read by `chart.ts`), its `sheet` locator naming the cells it is drawn
 * over; a shape's text becomes paragraphs under the same kind of locator,
 * and the arrowed connectors glued to two steps in a drawing become one
 * `| Step | Next step |` paragraph after the drawing's shapes and charts
 * (ADR 0064, read by `flow.ts`).
 * Hidden sheets, and hidden rows and columns that hold values, are not
 * read and are named in `partial_extraction`, as are formulas with no cached
 * result and charts or drawings that cannot be read.
 */

import type { Locator } from "taguru";

import { MAX_PASSAGE_BYTES } from "../extract.js";
import type { Connector } from "./protocol.js";
import {
  byteLen,
  checkXmlDepth,
  DecompressedSizeExceededError,
  escapePipes,
  MAX_NESTED_TAGS,
  sanitizeParagraphText,
  tableRow,
  unzipWithinCap,
} from "./structure.js";
import { checkSourceId, fileSourceId } from "./sources.js";
import {
  ConnectorDocument,
  ConnectorMetadata,
  Diagnostic,
  type DiagnosticCode,
  FingerprintInputs,
  LocatorEntry,
  MAX_LOCATOR_VALUE_BYTES,
  MAX_SECTION_BYTES,
  optionsDigest,
  SectionEntry,
} from "./document.js";
import { canonicalNames } from "./xml-names.js";
import { resolveReferences } from "./xml-references.js";
import { type ChartText, DEFAULT_MAX_CHART_ROWS, chartText } from "./chart.js";
import { flowText } from "./flow.js";

export const PARSER_NAME = "taguru-xlsx-connector";
// 1.1.0: numeric character references (`&#26376;`) are decoded, as the
// Python twin decodes them, and a part holding a reference XML forbids (an
// undefined entity such as `&nbsp;`, or `&#0;`) is corrupt (issue #1152).
// 1.2.0: a worksheet's shapes are read for their text (ADR 0064 §2.1).
// 1.3.0: connectors glued to two steps become a flow paragraph (ADR 0064).
// 1.4.0: a part reads up to 256 elements deep, as the Python twin reads it
// (issue #1164).
export const PARSER_VERSION = "1.4.0";

const CONTENT_TYPES: ReadonlyMap<string, string> = new Map([
  [".xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
  [".xlsm", "application/vnd.ms-excel.sheet.macroEnabled.12"],
]);
const WORKBOOK_CONTENT_TYPES: ReadonlySet<string> = new Set([
  "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
  "application/vnd.ms-excel.sheet.macroenabled.main+xml",
]);

// Same caps as the Python twin: the raw file, then its parts as really
// decompressed (a zip bomb passes the first and not the second).
const DEFAULT_MAX_FILE_BYTES = 64 * 1024 * 1024;
const DEFAULT_MAX_DECOMPRESSED_BYTES = 256 * 1024 * 1024;

// MS-OFFCRYPTO password-protected Office files are OLE2/CFB containers.
const OLE2_MAGIC = [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];

// Relationship types end the same way in Transitional and Strict packages.
const OFFICE_DOCUMENT = "/officeDocument";
const CORE_PROPERTIES = "/metadata/core-properties";
const WORKSHEET = "/worksheet";
const CHARTSHEET = "/chartsheet";
const SHARED_STRINGS = "/sharedStrings";
const STYLES = "/styles";
const DRAWING = "/drawing";
const CHART = "/chart";
const CHART_EX = "/chartEx";

// A drawing's chart references (ADR 0061 §2.9), matched by namespace as
// `canonicalNames` writes them: the chart namespace (Transitional, or
// Strict, which has no canonical prefix) is read, the newer chartEx one is
// named. Of an `mc:AlternateContent`, only the first `mc:Choice` is entered,
// or its `mc:Fallback` when it has none (ADR 0064 §2.1).
const C_CHARTS: ReadonlySet<string> = new Set([
  "c:chart",
  "{http://purl.oclc.org/ooxml/drawingml/chart}chart",
]);
const CX_CHART = "{http://schemas.microsoft.com/office/drawing/2014/chartex}chart";
const MC = "{http://schemas.openxmlformats.org/markup-compatibility/2006}";
const MC_ALTERNATE = `${MC}AlternateContent`;
const MC_CHOICE = `${MC}Choice`;
const MC_FALLBACK = `${MC}Fallback`;
const ANCHORS: ReadonlySet<string> = new Set(["twoCellAnchor", "oneCellAnchor", "absoluteAnchor"]);
// A drawing's shapes (ADR 0064 §2.1), in the Transitional or the Strict
// spreadsheet-drawing namespace, as `canonicalNames` writes them.
const SHAPES: ReadonlySet<string> = new Set([
  "{http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing}sp",
  "{http://purl.oclc.org/ooxml/drawingml/spreadsheetDrawing}sp",
]);

// Excel's own grid: a hidden-column range is clamped to it, so a few bytes
// of `<col max="2000000000">` cannot demand billions of entries.
const LAST_COLUMN = 16384;
const LAST_ROW = 1048576;
// The encodings an OOXML part may declare; any other is refused, so both
// twins read the same characters.
const XML_ENCODINGS: ReadonlySet<string> = new Set(["utf-8", "utf8", "utf-16"]);
const DECLARED_ENCODING_RE = /^﻿?\s*<\?xml[^>]*?encoding\s*=\s*["']([^"']*)["']/;
// A sheet name Excel quotes even without special characters: one that
// starts with a digit, or reads as an A1 or R1C1 cell reference.
const A1_LIKE_RE = /^[A-Za-z]{1,3}[0-9]+$/;
const R1C1_LIKE_RE = /^([Rr][0-9]*)?([Cc][0-9]*)?$/;
const LONE_SURROGATE_RE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g;

// What may come before a document's root element besides a DTD: white
// space, the XML declaration and other processing instructions, comments.
const PROLOG_ITEM_RE = /\s+|<\?[\s\S]*?\?>|<!--[\s\S]*?-->/y;
const ESCAPE_RE = /_x([0-9A-Fa-f]{4})_/g;
const CELL_REF_RE = /^\$?([A-Za-z]{1,3})\$?([0-9]+)$/;
const NUMBER_RE = /^-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?$/;
const DIGITS_RE = /^[0-9]+$/;

// ADR 0061 §2.8.2: the built-in number formats that are dates or times.
const BUILTIN_DATE_ONLY: ReadonlySet<number> = new Set([
  14, 15, 16, 17, 27, 28, 29, 30, 31, 34, 35, 36, 50, 51, 52, 53, 54, 55, 56, 57, 58,
]);
const BUILTIN_TIME_ONLY: ReadonlySet<number> = new Set([18, 19, 20, 21, 32, 33, 45, 46, 47]);
const BUILTIN_DATE_AND_TIME: ReadonlySet<number> = new Set([22]);
const FORMAT_NOISE_RE = /"[^"]*"|\\.|\[[^\]]*\]|[Ee][+-]|[_*]./g;

const SECONDS_PER_DAY = 86400;
const MS_PER_DAY = 86400 * 1000;
const LAST_DATE_MS = Date.UTC(9999, 11, 31);

/** The package is not a workbook this connector can read. */
class CorruptError extends Error {}

/** The text being built has passed the passage cap. */
class TooLargeError extends Error {}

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

/** Whether the document's prolog holds a `<!DOCTYPE`. A DTD may stand only
 * there, so the same characters inside a comment, a CDATA section or a
 * cell's text are content, not a declaration. */
function declaresDtd(text: string): boolean {
  let position = text.startsWith("﻿") ? 1 : 0;
  for (;;) {
    PROLOG_ITEM_RE.lastIndex = position;
    if (PROLOG_ITEM_RE.exec(text) === null) {
      break;
    }
    position = PROLOG_ITEM_RE.lastIndex;
  }
  return text.slice(position, position + 9).toUpperCase() === "<!DOCTYPE";
}

interface DateKind {
  hasDate: boolean;
  hasTime: boolean;
}

// -- preserveOrder XML nodes, matched by local name -------------------------

type XmlNode = Record<string, unknown>;

function isXmlRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** A name's local part, whether written `prefix:local` or, as
 * `canonicalNames` rewrites a namespace it has no prefix for,
 * `{uri}local`. */
function localName(name: string): string {
  const brace = name.lastIndexOf("}");
  const unbraced = brace < 0 ? name : name.slice(brace + 1);
  const colon = unbraced.lastIndexOf(":");
  return colon < 0 ? unbraced : unbraced.slice(colon + 1);
}

function tagOf(node: XmlNode): string | null {
  for (const key of Object.keys(node)) {
    if (key !== ":@") {
      return key;
    }
  }
  return null;
}

function localTag(node: XmlNode): string | null {
  const tag = tagOf(node);
  return tag === null || tag === "#text" ? null : localName(tag);
}

function childrenOf(node: XmlNode): XmlNode[] {
  const tag = tagOf(node);
  if (tag === null) {
    return [];
  }
  const value = node[tag];
  return Array.isArray(value) ? (value as XmlNode[]) : [];
}

function childrenNamed(node: XmlNode, name: string): XmlNode[] {
  return childrenOf(node).filter((child) => localTag(child) === name);
}

function childNamed(node: XmlNode, name: string): XmlNode | null {
  return childrenOf(node).find((child) => localTag(child) === name) ?? null;
}

/** An attribute by local name, in whatever namespace (`r:id` is in a
 * different namespace in Strict packages). */
function attribute(node: XmlNode, name: string): string | null {
  const attrs = node[":@"];
  if (!isXmlRecord(attrs)) {
    return null;
  }
  for (const [key, value] of Object.entries(attrs)) {
    if (key.startsWith("@_") && localName(key.slice(2)) === name) {
      return String(value);
    }
  }
  return null;
}

/** The element's own text: its text children joined. */
function textOf(node: XmlNode): string {
  return childrenOf(node)
    .filter((child) => "#text" in child)
    .map((child) => String(child["#text"]))
    .join("");
}

function rootElement(nodes: XmlNode[]): XmlNode {
  const root = nodes.find((node) => localTag(node) !== null && !tagOf(node)!.startsWith("?"));
  if (root === undefined) {
    throw new CorruptError("a part holds no root element");
  }
  return root;
}

function isTrue(value: string | null): boolean {
  return value === "1" || value === "true";
}

function isDigits(value: string | null): value is string {
  return value !== null && DIGITS_RE.test(value);
}

/** A part's XML text: UTF-16 after a UTF-16 byte order mark, UTF-8
 * otherwise. Invalid bytes throw (so the part is corrupt), as the Python
 * twin's XML parser refuses them. */
function decodeXml(bytes: Uint8Array): string {
  if (bytes[0] === 0xff && bytes[1] === 0xfe) {
    return new TextDecoder("utf-16le", { fatal: true }).decode(bytes);
  }
  if (bytes[0] === 0xfe && bytes[1] === 0xff) {
    return new TextDecoder("utf-16be", { fatal: true }).decode(bytes);
  }
  return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
}

// -- the package -------------------------------------------------------------

interface OoxmlDeps {
  Unzip: typeof import("fflate").Unzip;
  UnzipInflate: typeof import("fflate").UnzipInflate;
  XMLParser: typeof import("fast-xml-parser").XMLParser;
  XMLValidator: typeof import("fast-xml-parser").XMLValidator;
}

/** Loads the optional OOXML deps only when a workbook is about to be read,
 * as the DOCX/PPTX connectors do. */
async function loadOoxmlDeps(): Promise<OoxmlDeps> {
  try {
    const [{ Unzip, UnzipInflate }, { XMLParser, XMLValidator }] = await Promise.all([
      import("fflate"),
      import("fast-xml-parser"),
    ]);
    return { Unzip, UnzipInflate, XMLParser, XMLValidator };
  } catch (error) {
    throw new Error(
      "XlsxConnector requires fflate and fast-xml-parser — install with " +
        "npm install fflate fast-xml-parser",
      { cause: error },
    );
  }
}

function dirname(part: string): string {
  const slash = part.lastIndexOf("/");
  return slash < 0 ? "" : part.slice(0, slash);
}

function basename(part: string): string {
  return part.slice(part.lastIndexOf("/") + 1);
}

/** `posixpath.normpath(posixpath.join(directory, target))`, as the Python
 * twin resolves a relative target. */
function joinNormalized(directory: string, target: string): string {
  const segments: string[] = [];
  let leadingUps = 0;
  for (const segment of `${directory}/${target}`.split("/")) {
    if (segment === "" || segment === ".") {
      continue;
    }
    if (segment === "..") {
      if (segments.length > 0) {
        segments.pop();
      } else {
        leadingUps += 1;
      }
      continue;
    }
    segments.push(segment);
  }
  const joined = [...Array<string>(leadingUps).fill(".."), ...segments].join("/");
  return joined === "" ? "." : joined;
}

interface Relationship {
  id: string;
  type: string;
  target: string;
}

class Package {
  private readonly names: Map<string, string>;
  private readonly parsed = new Map<string, XmlNode[]>();

  constructor(
    private readonly deps: OoxmlDeps,
    private readonly entries: Record<string, Uint8Array>,
  ) {
    this.names = new Map(Object.keys(entries).map((name) => [name.toLowerCase(), name]));
  }

  has(part: string): boolean {
    return this.names.has(part.toLowerCase());
  }

  read(part: string): Uint8Array {
    const name = this.names.get(part.toLowerCase());
    if (name === undefined) {
      throw new CorruptError(`missing part ${part}`);
    }
    return this.entries[name]!;
  }

  xml(part: string): XmlNode {
    return rootElement(this.nodes(part));
  }

  /** The part's parsed nodes, prolog included, as `chartText` takes them. */
  nodes(part: string): XmlNode[] {
    const cached = this.parsed.get(part.toLowerCase());
    if (cached !== undefined) {
      return cached;
    }
    const text = decodeXml(this.read(part));
    if (declaresDtd(text)) {
      throw new CorruptError(`part ${part} declares a DTD`);
    }
    const declared = DECLARED_ENCODING_RE.exec(text);
    if (declared !== null && !XML_ENCODINGS.has(declared[1]!.toLowerCase())) {
      throw new CorruptError(`part ${part} declares encoding ${JSON.stringify(declared[1])}`);
    }
    const validation = this.deps.XMLValidator.validate(text);
    if (validation !== true) {
      throw new CorruptError(`part ${part} is not well-formed XML: ${validation.err.msg}`);
    }
    // Numeric references (`&#26376;`) are decoded here, and the ones XML
    // forbids refused, as the Python twin's parser does (issue #1152).
    const resolved = resolveReferences(text);
    if ("error" in resolved) {
      throw new CorruptError(`part ${part} is not well-formed XML: ${resolved.error}`);
    }
    const parser = new this.deps.XMLParser({
      preserveOrder: true,
    maxNestedTags: MAX_NESTED_TAGS,
      ignoreAttributes: false,
      attributeNamePrefix: "@_",
      trimValues: false,
      ignoreDeclaration: true,
      // A value stays the string the part holds: "1" must not become 1.
      parseTagValue: false,
      parseAttributeValue: false,
    });
    // Resolving every prefix refuses an unbound one (and an attribute given
    // twice in one namespace), as the Python twin's namespace-aware parser
    // does; names stay matched by local part below.
    const parsed = parser.parse(resolved.text) as XmlNode[];
    checkXmlDepth(parsed);
    const nodes = canonicalNames(parsed);
    rootElement(nodes);
    this.parsed.set(part.toLowerCase(), nodes);
    return nodes;
  }

  /** Each internal relationship of `part` (`""` for the package), in
   * document order. */
  relationships(part: string): Relationship[] {
    const directory = dirname(part);
    const rels = part === "" ? "_rels/.rels" : `${directory === "" ? "" : `${directory}/`}_rels/${basename(part)}.rels`;
    if (!this.has(rels)) {
      return [];
    }
    const result: Relationship[] = [];
    for (const relationship of childrenOf(this.xml(rels))) {
      if (localTag(relationship) !== "Relationship") {
        continue;
      }
      if ((attribute(relationship, "TargetMode") ?? "").toLowerCase() === "external") {
        continue;
      }
      const target = attribute(relationship, "Target") ?? "";
      result.push({
        id: attribute(relationship, "Id") ?? "",
        type: attribute(relationship, "Type") ?? "",
        target: target.startsWith("/") ? target.slice(1) : joinNormalized(directory, target),
      });
    }
    return result;
  }

  /** The part's content type: its Override, else its extension's Default,
   * matched case-insensitively, the last entry winning. */
  contentType(part: string): string | null {
    const root = this.xml("[Content_Types].xml");
    const name = basename(part);
    const dot = name.lastIndexOf(".");
    const extension = dot <= 0 ? "" : name.slice(dot + 1).toLowerCase();
    let found: string | null = null;
    for (const entry of childrenOf(root)) {
      if (
        localTag(entry) === "Default" &&
        (attribute(entry, "Extension") ?? "").toLowerCase() === extension
      ) {
        found = attribute(entry, "ContentType");
      }
    }
    for (const entry of childrenOf(root)) {
      if (
        localTag(entry) === "Override" &&
        (attribute(entry, "PartName") ?? "").replace(/^\/+/, "").toLowerCase() ===
          part.toLowerCase()
      ) {
        found = attribute(entry, "ContentType");
      }
    }
    return found;
  }
}

// -- values ------------------------------------------------------------------

/** OOXML's `_xHHHH_` escapes decoded. An escaped surrogate pair joins into
 * its one character and a lone surrogate becomes U+FFFD, as the Python twin
 * makes it. */
function decodeEscapes(text: string): string {
  return text
    .replace(ESCAPE_RE, (_match, hex: string) => String.fromCharCode(Number.parseInt(hex, 16)))
    .replace(LONE_SURROGATE_RE, "�");
}

/** A shared or inline string's text: its runs in order, the phonetic guide
 * (`rPh`) left out. */
function stringItem(item: XmlNode): string {
  const parts: string[] = [];
  for (const child of childrenOf(item)) {
    const name = localTag(child);
    if (name === "t") {
      parts.push(textOf(child));
    } else if (name === "r") {
      const text = childNamed(child, "t");
      if (text !== null) {
        parts.push(textOf(text));
      }
    }
  }
  return decodeEscapes(parts.join(""));
}

function columnNumber(letters: string): number {
  let number = 0;
  for (const letter of letters.toUpperCase()) {
    number = number * 26 + (letter.charCodeAt(0) - 64);
  }
  return number;
}

function columnLetters(number: number): string {
  let letters = "";
  let rest = number;
  while (rest > 0) {
    const remainder = (rest - 1) % 26;
    letters = String.fromCharCode(65 + remainder) + letters;
    rest = Math.floor((rest - 1) / 26);
  }
  return letters;
}

/** ADR 0061 §2.8.1–2: whether a custom format code is a date or time
 * format, and which parts it writes. */
function formatKind(code: string): DateKind | null {
  if (code.trim().toLowerCase() === "general") {
    return null;
  }
  const letters = code.replace(FORMAT_NOISE_RE, "").toLowerCase();
  const hasY = letters.includes("y");
  const hasM = letters.includes("m");
  const hasD = letters.includes("d");
  const hasH = letters.includes("h");
  const hasS = letters.includes("s");
  if (!(hasY || hasM || hasD || hasH || hasS)) {
    return null;
  }
  const hasTime = hasH || hasS;
  return { hasDate: hasY || hasD || (hasM && !hasTime), hasTime };
}

function builtinKind(formatId: number): DateKind | null {
  if (BUILTIN_DATE_ONLY.has(formatId)) {
    return { hasDate: true, hasTime: false };
  }
  if (BUILTIN_TIME_ONLY.has(formatId)) {
    return { hasDate: false, hasTime: true };
  }
  if (BUILTIN_DATE_AND_TIME.has(formatId)) {
    return { hasDate: true, hasTime: true };
  }
  return null;
}

function pad2(value: number): string {
  return String(value).padStart(2, "0");
}

function dayFrom(epochMs: number, days: number): string | null {
  const ms = epochMs + days * MS_PER_DAY;
  if (ms > LAST_DATE_MS) {
    return null;
  }
  return new Date(ms).toISOString().slice(0, 10);
}

/** ADR 0061 §2.8.3–5: a date serial as ISO text, or `raw` when it is not
 * one this connector writes as a date. */
function dateText(raw: string, kind: DateKind, date1904: boolean): string {
  if (!NUMBER_RE.test(raw)) {
    return raw;
  }
  const serial = Number(raw);
  if (!Number.isFinite(serial) || serial < 0) {
    return raw;
  }
  let days = Math.floor(serial);
  let seconds = Math.floor((serial - days) * SECONDS_PER_DAY + 0.5);
  if (seconds >= SECONDS_PER_DAY) {
    days += 1;
    seconds -= SECONDS_PER_DAY;
  }
  if (!kind.hasDate && days >= 1) {
    return raw;
  }
  const clock = `${pad2(Math.floor(seconds / 3600))}:${pad2(Math.floor(seconds / 60) % 60)}:${pad2(seconds % 60)}`;
  if (!kind.hasDate) {
    return clock;
  }
  let dayText: string | null;
  if (date1904) {
    dayText = dayFrom(Date.UTC(1904, 0, 1), days);
  } else if (days === 60) {
    dayText = "1900-02-29";
  } else if (days < 60) {
    dayText = dayFrom(Date.UTC(1899, 11, 31), days);
  } else {
    dayText = dayFrom(Date.UTC(1899, 11, 30), days);
  }
  if (dayText === null) {
    return raw;
  }
  return kind.hasTime ? `${dayText} ${clock}` : dayText;
}

/** ADR 0061 §2.7.6: a line break becomes a space and `|` becomes `\|`, so a
 * cell never reads as more rows or columns; spaces and tabs at the edges are
 * trimmed. Backslashes standing right before a `|` are doubled first, so the
 * cell's own `\|` cannot leave the pipe bare (ADR 0060's table rule reads a
 * backslash as escaping the next character). */
function cellText(text: string): string {
  return escapePipes(text.replace(/\r\n|\r|\n/g, " ")).replace(/^[ \t]+|[ \t]+$/g, "");
}

class Styles {
  readonly dateKinds: (DateKind | null)[] = [];

  kind(style: string | null): DateKind | null {
    if (!isDigits(style)) {
      return null;
    }
    return this.dateKinds[Number(style)] ?? null;
  }
}

function readStyles(root: XmlNode): Styles {
  const custom = new Map<number, string>();
  const formats = childNamed(root, "numFmts");
  if (formats !== null) {
    for (const entry of childrenNamed(formats, "numFmt")) {
      const customId = attribute(entry, "numFmtId") ?? "";
      if (isDigits(customId)) {
        custom.set(Number(customId), attribute(entry, "formatCode") ?? "");
      }
    }
  }
  const styles = new Styles();
  const cellFormats = childNamed(root, "cellXfs");
  if (cellFormats !== null) {
    for (const entry of childrenNamed(cellFormats, "xf")) {
      const formatIdText = attribute(entry, "numFmtId") ?? "0";
      if (!isDigits(formatIdText)) {
        styles.dateKinds.push(null);
        continue;
      }
      const formatId = Number(formatIdText);
      const code = custom.get(formatId);
      styles.dateKinds.push(code !== undefined ? formatKind(code) : builtinKind(formatId));
    }
  }
  return styles;
}

// -- sheets ------------------------------------------------------------------

/** One worksheet's visible values and what was left out of it. */
class Sheet {
  readonly cells = new Map<number, Map<number, string>>();
  hiddenRows = new Set<number>();
  hiddenColumns = new Set<number>();
  readonly hiddenRowValues = new Set<number>();
  readonly hiddenColumnValues = new Set<number>();
  // Visible rows whose only values sit in hidden columns: no output of
  // their own, but not blank either, so they never cut a block.
  readonly occupiedRows = new Set<number>();
  uncachedFormulas = 0;
}

function hiddenColumnsOf(root: XmlNode): Set<number> {
  const hidden = new Set<number>();
  for (const columns of childrenNamed(root, "cols")) {
    for (const column of childrenNamed(columns, "col")) {
      if (!isTrue(attribute(column, "hidden"))) {
        continue;
      }
      const low = attribute(column, "min");
      const high = attribute(column, "max");
      if (isDigits(low) && isDigits(high)) {
        const last = Math.min(Number(high), LAST_COLUMN);
        for (let index = Math.max(Number(low), 1); index <= last; index += 1) {
          hidden.add(index);
        }
      }
    }
  }
  return hidden;
}

function readSheet(root: XmlNode, shared: string[], styles: Styles, date1904: boolean): Sheet {
  const sheet = new Sheet();
  sheet.hiddenColumns = hiddenColumnsOf(root);
  const data = childNamed(root, "sheetData");
  if (data === null) {
    return sheet;
  }
  let rowNumber = 0;
  for (const row of childrenNamed(data, "row")) {
    const rowRef = attribute(row, "r");
    rowNumber = isDigits(rowRef) && rowRef !== "" ? Number(rowRef) : rowNumber + 1;
    const rowHidden = isTrue(attribute(row, "hidden"));
    if (rowHidden) {
      sheet.hiddenRows.add(rowNumber);
    }
    let column = 0;
    for (const cell of childrenNamed(row, "c")) {
      const reference = CELL_REF_RE.exec(attribute(cell, "r") ?? "");
      column = reference !== null ? columnNumber(reference[1]!) : column + 1;
      const value = cellValue(cell, shared, styles, date1904, sheet);
      if (value === "") {
        continue;
      }
      if (rowHidden) {
        sheet.hiddenRowValues.add(rowNumber);
        continue;
      }
      if (sheet.hiddenColumns.has(column)) {
        sheet.hiddenColumnValues.add(column);
        sheet.occupiedRows.add(rowNumber);
        continue;
      }
      let cells = sheet.cells.get(rowNumber);
      if (cells === undefined) {
        cells = new Map();
        sheet.cells.set(rowNumber, cells);
      }
      cells.set(column, value);
    }
  }
  return sheet;
}

function cellValue(
  cell: XmlNode,
  shared: string[],
  styles: Styles,
  date1904: boolean,
  sheet: Sheet,
): string {
  const kind = attribute(cell, "t") ?? "n";
  const valueElement = childNamed(cell, "v");
  // An empty `<v></v>` (how openpyxl writes an uncomputed formula) is no
  // value at all, as ElementTree reads it in the Python twin.
  const valueText = valueElement !== null ? textOf(valueElement) : "";
  const raw = valueText === "" ? null : valueText;
  if (kind === "inlineStr") {
    const inline = childNamed(cell, "is");
    return inline !== null ? cellText(stringItem(inline)) : "";
  }
  if (raw === null) {
    // An empty `<v></v>` under a string result is a cached empty string
    // (`=IF(…,"")`); with no `<v>`, or an empty one otherwise (how openpyxl
    // leaves an uncomputed formula), nothing is cached.
    const cachedEmpty = valueElement !== null && kind === "str";
    if (!cachedEmpty && childNamed(cell, "f") !== null) {
      sheet.uncachedFormulas += 1;
    }
    return "";
  }
  let text: string;
  if (kind === "s") {
    if (!isDigits(raw) || Number(raw) >= shared.length) {
      throw new CorruptError(`shared string index ${JSON.stringify(raw)} out of range`);
    }
    // Already cell text (see `readWorkbook`): every cell that references it
    // shares the one string, never a copy of its own.
    return shared[Number(raw)]!;
  }
  if (kind === "b") {
    text = raw === "1" ? "TRUE" : "FALSE";
  } else if (kind === "str" || kind === "e" || kind === "d") {
    text = kind === "str" ? decodeEscapes(raw) : raw;
  } else {
    // An absent `s` is style 0, the workbook's first cell format.
    const dateKind = styles.kind(attribute(cell, "s") ?? "0");
    text = dateKind !== null ? dateText(raw, dateKind, date1904) : raw;
  }
  return cellText(text);
}

/** The sheet name as an A1 reference writes it: in single quotes, a quote
 * inside it doubled, when it holds an ASCII character other than a letter,
 * digit, `_` or `.`, starts with a digit, is empty, or reads as a cell
 * reference itself (`A1`, `R1C1`). */
function quotedSheet(name: string): string {
  const plain =
    [...name].every((char) => char.codePointAt(0)! > 0x7f || /[A-Za-z0-9_.]/.test(char)) &&
    !/^[0-9]/.test(name) &&
    !A1_LIKE_RE.test(name) &&
    !R1C1_LIKE_RE.test(name);
  return plain ? name : `'${name.replace(/'/g, "''")}'`;
}

/** How many of the sorted `values` lie strictly between `low` and `high`. */
function countBetween(values: readonly number[], low: number, high: number): number {
  const firstAtOrAbove = (target: number): number => {
    let start = 0;
    let end = values.length;
    while (start < end) {
      const middle = (start + end) >>> 1;
      if (values[middle]! < target) {
        start = middle + 1;
      } else {
        end = middle;
      }
    }
    return start;
  };
  return firstAtOrAbove(high) - firstAtOrAbove(low + 1);
}

/** ADR 0061 §2.4: the visible rows holding a value, cut where a visible row
 * between two of them is missing or empty. */
function blocksOf(sheet: Sheet): number[][] {
  // A row between two of them keeps them together when it is hidden or holds
  // values only in hidden columns. Counted, never walked, so a gap of a
  // billion row numbers costs nothing.
  const transparent = [...new Set([...sheet.hiddenRows, ...sheet.occupiedRows])].sort(
    (a, b) => a - b,
  );
  const blocks: number[][] = [];
  let previous: number | null = null;
  for (const row of [...sheet.cells.keys()].sort((a, b) => a - b)) {
    const joined =
      previous !== null && countBetween(transparent, previous, row) === row - previous - 1;
    if (joined) {
      blocks[blocks.length - 1]!.push(row);
    } else {
      blocks.push([row]);
    }
    previous = row;
  }
  return blocks;
}

interface Workbook {
  paragraphs: string[];
  locators: LocatorEntry[];
  sections: SectionEntry[];
  skipped: string[];
  // UTF-8 bytes of the cell and shape paragraphs joined by blank lines,
  // kept as they are built so a sparse sheet's empty cells never grow past
  // the passage cap. Charts are not counted here: they are left out, not
  // refused, when the text is over the cap (ADR 0061 §2.9).
  textBytes: number;
  countedParagraphs: number;
  // Each chart or flow paragraph's index and its label (`売上: chart 1`,
  // `業務: flow 1`): the paragraphs left out over the passage cap.
  charts: [number, string][];
  // The sheet (its position in the workbook) each paragraph came from, so a
  // section whose paragraph is left out moves to the sheet's next one.
  paragraphSheets: number[];
  sheet: number;
}

/** Appends one paragraph under the sheet's `sheet` locator (the range, or
 * the sheet alone when `reference` is null) and, for the sheet's first
 * paragraph, its section. */
function addParagraph(
  workbook: Workbook,
  name: string,
  text: string,
  reference: string | null,
  first: boolean,
): number {
  const index = workbook.paragraphs.length;
  workbook.paragraphs.push(text);
  workbook.paragraphSheets.push(workbook.sheet);
  const value = reference === null ? quotedSheet(name) : `${quotedSheet(name)}!${reference}`;
  // A name too long for either cap loses that marker, never the text.
  if (byteLen(value) <= MAX_LOCATOR_VALUE_BYTES) {
    const locator: Locator = { kind: "sheet", value };
    workbook.locators.push(new LocatorEntry({ paragraph: index, locator }));
  }
  if (first && name !== "" && byteLen(name) <= MAX_SECTION_BYTES) {
    workbook.sections.push(new SectionEntry({ paragraph: index, section: name }));
  }
  return index;
}

function rangeReference(left: number, top: number, right: number, bottom: number): string {
  const start = `${columnLetters(left)}${top}`;
  const end = `${columnLetters(right)}${bottom}`;
  return start === end ? start : `${start}:${end}`;
}

/** A drawing anchor's `xdr:from`/`xdr:to` as a 1-based [column, row], or
 * null when it does not name a cell of the grid. */
function anchorCell(marker: XmlNode | null): [number, number] | null {
  if (marker === null) {
    return null;
  }
  const column = childNamed(marker, "col");
  const row = childNamed(marker, "row");
  const columnText = column !== null ? textOf(column).replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "") : "";
  const rowText = row !== null ? textOf(row).replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "") : "";
  if (!isDigits(columnText) || !isDigits(rowText)) {
    return null;
  }
  // Leading zeros dropped first, as the Python twin's `int` reads them; a
  // digit string still longer than any grid index is past the grid's edge
  // whatever its value, and is never turned into an inexact number.
  const columnDigits = columnText.replace(/^0+(?=[0-9])/, "");
  const rowDigits = rowText.replace(/^0+(?=[0-9])/, "");
  if (columnDigits.length > 7 || rowDigits.length > 8) {
    return null;
  }
  const columnNumber = Number(columnDigits) + 1;
  const rowNumber = Number(rowDigits) + 1;
  if (columnNumber > LAST_COLUMN || rowNumber > LAST_ROW) {
    return null;
  }
  return [columnNumber, rowNumber];
}

/** ADR 0061 §2.9: the cells a chart is anchored over (`C1:I16`), its
 * top-left cell for a one-cell anchor, null for an absolute anchor or one
 * that names no cell of the grid. */
function anchorReference(anchor: XmlNode | null): string | null {
  if (anchor === null) {
    return null;
  }
  const kind = localTag(anchor);
  if (kind !== "twoCellAnchor" && kind !== "oneCellAnchor") {
    return null;
  }
  const start = anchorCell(childNamed(anchor, "from"));
  if (start === null) {
    return null;
  }
  const end = kind === "twoCellAnchor" ? anchorCell(childNamed(anchor, "to")) : start;
  if (end === null) {
    return null;
  }
  return rangeReference(
    Math.min(start[0], end[0]),
    Math.min(start[1], end[1]),
    Math.max(start[0], end[0]),
    Math.max(start[1], end[1]),
  );
}

/** Whether a shape or a group is hidden in its drawing: its non-visual
 * properties' `cNvPr hidden`. */
function isHidden(shape: XmlNode): boolean {
  for (const child of childrenOf(shape)) {
    const name = localTag(child);
    if (name !== null && name.startsWith("nv")) {
      const properties = childNamed(child, "cNvPr");
      return properties !== null && isTrue(attribute(properties, "hidden"));
    }
  }
  return false;
}

/** Every chart reference (`c:chart`, or a newer `cx:chart`) and every shape
 * (`xdr:sp`) in a drawing, in document order, each with the anchor it sits
 * in and whether it is a hidden shape or inside a hidden group (ADR 0061
 * §2.9, ADR 0064 §2.1). Group shapes are entered; of an
 * `mc:AlternateContent`, only its first `mc:Choice` is, or its `mc:Fallback`
 * when it has no choice, as Office picks one alternative. Walked with a
 * stack, so nesting depth costs no recursion. */
function drawingItems(drawing: XmlNode): [XmlNode, XmlNode | null, boolean][] {
  const found: [XmlNode, XmlNode | null, boolean][] = [];
  const stack: [XmlNode, XmlNode | null, boolean][] = childrenOf(drawing)
    .map((child): [XmlNode, XmlNode | null, boolean] => [child, null, false])
    .reverse();
  while (stack.length > 0) {
    const [element, enclosing, hiddenAbove] = stack.pop()!;
    const tag = tagOf(element);
    if (tag === null || tag === "#text") {
      continue;
    }
    if (SHAPES.has(tag)) {
      found.push([element, enclosing, hiddenAbove || isHidden(element)]);
      continue;
    }
    if (C_CHARTS.has(tag) || tag === CX_CHART) {
      found.push([element, enclosing, hiddenAbove]);
      continue;
    }
    if (tag === MC_ALTERNATE) {
      const alternatives = childrenOf(element);
      const chosen =
        alternatives.find((child) => tagOf(child) === MC_CHOICE) ??
        alternatives.find((child) => tagOf(child) === MC_FALLBACK);
      const children = chosen !== undefined ? childrenOf(chosen) : [];
      for (let index = children.length - 1; index >= 0; index -= 1) {
        stack.push([children[index]!, enclosing, hiddenAbove]);
      }
      continue;
    }
    const name = localName(tag);
    const anchor = ANCHORS.has(name) ? element : enclosing;
    const hidden = hiddenAbove || (name === "grpSp" && isHidden(element));
    const children = childrenOf(element);
    for (let index = children.length - 1; index >= 0; index -= 1) {
      stack.push([children[index]!, anchor, hidden]);
    }
  }
  return found;
}

/** ADR 0064 §2.1: a shape's text as one paragraph, its `a:p` one line each,
 * a line holding its runs' and fields' text in order and a line break
 * (`a:br`) as a line break; empty lines are dropped. */
function shapeText(shape: XmlNode): string {
  const body = childNamed(shape, "txBody");
  let text = "";
  for (const paragraph of body !== null ? childrenNamed(body, "p") : []) {
    for (const child of childrenOf(paragraph)) {
      const name = localTag(child);
      if (name === "r" || name === "fld") {
        const run = childNamed(child, "t");
        text += run !== null ? textOf(run) : "";
      } else if (name === "br") {
        text += "\n";
      }
    }
    text += "\n";
  }
  return sanitizeParagraphText(text);
}

/** Adds a counted paragraph's bytes (and the blank line before it) to the
 * workbook's text, refusing the workbook once it passes the passage cap
 * (ADR 0061 §2.5, ADR 0064 §2.1). */
function countText(workbook: Workbook, text: string): void {
  const used =
    workbook.textBytes + (workbook.countedParagraphs > 0 ? 2 : 0) + byteLen(text);
  if (used > MAX_PASSAGE_BYTES) {
    throw new TooLargeError();
  }
  workbook.textBytes = used;
  workbook.countedParagraphs += 1;
}

/** A sheet's drawings, after its blocks, in document order: each shape's
 * text as a paragraph (ADR 0064 §2.1), with `extractFlows` each drawing's
 * flow steps as one paragraph after its shapes and charts (ADR 0064 §2.5),
 * and, with `extractCharts`, each chart
 * as one paragraph in ADR 0059's format (ADR 0061 §2.9). A chart that
 * cannot be read, holds no data, or is cut is named, as is a drawing that
 * does not parse; the rest of the workbook is read. */
function addDrawings(
  workbook: Workbook,
  pkg: Package,
  name: string,
  sheetPart: string,
  chartsheet: boolean,
  firstParagraph: boolean,
  extractCharts: boolean,
  extractFlows: boolean,
  maxChartRows: number,
): void {
  let first = firstParagraph;
  let number = 0;
  let drawings = 0;
  let flows = 0;
  let lines = 0;
  let unread = 0;
  let hiddenShapes = 0;
  let unreadable = false;
  for (const relationship of pkg.relationships(sheetPart)) {
    if (!relationship.type.endsWith(DRAWING) || !pkg.has(relationship.target)) {
      continue;
    }
    drawings += 1;
    // A drawing that does not parse costs its own shapes and charts only:
    // the sheet's cells, its other drawings and later sheets still read.
    const drawingRelationships = new Map<string, Relationship>();
    let items: [XmlNode, XmlNode | null, boolean][];
    try {
      for (const entry of pkg.relationships(relationship.target)) {
        drawingRelationships.set(entry.id, entry);
      }
      items = drawingItems(pkg.xml(relationship.target));
    } catch {
      workbook.skipped.push(`${name}: drawing ${drawings} could not be read`);
      unreadable = true;
      continue;
    }
    for (const [item, anchor, hidden] of items) {
      const reference = chartsheet ? null : anchorReference(anchor);
      if (SHAPES.has(tagOf(item)!)) {
        const text = shapeText(item);
        if (hidden) {
          hiddenShapes += text !== "" ? 1 : 0;
        } else if (text !== "") {
          countText(workbook, text);
          addParagraph(workbook, name, text, reference, first);
          first = false;
        }
        continue;
      }
      if (!extractCharts) {
        continue;
      }
      number += 1;
      const label = `${name}: chart ${number}`;
      if (tagOf(item) === CX_CHART) {
        workbook.skipped.push(`${label} is a newer chart type (chartEx), not read`);
        continue;
      }
      const chartRelationship = drawingRelationships.get(attribute(item, "id") ?? "");
      let chart: ChartText;
      try {
        if (
          chartRelationship === undefined ||
          !chartRelationship.type.endsWith(CHART) ||
          !pkg.has(chartRelationship.target)
        ) {
          throw new Error("no chart part");
        }
        // The workbook's own checks (encoding, DTD, well-formedness) run
        // as the part is parsed; then the shared reader takes its nodes.
        chart = chartText(pkg.nodes(chartRelationship.target), maxChartRows);
      } catch {
        workbook.skipped.push(`${label} could not be read`);
        continue;
      }
      // One paragraph, as a deck's chart is (ADR 0059): a blank line inside,
      // from an empty title paragraph or a value holding one, would split it
      // in two downstream and shift every later locator and section.
      const text = sanitizeParagraphText(chart.text);
      if (text === "") {
        workbook.skipped.push(`${label} has no readable data`);
        continue;
      }
      const index = addParagraph(workbook, name, text, reference, first);
      first = false;
      workbook.charts.push([index, label]);
      if (chart.keptRows < chart.totalRows) {
        workbook.skipped.push(`${label} truncated to ${chart.keptRows} of ${chart.totalRows} rows`);
      }
    }
    if (!extractFlows) {
      continue;
    }
    // The drawing already parsed with the workbook's own checks above.
    const flow = flowText(pkg.nodes(relationship.target), MAX_PASSAGE_BYTES);
    lines += flow.lines;
    unread += flow.unread;
    if (flow.oversized) {
      flows += 1;
      workbook.skipped.push(
        `${name}: flow ${flows} left out: the workbook's text is over the ` +
          `${MAX_PASSAGE_BYTES}-byte passage cap`,
      );
    } else if (flow.text !== "") {
      flows += 1;
      const index = addParagraph(workbook, name, flow.text, null, first);
      first = false;
      workbook.charts.push([index, `${name}: flow ${flows}`]);
    }
  }
  if (unread > 0) {
    workbook.skipped.push(`${name}: ${unread} of ${lines} line(s) not read as flow steps`);
  }
  if (hiddenShapes > 0) {
    workbook.skipped.push(`${name}: ${hiddenShapes} hidden shape(s)`);
  }
  if (chartsheet && number === 0 && !unreadable) {
    workbook.skipped.push(`${name}: chartsheet with no chart`);
  }
}

/** Leaves chart and flow paragraphs out, largest first (the earlier one on a tie),
 * until the workbook's text fits `MAX_PASSAGE_BYTES`, as ADR 0059 §2.6 does
 * for a deck. Each is named; locators and sections are renumbered. The cell
 * and shape paragraphs alone always fit: they were refused while being
 * built otherwise. */
function leaveOutChartsOverThePassageCap(workbook: Workbook): void {
  const sizes = workbook.paragraphs.map((paragraph) => byteLen(paragraph));
  let count = sizes.length;
  let total = sizes.reduce((sum, size) => sum + size, 0) + 2 * Math.max(count - 1, 0);
  const leftOut = new Map<number, string>();
  const bySize = [...workbook.charts].sort(
    ([a], [b]) => sizes[b]! - sizes[a]! || a - b,
  );
  for (const [index, label] of bySize) {
    if (total <= MAX_PASSAGE_BYTES) {
      break;
    }
    leftOut.set(index, label);
    total -= sizes[index]! + (count > 1 ? 2 : 0);
    count -= 1;
  }
  if (leftOut.size === 0) {
    return;
  }
  const newIndex = new Map<number, number>();
  const paragraphs: string[] = [];
  workbook.paragraphs.forEach((paragraph, index) => {
    if (!leftOut.has(index)) {
      newIndex.set(index, paragraphs.length);
      paragraphs.push(paragraph);
    }
  });
  workbook.paragraphs = paragraphs;
  workbook.locators = workbook.locators
    .filter((entry) => newIndex.has(entry.paragraph))
    .map(
      (entry) =>
        new LocatorEntry({ paragraph: newIndex.get(entry.paragraph)!, locator: entry.locator }),
    );
  // A section stays with its sheet: when the paragraph it started at is left
  // out, it starts at the sheet's next remaining paragraph, and is dropped
  // only when none of the sheet's paragraphs remain.
  const sheets = workbook.paragraphSheets;
  const sections: SectionEntry[] = [];
  for (const entry of workbook.sections) {
    let start = entry.paragraph;
    while (start < sheets.length && leftOut.has(start)) {
      start += 1;
    }
    if (start < sheets.length && sheets[start] === sheets[entry.paragraph]) {
      sections.push(new SectionEntry({ paragraph: newIndex.get(start)!, section: entry.section }));
    }
  }
  workbook.sections = sections;
  workbook.paragraphSheets = sheets.filter((_, index) => newIndex.has(index));
  workbook.charts = workbook.charts
    .filter(([index]) => newIndex.has(index))
    .map(([index, label]): [number, string] => [newIndex.get(index)!, label]);
  for (const index of [...leftOut.keys()].sort((a, b) => a - b)) {
    workbook.skipped.push(
      `${leftOut.get(index)!} left out: the workbook's text is over the ${MAX_PASSAGE_BYTES}-byte passage cap`,
    );
  }
}

/** The sheet's blocks as paragraphs; whether it added any. */
function addSheet(workbook: Workbook, name: string, sheet: Sheet): boolean {
  let first = true;
  for (const rows of blocksOf(sheet)) {
    const columns = new Set<number>();
    for (const row of rows) {
      for (const column of sheet.cells.get(row)!.keys()) {
        columns.add(column);
      }
    }
    const sorted = [...columns].sort((a, b) => a - b);
    const low = sorted[0]!;
    const high = sorted[sorted.length - 1]!;
    const visible: number[] = [];
    for (let column = low; column <= high; column += 1) {
      if (!sheet.hiddenColumns.has(column)) {
        visible.push(column);
      }
    }
    let used = workbook.textBytes + (workbook.countedParagraphs > 0 ? 2 : 0);
    const lines: string[] = [];
    for (const row of rows) {
      const values = visible.map((column) => sheet.cells.get(row)!.get(column) ?? "");
      // Counted cell by cell before the row is written: one shared string
      // referenced by 16,384 cells would otherwise make a row of hundreds
      // of megabytes first. `tableRow` writes "|", then " value |" or " |"
      // per cell.
      used += 1 + (lines.length > 0 ? 1 : 0);
      for (const value of values) {
        used += value === "" ? 2 : byteLen(value) + 3;
        if (used > MAX_PASSAGE_BYTES) {
          throw new TooLargeError();
        }
      }
      lines.push(tableRow(values));
    }
    workbook.textBytes = used;
    workbook.countedParagraphs += 1;
    addParagraph(
      workbook,
      name,
      lines.join("\n"),
      rangeReference(low, rows[0]!, high, rows[rows.length - 1]!),
      first,
    );
    first = false;
  }
  return !first;
}

function drawingHasChart(pkg: Package, sheetPart: string): boolean {
  for (const relationship of pkg.relationships(sheetPart)) {
    if (relationship.type.endsWith(DRAWING) && pkg.has(relationship.target)) {
      const charts = pkg.relationships(relationship.target);
      if (charts.some((chart) => chart.type.endsWith(CHART) || chart.type.endsWith(CHART_EX))) {
        return true;
      }
    }
  }
  return false;
}

function readWorkbook(
  pkg: Package,
  extractCharts: boolean,
  extractFlows: boolean,
  maxChartRows: number,
): { workbook: Workbook; title: string | null } {
  let documentPart: string | null = null;
  let corePart: string | null = null;
  for (const relationship of pkg.relationships("")) {
    if (relationship.type.endsWith(OFFICE_DOCUMENT) && documentPart === null) {
      documentPart = relationship.target;
    } else if (relationship.type.endsWith(CORE_PROPERTIES) && corePart === null) {
      corePart = relationship.target;
    }
  }
  if (documentPart === null || !pkg.has(documentPart)) {
    throw new CorruptError("the package names no workbook part");
  }
  const contentType = (pkg.contentType(documentPart) ?? "").toLowerCase();
  if (!WORKBOOK_CONTENT_TYPES.has(contentType)) {
    throw new CorruptError(
      `the main part's content type ${JSON.stringify(contentType)} is not a workbook's`,
    );
  }

  const root = pkg.xml(documentPart);
  const properties = childNamed(root, "workbookPr");
  const date1904 = properties !== null && isTrue(attribute(properties, "date1904"));
  const relationships = new Map<string, Relationship>();
  for (const relationship of pkg.relationships(documentPart)) {
    relationships.set(relationship.id, relationship);
  }
  let shared: string[] = [];
  let styles = new Styles();
  for (const relationship of relationships.values()) {
    if (relationship.type.endsWith(SHARED_STRINGS) && pkg.has(relationship.target)) {
      // Rewritten as cell text once per string, not once per cell: a string
      // referenced by millions of cells is never copied.
      shared = childrenNamed(pkg.xml(relationship.target), "si").map((item) =>
        cellText(stringItem(item)),
      );
    } else if (relationship.type.endsWith(STYLES) && pkg.has(relationship.target)) {
      styles = readStyles(pkg.xml(relationship.target));
    }
  }

  const workbook: Workbook = {
    paragraphs: [],
    locators: [],
    sections: [],
    skipped: [],
    textBytes: 0,
    countedParagraphs: 0,
    charts: [],
    paragraphSheets: [],
    sheet: 0,
  };
  const sheets = childNamed(root, "sheets");
  for (const entry of sheets !== null ? childrenNamed(sheets, "sheet") : []) {
    workbook.sheet += 1;
    const name = attribute(entry, "name") ?? "";
    // `||`, not `??`: an empty state reads as visible, as the Python
    // twin's `or` reads it.
    if ((attribute(entry, "state") || "visible") !== "visible") {
      workbook.skipped.push(`${name}: hidden sheet`);
      continue;
    }
    const relationship = relationships.get(attribute(entry, "id") ?? "");
    const kind = relationship?.type ?? "";
    const target = relationship?.target ?? "";
    if (kind.endsWith(CHARTSHEET)) {
      if (!extractCharts || !pkg.has(target)) {
        workbook.skipped.push(`${name}: chartsheet`);
      } else {
        addDrawings(workbook, pkg, name, target, true, true, true, extractFlows, maxChartRows);
      }
      continue;
    }
    if (!kind.endsWith(WORKSHEET) || !pkg.has(target)) {
      workbook.skipped.push(`${name}: not a worksheet`);
      continue;
    }
    const sheet = readSheet(pkg.xml(target), shared, styles, date1904);
    const hasBlocks = addSheet(workbook, name, sheet);
    if (sheet.hiddenRowValues.size > 0) {
      workbook.skipped.push(`${name}: ${sheet.hiddenRowValues.size} hidden row(s)`);
    }
    if (sheet.hiddenColumnValues.size > 0) {
      workbook.skipped.push(`${name}: ${sheet.hiddenColumnValues.size} hidden column(s)`);
    }
    if (sheet.uncachedFormulas > 0) {
      workbook.skipped.push(
        `${name}: ${sheet.uncachedFormulas} formula cell(s) with no cached value`,
      );
    }
    addDrawings(
      workbook,
      pkg,
      name,
      target,
      false,
      !hasBlocks,
      extractCharts,
      extractFlows,
      maxChartRows,
    );
    if (!extractCharts && drawingHasChart(pkg, target)) {
      workbook.skipped.push(`${name}: chart(s)`);
    }
  }

  let title: string | null = null;
  if (corePart !== null && pkg.has(corePart)) {
    const titleElement = childrenOf(pkg.xml(corePart)).find(
      (element) => localTag(element) === "title",
    );
    if (titleElement !== undefined) {
      // Spaces, tabs and line breaks only, as the Python twin trims.
      const trimmed = textOf(titleElement).replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "");
      title = trimmed === "" ? null : trimmed;
    }
  }
  return { workbook, title };
}

// -- the connector -----------------------------------------------------------

async function sha256HexBytes(data: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", data as BufferSource);
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join(
    "",
  );
}

function suffixOf(reference: string): string {
  const lastSlash = Math.max(reference.lastIndexOf("/"), reference.lastIndexOf("\\"));
  const base = lastSlash >= 0 ? reference.slice(lastSlash + 1) : reference;
  const dotIndex = base.lastIndexOf(".");
  return dotIndex > 0 ? base.slice(dotIndex).toLowerCase() : "";
}

function basenameOf(reference: string): string {
  const lastSlash = Math.max(reference.lastIndexOf("/"), reference.lastIndexOf("\\"));
  return lastSlash >= 0 ? reference.slice(lastSlash + 1) : reference;
}

export interface XlsxConnectorOptions {
  maxFileBytes?: number;
  maxDecompressedBytes?: number;
  /** Read each chart, on a worksheet or a chartsheet, as one paragraph in
   * ADR 0059's format (default true); off, a sheet holding charts is only
   * named in `partial_extraction`. */
  extractCharts?: boolean;
  /** Caps one chart's data rows (default 1000), as in `PptxConnector`. */
  maxChartRows?: number;
  /** Read each drawing's connectors glued to two steps as one
   * `| Step | Next step |` paragraph and count the lines that are not
   * (ADR 0064; default true). */
  extractFlows?: boolean;
}

/** `.xlsx`/`.xlsm` workbooks (ADR 0061). */
export class XlsxConnector implements Connector {
  readonly parser: string = PARSER_NAME;
  readonly parserVersion: string = PARSER_VERSION;

  private readonly maxFileBytes: number;
  private readonly maxDecompressedBytes: number;
  private readonly extractCharts: boolean;
  private readonly maxChartRows: number;
  private readonly extractFlows: boolean;

  constructor(options: XlsxConnectorOptions = {}) {
    this.maxFileBytes = options.maxFileBytes ?? DEFAULT_MAX_FILE_BYTES;
    this.maxDecompressedBytes = options.maxDecompressedBytes ?? DEFAULT_MAX_DECOMPRESSED_BYTES;
    this.extractCharts = options.extractCharts ?? true;
    const maxChartRows = options.maxChartRows ?? DEFAULT_MAX_CHART_ROWS;
    if (!Number.isInteger(maxChartRows) || maxChartRows < 0) {
      throw new RangeError(`maxChartRows must be a non-negative integer, got ${maxChartRows}`);
    }
    this.maxChartRows = maxChartRows;
    this.extractFlows = options.extractFlows ?? true;
  }

  supports(reference: string): boolean {
    return CONTENT_TYPES.has(suffixOf(reference));
  }

  private async optionsDigestValue(): Promise<string> {
    return optionsDigest({
      max_file_bytes: this.maxFileBytes,
      max_decompressed_bytes: this.maxDecompressedBytes,
      extract_charts: this.extractCharts,
      max_chart_rows: this.maxChartRows,
      extract_flows: this.extractFlows,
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
    const deps = await loadOoxmlDeps();
    const source = fileSourceId(reference);
    const displayName = basenameOf(reference);
    const contentType = CONTENT_TYPES.get(suffixOf(reference)) ?? null;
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
    if (contentType === null) {
      return failure(
        "unsupported_format",
        `unsupported extension ${JSON.stringify(suffixOf(reference))} (only .xlsx/.xlsm)`,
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

    if (raw.length >= OLE2_MAGIC.length && OLE2_MAGIC.every((byte, index) => raw[index] === byte)) {
      return failure(
        "encrypted",
        "the workbook requires a password this connector does not have",
        rawContentSha256,
      );
    }

    let workbook: Workbook;
    let title: string | null;
    try {
      const entries = unzipWithinCap(deps, raw, this.maxDecompressedBytes);
      ({ workbook, title } = readWorkbook(
        new Package(deps, entries),
        this.extractCharts,
        this.extractFlows,
        this.maxChartRows,
      ));
    } catch (error) {
      if (error instanceof DecompressedSizeExceededError) {
        return failure("content_too_large", error.message, rawContentSha256);
      }
      if (error instanceof TooLargeError) {
        return failure(
          "content_too_large",
          `the extracted text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
          rawContentSha256,
        );
      }
      return failure("corrupt", String(error), rawContentSha256);
    }

    const readAny = workbook.paragraphs.length > 0;
    leaveOutChartsOverThePassageCap(workbook);
    if (readAny && workbook.paragraphs.length === 0) {
      // Only charts, and even the smallest alone is over the cap.
      return failure(
        "content_too_large",
        `the extracted text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
        rawContentSha256,
      );
    }
    if (workbook.paragraphs.length === 0) {
      return failure(
        "ocr_required",
        [
          "no extractable text (an image-only workbook, or a genuinely empty one)",
          ...workbook.skipped,
        ].join("; "),
        rawContentSha256,
      );
    }
    const text = workbook.paragraphs.join("\n\n");
    const diagnostics =
      workbook.skipped.length > 0
        ? [
            new Diagnostic({
              code: "partial_extraction",
              message: `not read: ${workbook.skipped.join("; ")}`,
              source,
            }),
          ]
        : [];
    return new ConnectorDocument({
      source,
      text,
      locators: workbook.locators,
      sections: workbook.sections,
      metadata: new ConnectorMetadata({ originUri: source, displayName, title, contentType }),
      fingerprintInputs: await this.fingerprint(rawContentSha256),
      diagnostics,
    });
  }
}
