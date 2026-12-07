/**
 * Character and entity references in the OOXML connectors' parts (issue
 * #1152). fast-xml-parser's default handling decodes only the five
 * predefined entities and leaves `&#26376;` as written, while the Python
 * twins (expat, lxml) read `月`. Its `htmlEntities` option decodes numeric
 * references, but also decodes HTML's named entities (`&nbsp;`) and passes
 * through references XML forbids (`&#0;`, `&#xD800;`, an undefined
 * `&foo;`), each of which the Python twins refuse as not well-formed. So a
 * part is checked here first, and parsed with `htmlEntities` only once
 * every reference in it is one XML allows.
 */

// What is not markup content: a reference inside a CDATA section, a
// comment, a processing instruction or a document type declaration is
// not a reference. Listed before `&` so a match consumes them whole.
const REFERENCE_RE =
  /<!\[CDATA\[[\s\S]*?\]\]>|<!--[\s\S]*?-->|<\?[\s\S]*?\?>|<!DOCTYPE(?:[^[>]|\[[\s\S]*?\])*>|&(#x[0-9A-Fa-f]+|#[0-9]+|[^;&<\s]*);?/g;

const PREDEFINED_ENTITIES: ReadonlySet<string> = new Set(["lt", "gt", "amp", "apos", "quot"]);

/** Whether `codePoint` is a character XML 1.0 allows (its `Char`). */
function isXmlChar(codePoint: number): boolean {
  return (
    codePoint === 0x9 ||
    codePoint === 0xa ||
    codePoint === 0xd ||
    (codePoint >= 0x20 && codePoint <= 0xd7ff) ||
    (codePoint >= 0xe000 && codePoint <= 0xfffd) ||
    (codePoint >= 0x10000 && codePoint <= 0x10ffff)
  );
}

/**
 * The first reference in `text` that XML does not allow, described for an
 * error message, or `null` when every reference is a predefined entity or
 * a numeric reference to an allowed character.
 */
export function invalidReference(text: string): string | null {
  for (const match of text.matchAll(REFERENCE_RE)) {
    const body = match[1];
    if (body === undefined) {
      continue; // CDATA, a comment, a PI or a DTD
    }
    if (!match[0].endsWith(";")) {
      return `unterminated reference ${JSON.stringify(match[0])}`;
    }
    if (body.startsWith("#")) {
      const hex = body.startsWith("#x");
      const digits = body.slice(hex ? 2 : 1);
      // Past 0x10FFFF is out of range however many digits follow, and
      // parsing a long run of digits would lose that to rounding.
      const codePoint = digits.replace(/^0+/, "").length > 8 ? Infinity : Number.parseInt(digits, hex ? 16 : 10);
      if (!isXmlChar(codePoint)) {
        return `reference to invalid character ${match[0]}`;
      }
    } else if (!PREDEFINED_ENTITIES.has(body)) {
      return `undefined entity ${match[0]}`;
    }
  }
  return null;
}
