/**
 * `xml-names.ts` `canonicalNames` — elements and prefixed attributes
 * renamed by the namespace their prefix is bound to (issue #1119).
 */

import { XMLParser } from "fast-xml-parser";
import { expect, test } from "vitest";

import { canonicalNames, countElements } from "../../src/ingest-connectors/xml-names.js";

const P = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const W = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const RELS = "http://schemas.openxmlformats.org/package/2006/relationships";

type XmlNode = Record<string, unknown>;

// The options pptx.ts and docx.ts parse every part with.
function names(xml: string): XmlNode[] {
  return canonicalNames(
    new XMLParser({
      preserveOrder: true,
      ignoreAttributes: false,
      attributeNamePrefix: "@_",
      trimValues: false,
      ignoreDeclaration: true,
      parseTagValue: false,
    }).parse(xml) as XmlNode[],
  );
}

/** Each element as its name and its attribute names, namespace
 * declarations left out, depth first. */
function shape(nodes: XmlNode[]): string[] {
  const out: string[] = [];
  for (const node of nodes) {
    const tag = Object.keys(node).find((key) => key !== ":@")!;
    if (tag === "#text") {
      continue;
    }
    const attrs = Object.keys((node[":@"] as XmlNode | undefined) ?? {}).filter(
      (key) => key !== "@_xmlns" && !key.startsWith("@_xmlns:"),
    );
    out.push([tag, ...attrs].join(" "));
    out.push(...shape(node[tag] as XmlNode[]));
  }
  return out;
}

test("the usual prefixes keep their names", () => {
  expect(
    shape(names(`<p:sld xmlns:p="${P}" xmlns:a="${A}" xmlns:r="${R}"><a:t r:id="1" b="2"/></p:sld>`)),
  ).toEqual(["p:sld", "a:t @_r:id @_b"]);
});

test("a default namespace and other prefixes take the usual names", () => {
  expect(
    shape(
      names(`<x:sld xmlns:x="${P}" xmlns="${A}" xmlns:rel="${R}"><t rel:id="1"/></x:sld>`),
    ),
  ).toEqual(["p:sld", "a:t @_r:id"]);
});

test("an unprefixed attribute stays in no namespace under a default one", () => {
  // `w:val` and `val` are different attributes; a default namespace
  // never applies to an attribute.
  expect(shape(names(`<pStyle xmlns="${W}" val="x"/>`))).toEqual(["w:pStyle @_val"]);
  expect(shape(names(`<pStyle xmlns="${W}" xmlns:o="${W}" o:val="x"/>`))).toEqual([
    "w:pStyle @_w:val",
  ]);
});

test("a prefixed attribute keeps its namespace even where elements drop it", () => {
  // `pr:idx` and `idx` are two attributes; the package-relationships
  // namespace drops its prefix from element names only.
  const [root] = names(`<pr:Relationship xmlns:pr="${RELS}" idx="0" pr:idx="1"/>`);
  expect(root![":@"]).toEqual({
    "@_xmlns:pr": RELS,
    "@_idx": "0",
    [`@_{${RELS}}idx`]: "1",
  });
});

test("package relationships take no prefix", () => {
  expect(
    shape(names(`<pr:Relationships xmlns:pr="${RELS}"><pr:Relationship Id="1"/></pr:Relationships>`)),
  ).toEqual(["Relationships", "Relationship @_Id"]);
});

test("a usual prefix bound to another namespace never matches", () => {
  expect(shape(names(`<p:sld xmlns:p="urn:other" p:id="1"><Relationship/></p:sld>`))).toEqual([
    "{urn:other}sld @_{urn:other}id",
    "{}Relationship",
  ]);
});

test("a declaration is in force only inside its element", () => {
  expect(
    shape(names(`<root xmlns="${A}"><t xmlns="${P}"><t/></t><t/></root>`)),
  ).toEqual(["a:root", "p:t", "p:t", "a:t"]);
  expect(shape(names(`<a xmlns="${A}"><b xmlns=""/></a>`))).toEqual(["a:a", "{}b"]);
});

test("the xml prefix needs no declaration", () => {
  expect(shape(names(`<t xmlns="${W}" xml:space="preserve"/>`))).toEqual([
    "w:t @_xml:space",
  ]);
});

test.each([
  ["element", "<p:sld/>"],
  ["attribute", `<sld xmlns="${P}" r:id="1"/>`],
  ["nested element", `<p:sld xmlns:p="${P}"><a:t/></p:sld>`],
])("an unbound %s prefix throws", (_label, xml) => {
  expect(() => names(xml)).toThrow(/^namespace prefix "[a-z]+" is not bound$/);
});

test("one attribute given twice through two prefixes throws", () => {
  // lxml refuses it too; keeping either value would silently pick one.
  expect(() => names(`<pStyle xmlns:x="${W}" xmlns:y="${W}" x:val="a" y:val="b"/>`)).toThrow(
    'attribute "val" is given twice in one namespace',
  );
  expect(shape(names(`<pStyle xmlns:x="${W}" xmlns:y="${A}" x:val="a" y:val="b"/>`))).toEqual([
    "{}pStyle @_w:val @_a:val",
  ]);
});

test("text and attribute values are kept", () => {
  const [root] = names(`<p xmlns="${A}" x="1"><r>t<!-- c --> u</r></p>`);
  expect(root).toEqual({
    "a:p": [{ "a:r": [{ "#text": "t u" }] }],
    ":@": { "@_xmlns": A, "@_x": "1" },
  });
});

test("a deeply nested part does not overflow the stack", () => {
  const depth = 100_000;
  const nodes: XmlNode[] = [];
  let level = nodes;
  for (let i = 0; i < depth; i += 1) {
    const kids: XmlNode[] = [];
    level.push(i === 0 ? { "x:p": kids, ":@": { "@_xmlns:x": W } } : { "x:p": kids });
    level = kids;
  }
  canonicalNames(nodes);
  let node = nodes[0]!;
  for (let i = 1; i < depth; i += 1) {
    node = (node["w:p"] as XmlNode[])[0]!;
  }
  expect(Object.keys(node)).toEqual(["w:p"]);
});

test("countElements counts at any depth and adds to the counts it is given", () => {
  const wanted = new Set(["p:oleObj", "a:t"]);
  const counts = new Map<string, number>();
  countElements(
    names(`<p:sld xmlns:p="${P}" xmlns:a="${A}"><a:t>x</a:t><g><p:oleObj/><h><p:oleObj/></h></g></p:sld>`),
    wanted,
    counts,
  );
  expect(counts).toEqual(new Map([["a:t", 1], ["p:oleObj", 2]]));

  // A second part adds to the same counts, as PPTX does slide by slide.
  countElements(names(`<x:oleObj xmlns:x="${P}"/>`), wanted, counts);
  expect(counts.get("p:oleObj")).toBe(3);

  // Text alone, or a name not asked for, counts nothing.
  const none = new Map<string, number>();
  countElements(names(`<w:p xmlns:w="${W}">t</w:p>`), wanted, none);
  expect(none).toEqual(new Map());
});
