import http from "node:http";
import type { AddressInfo } from "node:net";

import { afterAll, beforeAll, beforeEach, describe, expect, it } from "vitest";

import { Taguru } from "../../src/client.js";
import { UnexpectedStatusError, ValidationError } from "../../src/errors.js";
import { errorFromResponse } from "../../src/transport.js";
import { okBody, stubClient } from "./stub.js";

const CONTEXT_ID = "2e7d2c03-a950-4ae2-a5ec-f5b5356885a5";
const REDIRECT_STATUSES = [301, 302, 303, 307, 308];
const ORIGINS = ["same", "other"] as const;
type Origin = (typeof ORIGINS)[number];

const followed: string[] = [];
let proxyPort = 0;
let targetPort = 0;
const servers: http.Server[] = [];

const locationFor = (origin: Origin, path: string): string =>
  origin === "same" ? `/followed${path}` : `http://127.0.0.1:${targetPort}/followed${path}`;

const baseUrl = (status: number, origin: Origin): string =>
  `http://127.0.0.1:${proxyPort}/${status}-${origin}`;

const refusal = (status: number, location: string): string =>
  `HTTP ${status}: a redirect to ${location}; redirects are not followed, ` +
  "point base_url at the address the server itself answers on";

const handle = (request: http.IncomingMessage, response: http.ServerResponse): void => {
  request.resume();
  const url = request.url ?? "/";
  if (url.startsWith("/followed")) {
    followed.push(`${request.method} ${url}`);
    response.setHeader("content-type", "application/json");
    response.end(JSON.stringify({ status: "ok", time: 0, result: { contexts: [] } }));
    return;
  }
  const [, selector, ...rest] = url.split("/");
  const [status, origin] = selector!.split("-");
  response.writeHead(Number(status), {
    location: locationFor(origin as Origin, `/${rest.join("/")}`),
    "content-type": "text/html",
  });
  response.end("<html>login</html>");
};

const listen = async (): Promise<number> => {
  const server = http.createServer(handle);
  servers.push(server);
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return (server.address() as AddressInfo).port;
};

beforeAll(async () => {
  proxyPort = await listen();
  targetPort = await listen();
});

afterAll(async () => {
  for (const server of servers) {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});

beforeEach(() => {
  followed.length = 0;
});

const refused = async (call: () => Promise<unknown>): Promise<UnexpectedStatusError> => {
  const error = await call().then(
    (value) => value,
    (thrown: unknown) => thrown,
  );
  expect(error).toBeInstanceOf(UnexpectedStatusError);
  return error as UnexpectedStatusError;
};

describe("a redirect is refused", () => {
  const cases = REDIRECT_STATUSES.flatMap((status) =>
    ORIGINS.map((origin) => [status, origin] as const),
  );

  it.each(cases)("%i to the %s origin, for a read and a write", async (status, origin) => {
    const client = new Taguru({
      base_url: baseUrl(status, origin),
      api_key: "secret",
      headers: { "x-extra": "1" },
    });

    const read = await refused(() => client.contexts.list());
    const write = await refused(() => client.context(CONTEXT_ID).storePassages({ a: "text" }));

    expect(read.status).toBe(status);
    expect(read.message).toBe(refusal(status, locationFor(origin, "/contexts")));
    expect(read.body).toBe("<html>login</html>");
    expect(write.message).toBe(
      refusal(status, locationFor(origin, `/contexts/${CONTEXT_ID}/sources`)),
    );
    expect(followed).toEqual([]);
  });

  it("for the calls that return raw text", async () => {
    const client = new Taguru({ base_url: baseUrl(302, "same") });
    const context = client.context(CONTEXT_ID);
    const drain = async (): Promise<void> => {
      for await (const chunk of context.exportStream()) {
        void chunk;
      }
    };

    for (const call of [
      () => client.health(),
      () => client.live(),
      () => client.metrics(),
      () => client.protocol(),
      () => context.export(),
      drain,
    ]) {
      expect((await refused(call)).status).toBe(302);
    }
    expect(followed).toEqual([]);
  });

  it("for an export stream sent to another origin with the method kept", async () => {
    const client = new Taguru({ base_url: baseUrl(307, "other"), api_key: "secret" });
    const drain = async (): Promise<void> => {
      for await (const chunk of client.context(CONTEXT_ID).exportStream()) {
        void chunk;
      }
    };
    expect((await refused(drain)).status).toBe(307);
    expect(followed).toEqual([]);
  });

  it("after the fact when a fetch passed in followed it anyway", async () => {
    const following: typeof fetch = (input, init) => fetch(input, { ...init, redirect: "follow" });
    const client = new Taguru({ base_url: baseUrl(302, "same"), fetch: following, retries: 3 });
    const context = client.context(CONTEXT_ID);
    const target = `http://127.0.0.1:${proxyPort}/followed`;
    const message = (path: string): string =>
      `the fetch in use followed a redirect to ${target}${path}; redirects are not followed, ` +
      'pass a fetch that honours redirect: "manual"';

    const write = await refused(() => context.storePassages({ a: "text" }));
    expect(write.message).toBe(message(`/contexts/${CONTEXT_ID}/sources`));
    expect(write.status).toBe(200);
    const stream = await refused(async () => {
      for await (const chunk of context.exportStream()) {
        void chunk;
      }
    });
    expect(stream.message).toBe(message(`/contexts/${CONTEXT_ID}/export`));
    expect(followed).toEqual([
      "GET /followed/version",
      `GET /followed/contexts/${CONTEXT_ID}/sources`,
      `GET /followed/contexts/${CONTEXT_ID}/export`,
    ]);
  });

  it.each([404, 503])(
    "after the fact, unretried, when the followed redirect ended in a %i",
    async (status) => {
      let calls = 0;
      const following: typeof fetch = async () => {
        calls += 1;
        const answer = new Response("elsewhere", { status, headers: { "retry-after": "0" } });
        Object.defineProperty(answer, "redirected", { value: true });
        Object.defineProperty(answer, "url", { value: "http://other.test/login" });
        return answer;
      };
      const client = new Taguru({ base_url: "http://test", fetch: following, retries: 3 });

      const error = await refused(() => client.contexts.list());

      expect(error.constructor).toBe(UnexpectedStatusError);
      expect(error.status).toBe(status);
      expect(error.message).toBe(
        "the fetch in use followed a redirect to http://other.test/login; " +
          'redirects are not followed, pass a fetch that honours redirect: "manual"',
      );
      expect(error.body).toBe("elsewhere");
      expect(calls).toBe(2);
    },
  );

  it("by asking a fetch passed in not to follow", async () => {
    const asked: Array<RequestRedirect | undefined> = [];
    const recording: typeof fetch = (input, init) => {
      asked.push(init?.redirect);
      return fetch(input, init);
    };
    const client = new Taguru({ base_url: baseUrl(302, "same"), fetch: recording });
    await refused(() => client.contexts.list());
    await refused(async () => {
      for await (const chunk of client.context(CONTEXT_ID).exportStream()) {
        void chunk;
      }
    });
    expect(asked).toEqual(["manual", "manual", "manual"]);
  });

  it("without a retry", async () => {
    let calls = 0;
    const client = stubClient(
      () => {
        calls += 1;
        return { status: 302, body: "", headers: { location: "/login" } };
      },
      { retries: 3 },
    );
    await refused(() => client.contexts.list());
    expect(calls).toBe(1);
  });

  it.each([300, 304, 399])("for a %i that names no location", async (status) => {
    const error = errorFromResponse(new Response(null, { status }), "cached");
    expect(error).toBeInstanceOf(UnexpectedStatusError);
    expect(error.status).toBe(status);
    expect(error.message).toBe(
      `HTTP ${status}: not a taguru response; redirects are not followed, ` +
        "point base_url at the address the server itself answers on",
    );
    expect(error.body).toBe("cached");
  });
});

describe("answers that are not redirects keep their meaning", () => {
  it("a 400 that names a location is still the server's own error", () => {
    const error = errorFromResponse(
      new Response(null, { status: 400, headers: { location: "/login" } }),
      JSON.stringify({ status: "error", error: "bad body" }),
    );
    expect(error).toBeInstanceOf(ValidationError);
    expect(error.message).toBe("bad body");
  });

  it("a 2xx other than 200 is still a success", async () => {
    const client = stubClient(() => ({ ...okBody(["flushed"]), status: 299 }));
    expect(await client.flush()).toEqual(["flushed"]);
  });
});
