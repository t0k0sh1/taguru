/**
 * TesseractOcrAdapter (taguru ADR 0062, issue #1116), with tesseract.js
 * replaced by a fake: these cases pin what happens around the engine — the
 * text rule (the shared fixture the Python twin reads too), dispatch, the
 * bounds and the worker's lifecycle. tesseract-engine.test.ts runs the real
 * engine.
 */

import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { gunzipSync } from "node:zlib";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { ImageConnector } from "../../src/ingest-connectors/image.js";
import { OcrRequest } from "../../src/ingest-connectors/ocr.js";
import {
  TesseractOcrAdapter,
  imageSize,
  normalizeOcrText,
  sublanguages,
} from "../../src/ingest-connectors/tesseract.js";

interface FakeWorker {
  recognize: ReturnType<typeof vi.fn>;
  terminate: ReturnType<typeof vi.fn>;
}

const fake = vi.hoisted(() => ({
  workers: [] as FakeWorker[],
  images: [] as Buffer[],
  createOptions: [] as unknown[],
  createLanguages: [] as string[],
  // What each recognize() call does, in call order; the last one repeats.
  answers: [] as (() => Promise<{ data: { text: string } }>)[],
  canvases: 0,
  // Pages whose getPage() rejects, as pdfjs-dist does for a broken page.
  brokenPages: new Set<number>(),
}));

vi.mock("pdfjs-dist/legacy/build/pdf.mjs", async (importOriginal) => {
  const real = await importOriginal<typeof import("pdfjs-dist/legacy/build/pdf.mjs")>();
  return {
    ...real,
    getDocument: (source: Parameters<typeof real.getDocument>[0]) => {
      const task = real.getDocument(source);
      const promise = task.promise.then((document) => {
        const getPage = document.getPage.bind(document);
        document.getPage = (number: number) =>
          fake.brokenPages.has(number) ? Promise.reject(new Error("Invalid page request.")) : getPage(number);
        return document;
      });
      return new Proxy(task, {
        get(target, property) {
          if (property === "promise") return promise;
          const value: unknown = Reflect.get(target, property, target);
          return typeof value === "function" ? (value as (...args: unknown[]) => unknown).bind(target) : value;
        },
      });
    },
  };
});

vi.mock("tesseract.js", () => {
  const createWorker = vi.fn(async (langs: string, _oem: number, options: unknown) => {
    fake.createLanguages.push(langs);
    fake.createOptions.push(options);
    const worker: FakeWorker = {
      recognize: vi.fn((image: Buffer) => {
        fake.images.push(image);
        const answer = fake.answers.length > 1 ? fake.answers.shift() : fake.answers[0];
        return answer ? answer() : Promise.resolve({ data: { text: "認識 結果\n\f" } });
      }),
      terminate: vi.fn(async () => ({})),
    };
    fake.workers.push(worker);
    return worker;
  });
  return { createWorker, default: { createWorker } };
});

vi.mock("@napi-rs/canvas", async (importOriginal) => {
  const real = await importOriginal<typeof import("@napi-rs/canvas")>();
  return {
    ...real,
    createCanvas: (width: number, height: number) => {
      fake.canvases += 1;
      return real.createCanvas(width, height);
    },
  };
});

const REPO = join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..", "..");
const FIXTURES = join(REPO, "tests", "fixtures", "ocr");
const NORMALIZE = (
  JSON.parse(readFileSync(join(FIXTURES, "normalize.json"), "utf8")) as {
    cases: { name: string; input: string; expected: string }[];
  }
).cases;
const PNG = new Uint8Array(readFileSync(join(FIXTURES, "invoice.png")));
const JPEG = new Uint8Array(readFileSync(join(FIXTURES, "invoice.jpg")));
const PDF = new Uint8Array(readFileSync(join(FIXTURES, "scanned.pdf")));
// The committed images are 1400 x 400; each PDF page renders to 2800 x 800
// at the default 300 DPI.
const IMAGE_PIXELS = 1400 * 400;
const PAGE_PIXELS = 2800 * 800;

const page = (number: number) => ({ kind: "page", value: String(number) });
const IMAGE = { kind: "image", value: "1" };

function request(
  content: Uint8Array,
  contentType: string | null,
  locators: { kind: string; value: string }[] = [],
): OcrRequest {
  return new OcrRequest({ source: "doc", content, contentType, locators });
}

function diagnosticsOf(result: { diagnostics: readonly { code: string; message: string }[] }) {
  return result.diagnostics.map((d) => [d.code, d.message]);
}

beforeEach(() => {
  fake.workers.length = 0;
  fake.images.length = 0;
  fake.createOptions.length = 0;
  fake.createLanguages.length = 0;
  fake.answers.length = 0;
  fake.canvases = 0;
});

afterEach(() => {
  vi.useRealTimers();
});

describe("the text rule", () => {
  it("keeps its cases", () => {
    expect(NORMALIZE.length).toBeGreaterThanOrEqual(15);
  });

  it.each(NORMALIZE.map((c) => [c.name, c] as const))("%s", (_name, c) => {
    expect(normalizeOcrText(c.input)).toBe(c.expected);
  });
});

describe("options and identity", () => {
  it.each(["", "jpn+", "+eng", "jpn eng", "jpn;rm", "../eng"])("refuses languages %j", (languages) => {
    expect(() => new TesseractOcrAdapter({ languages })).toThrow(/languages/);
  });

  it.each([{ dpi: 0 }, { maxPixels: 0 }, { maxPages: 0 }, { pageTimeout: 0 }])(
    "refuses %j",
    (option) => {
      expect(() => new TesseractOcrAdapter(option)).toThrow(/positive/);
    },
  );

  it("names every option that changes the text in its version", () => {
    const adapter = new TesseractOcrAdapter({
      languages: "eng",
      dpi: 200,
      maxPixels: 1000,
      maxPages: 3,
      pageTimeout: 1.5,
    });
    expect(adapter.name).toBe("taguru-tesseract");
    expect(adapter.version).toBe(
      "tesseract.js 7.0.0 (core 7.0.0); data=4.0.0_best_int (eng 1.0.0); lang=eng; dpi=200; " +
        "max_pixels=1000; max_pages=3; page_timeout=1.5",
    );
    expect(new TesseractOcrAdapter().version).toBe(
      "tesseract.js 7.0.0 (core 7.0.0); data=4.0.0_best_int (jpn 1.0.0, eng 1.0.0, jpn_vert 1.0.0); lang=jpn+eng; dpi=300; " +
        "max_pixels=40000000; max_pages=100; page_timeout=60",
    );
  });

  it("names what is missing in its version, without throwing", () => {
    expect(new TesseractOcrAdapter({ languages: "jpn+xyz" }).version).toMatch(
      /\(jpn 1\.0\.0, xyz unavailable, jpn_vert 1\.0\.0\);.*; page_timeout=60; missing=@tesseract\.js-data\/xyz$/,
    );
  });

  it.each([2_147_483.5, Infinity])("refuses a pageTimeout of %s, which a timer cannot hold", (pageTimeout) => {
    expect(() => new TesseractOcrAdapter({ pageTimeout })).toThrow(/at most 2147483 seconds/);
  });

  it("refuses a pageTimeout that is not a number", () => {
    expect(() => new TesseractOcrAdapter({ pageTimeout: NaN })).toThrow(/positive/);
  });

  it("takes the longest pageTimeout a timer can hold", () => {
    expect(() => new TesseractOcrAdapter({ pageTimeout: 2_147_483 })).not.toThrow();
  });
});

describe("imageSize", () => {
  it("reads the committed PNG and JPEG", () => {
    expect(imageSize(PNG)).toEqual({ width: 1400, height: 400 });
    expect(imageSize(JPEG)).toEqual({ width: 1400, height: 400 });
  });

  it("walks fill bytes, standalone markers and other segments to a progressive frame", () => {
    const jpeg = new Uint8Array([
      0xff, 0xd8, // start of image
      0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, // APP0, 2 bytes of payload
      0xff, 0xff, 0xd0, // a fill byte, then RST0 (no segment)
      0xff, 0xc4, 0x00, 0x02, // DHT, which is not a frame
      0xff, 0xc2, 0x00, 0x0b, 0x08, 0x01, 0x2c, 0x02, 0x58, 0x01, 0x01, 0x11, 0x00, // SOF2
    ]);
    expect(imageSize(jpeg)).toEqual({ width: 600, height: 300 });
  });

  it.each([
    ["a PNG cut inside its header", PNG.subarray(0, 20)],
    ["a PNG whose first chunk is not IHDR", Uint8Array.from([...PNG.subarray(0, 12), 0x41, 0x41, 0x41, 0x41, ...PNG.subarray(16, 24)])],
    ["a JPEG that reaches its scan with no frame", Uint8Array.from([0xff, 0xd8, 0xff, 0xda, 0x00, 0x02, 0x00, 0x00])],
    ["a JPEG cut inside its frame", Uint8Array.from([0xff, 0xd8, 0xff, 0xc0, 0x00, 0x0b, 0x08, 0x01])],
    ["a JPEG with a segment shorter than its length field", Uint8Array.from([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x01, 0x00, 0x00])],
    ["a JPEG whose segments lose their marker", Uint8Array.from([0xff, 0xd8, 0x00, 0xe0, 0x00, 0x02, 0x00, 0x00])],
    ["neither", Uint8Array.from([0x47, 0x49, 0x46, 0x38])],
  ])("is null for %s", (_name, content) => {
    expect(imageSize(content)).toBeNull();
  });
});

describe("sublanguages", () => {
  const data = (code: string) => {
    const manifest = createRequire(import.meta.url).resolve(`@tesseract.js-data/${code}/package.json`);
    return new Uint8Array(gunzipSync(readFileSync(join(dirname(manifest), "4.0.0_best_int", `${code}.traineddata.gz`))));
  };

  it("reads what a language's own config loads with it", () => {
    expect(sublanguages(data("jpn"))).toEqual(["jpn_vert"]);
    expect(sublanguages(data("eng"))).toEqual([]);
  });

  /** A .traineddata file with `config` as component 0 and one more after it. */
  function traineddata(config: string, offsets?: bigint[]): Uint8Array {
    const body = new TextEncoder().encode(config);
    const header = new DataView(new ArrayBuffer(4 + 2 * 8));
    header.setInt32(0, 2, true);
    const [first, second] = offsets ?? [20n, BigInt(20 + body.length)];
    header.setBigInt64(4, first!, true);
    header.setBigInt64(12, second!, true);
    return Uint8Array.from([...new Uint8Array(header.buffer), ...body, 0x00, 0x01]);
  }

  it.each([
    ["one", "tessedit_load_sublangs aze_cyrl\nother 1\n", ["aze_cyrl"]],
    ["several, indented", "x 1\n  tessedit_load_sublangs\tjpn_vert+chi_sim\n", ["jpn_vert", "chi_sim"]],
    ["commented out", "# tessedit_load_sublangs srp\n", []],
    ["a name that is not a code", "tessedit_load_sublangs ../x\n", []],
    ["none", "language_model_ngram_on 1\n", []],
  ])("reads %s", (_name, config, expected) => {
    expect(sublanguages(traineddata(config))).toEqual(expected);
  });

  it("is empty for data with no config", () => {
    expect(sublanguages(traineddata("tessedit_load_sublangs x\n", [-1n, 20n]))).toEqual([]);
  });

  it.each([
    ["too short", new Uint8Array(4)],
    ["a component past the end", traineddata("tessedit_load_sublangs x\n", [9999n, 10000n])],
    ["a component inside the header", traineddata("tessedit_load_sublangs x\n", [4n, 20n])],
    ["no component at all", traineddata("x", [-1n, -1n])],
    ["an impossible component count", Uint8Array.from([0xff, 0xff, 0xff, 0x7f, ...new Uint8Array(16)])],
    ["random bytes", Uint8Array.from({ length: 5000 }, (_, index) => (index * 7919 + 13) % 256)],
  ])("is null for %s, which is not language data", (_name, content) => {
    expect(sublanguages(content)).toBeNull();
  });
});

describe("dispatch", () => {
  it("calls an unknown content type unsupported", async () => {
    const result = await new TesseractOcrAdapter().recognize(request(PNG, "image/gif"));
    expect(result.texts).toEqual([]);
    expect(diagnosticsOf(result)).toEqual([["unsupported_format", "OCR reads PDF, PNG and JPEG; got image/gif"]]);
    expect(fake.workers).toEqual([]);
  });

  it("dispatches content without a type by its signature", async () => {
    const adapter = new TesseractOcrAdapter();
    for (const content of [PNG, JPEG]) {
      const result = await adapter.recognize(request(content, null));
      expect(result.texts.map((t) => [t.locator, t.text])).toEqual([[IMAGE, "認識結果"]]);
    }
    const pdf = await adapter.recognize(request(PDF, null));
    expect(pdf.texts.map((t) => t.locator)).toEqual([page(1), page(2)]);
    const gif = await adapter.recognize(request(new TextEncoder().encode("GIF89a"), null));
    expect(diagnosticsOf(gif)).toEqual([
      ["unsupported_format", "OCR reads PDF, PNG and JPEG; got content with no known signature"],
    ]);
  });

  it("answers an image's one locator with the image's own bytes", async () => {
    const result = await new TesseractOcrAdapter().recognize(request(PNG, "image/png", [IMAGE]));
    expect(result.texts.map((t) => [t.locator, t.text])).toEqual([[IMAGE, "認識結果"]]);
    expect(result.diagnostics).toEqual([]);
    expect(new Uint8Array(fake.images[0]!)).toEqual(PNG);
  });

  it("does not read an image asked for another locator", async () => {
    const result = await new TesseractOcrAdapter().recognize(request(PNG, "image/png", [page(1)]));
    expect(result.texts).toEqual([]);
    expect(result.diagnostics.map((d) => d.code)).toEqual(["partial_extraction"]);
    expect(fake.workers).toEqual([]);
  });

  it("answers the pages a PDF is asked for, rendered as PNG", async () => {
    const result = await new TesseractOcrAdapter().recognize(request(PDF, "application/pdf", [page(2)]));
    expect(result.texts.map((t) => t.locator)).toEqual([page(2)]);
    expect(fake.images).toHaveLength(1);
    expect(imageSize(new Uint8Array(fake.images[0]!))).toEqual({ width: 2800, height: 800 });
  });

  it("ignores locators a PDF has no page for", async () => {
    const locators = [page(3), IMAGE, page(0), { kind: "page", value: "x" }, page(1), page(1)];
    const result = await new TesseractOcrAdapter().recognize(request(PDF, "application/pdf", locators));
    expect(result.texts.map((t) => t.locator)).toEqual([page(1)]);
    expect(diagnosticsOf(result)).toEqual([
      ["partial_extraction", "OCR ignored locator(s) the 2-page PDF has no page for: page 3, image 1, page 0, page x"],
    ]);
    expect(fake.images).toHaveLength(1);
  });

  it("calls undecodable content corrupt", async () => {
    const adapter = new TesseractOcrAdapter();
    const image = await adapter.recognize(request(PNG.subarray(0, 12), "image/png"));
    const pdf = await adapter.recognize(request(new TextEncoder().encode("%PDF-1.7 broken"), "application/pdf"));
    expect(image.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
    expect(pdf.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
    expect([...image.texts, ...pdf.texts]).toEqual([]);
    expect(fake.workers).toEqual([]);
  });

  it.each(
    ["gif", "bmp", "tiff", "webp"].flatMap((suffix) => [
      [suffix, "image/png"],
      [suffix, "image/jpeg"],
    ]),
  )("calls a %s labelled %s corrupt", async (suffix, contentType) => {
    const content = new Uint8Array(readFileSync(join(FIXTURES, "not-png-or-jpeg", `image.${suffix}`)));
    const result = await new TesseractOcrAdapter().recognize(request(content, contentType));
    expect(diagnosticsOf(result)).toEqual([["corrupt", "OCR could not open the image: its header gives no size"]]);
    expect(result.texts).toEqual([]);
    expect(fake.workers).toEqual([]);
  });

  it.each([
    ["PNG", [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]],
    ["JPEG", [0xff, 0xd8, 0xff]],
  ])("calls another format behind a %s signature corrupt", async (_name, signature) => {
    const content = new Uint8Array(786432);
    content.set(signature);
    content.set(new TextEncoder().encode("PCD_"), 2048);
    const result = await new TesseractOcrAdapter().recognize(request(content, "image/png"));
    expect(result.diagnostics.map((d) => d.code)).toEqual(["corrupt"]);
    expect(result.texts).toEqual([]);
    expect(fake.workers).toEqual([]);
  });

  it("reports an image the engine cannot decode, and starts a new worker after it", async () => {
    fake.answers.push(
      () => Promise.reject(new Error("Error attempting to read image.")),
      () => Promise.resolve({ data: { text: "二 ページ 目" } }),
    );
    const result = await new TesseractOcrAdapter().recognize(request(PDF, "application/pdf"));
    expect(result.texts.map((t) => [t.locator, t.text])).toEqual([[page(2), "二ページ目"]]);
    expect(diagnosticsOf(result)).toEqual([
      ["partial_extraction", "OCR could not decode page 1: Error: Error attempting to read image."],
    ]);
    expect(fake.workers).toHaveLength(2);
    expect(fake.workers[0]!.terminate).toHaveBeenCalled();
  });

  it("reports a page that will not load, and still reads the next one", async () => {
    fake.brokenPages.add(1);
    try {
      const result = await new TesseractOcrAdapter().recognize(request(PDF, "application/pdf"));
      expect(result.texts.map((t) => t.locator)).toEqual([page(2)]);
      expect(diagnosticsOf(result)).toEqual([
        ["partial_extraction", "OCR could not open page 1: Error: Invalid page request."],
      ]);
    } finally {
      fake.brokenPages.clear();
    }
  });

  it("returns no text for a blank recognition", async () => {
    fake.answers.push(() => Promise.resolve({ data: { text: " \n\f" } }));
    const result = await new TesseractOcrAdapter().recognize(request(PNG, "image/png"));
    expect(result.texts).toEqual([]);
    expect(result.diagnostics).toEqual([]);
  });
});

describe("bounds, before the work", () => {
  it("never hands an image over the pixel bound to the engine", async () => {
    const adapter = new TesseractOcrAdapter({ maxPixels: IMAGE_PIXELS - 1 });
    const result = await adapter.recognize(request(PNG, "image/png"));
    expect(result.texts).toEqual([]);
    expect(diagnosticsOf(result)).toEqual([
      [
        "partial_extraction",
        `OCR skipped the image: ${IMAGE_PIXELS} pixels is over the ${IMAGE_PIXELS - 1}-pixel limit`,
      ],
    ]);
    expect(fake.workers).toEqual([]);
  });

  it("reads an image at the pixel bound", async () => {
    const result = await new TesseractOcrAdapter({ maxPixels: IMAGE_PIXELS }).recognize(request(PNG, "image/png"));
    expect(result.texts).toHaveLength(1);
  });

  it("never renders a page over the pixel bound", async () => {
    const adapter = new TesseractOcrAdapter({ maxPixels: PAGE_PIXELS - 1 });
    const result = await adapter.recognize(request(PDF, "application/pdf", [page(1)]));
    expect(result.texts).toEqual([]);
    expect(diagnosticsOf(result)).toEqual([
      ["partial_extraction", `OCR skipped page 1: ${PAGE_PIXELS} pixels is over the ${PAGE_PIXELS - 1}-pixel limit`],
    ]);
    expect(fake.canvases).toBe(0);
    expect(fake.workers).toEqual([]);
  });

  it("sizes a page by the DPI", async () => {
    // 150 DPI renders a 672 x 192-point page at 1400 x 400.
    const adapter = new TesseractOcrAdapter({ dpi: 150, maxPixels: IMAGE_PIXELS });
    const result = await adapter.recognize(request(PDF, "application/pdf", [page(1)]));
    expect(result.texts).toHaveLength(1);
    expect(imageSize(new Uint8Array(fake.images[0]!))).toEqual({ width: 1400, height: 400 });
  });

  it("never renders pages past the page bound", async () => {
    const result = await new TesseractOcrAdapter({ maxPages: 1 }).recognize(request(PDF, "application/pdf"));
    expect(result.texts.map((t) => t.locator)).toEqual([page(1)]);
    expect(diagnosticsOf(result)).toEqual([["partial_extraction", "OCR skipped page(s) 2: over the 1-page limit"]]);
    expect(fake.canvases).toBe(1);
  });

  it("follows the request's order for the page bound", async () => {
    const result = await new TesseractOcrAdapter({ maxPages: 1 }).recognize(
      request(PDF, "application/pdf", [page(2), page(1)]),
    );
    expect(result.texts.map((t) => t.locator)).toEqual([page(2)]);
    expect(result.diagnostics[0]!.message).toBe("OCR skipped page(s) 1: over the 1-page limit");
  });

  it("terminates a worker that runs out of time and starts a new one for the next unit", async () => {
    fake.answers.push(
      () => new Promise(() => undefined),
      () => Promise.resolve({ data: { text: "二 ページ 目" } }),
    );
    const result = await new TesseractOcrAdapter({ pageTimeout: 0.05 }).recognize(request(PDF, "application/pdf"));
    expect(result.texts.map((t) => [t.locator, t.text])).toEqual([[page(2), "二ページ目"]]);
    expect(diagnosticsOf(result)).toEqual([["partial_extraction", "OCR gave up on page 1 after 0.05 seconds"]]);
    expect(fake.workers).toHaveLength(2);
    expect(fake.workers[0]!.terminate).toHaveBeenCalled();
  });
});

describe("the worker", () => {
  it("starts with the languages asked for, then those their data loads with them", async () => {
    await new TesseractOcrAdapter().recognize(request(PNG, "image/png"));
    await new TesseractOcrAdapter({ languages: "eng+jpn_vert+jpn" }).recognize(request(PNG, "image/png"));
    await new TesseractOcrAdapter({ languages: "eng" }).recognize(request(PNG, "image/png"));
    expect(fake.createLanguages).toEqual(["jpn+eng+jpn_vert", "eng+jpn_vert+jpn", "eng"]);
  });

  it("is given a local language folder, no cache, and an error handler", async () => {
    await new TesseractOcrAdapter().recognize(request(PNG, "image/png"));
    expect(fake.createOptions).toEqual([
      { langPath: expect.any(String), cacheMethod: "none", gzip: true, errorHandler: expect.any(Function) },
    ]);
  });

  it("is terminated, and its language folder removed, when the request ends", async () => {
    const { existsSync } = await import("node:fs");
    await new TesseractOcrAdapter().recognize(request(PDF, "application/pdf"));
    expect(fake.workers).toHaveLength(1);
    expect(fake.workers[0]!.terminate).toHaveBeenCalledTimes(1);
    const { langPath } = fake.createOptions[0] as { langPath: string };
    expect(existsSync(langPath)).toBe(false);
  });

  it("puts each language's best_int data into the folder", async () => {
    const { readdirSync } = await import("node:fs");
    let listed: string[] = [];
    let placed: Buffer | null = null;
    fake.answers.push(() => {
      const { langPath } = fake.createOptions[0] as { langPath: string };
      listed = readdirSync(langPath).sort();
      // Read through the link, so a copy (where links are not allowed)
      // passes the same check.
      placed = readFileSync(join(langPath, "jpn.traineddata.gz"));
      return Promise.resolve({ data: { text: "" } });
    });
    await new TesseractOcrAdapter().recognize(request(PNG, "image/png"));
    expect(listed).toEqual(["eng.traineddata.gz", "jpn.traineddata.gz", "jpn_vert.traineddata.gz"]);
    const manifest = createRequire(import.meta.url).resolve("@tesseract.js-data/jpn/package.json");
    expect(placed).toEqual(readFileSync(join(dirname(manifest), "4.0.0_best_int", "jpn.traineddata.gz")));
  });

  it("rejects when a language has no data package, and the connector names it", async () => {
    const adapter = new TesseractOcrAdapter({ languages: "jpn+xyz" });
    await expect(adapter.recognize(request(PNG, "image/png"))).rejects.toThrow(
      "TesseractOcrAdapter reads 'xyz' from @tesseract.js-data/xyz — install with npm install @tesseract.js-data/xyz",
    );
    const { mkdtempSync, writeFileSync, rmSync } = await import("node:fs");
    const { tmpdir } = await import("node:os");
    const dir = mkdtempSync(join(tmpdir(), "taguru-tesseract-"));
    try {
      const file = join(dir, "invoice.png");
      writeFileSync(file, PNG);
      const document = await new ImageConnector({ ocrAdapter: adapter }).read(file);
      expect(document.text).toBe("");
      expect(document.diagnostics.map((d) => d.code)).toEqual(["ocr_required"]);
      expect(document.diagnostics[0]!.message).toContain("OCR adapter failed: ");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  it.each([
    ["an image over the pixel limit", { maxPixels: 1 }, request(PNG, "image/png")],
    ["content it does not read", {}, request(PNG, "image/gif")],
    ["a PDF, before rendering a page", {}, request(PDF, "application/pdf")],
  ])("rejects a missing language before reading %s", async (_name, options, ocrRequest) => {
    await expect(new TesseractOcrAdapter({ ...options, languages: "xyz" }).recognize(ocrRequest)).rejects.toThrow(
      "TesseractOcrAdapter reads 'xyz' from @tesseract.js-data/xyz",
    );
    expect(fake.canvases).toBe(0);
    expect(fake.workers).toHaveLength(0);
  });
});
