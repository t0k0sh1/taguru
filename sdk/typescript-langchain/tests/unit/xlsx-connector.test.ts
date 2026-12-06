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

  it("reports the caps as content_too_large", async () => {
    const path = join(dir, "book.xlsx");
    writeFileSync(path, packageOf(CASES[0]!.parts));
    const smallFile = await new XlsxConnector({ maxFileBytes: 10 }).read(path);
    expect(smallFile.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
    const smallInflate = await new XlsxConnector({ maxDecompressedBytes: 100 }).read(path);
    expect(smallInflate.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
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
