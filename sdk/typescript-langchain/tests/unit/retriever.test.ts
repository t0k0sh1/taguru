/** TaguruRetriever against the routed fake server — mirrors the Python suite. */

import { TaguruError } from "taguru";
import { describe, expect, it } from "vitest";

import { TaguruRetriever } from "../../src/retrievers.js";
import { FakeServer, GROUP_ROWS } from "./stub.js";

const make = (server: FakeServer, fields: Record<string, unknown> = {}) =>
  new TaguruRetriever({ context_id: "sake", client: server.client(), ...fields });

describe("TaguruRetriever", () => {
  it("merges both lanes and dedups on (source, paragraph)", async () => {
    const server = new FakeServer();
    const documents = await make(server).invoke("青嶺酒造");

    const merged = documents.filter((d) => d.metadata["lane"] === "graph+text");
    expect(merged).toHaveLength(1);
    const top = merged[0]!;
    expect(top.pageContent).toBe("杜氏は高瀬である。");
    expect(top.metadata["source"]).toBe("docs/aomine.md");
    expect(top.metadata["paragraph"]).toBe(1);
    expect(top.metadata["section"]).toBe("人物");
    expect(top.metadata["locator"]).toEqual({ kind: "page", value: "3" });
    expect((top.metadata["associations"] as Array<{ label: string }>)[0]!.label).toBe("杜氏");
    // ADR 0067: readers' notes ride beside the verbatim text, never in it.
    expect(top.metadata["annotations"]).toEqual([
      {
        id: "note-toji",
        body: "高瀬は二代目",
        paragraph: 1,
        author: "reader",
        stale: true,
        created_at: 1,
      },
    ]);
    expect(top.metadata["annotations_omitted"]).toBe(2);
    expect(documents[0]).toBe(top); // dual-lane evidence outranks single-lane

    const facts = documents.filter((d) => d.metadata["paragraph"] === null);
    expect(facts).toHaveLength(1);
    expect(facts[0]!.pageContent).toBe("青嶺酒造 創業年 1907年");
    expect(facts[0]!.metadata["source"]).toBe("口伝");

    const textOnly = documents.filter((d) => d.metadata["lane"] === "text");
    expect(textOnly.map((d) => d.metadata["source"])).toEqual(["docs/other.md"]);
    // ADR 0060 §2.8: a text-lane hit carries its own section and locator.
    expect(textOnly[0]!.metadata["section"]).toBe("比較表");
    expect(textOnly[0]!.metadata["locator"]).toEqual({ kind: "table", value: "2" });
    expect(facts[0]!.metadata["section"]).toBeNull();
    expect(facts[0]!.metadata["locator"]).toBeNull();
    expect(facts[0]!.metadata["annotations"]).toEqual([]);
    expect(facts[0]!.metadata["annotations_omitted"]).toBe(0);
    // The wire leaves `paragraph`/`author` and `annotations_omitted` out when
    // empty; the metadata always carries them.
    expect(textOnly[0]!.metadata["annotations"]).toEqual([
      {
        id: "note-other",
        body: "表は2019年版",
        paragraph: null,
        author: null,
        stale: false,
        created_at: 2,
      },
    ]);
    expect(textOnly[0]!.metadata["annotations_omitted"]).toBe(0);
  });

  it("honors lane toggles", async () => {
    const graphOnly = new FakeServer();
    const graphDocs = await make(graphOnly, { include_text: false }).invoke("青嶺酒造");
    expect(graphDocs.every((d) => String(d.metadata["lane"]).includes("graph"))).toBe(true);
    expect(graphOnly.calls.some(([path]) => path.endsWith("/sources/search"))).toBe(false);

    const textOnly = new FakeServer();
    const textDocs = await make(textOnly, { include_graph: false }).invoke("青嶺酒造");
    expect(textDocs.every((d) => d.metadata["lane"] === "text")).toBe(true);
    expect(textOnly.calls.some(([path]) => path.endsWith("/resolve"))).toBe(false);
  });

  it("serves the text lane when the cue does not resolve", async () => {
    const server = new FakeServer();
    const documents = await make(server).invoke("無関係な話題");
    expect(documents.length).toBeGreaterThan(0);
    expect(documents.every((d) => d.metadata["lane"] === "text")).toBe(true);
  });

  it("keeps the text lane when the single-context graph lane errors", async () => {
    const server = new FakeServer();
    server.failGraphLane.add("sake");
    const documents = await make(server).invoke("青嶺酒造");
    // One lane failing must not blank out what the other lane found —
    // the same isolation the cross-context branch already had.
    expect(documents.length).toBeGreaterThan(0);
    expect(documents.every((d) => d.metadata["lane"] === "text")).toBe(true);
  });

  it("keeps the graph lane when the single-context text search errors", async () => {
    const server = new FakeServer();
    server.failTextSearch = true;
    const documents = await make(server).invoke("青嶺酒造");
    expect(documents.length).toBeGreaterThan(0);
    expect(documents.every((d) => String(d.metadata["lane"]).includes("graph"))).toBe(true);
  });

  it.each([
    [
      "graph-only",
      { include_text: false },
      (server: FakeServer): void => void server.failGraphLane.add("sake"),
    ],
    [
      "text-only",
      { include_graph: false },
      (server: FakeServer): void => void (server.failTextSearch = true),
    ],
  ] as const)(
    "raises when the only enabled lane fails (%s)",
    async (_kind, fields, breakLane) => {
      // A disabled lane is not a healthy one: with a single lane enabled,
      // its failure alone must surface as "retrieval is broken", never as
      // an empty "nothing found".
      const server = new FakeServer();
      breakLane(server);
      await expect(make(server, { ...fields }).invoke("青嶺酒造")).rejects.toThrow();
    },
  );

  it("raises when both single-context lanes fail", async () => {
    // Neither lane produced anything — an empty result would read as
    // "nothing found" instead of "retrieval is broken."
    const server = new FakeServer();
    server.failContexts.add("sake");
    await expect(make(server).invoke("青嶺酒造")).rejects.toThrow();
  });

  it("truncates to k and can switch graph-only facts off", async () => {
    const server = new FakeServer();
    expect(await make(server, { k: 1 }).invoke("青嶺酒造")).toHaveLength(1);

    const noFacts = await make(new FakeServer(), { include_graph_only_facts: false }).invoke(
      "青嶺酒造",
    );
    expect(noFacts.every((d) => d.metadata["paragraph"] !== null)).toBe(true);
  });
});

describe("TaguruRetriever cross-context", () => {
  it("requires a target", () => {
    const server = new FakeServer();
    expect(() => new TaguruRetriever({ client: server.client() })).toThrow(/name a target/);
  });

  it("tags documents and rides one cross-context text call", async () => {
    const server = new FakeServer();
    const retriever = new TaguruRetriever({
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");

    // Every Document names the context it came from.
    const contexts = new Set(documents.map((d) => d.metadata["context"]));
    expect(contexts).toEqual(new Set(["id-sake", "id-tea"]));

    // The graph lane ran per context; the text lane rode the server's own
    // cross-context search — one top-level call naming both targets.
    const resolves = server.calls.filter(([path]) => path.endsWith("/resolve")).map(([p]) => p);
    // Cross targets are display names; the graph lane resolves each to
    // its id and addresses the per-context routes with it (#964).
    expect(resolves).toEqual(["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]);
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([{ context_ids: ["id-sake", "id-tea"], query: "青嶺酒造", limit: 5 }]);
  });

  it("resolves groups to members, nested children included", async () => {
    const server = new FakeServer();
    // gid-childg is named twice — as a root and as gid-parent's child.
    const retriever = new TaguruRetriever({
      group_ids: ["gid-parent", "gid-childg"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");

    // parent reaches sake directly and tea through its child group —
    // walked one get per group reached (#1024), each group once, never the
    // whole directory listing.
    const fetched = server.calls.filter(([path]) => path.startsWith("/groups")).map(([p]) => p);
    expect(fetched.sort()).toEqual(["/groups/gid-childg", "/groups/gid-parent"]);
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    // The text lane names the groups and lets the server expand them.
    expect(crossSearches).toEqual([
      { group_ids: ["gid-parent", "gid-childg"], query: "青嶺酒造", limit: 5 },
    ]);
    expect(new Set(documents.map((d) => d.metadata["context"]))).toEqual(new Set(["id-sake", "id-tea"]));
  });

  it("resolves a group id to its one group, and a display name to none", async () => {
    // Names are not unique (#995): a second "childg" leaves the id
    // unambiguous — gid-childg reaches tea only, never the twin's member.
    GROUP_ROWS["gid-twin"] = {
      id: "gid-twin",
      name: "childg",
      description: "",
      context_ids: ["id-other"],
      group_ids: [],
    };
    try {
      const server = new FakeServer();
      const crossSearches = () =>
        server.calls.filter(([path]) => path === "/sources/search").map(([, body]) => body);
      const byId = new TaguruRetriever({
        context_ids: ["id-sake"],
        group_ids: ["gid-childg"],
        client: server.client(),
      });
      await byId.invoke("青嶺酒造");
      expect(crossSearches()).toEqual([
        { context_ids: ["id-sake"], group_ids: ["gid-childg"], query: "青嶺酒造", limit: 5 },
      ]);
      // A display name in group_ids is not an id (#997): it resolves
      // nothing, and the direct target stands alone.
      server.calls.length = 0;
      const byName = new TaguruRetriever({
        context_ids: ["id-sake"],
        group_ids: ["childg"],
        client: server.client(),
      });
      await byName.invoke("青嶺酒造");
      expect(crossSearches()).toEqual([{ context_ids: ["id-sake"], query: "青嶺酒造", limit: 5 }]);
    } finally {
      delete GROUP_ROWS["gid-twin"];
    }
  });

  it("still resolves the groups it can when one group fails to fetch", async () => {
    const server = new FakeServer();
    const retriever = new TaguruRetriever({
      group_ids: ["gid-parent", "gid-no-such-group"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");

    // parent's members (sake, tea) still come back even though the
    // sibling group 404s.
    expect(new Set(documents.map((d) => d.metadata["context"]))).toEqual(new Set(["id-sake", "id-tea"]));
  });

  it("refuses a groups-only retrieval whose group fails to read", async () => {
    // Nothing but groups to search: an unreadable group — the root or one
    // partway down — is the caller's error, never an empty result that
    // looks complete.
    for (const failing of ["gid-parent", "gid-childg"]) {
      const server = new FakeServer();
      server.failGroups.add(failing);
      const retriever = new TaguruRetriever({ group_ids: ["gid-parent"], client: server.client() });
      await expect(retriever.invoke("青嶺酒造")).rejects.toBeInstanceOf(TaguruError);
      expect(server.calls.filter(([path]) => path === "/sources/search")).toEqual([]);
    }
  });

  it("keeps the members reached before a walk failure beside the direct targets", async () => {
    // gid-parent reads; its child gid-childg fails.
    const server = new FakeServer();
    server.failGroups.add("gid-childg");
    const retriever = new TaguruRetriever({
      context_ids: ["id-tea"],
      group_ids: ["gid-parent"],
      client: server.client(),
    });
    await retriever.invoke("青嶺酒造");
    // The graph lane runs on every member the walk reached.
    const resolves = server.calls.filter(([path]) => path.endsWith("/resolve")).map(([p]) => p);
    expect(resolves).toEqual(["/contexts/id-tea/resolve", "/contexts/id-sake/resolve"]);
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([
      { context_ids: ["id-tea"], group_ids: ["gid-parent"], query: "青嶺酒造", limit: 5 },
    ]);
  });

  it("keeps a failed group's siblings' members in the same storey", async () => {
    // gid-brewery fails and is named first; its sibling gid-parent still
    // reads, and its member (sake) stands beside the direct target.
    const server = new FakeServer();
    server.failGroups.add("gid-brewery");
    const retriever = new TaguruRetriever({
      context_ids: ["id-tea"],
      group_ids: ["gid-brewery", "gid-parent"],
      client: server.client(),
    });
    await retriever.invoke("青嶺酒造");
    const resolves = server.calls.filter(([path]) => path.endsWith("/resolve")).map(([p]) => p);
    expect(resolves).toEqual(["/contexts/id-tea/resolve", "/contexts/id-sake/resolve"]);
    // The unreadable group is left out of the text lane too: naming it
    // could only 404 the whole search.
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([
      { context_ids: ["id-tea"], group_ids: ["gid-parent"], query: "青嶺酒造", limit: 5 },
    ]);
  });

  // context_id combined with the cross fields: it leads the target list —
  // pinned identically in the Python suite so the twins cannot drift again.
  it("searches context_id first when combined with context_ids", async () => {
    const server = new FakeServer();
    const retriever = new TaguruRetriever({
      context_id: "id-tea",
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
    });
    await retriever.invoke("青嶺酒造");
    const resolves = server.calls.filter(([path]) => path.endsWith("/resolve")).map(([p]) => p);
    expect(resolves).toEqual(["/contexts/id-tea/resolve", "/contexts/id-sake/resolve"]);
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([{ context_ids: ["id-tea", "id-sake"], query: "青嶺酒造", limit: 5 }]);
  });

  it("searches context_id beside a group's members", async () => {
    const server = new FakeServer();
    const retriever = new TaguruRetriever({
      context_id: "id-sake",
      group_ids: ["gid-childg"],
      client: server.client(),
    });
    await retriever.invoke("青嶺酒造");
    const resolves = server.calls.filter(([path]) => path.endsWith("/resolve")).map(([p]) => p);
    expect(resolves).toEqual(["/contexts/id-sake/resolve", "/contexts/id-tea/resolve"]);
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([
      { context_ids: ["id-sake"], group_ids: ["gid-childg"], query: "青嶺酒造", limit: 5 },
    ]);
  });

  it("falls back to context_id when the group fails to read", async () => {
    const server = new FakeServer();
    server.failGroups.add("gid-brewery");
    const retriever = new TaguruRetriever({
      context_id: "id-sake",
      group_ids: ["gid-brewery"],
      client: server.client(),
    });
    await retriever.invoke("青嶺酒造");
    const crossSearches = server.calls
      .filter(([path]) => path === "/sources/search")
      .map(([, body]) => body);
    expect(crossSearches).toEqual([{ context_ids: ["id-sake"], query: "青嶺酒造", limit: 5 }]);
  });

  it("keeps a healthy target's graph docs when another target's graph lane errors", async () => {
    const server = new FakeServer();
    server.failContexts.add("id-tea");
    const retriever = new TaguruRetriever({
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");

    // sake's graph lane never touched the failing context, so its docs
    // still show up.
    const graphDocs = documents.filter((d) => String(d.metadata["lane"]).includes("graph"));
    expect(graphDocs.length).toBeGreaterThan(0);
    expect(graphDocs.every((d) => d.metadata["context"] === "id-sake")).toBe(true);

    // tea's cross-context text hit isn't a per-context call, so it
    // still shows up despite tea's graph lane failing.
    expect(documents.some((d) => d.metadata["context"] === "id-tea")).toBe(true);
  });

  it("keeps both targets' graph docs when the text lane errors", async () => {
    const server = new FakeServer();
    server.failTextSearch = true;
    const retriever = new TaguruRetriever({
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");

    // The one cross-context /sources/search call 500s, but it is not a
    // per-target call — both targets' already-fetched graph lanes must
    // survive it rather than being wiped out along with the text hits.
    expect(documents.length).toBeGreaterThan(0);
    expect(documents.every((d) => String(d.metadata["lane"]).includes("graph"))).toBe(true);
    expect(new Set(documents.map((d) => d.metadata["context"]))).toEqual(new Set(["id-sake", "id-tea"]));
  });

  it("searches a group past the 1000-id context_ids cap through group_ids", async () => {
    // One group at the 1000-member cap plus one direct id: expanded into
    // context_ids that is 1001 ids — a 400 over_limit that used to blank
    // the text lane silently. group_ids has no member cap.
    const members = Array.from({ length: 1000 }, (_, i) => `id-member${i}`);
    GROUP_ROWS["gid-big"] = {
      id: "gid-big",
      name: "big",
      description: "",
      context_ids: members,
      group_ids: [],
    };
    try {
      const server = new FakeServer();
      const retriever = new TaguruRetriever({
        context_ids: ["id-sake"],
        group_ids: ["gid-big"],
        include_graph: false,
        client: server.client(),
      });
      const documents = await retriever.invoke("青嶺酒造");
      const crossSearches = server.calls
        .filter(([path]) => path === "/sources/search")
        .map(([, body]) => body);
      expect(crossSearches).toEqual([
        { context_ids: ["id-sake"], group_ids: ["gid-big"], query: "青嶺酒造", limit: 5 },
      ]);
      expect(documents.length).toBeGreaterThan(0);
      expect(documents.every((d) => d.metadata["lane"] === "text")).toBe(true);
    } finally {
      delete GROUP_ROWS["gid-big"];
    }
  });

  it.each([
    ["both lanes", {}],
    ["graph-only", { include_text: false }],
    ["text-only", { include_graph: false }],
  ] as const)("raises when every enabled cross-context lane fails (%s)", async (_kind, fields) => {
    // The single-target rule across targets: a broken retrieval must
    // surface, never an empty "nothing found".
    const server = new FakeServer();
    server.failContexts.add("id-sake");
    server.failContexts.add("id-tea");
    server.failTextSearch = true;
    const retriever = new TaguruRetriever({
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
      ...fields,
    });
    await expect(retriever.invoke("青嶺酒造")).rejects.toBeInstanceOf(TaguruError);
  });

  it("keeps the text lane when every target's graph lane fails", async () => {
    const server = new FakeServer();
    server.failContexts.add("id-sake");
    server.failContexts.add("id-tea");
    const retriever = new TaguruRetriever({
      context_ids: ["id-sake", "id-tea"],
      client: server.client(),
    });
    const documents = await retriever.invoke("青嶺酒造");
    expect(documents.length).toBeGreaterThan(0);
    expect(documents.every((d) => d.metadata["lane"] === "text")).toBe(true);
  });

  it("raises a text-lane failure when only an empty group was named", async () => {
    // No member means no graph request ran: the graph lane did nothing,
    // so it cannot count as healthy and mask the one search that failed.
    GROUP_ROWS["gid-empty"] = {
      id: "gid-empty",
      name: "empty",
      description: "",
      context_ids: [],
      group_ids: [],
    };
    try {
      const server = new FakeServer();
      server.failTextSearch = true;
      const retriever = new TaguruRetriever({
        group_ids: ["gid-empty"],
        client: server.client(),
      });
      await expect(retriever.invoke("青嶺酒造")).rejects.toBeInstanceOf(TaguruError);
    } finally {
      delete GROUP_ROWS["gid-empty"];
    }
  });
});

describe("interleave (issue #737)", () => {
  it("breaks rank ties by target order", async () => {
    const { interleave } = await import("../../src/retrievers.js");
    const { Document } = await import("@langchain/core/documents");
    const doc = (content: string) => new Document({ pageContent: content });
    const merged = interleave([
      [doc("a0"), doc("a1")],
      [doc("b0"), doc("b1")],
      [doc("c0")],
    ]);
    expect(merged.map((entry) => entry.pageContent)).toEqual(["a0", "b0", "c0", "a1", "b1"]);
  });
});
