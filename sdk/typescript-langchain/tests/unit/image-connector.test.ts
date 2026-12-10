/**
 * ImageConnector (taguru ADR 0062, issue #1116) against the shared fixture
 * the Python twin reads too. A fake adapter stands in for an OCR engine:
 * these cases pin the handling around the engine, never a recognition
 * result.
 */

import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { Diagnostic } from "../../src/ingest-connectors/document.js";
import { ImageConnector, PARSER_VERSION } from "../../src/ingest-connectors/image.js";
import {
  type OcrAdapter,
  OcrRecoveredText,
  type OcrRequest,
  OcrResult,
} from "../../src/ingest-connectors/ocr.js";

interface AdapterSpec {
  recover?: string;
  texts?: [string, string, string][];
  raise?: string;
  diagnostics?: [string, string][];
}

interface Case {
  name: string;
  file_name: string;
  content_hex: string;
  options: { min_chars?: number };
  adapter: AdapterSpec | null;
  expected: {
    text: string;
    locators: [number, string, string][];
    content_type: string | null;
    diagnostics: [string, string][];
    requests: { content_type: string | null; locators: [string, string][] }[];
  };
}

const CASES = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), "../../../../tests/fixtures/image/cases.json"),
    "utf-8",
  ),
) as Case[];

/** Answers as a case's `adapter` entry says: recover one text for the
 * requested locator, return fixed units, or reject. */
class FixtureAdapter implements OcrAdapter {
  readonly name = "fixture-ocr";
  readonly requests: OcrRequest[] = [];

  constructor(
    private readonly spec: AdapterSpec,
    readonly version = "1.0.0",
  ) {}

  async recognize(request: OcrRequest): Promise<OcrResult> {
    this.requests.push(request);
    if (this.spec.raise !== undefined) {
      throw new Error(this.spec.raise);
    }
    const texts =
      this.spec.texts !== undefined
        ? this.spec.texts.map(
            ([kind, value, text]) => new OcrRecoveredText({ locator: { kind, value }, text }),
          )
        : request.locators.map(
            (locator) => new OcrRecoveredText({ locator, text: this.spec.recover! }),
          );
    const diagnostics = (this.spec.diagnostics ?? []).map(
      ([code, message]) =>
        new Diagnostic({ code: code as Diagnostic["code"], message, source: request.source }),
    );
    return new OcrResult({ texts, diagnostics });
  }
}

function hexBytes(hex: string): Uint8Array {
  return Uint8Array.from(hex.match(/../g) ?? [], (pair) => Number.parseInt(pair, 16));
}

describe("ImageConnector", () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "taguru-image-"));
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it("the fixture keeps its cases", () => {
    expect(CASES.length).toBeGreaterThanOrEqual(12);
  });

  it.each(CASES.map((testCase) => [testCase.name, testCase] as const))(
    "%s reads as written",
    async (_name, testCase) => {
      const path = join(dir, testCase.file_name);
      writeFileSync(path, hexBytes(testCase.content_hex));
      const adapter = testCase.adapter !== null ? new FixtureAdapter(testCase.adapter) : null;
      const document = await new ImageConnector({
        ocrAdapter: adapter,
        ...(testCase.options.min_chars !== undefined
          ? { minChars: testCase.options.min_chars }
          : {}),
      }).read(path);
      const expected = testCase.expected;

      expect(document.diagnostics.map((d) => [d.code, d.message])).toEqual(expected.diagnostics);
      expect(document.text).toBe(expected.text);
      expect(
        document.locators.map((entry) => [entry.paragraph, entry.locator.kind, entry.locator.value]),
      ).toEqual(expected.locators);
      expect(document.metadata.contentType).toBe(expected.content_type);
      const requests = adapter?.requests ?? [];
      expect(
        requests.map((request) => ({
          content_type: request.contentType,
          locators: request.locators.map((locator) => [locator.kind, locator.value]),
        })),
      ).toEqual(expected.requests);
      for (const request of requests) {
        expect(request.content).toEqual(new Uint8Array(readFileSync(path)));
        expect(request.source).toBe(document.source);
      }
    },
  );

  it("reports the file cap as content_too_large", async () => {
    const path = join(dir, "big.png");
    writeFileSync(path, new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, ...Array(100).fill(0)]));
    const document = await new ImageConnector({ maxFileBytes: 50 }).read(path);
    expect(document.diagnostics.map((d) => d.code)).toEqual(["content_too_large"]);
  });

  it("reports a missing file as unreadable", async () => {
    const document = await new ImageConnector().read(join(dir, "missing.png"));
    expect(document.diagnostics.map((d) => d.code)).toEqual(["unreadable"]);
  });

  it("puts the adapter identity into the options digest", async () => {
    const digests = new Set([
      await new ImageConnector().parseOptionsDigest(),
      await new ImageConnector({ ocrAdapter: new FixtureAdapter({ recover: "x" }) }).parseOptionsDigest(),
      await new ImageConnector({
        ocrAdapter: new FixtureAdapter({ recover: "x" }, "2.0.0"),
      }).parseOptionsDigest(),
      await new ImageConnector({ minChars: 5 }).parseOptionsDigest(),
    ]);
    expect(digests.size).toBe(4);
  });

  it("has its parser identity and suffixes", () => {
    const connector = new ImageConnector();
    expect(connector.parser).toBe("taguru-image-connector");
    expect(connector.parserVersion).toBe(PARSER_VERSION);
    expect(PARSER_VERSION).toBe("1.1.0");
    expect(connector.supports("a.png") && connector.supports("a.JPG")).toBe(true);
    expect(connector.supports("a.tiff") || connector.supports("a.gif")).toBe(false);
  });
});
