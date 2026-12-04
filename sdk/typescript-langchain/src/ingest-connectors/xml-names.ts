/**
 * Namespace-aware element and attribute names for the OOXML connectors
 * (issue #1119). fast-xml-parser keeps each name's prefix as written, so
 * a lookup for `"p:sp"` misses a slide written with a default namespace
 * or another prefix that the Python twins (python-pptx, python-docx and
 * ElementTree, all namespace-aware) read. `canonicalNames` renames every
 * element, and every prefixed attribute, by the namespace its prefix is
 * bound to, so the connectors' prefixed lookups match by namespace.
 */

/** One `fast-xml-parser` `preserveOrder` node: one tag-name key mapping
 * to its children (or `#text` to a text value), plus an optional `:@` key
 * holding its attributes (`@_`-prefixed). */
type XmlNode = Record<string, unknown>;

const XML_NAMESPACE = "http://www.w3.org/XML/1998/namespace";

// The prefix each namespace the connectors read is renamed to. The
// package-relationships namespace maps to no prefix, so a `.rels` part
// reads as `Relationships`/`Relationship` whatever it is written with.
const CANONICAL_PREFIXES: ReadonlyMap<string, string> = new Map([
  ["http://schemas.openxmlformats.org/presentationml/2006/main", "p"],
  ["http://schemas.openxmlformats.org/drawingml/2006/main", "a"],
  ["http://schemas.openxmlformats.org/drawingml/2006/chart", "c"],
  ["http://schemas.openxmlformats.org/drawingml/2006/diagram", "dgm"],
  ["http://schemas.openxmlformats.org/officeDocument/2006/relationships", "r"],
  ["http://schemas.openxmlformats.org/wordprocessingml/2006/main", "w"],
  ["http://schemas.openxmlformats.org/package/2006/metadata/core-properties", "cp"],
  ["http://purl.org/dc/elements/1.1/", "dc"],
  ["http://schemas.openxmlformats.org/package/2006/relationships", ""],
  [XML_NAMESPACE, "xml"],
]);

const ATTRIBUTE_PREFIX = "@_";

function isXmlRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isNamespaceDeclaration(key: string): boolean {
  return key === "@_xmlns" || key.startsWith("@_xmlns:");
}

/** `name`'s canonical form: `p:sp` for a known namespace, the bare local
 * name for the one mapped to no prefix, and `{uri}local` for any other
 * (`{}local` for no namespace), so a prefix bound to another namespace
 * never matches a known one. */
function canonical(uri: string, local: string): string {
  const known = CANONICAL_PREFIXES.get(uri);
  if (known === undefined) {
    return `{${uri}}${local}`;
  }
  return known === "" ? local : `${known}:${local}`;
}

/** A prefixed attribute's canonical form. Unlike an element's, it never
 * drops its namespace: an unprefixed attribute is in no namespace whatever
 * the default, so `pr:idx` and `idx` must stay two attributes even for the
 * package-relationships namespace, whose elements take no prefix. */
function canonicalAttribute(uri: string, local: string): string {
  const known = CANONICAL_PREFIXES.get(uri);
  return known === undefined || known === "" ? `{${uri}}${local}` : `${known}:${local}`;
}

function splitName(name: string): [string, string] {
  const colon = name.indexOf(":");
  return colon < 0 ? ["", name] : [name.slice(0, colon), name.slice(colon + 1)];
}

function resolve(scope: ReadonlyMap<string, string>, prefix: string): string {
  const uri = scope.get(prefix);
  if (uri === undefined) {
    // lxml refuses such a part, so the Python twins fail it as corrupt.
    throw new Error(`namespace prefix "${prefix}" is not bound`);
  }
  return uri;
}

/**
 * Renames, in place, every element in `nodes` (as parsed with
 * `preserveOrder: true`) and every prefixed attribute by its namespace,
 * and returns `nodes`. An unprefixed attribute keeps its name: a default
 * namespace never applies to attributes. Namespace declarations are kept
 * as written. Throws when a prefix is not bound, or when two prefixes
 * bound to one namespace give an element the same attribute, as lxml
 * does. Call it once per parse: a renamed tree is not input for it again.
 */
export function canonicalNames(nodes: XmlNode[]): XmlNode[] {
  const root: ReadonlyMap<string, string> = new Map([
    ["", ""],
    ["xml", XML_NAMESPACE],
  ]);
  // Walked with an explicit stack, so a deeply nested part cannot
  // overflow the call stack here.
  const stack: Array<[XmlNode[], ReadonlyMap<string, string>]> = [[nodes, root]];
  while (stack.length > 0) {
    const [siblings, scope] = stack.pop()!;
    for (const node of siblings) {
      const tag = Object.keys(node).find((key) => key !== ":@");
      if (tag === undefined || tag.startsWith("#") || tag.startsWith("?")) {
        continue;
      }
      const attrs = node[":@"];
      let local = scope;
      if (isXmlRecord(attrs)) {
        for (const [key, value] of Object.entries(attrs)) {
          if (isNamespaceDeclaration(key)) {
            if (local === scope) {
              local = new Map(scope);
            }
            (local as Map<string, string>).set(
              key === "@_xmlns" ? "" : key.slice("@_xmlns:".length),
              String(value),
            );
          }
        }
        const renamed: Record<string, unknown> = {};
        for (const [key, value] of Object.entries(attrs)) {
          const [prefix, name] = splitName(key.slice(ATTRIBUTE_PREFIX.length));
          const renamedKey =
            isNamespaceDeclaration(key) || prefix === ""
              ? key
              : ATTRIBUTE_PREFIX + canonicalAttribute(resolve(local, prefix), name);
          if (Object.hasOwn(renamed, renamedKey)) {
            // Two prefixes bound to one namespace name the same attribute
            // twice, which lxml refuses as well.
            throw new Error(`attribute "${name}" is given twice in one namespace`);
          }
          renamed[renamedKey] = value;
        }
        node[":@"] = renamed;
      }
      const [prefix, name] = splitName(tag);
      const renamedTag = canonical(resolve(local, prefix), name);
      const kids = node[tag];
      if (renamedTag !== tag) {
        delete node[tag];
        node[renamedTag] = kids;
      }
      if (Array.isArray(kids)) {
        stack.push([kids as XmlNode[], local]);
      }
    }
  }
  return nodes;
}

/** Adds to `counts` how many elements in `nodes` (renamed by
 * `canonicalNames`), at any depth, carry each name in `names`. */
export function countElements(
  nodes: readonly XmlNode[],
  names: ReadonlySet<string>,
  counts: Map<string, number>,
): void {
  const stack: XmlNode[][] = [nodes as XmlNode[]];
  while (stack.length > 0) {
    for (const node of stack.pop()!) {
      const tag = Object.keys(node).find((key) => key !== ":@");
      if (tag === undefined) {
        continue;
      }
      if (names.has(tag)) {
        counts.set(tag, (counts.get(tag) ?? 0) + 1);
      }
      const kids = node[tag];
      if (Array.isArray(kids)) {
        stack.push(kids as XmlNode[]);
      }
    }
  }
}
