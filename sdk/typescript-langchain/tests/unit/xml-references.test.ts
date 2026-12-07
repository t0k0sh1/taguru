import { describe, expect, test } from "vitest";

import { resolveReferences } from "../../src/ingest-connectors/xml-references.js";

describe("resolveReferences (issue #1152)", () => {
  test.each([
    ["no reference", "<a>text</a>", "<a>text</a>"],
    ["the predefined entities", "<a b='&apos;&quot;'>&lt;&gt;&amp;</a>", "<a b='&apos;&quot;'>&lt;&gt;&amp;</a>"],
    ["decimal and hex references", "<a b='&#26376;'>&#26376;&#x6708;</a>", "<a b='月'>月月</a>"],
    ["a reference past the Basic Multilingual Plane", "<a>&#x1F600;</a>", "<a>😀</a>"],
    ["tab, line feed and carriage return", "<a>&#9;&#xA;&#13;</a>", "<a>\t\n\r</a>"],
    ["the edges of the allowed ranges", "<a>&#x20;&#xD7FF;&#xE000;&#xFFFD;&#x10FFFF;</a>", "<a> \u{D7FF}\u{E000}\u{FFFD}\u{10FFFF}</a>"],
    // The parser decodes the predefined entity afterwards, once.
    ["markup characters", "<a>&#60;&#38;&#62;&#34;&#39;</a>", "<a>&lt;&amp;&gt;&quot;&apos;</a>"],
    ["an escaped reference", "<a>&amp;#26376;&#38;amp;&#x26;amp;</a>", "<a>&amp;#26376;&amp;amp;&amp;amp;</a>"],
    ["leading zeros, however many", `<a>&#x${"0".repeat(40)}41;&#${"0".repeat(40)}65;</a>`, "<a>AA</a>"],
    ["a CDATA section", "<a><![CDATA[&nbsp;&#0; & ]]>&#65;</a>", "<a><![CDATA[&nbsp;&#0; & ]]>A</a>"],
    ["a comment", "<a><!-- &nbsp; & -->&#65;</a>", "<a><!-- &nbsp; & -->A</a>"],
    ["a processing instruction", "<?pi &nbsp;?><a>&#65;</a>", "<?pi &nbsp;?><a>A</a>"],
    ["a document type declaration", "<!DOCTYPE a [<!ENTITY e '&#0;'>]><a>&#65;</a>", "<!DOCTYPE a [<!ENTITY e '&#0;'>]><a>A</a>"],
    ["a document type declaration with no internal subset", "<!DOCTYPE a><a>&#65;</a>", "<!DOCTYPE a><a>A</a>"],
  ])("decodes %s", (_label, text, resolved) => {
    expect(resolveReferences(text)).toEqual({ text: resolved });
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
    ["<a>&#1a;</a>", "reference to invalid character &#1a;"],
    ["<a>&amp</a>", 'unterminated reference "&amp"'],
    ["<a><![CDATA[x]]>&nbsp;</a>", "undefined entity &nbsp;"],
    ["<a/><![CDATA[x &amp;", "unterminated <![CDATA["],
    ["<a/><!-- x &amp;", "unterminated <!--"],
    ["<a/><?pi x &amp;", "unterminated <?"],
    ["<!DOCTYPE a [ x &amp;", "unterminated <!DOCTYPE"],
  ])("refuses %s", (text, error) => {
    expect(resolveReferences(text)).toEqual({ error });
  });

  test("takes time in proportion to the text", () => {
    // Each of these once restarted a search to the end of the text.
    const inputs = [
      "<a/>" + "<![CDATA[".repeat(200_000) + "&amp;",
      "<a>" + "<b/>".repeat(200_000) + "&amp;</a>",
      "<a>" + "&#65;".repeat(200_000) + "</a>",
    ];
    const started = performance.now();
    for (const input of inputs) {
      resolveReferences(input);
    }
    expect(performance.now() - started).toBeLessThan(1000);
  });
});
