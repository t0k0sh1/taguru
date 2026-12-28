import { afterEach, describe, expect, it, vi } from "vitest";

import { Taguru } from "../../src/client.js";
import { TransportError } from "../../src/errors.js";
import { MAX_TIMER_SECS, requestTimeoutMillis, sleep, timerMillis } from "../../src/transport.js";
import { errBody, okBody, stubClient } from "./stub.js";

const MAX_TIMER_MS = MAX_TIMER_SECS * 1000;

const answersLive = (): Promise<Response> => Promise.resolve(new Response("", { status: 200 }));

const hangsUntilAborted = (_input: RequestInfo | URL, init?: RequestInit): Promise<Response> =>
  new Promise((_resolve, reject) => {
    init?.signal?.addEventListener("abort", () => reject(init.signal?.reason));
  });

function liveClient(timeout: number, fetchImpl: typeof fetch = answersLive): Taguru {
  const client = new Taguru({ base_url: "http://test", timeout, retries: 0, fetch: fetchImpl });
  (client as unknown as { contractChecked: boolean }).contractChecked = true;
  return client;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("timerMillis", () => {
  it.each([
    [16.1, 16100],
    [2.01, 2010],
    [0.3, 300],
    [30, 30000],
    [0.0015, 2],
    [0.0014, 1],
  ])("turns %s seconds into %s whole milliseconds", (seconds, millis) => {
    expect(timerMillis(seconds)).toBe(millis);
  });

  it.each([0, 0.0001, 0.0004])("never arms a zero timer for %s seconds", (seconds) => {
    expect(timerMillis(seconds)).toBe(1);
  });

  it.each([MAX_TIMER_SECS, MAX_TIMER_SECS + 0.001, 4294967.296, 1e12, Infinity])(
    "holds %s seconds at the longest delay a timer takes",
    (seconds) => {
      expect(timerMillis(seconds)).toBe(MAX_TIMER_MS);
    },
  );

  it("keeps the longest delay within a 32-bit signed integer", () => {
    expect(MAX_TIMER_MS).toBeLessThanOrEqual(2 ** 31 - 1);
    expect(timerMillis(MAX_TIMER_SECS - 0.001)).toBe(MAX_TIMER_MS - 1);
  });
});

describe("requestTimeoutMillis", () => {
  it.each([0, -0, -1, -0.5, NaN, -Infinity])("refuses %s", (timeout) => {
    expect(() => requestTimeoutMillis(timeout)).toThrow(RangeError);
    expect(() => requestTimeoutMillis(timeout)).toThrow(
      `timeout must be a positive number of seconds, got ${String(timeout)}`,
    );
  });

  it.each([
    ["30", 'timeout must be a number of seconds, got "30"'],
    [true, "timeout must be a number of seconds, got boolean"],
    [30n, "timeout must be a number of seconds, got bigint"],
    [Symbol("s"), "timeout must be a number of seconds, got symbol"],
    [{ toJSON: () => 30 }, "timeout must be a number of seconds, got object"],
  ])("refuses a non-number with %s", (timeout, message) => {
    expect(() => requestTimeoutMillis(timeout as unknown as number)).toThrow(
      new TypeError(message),
    );
  });

  it.each([
    [16.1, 16100],
    [0.0001, 1],
    [Infinity, MAX_TIMER_MS],
  ])("accepts %s as %s milliseconds", (timeout, millis) => {
    expect(requestTimeoutMillis(timeout)).toBe(millis);
  });
});

describe("the client's timeout option", () => {
  it.each([16.1, 2.01, 0.07, 0.29, 0.57, 1.001, 4.35, 8.2, 16.4, 32.8, 59.99])(
    "sends a request with a timeout of %s seconds",
    async (timeout) => {
      await expect(liveClient(timeout).live()).resolves.toBeUndefined();
    },
  );

  it("sends a request with every two-decimal timeout up to a minute", async () => {
    for (let hundredths = 1; hundredths <= 6000; hundredths++) {
      await liveClient(hundredths / 100).live();
    }
  });

  it("refuses a numeric string when the client is built", () => {
    expect(() => liveClient("30" as unknown as number)).toThrow(
      new TypeError('timeout must be a number of seconds, got "30"'),
    );
  });

  it("takes null for the default", async () => {
    await expect(liveClient(null as unknown as number).live()).resolves.toBeUndefined();
  });

  it.each([0, -1, NaN])("refuses %s when the client is built", (timeout) => {
    expect(() => liveClient(timeout)).toThrow(RangeError);
  });

  it("names the option and the value it refuses", () => {
    expect(() => liveClient(-2.5)).toThrow(
      "timeout must be a positive number of seconds, got -2.5",
    );
  });

  it.each([Infinity, 1e12, 4294967.296, 2147483.648])(
    "keeps a request alive under a timeout of %s seconds",
    async (timeout) => {
      let signal: AbortSignal | undefined;
      const fetchImpl = async (_input: RequestInfo | URL, init?: RequestInit) => {
        signal = init?.signal ?? undefined;
        await new Promise((resolve) => setTimeout(resolve, 25));
        return new Response("", { status: 200 });
      };
      await liveClient(timeout, fetchImpl).live();
      expect(signal?.aborted).toBe(false);
    },
  );

  it("still gives up once a fractional timeout has elapsed", async () => {
    const started = performance.now();
    await expect(liveClient(0.0605, hangsUntilAborted).live()).rejects.toThrow(TransportError);
    const elapsed = performance.now() - started;
    expect(elapsed).toBeGreaterThanOrEqual(55);
    expect(elapsed).toBeLessThan(5000);
  });

  it("gives up after a sub-millisecond timeout instead of throwing a range error", async () => {
    await expect(liveClient(0.0001, hangsUntilAborted).live()).rejects.toThrow(
      /aborted|timeout/i,
    );
  });

  it("arms the export stream's timer with whole milliseconds", async () => {
    const delays: unknown[] = [];
    const realSetTimeout = globalThis.setTimeout;
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((
      callback: () => void,
      delay?: number,
    ) => {
      delays.push(delay);
      return realSetTimeout(callback, 0);
    }) as typeof setTimeout);
    const client = new Taguru({
      base_url: "http://test",
      timeout: 16.1,
      fetch: async () => new Response("line\n", { status: 200 }),
    });
    (client as unknown as { contractChecked: boolean }).contractChecked = true;
    const chunks: Uint8Array[] = [];
    for await (const chunk of client.context("c").exportStream()) {
      chunks.push(chunk);
    }
    expect(chunks.length).toBeGreaterThan(0);
    expect(delays).toContain(16100);
    expect(delays.every((delay) => Number.isInteger(delay))).toBe(true);
  });
});

describe("sleep", () => {
  function armedDelays(): unknown[] {
    const delays: unknown[] = [];
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((
      callback: () => void,
      delay?: number,
    ) => {
      delays.push(delay);
      queueMicrotask(callback);
      return 0;
    }) as unknown as typeof setTimeout);
    return delays;
  }

  it.each([
    [0.25, 250],
    [16.1, 16100],
    [0, 1],
    [1e12, MAX_TIMER_MS],
    [Infinity, MAX_TIMER_MS],
  ])("arms a timer of %s seconds as %s milliseconds", async (seconds, millis) => {
    const delays = armedDelays();
    await sleep(seconds);
    expect(delays).toEqual([millis]);
  });

  it("waits out a Retry-After too long for a timer instead of retrying at once", async () => {
    const delays = armedDelays();
    let calls = 0;
    const client = stubClient(() => {
      calls += 1;
      return calls === 1 ? errBody(429, "slow down", { "retry-after": "1e10" }) : okBody({});
    });
    await client.contexts.list();
    expect(calls).toBe(2);
    expect(delays).toContain(MAX_TIMER_MS);
  });
});

describe("waitUntilReady options", () => {
  const ready = (): Taguru => liveClient(30);

  it("refuses a NaN timeout, which no deadline ever reaches", async () => {
    await expect(ready().waitUntilReady({ timeout: NaN })).rejects.toThrow(
      new RangeError("timeout must be a number of seconds, got NaN"),
    );
  });

  it("refuses options that are not numbers", async () => {
    await expect(ready().waitUntilReady({ timeout: "5" as unknown as number })).rejects.toThrow(
      new TypeError('timeout must be a number of seconds, got "5"'),
    );
    await expect(ready().waitUntilReady({ interval: "1" as unknown as number })).rejects.toThrow(
      new TypeError('interval must be a number of seconds, got "1"'),
    );
  });

  it.each([NaN, -1, -0.001])("refuses an interval of %s", async (interval) => {
    await expect(ready().waitUntilReady({ interval })).rejects.toThrow(
      new RangeError(`interval must be a non-negative number of seconds, got ${interval}`),
    );
  });

  it.each([
    { timeout: 16.1, interval: 0.0005 },
    { timeout: Infinity, interval: Infinity },
    { timeout: 0, interval: 0 },
    { timeout: -1 },
  ])("accepts %o", async (options) => {
    await expect(ready().waitUntilReady(options)).resolves.toBeUndefined();
  });

  it("probes once and reports the failure when the timeout is zero", async () => {
    let calls = 0;
    const down = liveClient(30, async () => {
      calls += 1;
      throw new TypeError("fetch failed");
    });
    await expect(down.waitUntilReady({ timeout: 0 })).rejects.toThrow(TransportError);
    expect(calls).toBe(1);
  });

  function fakeClock(): { delays: number[]; elapsedMs: () => number } {
    let now = 1000;
    const delays: number[] = [];
    vi.spyOn(performance, "now").mockImplementation(() => now);
    vi.spyOn(globalThis, "setTimeout").mockImplementation(((
      callback: () => void,
      delay: number,
    ) => {
      delays.push(delay);
      now += delay;
      queueMicrotask(callback);
      return 0;
    }) as unknown as typeof setTimeout);
    return { delays, elapsedMs: () => now - 1000 };
  }

  function downClient(probes: { count: number }, upAfter = Infinity): Taguru {
    return liveClient(30, async () => {
      probes.count += 1;
      if (probes.count <= upAfter) {
        throw new TypeError("fetch failed");
      }
      return new Response("", { status: 200 });
    });
  }

  it.each([
    { timeout: 30, interval: 1e12, delays: [30000], probes: 2 },
    { timeout: 30, interval: Infinity, delays: [30000], probes: 2 },
    { timeout: 5, interval: 10, delays: [5000], probes: 2 },
    { timeout: 5, interval: 2, delays: [2000, 2000, 1000], probes: 4 },
    { timeout: 16.5, interval: 16.5, delays: [16500], probes: 2 },
  ])(
    "gives up at the deadline with timeout $timeout and interval $interval",
    async ({ timeout, interval, delays, probes }) => {
      const clock = fakeClock();
      const seen = { count: 0 };
      await expect(downClient(seen).waitUntilReady({ timeout, interval })).rejects.toThrow(
        TransportError,
      );
      expect(clock.delays).toEqual(delays);
      expect(clock.elapsedMs()).toBe(timeout * 1000);
      expect(seen.count).toBe(probes);
    },
  );

  it("probes once more at the deadline and takes a server that came up", async () => {
    const clock = fakeClock();
    const seen = { count: 0 };
    await downClient(seen, 1).waitUntilReady({ timeout: 5, interval: 10 });
    expect(clock.delays).toEqual([5000]);
  });

  it("keeps the whole interval while the timeout is unlimited", async () => {
    const clock = fakeClock();
    const seen = { count: 0 };
    await downClient(seen, 2).waitUntilReady({ timeout: Infinity, interval: 1e12 });
    expect(clock.delays).toEqual([MAX_TIMER_MS, MAX_TIMER_MS]);
  });

  it("pauses a fractional interval between probes", async () => {
    let calls = 0;
    const flaky = liveClient(30, async () => {
      calls += 1;
      if (calls === 1) {
        throw new TypeError("fetch failed");
      }
      return new Response("", { status: 200 });
    });
    const started = performance.now();
    await flaky.waitUntilReady({ timeout: 5, interval: 0.0405 });
    expect(performance.now() - started).toBeGreaterThanOrEqual(35);
  });
});
