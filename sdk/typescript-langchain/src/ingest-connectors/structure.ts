/**
 * Small text/heading helpers shared by more than one connector — first
 * extracted out of the HTML connector (issue #349) when the DOCX
 * connector (issue #350) needed the same paragraph-sanitization and
 * breadcrumb-fitting behavior for its own heading hierarchy. Not a
 * connector itself, and not part of the protocol (protocol.ts) — purely
 * internal plumbing. The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors._structure` module (issue #415).
 */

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

/** The fflate pieces `unzipWithinCap` needs, injected by the connectors'
 * own optional-dependency loading (`OoxmlDeps`). */
export interface BoundedUnzipDeps {
  Unzip: typeof import("fflate").Unzip;
  UnzipInflate: typeof import("fflate").UnzipInflate;
}

/**
 * `unzipSync`, but refusing any package whose entries decompress to more
 * than `cap` bytes in total — measured by ACTUALLY inflating every entry
 * through fflate's streaming `Unzip` rather than trusting the central
 * directory's declared `originalSize`, which an attacker can forge to a
 * small value while the deflate stream still expands to gigabytes. The
 * stream aborts at the first byte past `cap`, so a bomb never
 * materializes more than `cap` bytes; a package within the cap is
 * assembled from this same single decompression pass. Mirrors the Python
 * twin's `_structure.decompressed_size_within`. Any other failure (a
 * malformed zip, an unsupported compression method) propagates for the
 * caller's own `corrupt` path, exactly as a plain `unzipSync` call would.
 */
export function unzipWithinCap(
  deps: BoundedUnzipDeps,
  raw: Uint8Array,
  cap: number,
): Record<string, Uint8Array> {
  // fflate's streaming Unzip silently yields zero entries for a non-zip
  // byte stream (it just never finds a local-header signature), where
  // `unzipSync` would throw — check the PK magic up front so a non-zip
  // still surfaces as an error for the caller's `corrupt` path.
  if (raw.length < 4 || raw[0] !== 0x50 || raw[1] !== 0x4b) {
    throw new Error("not a zip archive (no PK signature)");
  }
  let total = 0;
  const collected = new Map<string, Uint8Array[]>();
  const unzip = new deps.Unzip((file) => {
    if (file.name.endsWith("/")) {
      // A directory entry carries no bytes worth keeping (unzipSync
      // surfaces them as empty entries; nothing here reads them).
      return;
    }
    const parts: Uint8Array[] = [];
    collected.set(file.name, parts);
    file.ondata = (error, data, _final) => {
      if (error) {
        throw error;
      }
      total += data.length;
      if (total > cap) {
        throw new DecompressedSizeExceededError(
          `the package decompresses to more than ${cap} bytes`,
        );
      }
      parts.push(data);
    };
    file.start();
  });
  unzip.register(deps.UnzipInflate);
  unzip.push(raw, true);
  const entries: Record<string, Uint8Array> = {};
  for (const [name, parts] of collected) {
    const merged = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
    let offset = 0;
    for (const part of parts) {
      merged.set(part, offset);
      offset += part.length;
    }
    entries[name] = merged;
  }
  return entries;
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
