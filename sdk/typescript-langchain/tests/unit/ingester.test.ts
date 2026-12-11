/** TaguruIngester with a deterministic fake chat model — mirrors the Python suite. */

import { BaseChatModel } from "@langchain/core/language_models/chat_models";
import { AIMessage, AIMessageChunk, type BaseMessage } from "@langchain/core/messages";
import type { ChatResult } from "@langchain/core/outputs";
import { FakeChatModel, FakeListChatModel } from "@langchain/core/utils/testing";
import { NotFoundError, PermissionDeniedError, ShardUnreachableError } from "taguru";
import { describe, expect, it } from "vitest";

import { MAX_PASSAGE_BYTES } from "../../src/extract.js";
import type { AttemptFailed, AttemptStarted, IngestEvent } from "../../src/events.js";
import { TaguruIngester } from "../../src/ingest.js";
import { FakeServer } from "./stub.js";

export const MODEL_ANSWER = JSON.stringify({
  associations: [
    { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0, paragraph: 1 },
    { subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0, paragraph: 0 },
    { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }, // duplicate
  ],
  aliases: [{ alias: "Aomine", canonical: "青嶺酒造", kind: "concept" }],
  questions: [{ paragraph: 1, question: "杜氏は誰?" }],
});

// The business-rule-invalid item issue #181's strict default rejects on sight
// (a zero weight) rather than letting merge() silently drop it — split out of
// MODEL_ANSWER so most fixtures stay a clean one-call success; reused by the
// lossy-mode and corrective-turn tests below. Corrective, not removable
// (ADR 0013): a present-but-wrong value is content a corrective turn can fix,
// so a strict run that never sees it fixed fails the source, while lossy
// merge() still drops it. An empty field would be mechanically removed
// instead (issue #1098).
const INVALID_ASSOCIATION = { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 0 };

export const DOC_TEXT = "青嶺酒造は1907年創業。\n\n青嶺酒造の杜氏は高瀬。";

// chunk_bytes: 40 splits DOC_TEXT into exactly its two paragraphs (one chunk
// each) — the minimum needed to exercise cross-chunk alias validation (issue
// #181 Stage 2), which only ever fires with more than one chunk.
export const CROSS_CHUNK_BYTES = 40;

// Chunk 1 (paragraph 0) introduces the concept name "1907年" as an
// association object.
export const CHUNK1_ANSWER = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0 }],
  aliases: [],
});
// Chunk 2 (paragraph 1) passes Stage 1 alone (every alias field present, not
// a self-alias) — the shadowing is only visible once chunk 1's "1907年" is
// in the merged name set, so only Stage 2's crossOutputIssues catches it.
export const CHUNK2_SHADOWING_ANSWER = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
  aliases: [{ alias: "1907年", canonical: "青嶺酒造", kind: "concept" }],
});
export const CHUNK2_CORRECTED_ANSWER = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }],
  aliases: [{ alias: "Sake", canonical: "青嶺酒造", kind: "concept" }],
});
// A Stage 2 correction that is itself Stage-1-invalid (a wrong-typed
// weight): the one failure a cross-chunk turn still has for an alias-only
// issue, now that a still-standing alias issue is removed (ADR 0022).
export const CHUNK2_INVALID_CORRECTION = JSON.stringify({
  associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: "strong" }],
  aliases: [{ alias: "Sake", canonical: "青嶺酒造", kind: "concept" }],
});

export const make = (server: FakeServer, responses: string[], fields: Record<string, unknown> = {}) =>
  new TaguruIngester({
    context: "sake",
    llm: new FakeListChatModel({ responses }),
    client: server.client(),
    questions: 2,
    ...fields,
  });

/**
 * Exercises the structured_output: true path end to end: unlike
 * FakeListChatModel (which implements bindTools() but ignores it — its own
 * _generate() only ever formats plain text, never tool_calls, and its
 * withStructuredOutput() override ignores includeRaw entirely), this fake
 * echoes pre-programmed tool_calls back through a real BaseChatModel, so
 * TaguruIngester's withStructuredOutput({ includeRaw: true }) pipeline runs
 * for real. _generate() must return an AIMessageChunk, not an AIMessage:
 * withStructuredOutput()'s default extraction step checks
 * AIMessageChunk.isInstance() on the model's output and silently falls back
 * to `parsed: null` otherwise (confirmed by direct probing — a plain
 * AIMessage fails that check even though it is otherwise identical).
 */
export class ToolCallingFakeChatModel extends BaseChatModel {
  toolCallArgs: Record<string, unknown>[];
  calls = 0;

  constructor(fields: { toolCallArgs: Record<string, unknown>[] }) {
    super({});
    this.toolCallArgs = fields.toolCallArgs;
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

/**
 * Returns pre-scripted AIMessage responses — so a test can attach
 * response_metadata, which FakeListChatModel's plain-string responses
 * cannot carry — and records every message array it was invoked with.
 * The twin of the Python suite's RecordingFakeMessagesListChatModel.
 */
export class RecordingFakeMessagesChatModel extends BaseChatModel {
  responses: AIMessage[];
  calls = 0;
  seenPrompts: BaseMessage[][] = [];

  constructor(fields: { responses: AIMessage[] }) {
    super({});
    this.responses = fields.responses;
  }

  _llmType(): string {
    return "recording-fake-messages";
  }

  async _generate(messages: BaseMessage[]): Promise<ChatResult> {
    this.seenPrompts.push(messages);
    const message = this.responses[this.calls]!;
    this.calls += 1;
    const text = typeof message.content === "string" ? message.content : "";
    return { generations: [{ text, message }] };
  }
}

export const makeWithMessages = (
  server: FakeServer,
  responses: AIMessage[],
  fields: Record<string, unknown> = {},
): { ingester: TaguruIngester; llm: RecordingFakeMessagesChatModel } => {
  const llm = new RecordingFakeMessagesChatModel({ responses });
  const ingester = new TaguruIngester({
    context: "sake",
    llm,
    client: server.client(),
    questions: 2,
    ...fields,
  });
  return { ingester, llm };
};

describe("TaguruIngester", () => {
  it("builds the batch and imports it", async () => {
    const server = new FakeServer();
    const outcome = await make(server, [MODEL_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });

    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(1);
    expect(outcome.chunks).toBe(1);
    expect(outcome.duplicates_dropped).toBe(1);
    expect(outcome.invalid_dropped).toBe(0);
    expect(outcome.associations).toBe(2);
    expect(outcome.aliases).toBe(1);
    expect(outcome.passage_stored).toBe(true);
    expect(outcome.embeddings_refresh_warning).toBeNull(); // 501 stays silent

    expect(server.imported).toHaveLength(1);
    const lines = server.imported[0]!.trim().split("\n").map((line) => JSON.parse(line));
    expect(lines[0].type).toBe("source");
    expect(lines[0].context_id).toBe("id-sake");
    expect(lines[0].create).toBeUndefined();
    expect(lines[1]).toEqual({ passage: DOC_TEXT }); // verbatim, unchunked
    expect(lines[2]).toEqual({ paragraph: 1, question: "杜氏は誰?" });
    expect(lines[3].paragraph).toBe(1);
    expect(lines[5]).toEqual({ alias: "Aomine", canonical: "青嶺酒造", kind: "concept" });
  });

  it("sections and locators render into the batch", async () => {
    // ADR 0007 §7/issue #347: ingestText(..., { sections, locators })
    // reaches the wire batch right after the question line.
    const server = new FakeServer();
    const outcome = await make(server, [MODEL_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
      sections: [{ paragraph: 0, section: "沿革" }],
      locators: [{ paragraph: 1, locator: { kind: "page", value: "3" } }],
    });
    expect(outcome.ok).toBe(true);
    const lines = server.imported[0]!.trim().split("\n").map((line) => JSON.parse(line));
    expect(lines).toContainEqual({ paragraph: 0, section: "沿革" });
    expect(lines).toContainEqual({ paragraph: 1, locator: { kind: "page", value: "3" } });
  });

  it("sections and locators are dropped without a passage", async () => {
    // include_passage: false strips the passage line, so sections/locators
    // (which attach to it) must be silently dropped too, not sent dangling
    // (src/ingest.rs:1518-1524).
    const server = new FakeServer();
    const outcome = await make(server, [MODEL_ANSWER], { include_passage: false }).ingestText(
      DOC_TEXT,
      {
        source: "docs/aomine.md",
        sections: [{ paragraph: 0, section: "沿革" }],
        locators: [{ paragraph: 1, locator: { kind: "page", value: "3" } }],
      },
    );
    expect(outcome.ok).toBe(true);
    const ndjson = server.imported[0]!;
    expect(ndjson).not.toContain("section");
    expect(ndjson).not.toContain("locator");
  });

  it("propagates section and locator counts from the server", async () => {
    // record() copies the server's ImportOutcome.sections_stored/
    // sections_dropped/locators_stored/locators_dropped onto IngestOutcome
    // (issue #347).
    const server = new FakeServer();
    server.importResultOverride = {
      context_id: "id-sake",
      source_id: "docs/aomine.md",
      created: false,
      retracted: 0,
      associations: 2,
      aliases: 1,
      passage_stored: true,
      passage_dropped: false,
      questions_stored: 1,
      questions_dropped: 0,
      sections_stored: 1,
      sections_dropped: 2,
      locators_stored: 3,
      locators_dropped: 4,
      association_paragraphs_dropped: 0,
    };
    const outcome = await make(server, [MODEL_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.sections_stored).toBe(1);
    expect(outcome.sections_dropped).toBe(2);
    expect(outcome.locators_stored).toBe(3);
    expect(outcome.locators_dropped).toBe(4);
  });

  it("dry run renders but never sends", async () => {
    const server = new FakeServer();
    const outcome = await make(server, [MODEL_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
      dry_run: true,
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.ndjson).toContain('"type":"source"');
    expect(server.imported).toEqual([]);
    expect(outcome.associations).toBe(0);
  });

  it("gives one corrective turn on a malformed answer", async () => {
    const server = new FakeServer();
    const outcome = await make(server, ["I cannot answer in JSON!", MODEL_ANSWER]).ingestText(
      DOC_TEXT,
      { source: "docs/aomine.md" },
    );
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);

    await expect(
      make(new FakeServer(), ["nope", "still nope"]).ingestText(DOC_TEXT, {
        source: "docs/aomine.md",
      }),
    ).rejects.toThrow(/would not produce the JSON object/);
  });

  it("stamps a create block when asked", async () => {
    const server = new FakeServer();
    await make(server, [MODEL_ANSWER], {
      create_context: true,
      context_description: "酒蔵の知識",
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    const header = JSON.parse(server.imported[0]!.split("\n", 1)[0]!);
    expect(header.create).toEqual({ name: "sake", description: "酒蔵の知識" });
  });

  // A context the fake directory does not list ("brand-new"): the header
  // names a context by id (#965), so a first ingest mints one client-side.
  const NEW_CONTEXT = {
    context: "brand-new",
    create_context: true,
    context_description: "新しい文脈",
    refresh_embeddings: false, // the fake directory never lists the new context
  };
  const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

  it("mints one id for a first ingest and names the context in create", async () => {
    const server = new FakeServer();
    const ingester = make(server, [MODEL_ANSWER, MODEL_ANSWER], NEW_CONTEXT);
    await ingester.ingestText(DOC_TEXT, { source: "docs/a.md" });
    await ingester.ingestText(DOC_TEXT, { source: "docs/b.md" });
    const headers = server.imported.map((batch) => JSON.parse(batch.split("\n", 1)[0]!));
    expect(headers).toHaveLength(2);
    expect(headers[0].context_id).toMatch(UUID);
    // The same id for every batch of this ingester's lifetime.
    expect(headers[1].context_id).toBe(headers[0].context_id);
    for (const header of headers) {
      expect(header.create).toEqual({ name: "brand-new", description: "新しい文脈" });
    }
  });

  it("a dry run and the import it precedes agree on the minted id", async () => {
    const server = new FakeServer();
    const ingester = make(server, [MODEL_ANSWER, MODEL_ANSWER], NEW_CONTEXT);
    const dry = await ingester.ingestText(DOC_TEXT, { source: "docs/a.md", dry_run: true });
    const dryId = JSON.parse(dry.ndjson!.split("\n", 1)[0]!).context_id;
    await ingester.ingestText(DOC_TEXT, { source: "docs/a.md" });
    expect(JSON.parse(server.imported[0]!.split("\n", 1)[0]!).context_id).toBe(dryId);
  });

  it("a failed directory listing does not mint a duplicate on a real import", async () => {
    // "The context exists but I cannot see it" must not become "mint a fresh
    // id and create a second one": a real import throws; a dry run, which
    // only renders NDJSON, still works.
    const server = new FakeServer();
    const client = server.client();
    client.contexts.list = async () => {
      throw new Error("directory unavailable");
    };
    const ingester = new TaguruIngester({
      llm: new FakeListChatModel({ responses: [MODEL_ANSWER, MODEL_ANSWER] }),
      client,
      questions: 2,
      ...NEW_CONTEXT,
    });
    const dry = await ingester.ingestText(DOC_TEXT, { source: "docs/a.md", dry_run: true });
    expect(dry.ok).toBe(true);
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/a.md" })).rejects.toThrow(
      /directory unavailable/,
    );
    expect(server.imported).toHaveLength(0);
  });

  it("requires a source id on documents", async () => {
    const server = new FakeServer();
    const outcomes = await make(server, [MODEL_ANSWER, MODEL_ANSWER]).ingestDocuments([
      { pageContent: DOC_TEXT, metadata: {} },
      { pageContent: DOC_TEXT, metadata: { source: "docs/aomine.md" } },
    ]);
    expect(outcomes[0]!.ok).toBe(false);
    expect(outcomes[0]!.error).toMatch(/source/);
    expect(outcomes[1]!.ok).toBe(true);

    await expect(
      make(new FakeServer(), [MODEL_ANSWER], { raise_on_error: true }).ingestDocuments([
        { pageContent: DOC_TEXT, metadata: {} },
      ]),
    ).rejects.toThrow(/source/);
  });

  it("records a real LLM-provider error as a failed outcome, not a rethrow", async () => {
    class ThrowingChatModel extends FakeListChatModel {
      async _generate(): Promise<never> {
        const error = new Error("rate limited");
        error.name = "RateLimitError";
        throw error;
      }
    }

    const outcomes = await new TaguruIngester({
      context: "sake",
      llm: new ThrowingChatModel({ responses: [] }),
      client: new FakeServer().client(),
      questions: 2,
    }).ingestDocuments([{ pageContent: DOC_TEXT, metadata: { source: "docs/aomine.md" } }]);
    expect(outcomes[0]!.ok).toBe(false);
    expect(outcomes[0]!.error).toMatch(/rate limited/);

    await expect(
      new TaguruIngester({
        context: "sake",
        llm: new ThrowingChatModel({ responses: [] }),
        client: new FakeServer().client(),
        questions: 2,
        raise_on_error: true,
      }).ingestDocuments([{ pageContent: DOC_TEXT, metadata: { source: "docs/aomine.md" } }]),
    ).rejects.toThrow(/rate limited/);
  });

  it("skips the passage-size cap when include_passage is false", async () => {
    const bigText = `${DOC_TEXT}\n\n${"a".repeat(MAX_PASSAGE_BYTES)}`;

    const outcome = await make(new FakeServer(), [MODEL_ANSWER], {
      include_passage: false,
      chunk_bytes: MAX_PASSAGE_BYTES + 1024,
    }).ingestText(bigText, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);

    // With include_passage true (the default), the same oversized text is
    // still rejected — the cap is real, just conditional on actually
    // needing it.
    await expect(
      make(new FakeServer(), [MODEL_ANSWER], {
        chunk_bytes: MAX_PASSAGE_BYTES + 1024,
      }).ingestText(bigText, { source: "docs/aomine.md" }),
    ).rejects.toThrow(/passage cap/);
  });

  it("rejects bad construction", () => {
    const llm = new FakeListChatModel({ responses: ["{}"] });
    const client = new FakeServer().client();
    expect(
      () => new TaguruIngester({ context: "c", llm, client, create_context: true }),
    ).toThrow(/context_description/);
    expect(() => new TaguruIngester({ context: "c", llm, client, questions: 99 })).toThrow(
      /questions/,
    );
  });

  it("rejects bad fact_budget, max_attempts, and corrective_replay_bytes", () => {
    const llm = new FakeListChatModel({ responses: ["{}"] });
    const client = new FakeServer().client();
    expect(() => new TaguruIngester({ context: "c", llm, client, fact_budget: 0 })).toThrow(
      /fact_budget/,
    );
    expect(() => new TaguruIngester({ context: "c", llm, client, max_attempts: 0 })).toThrow(
      /max_attempts must be between 1 and 10/,
    );
    expect(() => new TaguruIngester({ context: "c", llm, client, max_attempts: 11 })).toThrow(
      /max_attempts must be between 1 and 10/,
    );
    expect(
      () => new TaguruIngester({ context: "c", llm, client, corrective_replay_bytes: -1 }),
    ).toThrow(/corrective_replay_bytes/);
  });

  it("folds fact_budget into the system prompt", async () => {
    const { ingester, llm } = makeWithMessages(new FakeServer(), [new AIMessage(MODEL_ANSWER)], {
      fact_budget: 3,
    });
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const system = llm.seenPrompts[0]![0]!.content as string;
    expect(system).toContain("Keep this answer to at most 3 association(s) total");
  });

  it("prompts the table rule only for a text with a table (ADR 0066, #1190)", async () => {
    const empty = JSON.stringify({ associations: [] });
    const { ingester, llm } = makeWithMessages(new FakeServer(), [
      new AIMessage(empty),
      new AIMessage(empty),
    ]);
    const table = "青嶺酒造の銘柄。\n\n| 銘柄 | 度数 |\n| 青嶺 | 15 |";
    expect((await ingester.ingestText(table, { source: "docs/table.md" })).ok).toBe(true);
    expect((await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).ok).toBe(true);
    expect(llm.seenPrompts[0]![0]!.content as string).toContain(
      "- Tables: every cell of a row is one fact",
    );
    expect(llm.seenPrompts[1]![0]!.content as string).not.toContain("Tables:");
  });

  it("folds a fetched schema into the system prompt (ADR 0009 §11.4)", async () => {
    const server = new FakeServer();
    server.schemaDocument = {
      type: "schema",
      version: "2026-11-13",
      mode: "warn",
      closed_labels: false,
      types: { Brewery: { is_a: [] }, Person: { is_a: [] } },
      relations: { 杜氏: { domain: ["Brewery"], range: ["Person"] } },
    };
    const { ingester, llm } = makeWithMessages(server, [new AIMessage(MODEL_ANSWER)]);
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const system = llm.seenPrompts[0]![0]!.content as string;
    expect(system).toContain("Brewery");
    expect(system).toContain("杜氏: Brewery → Person");
  });

  it("omits the schema block from the system prompt when no schema is set", async () => {
    const server = new FakeServer();
    expect(server.schemaDocument).toBeNull();
    const { ingester, llm } = makeWithMessages(server, [new AIMessage(MODEL_ANSWER)]);
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const system = llm.seenPrompts[0]![0]!.content as string;
    expect(system).not.toContain("This context has a schema");
  });

  it("max_attempts extends corrective retries past the default, rebuilding not accumulating", async () => {
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [
        new AIMessage("still not json"),
        new AIMessage("nope, still not"),
        new AIMessage(MODEL_ANSWER),
      ],
      { max_attempts: 3 },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(3);
    expect(llm.seenPrompts).toHaveLength(3);
    // Every corrective turn rebuilds from the base: the third request must
    // still be 4 messages (system, user, latest bad answer, corrective) —
    // not 6 — proving the first bad answer was dropped, not accumulated.
    expect(llm.seenPrompts[2]).toHaveLength(4);
  });

  it("max_attempts of 1 skips the corrective turn", async () => {
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [new AIMessage("not json at all")],
      { max_attempts: 1 },
    );
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).rejects.toThrow(
      /would not produce the JSON object/,
    );
    expect(llm.seenPrompts).toHaveLength(1);
  });

  it("corrective_replay_bytes caps the replayed bad answer", async () => {
    const badAnswer = "not json at all, definitely not a JSON object";
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [new AIMessage(badAnswer), new AIMessage(MODEL_ANSWER)],
      { corrective_replay_bytes: 10 },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const replayed = llm.seenPrompts[1]!.at(-2)!.content as string;
    expect(replayed).toContain("[truncated to 10 bytes]");
    expect(replayed).not.toContain(badAnswer);
  });

  it("corrective_replay_bytes of 0 omits the bad answer", async () => {
    const badAnswer = "not json at all, definitely not a JSON object";
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [new AIMessage(badAnswer), new AIMessage(MODEL_ANSWER)],
      { corrective_replay_bytes: 0 },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const replayed = llm.seenPrompts[1]!.at(-2)!.content as string;
    expect(replayed).toBe("[omitted: not the requested JSON object]");
  });

  it("a length-limited bad answer asks for SHORTER and names the fact budget", async () => {
    const malformed = new AIMessage({
      content: "not json, and huge",
      response_metadata: { done_reason: "length" },
    });
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [malformed, new AIMessage(MODEL_ANSWER)],
      { fact_budget: 4 },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    const corrective = llm.seenPrompts[1]!.at(-1)!.content as string;
    expect(corrective).toContain("SHORTER");
    expect(corrective).toContain("cut off at the output limit");
    expect(corrective).toContain("Keep it to at most 4 association(s) total.");
    expect(corrective).not.toContain("Answer again with only the JSON object.");
  });

  it("defaults structured_output to false, so a model without bindTools still constructs", () => {
    const llm = new FakeChatModel({});
    const ingester = new TaguruIngester({ context: "c", llm, client: new FakeServer().client() });
    expect(ingester.structured_output).toBe(false);
  });

  it("structured_output: true raises at construction when the model cannot bind tools", () => {
    const llm = new FakeChatModel({});
    expect(
      () =>
        new TaguruIngester({
          context: "c",
          llm,
          client: new FakeServer().client(),
          structured_output: true,
        }),
    ).toThrow(/bindTools/);
  });

  it("structured_output: true drives ingestText through withStructuredOutput", async () => {
    const server = new FakeServer();
    const llm = new ToolCallingFakeChatModel({ toolCallArgs: [JSON.parse(MODEL_ANSWER)] });
    const outcome = await new TaguruIngester({
      context: "sake",
      llm,
      client: server.client(),
      questions: 2,
      structured_output: true,
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });

    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(1);
    expect(outcome.duplicates_dropped).toBe(1);
    expect(outcome.invalid_dropped).toBe(0);
    expect(outcome.associations).toBe(2);
    expect(outcome.aliases).toBe(1);
  });
});

describe("TaguruIngester (issue #181: lossless JSON repair and path-specific corrective retry)", () => {
  it("repairs a trailing-comma answer without an extra LLM call or item change", async () => {
    const answer =
      '{"associations": [{"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", ' +
      '"weight": 1.0},], "aliases": [], "questions": []}';
    const outcome = await make(new FakeServer(), [answer]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(1);
    expect(outcome.correction_attempts).toBe(0);
    expect(outcome.lossless_repairs).toEqual(["trailing_comma"]);
    // fake_server's /import stub echoes fixed counts — check the actual
    // rendered batch instead of outcome.associations.
    const facts = outcome
      .ndjson!.trim()
      .split("\n")
      .map((line) => JSON.parse(line))
      .filter((line) => "subject" in line);
    expect(facts).toEqual([{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 }]);
  });

  it("gives a wrong-typed field a path-specific corrective turn", async () => {
    const badWeightAnswer = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: "strong" }],
      aliases: [],
    });
    const events: IngestEvent[] = [];
    const { ingester, llm } = makeWithMessages(
      new FakeServer(),
      [new AIMessage(badWeightAnswer), new AIMessage(MODEL_ANSWER)],
      { on_event: (event: IngestEvent) => events.push(event) },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
    expect(outcome.correction_attempts).toBe(1);

    const corrective = llm.seenPrompts[1]!.at(-1)!.content as string;
    expect(corrective).toContain("That was valid JSON but not a valid extraction (1 issue(s)):");
    expect(corrective).toContain("associations[0].weight: expected finite non-zero number");
    expect(corrective).toContain("keep every item");

    const failed = events.find((event) => event.kind === "attempt_failed") as AttemptFailed;
    expect(failed.validation_issues).toEqual([
      'associations[0].weight: expected finite non-zero number, got string "strong"',
    ]);
  });

  it("fails the segment without import when a second answer is still invalid", async () => {
    const badAnswer = JSON.stringify({ associations: [INVALID_ASSOCIATION], aliases: [] });
    const server = new FakeServer();
    await expect(make(server, [badAnswer, badAnswer]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    })).rejects.toThrow(/invalid item/);
    expect(server.imported).toEqual([]);
  });

  it("never imports a length-limited answer even when its content happens to parse", async () => {
    // ADR 0001: a `length`-terminated answer is length-limited even when
    // its own content happens to parse cleanly — a valid prefix of a
    // cut-off extraction must never be imported as if complete.
    const truncatedButParseable = new AIMessage({
      content: MODEL_ANSWER,
      response_metadata: { done_reason: "length" },
    });
    const { ingester, llm } = makeWithMessages(new FakeServer(), [
      truncatedButParseable,
      new AIMessage(MODEL_ANSWER),
    ]);
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
    const corrective = llm.seenPrompts[1]!.at(-1)!.content as string;
    expect(corrective).toContain("SHORTER");

    const server = new FakeServer();
    await expect(
      makeWithMessages(server, [truncatedButParseable], { max_attempts: 1 }).ingester.ingestText(
        DOC_TEXT,
        { source: "docs/aomine.md" },
      ),
    ).rejects.toThrow(/would not produce the JSON object/);
    expect(server.imported).toEqual([]);
  });

  it("gives an empty answer one corrective then the named diagnosis", async () => {
    const server = new FakeServer();
    const { ingester, llm } = makeWithMessages(
      server,
      [new AIMessage(""), new AIMessage("")],
      { max_attempts: 5 },
    );
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).rejects.toThrow(
      /the answer was empty/,
    );
    // Bounded to exactly one corrective regardless of how high max_attempts is.
    expect(llm.seenPrompts).toHaveLength(2);

    const { ingester: recovers } = makeWithMessages(
      new FakeServer(),
      [new AIMessage(""), new AIMessage(MODEL_ANSWER)],
      { max_attempts: 5 },
    );
    const outcome = await recovers.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
  });

  it("treats a refusal finish reason as terminal, without a corrective turn", async () => {
    const refused = new AIMessage({
      content: "",
      response_metadata: { done_reason: "content_filter" },
    });
    const { ingester, llm } = makeWithMessages(new FakeServer(), [
      refused,
      new AIMessage(MODEL_ANSWER),
    ]);
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).rejects.toThrow(
      /policy refusal is terminal/,
    );
    expect(llm.seenPrompts).toHaveLength(1);
  });

  it("gives cross-chunk alias issues one targeted corrective turn", async () => {
    const server = new FakeServer();
    const events: IngestEvent[] = [];
    const { ingester, llm } = makeWithMessages(
      server,
      [
        new AIMessage(CHUNK1_ANSWER),
        new AIMessage(CHUNK2_SHADOWING_ANSWER),
        new AIMessage(CHUNK2_CORRECTED_ANSWER),
      ],
      { chunk_bytes: CROSS_CHUNK_BYTES, on_event: (event: IngestEvent) => events.push(event) },
    );
    const outcome = await ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.chunks).toBe(2);
    expect(outcome.llm_calls).toBe(3);
    expect(outcome.correction_attempts).toBe(1);

    const correctivePrompt = llm.seenPrompts.at(-1)!;
    expect(correctivePrompt[1]!.content as string).toContain("杜氏は高瀬"); // chunk 2's OWN user turn, replayed
    expect(correctivePrompt.at(-1)!.content as string).toContain(
      "names something the associations already contain",
    );

    const crossChunkStarted = events.filter(
      (event): event is AttemptStarted => event.kind === "attempt_started" && event.stage === "cross_chunk",
    );
    expect(crossChunkStarted).toHaveLength(1);
    expect(crossChunkStarted[0]!.chunk_index).toBe(1);
  });

  it("removes an alias issue the correction leaves standing (ADR 0022)", async () => {
    // The "corrective" answer repeats the exact same shadowing alias. Not a
    // second round and not a failure: the alias records a spelling, never a
    // fact, so it is removed with accounting and the facts import.
    const server = new FakeServer();
    const outcome = await makeWithMessages(
      server,
      [
        new AIMessage(CHUNK1_ANSWER),
        new AIMessage(CHUNK2_SHADOWING_ANSWER),
        new AIMessage(CHUNK2_SHADOWING_ANSWER),
      ],
      { chunk_bytes: CROSS_CHUNK_BYTES },
    ).ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.removed_items).toEqual([
      "chunk 2/2 aliases[0].alias: names something the associations already contain — " +
        "still so after the corrective turn; removed",
    ]);
    expect(server.imported).toHaveLength(1);
  });

  it("fails without import when a non-alias issue survives the correction (bounded re-check)", async () => {
    // A schema domain violation is content: one that survives the single
    // corrective turn fails the segment (ADR 0001 §8).
    const server = new FakeServer();
    server.schemaDocument = {
      type: "schema",
      version: "2026-11-13",
      mode: "warn",
      closed_labels: false,
      types: { Brewery: { is_a: [] }, Person: { is_a: [] } },
      relations: { 杜氏: { domain: ["Brewery"], range: ["Person"] } },
    };
    const violation = JSON.stringify({
      associations: [
        { subject: "青嶺酒造", label: "schema:type", object: "Person", weight: 1.0 },
        { subject: "高瀬", label: "schema:type", object: "Person", weight: 1.0 },
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0 },
      ],
      aliases: [],
    });
    await expect(
      makeWithMessages(server, [new AIMessage(violation), new AIMessage(violation)]).ingester.ingestText(
        "Person: 青嶺酒造、高瀬。青嶺酒造の杜氏は高瀬。",
        { source: "docs/aomine.md" },
      ),
    ).rejects.toThrow(/still has 1 cross-chunk issue\(s\) after correction/);
    expect(server.imported).toEqual([]);
  });

  it("fails without import when Stage 2's own corrective reply is structurally invalid", async () => {
    const chunk2InvalidCorrection = JSON.stringify({
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: "strong" }],
      aliases: [{ alias: "Sake", canonical: "青嶺酒造", kind: "concept" }],
    });
    const server = new FakeServer();
    await expect(
      makeWithMessages(
        server,
        [
          new AIMessage(CHUNK1_ANSWER),
          new AIMessage(CHUNK2_SHADOWING_ANSWER),
          new AIMessage(chunk2InvalidCorrection),
        ],
        { chunk_bytes: CROSS_CHUNK_BYTES },
      ).ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" }),
    ).rejects.toThrow(/cross-chunk correction still left/);
    expect(server.imported).toEqual([]);
  });

  it("lossy: true restores drop-and-proceed", async () => {
    const answer = JSON.stringify({ associations: [INVALID_ASSOCIATION], aliases: [] });

    const lossyOutcome = await make(new FakeServer(), [answer], { lossy: true }).ingestText(
      DOC_TEXT,
      { source: "docs/aomine.md" },
    );
    expect(lossyOutcome.ok).toBe(true);
    expect(lossyOutcome.llm_calls).toBe(1);
    expect(lossyOutcome.invalid_dropped).toBe(1);

    await expect(
      make(new FakeServer(), [answer, answer]).ingestText(DOC_TEXT, { source: "docs/aomine.md" }),
    ).rejects.toThrow(/invalid item/);
  });

  it("leaves the existing source untouched after a failed re-ingest", async () => {
    const server = new FakeServer();
    const outcome = await make(server, [MODEL_ANSWER]).ingestText(DOC_TEXT, {
      source: "docs/aomine.md",
    });
    expect(outcome.ok).toBe(true);
    expect(server.imported).toHaveLength(1);

    const badAnswer = JSON.stringify({ associations: [INVALID_ASSOCIATION], aliases: [] });
    await expect(
      make(server, [badAnswer, badAnswer]).ingestText(DOC_TEXT, { source: "docs/aomine.md" }),
    ).rejects.toThrow(/invalid item/);
    // The failed re-ingest never called /import — the prior batch stands.
    expect(server.imported).toHaveLength(1);
  });

  it("gives structured-output invalid args a validation corrective turn", async () => {
    const badArgs = {
      associations: [{ subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: "strong" }],
      aliases: [],
    };
    const goodArgs = JSON.parse(MODEL_ANSWER) as Record<string, unknown>;
    const llm = new ToolCallingFakeChatModel({ toolCallArgs: [badArgs, goodArgs] });
    const events: IngestEvent[] = [];
    const outcome = await new TaguruIngester({
      context: "sake",
      llm,
      client: new FakeServer().client(),
      questions: 2,
      structured_output: true,
      on_event: (event: IngestEvent) => events.push(event),
    }).ingestText(DOC_TEXT, { source: "docs/aomine.md" });
    expect(outcome.ok).toBe(true);
    expect(outcome.llm_calls).toBe(2);
    expect(outcome.correction_attempts).toBe(1);

    const failed = events.find((event) => event.kind === "attempt_failed") as AttemptFailed;
    expect(failed.validation_issues).toEqual([
      'associations[0].weight: expected finite non-zero number, got string "strong"',
    ]);
  });
});

// The id lookup (contextId): only "no such context" reads as null; any
// other listing failure carries its real cause out, so callers (the S3
// mirror sweep, refresh_embeddings) never misreport it as absent. Pinned
// identically in the Python suite.
describe("TaguruIngester.contextId", () => {
  it("resolves the name, and reads an absent name as null", async () => {
    const server = new FakeServer();
    expect(await make(server, []).contextId()).toBe("id-sake");
    expect(await make(server, [], { context: "no-such-context" }).contextId()).toBeNull();
  });

  it("reads a 404 listing as null unless strict", async () => {
    const server = new FakeServer();
    server.contextsListingStatus = 404;
    const ingester = make(server, []);
    expect(await ingester.contextId()).toBeNull();
    await expect(ingester.contextId(true)).rejects.toBeInstanceOf(NotFoundError);
  });

  it("propagates a listing failure that is not absence", async () => {
    const server = new FakeServer();
    server.contextsListingStatus = 403;
    await expect(make(server, []).contextId()).rejects.toBeInstanceOf(PermissionDeniedError);
  });

  it("lets refresh_embeddings report a forbidden listing, not a missing context", async () => {
    // The listing turns forbidden once the import has landed, so only the
    // refresh's own id lookup hears it: the real 403 must surface, never a
    // synthetic "context not found".
    const server = new FakeServer();
    const ingester = make(server, [MODEL_ANSWER], {
      refresh_embeddings: true,
      on_event: (event: IngestEvent) => {
        if (event.kind === "import_completed") {
          server.contextsListingStatus = 403;
        }
      },
    });
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).rejects.toBeInstanceOf(
      PermissionDeniedError,
    );
    expect(server.imported).toHaveLength(1);
  });

  it("refuses a partial directory view behind a router", async () => {
    // A shard the listing could not reach may hold the name: neither its
    // absence nor its uniqueness is proven, so a real import must not mint
    // a duplicate id — only the offline dry run renders on.
    const server = new FakeServer();
    server.contextsUnreached = [
      { shard: "http://shard-b:8248", context_ids: [], error: "connection refused" },
    ];
    const ingester = make(server, [MODEL_ANSWER, MODEL_ANSWER], { context: "brand-new" });
    const refusal = ingester.contextId();
    await expect(refusal).rejects.toBeInstanceOf(ShardUnreachableError);
    await expect(refusal).rejects.toMatchObject({
      status: 200,
      code: "shard_unreachable",
      body: server.contextsUnreached,
    });
    // Even a name the reachable shards do show is not proven unique.
    await expect(make(server, []).contextId()).rejects.toBeInstanceOf(ShardUnreachableError);
    const dry = await ingester.ingestText(DOC_TEXT, { source: "docs/a.md", dry_run: true });
    expect(dry.ok).toBe(true);
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/a.md" })).rejects.toBeInstanceOf(
      ShardUnreachableError,
    );
    expect(server.imported).toHaveLength(0);
  });

  it("does not report a refresh's unreachable shard as an embedding warning", async () => {
    // 502 shard_unreachable is a router's dead shard, not a provider
    // failure: it propagates instead of landing in
    // embeddings_refresh_warning.
    const server = new FakeServer();
    server.embeddingsRefreshStatus = 502;
    server.embeddingsRefreshCode = "shard_unreachable";
    const ingester = make(server, [MODEL_ANSWER], { refresh_embeddings: true });
    await expect(ingester.ingestText(DOC_TEXT, { source: "docs/aomine.md" })).rejects.toBeInstanceOf(
      ShardUnreachableError,
    );
    expect(server.imported).toHaveLength(1);
  });
});
