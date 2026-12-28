/**
 * The PPTX connector (ADR 0007 §5/§7/§8/§10, issue #352): `.pptx` files
 * into {@link ConnectorDocument}, preserving slide number, slide title,
 * and speaker notes. The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors.pptx` module (issue #415).
 *
 * The Python twin parses through `python-pptx`'s object model
 * (`presentation.slides`, `slide.shapes`, `shape.text_frame`, …). As with
 * `docx.ts`, Node has no equivalent OOXML library, so this port reads the
 * same OOXML parts directly — the presentation part (found, as
 * python-pptx finds it, through the package's relationships; PowerPoint
 * writes it at `ppt/presentation.xml`) (+ its own `.rels`, for slide
 * order), each `ppt/slides/slideN.xml` (+ its own
 * `.rels`, for a speaker-notes relationship), and each referenced
 * `ppt/notesSlides/notesSlideN.xml` — through the same dynamically
 * `import()`-ed optional dep `docx.ts` uses (`fast-xml-parser`'s
 * `XMLParser`/`XMLValidator`).
 *
 * A slide's shapes are walked in `p:spTree`'s own child order (the slide
 * part's XML document order — the same "trust the format's own
 * structure, never re-sort by position" posture `docx.ts`'s body walk
 * already takes), recursing into a `p:grpSp` group shape's own nested
 * shapes. Of an `mc:AlternateContent` in a slide's or a group's shape
 * tree, the shapes of the one alternative PowerPoint shows are read in its
 * place: the first choice, or the fallback when there is none (issue
 * #1307). Each non-empty paragraph (`a:p`) in a text-frame shape (`p:sp`
 * with a `p:txBody`) becomes its own paragraph in `text` — the same
 * one-paragraph-per-`<a:p>` granularity `docx.ts` keeps for `<w:p>` — and
 * a table (a `p:graphicFrame` whose `a:graphicData/@uri` names the table
 * namespace) becomes exactly ONE paragraph, its rows joined with `\n`,
 * each row `| a | b |` (`tableRow`), the same convention `docx.ts` already uses for a
 * `<w:tbl>`.
 *
 * ADR 0007 §7.2 allows at most one locator per paragraph; this connector
 * spends that budget distinguishing a slide's own body (including its
 * table(s)) from its speaker notes, rather than — as `docx.ts` does for
 * its own, page-less format — distinguishing a table from ordinary body
 * text. Every body paragraph on slide N (an ordinary text-frame paragraph
 * or a table) carries `{"kind": "slide", "value": "N"}`; a slide's
 * speaker notes are read as their own paragraph(s), each carrying
 * `{"kind": "speaker_notes", "value": "N"}` (ADR 0007 §7.3: "never folded
 * into the paragraph next to it") — appended immediately after that
 * slide's own body paragraphs, never interleaved with the next slide's.
 * A slide's title placeholder — the first direct `p:sp` child of
 * `p:spTree` carrying a `p:ph` whose `idx` is 0 (explicit, or omitted:
 * `idx` defaults to 0, the OOXML convention a genuine PowerPoint/
 * `python-pptx` title placeholder relies on) — is read like any other
 * text-frame shape (its text stays an ordinary body paragraph, carrying
 * the same `slide` locator as everything else on that slide) and,
 * additionally, becomes a {@link SectionEntry} anchored at its own first
 * paragraph — the same "prose heading, unchanged meaning" ADR 0007 §7.1
 * keeps `section` to.
 *
 * No OCR engine, no rasterizer: a presentation left with no extractable
 * text after the walk (e.g. an image-only deck) degrades to
 * `ocr_required` with empty text. Encrypted (password-protected) PPTX
 * files use the same MS-OFFCRYPTO OLE2/CFB container every other Office
 * format does, recognized by its own magic bytes and reported `encrypted`
 * before ever handing the bytes to the zip/XML parsers, the same posture
 * `docx.ts` already takes.
 *
 * A chart's own data lives in a separate `chartN.xml` part, which this
 * connector opens and turns into one table-shaped paragraph carrying the
 * slide's `slide` locator (ADR 0059, issue #1117; see `chart.ts`) — a
 * chart that cannot be read, or whose rows pass `maxChartRows`, is named
 * in `partial_extraction` instead of failing the deck. The arrowed
 * connectors glued to two steps on a slide become one `| Step | Next step |`
 * paragraph after its body (ADR 0064; see `flow.ts`). A SmartArt
 * diagram's own text lives in a separate diagram data part, and an
 * embedded/linked OLE object's content is opaque entirely — neither
 * reachable through this connector's own shape walk. A slide referencing
 * either is named in a single `partial_extraction` diagnostic rather than
 * silently short-changed, the same "structurally present but not walked"
 * posture `docx.ts` already takes for footnote/endnote/comment/text-box
 * content. A picture's own visual content is simply not text this
 * connector can read; a picture-only slide contributes no paragraphs of
 * its own, the same silent-omission posture `docx.ts` already takes for
 * an image.
 *
 * `.ppt` (legacy binary) and `.pptm` (macro-enabled) are both
 * `unsupported_format` — only the plain `.pptx` OOXML format is read.
 */

import type { Locator } from "taguru";

import { MAX_PASSAGE_BYTES } from "../extract.js";
import {
  CHART_GRAPHIC_DATA_URI,
  chartText,
  DEFAULT_MAX_CHART_ROWS,
} from "./chart.js";
import { flowText } from "./flow.js";
import type { Connector } from "./protocol.js";
import {
  byteLen,
  checkXmlDepth,
  DecompressedSizeExceededError,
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
  shownAlternativeContent,
} from "./xml-wrappers.js";

export const PARSER_NAME = "taguru-pptx-connector";
// 1.1.0: charts become table-shaped paragraphs (ADR 0059).
// 1.2.0: elements and prefixed attributes match by namespace, not by the
// prefix a part is written with (issue #1119).
// 1.3.0: unread content (charts not walked, SmartArt, embedded objects) is
// found by namespace too (issue #1122).
// 1.4.0: a chart frame the walk reached counts by the chart reference it
// reads, not as one chart, so a frame with none no longer hides an unread
// chart (issue #1124).
// 1.5.0: the presentation and core-properties parts are found through the
// package's relationships, not at fixed paths (issue #1128).
// 1.6.0: a presentation part whose content type is not a presentation's
// is corrupt, as python-pptx refuses it (issue #1129).
// 1.7.0: a slide part of another content type is corrupt, and a notes or
// core-properties part of another type gives no notes or no core title,
// as python-pptx loads it as a plain part (issue #1140).
// 1.8.0: the whole package is checked as python-pptx checks it on opening
// it, so an untyped part, a broken XML part or a broken `.rels` in a part
// this connector never reads is corrupt too (issue #1141).
// 1.9.0: numeric character references (`&#26376;`) are decoded, as python-pptx
// decodes them, and a part holding a reference XML forbids (an undefined
// entity such as `&nbsp;`, or `&#0;`) is corrupt (issue #1152).
// 1.10.0: blank lines and a paragraph's edges are judged by Unicode's
// White_Space, as the paragraph splitter judges them (PR #1163).
// 1.11.0: connectors glued to two steps become a flow paragraph (ADR 0064).
// 1.12.0: a part reads up to 256 elements deep, as python-pptx reads it
// (issue #1164).
// 1.13.0: every part passes the XML gate both languages share: a DTD, an
// encoding other than UTF-8 or UTF-16, a declaration its bytes disagree
// with or a character XML forbids makes it corrupt (ADR 0065).
// 1.14.0: the members are the ones the package's central directory lists, as
// Python's `zipfile` finds them, never bytes inside a member; a package
// that directory, a member's local header, size or CRC-32 contradicts is
// corrupt (issue #1306).
// 1.15.0: a shape inside `mc:AlternateContent` in a slide's, a group's or
// the notes' shape tree is read, from the one alternative PowerPoint shows
// (issue #1307).
export const PARSER_VERSION = "1.15.0";

const SUPPORTED_SUFFIXES: ReadonlySet<string> = new Set([".pptx"]);
const CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.presentationml.presentation";

// The raw-file cap, checked before any parsing — same two-cap shape
// docx.ts uses for the same reason.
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

// MS-OFFCRYPTO password-protected Office documents (including .pptx) are
// re-packaged as a whole OLE2/Compound File Binary container, not a zip —
// the same magic number docx.ts already checks for the same reason.
const OLE2_MAGIC = Uint8Array.from([
  0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1,
]);

// Content this connector's own shape walk cannot reach at all — named in
// a single `partial_extraction` diagnostic rather than silently omitted.
// Every marker is an element counted by namespace in the slides the walk
// read (issue #1122), whatever prefix a slide binds it to: a chart's own
// data lives in a separate `chartN.xml` part; a SmartArt diagram's own
// text lives in a separate diagram data part (`dgm:relIds` is the
// reference PowerPoint itself leaves in the slide, pointing at it); an
// embedded/linked OLE object's content is opaque to this connector
// entirely. With chart extraction on (ADR 0059), charts are read, so
// `chart` is named only for references the shape walk never reached.
const PARTIAL_CONTENT_MARKERS: ReadonlyArray<readonly [string, string]> = [
  ["c:chart", "chart"],
  ["dgm:relIds", "SmartArt diagram"],
  ["p:oleObj", "embedded object"],
];
const MARKER_NAMES: ReadonlySet<string> = new Set(
  PARTIAL_CONTENT_MARKERS.map(([name]) => name),
);

// python-pptx's own `_shape_tags` (oxml/shapes/groupshape.py): the shape
// element tags recognized as children of a `p:spTree`/`p:grpSp` — used
// here only to skip non-shape metadata siblings (`p:nvGrpSpPr`,
// `p:grpSpPr`) when walking a shape tree's direct children.
const SHAPE_TAGS: ReadonlySet<string> = new Set([
  "p:sp",
  "p:grpSp",
  "p:graphicFrame",
  "p:cxnSp",
  "p:pic",
  "p:contentPart",
]);

/** Replaces each `mc:AlternateContent` right in `shapeTree`, and in the
 * groups the shape walk enters from it, by the shapes of its shown
 * alternative, and returns what such an element held outside any
 * alternative: it is not shown, but its markers still count. */
function showOneAlternativeOfEachShape(shapeTree: XmlNode): XmlNode[] {
  const outsideAnyAlternative: XmlNode[] = [];
  replaceWrappersByContent(
    shapeTree,
    (node) => {
      if (xmlTagName(node) !== MC_ALTERNATE_CONTENT) {
        return null;
      }
      for (const child of xmlChildren(node)) {
        if (!MC_ALTERNATIVE_TAGS.has(xmlTagName(child) ?? "")) {
          outsideAnyAlternative.push(child);
        }
      }
      return shownAlternativeContent(node);
    },
    (tag) => tag === "p:grpSp",
  );
  return outsideAnyAlternative;
}

const TABLE_GRAPHIC_DATA_URI =
  "http://schemas.openxmlformats.org/drawingml/2006/table";
const NOTES_SLIDE_RELATIONSHIP_SUFFIX = "/notesSlide";
const CHART_RELATIONSHIP_SUFFIX = "/chart";

// -- minimal preserveOrder XML node helpers (duplicated from docx.ts on --
// -- purpose — see that module's own note on why) --------------------------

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

function suffixOf(reference: string): string {
  const lastSlash = Math.max(
    reference.lastIndexOf("/"),
    reference.lastIndexOf("\\"),
  );
  const base = lastSlash >= 0 ? reference.slice(lastSlash + 1) : reference;
  const dotIndex = base.lastIndexOf(".");
  return dotIndex > 0 ? base.slice(dotIndex).toLowerCase() : "";
}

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

/** Loads the optional OOXML dep ONLY when a `.pptx` is actually
 * about to be parsed — see docx.ts's own `loadOoxmlDeps` for the full
 * rationale (identical here, duplicated rather than shared so this
 * module never depends on docx.ts). */
async function loadOoxmlDeps(): Promise<OoxmlDeps> {
  try {
    const { XMLParser, XMLValidator } = await import("fast-xml-parser");
    return { XMLParser, XMLValidator };
  } catch (error) {
    throw new Error(
      "PptxConnector requires fast-xml-parser — install with npm install fast-xml-parser",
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
 * throwing when they fail the shared XML gate (`xml-text.ts`) or aren't
 * well-formed XML, as python-pptx's eager lxml loading refuses the deck.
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
  // prefixed lookup in this module (`p:sp`, `@_r:id`) matches a part
  // written with a default namespace or another prefix, as the Python
  // twin's namespace-aware parser does (issue #1119).
  try {
    return canonicalNames(nodes);
  } catch (error) {
    throw new Error(`malformed XML in ${partName}: ${(error as Error).message}`);
  }
}

/** The folder a part sits in (`ppt/slides` for `ppt/slides/slide1.xml`),
 * which its relationships' relative targets resolve against. */
function partDir(partName: string): string {
  const slash = partName.lastIndexOf("/");
  return slash < 0 ? "" : partName.slice(0, slash);
}

/** Resolves an OOXML relationship `Target` (as found in a `.rels` part)
 * against the directory containing the part that declared it — e.g.
 * `resolveOoxmlTarget("ppt/slides", "../notesSlides/notesSlide1.xml")`
 * `=== "ppt/notesSlides/notesSlide1.xml"`. */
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

interface OoxmlRelationship {
  type: string;
  target: string;
  /** `TargetMode="External"`: the target is a URI, not a part. */
  external: boolean;
}

function parseRelationships(
  deps: OoxmlDeps,
  relsXmlBytes: Uint8Array,
  partName: string,
): ReadonlyMap<string, OoxmlRelationship> {
  const map = new Map<string, OoxmlRelationship>();
  const root = parseXmlPart(deps, relsXmlBytes, partName);
  const relsNode = root.find((node) => xmlTagName(node) === "Relationships");
  if (!relsNode) {
    // python-pptx cannot load such a part, so the Python twin fails the
    // deck as corrupt rather than reading it with no relationships.
    throw new Error(`${partName} has no Relationships root element`);
  }
  for (const rel of xmlChildrenNamed(relsNode, "Relationship")) {
    const attrs = xmlAttrs(rel);
    const id = attrs["@_Id"];
    const type = attrs["@_Type"];
    const target = attrs["@_Target"];
    if (id && type && target) {
      map.set(id, { type, target, external: attrs["@_TargetMode"] === "External" });
    }
  }
  return map;
}

/** The `.rels` part holding `partName`'s own relationships. */
function partRelsName(partName: string): string {
  const dir = partDir(partName);
  const file = partName.slice(partName.lastIndexOf("/") + 1);
  return dir === "" ? `_rels/${file}.rels` : `${dir}/_rels/${file}.rels`;
}

// The relationship types python-pptx follows from the package itself
// (issue #1128): to the presentation part and to the core properties.
// Compared whole, as python-pptx does, so a Strict-namespace type matches
// neither.
const OFFICE_DOCUMENT_RELATIONSHIP =
  "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const CORE_PROPERTIES_RELATIONSHIP =
  "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties";
const PACKAGE_RELS = "_rels/.rels";

// The content types python-pptx opens as a presentation (issue #1129):
// a presentation and a macro-enabled one. A template or slide show is
// refused, so it is corrupt here too.
const PRESENTATION_CONTENT_TYPES: ReadonlySet<string> = new Set([
  "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
  "application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml",
]);
// python-pptx picks each part's class by its exact content type (issue
// #1140); a part of any other type has no slide, notes or core properties
// to give.
const SLIDE_CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const NOTES_SLIDE_CONTENT_TYPE =
  "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml";
const CORE_PROPERTIES_CONTENT_TYPE =
  "application/vnd.openxmlformats-package.core-properties+xml";
// The content types python-pptx loads as XML parts (the `XmlPart` classes
// in its `PartFactory` map; images and media are loaded as bytes). It
// parses such a part when it opens the package, so one that is not
// well-formed is corrupt whichever of these types it carries; a part of
// an unlisted type loads as a plain `Part`, never parsed.
const XML_PART_CONTENT_TYPES: ReadonlySet<string> = new Set([
  ...PRESENTATION_CONTENT_TYPES,
  "application/vnd.openxmlformats-officedocument.presentationml.template.main+xml",
  "application/vnd.openxmlformats-officedocument.presentationml.slideshow.main+xml",
  CORE_PROPERTIES_CONTENT_TYPE,
  "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml",
  NOTES_SLIDE_CONTENT_TYPE,
  SLIDE_CONTENT_TYPE,
  "application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml",
  "application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml",
  "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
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
 * looked up as python-pptx looks them up: an `Override` for the part name
 * first, then a `Default` for its extension, both matched without regard
 * to case, the last entry winning a repeat. A package with no
 * `[Content_Types].xml`, or with an `Override` or `Default` missing a
 * required attribute (`PartName`/`Extension`, `ContentType`), is corrupt,
 * as python-pptx refuses to load it; so is looking up a part that has no
 * content type, since python-pptx looks up every part it loads. */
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
    const isOverride = tag === `${CONTENT_TYPES_NS}Override`;
    if (!isOverride && tag !== `${CONTENT_TYPES_NS}Default`) {
      continue;
    }
    const attrs = xmlAttrs(node);
    const key = attrs[isOverride ? "@_PartName" : "@_Extension"];
    const contentType = attrs["@_ContentType"];
    if (key === undefined || contentType === undefined) {
      throw new Error(
        `${CONTENT_TYPES_PART} has ${isOverride ? "an Override" : "a Default"} missing a required attribute`,
      );
    }
    (isOverride ? overrides : defaults).set(key.toLowerCase(), contentType);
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

/** The part names the package's own `_rels/.rels` relates to under
 * `type`, in document order, with `null` for an external relationship
 * (its target is a URI, not a part). An internal relationship whose
 * target part is not in the package is skipped, as python-pptx skips it
 * when it loads the package (a plugin "removes" one by pointing it at
 * `/ppt/NULL`); an external one is kept, and counts. A package with no
 * `_rels/.rels` relates nothing. */
function packageRelatedParts(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  type: string,
): (string | null)[] {
  const bytes = entries[PACKAGE_RELS];
  if (!bytes) {
    return [];
  }
  const targets: (string | null)[] = [];
  for (const rel of parseRelationships(deps, bytes, PACKAGE_RELS).values()) {
    if (rel.type !== type) {
      continue;
    }
    if (rel.external) {
      targets.push(null);
      continue;
    }
    const part = resolveOoxmlTarget("", rel.target);
    if (entries[part] !== undefined) {
      targets.push(part);
    }
  }
  return targets;
}

/** Checks the package as python-pptx checks it on opening it (issue
 * #1141), so a file it refuses is corrupt here too, even where the fault
 * lies in a part this connector never reads (a slide layout or master).
 * From the package's own relationships it follows every internal
 * relationship, part by part, reading each part's `.rels`; each part it
 * reaches that the package holds must have a content type, and one of a
 * type python-pptx loads as XML must be well-formed. A target the package
 * does not hold is passed over, as python-pptx passes it over. Each part
 * is checked once. Every `Relationship` element is followed, even one
 * whose `Id` repeats another's, and one missing its `Id`, `Type` or
 * `Target` is corrupt, as python-pptx requires all three. */
function checkPackageAsLoaded(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
): void {
  const visited = new Set<string>();
  const pending: string[] = [""]; // "" is the package itself
  while (pending.length > 0) {
    const source = pending.pop()!;
    const relsName = source === "" ? PACKAGE_RELS : partRelsName(source);
    const relsBytes = entries[relsName];
    if (!relsBytes) {
      continue;
    }
    const relsRoot = parseXmlPart(deps, relsBytes, relsName);
    const relsNode = relsRoot.find((node) => xmlTagName(node) === "Relationships");
    if (!relsNode) {
      throw new Error(`${relsName} has no Relationships root element`);
    }
    for (const element of xmlChildrenNamed(relsNode, "Relationship")) {
      const attrs = xmlAttrs(element);
      const relTarget = attrs["@_Target"];
      if (attrs["@_Id"] === undefined || attrs["@_Type"] === undefined || relTarget === undefined) {
        throw new Error(`${relsName} has a Relationship missing its Id, Type or Target`);
      }
      if (attrs["@_TargetMode"] === "External") {
        continue;
      }
      const target = resolveOoxmlTarget(partDir(source), relTarget);
      if (visited.has(target)) {
        continue;
      }
      visited.add(target);
      const bytes = entries[target];
      if (bytes) {
        if (XML_PART_CONTENT_TYPES.has(contentTypeOf(target))) {
          parseXmlPart(deps, bytes, target);
        }
      }
      // python-pptx reads the `.rels` of a target it does not hold too.
      pending.push(target);
    }
  }
}

/** The presentation part: the one target of the package's officeDocument
 * relationship. None, more than one, or an external one is corrupt, as
 * python-pptx refuses all three. */
function presentationPartName(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
): string {
  if (entries[PACKAGE_RELS] === undefined) {
    throw new Error(`missing required part ${PACKAGE_RELS}`);
  }
  const targets = packageRelatedParts(deps, entries, OFFICE_DOCUMENT_RELATIONSHIP);
  if (targets.length !== 1) {
    throw new Error(
      `${PACKAGE_RELS} has ${targets.length} officeDocument relationships, not 1`,
    );
  }
  const part = targets[0]!;
  if (part === null) {
    throw new Error(`${PACKAGE_RELS} has an external officeDocument relationship`);
  }
  return part;
}

// -- run/paragraph text --------------------------------------------------

/** An `a:p` node's own text: `a:r` runs' `a:t` text verbatim, `a:br` as
 * `"\v"` (a vertical tab — PowerPoint's own soft-carriage-return
 * encoding), `a:fld` (a slide-number/date field) as its own cached
 * `a:t` text — mirrors `python-pptx`'s `_Paragraph.text` exactly
 * (`content_children`: `a:r`/`a:br`/`a:fld`, direct children only). */
function paragraphText(paragraph: XmlNode): string {
  let text = "";
  for (const child of xmlChildren(paragraph)) {
    const tag = xmlTagName(child);
    if (tag === "a:r" || tag === "a:fld") {
      const tNode = xmlFirstChildNamed(child, "a:t");
      text += tNode ? xmlTextOf(tNode) : "";
    } else if (tag === "a:br") {
      text += "\v";
    }
  }
  return text;
}

/** Whether `partName`, related to the reader as the part of `wantedType`,
 * is of that type. If it is of another type python-pptx loads as XML, its
 * XML is still checked, as python-pptx parses it on opening the package:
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
 * `null` when there is no such part, more than one, an external one, or
 * one whose content type is not core properties'. In the last three cases
 * python-pptx raises (a part of another type has no core properties to
 * give), and the Python twin degrades that error to "no title" too. With
 * none, python-pptx makes a default part titled "PowerPoint Presentation"
 * and the Python twin returns that title; this port does not copy it. */
function readCoreTitle(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
): string | null {
  const targets = packageRelatedParts(deps, entries, CORE_PROPERTIES_RELATIONSHIP);
  const partName = targets.length === 1 ? targets[0]! : null; // null: external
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

// -- slide order (the presentation part + its own .rels) -------------------

/** The ordered list of `ppt/slides/slideN.xml`-shaped part names, in the
 * order `p:sldIdLst/p:sldId` gives them (resolved through the
 * presentation part's own `.rels`; the presentation part itself is found,
 * as python-pptx finds it, through the package's relationships, and
 * PowerPoint writes it at `ppt/presentation.xml`) — mirrors what `python-pptx`'s own
 * `presentation.slides` iterates, NOT simply the numeric order of
 * `slideN.xml` file names (which happen to coincide in every fixture this
 * port's own tests build, but are not guaranteed to in general). */
function slidePartOrder(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
): string[] {
  const presentationPart = presentationPartName(deps, entries);
  const presentationType = contentTypeOf(presentationPart);
  if (!PRESENTATION_CONTENT_TYPES.has(presentationType)) {
    throw new Error(
      `${presentationPart} is not a PowerPoint presentation: its content type is ${presentationType}`,
    );
  }
  const presentationBytes = entries[presentationPart];
  if (!presentationBytes) {
    throw new Error(`missing required part ${presentationPart}`);
  }
  const presRoot = parseXmlPart(
    deps,
    presentationBytes,
    presentationPart,
  );
  const presentationNode = presRoot.find(
    (node) => xmlTagName(node) === "p:presentation",
  );
  if (!presentationNode) {
    throw new Error(`${presentationPart} has no p:presentation root element`);
  }
  const relsName = partRelsName(presentationPart);
  const relsBytes = entries[relsName];
  const rels = relsBytes
    ? parseRelationships(deps, relsBytes, relsName)
    : new Map<string, OoxmlRelationship>();

  const sldIdLst = xmlFirstChildNamed(presentationNode, "p:sldIdLst");
  const order: string[] = [];
  if (sldIdLst) {
    for (const sldId of xmlChildrenNamed(sldIdLst, "p:sldId")) {
      const rId = xmlAttrs(sldId)["@_r:id"];
      const rel = rId !== undefined ? rels.get(rId) : undefined;
      if (rel) {
        order.push(resolveOoxmlTarget(partDir(presentationPart), rel.target));
      }
    }
  }
  return order;
}

// -- title placeholder ----------------------------------------------------

/** The slide's title placeholder shape node, or `null` — mirrors
 * `python-pptx`'s `SlideShapes.title`: the first DIRECT `p:sp` child of
 * `spTree` (never descending into a `p:grpSp`) carrying a `p:ph` whose
 * `idx` is 0 — `idx` defaults to 0 when omitted (the OOXML default, and
 * the convention a real title placeholder relies on: it typically omits
 * `idx` entirely, only setting `@type="title"`/`"ctrTitle"`). */
function findTitleShapeNode(spTree: XmlNode): XmlNode | null {
  for (const child of xmlChildren(spTree)) {
    if (xmlTagName(child) !== "p:sp") {
      continue;
    }
    const nvSpPr = xmlFirstChildNamed(child, "p:nvSpPr");
    const nvPr = nvSpPr ? xmlFirstChildNamed(nvSpPr, "p:nvPr") : null;
    const ph = nvPr ? xmlFirstChildNamed(nvPr, "p:ph") : null;
    if (!ph) {
      continue;
    }
    const idxAttr = xmlAttrs(ph)["@_idx"];
    const idx = idxAttr !== undefined ? Number.parseInt(idxAttr, 10) : 0;
    if (idx === 0) {
      return child;
    }
  }
  return null;
}

/** The notes slide's own notes-placeholder shape node, or `null` —
 * mirrors `python-pptx`'s `NotesSlide.notes_placeholder`: the first
 * placeholder shape (anywhere in the notes slide's own `spTree`) whose
 * `p:ph/@type` is `"body"`. */
function findNotesPlaceholder(spTree: XmlNode): XmlNode | null {
  for (const child of xmlChildren(spTree)) {
    if (xmlTagName(child) !== "p:sp") {
      continue;
    }
    const nvSpPr = xmlFirstChildNamed(child, "p:nvSpPr");
    const nvPr = nvSpPr ? xmlFirstChildNamed(nvSpPr, "p:nvPr") : null;
    const ph = nvPr ? xmlFirstChildNamed(nvPr, "p:ph") : null;
    if (ph && xmlAttrs(ph)["@_type"] === "body") {
      return child;
    }
  }
  return null;
}

function graphicDataNode(graphicFrame: XmlNode): XmlNode | null {
  const graphic = xmlFirstChildNamed(graphicFrame, "a:graphic");
  if (!graphic) {
    return null;
  }
  return xmlFirstChildNamed(graphic, "a:graphicData");
}

function graphicFrameHasTable(graphicFrame: XmlNode): boolean {
  const data = graphicDataNode(graphicFrame);
  return data !== null && xmlAttrs(data)["@_uri"] === TABLE_GRAPHIC_DATA_URI;
}

function graphicFrameHasChart(graphicFrame: XmlNode): boolean {
  const data = graphicDataNode(graphicFrame);
  return data !== null && xmlAttrs(data)["@_uri"] === CHART_GRAPHIC_DATA_URI;
}

function cellText(cell: XmlNode): string {
  const txBody = xmlFirstChildNamed(cell, "a:txBody");
  if (!txBody) {
    return "";
  }
  return xmlChildrenNamed(txBody, "a:p").map(paragraphText).join("\n");
}

/** A table (`p:graphicFrame` with a table `a:graphicData`) becomes one
 * paragraph, its rows joined with `\n`, each row `| a | b |` — mirrors
 * `docx.ts`'s own `cellText`/table-row handling exactly, over `a:tbl`/
 * `a:tr`/`a:tc` in place of `w:tbl`/`w:tr`/`w:tc`. No `a:gridSpan`/
 * `a:hMerge`/`a:vMerge` resolution — same simplification, same "no test
 * exercises a merged cell" justification, as `docx.ts`'s own `cellText`. */
function handleTable(
  graphicFrame: XmlNode,
  commit: (text: string) => number | null,
): void {
  const data = graphicDataNode(graphicFrame);
  const tbl = data ? xmlFirstChildNamed(data, "a:tbl") : null;
  if (!tbl) {
    return;
  }
  const rowsText: string[] = [];
  for (const row of xmlChildrenNamed(tbl, "a:tr")) {
    const cells = xmlChildrenNamed(row, "a:tc").map(cellText);
    if (cells.some((cell) => cell.trim() !== "")) {
      rowsText.push(tableRow(cells));
    }
  }
  if (rowsText.length > 0) {
    commit(rowsText.join("\n"));
  }
}

// -- body walk -------------------------------------------------------------

/** The one pass over every slide builds all three at once — mirrors
 * `docx.ts`'s own `BodyResult`, one paragraph-indexed pass producing
 * `paragraphs` plus paragraph-indexed `locators`/`sections` together, so
 * they can never drift out of sync with each other. */
interface BodyResult {
  paragraphs: string[];
  locators: LocatorEntry[];
  sections: SectionEntry[];
  firstTitle: string | null;
  /** One `partial_extraction` part per chart that failed or was cut
   * (ADR 0059 §2.6/§2.7), in walk order. */
  chartIssues: string[];
  /** Each committed chart paragraph's index and diagnostic label, so a
   * deck over the passage cap can leave charts out instead of failing
   * (ADR 0059 §2.6). */
  chartParagraphs: [number, string][];
  /** How many chart references (`c:chart` elements) the walk reached and
   * tried to read: the one right under each walked chart frame's
   * `a:graphicData`, read or not. The marker scan counts every `c:chart`
   * in the slides, so any excess is a reference never read (one inside
   * `mc:AlternateContent` below a frame's `a:graphicData`, say). Counting frames
   * instead would let a frame with no reference cancel out an unread one
   * (issue #1124). */
  chartRefsWalked: number;
  /** How many of each `PARTIAL_CONTENT_MARKERS` element the read slides
   * hold, by canonical name. */
  markerCounts: Map<string, number>;
}

interface BuildOptions {
  extractTitles: boolean;
  extractSpeakerNotes: boolean;
  extractTables: boolean;
  extractCharts: boolean;
  extractFlows: boolean;
  maxChartRows: number;
}

/** A chart (`p:graphicFrame` with a chart `a:graphicData`) becomes one
 * paragraph (ADR 0059; see `chart.ts`). A dangling relationship, a missing
 * part, or a part whose root is not `c:chartSpace` fails only this chart.
 * A part that is not well-formed XML throws out of `parseXmlPart` and
 * fails the deck as `corrupt` — the same rule `python-pptx`'s eager
 * package load imposes on the Python twin (ADR 0059 §2.7). */
function handleChart(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  graphicFrame: XmlNode,
  slideRels: () => ReadonlyMap<string, OoxmlRelationship>,
  slideDir: string,
  label: string,
  maxChartRows: number,
  result: BodyResult,
  commit: (text: string) => number | null,
): void {
  const data = graphicDataNode(graphicFrame);
  const chartRef = data ? xmlFirstChildNamed(data, "c:chart") : null;
  const rId = chartRef ? xmlAttrs(chartRef)["@_r:id"] : undefined;
  const rel = rId !== undefined ? slideRels().get(rId) : undefined;
  const partName =
    rel !== undefined && rel.type.endsWith(CHART_RELATIONSHIP_SUFFIX)
      ? resolveOoxmlTarget(slideDir, rel.target)
      : null;
  const bytes = partName !== null ? entries[partName] : undefined;
  if (partName === null || bytes === undefined) {
    result.chartIssues.push(`${label} could not be read`);
    return;
  }
  const root = parseXmlPart(deps, bytes, partName);
  let chart;
  try {
    chart = chartText(root, maxChartRows);
  } catch {
    result.chartIssues.push(`${label} could not be read`);
    return;
  }
  const index = commit(chart.text);
  if (index === null) {
    // A chart whose caches hold no text (a reference with no cached
    // points, or no `c:chart` at all) would otherwise vanish: with chart
    // extraction on, the marker scan no longer names charts.
    result.chartIssues.push(`${label} has no readable data`);
    return;
  }
  result.chartParagraphs.push([index, label]);
  if (chart.keptRows < chart.totalRows) {
    result.chartIssues.push(
      `${label} truncated to ${chart.keptRows} of ${chart.totalRows} rows`,
    );
  }
}

function buildSlide(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
  slidePartName: string,
  slideNumber: number,
  result: BodyResult,
  options: BuildOptions,
): void {
  const slideBytes = entries[slidePartName];
  if (!slideBytes) {
    throw new Error(`missing required part ${slidePartName}`);
  }
  const slideRoot = parseXmlPart(deps, slideBytes, slidePartName);
  const slideNode = slideRoot.find((node) => xmlTagName(node) === "p:sld");
  if (!slideNode) {
    throw new Error(`${slidePartName} has no p:sld root element`);
  }
  const cSld = xmlFirstChildNamed(slideNode, "p:cSld");
  const spTree = cSld ? xmlFirstChildNamed(cSld, "p:spTree") : null;
  const outsideAnyAlternative = spTree !== null ? showOneAlternativeOfEachShape(spTree) : [];
  countElements(slideRoot, MARKER_NAMES, result.markerCounts);
  countElements(outsideAnyAlternative, MARKER_NAMES, result.markerCounts);

  const bodyLocator: Locator = { kind: "slide", value: String(slideNumber) };

  const commit = (text: string, locator: Locator): number | null => {
    const clean = sanitizeParagraphText(text);
    if (!clean) {
      return null;
    }
    const index = result.paragraphs.length;
    result.paragraphs.push(clean);
    result.locators.push(new LocatorEntry({ paragraph: index, locator }));
    return index;
  };

  const titleElement =
    options.extractTitles && spTree !== null
      ? findTitleShapeNode(spTree)
      : null;
  let titleIndex: number | null = null;
  let titleLabel: string | null = null;
  // Charts counted in walk order, so a diagnostic names which chart on the
  // slide failed or was cut (`chart 2 on slide 1`).
  let chartCount = 0;
  // The slide's relationships, read the first time a chart needs them. A
  // malformed `.rels` part fails the deck as `corrupt`, as for notes below.
  let slideRelsCache: ReadonlyMap<string, OoxmlRelationship> | null = null;
  const slideRels = (): ReadonlyMap<string, OoxmlRelationship> => {
    if (slideRelsCache === null) {
      const relsName = partRelsName(slidePartName);
      const relsBytes = entries[relsName];
      slideRelsCache = relsBytes
        ? parseRelationships(deps, relsBytes, relsName)
        : new Map<string, OoxmlRelationship>();
    }
    return slideRelsCache;
  };

  const handleShape = (shape: XmlNode): void => {
    const tag = xmlTagName(shape);
    if (tag === "p:grpSp") {
      for (const child of xmlChildren(shape)) {
        const childTag = xmlTagName(child);
        if (childTag !== null && SHAPE_TAGS.has(childTag)) {
          handleShape(child);
        }
      }
      return;
    }
    if (
      options.extractTables &&
      tag === "p:graphicFrame" &&
      graphicFrameHasTable(shape)
    ) {
      handleTable(shape, (text) => commit(text, bodyLocator));
      return;
    }
    if (
      options.extractCharts &&
      tag === "p:graphicFrame" &&
      graphicFrameHasChart(shape)
    ) {
      chartCount += 1;
      // The one reference handleChart reads (the first `c:chart` right
      // under `a:graphicData`), or none.
      const data = graphicDataNode(shape);
      if (data !== null && xmlFirstChildNamed(data, "c:chart") !== null) {
        result.chartRefsWalked += 1;
      }
      handleChart(
        deps,
        entries,
        shape,
        slideRels,
        partDir(slidePartName),
        `chart ${chartCount} on slide ${slideNumber}`,
        options.maxChartRows,
        result,
        (text) => commit(text, bodyLocator),
      );
      return;
    }
    if (tag !== "p:sp") {
      return; // only a p:sp shape can have a text frame
    }
    const isTitle = titleElement !== null && shape === titleElement;
    const txBody = xmlFirstChildNamed(shape, "p:txBody");
    if (!txBody) {
      return;
    }
    for (const paragraph of xmlChildrenNamed(txBody, "a:p")) {
      const index = commit(paragraphText(paragraph), bodyLocator);
      if (index === null) {
        continue;
      }
      if (isTitle && titleIndex === null) {
        // The committed (sanitized) paragraph text, not the raw
        // `paragraphText(paragraph)` — sanitizeParagraphText can collapse
        // an interior blank-line run, and the section label must match
        // what `result.paragraphs[index]` actually holds.
        const label = result.paragraphs[index]!;
        if (byteLen(label) <= MAX_SECTION_BYTES) {
          titleIndex = index;
          titleLabel = label;
        }
      }
    }
  };

  if (spTree !== null) {
    for (const shape of xmlChildren(spTree)) {
      const tag = xmlTagName(shape);
      if (tag !== null && SHAPE_TAGS.has(tag)) {
        handleShape(shape);
      }
    }
  }

  if (options.extractFlows) {
    // ADR 0064 §2.5: the slide's flow steps, after its body and before its
    // notes, read from the slide part already parsed above.
    const flow = flowText(slideRoot, MAX_PASSAGE_BYTES);
    const index = commit(flow.text, bodyLocator);
    if (flow.oversized) {
      result.chartIssues.push(
        `flow on slide ${slideNumber} left out: the deck's text is over the ` +
          `${MAX_PASSAGE_BYTES}-byte passage cap`,
      );
    }
    if (index !== null) {
      result.chartParagraphs.push([index, `flow on slide ${slideNumber}`]);
    }
    if (flow.unread > 0) {
      result.chartIssues.push(
        `${flow.unread} of ${flow.lines} line(s) on slide ${slideNumber} not read as flow steps`,
      );
    }
  }

  if (titleIndex !== null && titleLabel !== null) {
    result.sections.push(
      new SectionEntry({ paragraph: titleIndex, section: titleLabel }),
    );
    if (result.firstTitle === null) {
      result.firstTitle = titleLabel;
    }
  }

  // The slide's relationships and its notes part's content type are looked
  // at even when notes are not extracted: python-pptx loads every part's
  // relationships and content type when it opens the package, whatever
  // the connector's options, so a malformed slide `.rels` or an untyped
  // notes part is corrupt either way (issue #1140).
  //
  // The slide's own relationship to a notes part (`ppt/slides/_rels/
  // slideN.xml.rels`) is resolved OUTSIDE the try/catch below: a
  // malformed `.rels` part is treated the same as any other malformed
  // OOXML part this connector eagerly reads — `corrupt` for the whole
  // document — mirroring `python-pptx`'s own eager, whole-package
  // relationship loading. Only the notes part's OWN content is allowed to
  // degrade silently to "no notes" (mirrors the narrow try/except
  // `python-pptx`-based `pptx.py` wraps around `slide.notes_slide.
  // notes_text_frame` specifically, never around `has_notes_slide`).
  const relsBytes = entries[partRelsName(slidePartName)];
  if (!relsBytes) {
    return;
  }
  const rels = parseRelationships(
    deps,
    relsBytes,
    partRelsName(slidePartName),
  );
  let notesTarget: string | null = null;
  for (const rel of rels.values()) {
    if (rel.type.endsWith(NOTES_SLIDE_RELATIONSHIP_SUFFIX)) {
      notesTarget = resolveOoxmlTarget(partDir(slidePartName), rel.target);
      break;
    }
  }
  if (notesTarget === null) {
    return;
  }
  const notesBytes = entries[notesTarget];
  if (!notesBytes) {
    return; // a dangling relationship degrades to "no notes"
  }
  // A notes part of another content type has no notes for python-pptx to
  // give, so the slide reads as having none (issue #1140). One with no
  // content type at all is corrupt, as python-pptx refuses to load it.
  if (!isPartOfType(deps, notesBytes, notesTarget, contentTypeOf, NOTES_SLIDE_CONTENT_TYPE)) {
    return;
  }
  if (!options.extractSpeakerNotes) {
    return;
  }

  let notesTxBody: XmlNode | null = null;
  try {
    const notesRoot = parseXmlPart(deps, notesBytes, notesTarget);
    const notesNode = notesRoot.find((node) => xmlTagName(node) === "p:notes");
    const notesCSld = notesNode
      ? xmlFirstChildNamed(notesNode, "p:cSld")
      : null;
    const notesSpTree = notesCSld
      ? xmlFirstChildNamed(notesCSld, "p:spTree")
      : null;
    if (notesSpTree) {
      showOneAlternativeOfEachShape(notesSpTree);
    }
    const notesPlaceholder = notesSpTree
      ? findNotesPlaceholder(notesSpTree)
      : null;
    notesTxBody = notesPlaceholder
      ? xmlFirstChildNamed(notesPlaceholder, "p:txBody")
      : null;
  } catch {
    notesTxBody = null; // a malformed notes part degrades to "no notes", never raised
  }
  if (notesTxBody === null) {
    return;
  }
  const notesLocator: Locator = {
    kind: "speaker_notes",
    value: String(slideNumber),
  };
  for (const paragraph of xmlChildrenNamed(notesTxBody, "a:p")) {
    commit(paragraphText(paragraph), notesLocator);
  }
}

function buildPresentation(
  deps: OoxmlDeps,
  entries: Record<string, Uint8Array>,
  contentTypeOf: ContentTypeOf,
  options: BuildOptions,
): BodyResult {
  const result: BodyResult = {
    paragraphs: [],
    locators: [],
    sections: [],
    firstTitle: null,
    chartIssues: [],
    chartParagraphs: [],
    chartRefsWalked: 0,
    markerCounts: new Map(),
  };
  const order = slidePartOrder(deps, entries, contentTypeOf);
  // A slide part of another content type has no slide for python-pptx to
  // give, so the whole deck is corrupt (issue #1140), before any is read.
  for (const slidePartName of order) {
    const slideType = contentTypeOf(slidePartName);
    if (slideType !== SLIDE_CONTENT_TYPE) {
      throw new Error(`${slidePartName} is not a slide: its content type is ${slideType}`);
    }
  }
  order.forEach((slidePartName, index) => {
    buildSlide(deps, entries, contentTypeOf, slidePartName, index + 1, result, options);
  });
  return result;
}

/** Leaves chart paragraphs out, largest first, until the deck's text fits
 * `MAX_PASSAGE_BYTES` (ADR 0059 §2.6). `maxChartRows` bounds rows, not
 * series or bytes, so charts alone could push a deck that used to read fine
 * into `content_too_large`. Each chart left out is named in
 * `partial_extraction`; locators and sections are renumbered. Mirrors the
 * Python twin's `_leave_out_charts_over_the_passage_cap`. */
function leaveOutChartsOverThePassageCap(body: BodyResult): void {
  const sizes = body.paragraphs.map(byteLen);
  let count = sizes.length;
  let total = sizes.reduce((sum, size) => sum + size, 0) + 2 * Math.max(count - 1, 0);
  if (total <= MAX_PASSAGE_BYTES) {
    return;
  }
  const leftOut = new Map<number, string>();
  const bySize = [...body.chartParagraphs].sort(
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
  body.paragraphs.forEach((paragraph, index) => {
    if (!leftOut.has(index)) {
      newIndex.set(index, paragraphs.length);
      paragraphs.push(paragraph);
    }
  });
  body.paragraphs = paragraphs;
  body.locators = body.locators
    .filter((entry) => newIndex.has(entry.paragraph))
    .map(
      (entry) =>
        new LocatorEntry({ paragraph: newIndex.get(entry.paragraph)!, locator: entry.locator }),
    );
  body.sections = body.sections
    .filter((entry) => newIndex.has(entry.paragraph))
    .map(
      (entry) =>
        new SectionEntry({ paragraph: newIndex.get(entry.paragraph)!, section: entry.section }),
    );
  body.chartParagraphs = body.chartParagraphs
    .filter(([index]) => newIndex.has(index))
    .map(([index, label]) => [newIndex.get(index)!, label]);
  for (const index of [...leftOut.keys()].sort((a, b) => a - b)) {
    body.chartIssues.push(
      `${leftOut.get(index)!} left out: the deck's text is over the ${MAX_PASSAGE_BYTES}-byte passage cap`,
    );
  }
}

function partialExtractionMessage(
  markerCounts: ReadonlyMap<string, number>,
  extractCharts: boolean,
  chartRefsWalked: number,
  chartIssues: readonly string[],
): string | null {
  const parts: string[] = [];
  const markerMessage = partialMarkerMessage(
    markerCounts,
    extractCharts,
    chartRefsWalked,
  );
  if (markerMessage !== null) {
    parts.push(markerMessage);
  }
  parts.push(...chartIssues);
  return parts.length > 0 ? parts.join("; ") : null;
}

function partialMarkerMessage(
  markerCounts: ReadonlyMap<string, number>,
  extractCharts: boolean,
  chartRefsWalked: number,
): string | null {
  // With chart extraction on, `chart` is named only when the slides hold
  // more chart references than the walked chart frames do: a reference
  // inside `mc:AlternateContent` below a frame's `a:graphicData`, which the
  // walk does not enter, still gets named.
  const kinds = PARTIAL_CONTENT_MARKERS.filter(
    ([name, kind]) =>
      (markerCounts.get(name) ?? 0) >
      (extractCharts && kind === "chart" ? chartRefsWalked : 0),
  ).map(([, kind]) => kind);
  if (kinds.length === 0) {
    return null;
  }
  return `${kinds.join(", ")} content is present but not extracted by this connector`;
}

// -- connector ---------------------------------------------------------------

export interface PptxConnectorOptions {
  /** Whether a slide's title placeholder becomes a {@link SectionEntry}
   * — the title's own text is always kept as an ordinary body paragraph
   * in `text` either way. Default `true`. */
  extractTitles?: boolean;
  /** Whether a slide's speaker notes are read at all; when `false`, notes
   * content is skipped entirely rather than folded into the slide's own
   * body. Default `true`. */
  extractSpeakerNotes?: boolean;
  /** Whether a table's row/cell text is extracted as its own paragraph;
   * when `false`, a table contributes nothing (never folded into a
   * neighboring shape's text). Default `true`. */
  extractTables?: boolean;
  /** Whether a chart becomes its own table-shaped paragraph (ADR 0059);
   * when `false`, a chart is only named in `partial_extraction`, as before
   * #1117. Default `true`. */
  extractCharts?: boolean;
  /** Caps one chart's data rows; rows past it are dropped and the cut is
   * named in `partial_extraction`. Default 1000. */
  maxChartRows?: number;
  /** Caps the raw file size checked before any parsing. Default 64 MiB. */
  maxFileBytes?: number;
  /** Read each slide's connectors glued to two steps as one
   * `| Step | Next step |` paragraph after the slide's body, and count the
   * lines that are not (ADR 0064); like a chart, it is left out first when
   * the deck is over the passage cap. Default `true`. */
  extractFlows?: boolean;
}

/** Reference connector for `.pptx` files (issue #352). */
export class PptxConnector implements Connector {
  readonly parser: string = PARSER_NAME;
  readonly parserVersion: string = PARSER_VERSION;

  private readonly extractTitles: boolean;
  private readonly extractSpeakerNotes: boolean;
  private readonly extractTables: boolean;
  private readonly extractCharts: boolean;
  private readonly maxChartRows: number;
  private readonly maxFileBytes: number;
  private readonly extractFlows: boolean;

  constructor(options: PptxConnectorOptions = {}) {
    this.extractTitles = options.extractTitles ?? true;
    this.extractSpeakerNotes = options.extractSpeakerNotes ?? true;
    this.extractTables = options.extractTables ?? true;
    this.extractCharts = options.extractCharts ?? true;
    const maxChartRows = options.maxChartRows ?? DEFAULT_MAX_CHART_ROWS;
    if (!Number.isSafeInteger(maxChartRows)) {
      throw new TypeError(`maxChartRows must be an integer, got ${String(maxChartRows)}`);
    }
    if (maxChartRows < 0) {
      throw new RangeError(`maxChartRows must not be negative, got ${maxChartRows}`);
    }
    this.maxChartRows = maxChartRows;
    this.maxFileBytes = options.maxFileBytes ?? DEFAULT_MAX_FILE_BYTES;
    this.extractFlows = options.extractFlows ?? true;
  }

  supports(reference: string): boolean {
    return SUPPORTED_SUFFIXES.has(suffixOf(reference));
  }

  private async optionsDigestValue(): Promise<string> {
    return optionsDigest({
      extract_titles: this.extractTitles,
      extract_speaker_notes: this.extractSpeakerNotes,
      extract_tables: this.extractTables,
      extract_charts: this.extractCharts,
      max_chart_rows: this.maxChartRows,
      max_file_bytes: this.maxFileBytes,
      extract_flows: this.extractFlows,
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
    // Loaded first, unconditionally — see docx.ts's own `read` for why.
    const deps = await loadOoxmlDeps();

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
      // affirmative evidence the file is NOT a PPTX — content_type stays
      // unclaimed (null) rather than asserting a MIME type this connector
      // has no basis for.
      return failure(
        "unsupported_format",
        `unsupported extension ${JSON.stringify(suffixOf(reference))} (only .pptx)`,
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
    const rawContentSha256 = await sha256HexBytes(raw);

    if (startsWithOle2Magic(raw)) {
      return failure(
        "encrypted",
        "the document requires a password this connector does not have",
        rawContentSha256,
      );
    }

    let body: BodyResult;
    let entries: Record<string, Uint8Array>;
    let coreTitle: string | null;
    try {
      entries = unzipBounded(raw);
      const contentTypeOf = contentTypesOf(deps, entries);
      body = buildPresentation(deps, entries, contentTypeOf, {
        extractTitles: this.extractTitles,
        extractSpeakerNotes: this.extractSpeakerNotes,
        extractTables: this.extractTables,
        extractCharts: this.extractCharts,
        maxChartRows: this.maxChartRows,
        extractFlows: this.extractFlows,
      });
      coreTitle = readCoreTitle(deps, entries, contentTypeOf);
      checkPackageAsLoaded(deps, entries, contentTypeOf);
    } catch (error) {
      if (error instanceof DecompressedSizeExceededError) {
        return failure("content_too_large", error.message, rawContentSha256);
      }
      // A grab-bag of zip/XML failures for a malformed package, none
      // sharing a common base — every such failure is still this
      // document's own structure failing to parse.
      return failure("corrupt", String(error), rawContentSha256);
    }

    const oversized = byteLen(body.paragraphs.join("\n\n"));
    leaveOutChartsOverThePassageCap(body);
    if (body.paragraphs.length === 0 && oversized > MAX_PASSAGE_BYTES) {
      // Only charts, and even one alone is over the cap.
      return failure(
        "content_too_large",
        `${oversized} bytes of extracted text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
        rawContentSha256,
      );
    }

    if (body.paragraphs.length === 0) {
      // A failure carries one diagnostic, so the charts that could not be
      // read or held no data are named in its message.
      return failure(
        "ocr_required",
        [
          "no extractable text (an image-only presentation, or a genuinely empty one)",
          ...body.chartIssues,
        ].join("; "),
        rawContentSha256,
      );
    }

    const text = body.paragraphs.join("\n\n");
    if (byteLen(text) > MAX_PASSAGE_BYTES) {
      // The size before any chart was left out: the deck's real text.
      return failure(
        "content_too_large",
        `${oversized} bytes of extracted text exceeds the ${MAX_PASSAGE_BYTES}-byte passage cap`,
        rawContentSha256,
      );
    }

    const diagnostics: Diagnostic[] = [];
    const partialMessage = partialExtractionMessage(
      body.markerCounts,
      this.extractCharts,
      body.chartRefsWalked,
      body.chartIssues,
    );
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
        title: coreTitle ?? body.firstTitle,
        contentType: CONTENT_TYPE,
      }),
      fingerprintInputs: await this.fingerprint(rawContentSha256),
      diagnostics,
    });
  }
}
