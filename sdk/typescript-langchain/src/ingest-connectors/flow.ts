/**
 * A flow diagram's steps, read from the connectors glued to its shapes, as
 * one table paragraph (ADR 0064 §2.2–§2.6, issue #1118).
 *
 * Shared by the connectors whose formats draw with DrawingML: `xlsx.ts`
 * passes a drawing part's nodes, `pptx.ts` a slide part's, both parsed into
 * `fast-xml-parser` `preserveOrder` nodes with `canonicalNames` applied. This
 * module only turns them into text. The Python twin is `_flow.py`; the two
 * must write the same text for the same part.
 *
 * A connector (`cxnSp`) becomes a step when it is glued at both ends
 * (`a:stCxn`, `a:endCxn`), has an arrowhead in its own line properties, and
 * each end names one step: the glued shape's own text, or the text of the
 * nearest group around it holding exactly one shape with text. No geometry
 * is read. Every other line is counted, so the caller can name what was not
 * read.
 */

import { tableRow } from "./structure.js";

type XmlNode = Record<string, unknown>;

const MC = "{http://schemas.openxmlformats.org/markup-compatibility/2006}";
const MC_ALTERNATE = `${MC}AlternateContent`;
const MC_CHOICE = `${MC}Choice`;
const MC_FALLBACK = `${MC}Fallback`;

// The shapes a connector can be glued to, and that hold an id.
const SHAPES: ReadonlySet<string> = new Set(["sp", "pic", "grpSp", "cxnSp", "graphicFrame"]);
// A shape (`sp`) drawn as a line is a line too, though it can glue nothing.
const LINE_GEOMETRIES: ReadonlySet<string> = new Set([
  "line",
  "straightConnector1",
  "bentConnector2",
  "bentConnector3",
  "bentConnector4",
  "bentConnector5",
  "curvedConnector2",
  "curvedConnector3",
  "curvedConnector4",
  "curvedConnector5",
]);

export const FLOW_HEADER: readonly [string, string] = ["Step", "Next step"];
const DELIMITER: readonly [string, string] = ["---", "---"];

// Where a line break between two characters is dropped rather than turned
// into a space: CJK punctuation, kana, ideographs and full-width forms, as
// CSS Text 3 §4.1.3 drops a break between two East Asian wide characters.
// Hangul is left out (Korean is written with spaces). Code point ranges, so
// the Python twin decides the same way.
const NO_SPACE_RANGES: readonly [number, number][] = [
  [0x3000, 0x303f],
  [0x3040, 0x30ff],
  [0x31f0, 0x31ff],
  [0x3400, 0x4dbf],
  [0x4e00, 0x9fff],
  [0xf900, 0xfaff],
  [0xff00, 0xffef],
  [0x20000, 0x3ffff],
];

const WHITE_SPACE = /^\p{White_Space}$/u;
const LINE_BREAK_RE = /\r\n|\r|\n/;
const PIPE_RE = /(\\*)\|/g;

/** The paragraph (`""` when no connector is a step, or when it would pass
 * the byte cap), how many lines
 * (connectors and line shapes) the part draws, and how many of them did not
 * become a step. A part with no connector glued at either end counts none. */
export interface FlowText {
  text: string;
  lines: number;
  unread: number;
  /** The paragraph would pass the byte cap and was not built (`text` is
   * empty): the caller names it as left out. */
  oversized: boolean;
}

function isXmlRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function tagOf(node: XmlNode): string | null {
  for (const key of Object.keys(node)) {
    if (key !== ":@") {
      return key;
    }
  }
  return null;
}

function localName(name: string): string {
  const brace = name.lastIndexOf("}");
  const unbraced = brace < 0 ? name : name.slice(brace + 1);
  const colon = unbraced.lastIndexOf(":");
  return colon < 0 ? unbraced : unbraced.slice(colon + 1);
}

/** An element's local name; `""` for text, comments and the like. */
function localTag(node: XmlNode): string {
  const tag = tagOf(node);
  return tag === null || tag.startsWith("#") || tag.startsWith("?") ? "" : localName(tag);
}

function childrenOf(node: XmlNode): XmlNode[] {
  const tag = tagOf(node);
  if (tag === null) {
    return [];
  }
  const value = node[tag];
  return Array.isArray(value) ? (value as XmlNode[]).filter(isXmlRecord) : [];
}

function childNamed(node: XmlNode, name: string): XmlNode | null {
  return childrenOf(node).find((child) => localTag(child) === name) ?? null;
}

/** An unprefixed attribute's value. */
function attribute(node: XmlNode, name: string): string | null {
  const attrs = node[":@"];
  if (!isXmlRecord(attrs)) {
    return null;
  }
  const value = attrs[`@_${name}`];
  return value === undefined ? null : String(value);
}

function textOf(node: XmlNode): string {
  const tag = tagOf(node);
  const value = tag === null ? undefined : node[tag];
  if (!Array.isArray(value)) {
    return "";
  }
  return value
    .filter((child): child is XmlNode => isXmlRecord(child) && "#text" in child)
    .map((child) => String(child["#text"]))
    .join("");
}

/** A shape's `cNvPr`, under its non-visual properties (`nvSpPr`,
 * `nvGrpSpPr`, …). */
function propertiesOf(shape: XmlNode): XmlNode | null {
  for (const child of childrenOf(shape)) {
    if (localTag(child).startsWith("nv")) {
      return childNamed(child, "cNvPr");
    }
  }
  return null;
}

function isHidden(shape: XmlNode): boolean {
  const properties = propertiesOf(shape);
  const hidden = properties !== null ? attribute(properties, "hidden") : null;
  return hidden === "1" || hidden === "true";
}

function strip(text: string): string {
  const chars = Array.from(text);
  let start = 0;
  let end = chars.length;
  while (start < end && WHITE_SPACE.test(chars[start]!)) {
    start += 1;
  }
  while (end > start && WHITE_SPACE.test(chars[end - 1]!)) {
    end -= 1;
  }
  return chars.slice(start, end).join("");
}

function noSpace(char: string): boolean {
  const code = char.codePointAt(0)!;
  return NO_SPACE_RANGES.some(([low, high]) => low <= code && code <= high);
}

/** ADR 0064 §2.4: a shape's text as a step name. Its lines (each `a:p`,
 * split again at a line break, `a:br` or one inside a run) are trimmed and
 * the blank ones dropped; two lines join with a space, or with nothing when
 * both characters at the break are CJK. Then it is written as a table
 * cell: `|` as `\|`, a backslash before it doubled. */
function nameOf(shape: XmlNode): string {
  const body = childNamed(shape, "txBody");
  const lines: string[] = [];
  for (const paragraph of body !== null ? childrenOf(body) : []) {
    if (localTag(paragraph) !== "p") {
      continue;
    }
    let joined = "";
    for (const child of childrenOf(paragraph)) {
      const name = localTag(child);
      if (name === "r" || name === "fld") {
        const run = childNamed(child, "t");
        joined += run !== null ? textOf(run) : "";
      } else if (name === "br") {
        joined += "\n";
      }
    }
    for (const line of joined.split(LINE_BREAK_RE)) {
      const trimmed = strip(line);
      if (trimmed !== "") {
        lines.push(trimmed);
      }
    }
  }
  const pieces: string[] = [];
  let last: string | null = null;
  for (const line of lines) {
    const next = String.fromCodePoint(line.codePointAt(0)!);
    if (last !== null && !(noSpace(last) && noSpace(next))) {
      pieces.push(" ");
    }
    pieces.push(line);
    // The line's last code point, read from its end: a trailing surrogate
    // pair is one character, as Python reads it.
    const tail = line.codePointAt(line.length - 1)!;
    last =
      tail >= 0xdc00 && tail <= 0xdfff && line.length >= 2
        ? String.fromCodePoint(line.codePointAt(line.length - 2)!)
        : String.fromCodePoint(tail);
  }
  return pieces.join("").replace(PIPE_RE, (_, slashes: string) => `${slashes}${slashes}\\|`);
}

/** Whether the connector's own line has an arrowhead at its start
 * (`a:headEnd`) and at its end (`a:tailEnd`). */
function arrowOf(connector: XmlNode): [boolean, boolean] {
  const properties = childNamed(connector, "spPr");
  const line = properties !== null ? childNamed(properties, "ln") : null;
  if (line === null) {
    return [false, false];
  }
  const has = (name: string): boolean => {
    const end = childNamed(line, name);
    return end !== null && (attribute(end, "type") || "none") !== "none";
  };
  return [has("headEnd"), has("tailEnd")];
}

/** The ids a connector's start and end are glued to. */
function gluedOf(connector: XmlNode): [string | null, string | null] {
  for (const child of childrenOf(connector)) {
    if (localTag(child).startsWith("nv")) {
      const inner = childNamed(child, "cNvCxnSpPr");
      if (inner === null) {
        return [null, null];
      }
      const start = childNamed(inner, "stCxn");
      const end = childNamed(inner, "endCxn");
      return [
        start !== null ? attribute(start, "id") : null,
        end !== null ? attribute(end, "id") : null,
      ];
    }
  }
  return [null, null];
}

/** A group, its parent, and its shapes with text: the first one's name and
 * how many, counted to two (a group holding two or more names nothing, ADR
 * 0064 §2.4). An ancestor holds every shape its descendants do, so its
 * count is never below theirs. */
class Group {
  first = "";
  count = 0;
  resolved = false;
  name: string | null = null;

  constructor(readonly parent: Group | null) {}
}

/** Counts a shape with text in `innermost` and the groups around it,
 * stopping at the first already at two: each group is passed at most twice,
 * so counting stays linear in the part. */
function addText(innermost: Group, text: string): void {
  let group: Group | null = innermost;
  while (group !== null && group.count < 2) {
    if (group.count === 0) {
      group.first = text;
    }
    group.count += 1;
    group = group.parent;
  }
}

/** The name `innermost` gives a textless shape inside it: its one text, none
 * for two or more, or its parent's when it has none. Resolved once per
 * group, iteratively, so a deep chain of groups costs its depth once, not
 * once per shape. */
function groupStep(innermost: Group): string | null {
  const chain: Group[] = [];
  let group: Group | null = innermost;
  while (group !== null && !group.resolved && group.count === 0) {
    chain.push(group);
    group = group.parent;
  }
  let name: string | null;
  if (group === null) {
    name = null;
  } else if (group.resolved) {
    name = group.name;
  } else {
    name = group.count === 1 ? group.first : null;
    group.resolved = true;
    group.name = name;
  }
  for (const passed of chain) {
    passed.resolved = true;
    passed.name = name;
  }
  return name;
}

interface Shape {
  name: string;
  group: Group | null;
  hidden: boolean;
}

const ENCODER = new TextEncoder();

/** The UTF-8 bytes `tableRow` writes for one row. */
function rowBytes(row: readonly string[]): number {
  let bytes = 1;
  for (const cell of row) {
    bytes += cell === "" ? 2 : ENCODER.encode(cell).length + 3;
  }
  return bytes;
}

/** The step paragraph ADR 0064 §2.5 defines for one drawing or slide part.
 * A paragraph that would pass `maxBytes` is not built: its `text` is empty
 * and `oversized` is set, so the caller names it as left out. */
export function flowText(root: XmlNode[], maxBytes: number): FlowText {
  const shapes = new Map<string, Shape[]>();
  const connectors: XmlNode[] = [];
  let lines = 0;
  // Walked with a stack, so nesting depth costs no recursion. Each entry
  // carries the innermost group around the element and whether it is
  // hidden or inside a hidden group.
  const stack: [XmlNode, Group | null, boolean][] = root
    .filter(isXmlRecord)
    .map((node): [XmlNode, Group | null, boolean] => [node, null, false])
    .reverse();
  const push = (nodes: XmlNode[], group: Group | null, hidden: boolean): void => {
    for (let index = nodes.length - 1; index >= 0; index -= 1) {
      stack.push([nodes[index]!, group, hidden]);
    }
  };
  while (stack.length > 0) {
    const [element, group, hiddenAbove] = stack.pop()!;
    const tag = tagOf(element);
    if (tag === MC_ALTERNATE) {
      // Office shows one alternative: the first choice, or the fallback
      // when there is none (ADR 0064 §2.1).
      const alternatives = childrenOf(element);
      const chosen =
        alternatives.find((child) => tagOf(child) === MC_CHOICE) ??
        alternatives.find((child) => tagOf(child) === MC_FALLBACK);
      push(chosen !== undefined ? childrenOf(chosen) : [], group, hiddenAbove);
      continue;
    }
    const name = localTag(element);
    if (!SHAPES.has(name)) {
      push(childrenOf(element), group, hiddenAbove);
      continue;
    }
    const hidden = hiddenAbove || isHidden(element);
    const properties = propertiesOf(element);
    const id = properties !== null ? attribute(properties, "id") : null;
    const text = name === "sp" && !hidden ? nameOf(element) : "";
    if (id !== null) {
      const found = shapes.get(id);
      if (found === undefined) {
        shapes.set(id, [{ name: text, group, hidden }]);
      } else {
        found.push({ name: text, group, hidden });
      }
    }
    if (text !== "" && group !== null) {
      addText(group, text);
    }
    if (name === "grpSp") {
      push(childrenOf(element), new Group(group), hidden);
    } else if (hidden) {
      continue;
    } else if (name === "cxnSp") {
      lines += 1;
      connectors.push(element);
    } else if (name === "sp") {
      const shapeProperties = childNamed(element, "spPr");
      const geometry = shapeProperties !== null ? childNamed(shapeProperties, "prstGeom") : null;
      if (geometry !== null && LINE_GEOMETRIES.has(attribute(geometry, "prst") ?? "")) {
        lines += 1;
      }
    }
  }

  /** ADR 0064 §2.4: the name an end glued to `id` gives. */
  const step = (id: string): string | null => {
    const found = shapes.get(id);
    if (found === undefined || found.length !== 1 || found[0]!.hidden) {
      return null;
    }
    const shape = found[0]!;
    if (shape.name !== "") {
      return shape.name;
    }
    return shape.group !== null ? groupStep(shape.group) : null;
  };

  // Names are numbered, so a row's key costs two numbers, not two copies of
  // the names.
  const numbers = new Map<string, number>();
  const numberOf = (name: string): number => {
    let number = numbers.get(name);
    if (number === undefined) {
      number = numbers.size;
      numbers.set(name, number);
    }
    return number;
  };
  const rows: [string, string][] = [];
  const seen = new Set<string>();
  let read = 0;
  let size =
    ENCODER.encode(tableRow([...FLOW_HEADER])).length + tableRow([...DELIMITER]).length + 1;
  let oversized = false;
  for (const connector of connectors) {
    const [head, tail] = arrowOf(connector);
    const [startId, endId] = gluedOf(connector);
    if (!(head || tail) || startId === null || endId === null) {
      continue;
    }
    const start = step(startId);
    const end = step(endId);
    // An end pair naming one step (a frame glued to its own label) is not a
    // step either.
    if (start === null || end === null || start === end) {
      continue;
    }
    read += 1;
    const pairs: [string, string][] = [];
    if (tail) {
      pairs.push([start, end]);
    }
    if (head) {
      pairs.push([end, start]);
    }
    for (const pair of pairs) {
      const key = `${numberOf(pair[0])},${numberOf(pair[1])}`;
      if (!seen.has(key)) {
        seen.add(key);
        rows.push(pair);
        // Counted before anything is joined: one long name glued to many
        // steps would otherwise build gigabytes to throw away.
        size += rowBytes(pair) + 1;
        oversized = oversized || size > maxBytes;
      }
    }
  }
  // ADR 0064 §2.6: a part where no connector is glued at either end draws
  // no flow (dividers, borders), and its lines are not counted.
  if (!connectors.some((connector) => gluedOf(connector).some((id) => id !== null))) {
    lines = 0;
  }
  const text =
    rows.length === 0 || oversized
      ? ""
      : [
          tableRow([...FLOW_HEADER]),
          tableRow([...DELIMITER]),
          ...rows.map((row) => tableRow(row)),
        ].join("\n");
  return { text, lines, unread: lines - read, oversized };
}
