/**
 * XlsxConnector (taguru ADR 0061, issue #1115) against the shared fixture the
 * Python twin reads too, plus the file-level failures a fixture of parts
 * cannot express.
 */

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { strToU8, zipSync } from "fflate";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { MAX_PASSAGE_BYTES } from "../../src/extract.js";
import { PARSER_VERSION, XlsxConnector } from "../../src/ingest-connectors/xlsx.js";

interface Case {
  name: string;
  file_name: string;
  parts: Record<string, string>;
  expected: {
    text: string | null;
    locators: [number, string, string][];
    sections: [number, string][];
    title: string | null;
    content_type: string;
    diagnostics: [string, string | null][];
  };
}

const CASES = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/xlsx/cases.json"),
    "utf-8",
  ),
) as Case[];

function columnName(number: number): string {
  let letters = "";
  for (let rest = number; rest > 0; rest = Math.floor((rest - 1) / 26)) {
    letters = String.fromCharCode(65 + ((rest - 1) % 26)) + letters;
  }
  return letters;
}

function packageOf(parts: Record<string, string>): Uint8Array {
  return zipSync(
    Object.fromEntries(Object.entries(parts).map(([name, xml]) => [name, strToU8(xml)])),
  );
}

describe("XlsxConnector", () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "taguru-xlsx-"));
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it("the fixture keeps its cases", () => {
    expect(CASES.length).toBeGreaterThanOrEqual(20);
  });

  it.each(CASES.map((testCase) => [testCase.name, testCase] as const))(
    "%s reads as written",
    async (_name, testCase) => {
      const path = join(dir, testCase.file_name);
      writeFileSync(path, packageOf(testCase.parts));
      const document = await new XlsxConnector().read(path);
      const expected = testCase.expected;

      expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual(
        expected.diagnostics.map(([code, message], index) => [
          code,
          message ?? document.diagnostics[index]?.message,
        ]),
      );
      expect(document.text).toBe(expected.text ?? "");
      expect(
        document.locators.map((entry) => [entry.paragraph, entry.locator.kind, entry.locator.value]),
      ).toEqual(expected.locators);
      expect(document.sections.map((entry) => [entry.paragraph, entry.section])).toEqual(
        expected.sections,
      );
      expect(document.metadata.title).toBe(expected.title);
      expect(document.metadata.contentType).toBe(expected.content_type);
    },
  );

  it("reports an encrypted workbook as encrypted", async () => {
    const path = join(dir, "locked.xlsx");
    writeFileSync(
      path,
      new Uint8Array([0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1, ...Array.from({ length: 64 }, () => 0)]),
    );
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["encrypted"]);
  });

  it("reports a file that is not a zip as corrupt", async () => {
    const path = join(dir, "plain.xlsx");
    writeFileSync(path, "not a workbook");
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  it("reports a damaged member as corrupt, not an exception", async () => {
    const raw = packageOf(CASES[0]!.parts);
    const nameLength = raw[26]! | (raw[27]! << 8);
    const extraLength = raw[28]! | (raw[29]! << 8);
    const data = 30 + nameLength + extraLength;
    raw[data + 2] = raw[data + 2]! ^ 0xff;
    raw[data + 3] = raw[data + 3]! ^ 0xff;
    const path = join(dir, "damaged.xlsx");
    writeFileSync(path, raw);
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  it("reports the caps as content_too_large", async () => {
    const path = join(dir, "book.xlsx");
    writeFileSync(path, packageOf(CASES[0]!.parts));
    const smallFile = await new XlsxConnector({ maxFileBytes: 10 }).read(path);
    expect(smallFile.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
    const smallInflate = await new XlsxConnector({ maxDecompressedBytes: 100 }).read(path);
    expect(smallInflate.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
  });

  it("reports a sparse sheet wider than the passage cap as content_too_large", async () => {
    // Values only in A and XFD: each row writes 16,384 cells, ~32 KiB, so
    // 300 rows pass the 8 MiB cap from a sheet part of a few kilobytes.
    let rows = "";
    for (let row = 1; row <= 300; row += 1) {
      rows += `<row r="${row}"><c r="A${row}"><v>1</v></c><c r="XFD${row}"><v>2</v></c></row>`;
    }
    const parts = {
      ...CASES[0]!.parts,
      "xl/worksheets/sheet1.xml":
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">' +
        `<sheetData>${rows}</sheetData></worksheet>`,
    };
    const path = join(dir, "wide.xlsx");
    writeFileSync(path, packageOf(parts));
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
    expect(document.diagnostics[0]!.message).toContain("passage cap");
    expect(document.text).toBe("");
  });

  it("stops one row of a repeated shared string at the cap", async () => {
    // 16,384 cells referencing one 600-character shared string: ~10 MB of
    // row from a few hundred kilobytes of XML, refused before it is written.
    let cells = "";
    for (let column = 1; column <= 16384; column += 1) {
      cells += `<c r="${columnName(column)}1" t="s"><v>0</v></c>`;
    }
    const parts = {
      ...CASES[0]!.parts,
      "xl/worksheets/sheet1.xml":
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">' +
        `<sheetData><row r="1">${cells}</row></sheetData></worksheet>`,
      "xl/sharedStrings.xml":
        '<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">' +
        `<si><t>${"x".repeat(600)}</t></si></sst>`,
      "xl/_rels/workbook.xml.rels":
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">' +
        '<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/' +
        'relationships/worksheet" Target="worksheets/sheet1.xml"/>' +
        '<Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/' +
        'relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>',
    };
    const path = join(dir, "repeated.xlsx");
    writeFileSync(path, packageOf(parts));
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
  });

  it.each([
    [0, true],
    [1, false],
  ])("counts the passage cap exactly (%i byte(s) over reads: %s)", async (over, reads) => {
    // "| x | | z |\n| S | | |\n\n| y |": an empty cell, a row break and a
    // block break around one long, partly multibyte cell, 27 bytes besides S.
    const longCell = "あ" + "a".repeat(MAX_PASSAGE_BYTES - 27 + over - 3);
    const parts = {
      ...CASES[0]!.parts,
      "xl/worksheets/sheet1.xml":
        '<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>' +
        '<row r="1"><c r="A1" t="inlineStr"><is><t>x</t></is></c>' +
        '<c r="C1" t="inlineStr"><is><t>z</t></is></c></row>' +
        `<row r="2"><c r="A2" t="inlineStr"><is><t>${longCell}</t></is></c></row>` +
        '<row r="4"><c r="A4" t="inlineStr"><is><t>y</t></is></c></row>' +
        "</sheetData></worksheet>",
    };
    const path = join(dir, "edge.xlsx");
    writeFileSync(path, packageOf(parts));
    const document = await new XlsxConnector().read(path);
    if (reads) {
      expect(document.diagnostics).toEqual([]);
      expect(new TextEncoder().encode(document.text).length).toBe(MAX_PASSAGE_BYTES);
    } else {
      expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
    }
  });

  const CHARTS = "charts_on_a_worksheet_and_a_chartsheet_are_read";
  const ONLY_A_CHART = "a_sheet_of_only_a_chart_starts_its_section_at_the_chart";

  function partsOf(name: string): Record<string, string> {
    return { ...CASES.find((testCase) => testCase.name === name)!.parts };
  }

  async function readParts(parts: Record<string, string>, options = {}) {
    const path = join(dir, "book.xlsx");
    writeFileSync(path, packageOf(parts));
    return new XlsxConnector(options).read(path);
  }

  it("with charts off, only names the sheets holding them", async () => {
    const document = await readParts(partsOf(CHARTS), { extractCharts: false });
    expect(document.text).toBe("| a |");
    expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
      ["partial_extraction", "not read: S: chart(s); C: chartsheet"],
    ]);
  });

  it("cuts a chart at the row cap and names the cut", async () => {
    const document = await readParts(partsOf(CHARTS), { maxChartRows: 1 });
    expect(document.text).toBe("| a |\n\n売上\n| | 2024 |\n| 東 | 10 |\n\n| | |\n| 1月 | 5 |");
    expect(document.diagnostics.map((d) => d.message)).toEqual([
      "not read: S: chart 1 truncated to 1 of 2 rows",
    ]);
  });

  it.each([-1, 1.5])("refuses maxChartRows %s", (value) => {
    expect(() => new XlsxConnector({ maxChartRows: value })).toThrow(RangeError);
  });

  it("puts the chart options into the options digest", async () => {
    const digests = new Set([
      await new XlsxConnector().parseOptionsDigest(),
      await new XlsxConnector({ extractCharts: false }).parseOptionsDigest(),
      await new XlsxConnector({ maxChartRows: 5 }).parseOptionsDigest(),
      await new XlsxConnector({ extractFlows: false }).parseOptionsDigest(),
    ]);
    expect(digests.size).toBe(4);
  });

  it("leaves a chart over the passage cap out and names it", async () => {
    const parts = partsOf(CHARTS);
    parts["xl/charts/chart1.xml"] = parts["xl/charts/chart1.xml"]!.replace(
      "20.5",
      "9".repeat(MAX_PASSAGE_BYTES),
    );
    const document = await readParts(parts);
    expect(document.text).toBe("| a |\n\n| | |\n| 1月 | 5 |");
    expect(document.locators.map((e) => [e.paragraph, e.locator.value])).toEqual([
      [0, "S!A1"],
      [1, "'C'"],
    ]);
    expect(document.sections.map((e) => [e.paragraph, e.section])).toEqual([
      [0, "S"],
      [1, "C"],
    ]);
    expect(document.diagnostics.map((d) => d.message)).toEqual([
      "not read: S: chart 1 left out: the workbook's text is over the " +
        `${MAX_PASSAGE_BYTES}-byte passage cap`,
    ]);
  });

  it("moves a section to its sheet's next paragraph when its chart is left out", async () => {
    // The chartsheet C holds two charts; the first, which starts C's
    // section, is over the cap. The section moves to C's second chart, not
    // away with the first.
    const parts = partsOf(CHARTS);
    parts["xl/drawings/drawing2.xml"] = parts["xl/drawings/drawing2.xml"]!.replace(
      "</xdr:wsDr>",
      '<xdr:absoluteAnchor><xdr:pos x="0" y="0"/><xdr:ext cx="1" cy="1"/>' +
        '<xdr:graphicFrame macro=""><a:graphic>' +
        '<a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart">' +
        '<c:chart r:id="rId2"/></a:graphicData></a:graphic></xdr:graphicFrame>' +
        "<xdr:clientData/></xdr:absoluteAnchor></xdr:wsDr>",
    );
    parts["xl/drawings/_rels/drawing2.xml.rels"] = parts[
      "xl/drawings/_rels/drawing2.xml.rels"
    ]!.replace(
      "</Relationships>",
      '<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/' +
        'relationships/chart" Target="../charts/chart3.xml"/></Relationships>',
    );
    parts["xl/charts/chart3.xml"] = parts["xl/charts/chart1.xml"]!;
    parts["xl/charts/chart2.xml"] = parts["xl/charts/chart2.xml"]!.replace(
      "<c:v>5</c:v>",
      `<c:v>${"9".repeat(MAX_PASSAGE_BYTES)}</c:v>`,
    );
    const document = await readParts(parts);
    expect(document.locators.map((e) => [e.paragraph, e.locator.value])).toEqual([
      [0, "S!A1"],
      [1, "S!C1:I16"],
      [2, "'C'"],
    ]);
    expect(document.sections.map((e) => [e.paragraph, e.section])).toEqual([
      [0, "S"],
      [2, "C"],
    ]);
    expect(document.diagnostics.map((d) => d.message)).toEqual([
      "not read: C: chart 1 left out: the workbook's text is over the " +
        `${MAX_PASSAGE_BYTES}-byte passage cap`,
    ]);
  });

  it("reports a workbook of one chart over the cap as content_too_large", async () => {
    const parts = partsOf(ONLY_A_CHART);
    parts["xl/charts/chart1.xml"] = parts["xl/charts/chart1.xml"]!.replace(
      "<c:v>1</c:v>",
      `<c:v>${"9".repeat(MAX_PASSAGE_BYTES)}</c:v>`,
    );
    const document = await readParts(parts);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
  });

  const SHAPES = "shapes_are_read_with_charts_in_drawing_order";
  const ONLY_SHAPES = "a_sheet_of_only_shapes_starts_its_section_at_its_first_shape";

  it("reads shapes with charts off", async () => {
    const document = await readParts(partsOf(SHAPES), { extractCharts: false });
    expect(document.text).toBe(
      "| a |\n\n届書\nの受領\n受付 | 1\nA B & 月\n\n内容 確認\n\n審査\n\n選択\n\n見える\n\n代替のみ" +
        "\n\n| Step | Next step |\n| --- | --- |\n| 届書の受領受付 \\| 1 A B & 月 | 内容 確認 |",
    );
    expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
      ["partial_extraction", "not read: S: 2 hidden shape(s); S: chart(s); C: chartsheet"],
    ]);
  });

  it("names a drawing that does not parse with charts off", async () => {
    const parts = partsOf(SHAPES);
    parts["xl/drawings/drawing1.xml"] = "<xdr:wsDr";
    const document = await readParts(parts, { extractCharts: false });
    expect(document.text).toBe("| a |");
    expect(document.diagnostics.map((d) => d.message)).toEqual([
      "not read: S: drawing 1 could not be read; S: chart(s); C: chartsheet",
    ]);
  });

  it.each([
    [false, 0, true],
    [true, 0, true],
    [true, 1, false],
  ])(
    "counts shape text toward the passage cap exactly (cell: %s, %i byte(s) over reads: %s)",
    async (cell, over, reads) => {
      // With a cell, "| x |" and a blank line come before the shape: 7 bytes.
      const parts = partsOf(ONLY_SHAPES);
      if (cell) {
        parts["xl/worksheets/sheet1.xml"] = parts["xl/worksheets/sheet1.xml"]!.replace(
          "<sheetData/>",
          '<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>x</t></is></c></row></sheetData>',
        );
      }
      const shape = "あ" + "a".repeat(MAX_PASSAGE_BYTES - (cell ? 7 : 0) + over - 3);
      parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"]!.replace("開始", shape);
      const document = await readParts(parts);
      if (reads) {
        expect(new TextEncoder().encode(document.text).length).toBe(MAX_PASSAGE_BYTES);
        // The chartsheet's chart is what no longer fits, and is left out.
        expect(document.diagnostics.map((d) => d.message)).toEqual([
          "not read: C: chart 1 left out: the workbook's text is over the " +
            `${MAX_PASSAGE_BYTES}-byte passage cap`,
        ]);
      } else {
        expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
      }
    },
  );

  const FLOW = "connectors_become_a_flow_paragraph_after_the_drawing";

  it("with flows off, writes no flow paragraph and counts no lines", async () => {
    const document = await readParts(partsOf(FLOW), { extractFlows: false });
    expect(document.text).toBe("| a |\n\n受付\n\n審査\n\n| | |\n| 1月 | 5 |");
    expect(document.diagnostics).toEqual([]);
  });

  it("leaves a flow over the passage cap out and names it", async () => {
    // A step name of ~55% of the cap: the shape fits, the flow repeating
    // it does not, and is left out rather than refusing the file.
    const parts = partsOf(FLOW);
    const longName = "x".repeat(Math.floor((MAX_PASSAGE_BYTES * 11) / 20));
    parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"]!.replace("受付", longName);
    const document = await readParts(parts);
    expect(document.text).not.toContain("| Step | Next step |");
    expect(document.locators.map((e) => e.locator.value)).toEqual([
      "S!A1",
      "S!B3:C4",
      "S!B6:C7",
      "'C'",
    ]);
    expect(document.diagnostics.map((d) => d.message)).toEqual([
      "not read: S: 1 of 2 line(s) not read as flow steps; S: flow 1 left out: the " +
        `workbook's text is over the ${MAX_PASSAGE_BYTES}-byte passage cap`,
    ]);
  });

  it("reads anchor digits with leading zeros as the same cells", async () => {
    const parts = partsOf(ONLY_A_CHART);
    parts["xl/drawings/drawing1.xml"] = parts["xl/drawings/drawing1.xml"]!.replace(
      "<xdr:col>5</xdr:col>",
      "<xdr:col>00000000005</xdr:col>",
    );
    const document = await readParts(parts);
    expect(document.locators.map((e) => e.locator.value)).toEqual(["Only!B2:F11"]);
  });

  it("supports only .xlsx and .xlsm", async () => {
    const connector = new XlsxConnector();
    expect(connector.supports("a.XLSX") && connector.supports("a.xlsm")).toBe(true);
    expect(connector.supports("a.xls") || connector.supports("a.csv")).toBe(false);
    const document = await connector.read(join(dir, "old.xls"));
    expect(document.diagnostics.map((d) => d.code)).toEqual(["unsupported_format"]);
    expect(document.metadata.contentType).toBeNull();
  });

  it("stamps its parser identity into the fingerprint", async () => {
    const path = join(dir, "book.xlsx");
    writeFileSync(path, packageOf(CASES[0]!.parts));
    const document = await new XlsxConnector().read(path);
    expect(document.fingerprintInputs.parser).toBe("taguru-xlsx-connector");
    expect(document.fingerprintInputs.parserVersion).toBe(PARSER_VERSION);
    // 1.1.0 decodes numeric character references (issue #1152).
    expect(PARSER_VERSION).toBe("1.4.0");
  });
});
