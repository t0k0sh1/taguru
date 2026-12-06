/**
 * TesseractOcrAdapter (taguru ADR 0062, issue #1116) on the real
 * tesseract.js engine and the committed images. tesseract.js and its
 * language data are dev dependencies, so these always run. They check
 * words, never a whole recognition result: the Python twin's engine is a
 * different build and reads the same images slightly differently (§2.11).
 */

import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

import { ImageConnector } from "../../src/ingest-connectors/image.js";
import { PdfConnector } from "../../src/ingest-connectors/pdf.js";
import { TesseractOcrAdapter } from "../../src/ingest-connectors/tesseract.js";

const REPO = join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..", "..");
const FIXTURES = join(REPO, "tests", "fixtures", "ocr");

describe("the real engine", () => {
  it.each(["invoice.png", "invoice.jpg"])("reads the Japanese in %s", async (name) => {
    const document = await new ImageConnector({ ocrAdapter: new TesseractOcrAdapter() }).read(join(FIXTURES, name));
    expect(document.diagnostics).toEqual([]);
    expect(document.text).toContain("請求書");
    expect(document.text).toContain("期限");
    expect(new Set(document.locators.map((entry) => JSON.stringify(entry.locator)))).toEqual(
      new Set([JSON.stringify({ kind: "ocr_image", value: "1" })]),
    );
  });

  it("reads a scanned PDF page by page", async () => {
    const document = await new PdfConnector({ ocrAdapter: new TesseractOcrAdapter() }).read(
      join(FIXTURES, "scanned.pdf"),
    );
    expect(document.diagnostics).toEqual([]);
    const paragraphs = document.text.split("\n\n");
    const byPage = new Map<string, string[]>();
    for (const entry of document.locators) {
      expect(entry.locator.kind).toBe("ocr_page");
      byPage.set(entry.locator.value, [...(byPage.get(entry.locator.value) ?? []), paragraphs[entry.paragraph]!]);
    }
    expect([...byPage.keys()].sort()).toEqual(["1", "2"]);
    expect(byPage.get("1")!.join("\n")).toContain("請求書");
    expect(byPage.get("2")!.join("\n")).toContain("Payment");
    // Japanese data alone reads this line as "12.,345"; the English data
    // reads it right, so it was loaded alongside (jpn's own config names
    // jpn_vert, which has to be loaded too for eng to be).
    expect(byPage.get("2")!.join("\n")).toContain("12,345 JPY");
  });

  it("reads a black-and-white scan, which pdfjs-dist decodes through its WebAssembly", async () => {
    const document = await new PdfConnector({ ocrAdapter: new TesseractOcrAdapter() }).read(
      join(FIXTURES, "scanned-bilevel.pdf"),
    );
    expect(document.diagnostics).toEqual([]);
    expect(document.text).toContain("請求書");
  });

  it("turns the engine running out of time into a diagnostic per page", async () => {
    const adapter = new TesseractOcrAdapter({ pageTimeout: 0.001 });
    const document = await new PdfConnector({ ocrAdapter: adapter }).read(join(FIXTURES, "scanned.pdf"));
    expect(document.diagnostics.map((d) => d.code)).toEqual(["ocr_required"]);
    expect(document.diagnostics[0]!.message).toContain("OCR gave up on page 1 after 0.001 seconds");
    expect(document.diagnostics[0]!.message).toContain("OCR gave up on page 2 after 0.001 seconds");
  });
});
