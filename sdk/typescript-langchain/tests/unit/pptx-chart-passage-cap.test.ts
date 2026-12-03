/** ADR 0059 §2.6: charts never push a deck that used to read into
 * `content_too_large`; the largest are left out and named instead. A file
 * of its own, because the passage cap is swapped for a small one here. */

import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { afterEach, beforeEach, expect, test, vi } from "vitest";

const cap = vi.hoisted(() => ({ value: 8 * 1024 * 1024 }));

vi.mock("../../src/extract.js", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../src/extract.js")>();
  return {
    ...original,
    get MAX_PASSAGE_BYTES() {
      return cap.value;
    },
  };
});

import { splitParagraphs } from "../../src/extract.js";
import { PptxConnector } from "../../src/ingest-connectors/pptx.js";
import {
  addBody,
  addCategoryChart,
  addChart,
  addTitleSlide,
  blankPresentation,
  saveBytes,
} from "../pptx.js";

let dir: string;

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "pptx-chart-cap-"));
  cap.value = 8 * 1024 * 1024;
});

afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

async function write(name: string, data: Uint8Array): Promise<string> {
  const path = join(dir, name);
  await writeFile(path, data);
  return path;
}

test("charts over the passage cap are left out, largest first", async () => {
  const presentation = blankPresentation();
  const first = addTitleSlide(presentation, "One");
  addCategoryChart(first, ["a"], [["s", ["1"]]]);
  const second = addTitleSlide(presentation, "Two");
  addCategoryChart(second, ["a", "b", "c", "d"], [["big", ["1", "2", "3", "4"]]]);
  addBody(second, ["Body."]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const full = await new PptxConnector().read(path);
  expect(full.text).toContain("| | big |\n| a | 1 |\n| b | 2 |\n| c | 3 |\n| d | 4 |");
  cap.value = new TextEncoder().encode(full.text).length - 1;

  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("One\n\n| | s |\n| a | 1 |\n\nTwo\n\nBody.");
  expect(document.locators.map((e) => [e.paragraph, e.locator.value])).toEqual([
    [0, "1"],
    [1, "1"],
    [2, "2"],
    [3, "2"],
  ]);
  expect(document.sections.map((e) => [e.paragraph, e.section])).toEqual([
    [0, "One"],
    [2, "Two"],
  ]);
  expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
    [
      "partial_extraction",
      `chart 1 on slide 2 left out: the deck's text is over the ${cap.value}-byte passage cap`,
    ],
  ]);
  const paragraphs = splitParagraphs(document.text);
  expect(document.sections.map((e) => paragraphs[e.paragraph])).toEqual(["One", "Two"]);
});

test("a deck of only charts over the cap is content_too_large", async () => {
  const presentation = blankPresentation();
  addChart(addTitleSlide(presentation, null));
  const path = await write("deck.pptx", saveBytes(presentation));
  cap.value = 4;

  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
});

test("a deck over the cap without its charts reports its full size", async () => {
  // When leaving every chart out still leaves the deck over the cap, the
  // message gives the deck's text size before any chart was left out.
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, "Deck");
  addCategoryChart(slide, ["a"], [["s", ["1"]]]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const full = await new PptxConnector().read(path);
  cap.value = 2;

  const document = await new PptxConnector().read(path);

  const size = new TextEncoder().encode(full.text).length;
  expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
    ["content_too_large", `${size} bytes of extracted text exceeds the 2-byte passage cap`],
  ]);
});
