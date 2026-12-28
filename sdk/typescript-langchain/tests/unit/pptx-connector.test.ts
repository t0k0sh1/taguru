/** PptxConnector — the .pptx connector (ADR 0007 §5/§7/§8/§10, issue
 * #352; TypeScript parity: issue #415). */

import { readFileSync } from "node:fs";
import { mkdtemp, open, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { strToU8, unzipSync, zipSync } from "fflate";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { MAX_PASSAGE_BYTES, splitParagraphs } from "../../src/extract.js";
import { PptxConnector } from "../../src/ingest-connectors/pptx.js";
import {
  LocatorEntry,
  MAX_SECTION_BYTES,
} from "../../src/ingest-connectors/document.js";
import {
  addBody,
  alternateContent,
  addCategoryChart,
  addChart,
  addGroup,
  addNotes,
  addTable,
  addTitleAndContentSlide,
  addTitleSlide,
  blankPresentation,
  corruptPptx,
  encryptedPptx,
  groupOf,
  pptxBytes,
  replacePart,
  saveBytes,
  setCoreTitle,
  smartartFrame,
  textShape,
  withAlternateContentChart,
  withRelocatedPresentation,
  withOleObject,
  withRewrittenPrefixes,
  withShapes,
  withSmartart,
  withWrappedInAlternateContent,
} from "../pptx.js";
import { rewritten, withShadowedCoreProperties } from "../xml-gate.js";

let dir: string;

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "pptx-connector-"));
});

afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

async function write(name: string, data: Uint8Array): Promise<string> {
  const path = join(dir, name);
  await writeFile(path, data);
  return path;
}

test("title and body paragraphs carry the same slide locator", async () => {
  const raw = pptxBytes({
    title: "Slide Title",
    bodies: ["Body one.", "Body two."],
  });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Slide Title\n\nBody one.\n\nBody two.");
  expect(
    document.sections.map((entry) => [entry.paragraph, entry.section]),
  ).toEqual([[0, "Slide Title"]]);
  // Unlike DocxConnector (whose one-locator-per-paragraph budget goes to
  // tables), every body paragraph on a slide — title included — carries
  // the SAME `slide` locator (ADR 0007 §7.2's budget spent on
  // distinguishing body from speaker notes instead).
  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "slide", value: "1" },
    { kind: "slide", value: "1" },
    { kind: "slide", value: "1" },
  ]);
});

test("table becomes one paragraph with a slide locator", async () => {
  const raw = pptxBytes({
    bodies: ["Intro"],
    table: [
      ["A1", "B1"],
      ["A2", "B2"],
    ],
  });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Intro\n\n| A1 | B1 |\n| A2 | B2 |");
  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "slide", value: "1" },
    { kind: "slide", value: "1" },
  ]);
});

test("speaker notes get their own locator after the slide body", async () => {
  const raw = pptxBytes({
    bodies: ["Body."],
    notes: ["Notes one.", "Notes two."],
  });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Body.\n\nNotes one.\n\nNotes two.");
  expect(
    document.locators.map((entry) => [entry.paragraph, entry.locator]),
  ).toEqual([
    [0, { kind: "slide", value: "1" }],
    [1, { kind: "speaker_notes", value: "1" }],
    [2, { kind: "speaker_notes", value: "1" }],
  ]);
});

test("multiple slides are numbered in document order", async () => {
  const presentation = blankPresentation();
  const slide1 = addTitleSlide(presentation, null);
  addBody(slide1, ["Slide one body."]);
  const slide2 = addTitleSlide(presentation, null);
  addBody(slide2, ["Slide two body."]);
  addNotes(slide2, ["Slide two notes."]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "slide", value: "1" },
    { kind: "slide", value: "2" },
    { kind: "speaker_notes", value: "2" },
  ]);
});

test("group shape is walked recursively", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addGroup(slide, ["Grouped one.", "Grouped two."]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Grouped one.\n\nGrouped two.");
  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "slide", value: "1" },
    { kind: "slide", value: "1" },
  ]);
});

test("empty title placeholder creates no section", async () => {
  const raw = pptxBytes({ title: "", bodies: ["Body."] });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.sections).toEqual([]);
  expect(document.text).toBe("Body.");
});

test("oversized title keeps the paragraph but creates no section", async () => {
  const hugeTitle = "x".repeat(MAX_SECTION_BYTES + 1);
  const raw = pptxBytes({ title: hugeTitle, bodies: ["Body."] });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.sections).toEqual([]);
  expect(document.text).toBe(`${hugeTitle}\n\nBody.`);
});

test("built text resplits into exactly the paragraphs the locators and sections index", async () => {
  // The invariant this connector's correctness rests on, mirroring
  // docx-connector.test.ts's own: re-running the server's own paragraph
  // splitter over `text` must yield exactly as many paragraphs as there
  // are, with locator/section indices still pointing at the right one.
  const presentation = blankPresentation();
  const slide1 = addTitleSlide(presentation, "First Slide");
  addBody(slide1, ["Body one.\nsecond line.", "Body two."]);
  addTable(slide1, [
    ["A1", "B1"],
    ["A2", "B2"],
  ]);
  addNotes(slide1, ["Notes."]);
  // A chart paragraph spans several lines and must stay one paragraph.
  addCategoryChart(slide1, ["a", "b"], [["s", ["1", "2"]]], { title: "Chart" });
  const slide2 = addTitleSlide(presentation, "Second Slide");
  addBody(slide2, ["More body."]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.text).toContain("Chart\n| | s |\n| a | 1 |\n| b | 2 |");
  const resplit = splitParagraphs(document.text);
  expect(resplit.join("\n\n")).toBe(document.text);
  for (const entry of document.locators) {
    expect(entry.paragraph).toBeGreaterThanOrEqual(0);
    expect(entry.paragraph).toBeLessThan(resplit.length);
  }
  for (const entry of document.sections) {
    expect(entry.paragraph).toBeGreaterThanOrEqual(0);
    expect(entry.paragraph).toBeLessThan(resplit.length);
  }
});

test("real content placeholder round trips", async () => {
  // Proves this connector reads an ordinary "Title and Content"
  // placeholder shape (real `p:ph idx="1"`), not only the plain textboxes
  // every other fixture in this module uses.
  const presentation = blankPresentation();
  addTitleAndContentSlide(presentation, {
    title: "Real Title",
    body: "Real body text.",
  });
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Real Title\n\nReal body text.");
  expect(
    document.sections.map((entry) => [entry.paragraph, entry.section]),
  ).toEqual([[0, "Real Title"]]);
});

test.each([
  [(raw: Uint8Array) => withSmartart(raw), "SmartArt diagram"],
  [(raw: Uint8Array) => withOleObject(raw), "embedded object"],
])(
  "unreachable shape content is named partial_extraction (%#: %s)",
  async (build, expectedKind) => {
    let raw = pptxBytes({ bodies: ["Body."] });
    raw = build(raw);
    const path = await write("deck.pptx", raw);
    const document = await new PptxConnector().read(path);

    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
      "partial_extraction",
    ]);
    expect(document.diagnostics[0]!.message).toContain(expectedKind);
  },
);

test("a chart becomes one table paragraph with the slide locator", async () => {
  // ADR 0059: read from the chart part — title, axis title, then "| | |"
  // rows — carrying the slide's locator like every other body paragraph.
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, "業績");
  addCategoryChart(
    slide,
    ["2024", "2025"],
    [
      ["売上", ["1", "2"]],
      ["利益", ["3", "4.5"]],
    ],
    { title: "年度別売上", valueAxisTitle: "百万円" },
  );
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe(
    "業績\n\n年度別売上\n百万円\n| | 売上 | 利益 |\n| 2024 | 1 | 3 |\n| 2025 | 2 | 4.5 |",
  );
  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "slide", value: "1" },
    { kind: "slide", value: "1" },
  ]);
});

test("a chart inside a group is read", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addCategoryChart(slide, ["a"], [["s", ["1"]]], { inGroup: true });
  const path = await write("deck.pptx", saveBytes(presentation));

  expect((await new PptxConnector().read(path)).text).toBe("| | s |\n| a | 1 |");
});

test("a chart-only deck is no longer ocr_required", async () => {
  const presentation = blankPresentation();
  addChart(addTitleSlide(presentation, null));
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  // A paragraph's leading space is stripped like any other paragraph's.
  expect(document.text).toBe("| | Series 1 |\n| a | 1 |\n| b | 2 |");
  expect(document.diagnostics).toEqual([]);
});

test.each([
  ["a processing instruction", "4<?keep x?>2"],
  ["a CDATA section", "4<![CDATA[2]]>"],
])("a chart value split by %s reads whole, as ElementTree reads it (#1152)", async (_label, value) => {
  const presentation = blankPresentation();
  addChart(addTitleSlide(presentation, null));
  const raw = saveBytes(presentation);
  const name = Object.keys(unzipSync(raw)).find((part) => part.startsWith("ppt/charts/"))!;
  const xml = new TextDecoder().decode(unzipSync(raw)[name]);
  expect(xml).toContain("<c:v>1</c:v>");
  const path = await write("deck.pptx", replacePart(raw, name, xml.replace("<c:v>1</c:v>", `<c:v>${value}</c:v>`)));
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("| | Series 1 |\n| a | 42 |\n| b | 2 |");
  expect(document.diagnostics).toEqual([]);
});

test("extractCharts: false names the chart as before", async () => {
  const raw = pptxBytes({ bodies: ["Body."], chart: true });
  const path = await write("deck.pptx", raw);

  const defaultDocument = await new PptxConnector().read(path);
  const document = await new PptxConnector({ extractCharts: false }).read(path);

  expect(document.text).toBe("Body.");
  expect(
    document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
  ).toEqual([
    [
      "partial_extraction",
      "chart content is present but not extracted by this connector",
    ],
  ]);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

test("chart rows past the cap are dropped and named", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addCategoryChart(slide, ["a", "b", "c"], [["s", ["1", "2", "3"]]]);
  addCategoryChart(slide, ["x"], [["t", ["9"]]]);
  const path = await write("deck.pptx", saveBytes(presentation));

  const defaultDocument = await new PptxConnector().read(path);
  const document = await new PptxConnector({ maxChartRows: 2 }).read(path);

  expect(document.text).toBe("| | s |\n| a | 1 |\n| b | 2 |\n\n| | t |\n| x | 9 |");
  expect(
    document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
  ).toEqual([["partial_extraction", "chart 1 on slide 1 truncated to 2 of 3 rows"]]);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

describe.each([
  ["the part is gone: the relationship dangles", null],
  ["well-formed, but not a chart part", '<?xml version="1.0"?><x/>'],
])("an unreadable chart is named and the rest is kept (%s)", (_label, replacement) => {
  test("the other chart and the body survive", async () => {
    const presentation = blankPresentation();
    const slide = addTitleSlide(presentation, null);
    addBody(slide, ["Body."]);
    addChart(slide);
    addChart(slide);
    const raw = replacePart(
      saveBytes(presentation),
      "ppt/charts/chart2.xml",
      replacement,
    );
    const path = await write("deck.pptx", withSmartart(raw));
    const document = await new PptxConnector().read(path);

    expect(document.text).toBe("Body.\n\n| | Series 1 |\n| a | 1 |\n| b | 2 |");
    expect(
      document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
    ).toEqual([
      [
        "partial_extraction",
        "SmartArt diagram content is present but not extracted by this connector; " +
          "chart 2 on slide 1 could not be read",
      ],
    ]);
  });
});

test("a chart whose relationship is not a chart relationship could not be read", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addBody(slide, ["Body."]);
  addChart(slide);
  const raw = saveBytes(presentation);
  const relsName = "ppt/slides/_rels/slide1.xml.rels";
  const rels = new TextDecoder().decode(
    (await import("fflate")).unzipSync(raw)[relsName]!,
  );
  const path = await write(
    "deck.pptx",
    replacePart(raw, relsName, rels.replace("/relationships/chart\"", "/relationships/image\"")),
  );
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.");
  expect(document.diagnostics.map((diagnostic) => diagnostic.message)).toEqual([
    "chart 1 on slide 1 could not be read",
  ]);
});

test("a chart frame without a chart reference could not be read", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addBody(slide, ["Body."]);
  addChart(slide);
  const raw = saveBytes(presentation);
  const slideName = "ppt/slides/slide1.xml";
  const xml = new TextDecoder().decode((await import("fflate")).unzipSync(raw)[slideName]!);
  const path = await write(
    "deck.pptx",
    replacePart(raw, slideName, xml.replace(/<c:chart [^>]*\/>/, "")),
  );
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.");
  expect(document.diagnostics.map((diagnostic) => diagnostic.message)).toEqual([
    "chart 1 on slide 1 could not be read",
  ]);
});

test("a chart reference with no r:id could not be read", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addBody(slide, ["Body."]);
  addChart(slide);
  const raw = saveBytes(presentation);
  const slideName = "ppt/slides/slide1.xml";
  const xml = new TextDecoder().decode((await import("fflate")).unzipSync(raw)[slideName]!);
  const patched = xml.replace(/(<c:chart\b[^>]*?) r:id="[^"]*"/, "$1");
  expect(patched).not.toBe(xml);
  const path = await write("deck.pptx", replacePart(raw, slideName, patched));
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.");
  expect(document.diagnostics.map((diagnostic) => diagnostic.message)).toEqual([
    "chart 1 on slide 1 could not be read",
  ]);
});

test("a deck of only unreadable charts names them in ocr_required", async () => {
  // With no paragraph left, the read fails `ocr_required`; the charts that
  // could not be read are still named, in its message.
  const presentation = blankPresentation();
  addChart(addTitleSlide(presentation, null));
  const raw = replacePart(
    saveBytes(presentation),
    "ppt/charts/chart1.xml",
    '<?xml version="1.0"?><not-a-chart/>',
  );
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(
    document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
  ).toEqual([
    [
      "ocr_required",
      "no extractable text (an image-only presentation, or a genuinely empty one); " +
        "chart 1 on slide 1 could not be read",
    ],
  ]);
});

test("a chart the walk never reaches is still named", async () => {
  // A chart reference inside `mc:AlternateContent` below a frame's
  // `a:graphicData` gets no paragraph; the marker scan names it because
  // the slides hold more chart references than the walk reached (ADR 0059
  // §2.8).
  const raw = withAlternateContentChart(pptxBytes({ bodies: ["Body."], chart: true }));
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.text).toContain("Body.");
  expect(
    document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
  ).toEqual([
    ["partial_extraction", "chart content is present but not extracted by this connector"],
  ]);
});

test("a chart frame on a slide without a relationships part could not be read", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addBody(slide, ["Body."]);
  addChart(slide);
  const raw = replacePart(saveBytes(presentation), "ppt/slides/_rels/slide1.xml.rels", null);
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.");
  expect(document.diagnostics.map((diagnostic) => diagnostic.message)).toEqual([
    "chart 1 on slide 1 could not be read",
  ]);
});

test("a chart with no readable data is named", async () => {
  // With chart extraction on, the marker scan does not name a chart the
  // walk reached, so a chart that yields no text is named by the chart
  // path itself.
  const raw = replacePart(
    pptxBytes({ bodies: ["Body."], chart: true }),
    "ppt/charts/chart1.xml",
    '<?xml version="1.0"?>' +
      '<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"/>',
  );
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.");
  expect(
    document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
  ).toEqual([["partial_extraction", "chart 1 on slide 1 has no readable data"]]);
});

test("a chart on a slide outside ppt/slides/ resolves against the slide's own folder", async () => {
  const presentation = blankPresentation();
  const slide = addTitleSlide(presentation, null);
  addBody(slide, ["Body."]);
  addChart(slide);
  const { unzipSync, zipSync } = await import("fflate");
  const entries = unzipSync(saveBytes(presentation));
  const decode = (name: string): string => new TextDecoder().decode(entries[name]!);
  const encode = (text: string): Uint8Array => new TextEncoder().encode(text);
  const moved: Record<string, Uint8Array> = {};
  for (const [name, bytes] of Object.entries(entries)) {
    if (name !== "ppt/slides/slide1.xml" && name !== "ppt/slides/_rels/slide1.xml.rels") {
      moved[name] = bytes;
    }
  }
  moved["ppt/slides/deck/slide1.xml"] = entries["ppt/slides/slide1.xml"]!;
  moved["ppt/slides/deck/_rels/slide1.xml.rels"] = encode(
    decode("ppt/slides/_rels/slide1.xml.rels").replaceAll('Target="../', 'Target="../../'),
  );
  moved["ppt/_rels/presentation.xml.rels"] = encode(
    decode("ppt/_rels/presentation.xml.rels").replace(
      'Target="slides/slide1.xml"',
      'Target="slides/deck/slide1.xml"',
    ),
  );
  // The slide's own content type moves with it (issue #1140).
  moved["[Content_Types].xml"] = encode(
    decode("[Content_Types].xml").replace(
      'PartName="/ppt/slides/slide1.xml"',
      'PartName="/ppt/slides/deck/slide1.xml"',
    ),
  );
  const path = await write("deck.pptx", zipSync(moved));
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("Body.\n\n| | Series 1 |\n| a | 1 |\n| b | 2 |");
  expect(document.diagnostics).toEqual([]);
});

describe.each([
  [2.5, TypeError],
  [Number.NaN, TypeError],
  [-1, RangeError],
])("maxChartRows %s", (value, error) => {
  test("is refused at construction", () => {
    expect(() => new PptxConnector({ maxChartRows: value })).toThrow(error);
  });
});

describe("parts written with other namespace prefixes (issue #1119)", () => {
  // Elements match by namespace, not by the prefix a part is written
  // with, as the Python twin's python-pptx matches them.
  function deck(): Uint8Array {
    const presentation = blankPresentation();
    setCoreTitle(presentation, "Deck");
    const slide = addTitleSlide(presentation, "Title");
    addBody(slide, ["body one", "body two"]);
    addTable(slide, [
      ["h1", "h2"],
      ["x", ""],
    ]);
    addGroup(slide, ["g1", "g2"]);
    addCategoryChart(slide, ["2024", "2025"], [["売上", ["1", "2"]]], {
      title: "T",
      valueAxisTitle: "円",
      inGroup: true,
    });
    addNotes(slide, ["note"]);
    return saveBytes(presentation);
  }

  test("a deck read the same as the one with the usual prefixes", async () => {
    const usual = await new PptxConnector().read(await write("usual.pptx", deck()));
    const document = await new PptxConnector().read(
      await write("rewritten.pptx", withRewrittenPrefixes(deck())),
    );

    expect(document.text).toBe(
      "Title\n\nbody one\n\nbody two\n\n| h1 | h2 |\n| x | |\n\ng1\n\ng2\n\n" +
        "T\n円\n| | 売上 |\n| 2024 | 1 |\n| 2025 | 2 |\n\nnote",
    );
    expect(document.metadata.title).toBe("Deck");
    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(usual.text);
    expect(document.sections).toEqual(usual.sections);
    expect(document.locators).toEqual(usual.locators);
  });

  test("parts off the usual paths are found through relationships (issue #1128)", async () => {
    // python-pptx finds the presentation and core properties through the
    // package's relationships, wherever they sit. The Python twin pins the
    // same output.
    const usual = await new PptxConnector().read(await write("usual.pptx", deck()));
    const moved = await new PptxConnector().read(
      await write("moved.pptx", withRelocatedPresentation(deck())),
    );

    expect(moved.text).toBe(usual.text);
    expect(moved.text).toContain("body one");
    expect(moved.metadata.title).toBe("Deck");
    expect(usual.metadata.title).toBe("Deck");
    expect(moved.sections).toEqual(usual.sections);
    expect(moved.locators).toEqual(usual.locators);
    expect(moved.diagnostics).toEqual([]);
  });

  test("a package with no presentation relationship is corrupt (issue #1128)", async () => {
    // The presentation part at `ppt/presentation.xml` is not read unless
    // the package relates to it. The Python twin has the same case.
    const entries = unzipSync(pptxBytes({ bodies: ["Body."] }));
    const rels = new TextDecoder().decode(entries["_rels/.rels"]);
    const unrelated = rels.replace("relationships/officeDocument", "relationships/other");
    expect(unrelated).not.toBe(rels);
    entries["_rels/.rels"] = strToU8(unrelated);
    const document = await new PptxConnector().read(await write("a.pptx", zipSync(entries)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  test("a relationship to a missing part is skipped (issue #1128)", async () => {
    // python-pptx skips an internal relationship whose target part is not
    // in the package (a plugin "removes" one by pointing it at
    // `/ppt/NULL`), so a second, voided officeDocument or core-properties
    // relationship changes nothing. The Python twin has the same case.
    const entries = unzipSync(deck());
    const rels = new TextDecoder().decode(entries["_rels/.rels"]);
    const voided = rels.replace(
      "</Relationships>",
      '<Relationship Id="rId90" Type="http://schemas.openxmlformats.org/officeDocument/' +
        '2006/relationships/officeDocument" Target="/ppt/NULL"/>' +
        '<Relationship Id="rId91" Type="http://schemas.openxmlformats.org/package/2006/' +
        'relationships/metadata/core-properties" Target="/docProps/NULL"/>' +
        "</Relationships>",
    );
    expect(voided).not.toBe(rels);
    const usual = await new PptxConnector().read(await write("usual.pptx", deck()));
    entries["_rels/.rels"] = strToU8(voided);
    const document = await new PptxConnector().read(await write("a.pptx", zipSync(entries)));

    expect(document.text).toBe(usual.text);
    expect(document.metadata.title).toBe("Deck");
    expect(document.diagnostics).toEqual([]);
  });

  function withExternalPackageRelationship(raw: Uint8Array, target: string): Uint8Array {
    const entries = unzipSync(raw);
    const rels = new TextDecoder().decode(entries["_rels/.rels"]);
    const marked = rels.replace(`Target="${target}"`, `Target="${target}" TargetMode="External"`);
    expect(marked).not.toBe(rels);
    entries["_rels/.rels"] = strToU8(marked);
    return zipSync(entries);
  }

  test("an external presentation relationship is corrupt (issue #1128)", async () => {
    // python-pptx keeps an external relationship but cannot open its
    // target as a part, so the deck is corrupt even though the zip holds a
    // part at that path. The Python twin has the same case.
    const raw = withExternalPackageRelationship(
      withRelocatedPresentation(deck()),
      "/deck/main.xml",
    );
    const document = await new PptxConnector().read(await write("a.pptx", raw));

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  test("an external core-properties relationship gives no core title (issue #1128)", async () => {
    // python-pptx raises looking the external part up, which reads as "no
    // core title", so the first slide's title is used. The Python twin has
    // the same case.
    const raw = withExternalPackageRelationship(deck(), "docProps/core.xml");
    const document = await new PptxConnector().read(await write("a.pptx", raw));

    expect(document.metadata.title).toBe("Title");
    expect(document.text).toContain("body one");
  });

  test.each([
    ["&#26376;&#x6708;", "月月", null],
    // Decoded once, as the Python twin decodes it: the escaped `&` stays.
    ["&amp;#26376; &#38;lt;", "&#26376; &lt;", null],
    // A CDATA section holds no references, and joins the text after it.
    ["<![CDATA[&nbsp;&#0;]]>&#26376;", "&nbsp;&#0;月", null],
    ["&nbsp;", null, "undefined entity &nbsp;"],
    ["&#0;", null, "reference to invalid character &#0;"],
    ["&#x110000;", null, "reference to invalid character &#x110000;"],
  ])("a title written %s (#1152)", async (written, text, error) => {
    // lxml decodes numeric references and refuses those XML forbids, so the
    // Python twin reads, or fails, the deck the same way.
    const raw = pptxBytes({ title: "Title" });
    const xml = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
    expect(xml).toContain(">Title<");
    const path = await write(
      "deck.pptx",
      replacePart(raw, "ppt/slides/slide1.xml", xml.replace(">Title<", `>${written}<`)),
    );
    const document = await new PptxConnector().read(path);

    if (error === null) {
      expect(document.text).toBe(text);
      expect(document.diagnostics).toEqual([]);
    } else {
      expect(
        document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
      ).toEqual([["corrupt", `Error: malformed XML in ppt/slides/slide1.xml: ${error}`]]);
    }
  });

  test.each([
    [
      "another namespace's",
      "<a:t>Title</a:t>",
      '<a:t xmlns:a="urn:x">Other</a:t><a:t>Title</a:t>',
      null,
    ],
    ["an unbound element", "<p:cSld>", "<p:cSld><q:x/>", 'namespace prefix "q" is not bound'],
    ["an unbound attribute", "<p:cSld>", '<p:cSld q:x="1">', 'namespace prefix "q" is not bound'],
  ])("%s prefix", async (_label, from, to, error) => {
    // A prefix bound to another namespace never matches; an unbound one
    // makes the deck corrupt, as lxml refuses the part in the Python twin.
    const raw = pptxBytes({ title: "Title" });
    const xml = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
    expect(xml).toContain(from);
    const path = await write(
      "deck.pptx",
      replacePart(raw, "ppt/slides/slide1.xml", xml.replace(from, to)),
    );
    const document = await new PptxConnector().read(path);

    if (error === null) {
      expect(document.text).toBe("Title");
      expect(document.diagnostics).toEqual([]);
    } else {
      expect(
        document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
      ).toEqual([
        ["corrupt", `Error: malformed XML in ppt/slides/slide1.xml: ${error}`],
      ]);
    }
  });

  test.each(["ppt/_rels/presentation.xml.rels", "ppt/slides/_rels/slide1.xml.rels"])(
    "a relationships part in another namespace makes the deck corrupt (%s)",
    async (relsName) => {
      // python-pptx cannot load it, so the Python twin fails the deck the
      // same way instead of reading it with no relationships.
      const raw = pptxBytes({ title: "Title", notes: ["Note."] });
      const xml = new TextDecoder().decode(unzipSync(raw)[relsName]);
      const foreign = xml.replace(
        "http://schemas.openxmlformats.org/package/2006/relationships",
        "urn:x",
      );
      expect(foreign).not.toBe(xml);
      const path = await write("deck.pptx", replacePart(raw, relsName, foreign));
      const document = await new PptxConnector().read(path);

      expect(
        document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message]),
      ).toEqual([["corrupt", `Error: ${relsName} has no Relationships root element`]]);
    },
  );
});

describe("content the walk cannot reach, under other prefixes (issue #1122)", () => {
  // Markers are found by namespace, so a deck written with other
  // prefixes names the same content as one with the usual prefixes.
  async function messages(raw: Uint8Array): Promise<string[]> {
    const document = await new PptxConnector().read(await write("deck.pptx", raw));
    return document.diagnostics.map((diagnostic) => `${diagnostic.code}: ${diagnostic.message}`);
  }

  test("are named as under the usual prefixes", async () => {
    const raw = withAlternateContentChart(
      withOleObject(withSmartart(pptxBytes({ bodies: ["Body."], chart: true }))),
    );

    const usual = await messages(raw);
    expect(usual).toEqual([
      "partial_extraction: chart, SmartArt diagram, embedded object content is present " +
        "but not extracted by this connector",
    ]);
    expect(await messages(withRewrittenPrefixes(raw))).toEqual(usual);
  });

  test("only the slides the presentation lists are checked", async () => {
    // A slide part no `p:sldIdLst` entry reaches is never read, so the
    // embedded object on it is not named.
    const raw = pptxBytes({ bodies: ["Body."] });
    const entries = unzipSync(raw);
    entries["ppt/slides/slide99.xml"] = unzipSync(withOleObject(raw))["ppt/slides/slide1.xml"]!;

    expect(await messages(zipSync(entries))).toEqual([]);
    expect(await messages(withOleObject(raw))).toEqual([
      "partial_extraction: embedded object content is present but not extracted by this connector",
    ]);
  });

  test("a chart read under another prefix does not hide one the walk never reaches", async () => {
    // One walked chart is written `ch:chart`, the unwalked one (inside
    // `mc:AlternateContent`) `c:chart`: counted by namespace, the slide
    // holds two references against one walked chart.
    const raw = withAlternateContentChart(pptxBytes({ bodies: ["Body."], chart: true }));
    const xml = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
    const walked = '<c:chart xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"';
    expect(xml.indexOf(walked)).toBeLessThan(xml.indexOf("mc:AlternateContent"));
    const mixed = xml.replace(
      walked,
      '<ch:chart xmlns:ch="http://schemas.openxmlformats.org/drawingml/2006/chart"',
    );

    expect(await messages(replacePart(raw, "ppt/slides/slide1.xml", mixed))).toEqual([
      "partial_extraction: chart content is present but not extracted by this connector",
    ]);
  });
});

test("a walked chart frame with no reference does not hide one the walk never reaches", async () => {
  // Issue #1124: the walked frame keeps its chart URI but loses its
  // `c:chart`, so it cannot be read; the chart inside `mc:AlternateContent`
  // is still named, because a walked frame counts by the chart references
  // it holds, not as one chart. The Python twin pins the same messages.
  const raw = withAlternateContentChart(pptxBytes({ bodies: ["Body."], chart: true }));
  const xml = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
  const walked = /<c:chart\b[^>]*\/>/.exec(xml);
  expect(walked).not.toBeNull();
  expect(walked!.index).toBeLessThan(xml.indexOf("mc:AlternateContent"));
  const stripped = xml.slice(0, walked!.index) + xml.slice(walked!.index + walked![0].length);
  const document = await new PptxConnector().read(
    await write("deck.pptx", replacePart(raw, "ppt/slides/slide1.xml", stripped)),
  );

  expect(
    document.diagnostics.map((diagnostic) => `${diagnostic.code}: ${diagnostic.message}`),
  ).toEqual([
    "partial_extraction: chart content is present but not extracted by this connector; " +
      "chart 1 on slide 1 could not be read",
  ]);
});

test("a second reference inside a walked chart frame is still named", async () => {
  // Issue #1124 review: the walked frame keeps its own `c:chart`, read as
  // usual, and holds a second one inside `mc:AlternateContent`, which is
  // never read. A walked frame counts only the reference it reads, so the
  // second is named. The Python twin pins the same messages.
  const raw = pptxBytes({ bodies: ["Body."], chart: true });
  const xml = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
  const walked = /<c:chart\b[^>]*\/>/.exec(xml);
  expect(walked).not.toBeNull();
  const end = walked!.index + walked![0].length;
  const second =
    '<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">' +
    '<mc:Choice Requires="c14"><c:chart ' +
    'xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" r:id="rId9003"/>' +
    "</mc:Choice><mc:Fallback/></mc:AlternateContent>";
  const patched = xml.slice(0, end) + second + xml.slice(end);
  const document = await new PptxConnector().read(
    await write("deck.pptx", replacePart(raw, "ppt/slides/slide1.xml", patched)),
  );
  const plain = await new PptxConnector().read(await write("plain.pptx", raw));

  expect(document.text).toBe(plain.text);
  expect(
    document.diagnostics.map((diagnostic) => `${diagnostic.code}: ${diagnostic.message}`),
  ).toEqual(["partial_extraction: chart content is present but not extracted by this connector"]);
});

test("a malformed chart part makes the deck corrupt", async () => {
  // ADR 0059 §2.7: the Python twin's python-pptx parses every part when
  // it opens the package; this port follows the same rule.
  const raw = replacePart(
    pptxBytes({ bodies: ["Body."], chart: true }),
    "ppt/charts/chart1.xml",
    "<not-xml",
  );
  const path = await write("deck.pptx", raw);

  expect(
    (await new PptxConnector().read(path)).diagnostics.map((diagnostic) => diagnostic.code),
  ).toEqual(["corrupt"]);
});

describe("the presentation part's content type (issue #1129)", () => {
  // python-pptx opens only a part whose content type, from
  // `[Content_Types].xml`, is a presentation's or a macro-enabled one's.
  // The Python twin pins the same cases.
  const PRESENTATION =
    "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml";
  const NO_OVERRIDE: [string, string] = [
    'PartName="/ppt/presentation.xml"',
    'PartName="/ppt/other.xml"',
  ];
  const XML_DEFAULT = '<Default Extension="xml" ContentType="application/xml"/>';
  async function read(replacements: [string, string][]) {
    const entries = unzipSync(pptxBytes({ bodies: ["Body."] }));
    let types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    for (const [from, to] of replacements) {
      expect(types).toContain(from);
      types = types.replace(from, to);
    }
    entries["[Content_Types].xml"] = strToU8(types);
    return new PptxConnector().read(await write("a.pptx", zipSync(entries)));
  }

  test.each<[string, [string, string][]]>([
    ["a Word document's", [[PRESENTATION, "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"]]],
    ["a template's", [[PRESENTATION, "application/vnd.openxmlformats-officedocument.presentationml.template.main+xml"]]],
    ["a slide show's", [[PRESENTATION, "application/vnd.openxmlformats-officedocument.presentationml.slideshow.main+xml"]]],
    ["no", [NO_OVERRIDE, ['Extension="xml"', 'Extension="xmlx"']]],
    ["an Override with no PartName beside the", [["</Types>", '<Override ContentType="a/b"/></Types>']]],
    ["an Override with no ContentType beside the", [["</Types>", '<Override PartName="/x/y.xml"/></Types>']]],
    ["a Default with no Extension beside the", [["</Types>", '<Default ContentType="a/b"/></Types>']]],
  ])("%s content type is corrupt", async (_label, replacements) => {
    const document = await read(replacements);

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  test.each<[string, [string, string][]]>([
    ["a macro-enabled presentation reads", [
      [PRESENTATION, "application/vnd.ms-powerpoint.presentation.macroEnabled.main+xml"],
    ]],
    ["a part name in another case still matches its Override", [
      ['PartName="/ppt/presentation.xml"', 'PartName="/PPT/Presentation.XML"'],
    ]],
    ["the extension's Default types a part with no Override", [
      NO_OVERRIDE,
      [XML_DEFAULT, `<Default Extension="xml" ContentType="${PRESENTATION}"/>`],
    ]],
  ])("%s", async (_label, replacements) => {
    const document = await read(replacements);

    expect(document.text).toBe("Body.");
    expect(document.diagnostics).toEqual([]);
  });
});

describe("a part other than the presentation of another content type (issue #1140)", () => {
  // python-pptx loads a part whose content type is not its own as a plain
  // part, with no slide, notes or core properties to give. The Python twin
  // pins the same cases.
  // Retypes one part's Override, as a tool that mislabels it would.
  // `newType` defaults to one no part class claims; `broken` also makes
  // the part itself not well-formed.
  function retype(
    raw: Uint8Array,
    partName: string,
    { newType = "application/xml", broken = false }: { newType?: string; broken?: boolean } = {},
  ): Uint8Array {
    const entries = unzipSync(raw);
    const types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    const name = partName.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    const pattern = new RegExp(`(<Override\\s+PartName="${name}"\\s+ContentType=)\\s*"[^"]*"`);
    expect(types).toMatch(pattern);
    entries["[Content_Types].xml"] = strToU8(types.replace(pattern, `$1"${newType}"`));
    if (broken) {
      entries[partName.slice(1)] = strToU8("<");
    }
    return zipSync(entries);
  }
  function deck(): Uint8Array {
    const presentation = blankPresentation();
    setCoreTitle(presentation, "Deck");
    const slide = addTitleSlide(presentation, "Title");
    addBody(slide, ["body"]);
    addNotes(slide, ["note"]);
    addBody(addTitleSlide(presentation, "Two"), ["more"]);
    return saveBytes(presentation);
  }
  async function read(raw: Uint8Array) {
    return new PptxConnector().read(await write("a.pptx", raw));
  }

  test.each(["/ppt/slides/slide1.xml", "/ppt/slides/slide2.xml"])(
    "a slide part (%s) makes the deck corrupt",
    async (partName) => {
      const document = await read(retype(deck(), partName));

      expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
    },
  );

  // python-pptx parses a part of any type it registers as XML, so a
  // broken one is corrupt even under the wrong one of those types, and
  // read past under a type it does not register.
  test.each<[string, string, string, string[]]>([
    ["notes part", "/ppt/notesSlides/notesSlide1.xml", "application/vnd.openxmlformats-officedocument.presentationml.slide+xml", ["corrupt"]],
    ["core-properties part", "/docProps/core.xml", "application/vnd.openxmlformats-officedocument.presentationml.slide+xml", ["corrupt"]],
    ["notes part", "/ppt/notesSlides/notesSlide1.xml", "application/xml", []],
    ["core-properties part", "/docProps/core.xml", "application/xml", []],
  ])("a broken %s (%s) under type %s", async (_label, partName, newType, codes) => {
    const document = await read(retype(deck(), partName, { newType, broken: true }));

    expect(document.diagnostics.map((d) => d.code)).toEqual(codes);
  });

  test("a notes part gives no notes", async () => {
    const document = await read(retype(deck(), "/ppt/notesSlides/notesSlide1.xml"));

    expect(document.text).toBe("Title\n\nbody\n\nTwo\n\nmore");
    expect(document.diagnostics).toEqual([]);
  });

  test("a core-properties part gives no core title", async () => {
    const document = await read(retype(deck(), "/docProps/core.xml"));

    expect(document.metadata.title).toBe("Title");
    expect(document.text).toBe("Title\n\nbody\n\nnote\n\nTwo\n\nmore");
  });

  // python-pptx looks up every part's content type when it opens the
  // package, so the notes options make no difference.
  test.each([true, false])(
    "a notes part with no content type at all is corrupt (extractSpeakerNotes: %s)",
    async (extractSpeakerNotes) => {
      const entries = unzipSync(deck());
      const types = new TextDecoder().decode(entries["[Content_Types].xml"]);
      const untyped = types
        .replace('PartName="/ppt/notesSlides/notesSlide1.xml"', 'PartName="/ppt/notesSlides/other.xml"')
        .replace('<Default Extension="xml" ContentType="application/xml"/>', "");
      expect(untyped).not.toContain('Extension="xml"');
      entries["[Content_Types].xml"] = strToU8(untyped);
      const document = await new PptxConnector({ extractSpeakerNotes }).read(
        await write("a.pptx", zipSync(entries)),
      );

      expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
    },
  );
});

describe("parts the connector never reads (issue #1141)", () => {
  // python-pptx loads every part it can reach through relationships when
  // it opens the package, so a slide layout it never reads still makes the
  // deck corrupt when it is untyped or broken; a target the package lacks
  // is passed over. The Python twin pins the same cases.
  const LAYOUT = "application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml";
  const LAYOUT_XML =
    '<p:sldLayout xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">' +
    "<p:cSld><p:spTree/></p:cSld></p:sldLayout>";
  function withLayout({
    contentType = LAYOUT as string | null,
    xml = LAYOUT_XML as string | null,
    rels = null as string | null,
    xmlDefault = true,
  } = {}): Uint8Array {
    const entries = unzipSync(pptxBytes({ bodies: ["Body."] }));
    const text = (name: string): string => new TextDecoder().decode(entries[name]);
    const slideRels = "ppt/slides/_rels/slide1.xml.rels";
    const rel =
      '<Relationship Id="rIdLayout" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>';
    entries[slideRels] = strToU8(
      entries[slideRels]
        ? text(slideRels).replace("</Relationships>", `${rel}</Relationships>`)
        : `<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">${rel}</Relationships>`,
    );
    let types = text("[Content_Types].xml");
    if (contentType !== null) {
      types = types.replace(
        "</Types>",
        `<Override PartName="/ppt/slideLayouts/slideLayout1.xml" ContentType="${contentType}"/></Types>`,
      );
    }
    if (!xmlDefault) {
      types = types.replace('<Default Extension="xml" ContentType="application/xml"/>', "");
    }
    entries["[Content_Types].xml"] = strToU8(types);
    if (xml !== null) {
      entries["ppt/slideLayouts/slideLayout1.xml"] = strToU8(xml);
    }
    if (rels !== null) {
      entries["ppt/slideLayouts/_rels/slideLayout1.xml.rels"] = strToU8(rels);
    }
    return zipSync(entries);
  }

  test.each<[string, Parameters<typeof withLayout>[0], string[]]>([
    ["a well-formed, typed layout reads", {}, []],
    ["an untyped layout is corrupt", { contentType: null, xmlDefault: false }, ["corrupt"]],
    ["a broken layout is corrupt", { xml: "<" }, ["corrupt"]],
    ["a broken part of a type python-pptx never parses reads", { contentType: "application/vnd.openxmlformats-officedocument.theme+xml", xml: "<" }, []],
    ["a broken .rels of the layout is corrupt", { rels: "<" }, ["corrupt"]],
    ["a relationship to a layout the package lacks is passed over", { xml: null }, []],
  ])("%s", async (_label, options, codes) => {
    const document = await new PptxConnector().read(await write("a.pptx", withLayout(options)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(codes);
    if (codes.length === 0) {
      expect(document.text).toBe("Body.");
    }
  });

  // python-pptx requires a relationship's Id, Type and Target, and follows
  // every Relationship element, even two that share an Id.
  const REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
  test.each<[string, string, string[]]>([
    ["no Type", '<Relationship Id="rIdX" Target="../slideLayouts/slideLayout1.xml"/>', ["corrupt"]],
    ["no Id", `<Relationship Type="${REL}/slideLayout" Target="../slideLayouts/slideLayout1.xml"/>`, ["corrupt"]],
    ["no Target", `<Relationship Id="rIdX" Type="${REL}/slideLayout"/>`, ["corrupt"]],
    [
      "an Id shared with another, whose target is broken",
      `<Relationship Id="rIdLayout" Type="${REL}/slideMaster" Target="../slideMasters/slideMaster2.xml"/>`,
      ["corrupt"],
    ],
  ])("a relationship with %s", async (_label, rel, codes) => {
    const entries = unzipSync(withLayout());
    // First in the list, so a reader that keeps only the last of two
    // relationships sharing an Id would miss it.
    const slideRels = "ppt/slides/_rels/slide1.xml.rels";
    entries[slideRels] = strToU8(
      new TextDecoder().decode(entries[slideRels]).replace(/(<Relationships[^>]*>)/, `$1${rel}`),
    );
    entries["ppt/slideMasters/slideMaster2.xml"] = strToU8("<");
    entries["[Content_Types].xml"] = strToU8(
      new TextDecoder()
        .decode(entries["[Content_Types].xml"])
        .replace(
          "</Types>",
          '<Override PartName="/ppt/slideMasters/slideMaster2.xml" ContentType="application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml"/></Types>',
        ),
    );
    const document = await new PptxConnector().read(await write("a.pptx", zipSync(entries)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(codes);
  });
});

test("the parser version moved when character references began to be decoded", () => {
  // 1.1.0 read charts (ADR 0059 §2.9); 1.2.0 reads a part written with
  // another prefix (issue #1119); 1.3.0 names unread content under another
  // prefix (issue #1122); 1.4.0 counts a walked chart frame by the chart
  // references it holds (issue #1124); 1.5.0 finds the presentation and
  // core properties through the package's relationships (issue #1128);
  // 1.6.0 refuses a presentation part whose content type is not a
  // presentation's (issue #1129); 1.7.0 reads no slide, notes or core
  // properties from a part of another type (issue #1140); 1.8.0 checks the
  // whole package as python-pptx does on opening it (issue #1141); 1.9.0
  // decodes numeric character references and refuses the references XML
  // forbids (issue #1152). A checkpoint recorded under any of them must not
  // skip re-reading the deck.
  expect(new PptxConnector().parserVersion).toBe("1.15.0");
});

test("numeric-looking slide and table text is kept verbatim", async () => {
  // fast-xml-parser turns "007" into 7 unless told not to; the Python
  // twin keeps the string.
  const raw = pptxBytes({ bodies: ["007"], table: [["1.0E+3", "0123"]] });
  const path = await write("deck.pptx", raw);

  expect((await new PptxConnector().read(path)).text).toBe("007\n\n| 1.0E+3 | 0123 |");
});

test("corrupt pptx variants are reported as corrupt", async () => {
  for (const kind of ["not_zip", "missing_part", "malformed_xml"] as const) {
    const path = await write(`broken-${kind}.pptx`, corruptPptx(kind));
    const document = await new PptxConnector().read(path);

    expect(document.text).toBe("");
    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
      "corrupt",
    ]);
  }
});

test("encrypted pptx is reported encrypted without being opened", async () => {
  const path = await write("enc.pptx", encryptedPptx());
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "encrypted",
  ]);
});

test("empty presentation is reported ocr_required", async () => {
  const raw = pptxBytes();
  const path = await write("empty.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "ocr_required",
  ]);
});

test("unsupported extension is reported without touching the filesystem", async () => {
  const path = await write("deck.ppt", new TextEncoder().encode("whatever"));
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unsupported_format",
  ]);
  expect(document.metadata.contentType).toBeNull();
});

test("pptm extension is also unsupported", async () => {
  const path = await write("deck.pptm", pptxBytes({ bodies: ["x"] }));
  const document = await new PptxConnector().read(path);

  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unsupported_format",
  ]);
  expect(document.metadata.contentType).toBeNull();
});

test("other failure codes still claim the pptx MIME type", async () => {
  const document = await new PptxConnector().read(join(dir, "missing.pptx"));

  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unreadable",
  ]);
  expect(document.metadata.contentType).toBe(
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  );
});

test("oversized file is reported without parsing", async () => {
  const path = join(dir, "big.pptx");
  const handle = await open(path, "w");
  await handle.write(new Uint8Array([0]), 0, 1, 1024);
  await handle.close();
  const document = await new PptxConnector({ maxFileBytes: 1023 }).read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

test("oversized extracted text is reported content_too_large", async () => {
  const hugeParagraph = "x".repeat(MAX_PASSAGE_BYTES + 1);
  const raw = pptxBytes({ bodies: [hugeParagraph] });
  const path = await write("huge.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

test("oversized source id is reported without reading the file", async () => {
  const longReference = "x".repeat(1025) + ".pptx";
  const document = await new PptxConnector().read(longReference);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "source_id_too_long",
  ]);
});

test("missing file is reported unreadable", async () => {
  const document = await new PptxConnector().read(join(dir, "missing.pptx"));

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unreadable",
  ]);
});

test("supports matches only pptx", () => {
  const connector = new PptxConnector();
  expect(connector.supports("a.pptx")).toBe(true);
  expect(connector.supports("a.PPTX")).toBe(true);
  expect(connector.supports("a.ppt")).toBe(false);
  expect(connector.supports("a.pptm")).toBe(false);
  expect(connector.supports("a.txt")).toBe(false);
});

test("parser identity is stamped into the fingerprint", async () => {
  const raw = pptxBytes({ bodies: ["Body."] });
  const path = await write("deck.pptx", raw);
  const connector = new PptxConnector();
  const document = await connector.read(path);

  expect(document.fingerprintInputs.parser).toBe(connector.parser);
  expect(document.fingerprintInputs.parserVersion).toBe(
    connector.parserVersion,
  );
});

test("fingerprint hashes the raw bytes and the effective options", async () => {
  const data = pptxBytes({ bodies: ["Body."] });
  const path = await write("deck.pptx", data);

  const defaultDocument = await new PptxConnector().read(path);
  const expectedSha256 = Array.from(
    new Uint8Array(await crypto.subtle.digest("SHA-256", data as BufferSource)),
    (byte) => byte.toString(16).padStart(2, "0"),
  ).join("");
  expect(defaultDocument.fingerprintInputs.rawContentSha256).toBe(
    expectedSha256,
  );

  const otherDocument = await new PptxConnector({ extractTitles: false }).read(
    path,
  );
  expect(otherDocument.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
  expect(otherDocument.fingerprintInputs.rawContentSha256).toBe(
    defaultDocument.fingerprintInputs.rawContentSha256,
  );
});

test("extractTitles false keeps paragraph text but drops sections", async () => {
  const raw = pptxBytes({ title: "Title.", bodies: ["Body."] });
  const path = await write("deck.pptx", raw);

  const defaultDocument = await new PptxConnector().read(path);
  const document = await new PptxConnector({ extractTitles: false }).read(path);

  expect(document.sections).toEqual([]);
  expect(document.text).toBe(defaultDocument.text);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

test("extractSpeakerNotes false drops notes entirely", async () => {
  const raw = pptxBytes({ bodies: ["Body."], notes: ["Notes."] });
  const path = await write("deck.pptx", raw);

  const document = await new PptxConnector({ extractSpeakerNotes: false }).read(
    path,
  );

  expect(document.text).toBe("Body.");
  expect(document.locators).toEqual([
    new LocatorEntry({ paragraph: 0, locator: { kind: "slide", value: "1" } }),
  ]);
});

test("extractTables false drops the table entirely", async () => {
  // Unlike DocxConnector (whose extractTables=false keeps a table's text
  // but drops only its locator, since the text still needs *some*
  // paragraph to live in), a PPTX table has no locator of its own to
  // drop independently — dropping the locator would leave an ordinary
  // body paragraph indistinguishable from one, so this connector drops
  // the table's paragraph entirely instead.
  const raw = pptxBytes({ bodies: ["Intro"], table: [["A1", "B1"]] });
  const path = await write("deck.pptx", raw);

  const defaultDocument = await new PptxConnector().read(path);
  const document = await new PptxConnector({ extractTables: false }).read(path);

  expect(defaultDocument.text).toContain("| A1 | B1 |");
  expect(document.text).toBe("Intro");
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

test("metadata title prefers core properties over first slide title", async () => {
  const presentation = blankPresentation();
  setCoreTitle(presentation, "Explicit Title");
  const slide = addTitleSlide(presentation, "Slide Title");
  addBody(slide, ["Body."]);
  const path = await write("deck.pptx", saveBytes(presentation));
  const document = await new PptxConnector().read(path);

  expect(document.metadata.title).toBe("Explicit Title");
});

test("metadata title falls back to first slide title", async () => {
  const raw = pptxBytes({ title: "Slide Title", bodies: ["Body."] });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.metadata.title).toBe("Slide Title");
});

test("metadata content_type is the OOXML presentation MIME type", async () => {
  const raw = pptxBytes({ bodies: ["Body."] });
  const path = await write("deck.pptx", raw);
  const document = await new PptxConnector().read(path);

  expect(document.metadata.contentType).toBe(
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
  );
});

describe("missing OOXML dependencies", () => {
  beforeEach(() => {
    vi.resetModules();
    vi.doMock("fast-xml-parser", () => {
      throw new Error("Cannot find module 'fast-xml-parser'");
    });
  });

  afterEach(() => {
    vi.doUnmock("fast-xml-parser");
    vi.resetModules();
  });

  test("reports a clear error instead of parsing", async () => {
    const { PptxConnector: IsolatedPptxConnector } =
      await import("../../src/ingest-connectors/pptx.js");
    const path = await write("deck.pptx", pptxBytes({ bodies: ["Body."] }));

    await expect(new IsolatedPptxConnector().read(path)).rejects.toThrow(
      /requires fast-xml-parser/,
    );
  });
});

test("a real zip bomb is refused content_too_large by measured inflation (issue #737)", async () => {
  // The PPTX twin of the docx bomb test: same shared unzipWithinCap
  // wiring, pinned per connector since each maps the refusal to its own
  // content_too_large diagnostic.
  const { zipSync } = await import("fflate");
  const inflated = new Uint8Array(256 * 1024 * 1024 + 1024);
  const bomb = zipSync({ "ppt/slides/slide1.xml": inflated }, { level: 1 });
  const path = await write("bomb.pptx", bomb);
  const document = await new PptxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

/** The slide part of the shared flow fixture (ADR 0064): 申請 → 承認, and one
 * connector glued to nothing. */
function flowSlide(): string {
  const cases = JSON.parse(
    readFileSync(
      join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/flow/cases.json"),
      "utf-8",
    ),
  ) as { name: string; part: string }[];
  return cases.find((testCase) => testCase.name === "a_slide_part_reads_the_same")!.part;
}

test("a slide's flow follows its body and precedes its notes", async () => {
  const raw = replacePart(pptxBytes({ notes: ["メモ"] }), "ppt/slides/slide1.xml", flowSlide());
  const document = await new PptxConnector().read(await write("deck.pptx", raw));
  expect(document.text).toBe(
    "申請\n\n承認\n\n| Step | Next step |\n| --- | --- |\n| 申請 | 承認 |\n\nメモ",
  );
  expect(document.locators.map((entry) => [entry.paragraph, entry.locator.kind])).toEqual([
    [0, "slide"],
    [1, "slide"],
    [2, "slide"],
    [3, "speaker_notes"],
  ]);
  expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
    ["partial_extraction", "1 of 2 line(s) on slide 1 not read as flow steps"],
  ]);
});

test("with flows off, no flow is read and no line counted", async () => {
  const raw = replacePart(pptxBytes(), "ppt/slides/slide1.xml", flowSlide());
  const document = await new PptxConnector({ extractFlows: false }).read(
    await write("deck.pptx", raw),
  );
  expect(document.text).toBe("申請\n\n承認");
  expect(document.diagnostics).toEqual([]);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    await new PptxConnector().parseOptionsDigest(),
  );
});

// sld, cSld, spTree, the groups, then sp/txBody/a:p/a:r/a:t: groups + 8 deep.
function nestedGroups(groups: number): string {
  let opened = "";
  for (let level = 0; level < groups; level += 1) {
    opened +=
      `<p:grpSp><p:nvGrpSpPr><p:cNvPr id="${1000 + level}" name="g"/><p:cNvGrpSpPr/><p:nvPr/>` +
      "</p:nvGrpSpPr><p:grpSpPr/>";
  }
  const shape =
    '<p:sp><p:nvSpPr><p:cNvPr id="999" name="s"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/>' +
    "<p:txBody><a:bodyPr/><a:p><a:r><a:t>deep text</a:t></a:r></a:p></p:txBody></p:sp>";
  return opened + shape + "</p:grpSp>".repeat(groups);
}

test.each([
  [248, true],
  [249, false],
])("a slide reads 256 elements deep and is corrupt at 257 (%i groups, #1164)", async (groups, reads) => {
  const raw = pptxBytes({ bodies: ["Body."] });
  const slide = new TextDecoder().decode(unzipSync(raw)["ppt/slides/slide1.xml"]);
  const deep = slide.replace("</p:spTree>", `${nestedGroups(groups)}</p:spTree>`);
  const path = await write("deck.pptx", replacePart(raw, "ppt/slides/slide1.xml", deep));
  const document = await new PptxConnector().read(path);

  if (reads) {
    expect(document.text.endsWith("deep text")).toBe(true);
    expect(document.diagnostics).toEqual([]);
  } else {
    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(["corrupt"]);
  }
});

function helloDeck(): Uint8Array {
  const presentation = blankPresentation();
  addBody(addTitleSlide(presentation, null), ["hello"]);
  return saveBytes(presentation);
}

// Issue #1171: every part the connector parses passes the gate both
// languages share; the Python twin pins the same rewrites.
test.each([
  ["ppt/presentation.xml", "shift_jis", 'declares encoding "Shift_JIS"'],
  ["ppt/_rels/presentation.xml.rels", "utf8_name", 'declares encoding "utf8"'],
  ["ppt/slides/slide1.xml", "dtd_entity", "declares a DTD"],
  ["[Content_Types].xml", "control_char", "holds U+0001, which XML does not allow"],
  ["docProps/core.xml", "utf16_over_utf8", 'declares encoding "UTF-16" but is UTF-8'],
  ["ppt/slides/slide1.xml", "invalid_utf8", "holds bytes UTF-8 cannot decode"],
])("%s rewritten by %s fails the shared XML gate (#1171)", async (part, rewrite, error) => {
  const raw = rewritten(helloDeck(), part, rewrite);
  const document = await new PptxConnector().read(await write("gate.pptx", raw));

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
    ["corrupt", `Error: malformed XML in ${part}: ${error}`],
  ]);
});

test("a BOM-less UTF-16 slide opening with its declaration reads (#1171)", async () => {
  const raw = rewritten(helloDeck(), "ppt/slides/slide1.xml", "utf16_without_bom");
  const document = await new PptxConnector().read(await write("gate.pptx", raw));

  expect(document.text).toBe("hello");
  expect(document.diagnostics).toEqual([]);
});

test("a part loaded under an Id a later relationship reuses fails the shared XML gate (#1171)", async () => {
  const raw = withShadowedCoreProperties(helloDeck(), "utf8_name");
  const document = await new PptxConnector().read(await write("gate.pptx", raw));

  expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
    ["corrupt", 'Error: malformed XML in docProps/shadowed.xml: declares encoding "utf8"'],
  ]);
});

describe("a chart part under a type python-pptx does not register (#1171)", () => {
  // python-pptx loads it as a plain part yet parses its bytes as a chart;
  // the Python twin pins the same two decks.
  function chartDeck(): Uint8Array {
    const presentation = blankPresentation();
    addChart(addTitleSlide(presentation, null));
    const entries = unzipSync(saveBytes(presentation));
    const types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    const pattern = /(<Override\s+PartName="\/ppt\/charts\/chart1\.xml"\s+ContentType=)\s*"[^"]*"/;
    expect(types).toMatch(pattern);
    entries["[Content_Types].xml"] = strToU8(types.replace(pattern, '$1"application/xml"'));
    return zipSync(entries);
  }

  test("still reads", async () => {
    const document = await new PptxConnector().read(await write("plain.pptx", chartDeck()));

    expect(document.text).toBe("| | Series 1 |\n| a | 1 |\n| b | 2 |");
    expect(document.diagnostics).toEqual([]);
  });

  // Issue #1178: XML that is not well-formed fails the deck (ADR 0059
  // §2.7), as python-pptx's own parse does for a registered chart.
  test.each([
    ["not well-formed", "<"],
    ["nested past the depth cap", "<a>".repeat(300) + "</a>".repeat(300)],
  ])("is corrupt when %s", async (_label, body) => {
    const raw = replacePart(chartDeck(), "ppt/charts/chart1.xml", body);
    const document = await new PptxConnector().read(await write("malformed.pptx", raw));

    expect(document.text).toBe("");
    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(["corrupt"]);
  });

  test("fails the shared XML gate", async () => {
    const raw = rewritten(chartDeck(), "ppt/charts/chart1.xml", "utf8_name");
    const document = await new PptxConnector().read(await write("gate.pptx", raw));

    expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
      ["corrupt", 'Error: malformed XML in ppt/charts/chart1.xml: declares encoding "utf8"'],
    ]);
  });
});

describe("shapes inside mc:AlternateContent (issue #1307)", () => {
  // The Python twin has the same cases.
  test.each([
    [
      "a choice and a fallback",
      alternateContent([textShape("Shown.", 9101)], textShape("Not shown.", 9101)),
      "Body.\n\nShown.",
    ],
    [
      "two choices",
      alternateContent([textShape("First.", 9101), textShape("Second.", 9101)]),
      "Body.\n\nFirst.",
    ],
    [
      "no choice",
      alternateContent([], textShape("Only a fallback.", 9101)) +
        alternateContent([]) +
        textShape("After.", 9102),
      "Body.\n\nOnly a fallback.\n\nAfter.",
    ],
    [
      "ink, as PowerPoint writes it",
      alternateContent(
        [
          '<p:contentPart xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/' +
            'relationships" r:id="rId99"/>',
        ],
        textShape("A picture of the ink.", 9190),
      ) + textShape("After.", 9191),
      "Body.\n\nAfter.",
    ],
    [
      "ink right in the shape tree",
      '<p:contentPart xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/' +
        'relationships" r:id="rId99"/>' +
        textShape("After.", 9191),
      "Body.\n\nAfter.",
    ],
    [
      "inside a group",
      groupOf(
        textShape("First in the group.", 9111) +
          alternateContent([textShape("Shown in the group.", 9112)], textShape("Not shown.", 9112)),
        9110,
      ),
      "Body.\n\nFirst in the group.\n\nShown in the group.",
    ],
    [
      "around a group that holds another",
      alternateContent(
        [groupOf(alternateContent([textShape("Grouped.", 9121)]), 9120)],
        groupOf(textShape("Not shown.", 9121), 9120),
      ),
      "Body.\n\nGrouped.",
    ],
    [
      "one right inside another",
      alternateContent(
        [
          alternateContent([textShape("Inner choice.", 9131)], textShape("Inner fallback.", 9131)) +
            textShape("Beside it.", 9132),
        ],
        textShape("Outer fallback.", 9131),
      ),
      "Body.\n\nInner choice.\n\nBeside it.",
    ],
  ])("%s is read from the shown alternative", async (_name, shapes, text) => {
    const raw = withShapes(pptxBytes({ bodies: ["Body."] }), shapes);
    const document = await new PptxConnector().read(await write("deck.pptx", raw));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(text);
    expect(new Set(document.locators.map((entry) => JSON.stringify(entry.locator)))).toEqual(
      new Set([JSON.stringify({ kind: "slide", value: "1" })]),
    );
  });

  test("a title inside alternate content names its slide", async () => {
    const title = textShape("Wrapped title", 9150, '<p:ph type="title"/>');
    const raw = withShapes(pptxBytes({ bodies: ["Body."] }), alternateContent([title], title));
    const document = await new PptxConnector().read(await write("deck.pptx", raw));

    expect(document.text).toBe("Body.\n\nWrapped title");
    expect(document.sections.map((entry) => [entry.paragraph, entry.section])).toEqual([
      [1, "Wrapped title"],
    ]);
    expect(document.metadata.title).toBe("Wrapped title");
  });

  test.each([
    ["a table", { table: [["a", "b"], ["c", "d"]] }],
    ["a chart", { chart: true }],
  ])("%s frame inside alternate content reads as it does outside", async (_name, deck) => {
    const plain = pptxBytes({ bodies: ["Body."], ...deck });
    const wrapped = withWrappedInAlternateContent(
      plain,
      "ppt/slides/slide1.xml",
      /<p:graphicFrame>.*<\/p:graphicFrame>/s,
      textShape("A picture of it.", 9160),
    );
    const expected = await new PptxConnector().read(await write("plain.pptx", plain));
    const document = await new PptxConnector().read(await write("wrapped.pptx", wrapped));

    expect(expected.text.split("\n\n")).toHaveLength(2);
    expect(document.text).toBe(expected.text);
    expect(document.diagnostics).toEqual([]);
  });

  test("notes inside alternate content are read", async () => {
    const plain = pptxBytes({ bodies: ["Body."], notes: ["Say this.", "Then that."] });
    const wrapped = withWrappedInAlternateContent(
      plain,
      "ppt/notesSlides/notesSlide1.xml",
      /<p:sp>.*<\/p:sp>/s,
    );
    const document = await new PptxConnector().read(await write("wrapped.pptx", wrapped));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("Body.\n\nSay this.\n\nThen that.");
    expect(document.locators.map((entry) => [entry.paragraph, entry.locator])).toEqual([
      [0, { kind: "slide", value: "1" }],
      [1, { kind: "speaker_notes", value: "1" }],
      [2, { kind: "speaker_notes", value: "1" }],
    ]);
  });

  test("alternate content outside a shape tree is left as it is", async () => {
    const paragraph = "<a:p><a:r><a:t>Unseen.</a:t></a:r></a:p>";
    const shape = textShape("Shape.", 9170).replace(
      "</p:txBody>",
      `${alternateContent([paragraph], paragraph)}</p:txBody>`,
    );
    const raw = withShapes(pptxBytes({ bodies: ["Body."] }), shape);
    const document = await new PptxConnector().read(await write("deck.pptx", raw));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("Body.\n\nShape.");
  });

  test.each([
    ["in the slide's shape tree", (group: string) => group, []],
    [
      "in a group the shape walk never enters",
      (group: string) => `<p:extLst><p:ext uri="urn:example">${group}</p:ext></p:extLst>`,
      [
        "partial_extraction: SmartArt diagram content is present but not extracted by this connector",
      ],
    ],
  ])(
    "a marker is left out only in an alternative the walk does not show: %s",
    async (_name, around, messages) => {
      const group = groupOf(alternateContent([""], smartartFrame()), 9180);
      const raw = withShapes(pptxBytes({ bodies: ["Body."] }), around(group));
      const document = await new PptxConnector().read(await write("deck.pptx", raw));

      expect(document.text).toBe("Body.");
      expect(document.diagnostics.map((d) => `${d.code}: ${d.message}`)).toEqual(messages);
    },
  );

  test("a marker in alternate content but in no alternative is named", async () => {
    const outside = alternateContent([textShape("Shown.", 9185)]).replace(
      "</mc:AlternateContent>",
      `${smartartFrame()}</mc:AlternateContent>`,
    );
    const raw = withShapes(pptxBytes({ bodies: ["Body."] }), outside);
    const document = await new PptxConnector().read(await write("deck.pptx", raw));

    expect(document.text).toBe("Body.\n\nShown.");
    expect(document.diagnostics.map((d) => `${d.code}: ${d.message}`)).toEqual([
      "partial_extraction: SmartArt diagram content is present but not extracted by this connector",
    ]);
  });

  test("many alternate contents, deep and wide, are each read once", async () => {
    let deep = textShape("Deep.", 9300);
    for (let level = 0; level < 60; level += 1) {
      deep = alternateContent([groupOf(deep, 9200 + level)], textShape("Not shown.", 9300));
    }
    const wide = Array.from({ length: 2_000 }, (_, number) =>
      alternateContent(
        [alternateContent([textShape(`Shape ${number}.`, 10_000 + number)])],
        textShape("Not shown.", 10_000 + number),
      ),
    ).join("");
    const notShown = alternateContent(
      [textShape("Shown.", 9400)],
      groupOf(alternateContent([textShape("Not shown.", 9401)]).repeat(2_000), 9402),
    );
    const raw = withShapes(pptxBytes({ bodies: ["Body."] }), deep + wide + notShown);
    const document = await new PptxConnector().read(await write("deck.pptx", raw));

    expect(document.diagnostics).toEqual([]);
    expect(document.text.split("\n\n")).toEqual([
      "Body.",
      "Deep.",
      ...Array.from({ length: 2_000 }, (_, number) => `Shape ${number}.`),
      "Shown.",
    ]);
  });
});
