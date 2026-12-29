/**
 * FilesystemCheckpointStore's advisory lock: which leftover lock files are
 * taken over, which still reject, and how a lock is released (issue #1304).
 */

import { spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { mkdir, open, rm, utimes, writeFile, type FileHandle } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import { build } from "tsup";
import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

import { CheckpointLockedError, FilesystemCheckpointStore } from "../../src/checkpoints.js";

vi.mock("node:fs/promises", async (importOriginal) => {
  const actual = await importOriginal<typeof import("node:fs/promises")>();
  return { ...actual, open: vi.fn(actual.open) };
});

const SOURCE = "docs/aomine.md";
const HEARTBEAT_INTERVAL_MS = 5_000;
const HEARTBEAT_TIMEOUT_MS = 30_000;
const LONG_AGO_MS = 60 * 60 * 1000;
const FORMER_HOLDER = "00000000-0000-4000-8000-000000000001";
const ANOTHER_RUN = "00000000-0000-4000-8000-000000000002";

const encode = (text: string): Uint8Array => new TextEncoder().encode(text);
const decode = (data: Uint8Array | null): string | null =>
  data === null ? null : new TextDecoder().decode(data);

interface HolderDetails {
  scope: string | null;
  started: string | null;
  id: string;
}

let dir: string;
let childDir: string;
let own: HolderDetails;
const children: ChildProcess[] = [];

const lockPathOf = async (source = SOURCE): Promise<string> =>
  (await new FilesystemCheckpointStore(dir).pathFor(source)) + ".lock";

function readLock(lockPath: string): { pid: string; details: HolderDetails } {
  const [pid, details] = readFileSync(lockPath, "utf-8").split("\n");
  return { pid: pid!, details: JSON.parse(details!) as HolderDetails };
}

async function leaveLock(
  content: string,
  options: { source?: string; ageMs?: number } = {},
): Promise<string> {
  const lockPath = await lockPathOf(options.source);
  await mkdir(dir, { recursive: true });
  await writeFile(lockPath, content, "utf-8");
  if (options.ageMs !== undefined) {
    await backdate(lockPath, options.ageMs);
  }
  return lockPath;
}

async function backdate(path: string, ageMs: number): Promise<void> {
  const then = new Date(Date.now() - ageMs);
  await utimes(path, then, then);
}

const lockOf = (pid: number, details: Partial<HolderDetails> = {}): string =>
  `${pid}\n${JSON.stringify({ ...own, id: FORMER_HOLDER, ...details })}\n`;

const alivePathOf = (storeId: string): string => join(dir, `.${storeId}.alive`);

const leftInDirectory = (): string[] => readdirSync(dir).filter((name) => !name.endsWith(".json"));

function spawnIdleProcess(): ChildProcess {
  const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], {
    stdio: "ignore",
  });
  children.push(child);
  return child;
}

async function pidOfExitedProcess(): Promise<number> {
  const child = spawn(process.execPath, ["-e", ""], { stdio: "ignore" });
  await once(child, "exit");
  return child.pid!;
}

/** Runs a second process that saves `SOURCE` through its own store and
 * then either exits without `close()` or stays alive holding the lock. */
async function spawnHolder(
  afterSave: "exit" | "stay",
  env: NodeJS.ProcessEnv = process.env,
): Promise<ChildProcess> {
  const child = spawn(process.execPath, [join(childDir, "holder.mjs"), dir, SOURCE, afterSave], {
    stdio: ["ignore", "pipe", "inherit"],
    env,
  });
  children.push(child);
  const [output] = (await once(child.stdout!, "data")) as [Buffer];
  expect(output.toString()).toBe("saved\n");
  return child;
}

beforeAll(async () => {
  childDir = mkdtempSync(join(tmpdir(), "taguru-ckpt-lock-child-"));
  const here = dirname(fileURLToPath(import.meta.url));
  await build({
    entry: { checkpoints: resolve(here, "../../src/checkpoints.ts") },
    format: ["esm"],
    outDir: childDir,
    outExtension: () => ({ js: ".mjs" }),
    noExternal: [/.*/],
    platform: "node",
    config: false,
    silent: true,
    clean: false,
    dts: false,
  });
  await writeFile(
    join(childDir, "holder.mjs"),
    [
      `import { FilesystemCheckpointStore } from ${JSON.stringify(pathToFileURL(join(childDir, "checkpoints.mjs")).href)};`,
      "const [directory, source, afterSave] = process.argv.slice(2);",
      "const store = new FilesystemCheckpointStore(directory);",
      'await store.save(source, new TextEncoder().encode("from the other process"));',
      'process.stdout.write("saved\\n");',
      'if (afterSave === "stay") { setInterval(() => {}, 1000); } else { process.exit(0); }',
    ].join("\n"),
    "utf-8",
  );
});

afterAll(() => {
  rmSync(childDir, { recursive: true, force: true });
});

beforeEach(async () => {
  dir = mkdtempSync(join(tmpdir(), "taguru-ckpt-lock-"));
  const probe = new FilesystemCheckpointStore(dir);
  await probe.save("probe", encode("{}"));
  own = readLock(await lockPathOf("probe")).details;
  await probe.close();
});

afterEach(() => {
  vi.useRealTimers();
  for (const child of children.splice(0)) {
    child.kill("SIGKILL");
  }
  rmSync(dir, { recursive: true, force: true });
});

describe("a lock file", () => {
  it("keeps the PID alone on its first line, where earlier releases read it", async () => {
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("one"));
    const lock = readLock(await lockPathOf());
    expect(lock.pid).toBe(String(process.pid));
    expect(Number.parseInt(readFileSync(await lockPathOf(), "utf-8"), 10)).toBe(process.pid);
    expect(lock.details.id).not.toBe("");
    await store.close();
  });
});

describe("a leftover lock whose holder is gone is taken over", () => {
  it("when it names this process's PID from an earlier life (a container's PID 1)", async () => {
    await leaveLock(lockOf(process.pid, { started: "another start time" }));
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    expect(readLock(await lockPathOf()).details.started).toBe(own.started);
    await store.close();
  });

  it("when a live process that is not the holder has its PID", async () => {
    const other = spawnIdleProcess();
    await leaveLock(lockOf(other.pid!, { started: "another start time" }));
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });

  it("when no process has its PID, however recent the lock is", async () => {
    await leaveLock(lockOf(await pidOfExitedProcess()));
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });

  it("when another process saved and exited without close()", async () => {
    const holder = await spawnHolder("exit");
    await once(holder, "exit");
    expect(existsSync(await lockPathOf())).toBe(true);
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });

  it("when another process that held it was killed", async () => {
    const holder = await spawnHolder("stay");
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("next run"))).rejects.toThrow(CheckpointLockedError);
    holder.kill("SIGKILL");
    await once(holder, "exit");
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });

  it("when another process that held it exited and was not reaped yet", async () => {
    const script =
      `"${process.execPath}" "${join(childDir, "holder.mjs")}" "${dir}" "${SOURCE}" exit & ` +
      `exec "${process.execPath}" -e "setInterval(() => {}, 1000)"`;
    const parentThatNeverWaits = spawn("sh", ["-c", script], {
      stdio: ["ignore", "pipe", "inherit"],
    });
    children.push(parentThatNeverWaits);
    await once(parentThatNeverWaits.stdout!, "data");
    const store = new FilesystemCheckpointStore(dir);
    await vi.waitFor(() => store.save(SOURCE, encode("next run")), { timeout: 10_000 });
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });
});

describe("a lock whose holder is alive still rejects", () => {
  it("another store instance in this process, even after its heartbeat lapsed", async () => {
    const first = new FilesystemCheckpointStore(dir);
    const second = new FilesystemCheckpointStore(dir);
    await first.save(SOURCE, encode("one"));
    await backdate(await lockPathOf(), LONG_AGO_MS);
    await backdate(alivePathOf(readLock(await lockPathOf()).details.id), LONG_AGO_MS);
    await expect(second.save(SOURCE, encode("two"))).rejects.toThrow(CheckpointLockedError);
    await expect(second.delete(SOURCE)).rejects.toThrow(CheckpointLockedError);
    expect(decode(await first.load(SOURCE))).toBe("one");
    await first.close();
  });

  it("another process whose time zone differs from this one's", async () => {
    await spawnHolder("stay", { ...process.env, TZ: "Pacific/Kiritimati" });
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("two"))).rejects.toThrow(CheckpointLockedError);
  });

  it("another process", async () => {
    await spawnHolder("stay");
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("two"))).rejects.toThrow(CheckpointLockedError);
    await expect(store.delete(SOURCE)).rejects.toThrow(CheckpointLockedError);
    expect(decode(await store.load(SOURCE))).toBe("from the other process");
  });
});

describe("a lock whose holder this process cannot look up", () => {
  it("rejects while its heartbeat is recent, though the PID is dead here", async () => {
    await leaveLock(lockOf(await pidOfExitedProcess(), { scope: "another host or container" }), {
      ageMs: HEARTBEAT_TIMEOUT_MS - 10_000,
    });
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
  });

  it("rejects while its heartbeat is recent, though it names this process's PID", async () => {
    await leaveLock(
      lockOf(process.pid, { scope: "another host or container", started: "another start time" }),
    );
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
  });

  it("is taken over once the heartbeat has lapsed", async () => {
    await leaveLock(lockOf(process.pid, { scope: "another host or container" }), {
      ageMs: HEARTBEAT_TIMEOUT_MS + 1_000,
    });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(decode(await store.load(SOURCE))).toBe("next run");
    await store.close();
  });

  it.each([
    ["no scope", { scope: null }],
    ["no start time", { started: null }],
  ])("falls back to the heartbeat when the lock records %s", async (_name, details) => {
    const other = spawnIdleProcess();
    const lockPath = await leaveLock(lockOf(other.pid!, details));
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
    await backdate(lockPath, HEARTBEAT_TIMEOUT_MS + 1_000);
    await store.save(SOURCE, encode("next run"));
    await store.close();
  });

  it("rejects while its holder's .alive file is recent, however old the lock is", async () => {
    await leaveLock(lockOf(process.pid, { scope: "another host or container" }), {
      ageMs: LONG_AGO_MS,
    });
    await writeFile(alivePathOf(FORMER_HOLDER), "");
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
    await backdate(alivePathOf(FORMER_HOLDER), HEARTBEAT_TIMEOUT_MS + 1_000);
    await store.save(SOURCE, encode("next run"));
    expect(existsSync(alivePathOf(FORMER_HOLDER))).toBe(false);
    await store.close();
    expect(leftInDirectory()).toEqual([]);
  });

  it("stays held because its holder refreshes one .alive file while it lives", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const holder = new FilesystemCheckpointStore(dir);
    await holder.save(SOURCE, encode("one"));
    await holder.save("docs/other.md", encode("one"));
    const lockPaths = [await lockPathOf(), await lockPathOf("docs/other.md")];
    const alivePath = alivePathOf(readLock(lockPaths[0]!).details.id);
    expect(readLock(lockPaths[1]!).details.id).toBe(readLock(lockPaths[0]!).details.id);
    for (const lockPath of lockPaths) {
      await writeFile(
        lockPath,
        `${process.pid}\n${JSON.stringify({ ...readLock(lockPath).details, scope: "elsewhere" })}\n`,
      );
      await backdate(lockPath, LONG_AGO_MS);
    }
    await backdate(alivePath, LONG_AGO_MS);
    const refreshedFrom = Date.now();
    await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS - 1);
    expect(statSync(alivePath).mtimeMs).toBeLessThan(refreshedFrom - LONG_AGO_MS / 2);
    await vi.advanceTimersByTimeAsync(1);
    await vi.waitFor(() => {
      expect(statSync(alivePath).mtimeMs).toBeGreaterThanOrEqual(refreshedFrom - 1_000);
    });
    const other = new FilesystemCheckpointStore(dir);
    await expect(other.save(SOURCE, encode("two"))).rejects.toThrow(CheckpointLockedError);
    await expect(other.save("docs/other.md", encode("two"))).rejects.toThrow(
      CheckpointLockedError,
    );
    expect(statSync(lockPaths[0]!).mtimeMs).toBeLessThan(refreshedFrom - LONG_AGO_MS / 2);
    await holder.close();
    expect(vi.getTimerCount()).toBe(0);
    expect(leftInDirectory()).toEqual([]);
  });

  it("gets its .alive file back when something removed it", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const holder = new FilesystemCheckpointStore(dir);
    await holder.save(SOURCE, encode("one"));
    const alivePath = alivePathOf(readLock(await lockPathOf()).details.id);
    await rm(alivePath);
    await vi.advanceTimersByTimeAsync(HEARTBEAT_INTERVAL_MS);
    await vi.waitFor(() => {
      expect(existsSync(alivePath)).toBe(true);
    });
    await holder.close();
    expect(leftInDirectory()).toEqual([]);
  });
});

describe("a lock file that is not a complete record", () => {
  it("is not left behind when writing it fails", async () => {
    const lockPath = await lockPathOf();
    const store = new FilesystemCheckpointStore(dir);
    const actual = await vi.importActual<typeof import("node:fs/promises")>("node:fs/promises");
    vi.mocked(open).mockImplementation(async (path, ...rest) => {
      const handle = await actual.open(path, ...rest);
      if (String(path) === lockPath && rest[0] === "wx") {
        handle.writeFile = (() =>
          Promise.reject(new Error("simulated full disk"))) as FileHandle["writeFile"];
      }
      return handle;
    });
    try {
      await expect(store.save(SOURCE, encode("x"))).rejects.toThrow("simulated full disk");
    } finally {
      vi.mocked(open).mockImplementation(actual.open);
    }
    expect(leftInDirectory()).toEqual([]);
    await store.save(SOURCE, encode("next try"));
    await store.close();
  });

  it("rejects while it is empty and recent: its holder is still writing it", async () => {
    await leaveLock("");
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
  });

  it("is taken over when it stayed empty", async () => {
    await leaveLock("", { ageMs: HEARTBEAT_TIMEOUT_MS + 1_000 });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    await store.close();
  });
});

describe("a lock file of a release that wrote only the PID", () => {
  it("is taken over when it names this process's PID and predates this process", async () => {
    await leaveLock(String(process.pid), { ageMs: LONG_AGO_MS });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("after the upgrade"));
    expect(decode(await store.load(SOURCE))).toBe("after the upgrade");
    expect(readLock(await lockPathOf()).details.id).not.toBe("");
    await store.close();
  });

  it("is taken over when the process that has its PID started after it was written", async () => {
    const other = spawnIdleProcess();
    await leaveLock(String(other.pid), { ageMs: LONG_AGO_MS });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("after the upgrade"));
    await store.close();
  });

  it("is taken over when no process has its PID", async () => {
    await leaveLock(String(await pidOfExitedProcess()));
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("after the upgrade"));
    await store.close();
  });

  it("rejects when the process that has its PID was running when it was written", async () => {
    const other = spawnIdleProcess();
    await new Promise((resolve) => setTimeout(resolve, 100));
    await leaveLock(String(other.pid));
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
  });
});

describe("taking a leftover lock over", () => {
  it("lets exactly one of several runs that try at once have it", async () => {
    await leaveLock(lockOf(await pidOfExitedProcess()));
    const stores = Array.from({ length: 8 }, () => new FilesystemCheckpointStore(dir));
    const outcomes = await Promise.allSettled(
      stores.map((store, index) => store.save(SOURCE, encode(`run ${index}`))),
    );
    const winners = outcomes.flatMap((outcome, index) =>
      outcome.status === "fulfilled" ? [index] : [],
    );
    expect(winners).toHaveLength(1);
    for (const outcome of outcomes) {
      if (outcome.status === "rejected") {
        expect(outcome.reason).toBeInstanceOf(CheckpointLockedError);
      }
    }
    const winner = winners[0]!;
    expect(decode(await stores[winner]!.load(SOURCE))).toBe(`run ${winner}`);
    await Promise.all(stores.filter((_, index) => index !== winner).map((store) => store.close()));
    expect(existsSync(await lockPathOf())).toBe(true);
    await stores[winner]!.close();
    expect(leftInDirectory()).toEqual([]);
  });

  it("rejects when another run took the lock over after this one found it stale", async () => {
    await leaveLock(lockOf(await pidOfExitedProcess()));
    const first = new FilesystemCheckpointStore(dir);
    const second = new FilesystemCheckpointStore(dir);
    const actual = await vi.importActual<typeof import("node:fs/promises")>("node:fs/promises");
    let secondWentAhead = false;
    vi.mocked(open).mockImplementation(async (path, ...rest) => {
      if (!secondWentAhead && String(path).endsWith(".takeover")) {
        secondWentAhead = true;
        await second.save(SOURCE, encode("second"));
      }
      return actual.open(path, ...rest);
    });
    try {
      await expect(first.save(SOURCE, encode("first"))).rejects.toThrow(CheckpointLockedError);
    } finally {
      vi.mocked(open).mockImplementation(actual.open);
    }
    expect(secondWentAhead).toBe(true);
    expect(decode(await second.load(SOURCE))).toBe("second");
    await first.close();
    expect(existsSync(await lockPathOf())).toBe(true);
    await second.close();
  });

  it("creates the lock when its holder released it in the meantime", async () => {
    const lockPath = await leaveLock(lockOf(await pidOfExitedProcess()));
    const store = new FilesystemCheckpointStore(dir);
    const actual = await vi.importActual<typeof import("node:fs/promises")>("node:fs/promises");
    let released = false;
    vi.mocked(open).mockImplementation(async (path, ...rest) => {
      if (!released && String(path).endsWith(".takeover")) {
        released = true;
        await rm(lockPath);
      }
      return actual.open(path, ...rest);
    });
    try {
      await store.save(SOURCE, encode("next run"));
    } finally {
      vi.mocked(open).mockImplementation(actual.open);
    }
    expect(released).toBe(true);
    expect(readLock(lockPath).pid).toBe(String(process.pid));
    await store.close();
    expect(leftInDirectory()).toEqual([]);
  });

  it("rejects when another run created the lock right after its holder released it", async () => {
    const lockPath = await leaveLock(lockOf(await pidOfExitedProcess()));
    const first = new FilesystemCheckpointStore(dir);
    const second = new FilesystemCheckpointStore(dir);
    const actual = await vi.importActual<typeof import("node:fs/promises")>("node:fs/promises");
    let step: "start" | "released" | "second created it" = "start";
    vi.mocked(open).mockImplementation(async (path, ...rest) => {
      if (step === "start" && String(path).endsWith(".takeover")) {
        step = "released";
        await rm(lockPath);
      } else if (step === "released" && String(path) === lockPath && rest[0] === "wx") {
        step = "second created it";
        await second.save(SOURCE, encode("second"));
      }
      return actual.open(path, ...rest);
    });
    try {
      await expect(first.save(SOURCE, encode("first"))).rejects.toThrow(CheckpointLockedError);
    } finally {
      vi.mocked(open).mockImplementation(actual.open);
    }
    expect(step).toBe("second created it");
    expect(decode(await second.load(SOURCE))).toBe("second");
    await second.close();
    expect(leftInDirectory()).toEqual([]);
  });

  it("holds the lock though the former holder's .alive file cannot be removed", async () => {
    await leaveLock(lockOf(await pidOfExitedProcess()));
    await mkdir(join(alivePathOf(FORMER_HOLDER), "not a file"), { recursive: true });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    await store.save(SOURCE, encode("and again"));
    expect(decode(await store.load(SOURCE))).toBe("and again");
    await store.close();
    expect(existsSync(await lockPathOf())).toBe(false);
  });

  it("rejects while another run is in the middle of it", async () => {
    const lockPath = await leaveLock(lockOf(await pidOfExitedProcess()));
    await writeFile(`${lockPath}.takeover`, "");
    const store = new FilesystemCheckpointStore(dir);
    await expect(store.save(SOURCE, encode("x"))).rejects.toThrow(CheckpointLockedError);
    expect(readLock(lockPath).details.id).toBe(FORMER_HOLDER);
  });

  it("goes ahead when another run abandoned it", async () => {
    const lockPath = await leaveLock(lockOf(await pidOfExitedProcess()));
    await writeFile(`${lockPath}.takeover`, "");
    await backdate(`${lockPath}.takeover`, HEARTBEAT_TIMEOUT_MS + 1_000);
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(existsSync(`${lockPath}.takeover`)).toBe(false);
    await store.close();
  });

  it("leaves only the lock and this run's .alive file, and nothing after close()", async () => {
    const lockPath = await leaveLock(lockOf(await pidOfExitedProcess()));
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("next run"));
    expect(leftInDirectory()).toEqual([
      alivePathOf(readLock(lockPath).details.id).slice(dir.length + 1),
      lockPath.slice(dir.length + 1),
    ]);
    await store.close();
    expect(leftInDirectory()).toEqual([]);
  });
});

describe("releasing", () => {
  it("close() removes every lock file this instance holds and lets another run in", async () => {
    const first = new FilesystemCheckpointStore(dir);
    await first.save(SOURCE, encode("one"));
    await first.save("docs/other.md", encode("one"));
    await first.close();
    expect(leftInDirectory()).toEqual([]);
    const second = new FilesystemCheckpointStore(dir);
    await second.save(SOURCE, encode("two"));
    await second.save("docs/other.md", encode("two"));
    await second.close();
  });

  it("delete() removes the source's lock file and lets another run in", async () => {
    const first = new FilesystemCheckpointStore(dir);
    await first.save(SOURCE, encode("one"));
    await first.delete(SOURCE);
    expect(leftInDirectory()).toEqual([]);
    const second = new FilesystemCheckpointStore(dir);
    await second.save(SOURCE, encode("two"));
    await second.close();
    await first.close();
  });

  it("delete() by a run that never saved takes a leftover lock over first", async () => {
    const former = await spawnHolder("exit");
    await once(former, "exit");
    const store = new FilesystemCheckpointStore(dir);
    expect(leftInDirectory()).toHaveLength(2);
    await store.delete(SOURCE);
    expect(await store.load(SOURCE)).toBeNull();
    expect(leftInDirectory()).toEqual([]);
  });

  it("leaves a lock file alone that another run has taken over since", async () => {
    const first = new FilesystemCheckpointStore(dir);
    await first.save(SOURCE, encode("one"));
    const lockPath = await lockPathOf();
    await writeFile(lockPath, lockOf(process.pid, { id: ANOTHER_RUN }));
    await first.close();
    expect(readLock(lockPath).details.id).toBe(ANOTHER_RUN);
  });

  it("stops refreshing once nothing is held", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const store = new FilesystemCheckpointStore(dir);
    await store.save(SOURCE, encode("one"));
    await store.save("docs/other.md", encode("one"));
    expect(vi.getTimerCount()).toBe(1);
    await store.delete(SOURCE);
    expect(vi.getTimerCount()).toBe(1);
    await store.delete("docs/other.md");
    expect(vi.getTimerCount()).toBe(0);
    expect(leftInDirectory()).toEqual([]);
  });

  it("a save that was refused leaves neither a timer nor a file behind", async () => {
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    const holder = new FilesystemCheckpointStore(dir);
    await holder.save(SOURCE, encode("one"));
    const held = leftInDirectory();
    const refused = new FilesystemCheckpointStore(dir);
    await expect(refused.save(SOURCE, encode("two"))).rejects.toThrow(CheckpointLockedError);
    expect(vi.getTimerCount()).toBe(1);
    expect(leftInDirectory()).toEqual(held);
    await holder.close();
  });
});
