/**
 * Mechanical removal before corrective turns (ADR 0013 Stage 1, issue #1098)
 * — the same cases as the Python twin's tests. Self-contained on purpose:
 * importing ingester.test.ts or checkpoints.test.ts for their helpers would
 * register those suites a second time in this file.
 */

import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";

import { BaseChatModel } from "@langchain/core/language_models/chat_models";
import { AIMessage, AIMessageChunk, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeListChatModel } from "@langchain/core/utils/testing";
import { describe, expect, it } from "vitest";

import {
  DocumentCheckpoints,
  FilesystemCheckpointStore,
  type CheckpointFingerprint,
  type CheckpointStore,
} from "../../src/checkpoints.js";
import type { ChunkCompleted, IngestEvent } from "../../src/events.js";
import {
  evaluateAnswer,
  InvalidFault,
  issueInAnswerTerms,
  MECHANICAL_RULES_VERSION,
  mechanicalInterpret,
  nameOccurs,
  normalizeForOccurrence,
  pruneUncorrectedAliases,
  pruneUnresolvableAliases,
  removalFromJson,
  removalText,
  type ItemRules,
  type Removal,
} from "../../src/extract.js";
import { JIS_X0208_IDEOGRAPHS } from "../../src/jis-x0208.js";
import { ALPHABETIC_RANGES, ALPHANUMERIC_RANGES } from "../../src/unicode-tables.js";
import { TaguruIngester } from "../../src/ingest.js";
import { FakeServer } from "./stub.js";

const RULES: ItemRules = { paragraphCount: 1, questionsRequested: false };

interface RemovedFixture {
  rules: { paragraph_count: number; questions_cap: number };
  segment: string;
  answer: unknown;
  removed: string[];
  surviving_associations: number;
  surviving_aliases: number;
}

describe("mechanicalInterpret (ADR 0013 Stage 1)", () => {
  const fixturesRoot = join(
    dirname(fileURLToPath(import.meta.url)),
    "../../../../tests/fixtures/model_output/removed",
  );
  const names = readdirSync(fixturesRoot).filter((name) => name.endsWith(".json"));

  it("finds the shared corpus", () => {
    expect(names.length).toBeGreaterThan(0);
  });

  // Through the mechanical pass and then the Stage 2 dangling-canonical
  // prune, exactly as extract.rs's fixture test runs them.
  it.each(names)("removes %s mechanically with zero corrective issues", (name) => {
    const fixture = JSON.parse(
      readFileSync(join(fixturesRoot, name), "utf-8"),
    ) as RemovedFixture;
    const rules: ItemRules = {
      paragraphCount: fixture.rules.paragraph_count,
      questionsRequested: fixture.rules.questions_cap > 0,
    };
    const { output, removed, issues } = mechanicalInterpret(fixture.answer, rules, fixture.segment);
    expect(issues).toEqual([]);
    pruneUnresolvableAliases([output], [removed]);
    expect(removed.map(removalText)).toEqual(fixture.removed);
    expect(output.associations).toHaveLength(fixture.surviving_associations);
    expect(output.aliases).toHaveLength(fixture.surviving_aliases);
  });

  it("removes each Stage 1 class with the model's original item", () => {
    const answer = {
      associations: [
        "not an object",
        { subject: " ", label: "is" },
        { subject: "a", label: "is", object: "b" },
      ],
      aliases: [
        7,
        { alias: "x", canonical: null },
        { alias: "b", canonical: "b", kind: "concept" },
        { alias: "B", canonical: "b", kind: "concept" },
      ],
    };
    const { output, removed, issues } = mechanicalInterpret(answer, RULES, "a b");
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: expected an object, got string "not an object"',
      "associations[1]: subject empty, object missing",
      "aliases[0]: expected an object, got number 7",
      "aliases[1]: canonical missing, kind missing",
      "aliases[2]: alias equals its canonical",
    ]);
    expect(removed[1]).toEqual({
      path: "associations[1]",
      reason: "subject empty, object missing",
      item: { subject: " ", label: "is" },
    });
    expect(output.associations.map((a) => [a.subject, a.object])).toEqual([["a", "b"]]);
    expect(output.aliases.map((a) => [a.alias, a.canonical])).toEqual([["B", "b"]]);
  });

  it("removes a single-character label", () => {
    const answer = {
      associations: [
        { subject: "青嶺酒造", label: "の", object: "高瀬" },
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬" },
        // One code point outside the BMP is two UTF-16 units but one char.
        { subject: "青嶺酒造", label: "𠮷", object: "高瀬" },
      ],
    };
    const { output, removed, issues } = mechanicalInterpret(answer, RULES, "青嶺酒造の杜氏は高瀬。");
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: label "の" is a single character — too generic to be a relation',
      'associations[2]: label "𠮷" is a single character — too generic to be a relation',
    ]);
    expect(output.associations.map((a) => a.label)).toEqual(["杜氏"]);
  });

  it("removes a redaction placeholder from associations and aliases", () => {
    const mask = "«redacted email 1a2b»";
    const answer = {
      associations: [
        { subject: mask, label: "連絡先", object: `担当 ${mask}` },
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬" },
      ],
      aliases: [
        { alias: mask, canonical: mask, kind: "concept" },
        { alias: "Aomine", canonical: "青嶺酒造", kind: "concept" },
      ],
    };
    const { output, removed, issues } = mechanicalInterpret(answer, RULES, "青嶺酒造の杜氏は高瀬。");
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      `associations[0]: subject "${mask}" is a redaction placeholder, ` +
        `object "担当 ${mask}" is a redaction placeholder — not an entity`,
      `aliases[0]: alias "${mask}" is a redaction placeholder — not a spelling`,
    ]);
    expect(output.associations).toHaveLength(1);
    expect(output.aliases).toHaveLength(1);
  });

  it("needs the exact placeholder form", () => {
    const answer = {
      associations: [
        { subject: "«redacted email 1A2B»", label: "連絡先", object: "x" },
        { subject: "«redacted email 1a2»", label: "連絡先", object: "x" },
        { subject: "<redacted email 1a2b>", label: "連絡先", object: "x" },
      ],
    };
    const segment = "«redacted email 1A2B» «redacted email 1a2» <redacted email 1a2b> x";
    const { removed, issues } = mechanicalInterpret(answer, RULES, segment);
    expect(issues).toEqual([]);
    expect(removed).toEqual([]);
  });

  it("keeps a correctable item from the removal rules", () => {
    const answer = { associations: [{ subject: "a", label: "の", object: "b", weight: 0 }] };
    const { removed, issues } = mechanicalInterpret(answer, RULES, "");
    expect(removed).toEqual([]);
    expect(issues).toEqual(["associations[0].weight: expected finite non-zero number, got 0"]);
  });

  it("drops a self-alias's other issues with it", () => {
    const answer = { aliases: [{ alias: "b", canonical: "b", kind: "entity" }] };
    const { removed, issues } = mechanicalInterpret(answer, RULES, "");
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual(["aliases[0]: alias equals its canonical"]);
  });

  it("keeps present-but-wrong values for the corrective turn", () => {
    const answer = {
      associations: [
        { subject: "a", label: "l", object: "" },
        { subject: "a", label: "l", object: "b", weight: 0 },
      ],
      aliases: [],
    };
    const { removed, issues } = mechanicalInterpret(answer, RULES, "");
    expect(issues).toEqual(["associations[1].weight: expected finite non-zero number, got 0"]);
    expect(removed.map(removalText)).toEqual(["associations[0]: object empty"]);
    expect(() => evaluateAnswer(JSON.stringify(answer), RULES, "")).toThrow(InvalidFault);
  });

  it("evaluateAnswer accepts after mechanical removal and records it", () => {
    const content = JSON.stringify({
      associations: [
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬" },
        { subject: "リリース署名鍵", label: "管理者", object: "" },
      ],
      aliases: [{ alias: "nextest", canonical: "nextest", kind: "concept" }],
    });
    const { output, removed } = evaluateAnswer(content, RULES, "青嶺酒造の杜氏は高瀬。");
    expect(removed.map(removalText)).toEqual([
      "associations[1]: object empty",
      "aliases[0]: alias equals its canonical",
    ]);
    expect(output.associations).toHaveLength(1);
    expect(output.aliases).toEqual([]);
    // Lossy mode validates nothing and so removes nothing.
    expect(evaluateAnswer(content, null, "").removed).toEqual([]);
  });

  it("names an output item by its place in the answer", () => {
    const output = {
      associations: [
        { subject: "a", label: "l", object: "b", weight: 1, paragraph: null },
        { subject: "c", label: "l", object: "d", weight: 1, paragraph: null },
      ],
      aliases: [
        { alias: "x", canonical: "a", kind: "concept" },
        { alias: "y", canonical: "c", kind: "concept" },
      ],
      questions: [],
    };
    const removed = [
      { path: "associations[1]", reason: "object empty", item: null },
      { path: "aliases[0]", reason: "alias equals its canonical", item: null },
      { path: "aliases[2]", reason: "alias equals its canonical", item: null },
    ];
    const terms = (issue: string) => issueInAnswerTerms(output, removed, issue);
    expect(terms("aliases[0].alias: names something")).toBe("aliases[1].alias: names something");
    expect(terms("aliases[1]: conflicts with an earlier alias")).toBe(
      "aliases[3]: conflicts with an earlier alias",
    );
    expect(terms("associations[0].subject: x")).toBe("associations[0].subject: x");
    expect(terms("associations[1].object: y")).toBe("associations[2].object: y");
    expect(terms("aliases: expected an array")).toBe("aliases: expected an array");
    expect(issueInAnswerTerms(output, [], "aliases[1].alias: z")).toBe("aliases[1].alias: z");
  });

  it("round-trips a removal through its JSON form", () => {
    const removal = { path: "aliases[0]", reason: "alias equals its canonical", item: { alias: "b" } };
    expect(removalFromJson(JSON.parse(JSON.stringify(removal)))).toEqual(removal);
    expect(removalFromJson({ path: "aliases[0]" })).toBeNull();
    expect(removalFromJson("aliases[0]: alias equals its canonical")).toBeNull();
  });
});

// -- the ingester ------------------------------------------------------------

const DOC_TEXT = "青嶺酒造は1907年創業。\n\n青嶺酒造の杜氏は高瀬。";
// Splits DOC_TEXT into exactly its two paragraphs, one chunk each.
const CROSS_CHUNK_BYTES = 40;

// A self-alias and an association with an empty object: both removable, so
// the answer is accepted on the first call — the shape a real model produced
// in the #1098 report, which used to fail the whole source after a
// corrective turn.
const REMOVABLE_ANSWER = JSON.stringify({
  associations: [
    { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 },
    { subject: "青嶺酒造", label: "創業年", object: "", weight: 1.0 },
  ],
  aliases: [{ alias: "青嶺酒造", canonical: "青嶺酒造", kind: "concept" }],
});
const REMOVABLE_ITEMS = ["associations[1]: object empty", "aliases[0]: alias equals its canonical"];

const CHUNK1_SELF_ALIAS = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0 }],
  aliases: [{ alias: "1907年", canonical: "1907年", kind: "concept" }],
});
const CHUNK1_PLAIN = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0 }],
  aliases: [],
});
const CHUNK2_ANSWER = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
  aliases: [],
});

const make = (responses: string[], fields: Record<string, unknown> = {}) =>
  new TaguruIngester({
    context: "sake",
    llm: new FakeListChatModel({ responses }),
    client: new FakeServer().client(),
    questions: 2,
    ...fields,
  });

/** Echoes scripted tool-call args — the structured_output path end to end
 * (a local copy of ingester.test.ts's fake; see this file's header). */
class ToolCallingFake extends BaseChatModel {
  calls = 0;
  constructor(private readonly toolCallArgs: Record<string, unknown>[]) {
    super({});
  }
  _llmType(): string {
    return "tool-calling-fake";
  }
  bindTools(): this {
    return this;
  }
  async _generate(): Promise<ChatResult> {
    const args = this.toolCallArgs[this.calls]!;
    this.calls += 1;
    const message = new AIMessageChunk({
      content: "",
      tool_calls: [{ name: "ModelOutput", args, id: `call_${this.calls}` }],
    });
    return { generations: [{ text: "", message }] };
  }
}

/** Scripted text answers that records every prompt it was sent. */
class RecordingFake extends BaseChatModel {
  calls = 0;
  seenPrompts: BaseMessage[][] = [];
  constructor(private readonly responses: string[]) {
    super({});
  }
  _llmType(): string {
    return "recording-fake";
  }
  async _generate(messages: BaseMessage[]): Promise<ChatResult> {
    this.seenPrompts.push(messages);
    const text = this.responses[this.calls]!;
    this.calls += 1;
    return { generations: [{ text, message: new AIMessage(text) }] };
  }
}

class MemoryCheckpointStore implements CheckpointStore {
  state = new Map<string, Uint8Array>();
  async load(source: string): Promise<Uint8Array | null> {
    return this.state.get(source) ?? null;
  }
  async save(source: string, data: Uint8Array): Promise<void> {
    this.state.set(source, data);
  }
  async delete(source: string): Promise<void> {
    this.state.delete(source);
  }
}

describe("TaguruIngester mechanical removal (ADR 0013, issue #1098)", () => {
  it("removes removable items without a corrective turn", async () => {
    const events: IngestEvent[] = [];
    const outcome = await make([REMOVABLE_ANSWER], {
      on_event: (event: IngestEvent) => events.push(event),
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(1);
    expect(outcome.correction_attempts).toBe(0);
    expect(outcome.removed_items).toEqual(REMOVABLE_ITEMS);
    const completed = events.filter(
      (event): event is ChunkCompleted => event.kind === "chunk_completed",
    );
    expect(completed.map((event) => event.removed_items)).toEqual([REMOVABLE_ITEMS]);
    expect(completed[0]!.associations_proposed).toBe(1);
    expect(completed[0]!.aliases_proposed).toBe(0);
  });

  it("discards the removals of an answer that went back for correction", async () => {
    // ADR 0013 §3.5: only the accepted answer's own removals count.
    const removableAndWrong = JSON.stringify({
      associations: [
        { subject: "青嶺酒造", label: "杜氏", object: "", weight: 1.0 },
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 0 },
      ],
      aliases: [],
    });
    const outcome = await make([removableAndWrong, REMOVABLE_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.correction_attempts).toBe(1);
    expect(outcome.removed_items).toEqual(REMOVABLE_ITEMS);
  });

  it("judges each chunk's occurrence check by its own text", async () => {
    // Chunk 1 names "高瀬", which only chunk 2's text states, and "MongoDB",
    // which only the source path spells: both removed, no corrective turn.
    const chunk1 = JSON.stringify({
      associations: [
        { subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0 },
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 },
        { subject: "青嶺酒造", label: "保存先", object: "MongoDB", weight: 1.0 },
      ],
      aliases: [],
    });
    const outcome = await make([chunk1, CHUNK2_ANSWER], {
      chunk_bytes: CROSS_CHUNK_BYTES,
    }).ingestText(DOC_TEXT, { source: "docs/MongoDB.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
    expect(outcome.removed_items).toEqual([
      'chunk 1/2 associations[1]: object "高瀬" does not appear in the segment text',
      'chunk 1/2 associations[2]: object "MongoDB" does not appear in the segment text',
    ]);
  });

  it("names the chunk of each removal across chunks", async () => {
    const outcome = await make([CHUNK1_SELF_ALIAS, CHUNK2_ANSWER], {
      chunk_bytes: CROSS_CHUNK_BYTES,
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.chunks).toBe(2);
    expect(outcome.removed_items).toEqual(["chunk 1/2 aliases[0]: alias equals its canonical"]);
  });

  it("removes removable items on the structured-output path too", async () => {
    const ingester = new TaguruIngester({
      context: "sake",
      llm: new ToolCallingFake([JSON.parse(REMOVABLE_ANSWER) as Record<string, unknown>]),
      client: new FakeServer().client(),
      questions: 2,
      structured_output: true,
    });
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(1);
    expect(outcome.correction_attempts).toBe(0);
    expect(outcome.removed_items).toEqual(REMOVABLE_ITEMS);
  });

  it("replaces a chunk's removals with a Stage 2 re-answer's", async () => {
    // Chunk 2's first answer carries a removable self-alias AND a shadowing
    // alias only Stage 2 sees; the re-answer removes nothing, so the
    // chunk's removals are none (ADR 0013 §3.5).
    const chunk2SelfAliasAndShadowing = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
      aliases: [
        { alias: "高瀬", canonical: "高瀬", kind: "concept" },
        { alias: "1907年", canonical: "青嶺酒造", kind: "concept" },
      ],
    });
    const chunk1 = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0 }],
      aliases: [],
    });
    const corrected = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
      aliases: [{ alias: "Sake", canonical: "青嶺酒造", kind: "concept" }],
    });
    const llm = new RecordingFake([chunk1, chunk2SelfAliasAndShadowing, corrected]);
    const outcome = await make([], { llm, chunk_bytes: CROSS_CHUNK_BYTES }).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.correction_attempts).toBe(1);
    expect(outcome.removed_items).toEqual([]);
    // The shadowing alias is the OUTPUT's first alias but the ANSWER's
    // second; the corrective ask names it as the replayed answer has it.
    const ask = llm.seenPrompts.at(-1)!.at(-1)!.content as string;
    expect(ask).toContain("aliases[1].alias: names something the associations already contain");
    expect(ask).not.toContain("aliases[0].alias");
  });

  it("judges foreign ideographs against the chunk text", async () => {
    // The same label is removed for a segment that never writes 适 and kept
    // for one that does: the answer is judged against what the model saw.
    const answer = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "适用", object: "高瀬", weight: 1.0 }],
    });
    const without = await make([answer]).ingestText(DOC_TEXT, { source: "docs/a.md", dry_run: true });
    expect(without.removed_items).toEqual([
      'associations[0]: label "适用" uses 适 — an ideograph outside the segment\'s script',
    ]);
    const withIt = await make([answer]).ingestText("青嶺酒造は高瀬に适用する。", {
      source: "docs/a.md",
      dry_run: true,
    });
    expect(withIt.removed_items).toEqual([]);
  });

  it("judges the chunk text, not a blank line the source happens to hold", async () => {
    // The user turn's preamble quotes the source verbatim; a source holding a
    // blank line and the ideograph must not make it count as segment text.
    const answer = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "适用", object: "高瀬", weight: 1.0 }],
    });
    const outcome = await make([answer]).ingestText(DOC_TEXT, {
      source: "docs/a\n\n适.md",
      dry_run: true,
    });
    expect(outcome.removed_items).toEqual([
      'associations[0]: label "适用" uses 适 — an ideograph outside the segment\'s script',
    ]);
  });

  it("does not reuse a checkpoint from an older rule set", async () => {
    // A reused piece skips the mechanical pass, so a piece accepted under
    // fewer removal rules is re-extracted. A file written before the rule set
    // was recorded reads as version 0.
    const store = new MemoryCheckpointStore();
    const source = "docs/aomine.md";
    const options = {
      chunk_bytes: CROSS_CHUNK_BYTES,
      checkpoint_store: store,
      checkpoint_model_id: "fake-model",
    };
    await expect(
      make([CHUNK2_ANSWER, "not json", "not json"], options).ingestText(DOC_TEXT, { source }),
    ).rejects.toThrow();
    const file = JSON.parse(new TextDecoder().decode(store.state.get(source)!)) as {
      fingerprint: Record<string, unknown>;
    };
    delete file.fingerprint.mechanical_rules;
    store.state.set(source, new TextEncoder().encode(JSON.stringify(file)));

    const llm = new RecordingFake([CHUNK2_ANSWER, CHUNK2_ANSWER]);
    const outcome = await make([], { ...options, llm }).ingestText(DOC_TEXT, { source });
    expect(outcome.ok).toBe(true);
    expect(outcome.chunks_reused).toBe(0);
    expect(llm.seenPrompts).toHaveLength(2);
  });

  it("reports nothing removed in lossy mode", async () => {
    const outcome = await make([REMOVABLE_ANSWER], { lossy: true }).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.removed_items).toEqual([]);
  });

  it("labels a reused chunk's removals by its position in this run", async () => {
    // Run 1 (26 bytes) chunks the text [ab, c]; run 2 (16 bytes) chunks it
    // [a, b, c] and reuses c, written as chunk 2 of 2.
    // Every chunk spells both names, so the occurrence check keeps them.
    const text = "xyxyxyxy\n\nyxyxyxyx\n\nxyxyxyxyxyxy";
    const plain = JSON.stringify({ associations: [{ subject: "x", label: "is", object: "y" }] });
    const selfAlias = JSON.stringify({
      associations: [{ subject: "x", label: "is", object: "y" }],
      aliases: [{ alias: "x", canonical: "x", kind: "concept" }],
    });
    const store = new MemoryCheckpointStore();
    const fields = { checkpoint_store: store, checkpoint_model_id: "fake-model" };
    const first = await make([plain, selfAlias], { ...fields, chunk_bytes: 26 }).ingestText(text, {
      source: "docs/xy.md",
      dry_run: true,
    });
    expect(first.removed_items).toEqual(["chunk 2/2 aliases[0]: alias equals its canonical"]);
    const second = await make([plain, plain], { ...fields, chunk_bytes: 16 }).ingestText(text, {
      source: "docs/xy.md",
      dry_run: true,
    });
    expect(second.chunks_reused).toBe(1);
    expect(second.removed_items).toEqual(["chunk 3/3 aliases[0]: alias equals its canonical"]);
  });

  it("reports the removals of completed chunks when interrupted", async () => {
    let checks = 0;
    const outcome = await make([CHUNK1_SELF_ALIAS], { chunk_bytes: CROSS_CHUNK_BYTES }).ingestText(
      DOC_TEXT,
      { source: "docs/aomine.md", should_stop: () => (checks += 1) > 1 },
    );
    expect(outcome.interrupted).toBe(true);
    expect(outcome.removed_items).toEqual(["chunk 1/2 aliases[0]: alias equals its canonical"]);
  });

  it("keeps a reused chunk's removals", async () => {
    const store = new MemoryCheckpointStore();
    const source = "docs/aomine.md";
    const options = {
      chunk_bytes: CROSS_CHUNK_BYTES,
      checkpoint_store: store,
      checkpoint_model_id: "fake-model",
    };
    await expect(
      make([CHUNK1_SELF_ALIAS, "not json", "not json"], options).ingestText(DOC_TEXT, { source }),
    ).rejects.toThrow();
    expect(store.state.has(source)).toBe(true);

    const outcome = await make([CHUNK2_ANSWER], options).ingestText(DOC_TEXT, { source });
    expect(outcome.ok).toBe(true);
    expect(outcome.chunks_reused).toBe(1);
    expect(outcome.removed_items).toEqual(["chunk 1/2 aliases[0]: alias equals its canonical"]);
  });
});

describe("checkpoint pieces and removals", () => {
  const fingerprint: CheckpointFingerprint = {
    sha256: "deadbeef",
    model: "fake-model",
    prompt_version: 2,
    context: "sake",
    questions_n: 2,
    no_passage: false,
    description: "",
    fact_budget: 0,
    structured_output: "",
    lossy: false,
    schema_digest: "",
    mechanical_rules: MECHANICAL_RULES_VERSION,
  };
  const fileWith = (piece: Record<string, unknown>): Uint8Array =>
    new TextEncoder().encode(JSON.stringify({ fingerprint, pieces: { h: piece } }));
  const basePiece = {
    chunk_index: 0,
    output: { associations: [], aliases: [], questions: [] },
    user: "u",
    answer: "{}",
  };

  it("loads a piece written before removals existed with none", () => {
    const loaded = DocumentCheckpoints.fromBytes(fileWith(basePiece), fingerprint);
    expect(loaded.lookup("h")?.removed).toEqual([]);
  });

  it("treats an explicit null removal list as a corrupt file", () => {
    const loaded = DocumentCheckpoints.fromBytes(
      fileWith({ ...basePiece, removed: null }),
      fingerprint,
    );
    expect(loaded.lookup("h")).toBeNull();
  });

  it("treats a malformed removal list as a corrupt file", () => {
    const loaded = DocumentCheckpoints.fromBytes(
      fileWith({ ...basePiece, removed: [{ path: 1 }] }),
      fingerprint,
    );
    expect(loaded.lookup("h")).toBeNull();
  });
});

describe("ADR 0039 foreign ideographs (issue #1101)", () => {
  it("uses the same JIS X 0208 table as Rust", () => {
    const rust = readFileSync(
      join(dirname(fileURLToPath(import.meta.url)), "../../../../src/extract/jis_x0208.rs"),
      "utf-8",
    );
    const rustWords = [...rust.matchAll(/0x([0-9a-f]{16})/g)].map((match) => match[1]);
    expect(JIS_X0208_IDEOGRAPHS).toEqual(rustWords);
    expect(rustWords).toHaveLength(328);
  });

  it("removes a label with an ideograph outside the segment's script", () => {
    const answer = {
      associations: [
        { subject: "前二項の罪", label: "适用法律", object: "刑法第二条の例" },
        { subject: "前二項の罪", label: "適用法律", object: "刑法第二条の例" },
      ],
      aliases: [],
    };
    const { output, removed, issues } = mechanicalInterpret(
      answer,
      RULES,
      "前二項の罪は、刑法第二条の例に従う。",
    );
    expect(issues).toEqual([]);
    expect(output.associations.map((a) => a.label)).toEqual(["適用法律"]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: label "适用法律" uses 适 — an ideograph outside the segment\'s script',
    ]);
  });

  it("keeps a foreign ideograph the segment contains", () => {
    const answer = {
      associations: [{ subject: "前二項の罪", label: "适用法律", object: "刑法第二条の例" }],
      aliases: [{ alias: "适用", canonical: "刑法第二条の例", kind: "concept" }],
    };
    const { output, removed, issues } = mechanicalInterpret(
      answer,
      RULES,
      "前二項の罪には刑法第二条の例を适用する。",
    );
    expect(issues).toEqual([]);
    expect(removed).toEqual([]);
    expect(output.associations).toHaveLength(1);
    expect(output.aliases).toHaveLength(1);
  });

  it("names every foreign field of an item in one record", () => {
    const answer = {
      associations: [{ subject: "主務大臣", label: "适用法律", object: "处分の例" }],
      aliases: [],
    };
    const { output, removed } = mechanicalInterpret(answer, RULES, "主務大臣は処分の例を適用する。");
    expect(output.associations).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: label "适用法律" uses 适, object "处分の例" uses 处 — ' +
        "ideographs outside the segment's script",
    ]);
  });

  it("removes an alias spelling outside the segment's script alone", () => {
    const answer = {
      associations: [{ subject: "主務大臣", label: "適用", object: "処分" }],
      aliases: [
        { alias: "处分", canonical: "処分", kind: "concept" },
        { alias: "処分等", canonical: "処分", kind: "concept" },
      ],
    };
    const { output, removed, issues } = mechanicalInterpret(
      answer,
      RULES,
      "主務大臣は処分を適用する。処分等ともいう。",
    );
    expect(issues).toEqual([]);
    expect(output.associations).toHaveLength(1);
    expect(output.aliases.map((a) => a.alias)).toEqual(["処分等"]);
    expect(removed.map(removalText)).toEqual([
      'aliases[0]: alias "处分" uses 处 — an ideograph outside the segment\'s script',
    ]);
  });

  it("judges Extension B and kana as Rust does, and lists a repeat once", () => {
    const answer = {
      associations: [
        { subject: "𠮷野家", label: "店舗", object: "牛丼" },
        { subject: "カタカナ", label: "说说", object: "牛丼" },
      ],
    };
    const { removed } = mechanicalInterpret(answer, RULES, "吉野家の牛丼。");
    expect(removed.map(removalText)).toEqual([
      'associations[0]: subject "𠮷野家" uses 𠮷 — an ideograph outside the segment\'s script',
      'associations[1]: label "说说" uses 说 — an ideograph outside the segment\'s script',
    ]);
  });

});

// -- the occurrence check (ADR 0013 §4, ADR 0036, issue #1101) ---------------

const occurs = (segment: string, name: string): boolean =>
  nameOccurs(normalizeForOccurrence(segment), name);

describe("nameOccurs (ADR 0013 §4, ADR 0036)", () => {
  it("is whitespace- and case-blind and covers compounds", () => {
    const segment =
      "CI のテストランナーは cargo-nextest。プールの最大接続数は 20 だったのを 100 に引き上げた。";
    expect(occurs(segment, "cargo-nextest")).toBe(true);
    expect(occurs(segment, "Cargo-Nextest")).toBe(true);
    expect(occurs(segment, "CI テストランナー")).toBe(true);
    expect(occurs(segment, "プール最大接続数")).toBe(true);
    expect(occurs(segment, "20→100")).toBe(true);
    expect(occurs(segment, "100")).toBe(true);
    expect(occurs(segment, "k6")).toBe(false);
    expect(occurs(segment, "MongoDB")).toBe(false);
    expect(occurs(segment, "経理部の田中")).toBe(false);
  });

  it("covers sparse-script names by whole words and stems", () => {
    const segment =
      "FLEXRec inserts prediction heads at multiple transformer layers. An adaptive " +
      "continuous router dynamically selects both the number and identity of exits. " +
      "Experiments use Rust and std tooling; the cwd is fixed.";
    for (const name of [
      "prediction heads",
      "number of exits",
      "identity of exits",
      "prediction head insertion",
      "std cwd",
      "Rust",
    ]) {
      expect(occurs(segment, name), name).toBe(true);
    }
    for (const name of [
      "existing",
      "Ruby",
      "a permanent position",
      "a fixed-term role",
      "Kubernetes cluster autoscaler",
      "the quick brown fox jumps",
      "MongoDB",
    ]) {
      expect(occurs(segment, name), name).toBe(false);
    }
  });

  it("puts the sparse run minimums exactly at three and five letters", () => {
    expect(occurs("ab xx cd xx ef xx gh", "ab cd ef gh")).toBe(false);
    expect(occurs("abc xx def xx ghi", "abc def ghi")).toBe(true);
    expect(occurs("abcd wxyz", "abcdx wxyzx")).toBe(false);
    expect(occurs("abcde vwxyz", "abcdex vwxyzx")).toBe(true);
    expect(occurs("std lib and the path", "std::path")).toBe(true);
    expect(occurs("std lib and the path", "stdpath")).toBe(false);
    expect(occurs("abc xx def", "qdef")).toBe(false);
    expect(occurs("abc xx def", "abcq")).toBe(false);
    expect(occurs("abcde", "ab cd ef")).toBe(false);
    expect(occurs("prediction heads are inserted", "prediction head insertion")).toBe(true);
    expect(occurs("abcdexq xyz", "abcde xyz")).toBe(true);
  });

  it("keeps the pair rule for sparse runs with digits or symbols", () => {
    const segment = "was 20, now 100; use -uuu and -c on v1.2";
    expect(occurs(segment, "20→100")).toBe(true);
    expect(occurs(segment, "v1.2→v1.3")).toBe(true);
    expect(occurs(segment, "-uuu -c")).toBe(true);
  });

  it("keeps the character-pair rule for mixed-script names", () => {
    const segment = "fn main() の定義と impl ブロック。ｶﾀｶﾅ表記、한글 표기、𠮷野家の例。";
    for (const name of ["fn定義", "implブロック", "ｶﾀｶﾅ表記", "한글표기", "𠮷野家の例"]) {
      expect(occurs(segment, name), name).toBe(true);
    }
    const jamo = "\u1112\u1161\u11ab of \ua960 of \ud7b0 of";
    expect(occurs(jamo, "\u1112\u1161\u11ab of")).toBe(true);
    expect(occurs(jamo, "\ua960\ua960 of")).toBe(true);
    expect(occurs(jamo, "\ud7b0\ud7b0 of")).toBe(true);
    expect(occurs(segment, "経理部の田中")).toBe(false);
  });

  it("lowercases each code point and drops White_Space as Rust does", () => {
    expect(normalizeForOccurrence("ΟΔΟΣ")).toBe("οδοσ");
    expect(normalizeForOccurrence("İ")).toBe("i\u0307");
    // U+0085 is White_Space and U+FEFF is not, the reverse of \s.
    expect(normalizeForOccurrence("a\u3000b\u0085c\ufeffd\x1ce")).toBe("abc\ufeffd\x1ce");
    // Expected values checked against mechanical.rs's name_occurs.
    expect(occurs("ia xx ab", "İab")).toBe(false);
    expect(occurs("i\u0307a xx ab", "İab")).toBe(true);
    expect(occurs("xi\u0307ab", "İab")).toBe(true);
  });

  it("follows Rust's Unicode version, not the runtime's", () => {
    // Unicode 16 lowercases U+1C89 to U+1C8A; the table carries it whatever
    // Node's ICU knows.
    expect(normalizeForOccurrence("\u1c89")).toBe("\u1c8a");
    expect(occurs("\u1c8a Bob", "\u1c89")).toBe(true);
    // Rust lowercases U+A7DD to U+0277, which Node 24's ICU (Unicode 17)
    // leaves alone.
    expect(normalizeForOccurrence("\ua7dd")).toBe("\u0277");
  });

  it("has well-formed tables: sorted, disjoint, inclusive pairs", () => {
    for (const ranges of [ALPHABETIC_RANGES, ALPHANUMERIC_RANGES]) {
      expect(ranges.length % 2).toBe(0);
      let previousEnd = -2;
      for (let index = 0; index < ranges.length; index += 2) {
        const [start, end] = [ranges[index]!, ranges[index + 1]!];
        expect(previousEnd + 1 < start && start <= end && end <= 0x10ffff).toBe(true);
        previousEnd = end;
      }
    }
  });

  it("reads Rust's Alphabetic property", () => {
    // 〇 is a letter number: dense, so the pair rule covers "of" beside it.
    expect(occurs("〇〇 xx of", "〇〇 of")).toBe(true);
    // A Devanagari vowel sign is a letter: a sparse word, never a pair.
    expect(occurs("कितना", "कितकित")).toBe(false);
  });
});

describe("mechanicalInterpret's occurrence check", () => {
  it("removes a sparse-script object the document never uses", () => {
    const answer = {
      associations: [
        {
          subject: "会計年度任用職員",
          label: "is not",
          object: "a permanent position",
          weight: -1.0,
          paragraph: 0,
        },
        { subject: "会計年度任用職員", label: "任期", object: "一会計年度", weight: 1.0, paragraph: 0 },
      ],
      aliases: [],
    };
    const { output, removed, issues } = mechanicalInterpret(
      answer,
      RULES,
      "[0] 会計年度任用職員の任期は一会計年度以内とする。",
    );
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: object "a permanent position" does not appear in the segment text',
    ]);
    expect(output.associations.map((a) => a.object)).toEqual(["一会計年度"]);
  });

  it("names both fabricated positions in one record", () => {
    const answer = { associations: [{ subject: "MongoDB", label: "uses", object: "Redis" }] };
    const { removed, issues } = mechanicalInterpret(answer, RULES, "PostgreSQL 16");
    expect(issues).toEqual([]);
    expect(removed.map(removalText)).toEqual([
      'associations[0]: subject "MongoDB" does not appear in the segment text, ' +
        'object "Redis" does not appear in the segment text',
    ]);
  });

  it("never checks labels or aliases", () => {
    const answer = {
      associations: [{ subject: "青嶺酒造", label: "内包する", object: "高瀬" }],
      aliases: [{ alias: "Aomine Brewery", canonical: "青嶺酒造", kind: "concept" }],
    };
    const { output, removed, issues } = mechanicalInterpret(answer, RULES, "青嶺酒造には高瀬がいる。");
    expect(issues).toEqual([]);
    expect(removed).toEqual([]);
    expect(output.associations).toHaveLength(1);
    expect(output.aliases).toHaveLength(1);
  });

  it("leaves an item with a correctable issue on the corrective path", () => {
    const answer = { associations: [{ subject: "MongoDB", label: "uses", object: "x", weight: 0 }] };
    const { removed, issues } = mechanicalInterpret(answer, RULES, "x");
    expect(removed).toEqual([]);
    expect(issues).toEqual(["associations[0].weight: expected finite non-zero number, got 0"]);
  });
});

// -- Stage 2 mechanical removal (ADR 0013, ADR 0022, issue #1101) ------------

const aliasOf = (spelling: string, canonical: string | null, kind: string) => ({
  alias: spelling,
  canonical,
  kind,
});
const assoc = (subject: string, label: string, object: string) => ({
  subject,
  label,
  object,
  weight: 1,
  paragraph: null,
});

describe("Stage 2 prunes", () => {
  it("keep shadowing for correction and remove a dangling canonical", () => {
    const output = {
      associations: [assoc("青嶺酒造", "杜氏", "高瀬")],
      aliases: [aliasOf("高瀬", "青嶺酒造", "concept"), aliasOf("蔵元", "存在しない", "concept")],
      questions: [],
    };
    const removed: Removal[] = [];
    expect(pruneUnresolvableAliases([output], [removed])).toBe(1);
    expect(removed.map(removalText)).toEqual([
      'aliases[1]: canonical "存在しない" names nothing the associations contain',
    ]);
    expect(removed[0]!.item).toEqual({ alias: "蔵元", canonical: "存在しない", kind: "concept" });
    expect(output.aliases.map((a) => a.alias)).toEqual(["高瀬"]);
  });

  it("resolve canonicals across outputs and by kind", () => {
    const first = {
      associations: [],
      aliases: [
        aliasOf("Aomine", "青嶺酒造", "concept"),
        aliasOf("蔵元", "存在しない", "concept"),
        aliasOf("master", "杜氏", "label"),
        aliasOf("brewer", "青嶺酒造", "label"),
      ],
      questions: [],
    };
    const second = { associations: [assoc("青嶺酒造", "杜氏", "高瀬")], aliases: [], questions: [] };
    const removals: Removal[][] = [[], []];
    expect(pruneUnresolvableAliases([first, second], removals)).toBe(2);
    expect(removals[0]!.map(removalText)).toEqual([
      'aliases[1]: canonical "存在しない" names nothing the associations contain',
      'aliases[3]: canonical "青嶺酒造" names nothing the associations contain',
    ]);
    expect(first.aliases.map((a) => a.alias)).toEqual(["Aomine", "master"]);
  });

  it("leave Stage 1's findings alone", () => {
    const output = {
      associations: [],
      aliases: [aliasOf("x", "x", "concept"), aliasOf("y", null, "concept"), aliasOf("z", "no", "entity")],
      questions: [],
    };
    const removed: Removal[] = [];
    expect(pruneUnresolvableAliases([output], [removed])).toBe(0);
    expect(output.aliases).toHaveLength(3);
  });

  it("record the answer index after Stage 1's removals", () => {
    const output = {
      associations: [assoc("a", "l", "b")],
      aliases: [aliasOf("d", "nowhere", "concept"), aliasOf("X", "a", "concept")],
      questions: [],
    };
    const removed: Removal[] = [{ path: "aliases[0]", reason: "alias equals its canonical", item: null }];
    expect(pruneUnresolvableAliases([output], [removed])).toBe(1);
    expect(removed.at(-1)!.path).toBe("aliases[1]");
  });

  it("remove alias issues the correction left standing and refuse the rest", () => {
    const first = {
      associations: [assoc("a", "l", "b")],
      aliases: [
        aliasOf("keep", "a", "concept"),
        aliasOf("a", "b", "concept"),
        aliasOf("b", "a", "concept"),
        aliasOf("also", "b", "concept"),
      ],
      questions: [],
    };
    const second = { associations: [], aliases: [aliasOf("z", "a", "concept")], questions: [] };
    const removals: Removal[][] = [[], []];
    expect(
      pruneUncorrectedAliases(
        [first, second],
        removals,
        [
          [
            0,
            [
              "aliases[1].alias: names something the associations already contain",
              "aliases[2].alias: names something the associations already contain",
              "aliases[2]: conflicts with an earlier alias mapping",
            ],
          ],
          [1, ['aliases[0]: conflicts with an earlier alias mapping "z" to "b"']],
        ],
      ),
    ).toEqual({ pruned: 3, failure: null });
    expect(removals[0]!.map(removalText)).toEqual([
      "aliases[2].alias: names something the associations already contain — " +
        "still so after the corrective turn; removed",
      "aliases[1].alias: names something the associations already contain — " +
        "still so after the corrective turn; removed",
    ]);
    expect(removals[1]!.map(removalText)).toEqual([
      'aliases[0]: conflicts with an earlier alias mapping "z" to "b" — ' +
        "still so after the corrective turn; removed",
    ]);
    expect(first.aliases.map((a) => a.alias)).toEqual(["keep", "also"]);
    expect(second.aliases).toEqual([]);
    expect(pruneUncorrectedAliases([second], [[]], [[0, ["aliases[5]: x"]]])).toEqual({
      pruned: 0,
      failure: null,
    });
  });

  it("name an uncorrected alias and a standing issue by their answer index", () => {
    const make = () => ({
      output: {
        associations: [assoc("a", "l", "b"), assoc("c", "l", "d")],
        aliases: [aliasOf("a", "b", "concept")],
        questions: [],
      },
      removed: [
        { path: "associations[0]", reason: "subject empty", item: null },
        { path: "aliases[0]", reason: "alias equals its canonical", item: null },
      ] as Removal[],
    });
    let chunk = make();
    expect(
      pruneUncorrectedAliases([chunk.output], [chunk.removed], [[0, ["aliases[0].alias: names something"]]]),
    ).toEqual({ pruned: 1, failure: null });
    expect(chunk.removed.at(-1)!.path).toBe("aliases[1].alias");
    chunk = make();
    expect(
      pruneUncorrectedAliases(
        [chunk.output],
        [chunk.removed],
        [[0, ["associations[1].subject: wrong type", "aliases[0]: x"]]],
      ),
    ).toEqual({ pruned: 0, failure: [0, ["associations[2].subject: wrong type"]] });
    expect(chunk.output.aliases).toHaveLength(1);
  });
});

describe("TaguruIngester Stage 2 prunes", () => {
  it("removes a dangling canonical without a corrective turn", async () => {
    const chunk2 = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
      aliases: [
        { alias: "高瀬", canonical: "高瀬", kind: "concept" },
        { alias: "Aomine", canonical: "青嶺酒造", kind: "concept" },
        { alias: "蔵元", canonical: "存在しない", kind: "concept" },
      ],
    });
    const server = new FakeServer();
    const outcome = await new TaguruIngester({
      context: "sake",
      llm: new FakeListChatModel({ responses: [CHUNK1_PLAIN, chunk2] }),
      client: server.client(),
      questions: 2,
      chunk_bytes: CROSS_CHUNK_BYTES,
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
    expect(outcome.correction_attempts).toBe(0);
    expect(outcome.removed_items).toEqual([
      "chunk 2/2 aliases[0]: alias equals its canonical",
      'chunk 2/2 aliases[2]: canonical "存在しない" names nothing the associations contain',
    ]);
    expect(server.imported).toHaveLength(1);
  });

  it("prunes chunks that share one checkpoint piece independently", async () => {
    // A long paragraph of repeated text splits into identical pieces, and
    // identical pieces reuse one checkpoint piece. Chunk 3's correction
    // makes "cd" an association name, so both reused chunks' "cd" alias is
    // removed and nothing else: on a shared output the second removal would
    // take "Aomine", and a shared removals list would list every removal
    // under both chunks.
    const text = "ab。".repeat(16) + "\n\ncd ab。";
    const repeated = JSON.stringify({
      associations: [{ subject: "ab", label: "is", object: "ab。ab", weight: 1.0 }],
      aliases: [
        { alias: "cd", canonical: "ab", kind: "concept" },
        { alias: "Aomine", canonical: "ab", kind: "concept" },
      ],
    });
    const third = JSON.stringify({
      associations: [],
      aliases: [{ alias: "ab", canonical: "ab。ab", kind: "concept" }],
    });
    const thirdCorrected = JSON.stringify({
      associations: [{ subject: "cd", label: "is", object: "ab", weight: 1.0 }],
    });
    const store = new FilesystemCheckpointStore(mkdtempSync(join(tmpdir(), "taguru-shared-")));
    const server = new FakeServer();
    const build = (responses: string[]) =>
      new TaguruIngester({
        context: "sake",
        llm: new FakeListChatModel({ responses }),
        client: server.client(),
        checkpoint_store: store,
        checkpoint_model_id: "fake-model",
        chunk_bytes: 44,
      });
    // Run 1 checkpoints the repeated piece (chunk 2 already reuses it), then
    // fails on chunk 3.
    await expect(
      build([repeated, "not json", "not json"]).ingestText(text, { source: "docs/repeated.md" }),
    ).rejects.toThrow();
    // Run 2 reuses that one piece for chunks 1 and 2.
    const outcome = await build([third, thirdCorrected]).ingestText(text, {
      source: "docs/repeated.md",
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.chunks_reused).toBe(2);
    expect(outcome.removed_items).toEqual([
      "chunk 1/3 aliases[0].alias: names something the associations already contain — " +
        "still so after the corrective turn; removed",
      "chunk 2/3 aliases[0].alias: names something the associations already contain — " +
        "still so after the corrective turn; removed",
    ]);
    expect(server.imported[0]).toContain('"alias":"Aomine"');
  });

  it("names a reused chunk's Stage 2 failure by its position in this run", async () => {
    // A reused piece carries the chunk_index of the run that wrote it. Run 1
    // (26 bytes) chunks the text [ab, c]; run 2 (16 bytes) chunks it
    // [a, b, c] and reuses c, written as chunk 2 of 2. Its standing schema
    // violation must fail the segment as chunk 3/3, where it sits now.
    const server = new FakeServer();
    server.schemaDocument = {
      type: "schema",
      version: "2026-11-13",
      mode: "warn",
      closed_labels: false,
      types: { xy: { is_a: [] }, yx: { is_a: [] } },
      relations: { is: { domain: ["xy"], range: ["yx"] } },
    };
    const text = "xyxyxyxy\n\nyxyxyxyx\n\nxyxyxyxyxyxy";
    const plain = JSON.stringify({ associations: [{ subject: "x", label: "near", object: "y" }] });
    const violation = JSON.stringify({
      associations: [
        { subject: "x", label: "schema:type", object: "yx" },
        { subject: "y", label: "schema:type", object: "yx" },
        { subject: "x", label: "is", object: "y" },
      ],
    });
    const store = new FilesystemCheckpointStore(mkdtempSync(join(tmpdir(), "taguru-position-")));
    const build = (responses: string[], chunkBytes: number) =>
      new TaguruIngester({
        context: "sake",
        llm: new FakeListChatModel({ responses }),
        client: server.client(),
        checkpoint_store: store,
        checkpoint_model_id: "fake-model",
        chunk_bytes: chunkBytes,
      });
    await expect(
      build([plain, violation, violation], 26).ingestText(text, { source: "docs/xy.md" }),
    ).rejects.toThrow(/chunk 2\/2: still has 1 cross-chunk/);
    await expect(
      build([plain, plain, violation], 16).ingestText(text, { source: "docs/xy.md" }),
    ).rejects.toThrow(/chunk 3\/3: still has 1 cross-chunk/);
  });
});
