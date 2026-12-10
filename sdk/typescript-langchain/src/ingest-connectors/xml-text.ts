/**
 * The bytes-to-text gate every OOXML part passes before it is parsed
 * (issue #1171, ADR 0065). The Python twins parse with expat (XLSX, charts)
 * and lxml (under python-docx and python-pptx), which decode, detect and
 * refuse differently from each other and from `fast-xml-parser`, so one
 * rule set is applied in both languages instead of mirroring any parser:
 *
 * - The encoding is a byte order mark's (UTF-8, UTF-16LE, UTF-16BE), else
 *   UTF-16 when a BOM-less part opens with `<?` in UTF-16, else UTF-8.
 *   Bytes that encoding cannot decode refuse the part, and so does a
 *   second byte order mark right after the first.
 * - A character XML 1.0 does not allow (`\u0001`, `\uFFFE`, …) refuses
 *   the part, wherever it stands.
 * - A declared encoding must be UTF-8 or UTF-16 (any case) and match the
 *   bytes' encoding. Only `<?xml` followed by white space declares one:
 *   `<?xml-stylesheet encoding=…?>` is another processing instruction.
 * - A DTD in the prolog refuses the part. The same characters inside a
 *   comment, a CDATA section or text are content, not a declaration.
 *
 * `xml_text` in the Python twin's `_structure.py` applies the same rules.
 */

const XML_ENCODINGS: ReadonlySet<string> = new Set(["utf-8", "utf-16"]);
// XML's own white space (`S`): the two languages' `\s` differ beyond it.
const DECLARED_ENCODING_RE = /^[ \t\r\n]*<\?xml[ \t\r\n][^>]*?encoding[ \t\r\n]*=[ \t\r\n]*["']([^"']*)["']/;
// What may come before a document's root element besides a DTD: white
// space, the XML declaration and other processing instructions, comments.
const PROLOG_ITEM_RE = /[ \t\r\n]+|<\?[\s\S]*?\?>|<!--[\s\S]*?-->/y;
// Every character outside XML 1.0's `Char` production, by code point.
const NON_XML_CHAR_RE = /[^\t\n\r\x20-\uD7FF\uE000-\uFFFD\u{10000}-\u{10FFFF}]/u;

type Encoding = "utf-8" | "utf-16le" | "utf-16be";

/** The encoding the part's first bytes name, and where its text starts. */
function detectEncoding(bytes: Uint8Array): readonly [Encoding, number] {
  const [b0, b1, b2, b3] = bytes;
  if (b0 === 0xef && b1 === 0xbb && b2 === 0xbf) {
    return ["utf-8", 3];
  }
  if (b0 === 0xff && b1 === 0xfe) {
    return ["utf-16le", 2];
  }
  if (b0 === 0xfe && b1 === 0xff) {
    return ["utf-16be", 2];
  }
  if (b0 === 0x3c && b1 === 0x00 && b2 === 0x3f && b3 === 0x00) {
    return ["utf-16le", 0];
  }
  if (b0 === 0x00 && b1 === 0x3c && b2 === 0x00 && b3 === 0x3f) {
    return ["utf-16be", 0];
  }
  return ["utf-8", 0];
}

/** Whether the document's prolog holds a `<!DOCTYPE`. */
function declaresDtd(text: string): boolean {
  let position = 0;
  for (;;) {
    PROLOG_ITEM_RE.lastIndex = position;
    if (PROLOG_ITEM_RE.exec(text) === null) {
      break;
    }
    position = PROLOG_ITEM_RE.lastIndex;
  }
  return text.slice(position, position + 9).toUpperCase() === "<!DOCTYPE";
}

/** The part's text, or why the gate refuses it. */
export function xmlText(bytes: Uint8Array): { text: string } | { error: string } {
  const [encoding, start] = detectEncoding(bytes);
  let text: string;
  try {
    // `ignoreBOM` keeps a second byte order mark as the character it is;
    // the first one was already stepped over above.
    text = new TextDecoder(encoding, { fatal: true, ignoreBOM: true }).decode(
      bytes.subarray(start),
    );
  } catch {
    return { error: `holds bytes ${encoding.toUpperCase()} cannot decode` };
  }
  // `fast-xml-parser` steps over a leading U+FEFF, so one left after the
  // byte order mark would hide a DTD behind it from the prolog scan.
  if (text.startsWith("\uFEFF")) {
    return { error: "holds a second byte order mark" };
  }
  const forbidden = NON_XML_CHAR_RE.exec(text);
  if (forbidden !== null) {
    const codePoint = forbidden[0].codePointAt(0)!;
    return {
      error: `holds U+${codePoint.toString(16).toUpperCase().padStart(4, "0")}, which XML does not allow`,
    };
  }
  const declared = DECLARED_ENCODING_RE.exec(text);
  if (declared !== null) {
    const name = declared[1]!.toLowerCase();
    if (!XML_ENCODINGS.has(name)) {
      return { error: `declares encoding ${JSON.stringify(declared[1])}` };
    }
    if ((name === "utf-16") !== encoding.startsWith("utf-16")) {
      return {
        error: `declares encoding ${JSON.stringify(declared[1])} but is ${encoding.toUpperCase()}`,
      };
    }
  }
  if (declaresDtd(text)) {
    return { error: "declares a DTD" };
  }
  return { text };
}
