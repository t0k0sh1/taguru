/**
 * Character and entity references in the OOXML connectors' parts (issue
 * #1152). fast-xml-parser's default handling decodes only the five
 * predefined entities and leaves `&#26376;` as written, while the Python
 * twins (expat, lxml) read `月`. Its `htmlEntities` option is no
 * substitute: it decodes HTML's named entities (`&nbsp;`), passes through
 * references XML forbids (`&#0;`, an undefined `&foo;`), reads only a
 * reference's first few dozen characters, and in older versions inside
 * this package's peer range decodes `&#38;amp;` twice.
 *
 * So a part goes through `resolveReferences` before it is parsed: every
 * reference XML forbids is refused, as the Python twins refuse the part,
 * and every numeric reference is replaced by its character, once. A
 * character that would read as markup (`<`, `&`, `>`, `"`, `'`) becomes
 * its predefined entity instead, which the parser's default handling
 * decodes, so the parser never sees a numeric reference at all.
 */

const PREDEFINED_ENTITIES: ReadonlySet<string> = new Set(["lt", "gt", "amp", "apos", "quot"]);

const MARKUP_CHARACTERS: ReadonlyMap<number, string> = new Map([
  [0x3c, "&lt;"],
  [0x26, "&amp;"],
  [0x3e, "&gt;"],
  [0x22, "&quot;"],
  [0x27, "&apos;"],
]);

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

/** The code point a numeric reference's body (`#26376`, `#x6708`) names,
 * or `NaN` when it is not one: XML writes the hex form with a lowercase
 * `x` only. */
function referencedCodePoint(body: string): number {
  const hex = body.startsWith("#x");
  const digits = body.slice(hex ? 2 : 1);
  if (!(hex ? /^[0-9A-Fa-f]+$/ : /^[0-9]+$/).test(digits)) {
    return Number.NaN;
  }
  // Past 0x10FFFF is out of range however many digits follow, and parsing
  // a long run of digits would lose that to rounding.
  const significant = digits.replace(/^0+/, "");
  return significant.length > 8 ? Number.POSITIVE_INFINITY : Number.parseInt(digits, hex ? 16 : 10);
}

// The sections whose `&` is not a reference, each with what ends it.
const SKIPPED_SECTIONS: readonly (readonly [string, string])[] = [
  ["<![CDATA[", "]]>"],
  ["<!--", "-->"],
  ["<?", "?>"],
];

/** Where the document type declaration starting at `start` ends (just past
 * its `>`), or -1 when it does not end: its internal subset, in brackets,
 * may hold a `>`. */
function doctypeEnd(text: string, start: number): number {
  const close = text.indexOf(">", start);
  if (close < 0) {
    return -1;
  }
  const bracket = text.slice(start, close).indexOf("[");
  if (bracket < 0) {
    return close + 1;
  }
  const subsetEnd = text.indexOf("]", start + bracket);
  if (subsetEnd < 0) {
    return -1;
  }
  const end = text.indexOf(">", subsetEnd);
  return end < 0 ? -1 : end + 1;
}

export type ResolvedReferences = { readonly text: string } | { readonly error: string };

/**
 * `text` with every numeric reference outside CDATA sections, comments,
 * processing instructions and the document type declaration replaced by
 * its character (or, for a markup character, its predefined entity), or
 * the first reference XML does not allow: an undefined entity, a
 * reference to a character XML forbids, or one with no `;`. One pass,
 * never searching the same text twice, so a part of any size costs time
 * in proportion to it.
 */
export function resolveReferences(text: string): ResolvedReferences {
  let out = "";
  let copied = 0; // text[copied..] is not yet in `out`
  let at = 0;
  // The next `<` and `&` at or after `at` (Infinity when there is none),
  // each searched for again only once `at` has passed it, so no stretch of
  // text is scanned twice.
  const next = (char: string, from: number): number => {
    const found = text.indexOf(char, from);
    return found < 0 ? Number.POSITIVE_INFINITY : found;
  };
  let lt = next("<", 0);
  let amp = next("&", 0);
  while (at < text.length) {
    if (lt < at) {
      lt = next("<", at);
    }
    if (amp < at) {
      amp = next("&", at);
    }
    if (amp === Number.POSITIVE_INFINITY) {
      break; // no reference left; skipped sections hold none to find
    }
    if (lt < amp) {
      const section = SKIPPED_SECTIONS.find(([open]) => text.startsWith(open, lt));
      if (section !== undefined) {
        const end = text.indexOf(section[1], lt + section[0].length);
        if (end < 0) {
          return { error: `unterminated ${section[0]}` };
        }
        at = end + section[1].length;
      } else if (text.startsWith("<!DOCTYPE", lt)) {
        const end = doctypeEnd(text, lt);
        if (end < 0) {
          return { error: "unterminated <!DOCTYPE" };
        }
        at = end;
      } else {
        at = lt + 1;
      }
      continue;
    }
    // A reference runs to its `;`, through characters a name or a number
    // may hold; anything else first means it has no `;`.
    let end = amp + 1;
    while (end < text.length && !";&<> \t\r\n\"'".includes(text[end]!)) {
      end += 1;
    }
    const reference = text.slice(amp, end + 1);
    if (text[end] !== ";") {
      return { error: `unterminated reference ${JSON.stringify(text.slice(amp, end))}` };
    }
    const body = text.slice(amp + 1, end);
    if (body.startsWith("#")) {
      const codePoint = referencedCodePoint(body);
      if (!isXmlChar(codePoint)) {
        return { error: `reference to invalid character ${reference}` };
      }
      out += text.slice(copied, amp) + (MARKUP_CHARACTERS.get(codePoint) ?? String.fromCodePoint(codePoint));
      copied = end + 1;
    } else if (!PREDEFINED_ENTITIES.has(body)) {
      return { error: `undefined entity ${reference}` };
    }
    at = end + 1;
  }
  return { text: out + text.slice(copied) };
}
