/**
 * Small text/heading helpers shared by more than one connector — first
 * extracted out of the HTML connector (issue #349) when the DOCX
 * connector (issue #350) needed the same paragraph-sanitization and
 * breadcrumb-fitting behavior for its own heading hierarchy. Not a
 * connector itself, and not part of the protocol (protocol.ts) — purely
 * internal plumbing. The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors._structure` module (issue #415).
 */

import { constants as bufferConstants } from "node:buffer";
import { crc32, inflateRawSync } from "node:zlib";

import { isBlankLine } from "../extract.js";

export function byteLen(text: string): number {
  return new TextEncoder().encode(text).length;
}

const EDGE_WHITE_SPACE_RE = /^\p{White_Space}+|\p{White_Space}+$/gu;

/** One paragraph's text with its blank lines dropped and Unicode white space
 * trimmed from its edges. A stray blank line INSIDE what a connector
 * considers one paragraph (two consecutive `<br><br>`, a `<w:br/>` pair, a
 * shape's empty `a:p`) would otherwise register as an extra paragraph
 * boundary once `splitParagraphs` (extract.ts) re-derives paragraphs from
 * the final `"\n\n".join(...)` text, offsetting every locator and section
 * index after it; and a paragraph of white space alone would vanish there
 * the same way. Blank means what that splitter means (Unicode's
 * White_Space: `\s` and `trim` leave out U+0085), so the Python twin
 * writes the same text (#1163). */
export function sanitizeParagraphText(text: string): string {
  const lines = text.split("\n").filter((line) => !isBlankLine(line));
  return lines.join("\n").replace(EDGE_WHITE_SPACE_RE, "");
}

/**
 * One table row as text: each cell between `|` pipes, the row opened and
 * closed by a pipe too (`| | 売上 | 利益 |`). Closing both ends means the
 * paragraph-edge trim in `sanitizeParagraphText` can never eat an empty
 * first or last cell's separator. A cell's own `|` or line break is
 * written as is, so such a cell still reads as more cells or rows (left
 * to the Markdown table work, #1114). Shared by every table- and chart-shaped paragraph (DOCX, PPTX, HTML
 * tables; ADR 0059 charts). Mirrors Python's `_structure.table_row`.
 */
export function tableRow(cells: readonly string[]): string {
  return "|" + cells.map((cell) => (cell ? ` ${cell} |` : " |")).join("");
}

// A whole backslash run, with the `|` after it if there is one, or a bare
// `|`: each run is one match, so the scan stays linear however long a run
// with no pipe after it is (`(\\*)\|` retried it from every backslash).
const PIPE_RUN_RE = /\\+\|?|\|/g;

/** `text` with each `|` written `\|` and the backslashes right before it
 * doubled, so text in a table cell cannot end the cell (ADR 0060's table
 * rule reads a backslash as escaping the next character). Backslashes with
 * no `|` after them stay as they are. Mirrors Python's
 * `_structure.escape_pipes`. */
export function escapePipes(text: string): string {
  return text.replace(PIPE_RUN_RE, (run) =>
    run.endsWith("|") ? `${run.slice(0, -1).repeat(2)}\\|` : run,
  );
}

/** How deep a part's elements may nest: the libxml2 limit the Python twins'
 * python-docx and python-pptx parse under, so every part reads to the same
 * depth in both languages (#1164). */
export const MAX_XML_DEPTH = 256;

/** `fast-xml-parser`'s `maxNestedTags` for {@link MAX_XML_DEPTH}: it refuses
 * an element once that many are already open, one fewer than the depth. */
export const MAX_NESTED_TAGS = MAX_XML_DEPTH - 1;

/** Throws when `nodes` (fast-xml-parser's `preserveOrder` output) nest
 * deeper than {@link MAX_XML_DEPTH}: `maxNestedTags` does not count a
 * self-closing element, so `<leaf/>` under 256 open elements gets past it. */
export function checkXmlDepth(nodes: readonly Record<string, unknown>[]): void {
  const pending: [readonly Record<string, unknown>[], number][] = [[nodes, 1]];
  while (pending.length > 0) {
    const [level, depth] = pending.pop()!;
    for (const node of level) {
      for (const [key, children] of Object.entries(node)) {
        if (key === ":@" || !Array.isArray(children)) {
          continue;
        }
        if (depth > MAX_XML_DEPTH) {
          throw new Error(`elements nested deeper than ${MAX_XML_DEPTH}`);
        }
        pending.push([children as Record<string, unknown>[], depth + 1]);
      }
    }
  }
}

/**
 * A zip package whose entries decompress past the caller's cap — the
 * decompression-bomb refusal `unzipWithinCap` throws, mapped by the
 * DOCX/PPTX connectors to a `content_too_large` diagnostic.
 */
export class DecompressedSizeExceededError extends Error {}

const END_RECORD_SIGNATURE = 0x06054b50;
const END_RECORD_BYTES = 22;
const MAX_ARCHIVE_COMMENT_BYTES = 0xffff;
const ZIP64_LOCATOR_SIGNATURE = 0x07064b50;
const ZIP64_LOCATOR_BYTES = 20;
const ZIP64_END_RECORD_SIGNATURE = 0x06064b50;
const ZIP64_END_RECORD_BYTES = 56;
const CENTRAL_ENTRY_SIGNATURE = 0x02014b50;
const CENTRAL_ENTRY_BYTES = 46;
const LOCAL_HEADER_SIGNATURE = 0x04034b50;
const LOCAL_HEADER_BYTES = 30;

const ENCRYPTED_FLAG = 0x0001;
const PATCHED_DATA_FLAG = 0x0020;
const STRONG_ENCRYPTION_FLAG = 0x0040;
const UTF8_NAME_FLAG = 0x0800;

const STORED = 0;
const DEFLATED = 8;
const MAX_VERSION_NEEDED = 63;
const ZIP64_EXTRA_FIELD = 0x0001;
const UNICODE_PATH_EXTRA_FIELD = 0x7075;
const UINT32_MAX = 0xffffffff;

const MIN_INFLATE_CHUNK_BYTES = 64;
const MAX_INFLATE_CHUNK_BYTES = 1 << 16;

const CP437_UPPER_HALF =
  "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌" +
  "█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u00a0";

interface CentralDirectory {
  start: number;
  end: number;
  offsetShift: number;
}

interface ZipEntry {
  name: string;
  nameBytes: Uint8Array;
  flags: number;
  method: number;
  crc: number;
  compressedSize: number;
  size: number;
  headerOffset: number;
}

function safeUint64(view: DataView, at: number, what: string): number {
  const value = view.getBigUint64(at, true);
  if (value > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new Error(`${what} is out of range`);
  }
  return Number(value);
}

function endRecordOffset(raw: Uint8Array, view: DataView): number {
  const last = raw.length - END_RECORD_BYTES;
  if (last < 0) {
    throw new Error("not a zip archive: too short for an end of central directory record");
  }
  const commentBytes = view.getUint16(last + 20, true);
  if (view.getUint32(last, true) === END_RECORD_SIGNATURE && commentBytes === 0) {
    return last;
  }
  const first = Math.max(last - MAX_ARCHIVE_COMMENT_BYTES, 0);
  for (let at = raw.length - 4; at >= first; at -= 1) {
    if (view.getUint32(at, true) === END_RECORD_SIGNATURE) {
      if (at > last) {
        throw new Error("not a zip archive: the end of central directory record is cut short");
      }
      return at;
    }
  }
  throw new Error("not a zip archive: no end of central directory record");
}

function zip64CentralDirectory(view: DataView, locator: number): CentralDirectory {
  if (view.getUint32(locator + 4, true) !== 0 || view.getUint32(locator + 16, true) > 1) {
    throw new Error("zip archives that span several disks are not supported");
  }
  const record = locator - ZIP64_END_RECORD_BYTES;
  if (
    record < 0 ||
    safeUint64(view, locator + 8, "the zip64 end record offset") !== record ||
    view.getUint32(record, true) !== ZIP64_END_RECORD_SIGNATURE ||
    safeUint64(view, record + 4, "the zip64 end record size") !== ZIP64_END_RECORD_BYTES - 12
  ) {
    throw new Error("the zip64 end of central directory record is not where its locator says");
  }
  const size = safeUint64(view, record + 40, "the central directory size");
  const start = safeUint64(view, record + 48, "the central directory offset");
  if (start + size !== record) {
    throw new Error("the central directory does not end at the zip64 end record");
  }
  return { start, end: record, offsetShift: 0 };
}

function centralDirectory(raw: Uint8Array, view: DataView): CentralDirectory {
  const endRecord = endRecordOffset(raw, view);
  const locator = endRecord - ZIP64_LOCATOR_BYTES;
  if (locator >= 0 && view.getUint32(locator, true) === ZIP64_LOCATOR_SIGNATURE) {
    return zip64CentralDirectory(view, locator);
  }
  const size = view.getUint32(endRecord + 12, true);
  const declaredStart = view.getUint32(endRecord + 16, true);
  const start = endRecord - size;
  if (start < 0) {
    throw new Error("the central directory is larger than the archive");
  }
  return { start, end: endRecord, offsetShift: start - declaredStart };
}

function memberName(bytes: Uint8Array, flags: number): string {
  let name: string;
  if (flags & UTF8_NAME_FLAG) {
    try {
      name = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
    } catch {
      throw new Error("a member name is not valid UTF-8");
    }
  } else {
    name = Array.from(bytes, (byte) =>
      byte < 0x80 ? String.fromCharCode(byte) : CP437_UPPER_HALF[byte - 0x80],
    ).join("");
  }
  if (name.includes("\u0000")) {
    throw new Error(`member name ${JSON.stringify(name)} holds a NUL character`);
  }
  return name;
}

function checkUnicodePath(field: Uint8Array, entry: ZipEntry): void {
  if (field.length < 5) {
    throw new Error(`${JSON.stringify(entry.name)} has a corrupt unicode path extra field`);
  }
  const view = new DataView(field.buffer, field.byteOffset, field.byteLength);
  if (field[0] !== 1 || view.getUint32(1, true) !== crc32(entry.nameBytes)) {
    return;
  }
  let unicodeName: string;
  try {
    unicodeName = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
      field.subarray(5),
    );
  } catch {
    throw new Error(`${JSON.stringify(entry.name)} has a corrupt unicode path extra field`);
  }
  if (unicodeName !== entry.name) {
    throw new Error(`${JSON.stringify(entry.name)} is given another name by its extra field`);
  }
}

const ZIP64_FIELD_VALUES = [
  ["size", "size"],
  ["compressedSize", "compressed size"],
  ["headerOffset", "header offset"],
] as const;

function applyZip64Field(field: Uint8Array, entry: ZipEntry): void {
  const view = new DataView(field.buffer, field.byteOffset, field.byteLength);
  let at = 0;
  for (const [property, what] of ZIP64_FIELD_VALUES) {
    if (entry[property] !== UINT32_MAX) {
      continue;
    }
    if (at + 8 > field.length) {
      throw new Error(`${JSON.stringify(entry.name)} has a corrupt zip64 extra field`);
    }
    entry[property] = safeUint64(view, at, `the ${what} of ${JSON.stringify(entry.name)}`);
    at += 8;
  }
}

function applyExtraFields(extra: Uint8Array, entry: ZipEntry): void {
  const view = new DataView(extra.buffer, extra.byteOffset, extra.byteLength);
  let sawZip64 = false;
  let at = 0;
  while (extra.length - at >= 4) {
    const id = view.getUint16(at, true);
    const end = at + 4 + view.getUint16(at + 2, true);
    if (end > extra.length) {
      throw new Error(`${JSON.stringify(entry.name)} has a corrupt extra field`);
    }
    if (id === ZIP64_EXTRA_FIELD) {
      if (sawZip64) {
        throw new Error(`${JSON.stringify(entry.name)} has two zip64 extra fields`);
      }
      sawZip64 = true;
      applyZip64Field(extra.subarray(at + 4, end), entry);
    } else if (id === UNICODE_PATH_EXTRA_FIELD) {
      checkUnicodePath(extra.subarray(at + 4, end), entry);
    }
    at = end;
  }
}

function centralEntries(raw: Uint8Array, view: DataView, directory: CentralDirectory): ZipEntry[] {
  const entries: ZipEntry[] = [];
  let at = directory.start;
  while (at < directory.end) {
    if (at + CENTRAL_ENTRY_BYTES > directory.end) {
      throw new Error("the central directory is cut short");
    }
    if (view.getUint32(at, true) !== CENTRAL_ENTRY_SIGNATURE) {
      throw new Error("the central directory holds something that is not an entry");
    }
    const versionNeeded = view.getUint16(at + 6, true);
    if (versionNeeded > MAX_VERSION_NEEDED) {
      throw new Error(`zip version ${versionNeeded / 10} is not supported`);
    }
    const nameStart = at + CENTRAL_ENTRY_BYTES;
    const extraStart = nameStart + view.getUint16(at + 28, true);
    const commentStart = extraStart + view.getUint16(at + 30, true);
    const next = commentStart + view.getUint16(at + 32, true);
    if (next > directory.end) {
      throw new Error("the central directory is cut short");
    }
    const flags = view.getUint16(at + 8, true);
    const nameBytes = raw.subarray(nameStart, extraStart);
    const entry: ZipEntry = {
      name: memberName(nameBytes, flags),
      nameBytes,
      flags,
      method: view.getUint16(at + 10, true),
      crc: view.getUint32(at + 16, true),
      compressedSize: view.getUint32(at + 20, true),
      size: view.getUint32(at + 24, true),
      headerOffset: view.getUint32(at + 42, true),
    };
    applyExtraFields(raw.subarray(extraStart, commentStart), entry);
    entry.headerOffset += directory.offsetShift;
    entries.push(entry);
    at = next;
  }
  return entries;
}

function sameBytes(left: Uint8Array, right: Uint8Array): boolean {
  return left.length === right.length && left.every((byte, index) => byte === right[index]);
}

function compressedData(
  raw: Uint8Array,
  view: DataView,
  entry: ZipEntry,
  offsetOfWhatFollows: number,
): Uint8Array | null {
  const quoted = JSON.stringify(entry.name);
  if (entry.flags & ENCRYPTED_FLAG) {
    throw new Error(`${quoted} is encrypted`);
  }
  if (entry.flags & (PATCHED_DATA_FLAG | STRONG_ENCRYPTION_FLAG)) {
    throw new Error(`${quoted} uses a zip feature that is not supported`);
  }
  const header = entry.headerOffset;
  if (header < 0 || header + LOCAL_HEADER_BYTES > raw.length) {
    throw new Error(`${quoted} has no local header inside the archive`);
  }
  if (view.getUint32(header, true) !== LOCAL_HEADER_SIGNATURE) {
    throw new Error(`${quoted} has no local header where its entry says`);
  }
  const nameStart = header + LOCAL_HEADER_BYTES;
  const nameEnd = nameStart + view.getUint16(header + 26, true);
  const sameEncoding =
    ((view.getUint16(header + 6, true) ^ entry.flags) & UTF8_NAME_FLAG) === 0 ||
    entry.nameBytes.every((byte) => byte < 0x80);
  if (!sameEncoding || !sameBytes(raw.subarray(nameStart, nameEnd), entry.nameBytes)) {
    throw new Error(`${quoted} is named differently by its local header`);
  }
  const dataStart = nameEnd + view.getUint16(header + 28, true);
  const dataEnd = dataStart + entry.compressedSize;
  if (dataEnd > Math.min(offsetOfWhatFollows, raw.length)) {
    throw new Error(`${quoted} overlaps what follows it`);
  }
  if (entry.method !== STORED && entry.method !== DEFLATED) {
    if (entry.name.endsWith("/")) {
      return null;
    }
    throw new Error(`${quoted} uses compression method ${entry.method}, not stored or deflate`);
  }
  return raw.subarray(dataStart, dataEnd);
}

function inflateWithin(data: Uint8Array, limit: number, quoted: string, cap: number): Uint8Array {
  try {
    return inflateRawSync(data, {
      maxOutputLength: Math.min(Math.max(limit, 1), bufferConstants.MAX_LENGTH),
      chunkSize: Math.min(Math.max(data.length, MIN_INFLATE_CHUNK_BYTES), MAX_INFLATE_CHUNK_BYTES),
    });
  } catch (error) {
    if ((error as { code?: unknown }).code === "ERR_BUFFER_TOO_LARGE") {
      throw new DecompressedSizeExceededError(`the package decompresses to more than ${cap} bytes`);
    }
    throw new Error(`${quoted} does not inflate: ${(error as Error).message}`);
  }
}

function nextHeaderOrDirectoryOffset(
  headerOffset: number,
  sortedHeaderOffsets: readonly number[],
  directoryStart: number,
): number {
  let low = 0;
  let high = sortedHeaderOffsets.length;
  while (low < high) {
    const middle = (low + high) >>> 1;
    if (sortedHeaderOffsets[middle]! > headerOffset) {
      high = middle;
    } else {
      low = middle + 1;
    }
  }
  return low < sortedHeaderOffsets.length ? sortedHeaderOffsets[low]! : directoryStart;
}

/**
 * The members of the zip package `raw`, by name, as the Python twins'
 * `zipfile` finds them: listed by the central directory (the last entry
 * wins a repeated name and takes its place in the key order), never by
 * scanning for local headers, so bytes inside a member are never taken
 * for a member. Directories are left out.
 *
 * Throws {@link DecompressedSizeExceededError} once the members inflate to
 * more than `cap` bytes in total, measured by inflating each one and never
 * by its declared size; inflation stops within 64 KiB past `cap`. Any
 * other error means the package is corrupt: no central directory, an
 * entry or member that is malformed, encrypted, in a method other than
 * stored or deflate, overlapping what follows it, or whose size or CRC-32
 * is not what its entry declares. Mirrors Python's
 * `_structure.decompressed_size_within`, which refuses the same packages.
 */
export function unzipWithinCap(raw: Uint8Array, cap: number): Record<string, Uint8Array> {
  const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
  const directory = centralDirectory(raw, view);
  const entries = centralEntries(raw, view, directory);
  const sortedHeaderOffsets = [...new Set(entries.map((entry) => entry.headerOffset))].sort(
    (left, right) => left - right,
  );
  if (sortedHeaderOffsets.length !== entries.length) {
    throw new Error("two entries of the central directory share a local header");
  }
  const members: Record<string, Uint8Array> = Object.create(null);
  let total = 0;
  for (const entry of entries) {
    const quoted = JSON.stringify(entry.name);
    const data = compressedData(
      raw,
      view,
      entry,
      nextHeaderOrDirectoryOffset(entry.headerOffset, sortedHeaderOffsets, directory.start),
    );
    if (data === null) {
      continue;
    }
    const content =
      entry.method === STORED ? data : inflateWithin(data, cap - total, quoted, cap);
    total += content.length;
    if (total > cap) {
      throw new DecompressedSizeExceededError(`the package decompresses to more than ${cap} bytes`);
    }
    if (content.length !== entry.size) {
      throw new Error(`${quoted} holds ${content.length} bytes, not the ${entry.size} declared`);
    }
    if (crc32(content) !== entry.crc) {
      throw new Error(`${quoted} does not match its CRC-32`);
    }
    if (!entry.name.endsWith("/")) {
      delete members[entry.name];
      members[entry.name] = content;
    }
  }
  return members;
}

/**
 * Joins `crumbs` (outermost first) with `separator`, dropping the
 * outermost (least specific) ancestor first until the result fits within
 * `maxBytes` — `null` if even the innermost crumb alone doesn't fit (or
 * `crumbs` is empty).
 */
export function fitBreadcrumb(
  crumbs: readonly string[],
  options: { separator: string; maxBytes: number },
): string | null {
  let remaining = [...crumbs];
  while (remaining.length > 0) {
    const candidate = remaining.join(options.separator);
    if (byteLen(candidate) <= options.maxBytes) {
      return candidate;
    }
    remaining = remaining.slice(1);
  }
  return null;
}
