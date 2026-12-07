import { describe, expect, test } from "vitest";

import { invalidReference } from "../../src/ingest-connectors/xml-references.js";

describe("invalidReference (issue #1152)", () => {
  test.each([
    ["no reference", "<a>text</a>"],
    ["the predefined entities", "<a b='&apos;&quot;'>&lt;&gt;&amp;</a>"],
    ["decimal and hex references", "<a>&#26376;&#x6708;</a>"],
    ["tab, line feed and carriage return", "<a>&#9;&#xA;&#13;</a>"],
    ["the edges of the allowed ranges", "<a>&#x20;&#xD7FF;&#xE000;&#xFFFD;&#x10000;&#x10FFFF;</a>"],
    ["leading zeros", "<a>&#x0000000000041;&#00065;</a>"],
    ["a CDATA section", "<a><![CDATA[&nbsp;&#0; & ]]></a>"],
    ["a comment", "<a><!-- &nbsp; & --></a>"],
    ["a processing instruction", "<?pi &nbsp;?><a/>"],
    ["a document type declaration", "<!DOCTYPE a [<!ENTITY e '&#0;'>]><a/>"],
  ])("allows %s", (_label, text) => {
    expect(invalidReference(text)).toBeNull();
  });

  test.each([
    ["<a>&nbsp;</a>", "undefined entity &nbsp;"],
    ["<a b='&foo;'/>", "undefined entity &foo;"],
    ["<a>&#0;</a>", "reference to invalid character &#0;"],
    ["<a>&#x1F;</a>", "reference to invalid character &#x1F;"],
    ["<a>&#xD800;</a>", "reference to invalid character &#xD800;"],
    ["<a>&#xFFFE;</a>", "reference to invalid character &#xFFFE;"],
    ["<a>&#x110000;</a>", "reference to invalid character &#x110000;"],
    ["<a>&#99999999999999999999;</a>", "reference to invalid character &#99999999999999999999;"],
    ["<a>&#x;</a>", "reference to invalid character &#x;"],
    // XML writes a hex reference with a lowercase x only.
    ["<a>&#X41;</a>", "reference to invalid character &#X41;"],
    ["<a>&amp</a>", 'unterminated reference "&amp"'],
    ["<a><![CDATA[x]]>&nbsp;</a>", "undefined entity &nbsp;"],
  ])("refuses %s", (text, message) => {
    expect(invalidReference(text)).toBe(message);
  });
});
