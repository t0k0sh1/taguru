/**
 * Markdown pipe tables (taguru ADR 0060) against the fixture file the Rust
 * and Python implementations read too.
 */

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { describe, expect, it } from "vitest";

import { isBlankLine, labeledDocument, splitParagraphs } from "../../src/extract.js";
import {
  hasTable,
  headerCells,
  separateTables,
  tableParagraphs,
} from "../../src/markdown-tables.js";

interface Case {
  name: string;
  input: string;
  separated: string;
  table_paragraphs: number[];
}

// tests/unit/ -> repo root: the same depth as extract.test.ts's fixtures.
const CASES = join(
  dirname(fileURLToPath(import.meta.url)),
  "../../../../tests/fixtures/markdown_tables/cases.json",
);

describe("markdown tables", () => {
  const cases = JSON.parse(readFileSync(CASES, "utf-8")) as Case[];

  it("the fixture file keeps its cases", () => {
    expect(cases.length).toBeGreaterThanOrEqual(20);
  });

  it.each(cases.map((testCase) => [testCase.name, testCase] as const))(
    "%s separates and locates as written",
    (_name, testCase) => {
      const separated = separateTables(testCase.input);
      expect(separated).toBe(testCase.separated);
      expect(separateTables(separated)).toBe(separated);
      expect(tableParagraphs(separated)).toEqual(testCase.table_paragraphs);
    },
  );
});

interface HeaderCase {
  name: string;
  text: string;
  cap: number;
  labeled: string;
}

interface HasTableCase {
  name: string;
  text: string;
  has_table: boolean;
}

// Port of tables.rs the_shared_has_table_cases_judge_as_written.
describe("hasTable", () => {
  const cases = JSON.parse(
    readFileSync(join(dirname(CASES), "has_table.json"), "utf-8"),
  ) as HasTableCase[];

  it("the fixture file keeps its cases", () => {
    expect(cases.length).toBeGreaterThanOrEqual(12);
  });

  it.each(cases.map((testCase) => [testCase.name, testCase] as const))(
    "%s judges as written",
    (_name, testCase) => {
      expect(hasTable(testCase.text)).toBe(testCase.has_table);
    },
  );
});

describe("the repeated table header", () => {
  const cases = JSON.parse(
    readFileSync(join(dirname(CASES), "header_repeat.json"), "utf-8"),
  ) as HeaderCase[];

  it("the fixture file keeps its cases", () => {
    expect(cases.length).toBeGreaterThanOrEqual(7);
  });

  it.each(cases.map((testCase) => [testCase.name, testCase] as const))(
    "%s labels as written",
    (_name, testCase) => {
      expect(labeledDocument(testCase.text, testCase.cap)).toBe(testCase.labeled);
    },
  );
});

describe("isBlankLine", () => {
  it("judges a line blank as src/paragraph.rs does, not as trim() does", () => {
    // U+0085 is Unicode White_Space (Rust counts it); U+FEFF is not (trim()
    // strips it).
    expect(isBlankLine("\u0085")).toBe(true);
    expect(isBlankLine("﻿")).toBe(false);
    expect(isBlankLine(" \t　")).toBe(true);
    expect(isBlankLine("")).toBe(true);
    expect(splitParagraphs("a\n\u0085\nb")).toEqual(["a", "b"]);
    expect(splitParagraphs("a\n﻿\nb")).toEqual(["a\n﻿\nb"]);
  });
});

describe("headerCells", () => {
  // Port of tables.rs header_cells_reads_only_the_header_line_of_each_labeled_block.
  it("reads only the header line of each labeled block", () => {
    const segment =
      "[0] 部品 | 幅\n--- | ---\nQuill | 12 mm\n\n" +
      "[1] |  色 |\t| 重 |\n| 赤 | 3 |\n\n" +
      "[x] | 偽 |\n\n[] | 無 |\n\n" +
      "[2] |\n\n" +
      "[4] 片 | 側 |\n\n[5] | 左 | 右\n\n" +
      "| 外 |\n\n" +
      "[3] 本文 | 中";
    expect([...headerCells(segment)].sort()).toEqual(["幅", "色", "部品", "重"].sort());
  });
});
