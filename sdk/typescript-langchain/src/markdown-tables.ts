/**
 * Markdown pipe tables (taguru ADR 0060, issue #1114): a table in a `.md`
 * document becomes its own paragraph — `separateTables` inserts the blank
 * lines it is missing — and carries a `table` locator (`tableParagraphs`).
 * The paragraph split itself (`splitParagraphs`) is untouched.
 *
 * The mirror of src/extract/tables.rs and the Python SDK's
 * `_markdown_tables.py`; all three read the shared fixture file
 * `tests/fixtures/markdown_tables/cases.json`.
 */

import { isBlankLine } from "./extract.js";

interface Line {
  content: string;
  terminator: string;
}

/**
 * `text` with one empty line inserted before every table whose header
 * follows a non-blank line, and after every table followed by a non-blank
 * line (ADR 0060 §2.3). The inserted line ends the way the line before it
 * ends. Idempotent.
 */
export function separateTables(text: string): string {
  const lines = splitLines(text);
  const tables = tableRanges(lines);
  const firsts = new Set(tables.map(([first]) => first));
  const lasts = new Set(tables.map(([, last]) => last));
  let out = "";
  lines.forEach((line, index) => {
    if (firsts.has(index) && index > 0 && !isBlankLine(lines[index - 1]!.content)) {
      out += lines[index - 1]!.terminator;
    }
    out += line.content + line.terminator;
    if (lasts.has(index) && index + 1 < lines.length && !isBlankLine(lines[index + 1]!.content)) {
      out += line.terminator;
    }
  });
  return out;
}

/**
 * The paragraph index (`splitParagraphs`'s) of every table in `text`, in
 * document order — the `table` locator's value is a table's 1-based
 * position in this list (ADR 0060 §2.5). Only a table that starts a
 * paragraph is listed, which every table in `separateTables`'s output does.
 */
export function tableParagraphs(text: string): number[] {
  const lines = splitLines(text);
  const paragraphOf = new Map<number, number>();
  let paragraphs = 0;
  let previousBlank = true;
  lines.forEach((line, index) => {
    const blank = isBlankLine(line.content);
    if (!blank && previousBlank) {
      paragraphOf.set(index, paragraphs);
      paragraphs += 1;
    }
    previousBlank = blank;
  });
  return tableRanges(lines)
    .map(([first]) => paragraphOf.get(first))
    .filter((paragraph): paragraph is number => paragraph !== undefined);
}

/**
 * The lines a paragraph repeats at the head of every later piece when it is
 * cut (ADR 0060 §2.6), terminators included: its header and delimiter lines
 * when it opens with a Markdown table, its first line when that line starts
 * and ends with `|` (the rows the DOCX, PPTX and HTML connectors write, with
 * no delimiter line), and `null` for any other paragraph. Only the first line
 * is read for the second shape, so a row cut mid-line or a cell holding a line
 * break keeps the header.
 */
export function tableHeader(paragraph: string): string | null {
  const lines = splitLines(paragraph);
  const first = lines[0];
  if (first === undefined) {
    return null;
  }
  const firstLength = first.content.length + first.terminator.length;
  const second = lines[1];
  if (second !== undefined && startsTable(first.content, second.content)) {
    return paragraph.slice(0, firstLength + second.content.length + second.terminator.length);
  }
  if (isClosedRow(first.content)) {
    return paragraph.slice(0, firstLength);
  }
  return null;
}

/** Whether `text` holds a table: a Markdown table (a header directly
 * followed by its delimiter line, outside a code fence) or a line closed by
 * `|` at both ends (the rows the connectors write, with no delimiter line).
 * The extraction prompt states its table rule only for such a segment
 * (ADR 0066). The mirror of tables.rs `has_table`. */
export function hasTable(text: string): boolean {
  const lines = splitLines(text);
  return lines.some((line) => isClosedRow(line.content)) || tableRanges(lines).length > 0;
}

/** A line that starts and ends with `|`: a table row whether or not a
 * delimiter line follows it. */
function isClosedRow(content: string): boolean {
  return content.startsWith("|") && content.endsWith("|");
}

/** Every cell of every table header line in `segment`, the labeled text the
 * model reads (ADR 0063, #1147): a line opening a block (`[N] `) whose
 * content is a row closed by `|` at both ends, or a header directly followed
 * by its delimiter line. A piece of a cut table repeats its header under the
 * same label (ADR 0060 §2.6). Cells are trimmed of spaces and tabs; empty
 * ones are left out. The mirror of tables.rs `header_cells`. */
export function headerCells(segment: string): Set<string> {
  const lines = splitLines(segment);
  const headers = new Set<string>();
  lines.forEach((line, index) => {
    const content = stripBlockLabel(line.content);
    if (content === null) {
      return;
    }
    const closed = isClosedRow(content);
    const next = lines[index + 1];
    const delimited = next !== undefined && startsTable(content, next.content);
    if (closed || delimited) {
      for (const cell of cells(content)) {
        const trimmed = trimSpaces(cell);
        if (trimmed !== "") {
          headers.add(trimmed);
        }
      }
    }
  });
  return headers;
}

/** The line's content after a block label (`[12] `), or `null` when the
 * line does not open a block. */
function stripBlockLabel(content: string): string | null {
  if (!content.startsWith("[")) {
    return null;
  }
  const close = content.indexOf("] ", 1);
  const digits = close === -1 ? "" : content.slice(1, close);
  if (digits === "" || ![...digits].every((char) => char >= "0" && char <= "9")) {
    return null;
  }
  return content.slice(close + 2);
}

/** Each line's content and terminator, read the way `splitParagraphs` reads
 * lines: the `\n`, and a `\r` before it, are the terminator (a last line
 * with no `\n` sheds a final `\r` too). */
function splitLines(text: string): Line[] {
  const lines: Line[] = [];
  let offset = 0;
  while (offset < text.length) {
    const newline = text.indexOf("\n", offset);
    const end = newline === -1 ? text.length : newline + 1;
    const line = text.slice(offset, end);
    let content = line.endsWith("\n") ? line.slice(0, -1) : line;
    if (content.endsWith("\r")) {
      content = content.slice(0, -1);
    }
    lines.push({ content, terminator: line.slice(content.length) });
    offset = end;
  }
  return lines;
}

/** Every table's first and last line index, inclusive (ADR 0060 §2.2). */
function tableRanges(lines: Line[]): [number, number][] {
  const ranges: [number, number][] = [];
  let fence: [string, number] | null = null;
  let inTable = false;
  lines.forEach(({ content }, index) => {
    if (fence !== null) {
      if (closesFence(content, fence[0], fence[1])) {
        fence = null;
      }
      return;
    }
    if (inTable) {
      // The delimiter line is itself a row, so it extends the table the
      // header opened.
      if (isRow(content)) {
        ranges[ranges.length - 1]![1] = index;
        return;
      }
      inTable = false;
    }
    const opened = opensFence(content);
    if (opened !== null) {
      fence = opened;
      return;
    }
    const next = lines[index + 1];
    if (next !== undefined && startsTable(content, next.content)) {
      ranges.push([index, index]);
      inTable = true;
    }
  });
  return ranges;
}

function startsTable(header: string, delimiter: string): boolean {
  if (unescapedPipes(header).length === 0 || unescapedPipes(delimiter).length === 0) {
    return false;
  }
  const delimiterCells = cells(delimiter);
  return delimiterCells.every(isDelimiterCell) && delimiterCells.length === cells(header).length;
}

function isRow(content: string): boolean {
  return !isBlankLine(content) && unescapedPipes(content).length > 0 && opensFence(content) === null;
}

function isDelimiterCell(cell: string): boolean {
  let trimmed = trimSpaces(cell);
  if (trimmed.startsWith(":")) {
    trimmed = trimmed.slice(1);
  }
  if (trimmed.endsWith(":")) {
    trimmed = trimmed.slice(0, -1);
  }
  return /^-+$/.test(trimmed);
}

function cells(row: string): string[] {
  const trimmed = trimSpaces(row);
  const pipes = unescapedPipes(trimmed);
  let start = 0;
  if (pipes.length > 0 && pipes[0] === 0) {
    pipes.shift();
    start = 1;
  }
  let end = trimmed.length;
  if (pipes.length > 0 && pipes[pipes.length - 1]! + 1 === trimmed.length) {
    pipes.pop();
    end = trimmed.length - 1;
  }
  const result: string[] = [];
  for (const pipe of pipes) {
    result.push(trimmed.slice(start, pipe));
    start = pipe + 1;
  }
  result.push(trimmed.slice(start, end));
  return result;
}

function unescapedPipes(content: string): number[] {
  const pipes: number[] = [];
  let escaped = false;
  for (let offset = 0; offset < content.length; offset += 1) {
    const char = content[offset];
    if (escaped) {
      escaped = false;
    } else if (char === "\\") {
      escaped = true;
    } else if (char === "|") {
      pipes.push(offset);
    }
  }
  return pipes;
}

/** Spaces and tabs only — the same in all three implementations, whatever
 * each language's own `trim` counts. */
function trimSpaces(text: string): string {
  return text.replace(/^[ \t]+|[ \t]+$/g, "");
}

function runOf(text: string, marker: string): number {
  let run = 0;
  while (run < text.length && text[run] === marker) {
    run += 1;
  }
  return run;
}

function opensFence(content: string): [string, number] | null {
  const rest = stripFenceIndent(content);
  if (rest === null || rest === "" || (rest[0] !== "`" && rest[0] !== "~")) {
    return null;
  }
  const marker = rest[0]!;
  const length = runOf(rest, marker);
  if (length < 3) {
    return null;
  }
  if (marker === "`" && rest.slice(length).includes("`")) {
    return null;
  }
  return [marker, length];
}

function closesFence(content: string, marker: string, length: number): boolean {
  const rest = stripFenceIndent(content);
  if (rest === null) {
    return false;
  }
  const run = runOf(rest, marker);
  return run >= length && trimSpaces(rest.slice(run)) === "";
}

function stripFenceIndent(content: string): string | null {
  const indent = runOf(content, " ");
  return indent <= 3 ? content.slice(indent) : null;
}
