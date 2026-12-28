/**
 * `structure.ts`'s bounded unzip — the decompression-bomb guard shared by
 * the DOCX/PPTX connectors. The central test: a zip whose HEADERS declare
 * tiny sizes while the deflate streams still expand past the cap must be
 * refused, because header sizes are attacker-forgeable (the exact bypass
 * the Python twin's `_structure.decompressed_size_within` closed).
 */

import { crc32 } from "node:zlib";

import { zipSync } from "fflate";
import { XMLParser } from "fast-xml-parser";
import { describe, expect, it } from "vitest";

import {
  bytes,
  DATA_DESCRIPTOR_FLAG,
  deflated,
  type Member,
  packed,
  patched,
  signatureOffset,
  STORED,
  UTF8_NAME_FLAG,
  zipBytes,
} from "../zip.js";

import { splitParagraphs } from "../../src/extract.js";

import {
  DecompressedSizeExceededError,
  checkXmlDepth,
  escapePipes,
  MAX_NESTED_TAGS,
  MAX_XML_DEPTH,
  sanitizeParagraphText,
  tableRow,
  unzipWithinCap,
} from "../../src/ingest-connectors/structure.js";

describe("tableRow", () => {
  it("closes both ends and marks empty cells", () => {
    expect(tableRow(["a", "b"])).toBe("| a | b |");
    expect(tableRow(["", "売上", "利益"])).toBe("| | 売上 | 利益 |");
    expect(tableRow(["c", ""])).toBe("| c | |");
    expect(tableRow(["only"])).toBe("| only |");
  });

  it("survives the paragraph edge trim", () => {
    const text = [tableRow(["", "s"]), tableRow(["c", ""])].join("\n");
    expect(sanitizeParagraphText(text)).toBe(text);
  });
});

describe("sanitizeParagraphText", () => {
  // Blank means Unicode's White_Space, as `splitParagraphs` means it:
  // U+0085 alone is blank; an information separator (U+001C) is not.
  it.each([
    ["A\n\u0085\nB", "A\nB"],
    ["\u0085", ""],
    ["a\n \n\nb", "a\nb"],
    [" a ", "a"],
    ["\u3000a\u3000", "a"],
    ["a\n\u001c\nb", "a\n\u001c\nb"],
    ["\u001ca\u001c", "\u001ca\u001c"],
    ["\ufeffa", "\ufeffa"],
    ["a\r\n\r\nb", "a\r\nb"],
    ["a\n  b", "a\n  b"],
  ])("drops the lines the paragraph splitter reads as blank (%j)", (text, expected) => {
    expect(sanitizeParagraphText(text)).toBe(expected);
    // What it returns is always one paragraph to the splitter, or none.
    expect(splitParagraphs(sanitizeParagraphText(text))).toEqual(expected === "" ? [] : [expected]);
  });
});



/**
 * Overwrite the uncompressed-size field of every local file header
 * (offset 22 past `PK\x03\x04`) and central-directory entry (offset 24
 * past `PK\x01\x02`) with a small lie — the classic zip-bomb forgery.
 */
function forgeDeclaredSizes(zip: Uint8Array, forged: number): Uint8Array {
  const out = new Uint8Array(zip);
  const view = new DataView(out.buffer, out.byteOffset, out.byteLength);
  // 28 covers the widest write below (central-directory offset 24 + 4);
  // a signature closer to the end has no complete size field to forge.
  for (let i = 0; i + 28 <= out.length; i += 1) {
    if (out[i] === 0x50 && out[i + 1] === 0x4b) {
      if (out[i + 2] === 0x03 && out[i + 3] === 0x04) {
        view.setUint32(i + 22, forged, true);
      } else if (out[i + 2] === 0x01 && out[i + 3] === 0x02) {
        view.setUint32(i + 24, forged, true);
      }
    }
  }
  return out;
}

describe("unzipWithinCap", () => {
  it("returns the entries of a package within the cap", () => {
    const zip = zipSync({ "word/document.xml": new TextEncoder().encode("<w:document/>") });
    const entries = unzipWithinCap(zip, 1024);
    expect(new TextDecoder().decode(entries["word/document.xml"])).toBe("<w:document/>");
  });

  it("refuses a bomb whose headers declare forged small sizes", () => {
    // 200 KB of zeros deflates to a few hundred bytes; the forged headers
    // claim 10 decompressed bytes. A declared-size check would wave this
    // through — only measuring the real inflated output catches it.
    const bomb = forgeDeclaredSizes(zipSync({ "a.bin": new Uint8Array(200_000) }), 10);
    expect(() => unzipWithinCap(bomb, 50_000)).toThrow(DecompressedSizeExceededError);
  });

  it("counts the total across entries, not each entry alone", () => {
    const zip = zipSync({
      "a.bin": new Uint8Array(30_000),
      "b.bin": new Uint8Array(30_000),
    });
    expect(() => unzipWithinCap(zip, 40_000)).toThrow(DecompressedSizeExceededError);
    expect(Object.keys(unzipWithinCap(zip, 100_000)).sort()).toEqual(["a.bin", "b.bin"]);
  });

  it("propagates a non-zip failure for the caller's corrupt path", () => {
    const garbage = new TextEncoder().encode("this is not a zip archive at all");
    expect(() => unzipWithinCap(garbage, 1024)).toThrow();
    expect(() => unzipWithinCap(garbage, 1024)).not.toThrow(DecompressedSizeExceededError);
  });
});

describe("escapePipes", () => {
  it.each([
    ["a|b", "a\\|b"],
    ["a\\|b", "a\\\\\\|b"],
    ["a\\\\|b", "a\\\\\\\\\\|b"],
    ["a\\b", "a\\b"],
    ["\\\\", "\\\\"],
    ["||", "\\|\\|"],
    ["\\a|", "\\a\\|"],
    ["", ""],
  ])("doubles only the backslashes before a pipe: %j", (text, expected) => {
    expect(escapePipes(text)).toBe(expected);
  });

  it("reads a long backslash run once", () => {
    // A million backslashes with no pipe after them: the old pattern retried
    // the run from each backslash (quadratic, minutes here); one pass is
    // instant.
    const run = "\\".repeat(1_000_000);
    expect(escapePipes(`${run}a`)).toBe(`${run}a`);
    expect(escapePipes(`${run}|`)).toBe(`${run}${run}\\|`);
  });
});

describe("MAX_NESTED_TAGS", () => {
  it("lets fast-xml-parser read 256 elements deep and refuse 257", () => {
    expect(MAX_XML_DEPTH).toBe(256);
    const parser = new XMLParser({ preserveOrder: true, maxNestedTags: MAX_NESTED_TAGS });
    expect(() => parser.parse("<a>".repeat(256) + "</a>".repeat(256))).not.toThrow();
    expect(() => parser.parse("<a>".repeat(257) + "</a>".repeat(257))).toThrow(
      "Maximum nested tags exceeded",
    );
  });
});

describe("checkXmlDepth", () => {
  const parse = (xml: string) =>
    new XMLParser({ preserveOrder: true, maxNestedTags: MAX_NESTED_TAGS }).parse(xml) as Record<
      string,
      unknown
    >[];

  it("passes 256 elements deep, an empty element at the bottom included", () => {
    expect(() => checkXmlDepth(parse("<a>".repeat(256) + "</a>".repeat(256)))).not.toThrow();
    expect(() =>
      checkXmlDepth(parse("<a>".repeat(255) + "<leaf/>" + "</a>".repeat(255))),
    ).not.toThrow();
  });

  it("refuses a self-closing element 257 deep, which maxNestedTags lets through", () => {
    const nodes = parse("<a>".repeat(256) + "<leaf/>" + "</a>".repeat(256));
    expect(() => checkXmlDepth(nodes)).toThrow("elements nested deeper than 256");
    expect(() => parse("<a>".repeat(256) + "<leaf></leaf>" + "</a>".repeat(256))).toThrow(
      "Maximum nested tags exceeded",
    );
  });
});


const CAP = 1 << 20;
const END_RECORD = 0x06054b50;
const ZIP64_LOCATOR = 0x07064b50;
const ZIP64_END_RECORD = 0x06064b50;
const CENTRAL_ENTRY = 0x02014b50;
const UINT32_MAX = 0xffffffff;

function textOf(members: Record<string, Uint8Array>): Record<string, string> {
  return Object.fromEntries(
    Object.keys(members).map((name) => [name, new TextDecoder().decode(members[name])]),
  );
}

function extraField(id: number, ...content: Uint8Array[]): Uint8Array {
  const body = bytes(...content);
  return bytes(packed([2, id], [2, body.length]), body);
}

function unicodePath(name: string, unicodeName: string): Uint8Array {
  return extraField(0x7075, Uint8Array.of(1), packed([4, crc32(bytes(name))]), bytes(unicodeName));
}

const OUTER: Member = { name: "word/document.xml", data: bytes("OUTER"), streamed: true };
const INNER_ARCHIVE = zipBytes([{ name: "word/document.xml", data: bytes("INNER") }]);

describe("unzipWithinCap finds members through the central directory (#1306)", () => {
  it.each([
    ["stored", STORED],
    ["deflated", 8],
  ])("does not take the members of a %s embedded archive for its own", (_label, method) => {
    const archive = zipBytes([
      OUTER,
      { name: "word/embeddings/inner.docx", data: INNER_ARCHIVE, method, streamed: true },
    ]);
    const members = unzipWithinCap(archive, CAP);
    expect(Object.keys(members)).toEqual(["word/document.xml", "word/embeddings/inner.docx"]);
    expect(textOf(members)["word/document.xml"]).toBe("OUTER");
    expect(new Uint8Array(members["word/embeddings/inner.docx"]!)).toEqual(INNER_ARCHIVE);
  });

  it.each([
    ["a zip64 end record", { zip64: true }],
    ["a comment", { comment: bytes("made-up comment") }],
    ["data after the end record", { suffix: new Uint8Array(1000) }],
    ["data before the first member", { prefix: bytes("PK\u0003\u0004 a made-up stub") }],
  ])("reads an archive with %s", (_label, options) => {
    const members = unzipWithinCap(zipBytes([OUTER, { name: "b.xml", data: bytes("B") }], options), CAP);
    expect(textOf(members)).toEqual({ "word/document.xml": "OUTER", "b.xml": "B" });
  });

  it("reads sizes and the header offset from a zip64 extra field", () => {
    const first: Member = { name: "first.xml", data: bytes("FIRST"), method: STORED };
    const headerOffset = zipBytes([first]).length - zipBytes([]).length - 46 - "first.xml".length;
    const archive = zipBytes([
      first,
      {
        name: "big.xml",
        data: bytes("BIG"),
        method: STORED,
        size: UINT32_MAX,
        compressedSize: UINT32_MAX,
        headerOffset: UINT32_MAX,
        extra: extraField(1, packed([8, 3], [8, 3], [8, headerOffset])),
      },
    ]);
    expect(textOf(unzipWithinCap(archive, CAP))).toEqual({ "first.xml": "FIRST", "big.xml": "BIG" });
  });

  it("keeps the last of the members that share a name", () => {
    const archive = zipBytes([
      { name: "a.xml", data: bytes("first") },
      { name: "b.xml", data: bytes("B") },
      { name: "a.xml", data: bytes("last") },
    ]);
    const members = unzipWithinCap(archive, CAP);
    expect(Object.keys(members)).toEqual(["a.xml", "b.xml"]);
    expect(textOf(members)["a.xml"]).toBe("last");
  });

  it("reads more members than the plain end record can count", () => {
    const names = Array.from({ length: 70_000 }, (_, index) => `m${index}`);
    const archive = zipBytes(
      names.map((name) => ({ name, method: STORED })),
      { zip64: true },
    );
    expect(Object.keys(unzipWithinCap(archive, CAP))).toHaveLength(70_000);
  });

  it("keeps a member named like an object's own machinery apart from it", () => {
    const members = unzipWithinCap(zipBytes([{ name: "__proto__", data: bytes("P") }]), CAP);
    expect(textOf(members)).toEqual({ ["__proto__"]: "P" });
    expect(members["constructor"]).toBeUndefined();
    expect(members["toString"]).toBeUndefined();
  });

  it("decodes names as zipfile does: UTF-8 when flagged, code page 437 otherwise", () => {
    const upperHalf = Uint8Array.from({ length: 128 }, (_, index) => 0x80 + index);
    const members = unzipWithinCap(
      zipBytes([
        { name: bytes("a", upperHalf), flags: 0, data: bytes("437") },
        { name: "caf\u00e9/\ufeff\u65e5\u672c.xml", data: bytes("UTF-8") },
      ]),
      CAP,
    );
    expect(Object.keys(members)).toEqual([
      "a" +
        "\u00c7\u00fc\u00e9\u00e2\u00e4\u00e0\u00e5\u00e7\u00ea\u00eb\u00e8\u00ef\u00ee\u00ec\u00c4\u00c5" +
        "\u00c9\u00e6\u00c6\u00f4\u00f6\u00f2\u00fb\u00f9\u00ff\u00d6\u00dc\u00a2\u00a3\u00a5\u20a7\u0192" +
        "\u00e1\u00ed\u00f3\u00fa\u00f1\u00d1\u00aa\u00ba\u00bf\u2310\u00ac\u00bd\u00bc\u00a1\u00ab\u00bb" +
        "\u2591\u2592\u2593\u2502\u2524\u2561\u2562\u2556\u2555\u2563\u2551\u2557\u255d\u255c\u255b\u2510" +
        "\u2514\u2534\u252c\u251c\u2500\u253c\u255e\u255f\u255a\u2554\u2569\u2566\u2560\u2550\u256c\u2567" +
        "\u2568\u2564\u2565\u2559\u2558\u2552\u2553\u256b\u256a\u2518\u250c\u2588\u2584\u258c\u2590\u2580" +
        "\u03b1\u00df\u0393\u03c0\u03a3\u03c3\u00b5\u03c4\u03a6\u0398\u03a9\u03b4\u221e\u03c6\u03b5\u2229" +
        "\u2261\u00b1\u2265\u2264\u2320\u2321\u00f7\u2248\u00b0\u2219\u00b7\u221a\u207f\u00b2\u25a0\u00a0",
      "caf\u00e9/\ufeff\u65e5\u672c.xml",
    ]);
  });

  it("leaves directories out, whatever their method", () => {
    const archive = zipBytes([
      { name: "plain/", method: STORED },
      { name: "odd/", method: 12, compressed: bytes("not read") },
      { name: "plain/a.xml", data: bytes("A") },
    ]);
    expect(textOf(unzipWithinCap(archive, CAP))).toEqual({ "plain/a.xml": "A" });
  });

  it("accepts what zipfile accepts in a member that is otherwise sound", () => {
    const data = bytes("made-up text ".repeat(20));
    const archive = zipBytes([
      { name: "tail.xml", data, compressed: bytes(deflated(data), "bytes after the stream") },
      { name: "ascii.xml", data: bytes("A"), localFlags: UTF8_NAME_FLAG },
      { name: "same.xml", data: bytes("S"), extra: unicodePath("same.xml", "same.xml") },
      { name: "empty.xml", compressed: deflated(new Uint8Array()) },
    ]);
    expect(Object.keys(unzipWithinCap(archive, CAP))).toEqual([
      "tail.xml",
      "ascii.xml",
      "same.xml",
      "empty.xml",
    ]);
  });
});

function withEndRecordField(archive: Uint8Array, offset: number, field: Uint8Array): Uint8Array {
  return patched(archive, signatureOffset(archive, END_RECORD) + offset, field);
}

const SOUND = zipBytes([
  { name: "a.xml", data: bytes("AAAA") },
  { name: "b.xml", data: bytes("BBBB") },
]);
const SOUND_ZIP64 = zipBytes([{ name: "a.xml", data: bytes("AAAA") }], { zip64: true });
const SOME_TEXT = bytes("made-up text ".repeat(20));

const MALFORMED: [string, () => Uint8Array, RegExp][] = [
  ["shorter than an end record", () => bytes("PK"), /too short for an end of central directory/],
  ["without an end record", () => bytes("not an archive".repeat(4)), /no end of central directory/],
  ["cut inside its end record", () => SOUND.subarray(0, SOUND.length - 4), /record is cut short/],
  [
    "whose comment holds the tag of an end record",
    () => zipBytes([], { comment: bytes("PK\u0005\u0006 in a comment") }),
    /record is cut short/,
  ],
  [
    "followed by more data than a comment can hold",
    () => zipBytes([], { suffix: new Uint8Array(70_000) }),
    /no end of central directory/,
  ],
  [
    "whose directory is larger than the archive",
    () => withEndRecordField(SOUND, 12, packed([4, 0x00ffffff])),
    /central directory is larger than the archive/,
  ],
  [
    "whose directory does not start with an entry",
    () => withEndRecordField(SOUND, 12, packed([4, 90])),
    /holds something that is not an entry/,
  ],
  [
    "whose last entry runs past the directory",
    () => patched(SOUND, signatureOffset(SOUND, CENTRAL_ENTRY) + 30, packed([2, 0xffff])),
    /central directory is cut short/,
  ],
  [
    "that needs a newer zip version",
    () => zipBytes([{ name: "a.xml", versionNeeded: 64 }]),
    /zip version 6\.4 is not supported/,
  ],
  [
    "with a NUL in a member name",
    () => zipBytes([{ name: bytes("a.xml\u0000b") }]),
    /holds a NUL character/,
  ],
  [
    "with a member name that is not UTF-8",
    () => zipBytes([{ name: Uint8Array.of(0x61, 0xff), flags: UTF8_NAME_FLAG }]),
    /not valid UTF-8/,
  ],
  [
    "with an encrypted member",
    () => zipBytes([{ name: "a.xml", data: bytes("A"), flags: 1 }]),
    /"a\.xml" is encrypted/,
  ],
  [
    "with a strongly encrypted member",
    () => zipBytes([{ name: "a.xml", data: bytes("A"), flags: 0x40 }]),
    /uses a zip feature that is not supported/,
  ],
  [
    "with patched data",
    () => zipBytes([{ name: "a.xml", data: bytes("A"), flags: 0x20 }]),
    /uses a zip feature that is not supported/,
  ],
  [
    "with a member in another method",
    () => zipBytes([{ name: "a.xml", method: 12, compressed: bytes("A") }]),
    /"a\.xml" uses compression method 12, not stored or deflate/,
  ],
  [
    "whose entry points past the archive",
    () => zipBytes([{ name: "a.xml", headerOffset: 1_000_000 }]),
    /no local header inside the archive/,
  ],
  [
    "whose entry points before the archive",
    () => withEndRecordField(SOUND, 16, packed([4, 0x00ffffff])),
    /no local header inside the archive/,
  ],
  [
    "whose entry points at something else",
    () => zipBytes([{ name: "a.xml", data: SOME_TEXT, headerOffset: 7 }]),
    /no local header where its entry says/,
  ],
  [
    "whose local header names another member",
    () => zipBytes([{ name: "a.xml", localName: bytes("b.xml") }]),
    /"a\.xml" is named differently by its local header/,
  ],
  [
    "whose local header reads the name in another encoding",
    () => zipBytes([{ name: "caf\u00e9.xml", localFlags: 0 }]),
    /is named differently by its local header/,
  ],
  [
    "with a member that runs into the next one",
    () =>
      zipBytes([
        { name: "a.xml", data: bytes("AAAA"), method: STORED, size: 40, compressedSize: 40 },
        { name: "b.xml", data: SOME_TEXT, method: STORED },
      ]),
    /"a\.xml" overlaps what follows it/,
  ],
  [
    "with a member that runs into the directory",
    () => zipBytes([{ name: "a.xml", data: bytes("AAAA"), method: STORED, compressedSize: 5 }]),
    /"a\.xml" overlaps what follows it/,
  ],
  [
    "with two entries for one local header",
    () =>
      zipBytes([
        { name: "a.xml", data: bytes("AAAA") },
        { name: "a.xml", data: bytes("AAAA"), headerOffset: 0 },
      ]),
    /two entries of the central directory share a local header/,
  ],
  [
    "with a stored member of another size than declared",
    () => zipBytes([{ name: "a.xml", data: bytes("AAAA"), method: STORED, size: 5 }]),
    /"a\.xml" holds 4 bytes, not the 5 declared/,
  ],
  [
    "with a member that inflates to more than declared",
    () => zipBytes([{ name: "a.xml", data: SOME_TEXT, size: 10, crc: crc32(SOME_TEXT.subarray(0, 10)) }]),
    /"a\.xml" holds 260 bytes, not the 10 declared/,
  ],
  [
    "with a member that inflates to less than declared",
    () => zipBytes([{ name: "a.xml", data: SOME_TEXT, size: 261 }]),
    /"a\.xml" holds 260 bytes, not the 261 declared/,
  ],
  [
    "with a member that does not match its checksum",
    () => zipBytes([{ name: "a.xml", data: bytes("AAAA"), crc: 1 }]),
    /"a\.xml" does not match its CRC-32/,
  ],
  [
    "with a deflate stream cut short",
    () => zipBytes([{ name: "a.xml", data: SOME_TEXT, compressed: deflated(SOME_TEXT).subarray(0, 12) }]),
    /"a\.xml" does not inflate/,
  ],
  [
    "with a member that is not a deflate stream",
    () => zipBytes([{ name: "a.xml", data: SOME_TEXT, compressed: Uint8Array.of(0xff, 0xff, 0xff) }]),
    /"a\.xml" does not inflate/,
  ],
  [
    "with a deflated member of no bytes",
    () => zipBytes([{ name: "a.xml", compressed: new Uint8Array() }]),
    /"a\.xml" does not inflate/,
  ],
  [
    "whose zip64 locator points elsewhere",
    () => patched(SOUND_ZIP64, signatureOffset(SOUND_ZIP64, ZIP64_LOCATOR) + 8, packed([8, 3])),
    /zip64 end of central directory record is not where its locator says/,
  ],
  [
    "whose zip64 end record carries more data",
    () => patched(SOUND_ZIP64, signatureOffset(SOUND_ZIP64, ZIP64_END_RECORD) + 4, packed([8, 45])),
    /zip64 end of central directory record is not where its locator says/,
  ],
  [
    "spanning several disks",
    () => patched(SOUND_ZIP64, signatureOffset(SOUND_ZIP64, ZIP64_LOCATOR) + 16, packed([4, 2])),
    /span several disks/,
  ],
  [
    "whose zip64 directory does not end at its end record",
    () => patched(SOUND_ZIP64, signatureOffset(SOUND_ZIP64, ZIP64_END_RECORD) + 40, packed([8, 1])),
    /does not end at the zip64 end record/,
  ],
  [
    "whose zip64 extra field is too short",
    () => zipBytes([{ name: "a.xml", size: UINT32_MAX, extra: extraField(1, packed([4, 0])) }]),
    /"a\.xml" has a corrupt zip64 extra field/,
  ],
  [
    "with two zip64 extra fields",
    () => zipBytes([{ name: "a.xml", extra: bytes(extraField(1), extraField(1)) }]),
    /"a\.xml" has two zip64 extra fields/,
  ],
  [
    "whose zip64 size is beyond any file",
    () =>
      zipBytes([{ name: "a.xml", size: UINT32_MAX, extra: extraField(1, packed([8, 2 ** 60])) }]),
    /the size of "a\.xml" is out of range/,
  ],
  [
    "whose extra field runs past its entry",
    () => zipBytes([{ name: "a.xml", extra: packed([2, 0x9999], [2, 50]) }]),
    /"a\.xml" has a corrupt extra field/,
  ],
  [
    "whose unicode path extra field renames the member",
    () => zipBytes([{ name: "a.xml", extra: unicodePath("a.xml", "b.xml") }]),
    /"a\.xml" is given another name by its extra field/,
  ],
  [
    "whose unicode path extra field is empty",
    () => zipBytes([{ name: "a.xml", extra: unicodePath("a.xml", "") }]),
    /"a\.xml" is given another name by its extra field/,
  ],
  [
    "whose unicode path extra field is too short",
    () => zipBytes([{ name: "a.xml", extra: extraField(0x7075, Uint8Array.of(1)) }]),
    /"a\.xml" has a corrupt unicode path extra field/,
  ],
  [
    "whose unicode path extra field is not UTF-8",
    () =>
      zipBytes([
        {
          name: "a.xml",
          extra: extraField(0x7075, Uint8Array.of(1), packed([4, crc32(bytes("a.xml"))]), Uint8Array.of(0xff)),
        },
      ]),
    /"a\.xml" has a corrupt unicode path extra field/,
  ],
];

describe("unzipWithinCap refuses a malformed archive (#1306)", () => {
  it.each(MALFORMED)("refuses an archive %s", (_label, build, message) => {
    const archive = build();
    expect(() => unzipWithinCap(archive, CAP)).toThrow(message);
    expect(() => unzipWithinCap(archive, CAP)).not.toThrow(DecompressedSizeExceededError);
  });

  it("refuses a member that is malformed even when no reader would ask for it", () => {
    const archive = zipBytes([
      { name: "word/document.xml", data: bytes("OUTER") },
      { name: "never/read.bin", data: bytes("AAAA"), crc: 1 },
    ]);
    expect(() => unzipWithinCap(archive, CAP)).toThrow(/"never\/read\.bin" does not match its CRC-32/);
  });

  it("reads a streamed member by its entry, whatever its local header declares", () => {
    const archive = zipBytes([
      { name: "a.xml", data: bytes("AAAA"), streamed: true, flags: DATA_DESCRIPTOR_FLAG },
    ]);
    expect(textOf(unzipWithinCap(archive, CAP))).toEqual({ "a.xml": "AAAA" });
  });
});

describe("unzipWithinCap counts what the members decompress to", () => {
  it("counts stored members and every member of a repeated name", () => {
    const archive = zipBytes([
      { name: "a.bin", data: new Uint8Array(600), method: STORED },
      { name: "a.bin", data: new Uint8Array(600), method: STORED },
    ]);
    expect(() => unzipWithinCap(archive, 1199)).toThrow(DecompressedSizeExceededError);
    expect(Object.keys(unzipWithinCap(archive, 1200))).toEqual(["a.bin"]);
  });

  it("refuses the first byte past the cap", () => {
    const archive = zipBytes([{ name: "a.bin", data: new Uint8Array(100_000) }]);
    expect(() => unzipWithinCap(archive, 99_999)).toThrow(DecompressedSizeExceededError);
    expect(unzipWithinCap(archive, 100_000)["a.bin"]).toHaveLength(100_000);
  });

  it("refuses a member past a cap the members before it have used up", () => {
    const archive = zipBytes([
      { name: "a.bin", data: new Uint8Array(100), method: STORED },
      { name: "b.bin", data: bytes("B") },
    ]);
    expect(() => unzipWithinCap(archive, 100)).toThrow(DecompressedSizeExceededError);
  });

  it("refuses a bomb as too large before it looks at what the bomb declares", () => {
    const zeros = new Uint8Array(8 << 20);
    const archive = zipBytes([{ name: "a.bin", data: zeros, size: 10, crc: 1 }]);
    expect(() => unzipWithinCap(archive, CAP)).toThrow(DecompressedSizeExceededError);
  });
});
