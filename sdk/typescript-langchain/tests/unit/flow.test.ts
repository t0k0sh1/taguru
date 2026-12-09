/**
 * The shared flow reader (ADR 0064, issue #1118), read from the fixture the
 * Python twin reads too (`tests/fixtures/flow/cases.json`). Parts are parsed
 * as the connectors parse them: `preserveOrder`, then `canonicalNames`.
 */

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { XMLParser } from "fast-xml-parser";
import { describe, expect, it } from "vitest";

import { MAX_PASSAGE_BYTES } from "../../src/extract.js";
import { flowText } from "../../src/ingest-connectors/flow.js";
import { MAX_NESTED_TAGS } from "../../src/ingest-connectors/structure.js";
import { canonicalNames } from "../../src/ingest-connectors/xml-names.js";
import { resolveReferences } from "../../src/ingest-connectors/xml-references.js";

interface FlowCase {
  name: string;
  part: string;
  expected: { text: string; lines: number; unread: number };
}

const CASES = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/flow/cases.json"),
    "utf-8",
  ),
) as FlowCase[];

function nodesOf(xml: string): Record<string, unknown>[] {
  const resolved = resolveReferences(xml);
  if ("error" in resolved) {
    throw new Error(resolved.error);
  }
  const parser = new XMLParser({
    preserveOrder: true,
    maxNestedTags: MAX_NESTED_TAGS,
    ignoreAttributes: false,
    attributeNamePrefix: "@_",
    trimValues: false,
    ignoreDeclaration: true,
    parseTagValue: false,
  });
  return canonicalNames(parser.parse(resolved.text) as Record<string, unknown>[]);
}

describe("flowText", () => {
  it("the fixture keeps its cases", () => {
    expect(CASES.length).toBeGreaterThanOrEqual(10);
  });

  it.each(CASES.map((testCase) => [testCase.name, testCase] as const))(
    "%s",
    (_, testCase) => {
      const { text, lines, unread } = flowText(nodesOf(testCase.part), MAX_PASSAGE_BYTES);
      expect({ text, lines, unread }).toEqual(testCase.expected);
    },
  );
});

const NS =
  'xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" ' +
  'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"';

function sp(id: number, text = "", paragraphs = ""): string {
  const body = paragraphs || (text ? `<a:p><a:r><a:t>${text}</a:t></a:r></a:p>` : "");
  return (
    `<xdr:sp><xdr:nvSpPr><xdr:cNvPr id="${id}" name="s"/></xdr:nvSpPr>` +
    `<xdr:txBody>${body}</xdr:txBody></xdr:sp>`
  );
}

function cxn(id: number, start: number, end: number): string {
  return (
    `<xdr:cxnSp><xdr:nvCxnSpPr><xdr:cNvPr id="${id}" name="c"/><xdr:cNvCxnSpPr>` +
    `<a:stCxn id="${start}"/><a:endCxn id="${end}"/></xdr:cNvCxnSpPr></xdr:nvCxnSpPr>` +
    '<xdr:spPr><a:ln><a:tailEnd type="triangle"/></a:ln></xdr:spPr></xdr:cxnSp>'
  );
}

describe("flowText on large parts", () => {
  it("names every frame in a chain of nested groups once", () => {
    // Nested groups, a textless frame in each and the one text at the top:
    // every frame takes the top's text, each glued to the step B. 250 levels,
    // under the 256-element nesting cap (#1164); the Python twin's test goes
    // to 3,000.
    const depth = 250;
    let opened = "";
    let connectors = "";
    for (let level = 0; level < depth; level += 1) {
      opened +=
        `<xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="${10_000 + level}" name="g"/>` +
        `</xdr:nvGrpSpPr>${sp(20_000 + level)}`;
      connectors += cxn(30_000 + level, 20_000 + level, 3);
    }
    const part =
      `<xdr:wsDr ${NS}><xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="1" name="top"/>` +
      `</xdr:nvGrpSpPr>${sp(2, "Top")}${opened}${"</xdr:grpSp>".repeat(depth)}</xdr:grpSp>` +
      `${sp(3, "B")}${connectors}</xdr:wsDr>`;
    const flow = flowText(nodesOf(part), MAX_PASSAGE_BYTES);
    expect(flow.text).toBe("| Step | Next step |\n| --- | --- |\n| Top | B |");
    expect([flow.lines, flow.unread]).toEqual([depth, 0]);
  });

  it("refuses one long name glued to many steps before building it", () => {
    // A quarter-cap name glued to 2,000 steps would build ~4 GB of rows.
    const hub = "x".repeat(Math.floor(MAX_PASSAGE_BYTES / 4));
    let others = "";
    for (let index = 0; index < 2000; index += 1) {
      others += sp(100 + index, `s${index}`) + cxn(5000 + index, 1, 100 + index);
    }
    const flow = flowText(nodesOf(`<xdr:wsDr ${NS}>${sp(1, hub)}${others}</xdr:wsDr>`), MAX_PASSAGE_BYTES);
    expect(flow.oversized).toBe(true);
    expect(flow.text).toBe("");
    expect([flow.lines, flow.unread]).toEqual([2000, 0]);
  });

  it("joins a name of many lines in one pass", () => {
    const lines = 50_000;
    const paragraphs = "<a:p><a:r><a:t>x</a:t></a:r></a:p>".repeat(lines);
    const part = `<xdr:wsDr ${NS}>${sp(1, "", paragraphs)}${sp(2, "B")}${cxn(3, 1, 2)}</xdr:wsDr>`;
    const flow = flowText(nodesOf(part), MAX_PASSAGE_BYTES);
    expect(flow.text.endsWith(`| ${Array(lines).fill("x").join(" ")} | B |`)).toBe(true);
  });
});
