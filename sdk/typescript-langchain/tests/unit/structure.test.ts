/**
 * `structure.ts`'s bounded unzip — the decompression-bomb guard shared by
 * the DOCX/PPTX connectors. The central test: a zip whose HEADERS declare
 * tiny sizes while the deflate streams still expand past the cap must be
 * refused, because header sizes are attacker-forgeable (the exact bypass
 * the Python twin's `_structure.decompressed_size_within` closed).
 */

import { Unzip, UnzipInflate, zipSync } from "fflate";
import { XMLParser } from "fast-xml-parser";
import { describe, expect, it } from "vitest";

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

const deps = { Unzip, UnzipInflate };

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
    const entries = unzipWithinCap(deps, zip, 1024);
    expect(new TextDecoder().decode(entries["word/document.xml"])).toBe("<w:document/>");
  });

  it("refuses a bomb whose headers declare forged small sizes", () => {
    // 200 KB of zeros deflates to a few hundred bytes; the forged headers
    // claim 10 decompressed bytes. A declared-size check would wave this
    // through — only measuring the real inflated output catches it.
    const bomb = forgeDeclaredSizes(zipSync({ "a.bin": new Uint8Array(200_000) }), 10);
    expect(() => unzipWithinCap(deps, bomb, 50_000)).toThrow(DecompressedSizeExceededError);
  });

  it("counts the total across entries, not each entry alone", () => {
    const zip = zipSync({
      "a.bin": new Uint8Array(30_000),
      "b.bin": new Uint8Array(30_000),
    });
    expect(() => unzipWithinCap(deps, zip, 40_000)).toThrow(DecompressedSizeExceededError);
    expect(Object.keys(unzipWithinCap(deps, zip, 100_000)).sort()).toEqual(["a.bin", "b.bin"]);
  });

  it("propagates a non-zip failure for the caller's corrupt path", () => {
    const garbage = new TextEncoder().encode("this is not a zip archive at all");
    expect(() => unzipWithinCap(deps, garbage, 1024)).toThrow();
    expect(() => unzipWithinCap(deps, garbage, 1024)).not.toThrow(DecompressedSizeExceededError);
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

