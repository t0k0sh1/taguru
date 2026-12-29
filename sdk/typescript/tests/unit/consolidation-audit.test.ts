import { describe, expect, it } from "vitest";

import { type StubRequest, okBody, stubClient } from "./stub.js";

const AUDIT = {
  detector: "consolidation/1",
  staleness: { total: 0, undatable: 0, candidates: [] },
};

describe("auditConsolidation", () => {
  it("forwards the walk cursor", async () => {
    const requests: StubRequest[] = [];
    const client = stubClient((request) => {
      requests.push(request);
      return okBody(AUDIT);
    });
    const context = client.context("aomine");

    expect(await context.auditConsolidation(["staleness"])).toEqual(AUDIT);
    await context.auditConsolidation(["staleness"], { limit: 1000, after: { staleness: "" } });
    await context.auditConsolidation(["staleness"], { after: { staleness: "00f1a2b3c4d5e6f7" } });

    expect(requests.map((request) => request.path)).toEqual(
      Array(3).fill("/contexts/aomine/consolidation/audit"),
    );
    expect(requests.map((request) => JSON.parse(request.body ?? "null"))).toEqual([
      { checks: ["staleness"] },
      { checks: ["staleness"], limit: 1000, after: { staleness: "" } },
      { checks: ["staleness"], after: { staleness: "00f1a2b3c4d5e6f7" } },
    ]);
  });
});
