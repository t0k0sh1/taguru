/** A routed fake Taguru server via an injected fetch — mirrors the Python conftest. */

import { Taguru } from "taguru";

export const AOMINE_ASSOCIATION = {
  subject: "青嶺酒造",
  label: "杜氏",
  object: "高瀬",
  weight: 1.0,
  count: 1,
  attributions: [
    { source_id: "docs/aomine.md", weight: 1.0, count: 1, paragraph: 1, section: null },
  ],
};

export const FACT_ONLY_ASSOCIATION = {
  subject: "青嶺酒造",
  label: "創業年",
  object: "1907年",
  weight: 1.0,
  count: 1,
  attributions: [{ source_id: "口伝", weight: 1.0, count: 1, paragraph: null, section: null }],
};

export const GROUP_ROWS: Record<string, unknown> = {
  "gid-brewery": {
    id: "gid-brewery",
    name: "brewery",
    description: "蔵元一式",
    context_ids: ["id-sake", "id-tea"],
    group_ids: [],
  },
  "gid-parent": {
    id: "gid-parent",
    name: "parent",
    description: "",
    context_ids: ["id-sake"],
    group_ids: ["gid-childg"],
  },
  "gid-childg": { id: "gid-childg", name: "childg", description: "", context_ids: ["id-tea"], group_ids: [] },
};

const ok = (result: unknown): Response =>
  new Response(JSON.stringify({ result, status: "ok", time: 0.001 }), { status: 200 });

export class FakeServer {
  calls: Array<[string, unknown]> = [];
  imported: string[] = [];
  /** When set, /import's single-batch outcome is this object verbatim —
   * mirrors the Python conftest FakeServer's `import_result_override`
   * knob (used to exercise section/locator count propagation). */
  importResultOverride: Record<string, unknown> | null = null;
  /** Context names whose every request should fail with a 500, to
   * exercise cross-context partial-failure handling. */
  failContexts = new Set<string>();
  /** Context names whose GRAPH-lane requests (everything under
   * /contexts/<name>/ except sources/search) fail with a 500 — the
   * single-context twin of `failContexts`, sparing the text lane so lane
   * isolation is observable. */
  failGraphLane = new Set<string>();
  /** When set, every /sources/search call (cross-context or per-context —
   * the text lane) fails with a 500, to exercise text/graph lane
   * isolation. */
  failTextSearch = false;
  /**
   * Group ids whose GET /groups/{id} fails with a 500 — to exercise a group
   * walk that cannot read a group, at its root or partway down.
   */
  failGroups = new Set<string>();
  /** /embeddings/refresh's status: 501 (default, no provider configured),
   * 200 (success — served with embeddingsRefreshResult), or 502 (provider
   * error). Mirrors the Python conftest's FakeServer knob of the same
   * name. */
  embeddingsRefreshStatus: 200 | 501 | 502 = 501;
  /** The body /embeddings/refresh returns when embeddingsRefreshStatus is
   * 200. */
  embeddingsRefreshResult: { embedded: number; total: number } = { embedded: 0, total: 0 };
  /** The error `code` a non-200 /embeddings/refresh carries, or null (the
   * default) for none — "shard_unreachable" makes the 502 a router's dead
   * shard rather than a provider failure. */
  embeddingsRefreshCode: string | null = null;
  /** When true, /import fails with a 500 — exercises checkpoint survival
   * across an import failure (issue #212). Mirrors the Python conftest's
   * `fail_import` knob. */
  failImport = false;
  /** The context's schema document (ADR 0009 §11), or null (the default)
   * for a 404 "no schema" — the same best-effort case
   * TaguruIngester.fetchSchema treats identically to a schema-unaware
   * server, so every pre-existing test keeps exercising the schema-free
   * prompt/checkpoint path unchanged. Mirrors the Python conftest's
   * `schema_document` knob. */
  schemaDocument: Record<string, unknown> | null = null;
  /** When set, GET /contexts answers this status (e.g. 403, 404) — to
   * exercise the ingester's id lookup telling "no such context" apart
   * from a listing that failed for another reason. Mirrors the Python
   * conftest's `contexts_listing_status` knob. */
  contextsListingStatus: number | null = null;
  /** When set, GET /contexts answers 200 with this top-level `unreached`
   * array beside the rows — a `taguru router` that could not reach every
   * shard. Mirrors the Python conftest's `contexts_unreached` knob. */
  contextsUnreached: Array<{ shard: string; context_ids: string[]; error: string }> | null =
    null;

  fetch: typeof fetch = async (input, init) => {
    const url = new URL(String(input));
    const path = url.pathname;
    if (path === "/version") {
      // The client's one-time compatibility preflight (ADR 0005 §3.8,
      // §6) — routed ABOVE `this.calls.push` below and not itself
      // recorded, so it doesn't pollute the exact call-list assertions
      // the rest of this suite makes, and doesn't need every existing
      // test to route a path it never used to send.
      return new Response(
        JSON.stringify({ server: "0.6.0", http_contract: { current: 2, supported: [2] } }),
        { status: 200 },
      );
    }
    if (path === "/contexts" && (init?.method ?? "GET") === "GET") {
      // The ingester/retriever resolve their configured context NAMES
      // to the ids every /contexts/{id}/… route takes (#964) — routed
      // above `calls.push` like /version, so the resolution round trip
      // doesn't pollute the exact call-list assertions below.
      if (this.contextsListingStatus !== null) {
        return new Response(
          JSON.stringify({ status: "error", code: "simulated", error: "simulated listing failure", time: 0.001 }),
          { status: this.contextsListingStatus },
        );
      }
      const row = (name: string) => ({
        id: `id-${name}`,
        name,
        description: "",
        pinned: false,
        loaded: false,
        dice_floor: null,
        semantic_floor: null,
        stats: {
          associations: 0,
          concepts: 0,
          labels: 0,
          sources: 0,
          footprint_bytes: 0,
          dead_edges: 0,
          dead_attributions: 0,
          arena_slack: 0,
          unsourced_edges: 0,
          unsourced_weight: 0,
          top_concepts: [],
          label_sample: [],
        },
        usage: { reads: 0, empty_reads: 0, writes: 0, last_read_epoch: 0, last_write_epoch: 0 },
      });
      const rows = url.searchParams.get("after") === null ? [row("sake"), row("tea")] : [];
      if (this.contextsUnreached !== null) {
        return new Response(
          JSON.stringify({
            result: { total: 2, contexts: rows },
            status: "ok",
            time: 0.001,
            unreached: this.contextsUnreached,
          }),
          { status: 200 },
        );
      }
      return ok({ total: 2, contexts: rows });
    }
    let body: unknown = null;
    if (typeof init?.body === "string") {
      try {
        body = JSON.parse(init.body);
      } catch {
        body = init.body;
      }
    }
    this.calls.push([path, body]);
    const contextMatch = /^\/contexts\/([^/]+)\//.exec(path);
    if (contextMatch && this.failContexts.has(contextMatch[1]!)) {
      return new Response(
        JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
        { status: 500 },
      );
    }
    if (
      contextMatch &&
      this.failGraphLane.has(contextMatch[1]!) &&
      !path.endsWith("/sources/search")
    ) {
      return new Response(
        JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
        { status: 500 },
      );
    }
    if (path.startsWith("/groups/")) {
      const id = path.slice("/groups/".length);
      if (this.failGroups.has(id)) {
        return new Response(
          JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
          { status: 500 },
        );
      }
      const row = GROUP_ROWS[id];
      if (row === undefined) {
        return new Response(
          JSON.stringify({ status: "error", code: "no_group", error: "group not found", time: 0.001 }),
          { status: 404 },
        );
      }
      return ok(row);
    }
    if (path === "/sources/search") {
      if (this.failTextSearch) {
        return new Response(
          JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
          { status: 500 },
        );
      }
      // The cross-context search: one tagged hit per target, already
      // rank-interleaved the way the server merges, the plan listing
      // every target (#151). Targets resolve the way the server's
      // cross_targets does: direct ids first (capped at 1000 — 400
      // over_limit past it), then every `group_ids` entry expanded
      // through GROUP_ROWS, nested children included, with no member cap;
      // an unknown group refuses the whole request with a 404.
      const { context_ids: direct = [], group_ids: groupIds = [] } = body as {
        context_ids?: string[];
        group_ids?: string[];
      };
      if (direct.length > 1000) {
        return new Response(
          JSON.stringify({ status: "error", code: "over_limit", error: "too many context_ids", time: 0.001 }),
          { status: 400 },
        );
      }
      const contextIds = [...new Set(direct)];
      const pending = [...groupIds];
      const walked = new Set<string>();
      while (pending.length > 0) {
        const id = pending.shift()!;
        if (walked.has(id)) {
          continue;
        }
        walked.add(id);
        const group = GROUP_ROWS[id] as { context_ids: string[]; group_ids: string[] } | undefined;
        if (group === undefined) {
          return new Response(
            JSON.stringify({ status: "error", code: "no_group", error: "group not found", time: 0.001 }),
            { status: 404 },
          );
        }
        for (const member of group.context_ids) {
          if (!contextIds.includes(member)) {
            contextIds.push(member);
          }
        }
        pending.push(...group.group_ids);
      }
      const nameOf = (id: string): string => id.replace(/^id-/, "");
      return ok({
        plan: {
          contexts: contextIds.map((id) => ({
            context_id: id,
            context_name: nameOf(id),
            lanes: {
              bm25: { ran: true },
              vector: { ran: false, reason: "no embedding provider is configured" },
            },
          })),
        },
        hits: contextIds.map((id) => ({
          context_id: id,
          context_name: nameOf(id),
          source_id: `docs/${nameOf(id)}.md`,
          paragraph: 0,
          score: 2.0,
          text: `${nameOf(id)} の段落。`,
          lanes: { bm25: { rank: 0, score: 2.0 } },
        })),
      });
    }
    if (path.endsWith("/resolve")) {
      const cue = (body as { cue: string }).cue;
      return ok(
        cue.includes("青嶺")
          ? [{ name: "青嶺酒造", score: 1.0, tier: "lexical", kind: "exact" }]
          : [],
      );
    }
    if (path.endsWith("/activate")) {
      return ok({
        total: 2,
        matches: [
          { strength: 0.9, path: ["青嶺酒造"], association: AOMINE_ASSOCIATION },
          { strength: 0.5, path: ["青嶺酒造"], association: FACT_ONLY_ASSOCIATION },
        ],
      });
    }
    if (path.endsWith("/citations")) {
      const { source_id } = body as { source_id: string };
      return ok({
        text: "杜氏は高瀬である。",
        source_id,
        section: "人物",
        locator: { kind: "page", value: "3" },
        annotations: [
          {
            id: "note-toji",
            source_id,
            body: "高瀬は二代目",
            created_at: 1,
            paragraph: 1,
            author: "reader",
            stale: true,
          },
        ],
        annotations_omitted: 2,
      });
    }
    if (path.endsWith("/sources/search")) {
      if (this.failTextSearch) {
        return new Response(
          JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
          { status: 500 },
        );
      }
      return ok({
        plan: {
          contexts: [
            {
              context_id: "id-sake",
              context_name: "sake",
              lanes: {
                bm25: { ran: true },
                vector: { ran: false, reason: "no embedding provider is configured" },
              },
            },
          ],
        },
        hits: [
          {
            source_id: "docs/aomine.md",
            paragraph: 1,
            score: 3.0,
            text: "杜氏は高瀬である。",
            lanes: { bm25: { rank: 0, score: 3.0 } },
          },
          {
            source_id: "docs/other.md",
            paragraph: 0,
            score: 1.0,
            text: "別の文書の段落。",
            section: "比較表",
            locator: { kind: "table", value: "2" },
            annotations: [
              {
                id: "note-other",
                source_id: "docs/other.md",
                body: "表は2019年版",
                created_at: 2,
                stale: false,
              },
            ],
            lanes: { bm25: { rank: 1, score: 1.0 } },
          },
        ],
      });
    }
    if (path.endsWith("/labels")) {
      return ok({ total: 2, labels: ["代表銘柄", "杜氏"] });
    }
    if (path.endsWith("/schema") && (init?.method ?? "GET") === "GET") {
      if (this.schemaDocument === null) {
        return new Response(
          JSON.stringify({
            status: "error",
            code: "no_schema",
            error: "context has no schema document",
            time: 0.001,
          }),
          { status: 404 },
        );
      }
      return ok(this.schemaDocument);
    }
    if (path === "/import") {
      if (this.failImport) {
        return new Response(
          JSON.stringify({ status: "error", code: "internal", error: "simulated failure", time: 0.001 }),
          { status: 500 },
        );
      }
      this.imported.push(typeof init?.body === "string" ? init.body : "");
      return ok({
        batches: [
          this.importResultOverride ?? {
            context_id: "sake-id",
            source_id: "docs/aomine.md",
            created: false,
            retracted: 0,
            associations: 2,
            aliases: 1,
            passage_stored: true,
            passage_dropped: false,
            questions_stored: 1,
            questions_dropped: 0,
            sections_stored: 0,
            sections_dropped: 0,
            locators_stored: 0,
            locators_dropped: 0,
            association_paragraphs_dropped: 0,
          },
        ],
      });
    }
    if (path.endsWith("/embeddings/refresh")) {
      if (this.embeddingsRefreshStatus === 200) {
        return ok(this.embeddingsRefreshResult);
      }
      const error =
        this.embeddingsRefreshStatus === 502 ? "provider failure" : "no provider";
      return new Response(
        JSON.stringify({
          status: "error",
          ...(this.embeddingsRefreshCode !== null ? { code: this.embeddingsRefreshCode } : {}),
          error,
          time: 0.001,
        }),
        { status: this.embeddingsRefreshStatus },
      );
    }
    throw new Error(`unrouted path: ${path}`);
  };

  client(): Taguru {
    return new Taguru({ base_url: "http://test", api_key: "", fetch: this.fetch });
  }
}
