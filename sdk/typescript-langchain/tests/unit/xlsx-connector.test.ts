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
    expect(PARSER_VERSION).toBe("1.0.0");
  });
});
