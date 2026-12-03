/**
 * A DrawingML chart part (`chartN.xml`) as one table-shaped paragraph
 * (ADR 0059, issue #1117). The mechanical mirror of the Python
 * `taguru_langchain.ingest_connectors._chart` module: the two must produce
 * the same text for the same bytes, so every value is the part's own cached
 * `c:v` text, never a re-formatted number (the caller's XML parser must be
 * built with `parseTagValue: false`).
 *
 * The caller resolves and parses the chart part (so a part that is not
 * well-formed XML fails wherever the caller's other parts fail) and passes
 * the parsed nodes here. The paragraph is, in order, with empty lines left
 * out: the chart title, each axis title, then the data rows, in the row
 * format PPTX, DOCX and HTML tables use (`tableRow`: `| a | b |`). When
 * every series has the same category labels, the series share one table (a
 * header row of `""` and the series names, then one row per category).
 * Otherwise each series gets its own table in turn.
 */

import { tableRow } from "./structure.js";

export const CHART_GRAPHIC_DATA_URI =
  "http://schemas.openxmlformats.org/drawingml/2006/chart";

export const DEFAULT_MAX_CHART_ROWS = 1000;

const MAIN_NAMESPACE = "http://schemas.openxmlformats.org/drawingml/2006/main";

// The namespaces this module reads, by the prefix its own lookups use.
// fast-xml-parser keeps each tag's prefix as written, so `canonicalNames`
// renames every element by its namespace first: a part written with a
// default namespace or another prefix (`cs:chartSpace`) then reads as the
// Python twin's namespace-aware ElementTree reads it.
const CANONICAL_PREFIXES: ReadonlyMap<string, string> = new Map([
  [CHART_GRAPHIC_DATA_URI, "c"],
  [MAIN_NAMESPACE, "a"],
]);

const AXIS_TAGS: ReadonlySet<string> = new Set([
  "c:catAx",
  "c:valAx",
  "c:dateAx",
  "c:serAx",
]);

// The caches a category/value/name element can hold its points in, in the
// order they are looked for. A `*Ref` wraps its cache; a `*Lit` is the cache.
const POINT_CONTAINERS: ReadonlyArray<readonly [string, string | null]> = [
  ["c:strRef", "c:strCache"],
  ["c:numRef", "c:numCache"],
  ["c:strLit", null],
  ["c:numLit", null],
];

/** One chart's paragraph text, and how many data rows the row cap cut. */
export interface ChartText {
  text: string;
  totalRows: number;
  keptRows: number;
}

// -- minimal preserveOrder XML node helpers (duplicated from pptx.ts on --
// -- purpose — see docx.ts's own note on why) -------------------------------

type XmlNode = Record<string, unknown>;

function isXmlRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function tagName(node: XmlNode): string | null {
  for (const key of Object.keys(node)) {
    if (key !== ":@") {
      return key;
    }
  }
  return null;
}

function children(node: XmlNode): XmlNode[] {
  const tag = tagName(node);
  if (tag === null) {
    return [];
  }
  const value = node[tag];
  return Array.isArray(value) ? (value as XmlNode[]) : [];
}

function attr(node: XmlNode, name: string): string | undefined {
  const attrs = node[":@"];
  return isXmlRecord(attrs) ? (attrs[`@_${name}`] as string | undefined) : undefined;
}

function childrenNamed(node: XmlNode, tag: string): XmlNode[] {
  return children(node).filter((child) => tagName(child) === tag);
}

function firstChildNamed(node: XmlNode | null, tag: string): XmlNode | null {
  if (node === null) {
    return null;
  }
  return children(node).find((child) => tagName(child) === tag) ?? null;
}

/** A copy of `nodes` with each element renamed by its namespace: `c:` or
 * `a:` for the two namespaces this module reads, `{uri}local` for any
 * other, so a prefix bound to another namespace never matches. */
function canonicalNames(
  nodes: readonly XmlNode[],
  scope: ReadonlyMap<string, string> = new Map(),
): XmlNode[] {
  return nodes.map((node) => {
    const tag = tagName(node);
    if (tag === null || tag.startsWith("#") || tag.startsWith("?")) {
      return node;
    }
    const attrs = node[":@"];
    let local = scope;
    if (isXmlRecord(attrs)) {
      for (const [key, value] of Object.entries(attrs)) {
        if (key === "@_xmlns" || key.startsWith("@_xmlns:")) {
          if (local === scope) {
            local = new Map(scope);
          }
          (local as Map<string, string>).set(
            key === "@_xmlns" ? "" : key.slice("@_xmlns:".length),
            String(value),
          );
        }
      }
    }
    const colon = tag.indexOf(":");
    const prefix = colon < 0 ? "" : tag.slice(0, colon);
    const name = colon < 0 ? tag : tag.slice(colon + 1);
    const uri = local.get(prefix);
    const known = uri !== undefined ? CANONICAL_PREFIXES.get(uri) : undefined;
    const canonical = known !== undefined ? `${known}:${name}` : `{${uri ?? ""}}${name}`;
    const renamed: XmlNode = { [canonical]: canonicalNames(children(node), local) };
    if (attrs !== undefined) {
      renamed[":@"] = attrs;
    }
    return renamed;
  });
}

function textOf(node: XmlNode): string {
  const textNode = children(node).find((child) => "#text" in child);
  return textNode ? String((textNode as Record<string, unknown>)["#text"]) : "";
}

/** An `idx` is usable when it is plain ASCII decimal digits (ASCII
 * whitespace around them allowed) no larger than `Number.MAX_SAFE_INTEGER`,
 * past which two distinct indexes would collapse into one number. Mirrors
 * Python's `_chart._parse_index` exactly. */
function parseIndex(value: string | undefined): number | null {
  if (value === undefined) {
    return null;
  }
  const digits = value.replace(/^[ \t\r\n]+|[ \t\r\n]+$/g, "");
  if (!/^[0-9]+$/.test(digits)) {
    return null;
  }
  const idx = Number(digits);
  return idx <= Number.MAX_SAFE_INTEGER ? idx : null;
}

/** Mirrors a slide paragraph's text: `a:r`/`a:fld` contribute their `a:t`,
 * `a:br` a vertical tab (PowerPoint's soft line break). */
function paragraphText(paragraph: XmlNode): string {
  let text = "";
  for (const child of children(paragraph)) {
    const tag = tagName(child);
    if (tag === "a:r" || tag === "a:fld") {
      const t = firstChildNamed(child, "a:t");
      text += t ? textOf(t) : "";
    } else if (tag === "a:br") {
      text += "\v";
    }
  }
  return text;
}

/** The points a cache holds, keyed by their own `idx`. Never an array
 * sized from `idx` or `c:ptCount`: both are numbers the file states, and a
 * small file can state two billion (ADR 0059 §2.3). */
function indexedPoints(container: XmlNode): Map<number, string> {
  const indexed = new Map<number, string>();
  for (const pt of childrenNamed(container, "c:pt")) {
    const idx = parseIndex(attr(pt, "idx"));
    if (idx === null || idx < 0) {
      continue;
    }
    const v = firstChildNamed(pt, "c:v");
    indexed.set(idx, v ? textOf(v) : "");
  }
  return indexed;
}

function sortedKeys(points: ReadonlyMap<number, string>): number[] {
  return [...points.keys()].sort((a, b) => a - b);
}

/** Python's `bisect_right`: how many of the sorted `keys` are `<= value`. */
function bisectRight(keys: readonly number[], value: number): number {
  let low = 0;
  let high = keys.length;
  while (low < high) {
    const mid = (low + high) >>> 1;
    if (keys[mid]! <= value) {
      low = mid + 1;
    } else {
      high = mid;
    }
  }
  return low;
}

function multiLevelPoints(
  cache: XmlNode,
  extraIndexes: Iterable<number> = [],
): Map<number, string> {
  const levels = childrenNamed(cache, "c:lvl").map(indexedPoints);
  const innermost = levels[0];
  if (innermost === undefined) {
    return new Map();
  }
  // The first `c:lvl` is the innermost and is read at each index exactly.
  // An outer level holds a point only where its label starts, so each
  // outer label carries forward to the next index its level has a point
  // at (ADR 0059 §2.3). `extraIndexes` are the indexes the chart's values
  // hold a point at: a value whose index no level names still takes the
  // outer labels in force there.
  const outer = levels
    .slice(1)
    .reverse()
    .map((level) => [sortedKeys(level), level] as const);
  const all = new Set<number>(extraIndexes);
  for (const level of levels) {
    for (const key of level.keys()) {
      all.add(key);
    }
  }
  const labels = new Map<number, string>();
  for (const i of [...all].sort((a, b) => a - b)) {
    const parts: string[] = [];
    for (const [keys, level] of outer) {
      const at = bisectRight(keys, i);
      if (at > 0) {
        parts.push(level.get(keys[at - 1]!)!);
      }
    }
    parts.push(innermost.get(i) ?? "");
    labels.set(i, parts.filter((part) => part !== "").join(" / "));
  }
  return labels;
}

/** The points an element (`c:cat`, `c:val`, `c:xVal`, `c:yVal`, `c:tx`)
 * holds, or `null` when it holds no recognized cache. `extraIndexes`
 * matters only to a multi-level category (see `multiLevelPoints`). */
function pointList(
  element: XmlNode | null,
  extraIndexes: Iterable<number> = [],
): Map<number, string> | null {
  if (element === null) {
    return null;
  }
  const multi = firstChildNamed(
    firstChildNamed(element, "c:multiLvlStrRef"),
    "c:multiLvlStrCache",
  );
  if (multi !== null) {
    return multiLevelPoints(multi, extraIndexes);
  }
  for (const [outer, inner] of POINT_CONTAINERS) {
    const found = firstChildNamed(element, outer);
    if (found === null) {
      continue;
    }
    const cache = inner !== null ? firstChildNamed(found, inner) : found;
    if (cache !== null) {
      return indexedPoints(cache);
    }
  }
  return null;
}

/** Python's `a or b or {}` over two point maps. */
function firstNonEmpty(
  a: Map<number, string> | null,
  b: Map<number, string> | null,
): Map<number, string> {
  if (a !== null && a.size > 0) {
    return a;
  }
  return b !== null && b.size > 0 ? b : new Map<number, string>();
}

function joined(points: ReadonlyMap<number, string>): string {
  return sortedKeys(points)
    .map((i) => points.get(i)!)
    .join(" ");
}

function titleText(title: XmlNode | null): string {
  const tx = firstChildNamed(title, "c:tx");
  if (tx === null) {
    return "";
  }
  const rich = firstChildNamed(tx, "c:rich");
  if (rich !== null) {
    return childrenNamed(rich, "a:p").map(paragraphText).join("\n");
  }
  const found = pointList(tx);
  return found !== null ? joined(found) : "";
}

function seriesName(series: XmlNode): string {
  const tx = firstChildNamed(series, "c:tx");
  if (tx === null) {
    return "";
  }
  const found = pointList(tx);
  if (found !== null) {
    return joined(found);
  }
  const v = firstChildNamed(tx, "c:v");
  return v ? textOf(v) : "";
}

// The whitespace both twins treat as blank: Python's `str.strip()` and
// JavaScript's `trim()` disagree on U+0085, U+FEFF and U+001C-U+001F, so
// neither is used for the blank checks below.
const BLANK_RE =
  /^[ \t\n\v\f\r\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*$/;

function isBlank(text: string): boolean {
  return BLANK_RE.test(text);
}

function rows(
  header: string[],
  categories: ReadonlyMap<number, string>,
  values: readonly ReadonlyMap<number, string>[],
): string[][] {
  // A row exists only where some list holds a point; an index no list
  // names would be a row of empty cells, which is left out anyway.
  const indexes = new Set<number>(categories.keys());
  for (const v of values) {
    for (const key of v.keys()) {
      indexes.add(key);
    }
  }
  const out = [header];
  for (const i of [...indexes].sort((a, b) => a - b)) {
    const cells = [categories.get(i) ?? ""];
    for (const v of values) {
      cells.push(v.get(i) ?? "");
    }
    if (!cells.every(isBlank)) {
      out.push(cells);
    }
  }
  return out;
}

/** The non-empty labels, by index: two lists name the same categories
 * when these agree. */
function sameLabels(
  a: ReadonlyMap<number, string>,
  b: ReadonlyMap<number, string>,
): boolean {
  const labelsOf = (points: ReadonlyMap<number, string>): [number, string][] =>
    sortedKeys(points)
      .map((i) => [i, points.get(i)!] as [number, string])
      .filter(([, label]) => label !== "");
  const left = labelsOf(a);
  const right = labelsOf(b);
  return (
    left.length === right.length &&
    left.every(([i, label], k) => right[k]![0] === i && right[k]![1] === label)
  );
}

function hasLabels(points: ReadonlyMap<number, string>): boolean {
  for (const label of points.values()) {
    if (label !== "") {
      return true;
    }
  }
  return false;
}

/**
 * The paragraph ADR 0059 §2 defines for one chart part, from its parsed
 * (`preserveOrder`) nodes. Throws when the root element is not
 * `c:chartSpace`; the caller names that chart in `partial_extraction`.
 */
export function chartText(
  root: XmlNode[],
  maxRows: number = DEFAULT_MAX_CHART_ROWS,
): ChartText {
  const space = canonicalNames(root).find((node) => {
    const tag = tagName(node);
    return tag !== null && !tag.startsWith("#") && !tag.startsWith("?");
  });
  const spaceTag = space ? tagName(space) : null;
  if (space === undefined || spaceTag !== "c:chartSpace") {
    throw new Error(`not a chart part (root element ${JSON.stringify(spaceTag)})`);
  }
  const chart = firstChildNamed(space, "c:chart");
  if (chart === null) {
    return { text: "", totalRows: 0, keptRows: 0 };
  }
  const lines: string[] = [];
  const title = titleText(firstChildNamed(chart, "c:title"));
  if (!isBlank(title)) {
    lines.push(title);
  }
  const plotArea = firstChildNamed(chart, "c:plotArea");
  const seriesList: XmlNode[] = [];
  if (plotArea !== null) {
    for (const child of children(plotArea)) {
      if (AXIS_TAGS.has(tagName(child) ?? "")) {
        const axisTitle = titleText(firstChildNamed(child, "c:title"));
        if (!isBlank(axisTitle)) {
          lines.push(axisTitle);
        }
      }
    }
    for (const child of children(plotArea)) {
      const tag = tagName(child) ?? "";
      if (tag.startsWith("c:") && tag.endsWith("Chart")) {
        seriesList.push(...childrenNamed(child, "c:ser"));
      }
    }
  }

  const names = seriesList.map(seriesName);
  const values = seriesList.map((s) =>
    firstNonEmpty(
      pointList(firstChildNamed(s, "c:val")),
      pointList(firstChildNamed(s, "c:yVal")),
    ),
  );

  // Each series' category element: `c:cat`, or `c:xVal` when `c:cat`
  // holds no point.
  const categoryElements = seriesList.map((s) => {
    const cat = firstChildNamed(s, "c:cat");
    return (pointList(cat)?.size ?? 0) > 0 ? cat : firstChildNamed(s, "c:xVal");
  });
  const categories = categoryElements.map(
    (element) => pointList(element) ?? new Map<number, string>(),
  );

  const blocks: string[][][] = [];
  if (seriesList.length > 0) {
    // A series with no categories never splits the table: it simply sits
    // under whichever labels the others share.
    const labelled = categories
      .map((c, i) => [c, i] as const)
      .filter(([c]) => hasLabels(c));
    const first = labelled[0];
    if (first === undefined || labelled.every(([c]) => sameLabels(c, first[0]))) {
      // The labels are read again with the values' indexes, so a value at
      // an index no category level names still takes the outer labels of
      // a multi-level category (ADR 0059 §2.3).
      const valueIndexes = new Set<number>();
      for (const v of values) {
        for (const key of v.keys()) {
          valueIndexes.add(key);
        }
      }
      const common =
        first === undefined
          ? new Map<number, string>()
          : (pointList(categoryElements[first[1]]!, valueIndexes) ??
            new Map<number, string>());
      blocks.push(rows(["", ...names], common, values));
    } else {
      seriesList.forEach((_, i) => {
        const cats =
          pointList(categoryElements[i]!, values[i]!.keys()) ??
          new Map<number, string>();
        blocks.push(rows(["", names[i]!], cats, [values[i]!]));
      });
    }
  }

  const totalRows = blocks.reduce((sum, block) => sum + block.length - 1, 0);
  let keptRows = 0;
  for (const block of blocks) {
    const header = block[0]!;
    const room = Math.max(0, maxRows - keptRows);
    const kept = block.slice(1, 1 + room);
    keptRows += kept.length;
    // A block the cap cut entirely is left out, header and all; a named
    // series with no points still shows its name.
    if (kept.length > 0 || (block.length === 1 && !header.every(isBlank))) {
      lines.push(tableRow(header), ...kept.map(tableRow));
    }
  }
  return { text: lines.join("\n"), totalRows, keptRows };
}
