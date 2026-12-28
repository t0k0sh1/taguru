/** DocxConnector — the .docx connector (ADR 0007 §7/§8, issue #350;
 * TypeScript parity: issue #415). */

import { mkdtemp, open, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { strToU8, unzipSync, zipSync } from "fflate";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { MAX_PASSAGE_BYTES, splitParagraphs } from "../../src/extract.js";
import { DocxConnector } from "../../src/ingest-connectors/docx.js";
import {
  alternateContent,
  anchorLink,
  cellOf,
  commentReferencePara,
  complexFieldLink,
  contentControl,
  corruptDocx,
  docxBytes,
  encryptedDocx,
  endnoteReferencePara,
  externalLink,
  footnoteReferencePara,
  heading,
  outlineHeading,
  para,
  paraOf,
  realWordStyles,
  rowOf,
  ruby,
  runs,
  table,
  tableFrom,
  tableOf,
  tableWithNestedCell,
  tableWithNestedCells,
  textboxPara,
  trackedDeletion,
  withRelocatedParts,
  withRewrittenPrefixes,
  wrapped,
} from "../docx.js";
import { GATE_REWRITES, rewritten, withMember, withShadowedCoreProperties } from "../xml-gate.js";

let dir: string;

beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "docx-connector-"));
});

afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

async function write(name: string, data: Uint8Array): Promise<string> {
  const path = join(dir, name);
  await writeFile(path, data);
  return path;
}

test("headings and paragraphs are kept and sections are breadcrumbs", async () => {
  const body =
    heading("Title Heading", 1) +
    para("Body para one.") +
    heading("Sub Heading", 2) +
    para("Body para two.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe(
    "Title Heading\n\nBody para one.\n\nSub Heading\n\nBody para two.",
  );
  expect(
    document.sections.map((entry) => [entry.paragraph, entry.section]),
  ).toEqual([
    [0, "Title Heading"],
    [2, "Title Heading > Sub Heading"],
  ]);
  // An ordinary heading/body paragraph never carries a locator — only a
  // table does (§7.2's one-locator-per-paragraph budget is spent there).
  expect(document.locators).toEqual([]);
});

test("outline level fallback recognizes a non-heading named style", async () => {
  const body = outlineHeading("Localized Heading", 2) + para("Body.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(
    document.sections.map((entry) => [entry.paragraph, entry.section]),
  ).toEqual([[0, "Localized Heading"]]);
});

test("outline level 9 is body text, not a heading", async () => {
  // ECMA-376: `w:outlineLvl` value 9 explicitly means "no outline level".
  // `outlineHeading(text, 10)` emits `w:val="9"` (the helper is 1-based).
  const body = outlineHeading("Plain body paragraph", 10) + para("Body.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.sections).toEqual([]);
});

test("table becomes one paragraph with a table locator", async () => {
  const body =
    para("Intro") +
    table([
      ["A1", "B1"],
      ["A2", "B2"],
    ]) +
    para("Outro");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toBe("Intro\n\n| A1 | B1 |\n| A2 | B2 |\n\nOutro");
  expect(
    document.locators.map((entry) => [entry.paragraph, entry.locator]),
  ).toEqual([[1, { kind: "table", value: "1" }]]);
});

test("nested table gets its own paragraph and dotted locator", async () => {
  const body =
    para("Intro") +
    tableWithNestedCell(
      [
        ["A1", "B1"],
        ["A2", "B2"],
      ],
      { at: [1, 0], nestedRows: [["N1", "N2"]] },
    ) +
    para("Outro");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(
    document.locators.map((entry) => [entry.paragraph, entry.locator]),
  ).toEqual([
    [1, { kind: "table", value: "1" }],
    [2, { kind: "table", value: "1.1" }],
  ]);
});

test("nested tables in different cells of the same parent get distinct locators", async () => {
  // Regression for a numbering bug: a nested table's ordinal must count
  // across every cell of its parent table, not reset to 1 for each cell —
  // otherwise two distinct nested tables can end up sharing one locator
  // value, which would let a citation resolve to the wrong table.
  const body =
    para("Intro") +
    tableWithNestedCells(
      [
        ["", "B1"],
        ["A2", ""],
      ],
      {
        nested: new Map([
          ["0,0", [["NA1"]]],
          ["1,1", [["NB1"]]],
        ]),
      },
    );
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  const values = document.locators.map((entry) => entry.locator.value);
  expect(new Set(values).size).toBe(values.length);
  expect(values).toEqual(["1", "1.1", "1.2"]);
});

test("multiple top-level tables are numbered in document order", async () => {
  const body = table([["A"]]) + para("Between") + table([["B"]]);
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.locators.map((entry) => entry.locator.value)).toEqual([
    "1",
    "2",
  ]);
});

test("built text resplits into exactly the paragraphs the locators and sections index", async () => {
  // The invariant this connector's correctness rests on: re-running the
  // server's own paragraph splitter over `text` must yield exactly as
  // many paragraphs as there are, with locator/section indices still
  // pointing at the right one.
  const body =
    heading("Title", 1) +
    para("Body one.") +
    table([
      ["A1", "B1"],
      ["A2", "B2"],
    ]) +
    para("Body two.\nsecond line.") +
    heading("Next", 2) +
    para("Body three.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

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

// Adapted from the Python twin's `test_real_python_docx_writer_output_
// round_trips`: there is no TypeScript OOXML *writer* library to build a
// genuine round-trip fixture from (see tests/docx.ts's own
// `realWordStyles` doc comment), so this proves the one real-Word detail
// that test actually exercised — the lowercase, space-separated
// `heading N` style-name convention a genuine Word/python-docx install
// writes — using a hand-built fixture instead of a real writer's output.
test("real Word style naming convention (lowercase 'heading N') is recognized", async () => {
  const body =
    heading("Real Word Heading", 1) +
    para("Real Word body paragraph.") +
    table([["X1", "Y1"]]);
  const path = await write(
    "real.docx",
    docxBytes(body, { stylesXml: realWordStyles() }),
  );
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics).toEqual([]);
  expect(document.text).toContain("Real Word Heading");
  expect(document.text).toContain("Real Word body paragraph.");
  expect(document.text).toContain("| X1 | Y1 |");
  expect(
    document.sections.map((entry) => [entry.paragraph, entry.section]),
  ).toEqual([[0, "Real Word Heading"]]);
  expect(document.locators.map((entry) => entry.locator)).toEqual([
    { kind: "table", value: "1" },
  ]);
});

test.each([
  [() => footnoteReferencePara("See note."), "footnote"],
  [() => endnoteReferencePara("See note."), "endnote"],
  [() => commentReferencePara("Commented."), "comment"],
  [() => textboxPara("Box text"), "text box"],
])(
  "unreachable content is named partial_extraction (%#: %s)",
  async (builder, expectedKind) => {
    const body = para("Intro") + (builder as () => string)();
    const path = await write("doc.docx", docxBytes(body));
    const document = await new DocxConnector().read(path);

    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
      "partial_extraction",
    ]);
    expect(document.diagnostics[0]!.message).toContain(expectedKind);
  },
);

describe("parts written with other namespace prefixes (issue #1119)", () => {
  // Elements and attributes match by namespace, not by the prefix a part
  // is written with, as the Python twin's python-docx matches them.
  function document(): Uint8Array {
    return docxBytes(
      heading("Intro", 1) +
        para("hello") +
        outlineHeading("Out", 2) +
        para("styled", { style: "Heading2" }) +
        table([
          ["a", "b"],
          ["c", ""],
        ]) +
        tableWithNestedCell([["x", "y"]], { at: [0, 1], nestedRows: [["n1", "n2"]] }),
      { title: "Doc" },
    );
  }

  test("a document reads the same as the one with the usual prefixes", async () => {
    const usual = await new DocxConnector().read(await write("usual.docx", document()));
    const read = await new DocxConnector().read(
      await write("rewritten.docx", withRewrittenPrefixes(document())),
    );

    expect(read.text).toBe(
      "Intro\n\nhello\n\nOut\n\nstyled\n\n| a | b |\n| c | |\n\n| x | |\n\n| n1 | n2 |",
    );
    expect(read.metadata.title).toBe("Doc");
    expect(read.sections.map((entry) => [entry.paragraph, entry.section])).toEqual([
      [0, "Intro"],
      [2, "Intro > Out"],
      [3, "Intro > styled"],
    ]);
    expect(read.locators.map((entry) => [entry.paragraph, entry.locator.value])).toEqual([
      [4, "1"],
      [5, "2"],
      [6, "2.1"],
    ]);
    expect(read.diagnostics).toEqual([]);
    expect(read.text).toBe(usual.text);
    expect(read.sections).toEqual(usual.sections);
    expect(read.locators).toEqual(usual.locators);
  });

  test("an unbound prefix makes the document corrupt", async () => {
    // lxml refuses such a part, so the Python twin fails it the same way.
    const entries = unzipSync(docxBytes(para("x")));
    entries["word/document.xml"] = strToU8(
      '<?xml version="1.0"?><w:document><w:body><w:p><w:r><w:t>x</w:t>' +
        "</w:r></w:p></w:body></w:document>",
    );
    const path = await write("unbound.docx", zipSync(entries));
    const read = await new DocxConnector().read(path);

    expect(read.text).toBe("");
    expect(read.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(["corrupt"]);
    expect(read.diagnostics[0]!.message).toContain('namespace prefix "w" is not bound');
  });

  test.each([
    ["&#26376;&#x6708;", "月月"],
    ["&#x1F600; &#65;", "😀 A"],
    // Decoded once, as the Python twin decodes it: the escaped `&` stays.
    ["&amp;#26376; &#38;lt;", "&#26376; &lt;"],
    ["&#38;amp; &#x26;amp;", "&amp; &amp;"],
    [`&#x${"0".repeat(40)}41;`, "A"],
  ])("character references %s read as the text they stand for (#1152)", async (written, text) => {
    const entries = unzipSync(docxBytes(para("hello")));
    const xml = new TextDecoder().decode(entries["word/document.xml"]);
    entries["word/document.xml"] = strToU8(xml.replace(">hello<", `>${written}<`));
    const read = await new DocxConnector().read(await write("refs.docx", zipSync(entries)));

    expect(read.text).toBe(text);
    expect(read.diagnostics).toEqual([]);
  });

  test.each([
    ["&nbsp;", "undefined entity &nbsp;"],
    ["&foo;", "undefined entity &foo;"],
    ["&#0;", "reference to invalid character &#0;"],
    ["&#xD800;", "reference to invalid character &#xD800;"],
    ["&#x110000;", "reference to invalid character &#x110000;"],
  ])("a reference XML forbids (%s) makes the document corrupt (#1152)", async (written, error) => {
    // lxml refuses such a part, so the Python twin fails it the same way.
    const entries = unzipSync(docxBytes(para("hello")));
    const xml = new TextDecoder().decode(entries["word/document.xml"]);
    entries["word/document.xml"] = strToU8(xml.replace(">hello<", `>${written}<`));
    const read = await new DocxConnector().read(await write("refs.docx", zipSync(entries)));

    expect(read.text).toBe("");
    expect(read.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
      ["corrupt", `Error: malformed XML in word/document.xml: ${error}`],
    ]);
  });

  test("a reference inside a CDATA section or a comment is not read as one (#1152)", async () => {
    const entries = unzipSync(docxBytes(para("hello")));
    const xml = new TextDecoder().decode(entries["word/document.xml"]);
    entries["word/document.xml"] = strToU8(
      xml
        .replace(">hello<", "><![CDATA[&nbsp;&#0;]]>&#26376;<")
        .replace("<w:body>", "<w:body><!-- &nbsp; -->"),
    );
    const read = await new DocxConnector().read(await write("refs.docx", zipSync(entries)));

    expect(read.text).toBe("&nbsp;&#0;月");
    expect(read.diagnostics).toEqual([]);
  });

  test.each([
    [
      "an ISO Strict namespace",
      (xml: string) =>
        xml.replace(
          "http://schemas.openxmlformats.org/wordprocessingml/2006/main",
          "http://purl.oclc.org/ooxml/wordprocessingml/main",
        ),
    ],
    ["no body", (xml: string) => xml.replace("<w:body>", "").replace("</w:body>", "")],
    ["another root", (xml: string) => xml.replaceAll("w:document", "w:documentX")],
  ])("a document part with %s is corrupt, not empty", async (_label, change) => {
    // python-docx finds no body to walk, so the Python twin fails it the
    // same way.
    const entries = unzipSync(docxBytes(para("hello")));
    const xml = new TextDecoder().decode(entries["word/document.xml"]);
    entries["word/document.xml"] = strToU8(change(xml));
    const read = await new DocxConnector().read(await write("doc.docx", zipSync(entries)));

    expect(read.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(["corrupt"]);
    expect(read.diagnostics[0]!.message).toContain("has no w:document/w:body root element");
  });
});

test("content the walk cannot reach is named under other prefixes too (issue #1122)", async () => {
  // Markers are found by namespace, so a document written with other
  // prefixes names the same content as one with the usual prefixes.
  const raw = docxBytes(
    footnoteReferencePara("a") +
      endnoteReferencePara("b") +
      commentReferencePara("c") +
      textboxPara("d"),
  );
  const usual = await new DocxConnector().read(await write("usual.docx", raw));
  const rewritten = await new DocxConnector().read(
    await write("rewritten.docx", withRewrittenPrefixes(raw)),
  );

  expect(usual.diagnostics.map((diagnostic) => diagnostic.message)).toEqual([
    "footnote, endnote, comment, text box content is present but not extracted by this connector",
  ]);
  expect(rewritten.diagnostics.map((diagnostic) => diagnostic.message)).toEqual(
    usual.diagnostics.map((diagnostic) => diagnostic.message),
  );
});

test("corrupt docx variants are reported as corrupt", async () => {
  for (const kind of ["not_zip", "missing_part", "malformed_xml"] as const) {
    const path = await write(`broken-${kind}.docx`, corruptDocx(kind));
    const document = await new DocxConnector().read(path);

    expect(document.text).toBe("");
    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
      "corrupt",
    ]);
  }
});

test("encrypted docx is reported encrypted without being opened", async () => {
  const path = await write("enc.docx", encryptedDocx());
  const document = await new DocxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "encrypted",
  ]);
});

test("empty document is reported ocr_required", async () => {
  const path = await write("empty.docx", docxBytes(""));
  const document = await new DocxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "ocr_required",
  ]);
});

test("unsupported extension is reported without touching the filesystem", async () => {
  const path = await write("doc.doc", new TextEncoder().encode("whatever"));
  const document = await new DocxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unsupported_format",
  ]);
  // The extension mismatch is affirmative evidence the file isn't a DOCX
  // — content_type stays unclaimed rather than asserting a MIME type this
  // connector has no basis for.
  expect(document.metadata.contentType).toBeNull();
});

test("docm extension is also unsupported", async () => {
  const path = await write("doc.docm", docxBytes(para("x")));
  const document = await new DocxConnector().read(path);

  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unsupported_format",
  ]);
  expect(document.metadata.contentType).toBeNull();
});

test("other failure codes still claim the docx MIME type", async () => {
  // Unlike `unsupported_format`, every other failure below happens AFTER
  // the `.docx` extension already matched, so claiming the DOCX MIME type
  // is a reasonable inference from a trusted extension, not asserted
  // fact — kept unchanged by the `unsupported_format` case above.
  const document = await new DocxConnector().read(join(dir, "missing.docx"));

  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unreadable",
  ]);
  expect(document.metadata.contentType).toBe(
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
  );
});

test("oversized file is reported without parsing", async () => {
  const path = join(dir, "big.docx");
  const handle = await open(path, "w");
  await handle.write(new Uint8Array([0]), 0, 1, 1024);
  await handle.close();
  const document = await new DocxConnector({ maxFileBytes: 1023 }).read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

test("oversized extracted text is reported content_too_large", async () => {
  const hugeParagraph = "x".repeat(MAX_PASSAGE_BYTES + 1);
  const path = await write("huge.docx", docxBytes(para(hugeParagraph)));
  const document = await new DocxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

test("oversized source id is reported without reading the file", async () => {
  const longReference = "x".repeat(1025) + ".docx";
  const document = await new DocxConnector().read(longReference);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "source_id_too_long",
  ]);
});

test("missing file is reported unreadable", async () => {
  const document = await new DocxConnector().read(join(dir, "missing.docx"));

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "unreadable",
  ]);
});

test("supports matches only docx", () => {
  const connector = new DocxConnector();
  expect(connector.supports("a.docx")).toBe(true);
  expect(connector.supports("a.DOCX")).toBe(true);
  expect(connector.supports("a.doc")).toBe(false);
  expect(connector.supports("a.docm")).toBe(false);
  expect(connector.supports("a.txt")).toBe(false);
});

test("parser identity is stamped into the fingerprint", async () => {
  const path = await write("doc.docx", docxBytes(para("Body.")));
  const connector = new DocxConnector();
  const document = await connector.read(path);

  expect(document.fingerprintInputs.parser).toBe(connector.parser);
  expect(document.fingerprintInputs.parserVersion).toBe(
    connector.parserVersion,
  );
});

test("fingerprint hashes the raw bytes and the effective options", async () => {
  const data = docxBytes(para("Body."));
  const path = await write("doc.docx", data);

  const defaultDocument = await new DocxConnector().read(path);
  const expectedSha256 = Array.from(
    new Uint8Array(await crypto.subtle.digest("SHA-256", data as BufferSource)),
    (byte) => byte.toString(16).padStart(2, "0"),
  ).join("");
  expect(defaultDocument.fingerprintInputs.rawContentSha256).toBe(
    expectedSha256,
  );

  const otherDocument = await new DocxConnector({
    headingSeparator: " / ",
  }).read(path);
  expect(otherDocument.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
  // Changing an option never touches the raw-bytes hash — the two
  // fingerprint fields answer independent questions (ADR 0007 §5/§6.2).
  expect(otherDocument.fingerprintInputs.rawContentSha256).toBe(
    defaultDocument.fingerprintInputs.rawContentSha256,
  );
});

test("extractHeadings false keeps paragraph text but drops sections", async () => {
  const body = heading("Title", 1) + para("Body.");
  const path = await write("doc.docx", docxBytes(body));

  const defaultDocument = await new DocxConnector().read(path);
  const document = await new DocxConnector({ extractHeadings: false }).read(
    path,
  );

  expect(document.sections).toEqual([]);
  expect(document.text).toBe(defaultDocument.text);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

test("extractTables false keeps table text but drops the locator", async () => {
  const body = para("Intro") + table([["A1", "B1"]]);
  const path = await write("doc.docx", docxBytes(body));

  const defaultDocument = await new DocxConnector().read(path);
  const document = await new DocxConnector({ extractTables: false }).read(path);

  expect(document.locators).toEqual([]);
  expect(document.text).toBe(defaultDocument.text);
  expect(document.fingerprintInputs.parseOptionsDigest).not.toBe(
    defaultDocument.fingerprintInputs.parseOptionsDigest,
  );
});

test("metadata title prefers core properties over first heading", async () => {
  const body = heading("Heading Title", 1) + para("Body.");
  const path = await write(
    "doc.docx",
    docxBytes(body, { title: "Explicit Title" }),
  );
  const document = await new DocxConnector().read(path);

  expect(document.metadata.title).toBe("Explicit Title");
});

test("metadata title falls back to first heading", async () => {
  const body = heading("Heading Title", 1) + para("Body.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector().read(path);

  expect(document.metadata.title).toBe("Heading Title");
});

test("extractHeadings false does not derive the title from a heading", async () => {
  // Disabled heading extraction must mean "as if this document had no
  // headings" for title derivation too, not merely "no SectionEntry".
  const body = heading("Heading Title", 1) + para("Body.");
  const path = await write("doc.docx", docxBytes(body));
  const document = await new DocxConnector({ extractHeadings: false }).read(path);

  expect(document.metadata.title).toBeNull();
  // The body itself must still have been extracted — a null title from a
  // failed parse would satisfy the assertion above alone.
  expect(document.text).toContain("Body.");
  expect(document.text).toContain("Heading Title");
});

test("metadata content_type is the OOXML wordprocessing MIME type", async () => {
  const path = await write("doc.docx", docxBytes(para("Body.")));
  const document = await new DocxConnector().read(path);

  expect(document.metadata.contentType).toBe(
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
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
    const { DocxConnector: IsolatedDocxConnector } =
      await import("../../src/ingest-connectors/docx.js");
    const path = await write("doc.docx", docxBytes(para("Body.")));

    await expect(new IsolatedDocxConnector().read(path)).rejects.toThrow(
      /requires fast-xml-parser/,
    );
  });
});

test("a real zip bomb is refused content_too_large by measured inflation (issue #737)", async () => {
  // ~256 MiB of zeros deflates to well under the 64 MiB raw-file gate,
  // so only the bounded inflation (unzipWithinCap, capped at
  // MAX_DECOMPRESSED_BYTES = 256 MiB) can catch it — this drives the
  // real wiring end to end with an actual bomb, not a mocked unzip.
  const { zipSync } = await import("fflate");
  const inflated = new Uint8Array(256 * 1024 * 1024 + 1024);
  const bomb = zipSync({ "word/document.xml": inflated }, { level: 1 });
  const path = await write("bomb.docx", bomb);
  const document = await new DocxConnector().read(path);

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual([
    "content_too_large",
  ]);
});

test("numeric-looking paragraph and table text is kept verbatim", async () => {
  // fast-xml-parser turns "007" into 7 unless told not to; the Python
  // twin keeps the string.
  const path = await write(
    "doc.docx",
    docxBytes(para("007") + table([["1.0E+3", "0123"]])),
  );

  expect((await new DocxConnector().read(path)).text).toBe("007\n\n| 1.0E+3 | 0123 |");
});

describe("a part other than the document of another content type (issue #1140)", () => {
  // python-docx loads a part whose content type is not its own as a plain
  // part, with no styles or core properties to give. The Python twin pins
  // the same cases.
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
  const deck = (): Uint8Array =>
    docxBytes(heading("H", 1) + outlineHeading("O", 2) + para("hello"), { title: "T" });

  test("a styles part leaves only a paragraph's own outline level as a heading", async () => {
    const document = await new DocxConnector().read(
      await write("a.docx", retype(deck(), "/word/styles.xml")),
    );

    expect(document.text).toBe("H\n\nO\n\nhello");
    expect(document.sections.map((s) => s.section)).toEqual(["O"]);
    expect(document.metadata.title).toBe("T");
  });

  test("a core-properties part gives no core title", async () => {
    const document = await new DocxConnector().read(
      await write("a.docx", retype(deck(), "/docProps/core.xml")),
    );

    expect(document.metadata.title).toBe("H");
    expect(document.sections.map((s) => s.section)).toEqual(["H", "H > O"]);
  });

  // python-docx parses a part of any type it registers as XML, so a
  // broken one is corrupt even under the wrong one of those types, and
  // read past under a type it does not register.
  test.each<[string, string, string[]]>([
    ["core properties'", "application/vnd.openxmlformats-package.core-properties+xml", ["corrupt"]],
    ["an unregistered", "application/xml", []],
  ])("a broken styles part under %s type", async (_label, newType, codes) => {
    const document = await new DocxConnector().read(
      await write("a.docx", retype(deck(), "/word/styles.xml", { newType, broken: true })),
    );

    expect(document.diagnostics.map((d) => d.code)).toEqual(codes);
  });

  test("a styles part with no content type at all is corrupt", async () => {
    const entries = unzipSync(deck());
    const types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    const untyped = types
      .replace('PartName="/word/styles.xml"', 'PartName="/word/other.xml"')
      .replace('<Default Extension="xml" ContentType="application/xml"/>', "");
    expect(untyped).not.toContain('Extension="xml"');
    entries["[Content_Types].xml"] = strToU8(untyped);
    const document = await new DocxConnector().read(await write("a.docx", zipSync(entries)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });
});

describe("parts the connector never reads (issue #1141)", () => {
  // python-docx loads every part it can reach through relationships when
  // it opens the package, so a header it never reads still makes the file
  // corrupt when it is missing, untyped or broken. The Python twin pins
  // the same cases.
  const HEADER = "application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml";
  const HEADER_XML =
    '<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">' +
    "<w:p><w:r><w:t>h</w:t></w:r></w:p></w:hdr>";
  function withHeader({
    relType = "header",
    contentType = HEADER as string | null,
    xml = HEADER_XML as string | null,
    rels = null as string | null,
    xmlDefault = true,
  } = {}): Uint8Array {
    const entries = unzipSync(docxBytes(para("hello")));
    const text = (name: string): string => new TextDecoder().decode(entries[name]);
    entries["word/_rels/document.xml.rels"] = strToU8(
      text("word/_rels/document.xml.rels").replace(
        "</Relationships>",
        `<Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/${relType}" Target="header1.xml"/></Relationships>`,
      ),
    );
    let types = text("[Content_Types].xml");
    if (contentType !== null) {
      types = types.replace(
        "</Types>",
        `<Override PartName="/word/header1.xml" ContentType="${contentType}"/></Types>`,
      );
    }
    if (!xmlDefault) {
      types = types.replace('<Default Extension="xml" ContentType="application/xml"/>', "");
    }
    entries["[Content_Types].xml"] = strToU8(types);
    if (xml !== null) {
      entries["word/header1.xml"] = strToU8(xml);
    }
    if (rels !== null) {
      entries["word/_rels/header1.xml.rels"] = strToU8(rels);
    }
    return zipSync(entries);
  }

  test.each<[string, Parameters<typeof withHeader>[0], string[]]>([
    ["a well-formed, typed header reads", {}, []],
    ["an untyped header is corrupt", { contentType: null, xmlDefault: false }, ["corrupt"]],
    ["a broken header is corrupt", { xml: "<" }, ["corrupt"]],
    ["a broken part of a type python-docx never parses reads", { contentType: "application/xml", xml: "<" }, []],
    ["a broken part behind an image relationship reads", { relType: "image", xml: "<" }, []],
    ["a broken .rels of the header is corrupt", { rels: "<" }, ["corrupt"]],
    ["a relationship to a header the package lacks is corrupt", { xml: null }, ["corrupt"]],
  ])("%s", async (_label, options, codes) => {
    const document = await new DocxConnector().read(await write("a.docx", withHeader(options)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(codes);
  });

  // The document's relationships carry `rels`; `parts` are added to the
  // package, typed by `types` (part name to content type).
  function withRels(
    rels: string,
    parts: Record<string, Uint8Array>,
    types: Record<string, string>,
  ): Uint8Array {
    const entries = unzipSync(docxBytes(para("hello")));
    const text = (name: string): string => new TextDecoder().decode(entries[name]);
    entries["word/_rels/document.xml.rels"] = strToU8(
      text("word/_rels/document.xml.rels").replace("</Relationships>", `${rels}</Relationships>`),
    );
    const overrides = Object.entries(types)
      .map(([name, type]) => `<Override PartName="/${name}" ContentType="${type}"/>`)
      .join("");
    entries["[Content_Types].xml"] = strToU8(
      text("[Content_Types].xml").replace("</Types>", `${overrides}</Types>`),
    );
    Object.assign(entries, parts);
    return zipSync(entries);
  }
  const REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
  const FOOTER = "application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml";
  async function codes(raw: Uint8Array): Promise<string[]> {
    const document = await new DocxConnector().read(await write("a.docx", raw));
    return document.diagnostics.map((d) => d.code);
  }

  test("a relationship with no Type is still followed, as python-docx follows it", async () => {
    const rel = '<Relationship Id="rId9" Target="header1.xml"/>';
    const types = { "word/header1.xml": HEADER };

    expect(await codes(withRels(rel, { "word/header1.xml": strToU8(HEADER_XML) }, types))).toEqual([]);
    expect(await codes(withRels(rel, { "word/header1.xml": strToU8("<") }, types))).toEqual(["corrupt"]);
  });

  test("a relationship with no Target is corrupt", async () => {
    expect(await codes(withRels(`<Relationship Id="rId9" Type="${REL}/header"/>`, {}, {}))).toEqual([
      "corrupt",
    ]);
  });

  test("a part is checked under the first relationship that reaches it, depth first", async () => {
    // python-docx follows the header's own image relationship to
    // media/x.xml before the document's footer relationship to it, so the
    // broken part loads as an image and is never parsed.
    const raw = withRels(
      `<Relationship Id="rId8" Type="${REL}/header" Target="header1.xml"/>` +
        `<Relationship Id="rId9" Type="${REL}/footer" Target="media/x.xml"/>`,
      {
        "word/header1.xml": strToU8(HEADER_XML),
        "word/media/x.xml": strToU8("<"),
        "word/_rels/header1.xml.rels": strToU8(
          '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">' +
            `<Relationship Id="rId1" Type="${REL}/image" Target="media/x.xml"/></Relationships>`,
        ),
      },
      { "word/header1.xml": HEADER, "word/media/x.xml": FOOTER },
    );

    expect(await codes(raw)).toEqual([]);
  });

  test("a UTF-16 part with a byte order mark reads, as lxml reads it", async () => {
    const utf16 = new Uint8Array([0xff, 0xfe, ...new Uint8Array(new Uint16Array([...HEADER_XML].map((c) => c.charCodeAt(0))).buffer)]);
    const raw = withRels(
      `<Relationship Id="rId9" Type="${REL}/header" Target="header1.xml"/>`,
      { "word/header1.xml": utf16 },
      { "word/header1.xml": HEADER },
    );

    expect(await codes(raw)).toEqual([]);
  });
});

test("the parser version moved when character references began to be decoded", () => {
  // 1.1.0 changed the table row format and stopped coercing numeric text;
  // 1.2.0 reads a part written with another prefix (issue #1119); 1.3.0
  // names unread content under another prefix (issue #1122); 1.4.0 finds
  // the document, styles and core properties through the package's
  // relationships (issue #1125); 1.5.0 refuses a document part whose
  // content type is not a Word document's (issue #1129); 1.6.0 reads no
  // styles or core properties from a part of another type (issue #1140);
  // 1.7.0 checks the whole package as python-docx does on opening it
  // (issue #1141); 1.8.0 decodes numeric character references and refuses
  // the references XML forbids (issue #1152). A checkpoint recorded under
  // any of them must not skip re-reading the file.
  expect(new DocxConnector().parserVersion).toBe("1.14.0");
});

describe("hyperlinks (issue #1305)", () => {
  test.each([
    [
      "an external link between plain runs",
      paraOf(runs("Read ") + externalLink("the handbook") + runs(" first.")),
      "Read the handbook first.",
    ],
    [
      "a link to a bookmark between plain runs",
      paraOf(runs("Jump to ") + anchorLink("chapter two") + runs(".")),
      "Jump to chapter two.",
    ],
    [
      "a link of several runs",
      paraOf(externalLink("multi", "-run ", "link") + runs(" tail")),
      "multi-run link tail",
    ],
    [
      "two links among plain runs",
      paraOf(
        runs("a ") + externalLink("one") + runs(" b ") + anchorLink("two") + runs(" c"),
      ),
      "a one b two c",
    ],
    [
      "a paragraph that is only a link",
      para("Before.") + paraOf(externalLink("Only a link")) + para("After."),
      "Before.\n\nOnly a link\n\nAfter.",
    ],
    [
      "a link written as a complex field",
      paraOf(runs("See ") + complexFieldLink("the field link") + runs(" too.")),
      "See the field link too.",
    ],
  ])("%s gives its visible text in place", async (_name, body, text) => {
    const path = await write("doc.docx", docxBytes(body));
    const document = await new DocxConnector().read(path);

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(text);
  });

  test("a link in a table cell and in a nested table's cell is part of the cell", async () => {
    const nested = tableOf([[paraOf(anchorLink("inner link"))]]);
    const body = tableOf([
      [paraOf(runs("Guide")), paraOf(runs("see ") + externalLink("the page"))],
      [paraOf(runs("Nested")), nested + paraOf("")],
    ]);
    const path = await write("doc.docx", docxBytes(body));
    const document = await new DocxConnector().read(path);

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(
      "| Guide | see the page |\n| Nested | |\n\n| inner link |",
    );
    expect(
      document.locators.map((entry) => [entry.paragraph, entry.locator]),
    ).toEqual([
      [0, { kind: "table", value: "1" }],
      [1, { kind: "table", value: "1.1" }],
    ]);
  });

  test("a heading that is a link names its section and the document", async () => {
    const body =
      paraOf(externalLink("Linked ", "Heading"), { style: "Heading1" }) + para("Body.");
    const path = await write("doc.docx", docxBytes(body));
    const document = await new DocxConnector().read(path);

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("Linked Heading\n\nBody.");
    expect(
      document.sections.map((entry) => [entry.paragraph, entry.section]),
    ).toEqual([[0, "Linked Heading"]]);
    expect(document.metadata.title).toBe("Linked Heading");
  });
});

describe("parts off the usual paths (issue #1125)", () => {
  const deck = (): Uint8Array =>
    docxBytes(heading("H", 1) + para("hello") + footnoteReferencePara("x"), { title: "T" });

  test("are found through relationships, as python-docx finds them", async () => {
    // The Python twin pins the same output.
    const raw = deck();
    const usual = await new DocxConnector().read(await write("usual.docx", raw));
    const moved = await new DocxConnector().read(
      await write("moved.docx", withRelocatedParts(raw)),
    );

    expect(moved.text).toBe("H\n\nhello\n\nx");
    expect(moved.text).toBe(usual.text);
    expect(moved.metadata.title).toBe("T");
    expect(usual.metadata.title).toBe("T");
    expect(moved.sections.map((s) => s.section)).toEqual(["H"]);
    expect(usual.sections.map((s) => s.section)).toEqual(["H"]);
    expect(moved.diagnostics.map((d) => [d.code, d.message])).toEqual([
      ["partial_extraction", "footnote content is present but not extracted by this connector"],
    ]);
  });

  test("a package with no document relationship is corrupt", async () => {
    // The document part at `word/document.xml` is not read unless the
    // package relates to it. The Python twin has the same case.
    const entries = unzipSync(deck());
    const rels = new TextDecoder().decode(entries["_rels/.rels"]);
    const unrelated = rels.replace("relationships/officeDocument", "relationships/other");
    expect(unrelated).not.toBe(rels);
    entries["_rels/.rels"] = strToU8(unrelated);
    const document = await new DocxConnector().read(await write("a.docx", zipSync(entries)));

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });
});

describe("the document part's content type (issue #1129)", () => {
  // python-docx opens only a part whose content type, from
  // `[Content_Types].xml`, is WordprocessingML's document main type. The
  // Python twin pins the same cases.
  const WORD = "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml";
  const NO_OVERRIDE: [string, string] = ['PartName="/word/document.xml"', 'PartName="/word/other.xml"'];
  const XML_DEFAULT = '<Default Extension="xml" ContentType="application/xml"/>';
  function withContentTypes(raw: Uint8Array, replacements: [string, string][]): Uint8Array {
    const entries = unzipSync(raw);
    let types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    for (const [from, to] of replacements) {
      expect(types).toContain(from);
      types = types.replace(from, to);
    }
    entries["[Content_Types].xml"] = strToU8(types);
    return zipSync(entries);
  }
  async function read(replacements: [string, string][]) {
    const raw = withContentTypes(docxBytes(para("hello")), replacements);
    return new DocxConnector().read(await write("a.docx", raw));
  }

  test.each<[string, [string, string][]]>([
    ["a presentation's", [[WORD, "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml"]]],
    ["a macro-enabled document's", [[WORD, "application/vnd.ms-word.document.macroEnabled.main+xml"]]],
    ["a template's", [[WORD, "application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml"]]],
    ["no", [NO_OVERRIDE, ['Extension="xml"', 'Extension="xmlx"']]],
    ["an Override with no PartName beside the", [["</Types>", '<Override ContentType="a/b"/></Types>']]],
    ["a Default with no Extension beside the", [["</Types>", '<Default ContentType="a/b"/></Types>']]],
  ])("%s content type is corrupt", async (_label, replacements) => {
    const document = await read(replacements);

    expect(document.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
  });

  test.each<[string, [string, string][]]>([
    ["a part name in another case still matches its Override", [
      ['PartName="/word/document.xml"', 'PartName="/WORD/Document.XML"'],
    ]],
    ["the extension's Default types a part with no Override", [
      NO_OVERRIDE,
      [XML_DEFAULT, `<Default Extension="xml" ContentType="${WORD}"/>`],
    ]],
    ["another part's Override with no ContentType is let be", [
      ["</Types>", '<Override PartName="/x/y.xml"/></Types>'],
    ]],
  ])("%s", async (_label, replacements) => {
    const document = await read(replacements);

    expect(document.text).toBe("hello");
    expect(document.diagnostics).toEqual([]);
  });
});

test("empty edge cells keep their columns at the paragraph edges", async () => {
  // The paragraph's own edge trim used to eat an empty top-left cell's
  // separator (` | B1` became `| B1`, one cell short). Closing each row
  // with a pipe keeps every row's column count.
  const path = await write(
    "doc.docx",
    docxBytes(table([["", "B1"], ["A2", ""]])),
  );

  expect((await new DocxConnector().read(path)).text).toBe("| | B1 |\n| A2 | |");
});

// document, body, the custom XML wrappers, then w:p/w:r/w:t: wrappers + 5 deep.
test.each([
  [251, true],
  [252, false],
])("a body reads 256 elements deep and is corrupt at 257 (%i wrappers, #1164)", async (wrappers, reads) => {
  const body =
    para("shallow") +
    '<w:customXml w:element="x">'.repeat(wrappers) +
    para("deep") +
    "</w:customXml>".repeat(wrappers);
  const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

  if (reads) {
    expect(document.text).toBe("shallow\n\ndeep");
    expect(document.diagnostics).toEqual([]);
  } else {
    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(["corrupt"]);
  }
});

// Issue #1171: every part the connector parses passes the gate both
// languages share; the Python twin pins the same rewrites.
test.each([
  ["word/document.xml", "dtd_entity", "declares a DTD"],
  ["word/styles.xml", "shift_jis", 'declares encoding "Shift_JIS"'],
  ["[Content_Types].xml", "utf8_name", 'declares encoding "utf8"'],
  ["word/_rels/document.xml.rels", "control_char", "holds U+0001, which XML does not allow"],
  ["docProps/core.xml", "utf16_over_utf8", 'declares encoding "UTF-16" but is UTF-8'],
  ["word/document.xml", "invalid_utf8", "holds bytes UTF-8 cannot decode"],
])("%s rewritten by %s fails the shared XML gate (#1171)", async (part, rewrite, error) => {
  const raw = rewritten(docxBytes(para("hello")), part, rewrite);
  const document = await new DocxConnector().read(await write("gate.docx", raw));

  expect(document.text).toBe("");
  expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
    ["corrupt", `Error: malformed XML in ${part}: ${error}`],
  ]);
});

test("a BOM-less UTF-16 part opening with its declaration reads (#1171)", async () => {
  const raw = rewritten(docxBytes(para("hello")), "word/document.xml", "utf16_without_bom");
  const document = await new DocxConnector().read(await write("gate.docx", raw));

  expect(document.text).toBe("hello");
  expect(document.diagnostics).toEqual([]);
});

// ADR 0065 §6: the gate runs on exactly the parts the connector parses, the
// parts python-docx parses. The Python twin pins the same four packages.
describe("which parts pass the shared XML gate (#1171)", () => {
  test("the package relationships do", async () => {
    const raw = rewritten(docxBytes(para("hello")), "_rels/.rels", "shift_jis");
    const document = await new DocxConnector().read(await write("gate.docx", raw));

    expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
      ["corrupt", 'Error: malformed XML in _rels/.rels: declares encoding "Shift_JIS"'],
    ]);
  });

  test("a part under a type python-docx does not parse does not", async () => {
    const raw = docxBytes(heading("H", 1) + outlineHeading("O", 2) + para("hello"), { title: "T" });
    const entries = unzipSync(raw);
    const types = new TextDecoder().decode(entries["[Content_Types].xml"]);
    const pattern = /(<Override\s+PartName="\/word\/styles\.xml"\s+ContentType=)\s*"[^"]*"/;
    expect(types).toMatch(pattern);
    entries["[Content_Types].xml"] = strToU8(types.replace(pattern, '$1"application/xml"'));
    const document = await new DocxConnector().read(
      await write("gate.docx", rewritten(zipSync(entries), "word/styles.xml", "shift_jis")),
    );

    expect(document.text).toBe("H\n\nO\n\nhello");
    expect(document.diagnostics).toEqual([]);
  });

  test("a member nothing references does not", async () => {
    const unused = GATE_REWRITES.dtd_entity!('<?xml version="1.0"?><x>hello</x>');
    const raw = withMember(docxBytes(para("hello")), "extra/unused.xml", unused);
    const document = await new DocxConnector().read(await write("gate.docx", raw));

    expect(document.text).toBe("hello");
    expect(document.diagnostics).toEqual([]);
  });

  test.each([
    ["word/styles.xml", ["corrupt"]],
    ["WORD/STYLES.XML", []],
  ])("the member parsed by its exact name does (%s declares Shift_JIS)", async (bad, codes) => {
    let raw = docxBytes(para("hello"));
    const styles = new TextDecoder().decode(unzipSync(raw)["word/styles.xml"]);
    raw =
      bad === "word/styles.xml"
        ? withMember(rewritten(raw, "word/styles.xml", "shift_jis"), "WORD/STYLES.XML", strToU8(styles))
        : withMember(raw, "WORD/STYLES.XML", GATE_REWRITES.shift_jis!(styles));
    const document = await new DocxConnector().read(await write("gate.docx", raw));

    expect(document.diagnostics.map((diagnostic) => diagnostic.code)).toEqual(codes);
  });
});

test("a part loaded under an Id a later relationship reuses fails the shared XML gate (#1171)", async () => {
  const raw = withShadowedCoreProperties(docxBytes(para("hello")), "utf8_name");
  const document = await new DocxConnector().read(await write("gate.docx", raw));

  expect(document.diagnostics.map((diagnostic) => [diagnostic.code, diagnostic.message])).toEqual([
    ["corrupt", 'Error: malformed XML in docProps/shadowed.xml: declares encoding "utf8"'],
  ]);
});

describe("text inside wrappers (issue #1307)", () => {
  // The Python twin has the same cases.
  test.each([
    [
      "the document of issue 1307",
      paraOf(runs("Total: ") + wrapped("ins", runs("500 yen"))) +
        contentControl(para("Content control paragraph")) +
        paraOf(runs("See ") + wrapped("fldSimple", runs("Table 1"))),
      "Total: 500 yen\n\nContent control paragraph\n\nSee Table 1",
    ],
    [
      "a move is read at its destination only",
      paraOf(runs("A ") + wrapped("moveFrom", runs("moved ")) + runs("B")) +
        paraOf(wrapped("moveTo", runs("moved ")) + runs("C")),
      "A B\n\nmoved C",
    ],
    [
      "a tracked deletion is not read",
      paraOf(runs("Keep ") + trackedDeletion("gone ") + runs("this.")),
      "Keep this.",
    ],
    [
      "a deletion inside an insertion is not read",
      paraOf(wrapped("ins", trackedDeletion("typed, then deleted ")) + runs("stays")),
      "stays",
    ],
    [
      "a content control around runs",
      paraOf(runs("Name: ") + contentControl(runs("Alice Example")) + runs(".")),
      "Name: Alice Example.",
    ],
    [
      "a field inside a field, with a link",
      paraOf(
        wrapped("fldSimple", wrapped("fldSimple", runs("inner ")) + anchorLink("link")) +
          runs(" tail"),
      ),
      "inner link tail",
    ],
    [
      "a link inside an insertion",
      paraOf(anchorLink("old ") + wrapped("ins", anchorLink("new link"))),
      "old new link",
    ],
    [
      "an insertion inside a link",
      paraOf(
        '<w:hyperlink w:anchor="chapter_two">' +
          wrapped("ins", runs("new ")) +
          runs("old") +
          "</w:hyperlink>",
      ),
      "new old",
    ],
    [
      "a smart tag and custom XML around runs and around a paragraph",
      paraOf(wrapped("smartTag", runs("smart ")) + wrapped("customXml", runs("custom"))) +
        wrapped("customXml", para("custom block")),
      "smart custom\n\ncustom block",
    ],
    [
      "bidirectional runs",
      paraOf(wrapped("dir", runs("embedded ")) + wrapped("bdo", runs("overridden"))),
      "embedded overridden",
    ],
    [
      "wrappers inside one another",
      contentControl(
        paraOf(
          wrapped("ins", contentControl(runs("deep ")) + wrapped("fldSimple", runs("field"))),
        ),
      ),
      "deep field",
    ],
    [
      "alternate content gives its first choice",
      paraOf(runs("x ") + alternateContent(runs("choice"), runs("fallback"))) +
        alternateContent(para("choice paragraph"), para("fallback paragraph")),
      "x choice\n\nchoice paragraph",
    ],
    [
      "alternate content without a choice gives its fallback",
      paraOf(
        alternateContent(null, runs("only a fallback")) +
          alternateContent(null, null) +
          alternateContent(alternateContent(runs(" inner choice"), null), runs("unseen")),
      ),
      "only a fallback inner choice",
    ],
  ])("%s", async (_name, body, text) => {
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(text);
  });

  test("wrappers under another prefix are read too", async () => {
    const body =
      paraOf(runs("Total: ") + wrapped("ins", runs("500 yen"))) +
      contentControl(paraOf(wrapped("fldSimple", runs("Table 1"))));
    const document = await new DocxConnector().read(
      await write("doc.docx", withRewrittenPrefixes(docxBytes(body))),
    );

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("Total: 500 yen\n\nTable 1");
  });

  test("content controls around tables, rows and cells keep the table whole", async () => {
    const first = contentControl(
      tableFrom(
        rowOf(cellOf(para("h1")) + cellOf(para("h2"))) +
          contentControl(rowOf(cellOf(para("r1")) + contentControl(cellOf(para("r2"))))),
      ),
    );
    const nested = contentControl(tableOf([[para("inner")]]));
    const second = tableFrom(
      rowOf(cellOf(contentControl(para("c1")) + para("c1b")) + cellOf(nested + para(""))),
    );
    const document = await new DocxConnector().read(
      await write("doc.docx", docxBytes(first + para("between") + second)),
    );

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe(
      "| h1 | h2 |\n| r1 | r2 |\n\nbetween\n\n| c1\nc1b | |\n\n| inner |",
    );
    expect(
      document.locators.map((entry) => [entry.paragraph, entry.locator]),
    ).toEqual([
      [0, { kind: "table", value: "1" }],
      [2, { kind: "table", value: "2" }],
      [3, { kind: "table", value: "2.1" }],
    ]);
  });

  test("a heading inside a content control names its section and the document", async () => {
    const body =
      contentControl(
        paraOf(wrapped("ins", runs("Chapter ")) + runs("One"), { style: "Heading1" }),
      ) + para("Body.");
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe("Chapter One\n\nBody.");
    expect(document.sections.map((entry) => [entry.paragraph, entry.section])).toEqual([
      [0, "Chapter One"],
    ]);
    expect(document.metadata.title).toBe("Chapter One");
  });

  test("a text box in alternate content is named once and its text not read", async () => {
    const box = textboxPara("Boxed.");
    const inner = box.slice("<w:p><w:r>".length, -"</w:r></w:p>".length);
    expect(box).toBe(`<w:p><w:r>${inner}</w:r></w:p>`);
    const body = paraOf(runs("Anchor.") + `<w:r>${alternateContent(inner, inner)}</w:r>`);
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe("Anchor.");
    expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
      ["partial_extraction", "text box content is present but not extracted by this connector"],
    ]);
  });

  test.each([
    [
      "a ruby annotation",
      paraOf(ruby("漢字", "かんじ") + runs("を読む")),
      "を読む",
      "unrecognized markup",
    ],
    [
      "a run right under the body, after a footnote",
      footnoteReferencePara("Noted.") + wrapped("ins", runs("a run outside a paragraph")),
      "Noted.",
      "footnote, unrecognized markup",
    ],
    [
      "a paragraph right under a table",
      para("Kept.") + tableFrom(para("a paragraph right under a table")),
      "Kept.",
      "unrecognized markup",
    ],
    [
      "a run inside a run",
      paraOf(runs("Kept.") + `<w:r>${runs("a run inside a run")}</w:r>`),
      "Kept.",
      "unrecognized markup",
    ],
    [
      "unread text in the shown alternative",
      paraOf(runs("Kept.") + alternateContent(ruby("選", "えら"), runs("unseen"))),
      "Kept.",
      "unrecognized markup",
    ],
    [
      "a wrapper inside a run",
      paraOf(runs("Kept.") + `<w:r>${wrapped("ins", "<w:t>in a run</w:t>")}</w:r>`),
      "Kept.",
      "unrecognized markup",
    ],
    [
      "a paragraph in a content control but not in its content",
      para("Kept.") + `<w:sdt>${para("outside the content")}</w:sdt>`,
      "Kept.",
      "unrecognized markup",
    ],
    [
      "a run in alternate content but in no alternative",
      paraOf(
        runs("Kept.") +
          alternateContent(null, null).replace(
            "</mc:AlternateContent>",
            `${runs("in no alternative")}</mc:AlternateContent>`,
          ),
      ),
      "Kept.",
      "unrecognized markup",
    ],
  ])("text in markup the walk does not know is named: %s", async (_name, body, text, kinds) => {
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe(text);
    expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual([
      ["partial_extraction", `${kinds} content is present but not extracted by this connector`],
    ]);
  });

  test.each([
    [
      "unread text in the alternative that is not shown",
      paraOf(runs("Kept.") + alternateContent(runs(""), ruby("選", "えら"))),
    ],
    [
      "unread text in a move's origin",
      paraOf(runs("Kept.") + wrapped("moveFrom", ruby("選", "えら"))),
    ],
    [
      "markup the walk does not know that holds no text",
      paraOf(runs("Kept.") + ruby("", "")),
    ],
  ])("text a reader of the final document does not see is not named: %s", async (_name, body) => {
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe("Kept.");
    expect(document.diagnostics).toEqual([]);
  });

  test("a wrapper inside text is not read through", async () => {
    const body = paraOf(`<w:r><w:t>Pay 100${wrapped("ins", "")}0000</w:t></w:r>`);
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe("Pay 100");
    expect(document.diagnostics).toEqual([]);
  });

  test("a table row marked deleted is not read and one marked inserted is", async () => {
    const nested = tableOf([[para("in a deleted row")]]);
    const body = tableFrom(
      rowOf(cellOf(para("kept")) + cellOf(para("a"))) +
        rowOf(cellOf(para("gone")) + cellOf(nested + para("")), "del") +
        rowOf(cellOf(para("new")) + cellOf(tableOf([[para("inner")]]) + para("")), "ins"),
    );
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("| kept | a |\n| new | |\n\n| inner |");
    expect(document.locators.map((entry) => [entry.paragraph, entry.locator])).toEqual([
      [0, { kind: "table", value: "1" }],
      [1, { kind: "table", value: "1.1" }],
    ]);
  });

  test("properties inside a wrapper are not the row's or the paragraph's", async () => {
    const deletedMark = '<w:trPr><w:del w:id="1" w:author="a"/></w:trPr>';
    const headingStyle = '<w:pPr><w:pStyle w:val="Heading1"/></w:pPr>';
    const body =
      tableFrom(
        rowOf(cellOf(para("kept"))) +
          `<w:tr>${wrapped("ins", deletedMark)}${cellOf(para("also kept"))}</w:tr>`,
      ) + paraOf(wrapped("ins", headingStyle) + runs("Not a heading"));
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("| kept |\n| also kept |\n\nNot a heading");
    expect(document.sections).toEqual([]);
    expect(document.metadata.title).toBeNull();
  });

  test("a cell merged into a deleted row reads as itself", async () => {
    const merged = (text: string, merge: string): string =>
      `<w:tc><w:tcPr><w:vMerge${merge}/></w:tcPr>${para(text)}</w:tc>`;
    const body = tableFrom(
      rowOf(merged("deleted top", ' w:val="restart"'), "del") + rowOf(merged("below", "")),
    );
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.diagnostics).toEqual([]);
    expect(document.text).toBe("| below |");
  });

  test("a text element full of children is looked at once", async () => {
    const children = "<w:x/>t".repeat(20_000);
    const body = paraOf(
      runs("Kept.") +
        `<w:r><w:t>${children}</w:t></w:r>` +
        `<w:r><w:ruby><w:rubyBase><w:r><w:t>${children}</w:t></w:r></w:rubyBase></w:ruby></w:r>`,
    );
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.text).toBe("Kept.");
    expect(document.diagnostics).toEqual([]);
  });

  test("many wrappers, deep and wide, are each read once", async () => {
    const fields = wrapped("fldSimple", wrapped("ins", contentControl(runs("x")))).repeat(10_000);
    const deep =
      "<w:ins>".repeat(200) + runs(..."y".repeat(5_000)) + "</w:ins>".repeat(200);
    const blocks = Array.from({ length: 1_000 }, (_, number) =>
      contentControl(wrapped("customXml", contentControl(para(`block ${number}`)))),
    ).join("");
    const notShown = alternateContent(
      runs("shown"),
      wrapped("ins", runs("not shown")).repeat(10_000),
    );
    const body = paraOf(fields) + paraOf(deep) + paraOf(notShown) + blocks;
    const document = await new DocxConnector().read(await write("doc.docx", docxBytes(body)));

    expect(document.diagnostics).toEqual([]);
    expect(document.text.split("\n\n")).toEqual([
      "x".repeat(10_000),
      "y".repeat(5_000),
      "shown",
      ...Array.from({ length: 1_000 }, (_, number) => `block ${number}`),
    ]);
  });
});
