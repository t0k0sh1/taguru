// Reader annotations (#1208): request shapes and retry classes.

import { describe, expect, it, vi } from "vitest";

import { TransportError } from "../../src/errors.js";
import { okBody, stubClient, type StubRequest } from "./stub.js";

vi.mock("../../src/retry.js", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../src/retry.js")>();
  return { ...original, backoffDelay: () => 0 };
});

const NOTE = {
  id: "a1",
  source_id: "doc",
  paragraph: null,
  body: "note",
  created_at: 1,
  author: null,
  stale: false,
};

function recorder(result: unknown) {
  const requests: StubRequest[] = [];
  const client = stubClient((request) => {
    requests.push(request);
    return okBody(result);
  });
  return { client, requests };
}

function midFlight(): Error {
  return new TypeError("fetch failed", {
    cause: Object.assign(new Error("socket hang up"), { code: "UND_ERR_SOCKET" }),
  });
}

function failingOnce(success: unknown) {
  let calls = 0;
  const client = stubClient(() => {
    calls += 1;
    return calls === 1 ? midFlight() : okBody(success);
  });
  return { client, calls: () => calls };
}

describe("annotations", () => {
  it("sends no paragraph for a whole-source note", async () => {
    const { client, requests } = recorder(NOTE);
    const note = await client.context("sake").annotatePassage("doc", "note");
    expect([requests[0]!.method, requests[0]!.path]).toEqual(["POST", "/contexts/sake/annotations"]);
    expect(JSON.parse(requests[0]!.body!)).toEqual({ source_id: "doc", body: "note" });
    expect(note.paragraph).toBeNull();
  });

  it("sends the paragraph for a paragraph note", async () => {
    const { client, requests } = recorder({ ...NOTE, paragraph: 0 });
    await client.context("sake").annotatePassage("doc", "note", { paragraph: 0 });
    expect(JSON.parse(requests[0]!.body!)).toEqual({ source_id: "doc", paragraph: 0, body: "note" });
  });

  it("names the source in the list query", async () => {
    const { client, requests } = recorder({ annotations: [NOTE] });
    const listed = await client.context("sake").listAnnotations("doc");
    expect([requests[0]!.method, requests[0]!.path]).toEqual(["GET", "/contexts/sake/annotations"]);
    expect(new URL(requests[0]!.url).searchParams.get("source_id")).toBe("doc");
    expect(listed.annotations.map((note) => note.id)).toEqual(["a1"]);
  });

  it("names the annotation to delete", async () => {
    const { client, requests } = recorder({ deleted: true, source_id: "doc" });
    const outcome = await client.context("sake").deleteAnnotation("a1");
    expect([requests[0]!.method, requests[0]!.path]).toEqual([
      "POST",
      "/contexts/sake/annotations/delete",
    ]);
    expect(JSON.parse(requests[0]!.body!)).toEqual({ annotation_id: "a1" });
    expect(outcome).toEqual({ deleted: true, source_id: "doc" });
  });

  it("never retries a write or a delete after an ambiguous failure", async () => {
    const write = failingOnce(NOTE);
    await expect(write.client.context("sake").annotatePassage("doc", "note")).rejects.toBeInstanceOf(
      TransportError,
    );
    expect(write.calls()).toBe(1);

    const deletion = failingOnce({ deleted: true, source_id: "doc" });
    await expect(deletion.client.context("sake").deleteAnnotation("a1")).rejects.toBeInstanceOf(
      TransportError,
    );
    expect(deletion.calls()).toBe(1);
  });

  it("retries a list after an ambiguous failure", async () => {
    const list = failingOnce({ annotations: [] });
    expect((await list.client.context("sake").listAnnotations("doc")).annotations).toEqual([]);
    expect(list.calls()).toBe(2);
  });
});
