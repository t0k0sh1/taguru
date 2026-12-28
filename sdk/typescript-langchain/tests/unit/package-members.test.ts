/**
 * The Office connectors read the members a package's central directory
 * lists, as the Python twins do (issue #1306): never the members of an
 * archive embedded in it. The Python twin is
 * `tests/unit/test_package_members.py`.
 */
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { strToU8, zipSync } from "fflate";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { DocxConnector } from "../../src/ingest-connectors/docx.js";
import { PptxConnector } from "../../src/ingest-connectors/pptx.js";
import { XlsxConnector } from "../../src/ingest-connectors/xlsx.js";
import { docxBytes, para } from "../docx.js";
import { pptxBytes } from "../pptx.js";
import { bytes, DEFLATED, type Member, membersOf, STORED, zipBytes, type ZipOptions } from "../zip.js";

const WORKBOOK_PARTS = (
  JSON.parse(
    readFileSync(
      join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/xlsx/cases.json"),
      "utf-8",
    ),
  ) as { name: string; parts: Record<string, string> }[]
).find((testCase) => testCase.name === "a_blank_row_splits_a_sheet_into_two_blocks")!.parts;

function xlsxBytes(text: string): Uint8Array {
  return zipSync(
    Object.fromEntries(
      Object.entries(WORKBOOK_PARTS).map(([name, xml]) => [name, strToU8(xml.replace("りんご", text))]),
    ),
  );
}

interface Readable {
  read(path: string): Promise<{ text: string; diagnostics: readonly { code: string }[] }>;
}

const FORMATS: {
  format: string;
  build: (text: string) => Uint8Array;
  connector: () => Readable;
  embedded: string;
}[] = [
  {
    format: "docx",
    build: (text) => docxBytes(para(text)),
    connector: () => new DocxConnector(),
    embedded: "word/embeddings/embedded.docx",
  },
  {
    format: "pptx",
    build: (text) => pptxBytes({ bodies: [text] }),
    connector: () => new PptxConnector(),
    embedded: "ppt/embeddings/embedded.pptx",
  },
  {
    format: "xlsx",
    build: (text) => xlsxBytes(text),
    connector: () => new XlsxConnector(),
    embedded: "xl/embeddings/embedded.xlsx",
  },
];

describe.each(FORMATS)("a $format package", ({ format, build, connector, embedded }) => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "taguru-package-members-"));
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  async function read(raw: Uint8Array) {
    const path = join(dir, `file.${format}`);
    writeFileSync(path, raw);
    const document = await connector().read(path);
    return { text: document.text, codes: document.diagnostics.map((diagnostic) => diagnostic.code) };
  }

  const outer = build("OUTER DOCUMENT TEXT");
  const inner = build("INNER ATTACHMENT TEXT");
  const streamed = (): Member[] => membersOf(outer).map((member) => ({ ...member, streamed: true }));

  it.each([
    ["stored", STORED],
    ["deflated", DEFLATED],
  ])("is read, not the %s package embedded in it", async (_label, method) => {
    const plain = await read(outer);
    expect(plain.text).toContain("OUTER DOCUMENT TEXT");

    const withEmbedded = zipBytes([
      ...streamed(),
      { name: embedded, data: inner, method, streamed: true },
    ]);
    expect(await read(withEmbedded)).toEqual(plain);
  });

  it.each<[string, ZipOptions]>([
    ["a zip64 end record", { zip64: true }],
    ["a comment", { comment: bytes("made-up comment") }],
    ["data after the end record", { suffix: new Uint8Array(1000) }],
    ["data before the first member", { prefix: bytes("PK\u0003\u0004 a made-up stub") }],
  ])("reads the same with %s", async (_label, options) => {
    expect(await read(zipBytes(streamed(), options))).toEqual(await read(outer));
  });

  it("is read from the last of the members that share a name", async () => {
    expect(await read(zipBytes([...membersOf(inner), ...membersOf(outer)]))).toEqual(
      await read(outer),
    );
  });

  it.each<[string, (members: Member[]) => Member[]]>([
    ["a member that does not match its checksum", ([first, ...rest]) => [{ ...first!, crc: 1 }, ...rest]],
    ["an encrypted member", (members) => [...members, { name: "never/read.bin", flags: 1 }]],
    [
      "a member its local header names differently",
      (members) => [...members, { name: "never/read.bin", localName: bytes("other/name.bin") }],
    ],
    [
      "two entries for one local header",
      ([first, ...rest]) => [first!, ...rest, { ...first!, headerOffset: 0 }],
    ],
  ])("is corrupt with %s", async (_label, damage) => {
    expect(await read(zipBytes(damage(membersOf(outer))))).toEqual({ text: "", codes: ["corrupt"] });
  });
});

describe("an xlsx package whose member names differ only in case", () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "taguru-package-members-"));
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it("is read from the member the directory lists last", async () => {
    const strings = "xl/sharedStrings.xml";
    const stringsOf = (text: string): Member =>
      membersOf(xlsxBytes(text)).find((member) => member.name === strings)!;
    const archive = zipBytes([
      ...membersOf(xlsxBytes("LISTED LAST")).filter((member) => member.name !== strings),
      stringsOf("LISTED FIRST"),
      { ...stringsOf("LISTED SECOND"), name: strings.toUpperCase() },
      stringsOf("LISTED LAST"),
    ]);
    const path = join(dir, "book.xlsx");
    writeFileSync(path, archive);
    const document = await new XlsxConnector().read(path);
    expect(document.diagnostics).toEqual([]);
    expect(document.text).toContain("LISTED LAST");
    expect(document.text).not.toContain("LISTED SECOND");
  });
});
