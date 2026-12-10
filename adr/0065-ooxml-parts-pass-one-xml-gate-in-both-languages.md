# 0065. Every OOXML part passes one XML gate, the same in both languages

- **Status**: Accepted
- **Date**: 2026-12-10
- **Issue**: #1171
- **Related**: ADR 0007 (ingest connectors), ADR 0059 (PPTX charts),
  ADR 0061 (the XLSX connector; §2.2's refusals), issues #1152 and #1164
  (earlier fixes in the same family)
- **Supersedes**: ADR 0061 §2.2's rule on a part's DTD, declared encoding
  and undecodable bytes (restated and extended by §2 here) /
  **Superseded by**: —

Once Accepted, this document's Decision is immutable: a changed decision gets a
new `adr/000N-*.md` that names this one in *Supersedes*, never an edit here.

## 1. Context

The DOCX, PPTX and XLSX connectors exist in Python and TypeScript, and
both languages must read the same file to the same text or refuse it the
same way. They do not share a parser. Python reads XLSX and chart parts
with expat (`xml.etree`), and DOCX and PPTX through python-docx and
python-pptx, which use lxml. TypeScript reads every part with
`fast-xml-parser`. The three decode bytes, detect encodings and refuse
input differently, so the same part was read in one language and
`corrupt` in the other. #1152 (character references) and #1164 (nesting
depth) fixed two such cases by making TypeScript copy its Python twin.

#1171 measured the rest: 18 kinds of part, each placed in one part of a
workbook, a document and a deck, and read by both languages. They
differed in 27 of the 54 cells. A second batch added non-UTF declarations
and BOM-less UTF-16 without a declaration. Copying the Python twin is no
longer one rule: in the table below, expat (XLSX) and lxml (DOCX, PPTX)
answer differently on five rows.

| Part | expat (XLSX) | lxml (DOCX, PPTX) | `fast-xml-parser` |
|---|---|---|---|
| A raw U+0001 or U+FFFE | refused | refused | read |
| Bytes invalid in the encoding | refused | refused | read as U+FFFD (DOCX, PPTX) |
| BOM-less UTF-16 opening with `<?xml` | read | read | refused |
| BOM-less UTF-16 with no declaration | read | refused | refused |
| UTF-16 with a BOM, declaring UTF-8 | refused | read | read |
| `encoding="utf8"` | ASCII only | read | read |
| `encoding="Shift_JIS"` or `ISO-8859-1` | refused (ADR 0061) | decoded as declared | read as UTF-8 |
| A DTD whose entity the text uses | refused (ADR 0061) | text cut at the entity (DOCX) | refused |

Placement was measured too. Neither language reads a member that nothing
references. Both parse the same set of referenced parts, down to
`settings.xml`, slide layouts and the package's relationships, and all 60
XML members of three sample files gave the same answer in both languages
once a Shift_JIS declaration was written into each.

## 2. Decision

**Before a part is parsed, both languages pass its bytes through one gate.
It decides the part's encoding and refuses the part as `corrupt` on the
first rule it breaks. No parser's own detection or leniency decides what
is read.**

1. **Encoding.** A byte order mark names the encoding (UTF-8, UTF-16LE or
   UTF-16BE) and is not part of the text. A part without one is UTF-16
   when its first characters are `<?` in UTF-16 (`3C 00 3F 00` or
   `00 3C 00 3F`), and UTF-8 otherwise. So a BOM-less UTF-16 part reads
   only when it opens with its XML declaration, as lxml requires. One
   with no declaration decodes as UTF-8, holds U+0000 and is refused by
   rule 3.
2. **Decoding.** Bytes that encoding cannot decode refuse the part: an
   invalid UTF-8 sequence, a lone UTF-16 surrogate, an odd-length UTF-16
   part. So does a second byte order mark right after the first:
   `fast-xml-parser` steps over a leading U+FEFF, which would otherwise
   hide a DTD behind it from rule 5. U+FEFF elsewhere is an ordinary
   character.
3. **Characters.** A character outside XML 1.0's `Char` refuses the part
   wherever it stands: text, an attribute, a comment, a CDATA section.
   Tab, line feed and carriage return are allowed, and so is any
   character past the Basic Multilingual Plane.
4. **Declared encoding.** An encoding the XML declaration names must be
   `UTF-8` or `UTF-16` (any case) and must match rule 1's encoding.
   `utf8`, `UTF-16LE` and `Shift_JIS` are refused, and so is
   `encoding="UTF-16"` over UTF-8 bytes or `encoding="UTF-8"` after a
   UTF-16 byte order mark. A declaration that names no encoding is fine
   either way. Only `<?xml` followed by white space is the declaration:
   `<?xml-stylesheet encoding="UTF-16"?>` is another processing
   instruction and is not checked.
5. **DTD.** A `<!DOCTYPE` in the prolog refuses the part, whether or not
   the text uses its entities. The same characters in a comment, a CDATA
   section or text are content. This extends ADR 0061 §2.2's XLSX rule
   to DOCX and PPTX.
6. **Which parts.** The gate runs where each language parses a part.
   - In TypeScript, every part goes through the gate first: in
     `parseXmlPart` for DOCX and PPTX and in the package's `xml` for XLSX.
   - Python's XLSX connector gates each part before expat parses it.
   - python-docx and python-pptx parse their parts with lxml and keep no
     original bytes. After the package loads, the connector re-reads and
     gates every part they loaded as XML (`XmlPart`), the relationships
     of each loaded part and of the package, and `[Content_Types].xml`.
     "Loaded" is the libraries' own relationship walk, repeated with
     their own reader: it follows every relationship, so a part related
     under an `Id` that a later relationship reuses is gated too, though
     the loaded package's relationship map keeps only the later one.
   - A PPTX chart under a content type python-pptx does not register
     loads as a plain part, yet the connector parses its bytes as a
     chart. Those bytes pass the gate first, and a refusal fails the
     deck, as TypeScript's `parseXmlPart` does.

   A member nothing references is not gated, because neither language
   parses it.
7. **Messages.** The gate's reason is the same text in both languages,
   for example `declares encoding "Shift_JIS"`,
   `holds U+0001, which XML does not allow` or
   `holds bytes UTF-8 cannot decode`. Each connector prefixes it with the
   part's name in its own form.
8. **Tests.**
   - `tests/fixtures/xml_text/cases.json` holds the gate's cases as
     base64 bytes with their expected text or reason. Both languages'
     gate tests read it.
   - The XLSX shared fixture and each connector's tests add rewrites of
     real parts, the same rewrites in both languages.
9. **Versions.** Every connector whose output can change bumps its parser
   version: Python DOCX 1.4.0, PPTX 1.6.0, XLSX 1.4.0; TypeScript DOCX
   1.11.0, PPTX 1.13.0, XLSX 1.5.0.

## 3. Consequences

- Files that one language read now fail in that language. Neither Word,
  PowerPoint nor Excel writes such parts, so this hits hand-made or
  damaged files:
  - Python DOCX and PPTX refuse a part that declares a non-UTF encoding
    (lxml decoded it), a DTD (DOCX read the text and dropped the
    entity), `utf8`, or `UTF-8` after a UTF-16 byte order mark.
  - Python XLSX refuses a BOM-less UTF-16 part with no declaration, and
    an ASCII part declaring `utf8`.
  - TypeScript refuses control characters, invalid bytes and mismatched
    declarations that it read before.
- The one case that newly reads is a BOM-less UTF-16 part opening with
  its declaration, in TypeScript.
- Python reads each XML member of a DOCX or PPTX twice, once in lxml and
  once in the gate, and walks the relationships a second time; for DOCX
  that walk re-reads every referenced member, images included. The parts
  are already inside the decompressed-size cap, so the cost is bounded by
  it.
- The repeated walk uses python-docx's `PackageReader` and python-pptx's
  `_PackageLoader` and part-class lookup, some of them private. A release
  that changes them fails the connectors' gate tests rather than
  silently skipping parts.
- A future difference between the two languages' parsers no longer
  decides what is read, as long as it falls under one of these rules. A
  difference past the gate, such as a malformed tag that one parser
  accepts, still needs its own fix and test.

## 4. Rollout

One PR with both languages, the shared fixture and this ADR. The
CHANGELOG names the files that stop reading. Nothing migrates: a
re-ingest under the new parser versions re-reads every file, and a file
that is now `corrupt` is reported as any other corrupt file is.
