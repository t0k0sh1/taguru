/**
 * TesseractOcrAdapter (taguru ADR 0062 §2.10) without tesseract.js: the
 * adapter's call rejects with an install hint, and the connector reports it
 * in its `ocr_required` message instead of failing the read.
 */

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { expect, it, vi } from "vitest";

import { ImageConnector } from "../../src/ingest-connectors/image.js";
import { OcrRequest } from "../../src/ingest-connectors/ocr.js";
import { TesseractOcrAdapter } from "../../src/ingest-connectors/tesseract.js";

vi.mock("tesseract.js", () => {
  throw new Error("Cannot find package 'tesseract.js'");
});

const PNG = readFileSync(
  join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..", "..", "tests", "fixtures", "ocr", "invoice.png"),
);

it("rejects with an install hint, and the connector names it", async () => {
  const adapter = new TesseractOcrAdapter();
  await expect(
    adapter.recognize(new OcrRequest({ source: "doc", content: PNG, contentType: "image/png" })),
  ).rejects.toThrow("TesseractOcrAdapter requires tesseract.js — install with npm install tesseract.js");
  const dir = mkdtempSync(join(tmpdir(), "taguru-tesseract-"));
  try {
    const file = join(dir, "invoice.png");
    writeFileSync(file, PNG);
    const document = await new ImageConnector({ ocrAdapter: adapter }).read(file);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["ocr_required"]);
    expect(document.diagnostics[0]!.message).toContain("npm install tesseract.js");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
