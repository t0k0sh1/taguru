/**
 * The text-layer page threshold (ADR 0062 §2.5.2, issue #1182) counts the
 * characters Python's `str.isspace` and JavaScript's `\s` disagree on as
 * the Python twin does. A real PDF yields them through a ToUnicode map;
 * the test builder's base font has no glyph for them, so pdfjs-dist would
 * drop them. Own file: the `vi.mock` below patches pdfjs-dist module-wide.
 */

import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterEach, beforeEach, expect, it, vi } from "vitest";

import { PdfConnector } from "../../src/ingest-connectors/pdf.js";
import { textPdf } from "../pdfs.js";

const MARK = "#";
const substitute = vi.hoisted(() => ({ char: "" }));

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", async (importOriginal) => {
  const actual = await importOriginal<typeof import("pdfjs-dist/legacy/build/pdf.mjs")>();
  return {
    ...actual,
    getDocument: (params: Parameters<typeof actual.getDocument>[0]) => {
      const task = actual.getDocument(params);
      const promise = task.promise.then((doc) => {
        const originalGetPage = doc.getPage.bind(doc);
        (doc as { getPage: typeof doc.getPage }).getPage = async (pageNumber: number) => {
          const page = await originalGetPage(pageNumber);
          const getTextContent = page.getTextContent.bind(page);
          (page as { getTextContent: unknown }).getTextContent = async () => {
            const content = await getTextContent();
            for (const item of content.items) {
              if ("str" in item) item.str = item.str.replaceAll(MARK, substitute.char);
            }
            return content;
          };
          return page;
        };
        return doc;
      });
      return { promise, destroy: () => task.destroy() };
    },
  };
});

let dir: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "pdf-page-threshold-"));
});

afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
});

it.each(["\u001c", "\u001d", "\u001e", "\u001f", "\ufeff"])(
  "counts %j, which Python and JavaScript disagree on",
  async (char) => {
    substitute.char = char;
    const path = join(dir, "doc.pdf");
    writeFileSync(path, textPdf(["a".repeat(15) + MARK]));
    const document = await new PdfConnector().read(path);
    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("a".repeat(15) + char);
  },
);

it("skips what the paragraph split calls blank", async () => {
  substitute.char = "\u0085";
  const path = join(dir, "doc.pdf");
  writeFileSync(path, textPdf(["Page one has plenty of readable text.", MARK.repeat(16)]));
  const document = await new PdfConnector().read(path);
  expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
    ["ocr_required", "no extractable text layer on page(s) 2"],
  ]);
});
