/**
 * The DOCX connector (ADR 0007 §7/§8, issue #350): `.docx` files into
 * {@link ConnectorDocument}, preserving paragraphs, heading hierarchy, and
 * tables. The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors.docx` module (issue #415).
 *
 * The Python twin parses through `python-docx`'s object model
 * (`document.iter_inner_content()`, `paragraph.style`, `table.rows`, …).
 * Node has no equivalent OOXML library, so this port reads the same OOXML
 * parts DIRECTLY — the document part and its styles part (found, as
 * python-docx finds them, through the package's relationships; Word
 * writes them at `word/document.xml` and `word/styles.xml`) — out of the
 * zip container (`unzipWithinCap`, structure.ts) through one optional
 * dependency loaded ONLY via dynamic `import()` inside `read()` (never at
 * module top level, so a caller who never ingests DOCX never pays for
 * it): `fast-xml-parser` (`XMLParser` with `preserveOrder: true`, so element
 * order — paragraphs vs tables vs runs — survives exactly as OOXML wrote
 * it, plus `XMLValidator` to reject malformed XML `XMLParser.parse` itself
 * would otherwise silently mis-parse rather than throw on).
 *
 * The document body is walked over the document part's own `w:body`
 * children in document order — the same one traversal
 * `document.iter_inner_content()` gives the Python twin: a `w:body` child
 * is read when it is a `w:p` or a `w:tbl` (`w:sectPr`, the body's final
 * child, is skipped by construction: it matches neither tag).
 * Headers and footers are never visited: they are separate parts, not
 * children of `w:body`, so nothing needs to filter them out.
 *
 * A heading is a paragraph whose style name matches `Heading N` (a real
 * Word-authored `.docx` names its own built-in style `heading N`,
 * lowercase — this connector's own regex is case-insensitive precisely to
 * still recognize it without `python-docx`'s `BabelFish` UI-name
 * translation table, which this port has no equivalent of) — or, when a
 * document uses a custom style with no such name at all, a paragraph
 * carrying its own `w:pPr/w:outlineLvl` (0-based; mapped to 1-based levels
 * the same way Word's own UI numbers them). Each heading is its own
 * paragraph in `text`, and its breadcrumb (`"Guide > Installation"`, since
 * `sections` is flat — the same convention `html.py`'s TS twin already
 * uses) becomes a {@link SectionEntry}.
 *
 * A table (top-level or nested) becomes exactly ONE paragraph — its rows
 * joined with `\n`, each row `| a | b |` (`tableRow`) — carrying a
 * `{"kind": "table", "value": "N"}` locator, `N` the table's 1-based
 * position among its document-order siblings (a nested table gets a
 * dotted path, `"3.1"`, under its parent's own number). This is the
 * opposite trade-off from `html.ts`'s `fragment` locator (attached to
 * every ordinary paragraph so a citation can reach a real in-page anchor):
 * a DOCX has no page boundary of its own to spend that
 * one-locator-per-paragraph budget on (ADR 0007 §7.2), so this connector
 * spends it on tables instead — an ordinary body paragraph never carries a
 * locator, which is exactly what makes "this paragraph has a locator"
 * mean "this paragraph is a table" for a citation reading this document's
 * `locators`.
 *
 * No OCR engine, no rasterizer: a document left with no extractable text
 * after the walk (e.g. an image-only DOCX) degrades to `ocr_required` with
 * empty text. Encrypted (password-protected) DOCX files use a different
 * container entirely — MS-OFFCRYPTO wraps the whole package in an
 * OLE2/CFB structure, not a plain zip — so this connector recognizes that
 * container's own magic bytes and reports `encrypted` before ever handing
 * the bytes to the zip/XML parsers, rather than letting them fail as
 * `corrupt`. A *restricted-editing* password (`w:documentProtection`,
 * stored in `word/settings.xml`) is a different, weaker mechanism that
 * leaves the package a normal, readable zip; this connector does not —
 * and should not — treat it as `encrypted`.
 *
 * The walk reads only what sits directly in the body, a cell, a row, a
 * table, a paragraph or a hyperlink, so the wrappers among their children
 * are first replaced by the content a reader of the final document sees
 * (issue #1307): a tracked insertion
 * or move destination (`w:ins`, `w:moveTo`), a content control (`w:sdt`,
 * around blocks, rows, cells or runs), a simple field's result
 * (`w:fldSimple`), a smart tag, custom XML, a bidirectional run
 * (`w:smartTag`, `w:customXml`, `w:dir`, `w:bdo`), and of an
 * `mc:AlternateContent` the one alternative Word shows: the first choice,
 * or the fallback when there is none. A tracked deletion and a move's
 * origin (`w:del`, `w:moveFrom`) and a table row marked deleted are not
 * part of the final document and are not read.
 *
 * Footnote/endnote text, comment text, and text-box content are none of
 * them reachable through a paragraph's own run text (a footnote/endnote/
 * comment reference is a marker inside a run, never the referenced text
 * itself — which lives in a separate part this connector never reads —
 * and text-box content lives in a nested `w:txbxContent` a paragraph's own
 * run walk never descends into) — a document whose body references any of
 * them is named in a single `partial_extraction` diagnostic rather than
 * silently short-changed, and so is a `w:t` in the body that the walk does
 * not reach (a ruby annotation and its base text, for one), as
 * `unrecognized markup`. Nested `<table>`-in-`<table>` content the reader
 * cannot express any other way (a merged cell spanning columns, for
 * instance) is read the way row-major text naturally reads it: this port
 * additionally simplifies `docx.py`'s own `row.cells` (which repeats a
 * horizontally-merged cell across every grid column it spans) to "one
 * `w:tc` per `w:tr` child, in document order" — no `w:gridSpan`/`w:vMerge`
 * resolution — since no ported test exercises a merged cell; see the
 * report for this deviation.
 *
 * `.doc` (legacy binary) and `.docm` (macro-enabled) are both
 * `unsupported_format` — only the plain `.docx` OOXML format is read.
 */

import type { Locator } from "taguru";

import { MAX_PASSAGE_BYTES } from "../extract.js";
import type { Connector } from "./protocol.js";
import {
  byteLen,
  checkXmlDepth,
  DecompressedSizeExceededError,
  MAX_NESTED_TAGS,
  fitBreadcrumb,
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
  MAX_SECTION_BYTES,
  optionsDigest,
  SectionEntry,
} from "./document.js";
import { canonicalNames, countElements } from "./xml-names.js";
import { resolveReferences } from "./xml-references.js";
import { xmlText } from "./xml-text.js";
import {
  MC_ALTERNATE_CONTENT,
  MC_ALTERNATIVE_TAGS,
  replaceWrappersByContent,
  shownAlternative,
  shownAlternativeContent,
} from "./xml-wrappers.js";

export const PARSER_NAME = "taguru-docx-connector";
// 1.1.0: table rows are closed by a pipe at both ends (`| a | b |`), and
// text is no longer coerced to numbers by the XML parser (`007` became `7`
// before), so a checkpoint from 1.0.0 re-reads the file.
// 1.2.0: elements and prefixed attributes match by namespace, not by the
// prefix a part is written with (issue #1119).
// 1.3.0: unread content (footnotes, endnotes, comments, text boxes) is
// found by namespace too (issue #1122).
// 1.4.0: the document, styles and core-properties parts are found through
// the package's relationships, not at fixed paths (issue #1125).
// 1.5.0: a document part whose content type is not WordprocessingML's
// document main type is corrupt, as python-docx refuses it (issue #1129).
// 1.6.0: a styles or core-properties part of another content type gives
// no style names or no core title, as python-docx loads it as a plain
// part (issue #1140).
// 1.7.0: the whole package is checked as python-docx checks it on opening
// it, so an untyped, missing or broken XML part, or a broken `.rels`, in a
// part this connector never reads is corrupt too (issue #1141).
// 1.8.0: numeric character references (`&#26376;`) are decoded, as python-docx
// decodes them, and a part holding a reference XML forbids (an undefined
// entity such as `&nbsp;`, or `&#0;`) is corrupt (issue #1152).
// 1.9.0: blank lines and a paragraph's edges are judged by Unicode's
// White_Space, as the paragraph splitter judges them (PR #1163).
// 1.10.0: a part reads up to 256 elements deep, as python-docx reads it
// (issue #1164).
// 1.11.0: every part passes the XML gate both languages share: a DTD, an
// encoding other than UTF-8 or UTF-16, a declaration its bytes disagree
// with or a character XML forbids makes it corrupt (ADR 0065).
// 1.12.0: the members are the ones the package's central directory lists, as
// Python's `zipfile` finds them, never bytes inside a member; a package
// that directory, a member's local header, size or CRC-32 contradicts is
// corrupt (issue #1306).
// 1.13.0: a paragraph's text includes the visible text of its hyperlinks, as
// python-docx reads it (issue #1305).
// 1.14.0: text inside a tracked insertion or move destination, a content
// control, a simple field, a smart tag, custom XML, a bidirectional run and
// the shown alternative of `mc:AlternateContent` is read, a table row marked
// deleted is not, and a `w:t` the walk does not reach is named in
// `partial_extraction` (issue #1307).
export const PARSER_VERSION = "1.14.0";

const SUPPORTED_SUFFIXES: ReadonlySet<string> = new Set([".docx"]);
const CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

// The raw-file cap, checked before any parsing — same two-cap shape
// html.ts's TS twin uses for the same reason: markup/XML overhead means a
// large-but-sparse document can stay well under the extracted-text cap,
// and a heavily-styled small document's raw bytes can still exceed a
// naive per-file cap.
const DEFAULT_MAX_FILE_BYTES = 64 * 1024 * 1024;

// OOXML is XML and compresses extremely well: a package under the raw
// file cap above can still decompress to tens of GiB (a zip bomb). The
// real decompressed size is measured by bounded inflation
// (`unzipWithinCap`, structure.ts) — never the forgeable declared entry
// sizes — and a package past this cap is refused with a
// `content_too_large` diagnostic; the cap and the diagnostic are kept
// identical between docx.ts and pptx.ts.
const MAX_DECOMPRESSED_BYTES = 256 * 1024 * 1024;

function unzipBounded(raw: Uint8Array): Record<string, Uint8Array> {
  return unzipWithinCap(raw, MAX_DECOMPRESSED_BYTES);
}

// MS-OFFCRYPTO password-protected Office documents (including .docx) are
// re-packaged as a whole OLE2/Compound File Binary container, not a zip —
// this is that container format's own magic number (the first 8 bytes of
// every CFB file, regardless of what it holds). Checked BEFORE any
// zip/XML parsing is attempted, so a password-protected file is reported
// `encrypted` rather than falling through to the zip parser's own
// open failure and being misreported as `corrupt`.
const OLE2_MAGIC = Uint8Array.from([
  0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1,
]);

// A real Word-authored `.docx` names its Heading-N built-in style
// `heading N`, lowercase (confirmed against real `python-docx` writer
// output) — this matches that name case-insensitively (a defensive margin
// for a custom style authored directly under a differently-cased name).
// `[1-9]` alone is enough: `w:outlineLvl` (the fallback below) tops out at
// 8 (0-based), i.e. heading level 9.
const HEADING_STYLE_RE = /^heading\s*([1-9])$/i;

// Content this connector's own paragraph walk cannot reach at all — named
// in a single `partial_extraction` diagnostic rather than silently
// omitted. Every marker is an element counted by namespace in the parsed
// document part (issue #1122), whatever prefix the part binds it to:
// a footnote/endnote/comment REFERENCE lives in the body even though its
// own text lives in a separate part this connector never reads, and a
// text box's content lives in a nested `w:txbxContent` a paragraph's own
// run walk never descends into.
const PARTIAL_CONTENT_MARKERS: ReadonlyArray<readonly [string, string]> = [
  ["w:footnoteReference", "footnote"],
  ["w:endnoteReference", "endnote"],
  ["w:commentReference", "comment"],
  ["w:txbxContent", "text box"],
];
const MARKER_NAMES: ReadonlySet<string> = new Set(
  PARTIAL_CONTENT_MARKERS.map(([name]) => name),
);
const UNREAD_TEXT_KIND = "unrecognized markup";

const WRAPPER_TAGS: ReadonlySet<string> = new Set([
  "w:ins",
  "w:moveTo",
  "w:fldSimple",
  "w:smartTag",
  "w:customXml",
  "w:dir",
  "w:bdo",
  "w:sdt",
  MC_ALTERNATE_CONTENT,
]);
const NOT_IN_THE_FINAL_DOCUMENT_OR_NAMED_BY_A_MARKER: ReadonlySet<string> = new Set([
  "w:del",
  "w:moveFrom",
  "w:txbxContent",
]);
const BLOCK_TAGS: ReadonlySet<string> = new Set(["w:p", "w:tbl"]);
const CHILDREN_THE_WALK_READS: ReadonlyMap<string, ReadonlySet<string>> = new Map([
  ["w:body", BLOCK_TAGS],
  ["w:tc", BLOCK_TAGS],
  ["w:tbl", new Set(["w:tr"])],
  ["w:tr", new Set(["w:tc"])],
  ["w:p", new Set(["w:r", "w:hyperlink"])],
  ["w:hyperlink", new Set(["w:r"])],
  ["w:r", new Set(["w:t"])],
]);
const WHERE_WRAPPERS_ARE_READ_THROUGH: ReadonlySet<string> = new Set(
  [...CHILDREN_THE_WALK_READS.keys()].filter((tag) => tag !== "w:r"),
);
const NOTHING: ReadonlySet<string> = new Set();

// The relationship types python-docx follows to its parts (issue #1125):
// the document part from the package's own `_rels/.rels`, its styles part
// from the document part's `.rels`, and the core properties from the
// package's. Compared whole, as python-docx does, so a Strict-namespace
// type matches none of them.
const OFFICE_DOCUMENT_RELATIONSHIP =
  "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const STYLES_RELATIONSHIP =
  "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles";
const CORE_PROPERTIES_RELATIONSHIP =
  "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties";
const PACKAGE_RELS = "_rels/.rels";

// The one content type python-docx opens as a document (issue #1129): a
// macro-enabled document or a template is refused, so it is corrupt here
// too.
const WORD_DOCUMENT_CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml";
// python-docx picks each part's class by its exact content type (issue
// #1140); a part of any other type has no styles or core properties to
// give.
const STYLES_CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml";
const CORE_PROPERTIES_CONTENT_TYPE =
  "application/vnd.openxmlformats-package.core-properties+xml";
// The content types python-docx loads as XML parts (its `PartFactory`
// map, every class an `XmlPart`). It parses such a part when it opens the
// package, so one that is not well-formed is corrupt whichever of these
// types it carries; a part of any other type loads as a plain `Part`,
// never parsed.
const XML_PART_CONTENT_TYPES: ReadonlySet<string> = new Set([
  CORE_PROPERTIES_CONTENT_TYPE,
  "application/vnd.openxmlformats-officedocument.wordprocessingml.comments+xml",
  WORD_DOCUMENT_CONTENT_TYPE,
  "application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml",
  "application/vnd.openxmlformats-officedocument.wordprocessingml.settings+xml",
  STYLES_CONTENT_TYPE,
]);

// -- content types ([Content_Types].xml) ------------------------------------

const CONTENT_TYPES_PART = "[Content_Types].xml";
// The content-types namespace has no canonical prefix (xml-names.ts), so
// its elements come through as `{uri}local`.
const CONTENT_TYPES_NS = "{http://schemas.openxmlformats.org/package/2006/content-types}";

/** A part's extension as python-docx/-pptx's `PackURI.ext` gives it
 * (`posixpath.splitext` of the part name, without the dot): `xml` for
 * `word/document.xml`, `""` for a name with no dot after leading dots. */
function partExtension(partName: string): string {
  const base = partName.slice(partName.lastIndexOf("/") + 1).replace(/^\.+/, "");
  const dot = base.lastIndexOf(".");
  return dot < 0 ? "" : base.slice(dot + 1);
}

/** Gives a part's content type, as `contentTypesOf` reads it. */
type ContentTypeOf = (partName: string) => string;

/** The package's content types, read once from `[Content_Types].xml` and
 * looked up as python-docx looks them up: an `Override` for the part name
 * first, then a `Default` for its extension, both matched without regard
 * to case, the last entry winning a repeat. A package with no
 * `[Content_Types].xml`, or with an `Override` that has no `PartName` or
 * a `Default` that has no `Extension`, is corrupt, as python-docx refuses
 * to load it; so is looking up a part that has no content type, since
 * python-docx looks up every part it loads. An entry with no
 * `ContentType` is kept as python-docx keeps it: as no type at all, which
 * no check accepts. */
function contentTypesOf(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
): ContentTypeOf {
  const bytes = entries[CONTENT_TYPES_PART];
  if (!bytes) {
    throw new Error(`missing required part ${CONTENT_TYPES_PART}`);
  }
  const root = parseXmlPart(deps, bytes, CONTENT_TYPES_PART);
  const types = root.find((node) => xmlTagName(node) === `${CONTENT_TYPES_NS}Types`);
  if (!types) {
    throw new Error(`${CONTENT_TYPES_PART} has no Types root element`);
  }
  const overrides = new Map<string, string>();
  const defaults = new Map<string, string>();
  for (const node of xmlChildren(types)) {
    const tag = xmlTagName(node);
    const attrs = xmlAttrs(node);
    // A missing `ContentType` is "" here: python-docx keeps it as None,
    // which matches no accepted type.
    const contentType = attrs["@_ContentType"] ?? "";
    if (tag === `${CONTENT_TYPES_NS}Override`) {
      const name = attrs["@_PartName"];
      if (name === undefined) {
        throw new Error(`${CONTENT_TYPES_PART} has an Override with no PartName`);
      }
      overrides.set(name.toLowerCase(), contentType);
    } else if (tag === `${CONTENT_TYPES_NS}Default`) {
      const extension = attrs["@_Extension"];
      if (extension === undefined) {
        throw new Error(`${CONTENT_TYPES_PART} has a Default with no Extension`);
      }
      defaults.set(extension.toLowerCase(), contentType);
    }
  }
  return (partName) => {
    const contentType =
      overrides.get(`/${partName}`.toLowerCase()) ??
      defaults.get(partExtension(partName).toLowerCase());
    if (contentType === undefined) {
      throw new Error(`no content type for part ${partName} in ${CONTENT_TYPES_PART}`);
    }
    return contentType;
  };
}

// -- minimal preserveOrder XML node helpers (shared shape with pptx.ts, --
// -- duplicated rather than imported: docx.py/pptx.py duplicate their own
// -- OLE2_MAGIC/PARTIAL_CONTENT_MARKERS the same way, and neither this
// -- module nor pptx.ts is meant to depend on the other) -------------------

/** One `fast-xml-parser` `preserveOrder` node: exactly one tag-name key
 * mapping to its children (or `#text` mapping to a text value), plus an
 * optional `:@` key holding its attributes (`@_`-prefixed). */
type XmlNode = Record<string, unknown>;

function isXmlRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function xmlTagName(node: XmlNode): string | null {
  for (const key of Object.keys(node)) {
    if (key !== ":@") {
      return key;
    }
  }
  return null;
}

function xmlChildren(node: XmlNode): XmlNode[] {
  const tag = xmlTagName(node);
  if (tag === null) {
    return [];
  }
  const value = node[tag];
  return Array.isArray(value) ? (value as XmlNode[]) : [];
}

function xmlAttrs(node: XmlNode): Record<string, string> {
  const attrs = node[":@"];
  return isXmlRecord(attrs) ? (attrs as Record<string, string>) : {};
}

function xmlChildrenNamed(node: XmlNode, tag: string): XmlNode[] {
  return xmlChildren(node).filter((child) => xmlTagName(child) === tag);
}

function xmlFirstChildNamed(node: XmlNode, tag: string): XmlNode | null {
  return xmlChildren(node).find((child) => xmlTagName(child) === tag) ?? null;
}

/** A `w:t`-shaped node's own text content ("" for a self-closing/empty
 * element) — mirrors the `.text` python-docx gives a `w:t` element. */
function xmlTextOf(node: XmlNode): string {
  // The text before the first child, as lxml's `.text` gives it: a CDATA
  // section is its own text node here, joined to the text around it, and a
  // processing instruction ends it, as in the Python twin (issue #1152).
  let text = "";
  for (const child of xmlChildren(node)) {
    if (!("#text" in child)) {
      break;
    }
    text += String((child as Record<string, unknown>)["#text"]);
  }
  return text;
}

async function sha256HexBytes(data: Uint8Array): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", data as BufferSource);
  return Array.from(new Uint8Array(digest), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
}

function startsWithOle2Magic(bytes: Uint8Array): boolean {
  if (bytes.length < OLE2_MAGIC.length) {
    return false;
  }
  for (let index = 0; index < OLE2_MAGIC.length; index += 1) {
    if (bytes[index] !== OLE2_MAGIC[index]) {
      return false;
    }
  }
  return true;
}

/** `Path(reference).suffix.lower()` mirror, without a `node:path` import
 * (this must stay callable from the synchronous `supports()` method). */
function suffixOf(reference: string): string {
  const lastSlash = Math.max(
    reference.lastIndexOf("/"),
    reference.lastIndexOf("\\"),
  );
  const base = lastSlash >= 0 ? reference.slice(lastSlash + 1) : reference;
  const dotIndex = base.lastIndexOf(".");
  return dotIndex > 0 ? base.slice(dotIndex).toLowerCase() : "";
}

/** `Path(reference).name` mirror, same `node:path`-free constraint. */
function basenameOf(reference: string): string {
  const lastSlash = Math.max(
    reference.lastIndexOf("/"),
    reference.lastIndexOf("\\"),
  );
  return lastSlash >= 0 ? reference.slice(lastSlash + 1) : reference;
}

interface OoxmlDeps {
  XMLParser: typeof import("fast-xml-parser").XMLParser;
  XMLValidator: typeof import("fast-xml-parser").XMLValidator;
}

/**
 * Loads the optional OOXML dep ONLY when a `.docx` is actually about
 * to be parsed — never at module top level, so a caller who never
 * constructs (or never calls `read` on) a `DocxConnector` never pays its
 * import cost. Throws the same clear, install-instruction-bearing error
 * the Python twin's constructor raises for a missing `python-docx` (this
 * port's own gate happens inside `read` instead: a TS constructor cannot
 * `await` a dynamic `import()`, so it cannot check synchronously).
 */
async function loadOoxmlDeps(): Promise<OoxmlDeps> {
  try {
    const { XMLParser, XMLValidator } = await import("fast-xml-parser");
    return { XMLParser, XMLValidator };
  } catch (error) {
    throw new Error(
      "DocxConnector requires fast-xml-parser — install with npm install fast-xml-parser",
      { cause: error },
    );
  }
}

function newXmlParser(
  deps: OoxmlDeps,
): InstanceType<typeof import("fast-xml-parser").XMLParser> {
  return new deps.XMLParser({
    preserveOrder: true,
    maxNestedTags: MAX_NESTED_TAGS,
    ignoreAttributes: false,
    attributeNamePrefix: "@_",
    trimValues: false,
    ignoreDeclaration: true,
    // Text stays the string the part holds: "007" and "1.0E+3" must not
    // become 7 and 1000, or the text diverges from the Python twin.
    parseTagValue: false,
  });
}

/**
 * Parses `bytes` (one OOXML part) into its `preserveOrder` node array,
 * throwing (never silently mis-parsing) when they fail the shared XML gate
 * (`xml-text.ts`) or aren't well-formed XML
 * — `XMLParser.parse` alone is lenient enough to need `XMLValidator`
 * checked first, mirroring the eager, all-parts-parsed-up-front loading
 * every `python-docx`-based tool gets from `lxml` for free.
 */
function parseXmlPart(
  deps: OoxmlDeps,
  bytes: Uint8Array,
  partName: string,
): XmlNode[] {
  // Encoding, characters, declared encoding and DTD: the gate both
  // languages share (issue #1171).
  const gated = xmlText(bytes);
  if ("error" in gated) {
    throw new Error(`malformed XML in ${partName}: ${gated.error}`);
  }
  const text = gated.text;
  const validation = deps.XMLValidator.validate(text);
  if (validation !== true) {
    throw new Error(`malformed XML in ${partName}: ${validation.err.msg}`);
  }
  // Numeric references (`&#26376;`) are decoded here, and the ones XML
  // forbids refused, as the Python twin's parser does (issue #1152).
  const resolved = resolveReferences(text);
  if ("error" in resolved) {
    throw new Error(`malformed XML in ${partName}: ${resolved.error}`);
  }
  const nodes = newXmlParser(deps).parse(resolved.text) as XmlNode[];
  checkXmlDepth(nodes);
  // Elements and prefixed attributes are renamed by namespace, so every
  // prefixed lookup in this module (`w:p`, `@_w:val`) matches a part
  // written with a default namespace or another prefix, as the Python
  // twin's namespace-aware parser does (issue #1119).
  try {
    return canonicalNames(nodes);
  } catch (error) {
    throw new Error(`malformed XML in ${partName}: ${(error as Error).message}`);
  }
}

// -- package relationships (shared shape with pptx.ts, duplicated as the --
// -- node helpers above are) ------------------------------------------------

/** The folder a part sits in (`word` for `word/document.xml`), which its
 * relationships' relative targets resolve against. */
function partDir(partName: string): string {
  const slash = partName.lastIndexOf("/");
  return slash < 0 ? "" : partName.slice(0, slash);
}

/** Resolves a relationship `Target` against the folder of the part that
 * declared it (`""` for the package itself): `resolveOoxmlTarget("word",
 * "../media/a.png") === "media/a.png"`; a target starting with `/` is
 * from the package root. */
function resolveOoxmlTarget(basePartDir: string, target: string): string {
  if (target.startsWith("/")) {
    return target.slice(1);
  }
  const parts = basePartDir.split("/").filter((segment) => segment.length > 0);
  for (const segment of target.split("/")) {
    if (segment === "..") {
      parts.pop();
    } else if (segment !== "." && segment !== "") {
      parts.push(segment);
    }
  }
  return parts.join("/");
}

/** The `.rels` part holding `partName`'s own relationships. */
function partRelsName(partName: string): string {
  const dir = partDir(partName);
  const file = partName.slice(partName.lastIndexOf("/") + 1);
  return dir === "" ? `_rels/${file}.rels` : `${dir}/_rels/${file}.rels`;
}

interface PackageRelationship {
  /** Absent when the element has no `Type`: python-docx still follows it. */
  type: string | undefined;
  target: string;
  /** `TargetMode="External"`: the target is a URI, not a part. */
  external: boolean;
}

/** The relationships in the `.rels` part `relsName`, in document order. A
 * missing `.rels` part holds none. One with no `Target` is corrupt, as
 * python-docx cannot resolve it; one with no `Type` or `Id` is kept, as
 * python-docx keeps it. */
function readRelationships(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  relsName: string,
): PackageRelationship[] {
  const bytes = entries[relsName];
  if (!bytes) {
    return [];
  }
  const root = parseXmlPart(deps, bytes, relsName);
  const relsNode = root.find((node) => xmlTagName(node) === "Relationships");
  if (!relsNode) {
    // python-docx cannot load such a part, so the Python twin fails the
    // document as corrupt rather than reading it with no relationships.
    throw new Error(`${relsName} has no Relationships root element`);
  }
  const rels: PackageRelationship[] = [];
  for (const rel of xmlChildrenNamed(relsNode, "Relationship")) {
    const attrs = xmlAttrs(rel);
    const target = attrs["@_Target"];
    if (target === undefined) {
      throw new Error(`${relsName} has a Relationship with no Target`);
    }
    rels.push({
      type: attrs["@_Type"],
      target,
      external: attrs["@_TargetMode"] === "External",
    });
  }
  return rels;
}

/** The part names `relsName` relates to under `type`, resolved against
 * `baseDir`, in document order. A missing `.rels` part relates nothing. */
function relatedParts(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  relsName: string,
  baseDir: string,
  type: string,
): string[] {
  return readRelationships(deps, entries, relsName)
    .filter((rel) => rel.type === type && rel.target !== "")
    .map((rel) => resolveOoxmlTarget(baseDir, rel.target));
}

// python-docx loads the target of an image relationship as an image part
// whatever its content type, never parsing it.
const IMAGE_RELATIONSHIP =
  "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";

/** Checks the package as python-docx checks it on opening it (issue
 * #1141), so a file it refuses is corrupt here too, even where the fault
 * lies in a part this connector never reads (a header, a footer,
 * numbering, settings). From the package's own relationships it follows
 * every internal relationship, part by part, reading each part's `.rels`;
 * each part it reaches must be in the package and have a content type,
 * and one of a type python-docx loads as XML must be well-formed. Each
 * part is checked once, under the first relationship that reaches it in
 * python-docx's own order: depth first, a part's relationships followed
 * before its siblings', which decides whether a part shared with an image
 * relationship is parsed. */
function checkPackageAsLoaded(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
): void {
  const visited = new Set<string>();
  // One frame per part whose relationships are being followed: "" is the
  // package itself. An explicit stack, so a deep chain cannot overflow.
  const stack: { source: string; relsName: string; rels: PackageRelationship[]; next: number }[] =
    [{ source: "", relsName: PACKAGE_RELS, rels: readRelationships(deps, entries, PACKAGE_RELS), next: 0 }];
  while (stack.length > 0) {
    const frame = stack[stack.length - 1]!;
    if (frame.next >= frame.rels.length) {
      stack.pop();
      continue;
    }
    const rel = frame.rels[frame.next]!;
    frame.next += 1;
    if (rel.external) {
      continue;
    }
    const target = resolveOoxmlTarget(partDir(frame.source), rel.target);
    if (visited.has(target)) {
      continue;
    }
    visited.add(target);
    const bytes = entries[target];
    if (!bytes) {
      throw new Error(`${frame.relsName} relates to ${target}, a part the package does not hold`);
    }
    const contentType = contentTypeOf(target);
    if (rel.type !== IMAGE_RELATIONSHIP && XML_PART_CONTENT_TYPES.has(contentType)) {
      parseXmlPart(deps, bytes, target);
    }
    const relsName = partRelsName(target);
    stack.push({ source: target, relsName, rels: readRelationships(deps, entries, relsName), next: 0 });
  }
}

/** The document part: the one target of the package's officeDocument
 * relationship. None, or more than one, is corrupt, as python-docx
 * refuses both. */
function documentPartName(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
): string {
  const targets = relatedParts(
    deps,
    entries,
    PACKAGE_RELS,
    "",
    OFFICE_DOCUMENT_RELATIONSHIP,
  );
  if (targets.length !== 1) {
    throw new Error(
      `${PACKAGE_RELS} has ${targets.length} officeDocument relationships, not 1`,
    );
  }
  return targets[0]!;
}

/** The one target `relsName` relates to under `type`, or `null` when there
 * is none or more than one: python-docx falls back to defaults for a
 * missing styles or core-properties part, and the Python twin degrades a
 * lookup that raises to "no headings" / "no title". */
function soleRelatedPart(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  relsName: string,
  baseDir: string,
  type: string,
): string | null {
  const targets = relatedParts(deps, entries, relsName, baseDir, type);
  return targets.length === 1 ? targets[0]! : null;
}

// -- run/paragraph text --------------------------------------------------

/** A `w:r` node's own text: `w:t` verbatim, `w:tab` as `"\t"`, `w:br`/
 * `w:cr` as `"\n"` — mirrors `python-docx`'s `Run.text`. Only the run's
 * OWN direct children are visited, never a nested `w:drawing`/
 * `w:txbxContent`'s content — the same "not reachable through a
 * paragraph's own text" posture this module's docstring documents for
 * text-box content. */
function runText(run: XmlNode): string {
  let text = "";
  for (const child of xmlChildren(run)) {
    const tag = xmlTagName(child);
    if (tag === "w:t") {
      text += xmlTextOf(child);
    } else if (tag === "w:tab") {
      text += "\t";
    } else if (tag === "w:br" || tag === "w:cr") {
      text += "\n";
    }
  }
  return text;
}

function wrappedContent(node: XmlNode, parentTag: string): XmlNode[] | null {
  const tag = xmlTagName(node);
  if (tag === null || !WRAPPER_TAGS.has(tag) || !WHERE_WRAPPERS_ARE_READ_THROUGH.has(parentTag)) {
    return null;
  }
  const content =
    tag === "w:sdt"
      ? xmlChildrenNamed(node, "w:sdtContent").flatMap(xmlChildren)
      : tag === MC_ALTERNATE_CONTENT
        ? shownAlternativeContent(node)
        : xmlChildren(node);
  const read = CHILDREN_THE_WALK_READS.get(parentTag) ?? NOTHING;
  return content.filter((child) => {
    const childTag = xmlTagName(child) ?? "";
    return read.has(childTag) || WRAPPER_TAGS.has(childTag);
  });
}

function holdsTextTheWalkDoesNotRead(body: XmlNode): boolean {
  const pending: [XmlNode, string | null][] = [[body, "w:body"]];
  while (pending.length > 0) {
    const [parent, readAs] = pending.pop()!;
    const readChildren = CHILDREN_THE_WALK_READS.get(readAs ?? "") ?? NOTHING;
    const readsThroughWrappers = readAs !== null && WHERE_WRAPPERS_ARE_READ_THROUGH.has(readAs);
    for (const child of xmlChildren(parent)) {
      const tag = xmlTagName(child);
      if (tag === null || NOT_IN_THE_FINAL_DOCUMENT_OR_NAMED_BY_A_MARKER.has(tag)) {
        continue;
      }
      if (tag === "w:t" && !readChildren.has(tag) && xmlTextOf(child) !== "") {
        return true;
      }
      if (xmlChildren(child).length === 0) {
        continue;
      } else if (!readsThroughWrappers || !WRAPPER_TAGS.has(tag)) {
        pending.push([child, readChildren.has(tag) ? tag : null]);
      } else if (tag === "w:sdt") {
        for (const part of xmlChildren(child)) {
          pending.push([part, xmlTagName(part) === "w:sdtContent" ? readAs : null]);
        }
      } else if (tag === MC_ALTERNATE_CONTENT) {
        const shown = shownAlternative(child);
        for (const part of xmlChildren(child)) {
          if (part === shown) {
            pending.push([part, readAs]);
          } else if (!MC_ALTERNATIVE_TAGS.has(xmlTagName(part) ?? "")) {
            pending.push([part, null]);
          }
        }
      } else {
        pending.push([child, readAs]);
      }
    }
  }
  return false;
}

function isDeleted(row: XmlNode): boolean {
  const properties = xmlFirstChildNamed(row, "w:trPr");
  return properties !== null && xmlFirstChildNamed(properties, "w:del") !== null;
}

function hyperlinkText(hyperlink: XmlNode): string {
  return xmlChildrenNamed(hyperlink, "w:r").map(runText).join("");
}

/** A `w:p` node's own text: its direct `w:r` and `w:hyperlink` children's
 * text in document order, concatenated — mirrors `python-docx`'s
 * `Paragraph.text` (`w:r | w:hyperlink`, never a run nested inside
 * another wrapper). */
function paragraphText(paragraph: XmlNode): string {
  let text = "";
  for (const child of xmlChildren(paragraph)) {
    const tag = xmlTagName(child);
    if (tag === "w:r") {
      text += runText(child);
    } else if (tag === "w:hyperlink") {
      text += hyperlinkText(child);
    }
  }
  return text;
}

function paragraphStyleId(paragraph: XmlNode): string | null {
  const pPr = xmlFirstChildNamed(paragraph, "w:pPr");
  if (pPr === null) {
    return null;
  }
  const pStyle = xmlFirstChildNamed(pPr, "w:pStyle");
  if (pStyle === null) {
    return null;
  }
  return xmlAttrs(pStyle)["@_w:val"] ?? null;
}

function paragraphOutlineLevel(paragraph: XmlNode): number | null {
  const pPr = xmlFirstChildNamed(paragraph, "w:pPr");
  if (pPr === null) {
    return null;
  }
  const outline = xmlFirstChildNamed(pPr, "w:outlineLvl");
  if (outline === null) {
    return null;
  }
  const val = xmlAttrs(outline)["@_w:val"];
  if (val === undefined) {
    return null;
  }
  const parsed = Number.parseInt(val, 10);
  return Number.isNaN(parsed) ? null : parsed;
}

/**
 * The 1-based heading level `paragraph` represents, or `null` if it isn't
 * a heading — style name first, `w:outlineLvl` fallback, `null` on any
 * lookup failure (a missing style reference degrades to "not a heading",
 * mirroring `python-docx`'s own fallback to its "Normal" style for a
 * `w:pStyle` referencing an undefined style).
 */
function headingLevel(
  paragraph: XmlNode,
  styleNames: ReadonlyMap<string, string>,
): number | null {
  const styleId = paragraphStyleId(paragraph);
  if (styleId !== null) {
    const styleName = styleNames.get(styleId);
    if (styleName) {
      const match = HEADING_STYLE_RE.exec(styleName.trim());
      if (match) {
        return Number.parseInt(match[1]!, 10);
      }
    }
  }
  const outline = paragraphOutlineLevel(paragraph);
  // ECMA-376: `w:outlineLvl` values 0-8 are outline levels 1-9; the value
  // 9 explicitly means "body text, no outline level" and must not read as
  // a level-10 heading.
  if (outline !== null && outline >= 0 && outline <= 8) {
    return outline + 1;
  }
  return null;
}

/** The styles part's paragraph styles, keyed by `w:styleId` to
 * `w:name/@w:val` — the lookup `headingLevel` uses in place of
 * `python-docx`'s `paragraph.style.name`. */
function parseStyleNames(
  deps: OoxmlDeps,
  stylesXmlBytes: Uint8Array,
  partName: string,
): ReadonlyMap<string, string> {
  const map = new Map<string, string>();
  const root = parseXmlPart(deps, stylesXmlBytes, partName);
  const stylesNode = root.find((node) => xmlTagName(node) === "w:styles");
  if (!stylesNode) {
    return map;
  }
  for (const style of xmlChildrenNamed(stylesNode, "w:style")) {
    const styleId = xmlAttrs(style)["@_w:styleId"];
    const nameNode = xmlFirstChildNamed(style, "w:name");
    const name = nameNode ? xmlAttrs(nameNode)["@_w:val"] : undefined;
    if (styleId && name) {
      map.set(styleId, name);
    }
  }
  return map;
}

/** Whether `partName`, related to the reader as the part of `wantedType`,
 * is of that type. If it is of another type python-docx loads as XML, its
 * XML is still checked, as python-docx parses it on opening the package:
 * a part that is not well-formed is corrupt either way (issue #1140). */
function isPartOfType(
  deps: OoxmlDeps,
  bytes: Uint8Array,
  partName: string,
  contentTypeOf: ContentTypeOf,
  wantedType: string,
): boolean {
  const contentType = contentTypeOf(partName);
  if (contentType === wantedType) {
    return true;
  }
  if (XML_PART_CONTENT_TYPES.has(contentType)) {
    parseXmlPart(deps, bytes, partName);
  }
  return false;
}

/** The title in the core-properties part the package relates to, or
 * `null`. A part of another content type has no core properties for
 * python-docx to give, and the Python twin degrades that to "no title"
 * (issue #1140). */
function readCoreTitle(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
): string | null {
  const partName = soleRelatedPart(
    deps,
    entries,
    PACKAGE_RELS,
    "",
    CORE_PROPERTIES_RELATIONSHIP,
  );
  const coreXmlBytes = partName !== null ? entries[partName] : undefined;
  if (
    !coreXmlBytes ||
    !isPartOfType(deps, coreXmlBytes, partName!, contentTypeOf, CORE_PROPERTIES_CONTENT_TYPE)
  ) {
    return null;
  }
  const root = parseXmlPart(deps, coreXmlBytes, partName!);
  const coreNode = root.find(
    (node) => xmlTagName(node) === "cp:coreProperties",
  );
  if (!coreNode) {
    return null;
  }
  const titleNode = xmlFirstChildNamed(coreNode, "dc:title");
  if (!titleNode) {
    return null;
  }
  const title = xmlTextOf(titleNode).trim();
  return title ? title : null;
}

// -- body walk -------------------------------------------------------------

/** The one pass over the document part's `w:body` builds all three at
 * once — mirrors `docx.py`'s own `_BodyResult`, one paragraph-indexed pass
 * producing `paragraphs` plus paragraph-indexed `locators`/`sections`
 * together, so they can never drift out of sync with each other. */
interface BodyResult {
  paragraphs: string[];
  locators: LocatorEntry[];
  sections: SectionEntry[];
  firstHeading: string | null;
  holdsUnreadText: boolean;
}

function cellText(cell: XmlNode): string {
  return xmlChildrenNamed(cell, "w:p").map(paragraphText).join("\n");
}

function buildBody(
  documentRoot: readonly XmlNode[],
  documentPart: string,
  styleNames: ReadonlyMap<string, string>,
  options: {
    extractHeadings: boolean;
    headingSeparator: string;
    extractTables: boolean;
  },
): BodyResult {
  const result: BodyResult = {
    paragraphs: [],
    locators: [],
    sections: [],
    firstHeading: null,
    holdsUnreadText: false,
  };
  const headingStack: Array<[number, string]> = [];

  const commit = (text: string): number | null => {
    const clean = sanitizeParagraphText(text);
    if (!clean) {
      return null;
    }
    const index = result.paragraphs.length;
    result.paragraphs.push(clean);
    return index;
  };

  const handleHeading = (paragraph: XmlNode, level: number): void => {
    const label = paragraphText(paragraph).trim();
    const index = commit(paragraphText(paragraph));
    if (index === null) {
      return;
    }
    if (!options.extractHeadings) {
      // Disabled heading extraction must mean "as if this document had no
      // headings" for title derivation too (matching TextFileConnector/
      // PdfConnector/PptxConnector), not merely "no SectionEntry" —
      // firstHeading feeds the document title below.
      return;
    }
    if (result.firstHeading === null) {
      result.firstHeading = label;
    }
    while (
      headingStack.length > 0 &&
      headingStack[headingStack.length - 1]![0] >= level
    ) {
      headingStack.pop();
    }
    headingStack.push([level, label]);
    const breadcrumb = fitBreadcrumb(
      headingStack.map(([, crumb]) => crumb),
      { separator: options.headingSeparator, maxBytes: MAX_SECTION_BYTES },
    );
    if (breadcrumb !== null) {
      result.sections.push(
        new SectionEntry({ paragraph: index, section: breadcrumb }),
      );
    }
  };

  // Nested tables (a table inside one of this table's own cells) each
  // become their own separate paragraph+locator, dotted under this
  // table's own path — never inlined into this table's one paragraph of
  // text (§7.3: a table's position must stay distinguishable from its
  // container's). Numbered across the WHOLE parent table, never reset per
  // cell (a numbering-bug regression the Python twin's own tests guard
  // against). A horizontally-merged cell is NOT specially resolved here
  // (see this module's own docstring): each `w:tc` child of a `w:tr` is
  // read once, in document order.
  const handleTable = (table: XmlNode, path: readonly number[]): void => {
    const rows = xmlChildrenNamed(table, "w:tr").filter((row) => !isDeleted(row));
    const rowsText: string[] = [];
    for (const row of rows) {
      const cells = xmlChildrenNamed(row, "w:tc").map(cellText);
      if (cells.some((cell) => cell.trim() !== "")) {
        rowsText.push(tableRow(cells));
      }
    }
    if (rowsText.length > 0) {
      const index = commit(rowsText.join("\n"));
      if (index !== null && options.extractTables) {
        const locator: Locator = { kind: "table", value: path.join(".") };
        result.locators.push(new LocatorEntry({ paragraph: index, locator }));
      }
    }

    let nestedIndex = 0;
    for (const row of rows) {
      for (const cell of xmlChildrenNamed(row, "w:tc")) {
        for (const child of xmlChildren(cell)) {
          if (xmlTagName(child) === "w:tbl") {
            nestedIndex += 1;
            handleTable(child, [...path, nestedIndex]);
          }
        }
      }
    }
  };

  const documentNode = documentRoot.find(
    (node) => xmlTagName(node) === "w:document",
  );
  const bodyNode = documentNode
    ? xmlFirstChildNamed(documentNode, "w:body")
    : null;
  if (bodyNode === null) {
    // A part with no WordprocessingML `w:document`/`w:body` (an ISO
    // Strict file, or another root) has no body python-docx can walk, so
    // the Python twin fails it as corrupt rather than empty.
    throw new Error(`${documentPart} has no w:document/w:body root element`);
  }
  result.holdsUnreadText = holdsTextTheWalkDoesNotRead(bodyNode);
  replaceWrappersByContent(bodyNode, wrappedContent);
  let tableCounter = 0;
  for (const item of xmlChildren(bodyNode)) {
    const tag = xmlTagName(item);
    if (tag === "w:p") {
      const level = headingLevel(item, styleNames);
      if (level !== null) {
        handleHeading(item, level);
      } else {
        commit(paragraphText(item));
      }
    } else if (tag === "w:tbl") {
      tableCounter += 1;
      handleTable(item, [tableCounter]);
    }
  }

  return result;
}

function partialExtractionMessage(
  markerCounts: ReadonlyMap<string, number>,
  holdsUnreadText: boolean,
): string | null {
  const kinds = PARTIAL_CONTENT_MARKERS.filter(
    ([name]) => (markerCounts.get(name) ?? 0) > 0,
  ).map(([, kind]) => kind);
  if (holdsUnreadText) {
    kinds.push(UNREAD_TEXT_KIND);
  }
  if (kinds.length === 0) {
    return null;
  }
  return `${kinds.join(", ")} content is present but not extracted by this connector`;
}

// -- connector ---------------------------------------------------------------

export interface DocxConnectorOptions {
  /** Whether a detected heading paragraph's breadcrumb becomes a
   * {@link SectionEntry} — the heading's own text is always kept as an
   * ordinary paragraph in `text` either way. Default `true`. */
  extractHeadings?: boolean;
  /** Joins a breadcrumb's levels. Default `" > "`. */
  headingSeparator?: string;
  /** Whether a table paragraph carries its `{"kind": "table"}` locator —
   * the table's row/cell text is always extracted as its own paragraph
   * either way, same posture. Default `true`. */
  extractTables?: boolean;
  /** Caps the raw file size checked before any parsing. Default 64 MiB. */
  maxFileBytes?: number;
}

/** Reference connector for `.docx` files (issue #350). */
export class DocxConnector implements Connector {
  readonly parser: string = PARSER_NAME;
  readonly parserVersion: string = PARSER_VERSION;

  private readonly extractHeadings: boolean;
  private readonly headingSeparator: string;
  private readonly extractTables: boolean;
  private readonly maxFileBytes: number;

  constructor(options: DocxConnectorOptions = {}) {
    this.extractHeadings = options.extractHeadings ?? true;
    this.headingSeparator = options.headingSeparator ?? " > ";
    this.extractTables = options.extractTables ?? true;
    this.maxFileBytes = options.maxFileBytes ?? DEFAULT_MAX_FILE_BYTES;
  }

  supports(reference: string): boolean {
    return SUPPORTED_SUFFIXES.has(suffixOf(reference));
  }

  private async optionsDigestValue(): Promise<string> {
    return optionsDigest({
      extract_headings: this.extractHeadings,
      heading_separator: this.headingSeparator,
      extract_tables: this.extractTables,
      max_file_bytes: this.maxFileBytes,
    });
  }

  /**
   * The digest `read` would stamp into
   * `fingerprint_inputs.parse_options_digest` for THIS instance's
   * effective config, computable without reading anything (ADR 0007
   * §6.3).
   */
  async parseOptionsDigest(): Promise<string> {
    return this.optionsDigestValue();
  }

  private async fingerprint(
    rawContentSha256: string,
  ): Promise<FingerprintInputs> {
    return new FingerprintInputs({
      rawContentSha256,
      parser: this.parser,
      parserVersion: this.parserVersion,
      parseOptionsDigest: await this.optionsDigestValue(),
    });
  }

  private async failureDocument(fields: {
    source: string;
    displayName: string;
    code: DiagnosticCode;
    message: string;
    rawContentSha256: string;
    contentType: string | null;
  }): Promise<ConnectorDocument> {
    return new ConnectorDocument({
      source: fields.source,
      text: "",
      metadata: new ConnectorMetadata({
        originUri: fields.source,
        displayName: fields.displayName,
        contentType: fields.contentType,
      }),
      fingerprintInputs: await this.fingerprint(fields.rawContentSha256),
      diagnostics: [
        new Diagnostic({
          code: fields.code,
          message: fields.message,
          source: fields.source,
        }),
      ],
    });
  }

  async read(reference: string): Promise<ConnectorDocument> {
    // Loaded first, unconditionally — the closest a `read`-time dynamic
    // import can get to the Python twin's construction-time `ImportError`
    // (a TS constructor cannot `await`, so it cannot gate synchronously).
    const deps = await loadOoxmlDeps();

    // As in every other file connector: `reference` itself is the source
    // id (ADR 0007 §6.1); path helpers are only ever used for filesystem
    // access below, never for identity.
    const source = fileSourceId(reference);
    const displayName = basenameOf(reference);
    const emptySha256 = await sha256HexBytes(new Uint8Array(0));

    const failure = (
      code: DiagnosticCode,
      message: string,
      rawContentSha256: string = emptySha256,
      contentType: string | null = CONTENT_TYPE,
    ): Promise<ConnectorDocument> =>
      this.failureDocument({
        source,
        displayName,
        code,
        message,
        rawContentSha256,
        contentType,
      });

    const sourceDiagnostic = checkSourceId(source);
    if (sourceDiagnostic !== null) {
      return failure(sourceDiagnostic.code, sourceDiagnostic.message);
    }

    if (!this.supports(reference)) {
      // Unlike every other failure below, the extension mismatch here is
      // affirmative evidence the file is NOT a DOCX — content_type stays
      // unclaimed (null) rather than asserting a MIME type this connector
      // has no basis for.
      return failure(
        "unsupported_format",
        `unsupported extension ${JSON.stringify(suffixOf(reference))} (only .docx)`,
        emptySha256,
        null,
      );
    }

    const { stat, readFile } = await import("node:fs/promises");

    let size: number;
    try {
      size = (await stat(reference)).size;
    } catch (error) {
      return failure("unreadable", String(error));
    }
    if (size > this.maxFileBytes) {
      return failure(
        "content_too_large",
        `${size} bytes exceeds the ${this.maxFileBytes}-byte file cap`,
      );
    }

    let raw: Uint8Array;
    try {
      raw = new Uint8Array(await readFile(reference));
    } catch (error) {
      return failure("unreadable", String(error));
    }
    // The raw bytes, before parsing — ADR 0007 §5's connector-native
    // checkpoint fingerprint, deliberately distinct from any hash of the
    // extracted text (§6.2).
    const rawContentSha256 = await sha256HexBytes(raw);

    if (startsWithOle2Magic(raw)) {
      return failure(
        "encrypted",
        "the document requires a password this connector does not have",
        rawContentSha256,
      );
    }

    let body: BodyResult;
    const markerCounts = new Map<string, number>();
    let coreTitle: string | null;
    try {
      const entries = unzipBounded(raw);
      // Every part is found as python-docx finds it, through the
      // package's relationships, never at the path Word happens to use
      // (issue #1125).
      const contentTypeOf = contentTypesOf(deps, entries);
      const documentPart = documentPartName(deps, entries);
      const documentType = contentTypeOf(documentPart);
      if (documentType !== WORD_DOCUMENT_CONTENT_TYPE) {
        throw new Error(
          `${documentPart} is not a Word document: its content type is ${documentType}`,
        );
      }
      // The package check has refused a document part the package lacks.
      checkPackageAsLoaded(deps, entries, contentTypeOf);
      const documentXmlBytes = entries[documentPart]!;
      const documentRoot = parseXmlPart(
        deps,
        documentXmlBytes,
        documentPart,
      );
      countElements(documentRoot, MARKER_NAMES, markerCounts);

      const stylesPart = soleRelatedPart(
        deps,
        entries,
        partRelsName(documentPart),
        partDir(documentPart),
        STYLES_RELATIONSHIP,
      );
      const stylesXmlBytes = stylesPart !== null ? entries[stylesPart] : undefined;
      // A styles part of another content type has no styles for
      // python-docx to give, so no paragraph gets a style name and only a
      // paragraph's own outline level can make it a heading (issue #1140).
      const styleNames =
        stylesXmlBytes &&
        isPartOfType(deps, stylesXmlBytes, stylesPart!, contentTypeOf, STYLES_CONTENT_TYPE)
          ? parseStyleNames(deps, stylesXmlBytes, stylesPart!)
          : new Map<string, string>();

      body = buildBody(documentRoot, documentPart, styleNames, {
        extractHeadings: this.extractHeadings,
        headingSeparator: this.headingSeparator,
        extractTables: this.extractTables,
      });
      coreTitle = readCoreTitle(deps, entries, contentTypeOf);
    } catch (error) {
      if (error instanceof DecompressedSizeExceededError) {
        return failure("content_too_large", error.message, rawContentSha256);
      }
      // A grab-bag of zip/XML failures for a malformed package, none
      // sharing a common base — every such failure is still this
      // document's own structure failing to parse.
      return failure("corrupt", String(error), rawContentSha256);
    }

    if (body.paragraphs.length === 0) {
      return failure(
        "ocr_required",
        "no extractable text (an image-only document, or a genuinely empty one)",
        rawContentSha256,
      );
    }

    const text = body.paragraphs.join("\n\n");
    if (byteLen(text) > MAX_PASSAGE_BYTES) {
      return failure(
        "content_too_large",
        `${byteLen(text)} bytes of extracted text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
        rawContentSha256,
      );
    }

    const diagnostics: Diagnostic[] = [];
    const partialMessage = partialExtractionMessage(markerCounts, body.holdsUnreadText);
    if (partialMessage !== null) {
      diagnostics.push(
        new Diagnostic({
          code: "partial_extraction",
          message: partialMessage,
          source,
        }),
      );
    }

    return new ConnectorDocument({
      source,
      text,
      locators: body.locators,
      sections: body.sections,
      metadata: new ConnectorMetadata({
        originUri: source,
        displayName,
        title: coreTitle ?? body.firstHeading,
        contentType: CONTENT_TYPE,
      }),
      fingerprintInputs: await this.fingerprint(rawContentSha256),
      diagnostics,
    });
  }
}
