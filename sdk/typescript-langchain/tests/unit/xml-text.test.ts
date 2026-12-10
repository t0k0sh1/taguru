/**
 * The XML gate every OOXML part passes (issue #1171), against the fixture
 * the Python twin's `test_xml_text.py` reads too.
 */
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

import { xmlText } from "../../src/ingest-connectors/xml-text.js";

interface Case {
  name: string;
  bytes: string;
  expected: { text: string } | { error: string };
}

const CASES = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/xml_text/cases.json"),
    "utf-8",
  ),
) as Case[];

describe("xmlText", () => {
  it("the fixture keeps its cases", () => {
    expect(CASES.length).toBeGreaterThanOrEqual(30);
  });

  it.each(CASES.map((testCase) => [testCase.name, testCase] as const))(
    "%s",
    (_name, testCase) => {
      expect(xmlText(new Uint8Array(Buffer.from(testCase.bytes, "base64")))).toEqual(
        testCase.expected,
      );
    },
  );
});
