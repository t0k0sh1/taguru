/**
 * `chart.ts` `chartText` — a DrawingML chart part as one table-shaped
 * paragraph (ADR 0059, issue #1117). The same hand-written chart XML cases
 * as the Python twin's `tests/unit/test_chart_text.py`, so the two readers
 * are held to the same text for the same bytes.
 */

import { XMLParser } from "fast-xml-parser";
import { describe, expect, test } from "vitest";

import { chartText, type ChartText } from "../../src/ingest-connectors/chart.js";
import { canonicalNames } from "../../src/ingest-connectors/xml-names.js";

const NS =
  'xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" ' +
  'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"';

// The options pptx.ts parses every part with, then its renaming by
// namespace.
function parse(xml: string): Record<string, unknown>[] {
  return canonicalNames(new XMLParser({
    preserveOrder: true,
    ignoreAttributes: false,
    attributeNamePrefix: "@_",
    trimValues: false,
    ignoreDeclaration: true,
    parseTagValue: false,
  }).parse(xml) as Record<string, unknown>[]);
}

function read(chartBody: string, maxRows?: number): ChartText {
  return chartText(
    parse(`<c:chartSpace ${NS}><c:chart>${chartBody}</c:chart></c:chartSpace>`),
    maxRows,
  );
}

function strCache(values: readonly (string | null)[], count?: number): string {
  const n = count ?? values.length;
  const pts = values
    .map((v, i) => (v === null ? "" : `<c:pt idx="${i}"><c:v>${v}</c:v></c:pt>`))
    .join("");
  return `<c:ptCount val="${n}"/>${pts}`;
}

function ser(
  name: string | null,
  cats: readonly (string | null)[] | null,
  vals: readonly (string | null)[],
  scatter = false,
): string {
  const tx =
    name !== null
      ? `<c:tx><c:strRef><c:f>S!$B$1</c:f><c:strCache>${strCache([name])}</c:strCache>` +
        "</c:strRef></c:tx>"
      : "";
  const [catTag, valTag] = scatter ? ["c:xVal", "c:yVal"] : ["c:cat", "c:val"];
  const cat =
    cats !== null
      ? `<${catTag}><c:strRef><c:f>S!$A$2</c:f><c:strCache>${strCache(cats)}` +
        `</c:strCache></c:strRef></${catTag}>`
      : "";
  const val =
    `<${valTag}><c:numRef><c:f>S!$B$2</c:f><c:numCache><c:formatCode>General</c:formatCode>` +
    `${strCache(vals)}</c:numCache></c:numRef></${valTag}>`;
  return `<c:ser><c:idx val="0"/>${tx}${cat}${val}</c:ser>`;
}

function richTitle(...paragraphs: string[]): string {
  const ps = paragraphs.map((p) => `<a:p><a:r><a:t>${p}</a:t></a:r></a:p>`).join("");
  return `<c:title><c:tx><c:rich><a:bodyPr/>${ps}</c:rich></c:tx></c:title>`;
}

test("title, axis title and a shared category table", () => {
  const part =
    richTitle("年度別売上") +
    "<c:plotArea><c:barChart>" +
    ser("売上", ["2024", "2025"], ["1", "2"]) +
    ser("利益", ["2024", "2025"], ["3", "4.5"]) +
    "</c:barChart><c:catAx/>" +
    `<c:valAx>${richTitle("百万円")}</c:valAx></c:plotArea>`;

  expect(read(part)).toEqual({
    text: "年度別売上\n百万円\n| | 売上 | 利益 |\n| 2024 | 1 | 3 |\n| 2025 | 2 | 4.5 |",
    totalRows: 2,
    keptRows: 2,
  });
});

test("values are copied verbatim, never re-formatted", () => {
  const part =
    "<c:plotArea><c:lineChart>" +
    ser("s", ["a"], ["1.0E+3"]) +
    ser("t", ["a"], ["007"]) +
    "</c:lineChart></c:plotArea>";

  expect(read(part).text).toBe("| | s | t |\n| a | 1.0E+3 | 007 |");
});

test("axis titles follow document order and every axis kind", () => {
  const part =
    "<c:plotArea>" +
    `<c:dateAx>${richTitle("日付")}</c:dateAx>` +
    `<c:serAx>${richTitle("系列軸")}</c:serAx>` +
    `<c:catAx>${richTitle("区分")}</c:catAx>` +
    `<c:valAx>${richTitle("金額")}</c:valAx>` +
    "</c:plotArea>";

  expect(read(part).text).toBe("日付\n系列軸\n区分\n金額");
});

test("a multi-paragraph rich title joins with newline and reads fields and breaks", () => {
  const title =
    "<c:title><c:tx><c:rich><a:bodyPr/>" +
    "<a:p><a:r><a:t>上</a:t></a:r><a:br/><a:fld><a:t>F</a:t></a:fld></a:p>" +
    "<a:p><a:r><a:t>下</a:t></a:r></a:p>" +
    "</c:rich></c:tx></c:title>";

  expect(read(title).text).toBe("上\vF\n下");
});

test("a title from a string reference cache", () => {
  const title =
    `<c:title><c:tx><c:strRef><c:f>S!$A$1</c:f><c:strCache>${strCache(["参照", "題"])}` +
    "</c:strCache></c:strRef></c:tx></c:title>";

  expect(read(title).text).toBe("参照 題");
});

describe.each([
  ["<c:title/>"],
  ["<c:title><c:tx/></c:title>"],
  ["<c:title><c:tx><c:rich><a:bodyPr/><a:p/></c:rich></c:tx></c:title>"],
])("a title without text adds no line (%s)", (title) => {
  test("only the rows remain", () => {
    const part =
      title + "<c:plotArea><c:barChart>" + ser("s", ["a"], ["1"]) + "</c:barChart></c:plotArea>";

    expect(read(part).text).toBe("| | s |\n| a | 1 |");
  });
});

test("a series name from a literal value", () => {
  const part =
    "<c:plotArea><c:barChart><c:ser><c:tx><c:v>直書き</c:v></c:tx>" +
    `<c:val><c:numLit>${strCache(["9"])}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | 直書き |\n| | 9 |");
});

test("a series without a name gets an empty header cell", () => {
  const part =
    "<c:plotArea><c:barChart>" + ser(null, ["a"], ["1"]) + "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| a | 1 |");
});

test("literal category caches are read", () => {
  const part =
    "<c:plotArea><c:pieChart><c:ser>" +
    `<c:cat><c:strLit>${strCache(["x", "y"])}</c:strLit></c:cat>` +
    `<c:val><c:numLit>${strCache(["1", "2"])}</c:numLit></c:val>` +
    "</c:ser></c:pieChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| x | 1 |\n| y | 2 |");
});

test("a numeric category reference is read", () => {
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    `<c:cat><c:numRef><c:f>S!$A$2</c:f><c:numCache>${strCache(["2024", "2025"])}` +
    "</c:numCache></c:numRef></c:cat>" +
    `<c:val><c:numRef><c:f>S!$B$2</c:f><c:numCache>${strCache(["5", "6"])}` +
    "</c:numCache></c:numRef></c:val>" +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| 2024 | 5 |\n| 2025 | 6 |");
});

test("a missing point index is an empty cell", () => {
  const part =
    "<c:plotArea><c:barChart>" +
    ser("s", ["a", null, "c"], ["1", "2", null]) +
    "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | s |\n| a | 1 |\n| | 2 |\n| c | |");
});

test("rows exist only where a point does", () => {
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    '<c:val><c:numLit><c:pt idx="2"><c:v>7</c:v></c:pt></c:numLit></c:val>' +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part)).toEqual({ text: "| | |\n| | 7 |", totalRows: 1, keptRows: 1 });
});

describe.each([["x"], ["-1"]])("an unusable point index is skipped (%s)", (idx) => {
  test("only the usable point remains", () => {
    const part =
      "<c:plotArea><c:barChart><c:ser>" +
      `<c:val><c:numLit><c:pt idx="${idx}"><c:v>7</c:v></c:pt>` +
      '<c:pt idx="0"><c:v>8</c:v></c:pt></c:numLit></c:val>' +
      "</c:ser></c:barChart></c:plotArea>";

    expect(read(part).text).toBe("| | |\n| | 8 |");
  });
});

test("the point count is not used", () => {
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    '<c:val><c:numLit><c:ptCount val="many"/><c:pt idx="1"><c:v>7</c:v></c:pt>' +
    "</c:numLit></c:val></c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| | 7 |");
});

test("a point without a value element is empty", () => {
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    '<c:val><c:numLit><c:ptCount val="2"/><c:pt idx="0"/><c:pt idx="1"><c:v>3</c:v></c:pt>' +
    "</c:numLit></c:val></c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| | 3 |");
});

test("multi-level categories carry outer labels forward", () => {
  const cat =
    "<c:cat><c:multiLvlStrRef><c:f>S!$A$2:$B$5</c:f><c:multiLvlStrCache>" +
    '<c:ptCount val="4"/>' +
    '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt>' +
    '<c:pt idx="2"><c:v>Q1</c:v></c:pt><c:pt idx="3"><c:v>Q2</c:v></c:pt></c:lvl>' +
    '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt><c:pt idx="2"><c:v>West</c:v></c:pt></c:lvl>' +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    cat +
    `<c:val><c:numLit>${strCache(["1", "2", "3", "4"])}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe(
    "| | |\n| East / Q1 | 1 |\n| East / Q2 | 2 |\n| West / Q1 | 3 |\n| West / Q2 | 4 |",
  );
});

test("a multi-level innermost label is never carried forward", () => {
  // ADR 0059 §2.3: only an outer level carries its label forward. An index
  // the innermost level holds no point at has no innermost label.
  const cat =
    "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>" +
    '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt><c:pt idx="1"><c:v>Q2</c:v></c:pt></c:lvl>' +
    '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt><c:pt idx="2"><c:v>West</c:v></c:pt></c:lvl>' +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    cat +
    `<c:val><c:numLit>${strCache(["1", "2", "3"])}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| East / Q1 | 1 |\n| East / Q2 | 2 |\n| West | 3 |");
});

describe.each([
  [
    "a default namespace",
    '<chartSpace xmlns="http://schemas.openxmlformats.org/drawingml/2006/chart" ' +
      'xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/main"><chart>' +
      "<title><tx><rich><d:p><d:r><d:t>T</d:t></d:r></d:p></rich></tx></title>" +
      "<plotArea><barChart><ser><cat><strLit><pt idx=\"0\"><v>a</v></pt></strLit></cat>" +
      "<val><numLit><pt idx=\"0\"><v>1</v></pt></numLit></val></ser></barChart></plotArea>" +
      "</chart></chartSpace>",
  ],
  [
    "another prefix",
    '<cs:chartSpace xmlns:cs="http://schemas.openxmlformats.org/drawingml/2006/chart" ' +
      'xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/main"><cs:chart>' +
      "<cs:title><cs:tx><cs:rich><d:p><d:r><d:t>T</d:t></d:r></d:p></cs:rich></cs:tx></cs:title>" +
      "<cs:plotArea><cs:barChart><cs:ser><cs:cat><cs:strLit><cs:pt idx=\"0\"><cs:v>a</cs:v>" +
      "</cs:pt></cs:strLit></cs:cat><cs:val><cs:numLit><cs:pt idx=\"0\"><cs:v>1</cs:v></cs:pt>" +
      "</cs:numLit></cs:val></cs:ser></cs:barChart></cs:plotArea></cs:chart></cs:chartSpace>",
  ],
])("a chart part written with %s", (_label, xml) => {
  test("reads by namespace, as the Python twin's ElementTree does", () => {
    expect(chartText(parse(xml)).text).toBe("T\n| | |\n| a | 1 |");
  });
});

test("the c: prefix bound to another namespace is not a chart part", () => {
  const xml = '<c:chartSpace xmlns:c="urn:other"><c:chart/></c:chartSpace>';
  expect(() => chartText(parse(xml))).toThrow(/not a chart part/);
});

test("a value past every category level still takes the outer label", () => {
  // A value at an index no category level names keeps the outer label in
  // force there; the innermost label is not carried (ADR 0059 §2.3).
  const cat =
    "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>" +
    '<c:lvl><c:pt idx="0"><c:v>Q1</c:v></c:pt></c:lvl>' +
    '<c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt></c:lvl>' +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const shared =
    "<c:plotArea><c:barChart>" +
    `<c:ser>${cat}<c:val><c:numLit>${strCache(["1", "2"])}</c:numLit></c:val></c:ser>` +
    `<c:ser>${cat}<c:val><c:numLit>${strCache(["3"])}</c:numLit></c:val></c:ser>` +
    "</c:barChart></c:plotArea>";

  expect(read(shared).text).toBe("| | | |\n| East / Q1 | 1 | 3 |\n| East | 2 | |");

  const split =
    "<c:plotArea><c:barChart>" +
    `<c:ser>${cat}<c:val><c:numLit>${strCache(["1", "2"])}</c:numLit></c:val></c:ser>` +
    ser("t", ["x"], ["9"]) +
    "</c:barChart></c:plotArea>";

  expect(read(split).text).toBe(
    "| | |\n| East / Q1 | 1 |\n| East | 2 |\n| | t |\n| x | 9 |",
  );
});

test("multi-level without a point count skips bad indexes", () => {
  const cat =
    "<c:cat><c:multiLvlStrRef><c:multiLvlStrCache>" +
    '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt><c:pt idx="1"/><c:pt idx="z"><c:v>q</c:v></c:pt>' +
    '<c:pt idx="-3"><c:v>q</c:v></c:pt></c:lvl>' +
    '<c:lvl><c:pt idx="0"><c:v>G</c:v></c:pt></c:lvl>' +
    "<c:lvl/>" +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    cat +
    `<c:val><c:numLit>${strCache(["1", "2"])}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| G / a | 1 |\n| G | 2 |");
});

test("multi-level ignores the point count", () => {
  const cat =
    '<c:cat><c:multiLvlStrRef><c:multiLvlStrCache><c:ptCount val="?"/>' +
    '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt></c:lvl>' +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    cat +
    `<c:val><c:numLit>${strCache(["1"])}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| a | 1 |");
});

test("series with different categories each get their own table", () => {
  const part =
    "<c:plotArea><c:scatterChart>" +
    ser("p1", ["1", "3"], ["2", "4"], true) +
    ser("p2", ["5"], ["6"], true) +
    "</c:scatterChart></c:plotArea>";

  expect(read(part)).toEqual({
    text: "| | p1 |\n| 1 | 2 |\n| 3 | 4 |\n| | p2 |\n| 5 | 6 |",
    totalRows: 3,
    keptRows: 3,
  });
});

test("a series without categories shares the others' table", () => {
  const part =
    "<c:plotArea><c:barChart>" +
    ser("s", ["a", "b"], ["1", "2"]) +
    ser("t", null, ["3", "4"]) +
    "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | s | t |\n| a | 1 | 3 |\n| b | 2 | 4 |");
});

test("a combination chart lists every plot's series in order", () => {
  const part =
    "<c:plotArea><c:layout/><c:barChart>" +
    ser("棒", ["a"], ["1"]) +
    "</c:barChart><c:lineChart>" +
    ser("線", ["a"], ["2"]) +
    "</c:lineChart></c:plotArea>";

  expect(read(part).text).toBe("| | 棒 | 線 |\n| a | 1 | 2 |");
});

test("the row cap keeps the first rows across tables and reports the cut", () => {
  const part =
    "<c:plotArea><c:scatterChart>" +
    ser("p1", ["1", "3"], ["2", "4"], true) +
    ser("p2", ["5"], ["6"], true) +
    "</c:scatterChart></c:plotArea>";

  expect(read(part, 2)).toEqual({
    text: "| | p1 |\n| 1 | 2 |\n| 3 | 4 |",
    totalRows: 3,
    keptRows: 2,
  });
  const full = read(part, 3);
  expect(full.keptRows).toBe(full.totalRows);
});

test("the row cap drops an unnamed table's header once no rows fit", () => {
  const part =
    "<c:plotArea><c:scatterChart>" +
    ser("p1", ["1"], ["2"], true) +
    ser(null, ["5"], ["6"], true) +
    "</c:scatterChart></c:plotArea>";

  expect(read(part, 1).text).toBe("| | p1 |\n| 1 | 2 |");
});

test("the row cap drops every table it leaves no row of", () => {
  // Past the cap, a per-series table is dropped whole, so thousands of
  // series do not leave a run of header-only rows.
  const part =
    "<c:plotArea><c:scatterChart>" +
    [1, 2, 3, 4, 5].map((i) => ser(`p${i}`, [String(i)], [String(i)], true)).join("") +
    "</c:scatterChart></c:plotArea>";

  expect(read(part, 1)).toEqual({ text: "| | p1 |\n| 1 | 1 |", totalRows: 5, keptRows: 1 });
});

test("the row cap builds only the rows it keeps", () => {
  // 200 series sharing one table, each holding 500 points at its own
  // indexes: 100,000 rows of 201 cells if every row were built before the
  // cut. Only the kept row is built; the rest are counted.
  let series = "";
  for (let s = 0; s < 200; s += 1) {
    let points = "";
    for (let i = 0; i < 500; i += 1) {
      points += `<c:pt idx="${s * 500 + i}"><c:v>${s}</c:v></c:pt>`;
    }
    series += `<c:ser><c:idx val="${s}"/><c:val><c:numRef><c:numCache>${points}</c:numCache></c:numRef></c:val></c:ser>`;
  }
  const capped = read(`<c:plotArea><c:barChart>${series}</c:barChart></c:plotArea>`, 1);

  expect([capped.totalRows, capped.keptRows]).toEqual([100_000, 1]);
  expect(capped.text.split("\n")[1]).toBe("| | 0 |" + " |".repeat(199));
});

test("a named series with no points still shows its name", () => {
  const part = "<c:plotArea><c:barChart>" + ser("s", null, []) + "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | s |");
});

test.each([
  ["\u3000", false],
  ["\u00a0 \t", false],
  ["\u0085", true],
  ["\ufeff", true],
])("blank cells use one whitespace set shared with Python (%j)", (cell, kept) => {
  // Python's strip() and JavaScript's trim() disagree on U+0085 and
  // U+FEFF; both twins use one fixed set instead.
  const part =
    "<c:plotArea><c:barChart>" + ser(null, [cell], [null]) + "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe(kept ? `| | |\n| ${cell} | |` : "");
});

test("a chart with no plot area or no chart element is empty", () => {
  expect(read("")).toEqual({ text: "", totalRows: 0, keptRows: 0 });
  expect(chartText(parse(`<c:chartSpace ${NS}/>`))).toEqual({
    text: "",
    totalRows: 0,
    keptRows: 0,
  });
});

test("non-chart elements in the plot area are ignored", () => {
  const part =
    "<c:plotArea><c:spPr/><c:dTable/><c:barChart>" +
    ser("s", ["a"], ["1"]) +
    "</c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | s |\n| a | 1 |");
});

test("a part that is not a chart throws", () => {
  expect(() => chartText(parse("<x/>"))).toThrow(/not a chart part/);
  expect(() => chartText([])).toThrow(/not a chart part/);
});

describe.each([
  // A stated count far past the points the file holds.
  ['<c:ptCount val="2000000000"/><c:pt idx="0"><c:v>1</c:v></c:pt>'],
  // A point at an index far past the others.
  ['<c:pt idx="0"><c:v>1</c:v></c:pt><c:pt idx="2000000000"><c:v>2</c:v></c:pt>'],
])("huge stated indexes cost only the points present (%s)", (points) => {
  test("nothing is sized from the stated numbers", () => {
    // ADR 0059 §2.3: idx and c:ptCount are numbers the file states;
    // nothing is sized from them.
    const part =
      "<c:plotArea><c:barChart><c:ser>" +
      `<c:val><c:numLit>${points}</c:numLit></c:val>` +
      "</c:ser></c:barChart></c:plotArea>";

    const text = read(part).text;
    expect(text.startsWith("| | |\n| | 1 |")).toBe(true);
    expect(text.length).toBeLessThan(32);
  });
});

test("only plain decimal indexes up to 2^53 - 1 are used", () => {
  // Mirrors the Python twin: past MAX_SAFE_INTEGER two distinct indexes
  // would collapse into one number, and `1_0`, signs and non-ASCII digits
  // are not plain decimal indexes.
  const points = [
    '<c:pt idx="0"><c:v>a</c:v></c:pt>',
    '<c:pt idx=" 1 "><c:v>b</c:v></c:pt>',
    '<c:pt idx="1_0"><c:v>x</c:v></c:pt>',
    '<c:pt idx="+2"><c:v>x</c:v></c:pt>',
    '<c:pt idx="３"><c:v>x</c:v></c:pt>',
    '<c:pt idx="9007199254740991"><c:v>z</c:v></c:pt>',
    '<c:pt idx="9007199254740992"><c:v>x</c:v></c:pt>',
    '<c:pt idx="99999999999999999998"><c:v>x</c:v></c:pt>',
    '<c:pt idx="99999999999999999999"><c:v>x</c:v></c:pt>',
  ].join("");
  const part =
    "<c:plotArea><c:barChart><c:ser>" +
    `<c:val><c:numLit>${points}</c:numLit></c:val>` +
    "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| | a |\n| | b |\n| | z |");
});

test("huge multi-level indexes cost only the points present", () => {
  const cat =
    '<c:cat><c:multiLvlStrRef><c:multiLvlStrCache><c:ptCount val="2000000000"/>' +
    '<c:lvl><c:pt idx="0"><c:v>a</c:v></c:pt><c:pt idx="2000000000"><c:v>b</c:v></c:pt></c:lvl>' +
    '<c:lvl><c:pt idx="0"><c:v>G</c:v></c:pt></c:lvl>' +
    "</c:multiLvlStrCache></c:multiLvlStrRef></c:cat>";
  const part = "<c:plotArea><c:barChart><c:ser>" + cat + "</c:ser></c:barChart></c:plotArea>";

  expect(read(part).text).toBe("| | |\n| G / a | |\n| G / b | |");
});
