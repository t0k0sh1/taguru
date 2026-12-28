/** The full loop against the real server binary — mirrors the Python suite. */

import { randomUUID } from "node:crypto";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { Taguru } from "../../src/client.js";
import {
  AuthenticationError,
  ConflictError,
  EmbeddingUnavailableError,
  NotFoundError,
  PayloadTooLargeError,
  PermissionDeniedError,
  RateLimitError,
  ValidationError,
} from "../../src/errors.js";
import { citationKey } from "../../src/models.js";
import {
  ADMIN_TOKEN,
  READER_TOKEN,
  serverBinary,
  spawnServer,
  type SpawnedServer,
} from "./spawn.js";

const AOMINE_DOC = `青嶺酒造は1907年創業の架空の酒蔵である。代表銘柄は「青嶺」。

杜氏は高瀬である。高瀬は寒仕込みを重視する。

青嶺酒造は大量生産を行わない。`;

const fresh = () => `ts-${randomUUID().slice(0, 12)}`;

let client: Taguru;
let reader: Taguru;
let binary: string;
let server: SpawnedServer;

beforeAll(async () => {
  binary = serverBinary();
  server = await spawnServer(binary, {
    TAGURU_API_TOKENS: `admin:${ADMIN_TOKEN},reader:${READER_TOKEN}`,
    TAGURU_KEY_GRANTS: '{"reader": "read"}',
    // The default 1s auto-flush (spawn_flusher in src/main.rs) can race
    // "compacts and flushes" below: if a background tick lands between
    // seed() and flush(), it clears the dirty flag first and the explicit
    // flush() correctly reports nothing dirty, failing toContain(name).
    // Pin the interval well beyond the suite's runtime so it never fires.
    TAGURU_FLUSH_SECS: "3600",
  });
  client = new Taguru({ base_url: server.baseUrl, api_key: ADMIN_TOKEN });
  reader = new Taguru({ base_url: server.baseUrl, api_key: READER_TOKEN });
  await client.waitUntilReady({ timeout: 30 });
});

afterAll(() => {
  server.stop();
});

async function seed(name: string): Promise<string> {
  // Creates and seeds a context named `name`, returning its id.
  const row = await client.contexts.create(name, { description: "青嶺酒造という架空の酒蔵の知識" });
  const ctx = client.context(row.id);
  await ctx.addAssociations([
    { subject: "青嶺酒造", label: "創業年", object: "1907年", weight: 1.0, source_id: "docs/aomine.md", paragraph: 0 },
    { subject: "青嶺酒造", label: "代表銘柄", object: "青嶺", weight: 1.0, source_id: "docs/aomine.md", paragraph: 0 },
    { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0, source_id: "docs/aomine.md", paragraph: 1 },
    { subject: "高瀬", label: "重視する", object: "寒仕込み", weight: 1.0, source_id: "docs/aomine.md", paragraph: 1 },
    { subject: "青嶺酒造", label: "行う", object: "大量生産", weight: -1.0, source_id: "docs/aomine.md", paragraph: 2 },
  ]);
  await ctx.storePassages({ "docs/aomine.md": AOMINE_DOC });
  return row.id;
}

describe("context lifecycle", () => {
  it("creates, lists, updates, deletes", async () => {
    const name = fresh();
    const row = await client.contexts.create(name, { description: "d" });
    expect(await client.contexts.exists(row.id)).toBe(true);
    expect(row.name).toBe(name);
    // Names are not unique (#964, issue #961 decision 1): a duplicate
    // create mints a second, distinct context rather than conflicting.
    const twin = await client.contexts.create(name);
    expect(twin.id).not.toBe(row.id);
    expect(twin.name).toBe(name);
    expect(await client.contexts.delete(twin.id)).toBe(true);

    const entry = await client.contexts.get(row.id);
    expect(entry.description).toBe("d");

    const meta = await client.contexts.update(row.id, { description: "d2", dice_floor: 0.25 });
    expect(meta.description).toBe("d2");
    expect(meta.dice_floor).toBe(0.25);

    const ids: string[] = [];
    for await (const listed of client.contexts.iter({ limit: 2 })) {
      ids.push(listed.id);
    }
    expect(ids).toContain(row.id);

    const renamed = `${name}-renamed`;
    expect(await client.contexts.rename(row.id, renamed)).toBe(true);
    // The id — and so the path — never moves; only the name column does.
    const movedEntry = await client.contexts.get(row.id);
    expect(movedEntry.name).toBe(renamed);
    expect(movedEntry.description).toBe("d2");
    expect(movedEntry.dice_floor).toBe(0.25);

    expect(await client.contexts.delete(row.id)).toBe(true);
    const missing = await client.contexts.get(row.id).catch((caught: unknown) => caught);
    expect(missing).toBeInstanceOf(NotFoundError);
    expect((missing as NotFoundError).code).toBe("no_context");
  });
});

describe("graph writes and reads", () => {
  it("accumulates weight and validates", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const ctx = client.context(contextId);
    const op = { subject: "s", label: "l", object: "o", weight: 1.0, source_id: "a" };
    expect((await ctx.addAssociations([op])).applied).toBe(1);
    expect((await ctx.addAssociations([{ ...op, source_id: "b" }])).applied).toBe(1);

    const page = await ctx.query({ subject: "s", label: "l" });
    expect(page.total).toBe(1);
    expect(page.matches[0]!.weight).toBe(1.0);
    expect(page.matches[0]!.count).toBe(2);
    expect(page.matches[0]!.attributions.map((a) => a.source_id).sort()).toEqual(["a", "b"]);

    await expect(ctx.addAssociations([{ ...op, weight: 1e300 }])).rejects.toBeInstanceOf(
      ValidationError,
    );
    await expect(ctx.addAssociations([{ ...op, subject: "" }])).rejects.toBeInstanceOf(
      ValidationError,
    );
    await client.contexts.delete(contextId);
  });

  it("serves the read surface", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    expect((await ctx.recall("青嶺酒造")).total).toBeGreaterThanOrEqual(4);

    const both = await ctx.query({ subject: "青嶺酒造", label: ["杜氏", "代表銘柄"] });
    expect(new Set(both.matches.map((m) => m.object))).toEqual(new Set(["高瀬", "青嶺"]));

    const negated = await ctx.query({ subject: "青嶺酒造", label: "行う" });
    expect(negated.matches[0]!.weight).toBe(-1.0);

    const outline = await ctx.describe("青嶺酒造");
    expect(outline).not.toBeNull();
    expect(outline!.as_subject.some((u) => u.label === "杜氏")).toBe(true);
    expect(await ctx.describe("存在しない概念")).toBeNull();

    const walked = await ctx.explore(["青嶺酒造"], { max_depth: 2 });
    const twoHop = walked.matches.find((m) => m.association.object === "寒仕込み");
    expect(twoHop?.distance).toBe(2);

    const activated = await ctx.activate(["青嶺酒造"], { limit: 10 });
    const strengths = activated.matches.map((m) => m.strength);
    expect(strengths).toEqual([...strengths].sort((a, b) => b - a));

    const threads = await ctx.paths("青嶺酒造", "寒仕込み");
    expect(threads.total).toBe(1);
    expect(threads.capped).toBe(false);
    expect(threads.matches[0]!.path).toEqual(["青嶺酒造", "高瀬", "寒仕込み"]);
    expect(threads.matches[0]!.associations.map((a) => a.label)).toEqual(["杜氏", "重視する"]);

    const tail = await ctx.changes();
    expect(tail.events).toEqual([]);
    await ctx.addAssociations([
      { subject: "青嶺酒造", label: "所在地", object: "霧沢町", weight: 1.0 },
    ]);
    const page = await ctx.changes({ since: tail.next });
    expect(page.events.map((e) => [e.type, e.count])).toEqual([["associations_added", 1]]);
    expect(page.more).toBe(false);
    expect((await ctx.changes({ since: page.next })).events).toEqual([]);

    expect((await ctx.unreachableFrom(["青嶺酒造"])).total).toBe(0);

    const labels = await ctx.listLabels();
    expect(labels.labels).toContain("杜氏");
    const iterated: string[] = [];
    for await (const label of ctx.iterLabels()) {
      iterated.push(label);
    }
    expect(iterated).toEqual(labels.labels);
    await client.contexts.delete(contextId);
  });

  it("resumes recall pagination from a match object without a 400 (MatchCursor structural trap)", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    const first = await ctx.recall("青嶺酒造", { limit: 1 });
    expect(first.matches).toHaveLength(1);
    expect(first.total).toBeGreaterThan(1);

    // `first.matches[0]` is a full `Association` — it carries `count` and
    // `attributions` on top of the four fields `MatchCursor` wants. Passing
    // it straight back as `after` type-checks (Association structurally
    // satisfies MatchCursor), but the server's `MatchCursor` rejects
    // unrecognized fields; the SDK must narrow it before it hits the wire.
    const second = await ctx.recall("青嶺酒造", { limit: 1, after: first.matches[0] });
    expect(second.matches).toHaveLength(1);
    expect(second.matches[0]!.object).not.toEqual(first.matches[0]!.object);

    await client.contexts.delete(contextId);
  });

  it("resolves cues across kinds and floors", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    const exact = await ctx.resolve("青嶺酒造");
    expect(exact[0]).toMatchObject({ name: "青嶺酒造", kind: "exact", tier: "lexical", score: 1.0 });

    const fuzzy = await ctx.resolve("青嶺酒蔵");
    expect(fuzzy.some((c) => c.name === "青嶺酒造")).toBe(true);

    const wide = await ctx.resolve("青嶺", { dice_floor: 0.1 });
    const narrow = await ctx.resolve("青嶺", { dice_floor: 0.9 });
    expect(wide.length).toBeGreaterThanOrEqual(narrow.length);

    expect((await ctx.resolveLabel("杜氏"))[0]!.name).toBe("杜氏");
    await client.contexts.delete(contextId);
  });
});

describe("aliases", () => {
  it("registers, iterates, re-registers as a no-op, removes", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    expect(
      await ctx.addAliases({ concepts: { "Aomine Brewery": "青嶺酒造" }, labels: { brewer: "杜氏" } }),
    ).toBe(2);
    const page = await ctx.getAliases();
    expect(page.concepts).toEqual({ "Aomine Brewery": "青嶺酒造" });

    const namespaces: string[] = [];
    for await (const entry of ctx.iterAliases()) {
      namespaces.push(entry.namespace);
    }
    expect(namespaces).toEqual(["concept", "label"]);

    expect((await ctx.resolve("Aomine Brewery"))[0]).toMatchObject({
      name: "青嶺酒造",
      kind: "alias",
    });

    // Identical re-registration is a no-op — pins add_aliases' retry-safety.
    expect(await ctx.addAliases({ concepts: { "Aomine Brewery": "青嶺酒造" } })).toBe(1);

    await expect(ctx.addAliases({ concepts: { 高瀬: "青嶺酒造" } })).rejects.toBeInstanceOf(
      ConflictError,
    );

    expect(await ctx.removeAliases({ concepts: ["Aomine Brewery"], labels: ["brewer"] })).toBe(2);
    expect((await ctx.getAliases()).concepts).toEqual({});
    await client.contexts.delete(contextId);
  });
});

describe("sources and citations", () => {
  it("stores, lists, looks up, searches, cites, retracts", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    const stored = await ctx.storePassages(
      { "docs/extra.md": "第一段落。\n\n第二段落。" },
      {
        questions: { "docs/extra.md": [{ paragraph: 1, question: "二番目は?" }, { paragraph: 9, question: "範囲外" }] },
        sections: { "docs/extra.md": [{ paragraph: 0, section: "冒頭" }, { paragraph: 8, section: "範囲外" }] },
      },
    );
    expect(stored).toMatchObject({
      stored: 1,
      questions_stored: 1,
      questions_dropped: 1,
      sections_stored: 1,
      sections_dropped: 1,
    });

    const sources = await ctx.listSources();
    expect(new Set(sources.entries.map((entry) => entry.id))).toEqual(new Set(["docs/aomine.md", "docs/extra.md"]));

    const lookup = await ctx.lookupPassages(["docs/aomine.md", "missing.md"]);
    expect(lookup.passages["docs/aomine.md"]).toBe(AOMINE_DOC);
    expect(lookup.missing).toEqual(["missing.md"]);

    const page = await ctx.searchPassages("杜氏は高瀬である", { limit: 3 });
    expect(page.hits[0]!.source_id).toBe("docs/aomine.md");
    expect(page.hits[0]!.lanes.bm25).toBeDefined();
    expect(page.hits[0]!.lanes.vector).toBeUndefined();
    // The plan (#151): response-level lane verdicts beside the hits.
    expect(page.plan.contexts[0]!.lanes.bm25.ran).toBe(true);
    expect(page.plan.contexts[0]!.lanes.vector.ran).toBe(false);
    expect(page.plan.contexts[0]!.lanes.vector.reason).toBe(
      "no embedding provider is configured",
    );

    const cited = await ctx.citePassage("docs/aomine.md", 1);
    expect(cited.text).toContain("杜氏は高瀬");
    await expect(ctx.citePassage("missing.md", 0)).rejects.toBeInstanceOf(NotFoundError);
    await expect(ctx.citePassage("docs/aomine.md", 99)).rejects.toBeInstanceOf(NotFoundError);

    const retracted = await ctx.retractSource("docs/extra.md");
    expect(retracted.passage_removed).toBe(true);
    await client.contexts.delete(contextId);
  });

  it("annotates, lists, shows notes on the read surfaces, deletes (#1208)", async () => {
    const contextId = await seed(fresh());
    const ctx = client.context(contextId);

    const onParagraph = await ctx.annotatePassage("docs/aomine.md", "杜氏名は蔵の資料と一致", {
      paragraph: 1,
    });
    expect(onParagraph).toMatchObject({
      source_id: "docs/aomine.md",
      paragraph: 1,
      body: "杜氏名は蔵の資料と一致",
      stale: false,
    });
    const whole = await ctx.annotatePassage("docs/aomine.md", "架空の酒蔵");
    expect(whole.paragraph).toBeNull();

    const listed = await ctx.listAnnotations("docs/aomine.md");
    expect(listed.annotations.map((note) => note.id)).toEqual([onParagraph.id, whole.id]);

    const newestFirst = [whole.id, onParagraph.id];
    const cited = await ctx.citePassage("docs/aomine.md", 1);
    expect(cited.annotations?.map((note) => note.id)).toEqual(newestFirst);
    expect(cited.annotations_omitted).toBeUndefined();
    const lookup = await ctx.lookupPassages(["docs/aomine.md"]);
    expect(lookup.annotations?.["docs/aomine.md"]?.map((note) => note.id)).toEqual(newestFirst);
    const top = (await ctx.searchPassages("杜氏は高瀬である", { limit: 1 })).hits[0]!;
    expect(top.paragraph).toBe(1);
    expect(top.annotations?.map((note) => note.id)).toEqual(newestFirst);

    await expect(ctx.annotatePassage("missing.md", "note")).rejects.toBeInstanceOf(NotFoundError);
    await expect(
      ctx.annotatePassage("docs/aomine.md", "note", { paragraph: 99 }),
    ).rejects.toBeInstanceOf(NotFoundError);

    expect(await ctx.deleteAnnotation(onParagraph.id)).toEqual({
      deleted: true,
      source_id: "docs/aomine.md",
    });
    expect(await ctx.deleteAnnotation(onParagraph.id)).toEqual({ deleted: false, source_id: null });
    expect((await ctx.listAnnotations("docs/aomine.md")).annotations.map((note) => note.id)).toEqual([
      whole.id,
    ]);
    await client.contexts.delete(contextId);
  });

  it("source metadata lists back under entries and pre-filters search (#167)", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name, { description: "metadata" })).id;
    const ctx = client.context(contextId);
    await ctx.storePassages(
      {
        "a.md": "共通語の資料。\n\n酒の由来について。",
        "b.md": "共通語の資料。\n\n蔵開きの祭りについて。",
      },
      { tags: { "a.md": ["酒"] }, dates: { "a.md": 1000 } },
    );

    const listed = await ctx.listSources();
    const entries = new Map(listed.entries.map((entry) => [entry.id, entry]));
    expect(entries.get("a.md")!.tags).toEqual(["酒"]);
    expect(entries.get("a.md")!.date).toBe(1000);
    expect(entries.get("a.md")!.stored_at).toBeDefined();
    expect(entries.get("b.md")!.tags).toBeUndefined();

    const filtered = await ctx.searchPassages("共通語の資料", { tags: ["酒"] });
    expect(new Set(filtered.hits.map((hit) => hit.source_id))).toEqual(new Set(["a.md"]));
    expect(filtered.plan.contexts[0]!.filter).toEqual({
      eligible_sources: 1,
      total_sources: 2,
    });

    // The half-open window over date ?? stored_at: b.md's only
    // timestamp is the stamp (now), far past the fixture date.
    const dated = await ctx.searchPassages("共通語の資料", { until: 1500 });
    expect(new Set(dated.hits.map((hit) => hit.source_id))).toEqual(new Set(["a.md"]));
    const unfiltered = await ctx.searchPassages("共通語の資料");
    expect(unfiltered.hits).toHaveLength(2);
    expect(unfiltered.plan.contexts[0]!.filter).toBeUndefined();

    const explained = await ctx.explainSearchPassages("共通語の資料", "b.md", {
      tags: ["酒"],
    });
    expect(explained.verdict).toBe("filtered_out");

    const cross = await client.searchPassages("共通語の資料", {
      context_ids: [contextId],
      tags: ["酒"],
    });
    expect(new Set(cross.hits.map((hit) => hit.source_id))).toEqual(new Set(["a.md"]));
    expect(cross.plan.contexts[0]!.filter?.eligible_sources).toBe(1);
    await client.contexts.delete(contextId);
  });

  it("searchCommunities refuses without an artifact and verdicts staleness with one", async () => {
    // The artifact is normally built by `taguru communities`; building
    // the same shapes by hand through the API is exactly what makes it
    // an ordinary context.
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    await expect(ctx.searchCommunities("何がテーマか")).rejects.toBeInstanceOf(NotFoundError);

    const derived = `${name}::communities`;
    const derivedId = (await client.contexts.create(derived)).id;
    const revision = (await client.contexts.get(contextId)).revision;
    const manifest = {
      type: "communities_manifest",
      algorithm: "louvain-cc/1",
      source_context_id: contextId,
      revision,
      levels: 1,
      communities: [
        { id: "L0-0", level: 0, fingerprint: "00aa00aa00aa00aa", concept_count: 3 },
      ],
    };
    const dctx = client.context(derivedId);
    await dctx.storePassages(
      {
        "community:L0-0": "青嶺酒造の造りと杜氏についての要約。",
        "communities:manifest": JSON.stringify(manifest),
      },
      // As `taguru communities` writes it: the summary names its own
      // fingerprint, which the hit reports (ADR 0056).
      { tags: { "community:L0-0": ["community-fingerprint:00aa00aa00aa00aa"] } },
    );
    await dctx.addAssociations([
      { subject: "community:L0-0", label: "contains", object: "青嶺酒造", weight: 3.0 },
      { subject: "community:L0-0", label: "contains", object: "高瀬", weight: 2.0 },
    ]);

    // The default artifact id derives from the source's id server-side,
    // so a hand-minted artifact is addressed with `derived_id`.
    let page = await ctx.searchCommunities("青嶺酒造", { derived_id: derivedId });
    expect(page.derived_id).toBe(derivedId);
    expect(page.derived_name).toBe(derived);
    expect(page.stale).toBe(false);
    expect(page.hits[0]!.community_id).toBe("L0-0");
    expect(page.hits[0]!.fingerprint).toBe("00aa00aa00aa00aa");
    expect(page.hits[0]!.level).toBe(0);
    expect(page.hits[0]!.members![0]!.name).toBe("青嶺酒造");

    // A source-graph write flips the verdict immediately.
    await ctx.addAssociations([
      { subject: "青嶺酒造", label: "所在地", object: "山あい", weight: 1.0 },
    ]);
    page = await ctx.searchCommunities("青嶺酒造", { derived_id: derivedId });
    expect(page.stale).toBe(true);
    expect(page.revision.current_graph).toBeGreaterThan(page.revision.recorded_graph);

    await client.contexts.delete(derivedId);
    await client.contexts.delete(contextId);
  });

  it("answers 501 for embeddings refresh without a provider", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const error = await client
      .context(contextId)
      .refreshEmbeddings()
      .catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(EmbeddingUnavailableError);
    expect((error as EmbeddingUnavailableError).reason).toBe("not_configured");
    expect((error as EmbeddingUnavailableError).code).toBe("embeddings_unconfigured");
    await client.contexts.delete(contextId);
  });

  it("reports no embedding provider configured", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const status = await client.context(contextId).embeddingsStatus();
    expect(status.provider_model).toBeNull();
    expect(status.glosses).toBeUndefined();
    expect(status.passages).toBeUndefined();
    await client.contexts.delete(contextId);
  });

  it("analyzeCommunities returns NDJSON with a header line", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const body = await client.context(contextId).analyzeCommunities();
    const lines = body.split("\n").filter((line) => line.length > 0);
    expect(lines.length).toBeGreaterThan(0);
    const header = JSON.parse(lines[0]!);
    expect(header.type).toBe("communities");
    expect(header.version).toBe("2026-11-13");
    expect(header.context_id).toBe(contextId);
    await client.contexts.delete(contextId);
  });
});

describe("transfer and maintenance", () => {
  it("round-trips export → import idempotently", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);
    await ctx.addAliases({ concepts: { Aomine: "青嶺酒造" } });
    const note = await ctx.annotatePassage("docs/aomine.md", "架空の酒蔵", { paragraph: 0 });
    const stream = await ctx.export();

    // The stream names its context by id (#965): a restore under a fresh id
    // and name is a copy, not a replace of the original.
    const restoredName = `${name}-restored`;
    const restoredId = randomUUID();
    const renamed = stream
      .replaceAll(contextId, restoredId)
      .replaceAll(`"${name}"`, `"${restoredName}"`);
    const outcomes = await client.importBatches(renamed);
    expect(outcomes.batches.every((o) => o.context_id === restoredId)).toBe(true);
    // The annotation rides the stream whole (ADR 0067).
    expect(outcomes.batches.map((o) => o.annotations_stored ?? 0).reduce((a, b) => a + b)).toBe(1);

    const restored = client.context(restoredId);
    expect((await restored.listAnnotations("docs/aomine.md")).annotations).toEqual([note]);
    const before = (await restored.query({ subject: "青嶺酒造", label: "杜氏" })).matches[0]!;
    const repeated = await client.importBatches(renamed);
    expect(repeated.batches.every((o) => o.annotations_stored === 0)).toBe(true);
    const after = (await restored.query({ subject: "青嶺酒造", label: "杜氏" })).matches[0]!;
    expect(after.weight).toBe(before.weight);
    expect(after.count).toBe(before.count);

    // exportStream yields the same bytes export() returns.
    const chunks: Uint8Array[] = [];
    for await (const chunk of ctx.exportStream()) {
      chunks.push(chunk);
    }
    expect(Buffer.concat(chunks).toString("utf-8")).toBe(stream);

    await client.contexts.delete(contextId);
    await client.contexts.delete(restoredId!);
  });

  it("compacts and flushes", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);
    // Freshly seeded → dirty → flush names it. (Compact persists as part of
    // its rebuild, so the order matters: flush first.)
    expect(await client.flush()).toContain(name);
    await ctx.retractSource("docs/aomine.md");
    const outcome = await ctx.compact();
    expect(outcome.bytes_after).toBeLessThanOrEqual(outcome.bytes_before);
    await client.contexts.delete(contextId);
  });

  it("promotes a source and previews with dry_run", async () => {
    const name = fresh();
    const destination = `${name}-dest`;
    const contextId = await seed(name);
    const destinationId = (await client.contexts.create(destination)).id;
    const scratch = client.context(contextId);

    const preview = await scratch.promote(destinationId, ["docs/aomine.md"], { dry_run: true });
    expect(preview.batches).toHaveLength(1);
    expect(preview.audit).toBeUndefined();
    // A dry run writes nothing.
    expect((await client.context(destinationId).listSources()).total).toBe(0);

    const outcome = await scratch.promote(destinationId, ["docs/aomine.md"]);
    expect(outcome.batches[0]!.source_id).toBe("docs/aomine.md");
    expect(outcome.batches[0]!.context_id).toBe(destinationId);
    expect(outcome.audit).toBeDefined();
    expect(outcome.audit!.detector).toBe("consolidation/1");
    expect((await client.context(destinationId).listSources()).total).toBe(1);

    await client.contexts.delete(destinationId);
    await client.contexts.delete(contextId);
  });

  it("audits vocabulary twins", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const ctx = client.context(contextId);
    await ctx.addAssociations([
      { subject: "株式会社青嶺", label: "kind", object: "会社", weight: 1.0 },
      { subject: "青嶺株式会社", label: "kind", object: "会社", weight: 1.0 },
    ]);
    const audit = await ctx.auditVocabulary({ dice_floor: 0.4 });
    expect(
      audit.lexical_concepts.some(
        (pair) => new Set([pair.a, pair.b]).size === 2 && [pair.a, pair.b].includes("株式会社青嶺"),
      ),
    ).toBe(true);
    await client.contexts.delete(contextId);
  });

  it("audits drift: unsourced weight and dead-canonical aliases", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const ctx = client.context(contextId);
    // No `source`: this weight lands unexplained by any named source.
    await ctx.addAssociations([
      { subject: "青嶺酒造", label: "kind", object: "会社", weight: 1.0 },
    ]);
    await ctx.addAssociations([
      { subject: "高瀬", label: "kind", object: "杜氏", weight: 1.0, source_id: "docs/a.md" },
    ]);
    await ctx.retractAssociation("高瀬", "kind", "杜氏");
    expect(await ctx.addAliases({ concepts: { タカセ: "高瀬" } })).toBe(1);

    const audit = await ctx.auditDrift();
    expect(audit.total).toBe(1);
    expect(audit.unsourced[0]!.association.subject).toBe("青嶺酒造");
    expect(audit.unsourced[0]!.unsourced_weight).toBe(1.0);
    expect(audit.dead_concept_aliases).toEqual({ タカセ: "高瀬" });
    expect(audit.twins).toBeNull();

    const floored = await ctx.auditDrift({ unsourced_floor: 10.0 });
    expect(floored.total).toBe(0);
    expect(floored.unsourced).toEqual([]);

    const withTwins = await ctx.auditDrift({ include_twins: true, dice_floor: 0.4 });
    expect(withTwins.twins).not.toBeNull();
    await client.contexts.delete(contextId);
  });

  it("resumes drift-audit pagination from an unsourced entry's association (MatchCursor structural trap)", async () => {
    const name = fresh();
    const contextId = (await client.contexts.create(name)).id;
    const ctx = client.context(contextId);
    // Two unsourced edges so a limit:1 page has somewhere to resume from.
    await ctx.addAssociations([{ subject: "青嶺酒造", label: "kind", object: "会社", weight: 1.0 }]);
    await ctx.addAssociations([{ subject: "高瀬", label: "kind", object: "杜氏", weight: 1.0 }]);

    const first = await ctx.auditDrift({ limit: 1 });
    expect(first.unsourced).toHaveLength(1);
    expect(first.total).toBe(2);

    // `unsourced[0].association` is a full `Association` — it carries
    // `count`/`attributions` beyond what `MatchCursor` wants. Passing it
    // straight back as `after` must not 400.
    const second = await ctx.auditDrift({ limit: 1, after: first.unsourced[0]!.association });
    expect(second.unsourced).toHaveLength(1);
    expect(second.unsourced[0]!.association.subject).not.toEqual(
      first.unsourced[0]!.association.subject,
    );

    await client.contexts.delete(contextId);
  });
});

describe("auth and limits", () => {
  it("rejects wrong or missing tokens with 401", async () => {
    const baseUrl = server.baseUrl;
    const wrong = new Taguru({ base_url: baseUrl, api_key: "wrong-token", retries: 0 });
    await expect(wrong.contexts.list()).rejects.toMatchObject({ code: "unauthorized" });
    const missing = new Taguru({ base_url: baseUrl, api_key: "", retries: 0 });
    await expect(missing.contexts.list()).rejects.toBeInstanceOf(AuthenticationError);
    // Probes stay token-free.
    await missing.live();
    await missing.health();
  });

  it("denies writes to a key granted only Read", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = reader.context(contextId);
    expect((await ctx.recall("青嶺酒造")).total).toBeGreaterThan(0);
    await expect(
      ctx.addAssociations([{ subject: "s", label: "l", object: "o", weight: 1.0 }]),
    ).rejects.toBeInstanceOf(PermissionDeniedError);
    await expect(reader.contexts.delete(contextId)).rejects.toBeInstanceOf(PermissionDeniedError);
    await expect(reader.flush()).rejects.toBeInstanceOf(PermissionDeniedError);
    await client.contexts.delete(contextId);
  });

  it("rate limits with retry-after and caps bodies with 413", async () => {
    const limited = await spawnServer(binary, {
      TAGURU_API_TOKEN: "rl-token",
      TAGURU_RATE_LIMIT_PER_MIN: "3",
      TAGURU_MAX_BODY_BYTES: "1024",
    });
    try {
      const c = new Taguru({ base_url: limited.baseUrl, api_key: "rl-token", retries: 0 });
      await c.waitUntilReady({ timeout: 30 });
      const capId = (await c.contexts.create("cap")).id;

      const big = Array.from({ length: 200 }, (_, i) => ({
        subject: `s${i}`,
        label: "l",
        object: "o".repeat(40),
        weight: 1.0,
      }));
      const capped = await c
        .context(capId)
        .addAssociations(big)
        .catch((caught: unknown) => caught);
      expect(capped).toBeInstanceOf(PayloadTooLargeError);
      // The cap breach speaks the JSON error shape, code included.
      expect((capped as PayloadTooLargeError).code).toBe("payload_too_large");

      const rateLimited = await (async () => {
        for (let i = 0; i < 10; i += 1) {
          await c.contexts.list();
        }
        return null;
      })().catch((caught: unknown) => caught);
      expect(rateLimited).toBeInstanceOf(RateLimitError);
      expect((rateLimited as RateLimitError).retry_after).toBeGreaterThan(0);
      await c.health(); // probes stay exempt while throttled
    } finally {
      limited.stop();
    }
  });
});

describe("retrieve end to end", () => {
  it("answers the qa_recall-style question with citations", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const result = await client
      .context(contextId)
      .retrieve("青嶺酒造", { text_fallback_query: "杜氏は高瀬である" });

    expect(result.resolved["青嶺酒造"]![0]!.kind).toBe("exact");
    expect(result.outline["青嶺酒造"]).not.toBeNull();
    const toji = result.associations.filter((a) => a.label === "杜氏");
    expect(toji[0]?.object).toBe("高瀬");
    expect(result.citations.size).toBeGreaterThan(0);
    const key = citationKey("docs/aomine.md", 1);
    if (result.citations.has(key)) {
      expect(result.citations.get(key)!.text).toContain("高瀬");
    }
    expect(result.passage_hits).toEqual([]);
    await client.contexts.delete(contextId);
  });
});

describe("assembleEvidence end to end", () => {
  it("assembles a budgeted evidence package from a live corpus", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    const pkg = await ctx.assembleEvidence("青嶺酒造", { text_fallback_query: "杜氏は高瀬である" });
    expect(pkg.items.length).toBeGreaterThan(0);
    const kinds = new Set(pkg.items.map((item) => item.kind));
    expect(kinds.has("association")).toBe(true);
    expect(pkg.plan.lanes.communities.ran).toBe(false);
    expect(pkg.plan.reranker.configured).toBe(false);
    expect(pkg.budget.limits.max_items).toBe(40);
    expect(pkg.budget.items_used).toBe(pkg.items.length);
    // `omitted` is capped; `omitted_total` never is (ADR 0006 §10).
    expect(pkg.omitted_total).toBeGreaterThanOrEqual(pkg.omitted.length);

    // A tiny item budget forces omissions, observably (never an error).
    const tight = await ctx.assembleEvidence("青嶺酒造", { budget: { max_items: 1 } });
    expect(tight.items.length).toBeLessThanOrEqual(1);
    if (tight.omitted_total > 0) {
      const total = Object.values(tight.omitted_by_reason).reduce((a, b) => a + b, 0);
      expect(total).toBe(tight.omitted_total);
    }

    await client.contexts.delete(contextId);
  });
});

const GHOST_ID = "ead6ef03-d61e-460c-933d-6d450c50a1e5";

describe("groups and cross-context search", () => {
  /** Two contexts holding one distinct fact (graph + passage) each. */
  /** Returns `[sakeName, teaName, sakeId, teaId]` — group members and
   * cross-search bodies take the ids (#965), as do `/contexts/{id}/…`
   * calls (#964); the names are display labels. */
  async function seededPair(base: string): Promise<[string, string, string, string]> {
    const sake = `${base}-sake`;
    const tea = `${base}-tea`;
    const sakeId = (await client.contexts.create(sake, { description: "酒蔵の知識" })).id;
    const teaId = (await client.contexts.create(tea, { description: "茶園の知識" })).id;
    await client.context(sakeId).addAssociations([
      { subject: "青嶺酒造", label: "代表銘柄", object: "青嶺", weight: 1.0, source_id: "sake.md", paragraph: 0 },
    ]);
    await client.context(teaId).addAssociations([
      { subject: "青嶺茶園", label: "代表銘柄", object: "露霜", weight: 1.0, source_id: "tea.md", paragraph: 0 },
    ]);
    await client.context(sakeId).storePassages({ "sake.md": "青嶺酒造の代表銘柄は「青嶺」である。" });
    await client.context(teaId).storePassages({ "tea.md": "青嶺茶園の代表銘柄は「露霜」である。" });
    return [sake, tea, sakeId, teaId];
  }

  /** The id of the one `group` called `name` — the directory walk a caller
   * holding only a name makes (names are not unique, #995). */
  async function groupIdNamed(name: string): Promise<string> {
    const ids: string[] = [];
    for await (const row of client.groups.iter()) {
      if (row.name === name) {
        ids.push(row.id);
      }
    }
    expect(ids).toHaveLength(1);
    return ids[0]!;
  }

  it("creates, nests, updates by deltas, deletes the bundling only", async () => {
    const base = fresh();
    const [, , sakeId, teaId] = await seededPair(base);
    const group = `${base}-g`;
    const child = `${base}-child`;

    const created = await client.groups.create(group, {
      description: "蔵元一式",
      context_ids: [sakeId],
    });
    const groupId = created.id;
    expect(created.name).toBe(group);
    expect(created.context_ids).toEqual([sakeId]);
    expect(await client.groups.exists(groupId)).toBe(true);
    expect(await groupIdNamed(group)).toBe(groupId);
    // A name is a label: creating it again makes a second group.
    const twin = await client.groups.create(group);
    expect(twin.id).not.toBe(groupId);
    expect(await client.groups.delete(twin.id)).toBe(true);
    // A caller's own id: the same record again answers the standing row,
    // a different one is a conflict.
    const ownId = randomUUID();
    expect((await client.groups.create(`${group}-pinned`, { group_id: ownId })).id).toBe(ownId);
    expect((await client.groups.create(`${group}-pinned`, { group_id: ownId })).id).toBe(ownId);
    await expect(
      client.groups.create(`${group}-other`, { group_id: ownId }),
    ).rejects.toBeInstanceOf(ConflictError);
    expect(await client.groups.delete(ownId)).toBe(true);
    // A name where the id belongs is a 400, never a lookup.
    await expect(client.groups.get(group)).rejects.toMatchObject({ code: "invalid_argument" });

    let entry = await client.groups.get(groupId);
    expect(entry.id).toBe(groupId);
    expect(entry.name).toBe(group);
    expect(entry.description).toBe("蔵元一式");
    expect(entry.context_ids).toEqual([sakeId]);
    expect(entry.group_ids).toEqual([]);

    // Deltas: removals are idempotent no-ops, additions demand existence.
    entry = await client.groups.update(groupId, {
      add_context_ids: [teaId],
      remove_context_ids: [GHOST_ID],
    });
    expect(entry.context_ids).toEqual([sakeId, teaId].sort());
    await expect(
      client.groups.update(groupId, { add_context_ids: [GHOST_ID] }),
    ).rejects.toMatchObject({ code: "no_context" });

    // Nesting: a child group rides the row's `group_ids` list (by id, #996);
    // a name there is a 400, an unknown id a no_group.
    const childId = (await client.groups.create(child, { context_ids: [teaId] })).id;
    entry = await client.groups.update(groupId, { add_group_ids: [childId] });
    expect(entry.group_ids).toEqual([childId]);
    await expect(
      client.groups.update(groupId, { add_group_ids: [child] }),
    ).rejects.toMatchObject({ code: "invalid_argument" });
    await expect(
      client.groups.update(groupId, { add_group_ids: [GHOST_ID] }),
    ).rejects.toMatchObject({ code: "no_group" });

    const ids: string[] = [];
    for await (const row of client.groups.iter({ limit: 2 })) {
      ids.push(row.id);
    }
    expect(ids).toContain(groupId);
    expect(ids).toContain(childId);

    // Rename: a display-name change — the id and the membership stay.
    const renamedGroup = `${base}-g-renamed`;
    expect(await client.groups.rename(groupId, renamedGroup)).toBe(true);
    entry = await client.groups.get(groupId);
    expect(entry.name).toBe(renamedGroup);
    expect(entry.context_ids).toEqual([sakeId, teaId].sort());
    expect(entry.group_ids).toEqual([childId]);

    // Deleting the bundling leaves members (and the child group) alone.
    expect(await client.groups.delete(groupId)).toBe(true);
    await expect(client.groups.get(groupId)).rejects.toMatchObject({ code: "no_group" });
    expect(await client.groups.exists(childId)).toBe(true);
    expect(await client.contexts.exists(sakeId)).toBe(true);

    await expect(reader.groups.create(`${base}-denied`)).rejects.toBeInstanceOf(
      PermissionDeniedError,
    );

    await client.groups.delete(childId);
    await client.contexts.delete(sakeId);
    await client.contexts.delete(teaId);
  });

  it("tags every cross-context match and resolves groups", async () => {
    const base = fresh();
    const [sake, tea, sakeId, teaId] = await seededPair(base);
    const group = `${base}-g`;
    const groupId = (await client.groups.create(group, { context_ids: [sakeId, teaId] })).id;

    // recall: named contexts, every match tagged with its origin.
    const page = await client.recall("代表銘柄", { context_ids: [sakeId, teaId] });
    expect(page.total).toBe(2);
    expect(new Set(page.matches.map((m) => m.context_id))).toEqual(new Set([sakeId, teaId]));
    expect(new Set(page.matches.map((m) => m.context_name))).toEqual(new Set([sake, tea]));
    expect(new Set(page.matches.map((m) => m.object))).toEqual(new Set(["青嶺", "露霜"]));

    // query: a group resolves to every context it reaches; overlaps with
    // directly named contexts dedupe silently.
    const queried = await client.query({ label: "代表銘柄", group_ids: [groupId], context_ids: [sakeId] });
    expect(queried.total).toBe(2);
    expect(new Set(queried.matches.map((m) => m.context_id))).toEqual(new Set([sakeId, teaId]));

    // searchPassages: rank-interleaved, hits tagged; score is per-context.
    const searched = await client.searchPassages("代表銘柄は青嶺", {
      context_ids: [sakeId, teaId],
      limit: 4,
    });
    expect(new Set(searched.hits.map((h) => h.context_id))).toEqual(new Set([sakeId, teaId]));
    expect(searched.hits.every((h) => h.text.length > 0)).toBe(true);
    // The plan lists both targets in effective order (#151).
    expect(searched.plan.contexts.map((entry) => entry.context_id)).toEqual([sakeId, teaId]);

    // An empty target list is refused, a group name where its id belongs
    // is a 400 (#996), an unknown group id answers no_group.
    await expect(client.recall("青嶺", { context_ids: [] })).rejects.toMatchObject({
      code: "invalid_argument",
    });
    await expect(client.recall("青嶺", { group_ids: [group] })).rejects.toMatchObject({
      code: "invalid_argument",
    });
    await expect(client.recall("青嶺", { group_ids: [GHOST_ID] })).rejects.toMatchObject({
      code: "no_group",
    });

    await client.groups.delete(groupId);
    await client.contexts.delete(sakeId);
    await client.contexts.delete(teaId);
  });

  it("round-trips a group through export → import", async () => {
    const base = fresh();
    const [, , sakeId, teaId] = await seededPair(base);
    const group = `${base}-g`;
    const groupId = (
      await client.groups.create(group, { description: "蔵元一式", context_ids: [sakeId, teaId] })
    ).id;

    const line = await client.groups.export(groupId);
    const record = JSON.parse(line) as {
      type: string;
      version: string;
      id: string;
      name: string;
      context_ids: string[];
    };
    expect(record.type).toBe("group");
    expect(record.version).toBe("2026-11-13");
    expect(record.id).toBe(groupId);
    expect(record.name).toBe(group);
    expect(record.context_ids).toEqual([sakeId, teaId].sort());

    // The record is the group's complete truth: import restores it whole,
    // under the id it carries (#996).
    await client.groups.delete(groupId);
    expect(await client.groups.exists(groupId)).toBe(false);
    const result = await client.importBatches(line);
    expect(result.groups).toEqual([
      { id: groupId, name: group, outcome: "created", contexts: 2, groups: 0 },
    ]);
    expect(await groupIdNamed(group)).toBe(groupId);
    expect((await client.groups.get(groupId)).context_ids).toEqual([sakeId, teaId].sort());

    await client.groups.delete(groupId);
    await client.contexts.delete(sakeId);
    await client.contexts.delete(teaId);
  });
});

describe("retract association", () => {
  it("withdraws one edge outright and answers found-nothing honestly", async () => {
    const name = fresh();
    const contextId = await seed(name);
    const ctx = client.context(contextId);

    const outcome = await ctx.retractAssociation("青嶺酒造", "代表銘柄", "青嶺");
    expect(outcome.retracted).toBe(true);
    expect(outcome.attributions_removed).toBe(1);

    const again = await ctx.retractAssociation("青嶺酒造", "代表銘柄", "青嶺");
    expect(again.retracted).toBe(false);
    expect(again.attributions_removed).toBe(0);

    const toji = await ctx.query({ subject: "青嶺酒造", label: "杜氏" });
    expect(toji.matches[0]!.object).toBe("高瀬");
    const dead = await ctx.query({ subject: "青嶺酒造", label: "代表銘柄" });
    expect(dead.matches[0]!.weight).toBe(0.0);
    expect(dead.matches[0]!.count).toBe(0);
    await client.contexts.delete(contextId);
  });
});

describe("timeout values", () => {
  it.each([16.1, 2.01, 0.57, Infinity, 1e12, 2147483.648])(
    "reads, writes and streams with a timeout of %s seconds",
    async (timeout) => {
      const timed = new Taguru({
        base_url: server.baseUrl,
        api_key: ADMIN_TOKEN,
        timeout,
        retries: 0,
      });
      await timed.waitUntilReady({ timeout: 16.1, interval: 0.0105 });
      const row = await timed.contexts.create(fresh(), { description: "timeout values" });
      const ctx = timed.context(row.id);
      await ctx.addAssociations([
        { subject: "青嶺酒造", label: "杜氏", object: "高瀬", weight: 1.0, source_id: "t.md" },
      ]);
      const chunks: Uint8Array[] = [];
      for await (const chunk of ctx.exportStream()) {
        chunks.push(chunk);
      }
      expect(Buffer.concat(chunks).toString("utf-8")).toBe(await ctx.export());
      await timed.contexts.delete(row.id);
    },
  );
});
