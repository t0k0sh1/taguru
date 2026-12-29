/**
 * Durable per-chunk checkpoint stores for `TaguruIngester` (ingest.ts;
 * issue #212, the TypeScript twin of the Python `taguru_langchain`
 * package's `checkpoints.py`, itself the twin of `taguru extract`'s issue
 * #210).
 *
 * The SDK owns every correctness-critical piece of checkpoint/resume — the
 * fingerprint gate that invalidates a whole document's cache on any
 * output-shaping settings change, the piece-content-hash keying that
 * survives a differently-chunked resume, and the JSON schema on disk. A
 * `CheckpointStore` is only durable blob storage keyed by source id;
 * implementing one for object storage or a database is three small async
 * methods, and none of them can cause a false reuse even in principle —
 * the ingester parses, structurally compares the fingerprint, and degrades
 * silently to "nothing cached" on anything it does not recognize.
 *
 * `FilesystemCheckpointStore` is the batteries-included default: one JSON
 * file per document, the SDK analogue of `taguru extract`'s
 * `.extract-checkpoints/` directory.
 *
 * Constraint: no top-level `node:` import in this module. Hashing uses the
 * Web Crypto global (`crypto.subtle`, available in Node >= 20 with no
 * import and browser-safe), so `ingest.ts` can statically import the
 * fingerprint/piece machinery without dragging Node builtins into a
 * non-Node bundle. `FilesystemCheckpointStore` alone needs `node:fs`/
 * `node:path`; it imports them dynamically inside its methods, the same
 * pattern the core SDK's `Context.exportToFile` already uses
 * (sdk/typescript/src/client.ts).
 */

import type { BaseChatModel } from "@langchain/core/language_models/chat_models";

import { removalFromJson, type ModelOutput, type Removal } from "./extract.js";

/**
 * Durable blob storage for one document's checkpoint state, keyed by
 * source id.
 *
 * Contract the ingester depends on:
 *
 * - `save` MUST be atomic: a concurrent or post-crash `load` returns
 *   either a previously saved value in full or the new one in full, never
 *   a partial write. `FilesystemCheckpointStore` gets this via a
 *   temp-file-then-rename.
 * - `load` resolves to `null` when nothing was ever saved for `source` —
 *   the ordinary first-run/never-checkpointed case, not a failure.
 * - A `load`/`save`/`delete` call MAY reject. `load`/`save` failures are
 *   caught by the ingester and reported via `console.warn`; the run
 *   proceeds as though nothing were cached (`load`) or the completed
 *   chunk still counts for this run (`save`). A `delete` failure is
 *   silently ignored — nothing correctness-critical depends on prompt
 *   cleanup.
 */
export interface CheckpointStore {
  /** Resolve to the last value saved for `source`, or `null` if none was ever saved. */
  load(source: string): Promise<Uint8Array | null>;
  /** Atomically persist `data` as the sole value for `source`, replacing whatever was saved before. */
  save(source: string, data: Uint8Array): Promise<void>;
  /** Remove any saved value for `source`. Deleting an already-empty source is not an error. */
  delete(source: string): Promise<void>;
}

/**
 * A `save` was refused because another live run holds `source`'s advisory
 * lock (see `FilesystemCheckpointStore`). Distinct from a generic store
 * failure: the ingester reacts to lock CONTENTION by proceeding without
 * checkpointing (never deleting state that belongs to whoever holds the
 * lock) instead of re-warning on every chunk — mirrors the Python twin's
 * `CheckpointLockedError`.
 */
export class CheckpointLockedError extends Error {
  constructor(source: string) {
    super(`checkpoint for ${JSON.stringify(source)} is locked by another run`);
    this.name = "CheckpointLockedError";
  }
}

/** SHA-256 of `text`'s UTF-8 bytes, as lowercase hex — the one hash primitive
 * every checkpoint identity (fingerprint content hash, piece hash, long
 * source-name suffix) is built from. */
export async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join(
    "",
  );
}

function flattenSource(source: string): string {
  return source.replaceAll("/", "__").replaceAll("\\", "__").replaceAll(":", "__");
}

/**
 * The largest prefix of `text` whose UTF-8 encoding is at most `maxBytes`
 * long, backing off to a valid character boundary rather than splitting a
 * multi-byte codepoint — mirrors the Rust/Python twins' truncation exactly.
 * `TextDecoder` alone can't do this: decoding a byte-sliced prefix directly
 * would substitute U+FFFD for a codepoint split mid-sequence instead of
 * dropping it, so back off over UTF-8 continuation bytes (`10xxxxxx`,
 * i.e. `(byte & 0xc0) === 0x80`) first.
 */
function truncateUtf8Prefix(text: string, maxBytes: number): string {
  const bytes = new TextEncoder().encode(text);
  if (bytes.length <= maxBytes) {
    return text;
  }
  let end = maxBytes;
  while (end > 0 && (bytes[end]! & 0xc0) === 0x80) {
    end -= 1;
  }
  return new TextDecoder().decode(bytes.subarray(0, end));
}

/**
 * Path separators and `:` flatten to `__` so the checkpoint directory stays
 * flat and the name stays human-readable, then a 16-hex-character
 * content-hash suffix is ALWAYS appended — flattening alone is not
 * injective (`"a/b"`, `"a:b"`, and `"a__b"` all flatten to `"a__b"`), so
 * without the suffix, distinct short source ids could collide on the same
 * file and silently overwrite each other's checkpoint progress. A
 * flattened name over 120 UTF-8 bytes also truncates to a <=96-byte prefix
 * so long source paths never blow a filesystem's name-length limit; the
 * hash suffix alone (not the truncated prefix) is what keeps two such
 * names apart. Same scheme as `taguru extract`'s `checkpoint_file_name`
 * (src/extract.rs) and `langchain-taguru`'s `_checkpoint_file_name`
 * (checkpoints.py), which originally only suffixed past the 120-byte
 * threshold and shared this same short-name collision risk until issue
 * #227 fixed all three ports to always suffix.
 */
export async function checkpointFileName(source: string): Promise<string> {
  const flattened = flattenSource(source);
  const prefix =
    new TextEncoder().encode(flattened).length > 120
      ? truncateUtf8Prefix(flattened, 96)
      : flattened;
  const suffix = (await sha256Hex(source)).slice(0, 16);
  return `${prefix}-${suffix}.json`;
}

/**
 * Best-effort parent-directory fsync: the rename in `writeAtomic` is itself
 * an entry in the parent directory's own data, so without this a crash
 * could forget the rename even though the file's own contents reached
 * disk. Some platforms (Windows) cannot open a directory for fsync at all
 * — silently skipped there; the file's own fsync is still the durability
 * floor.
 */
async function fsyncDir(directory: string): Promise<void> {
  const { open } = await import("node:fs/promises");
  let handle;
  try {
    handle = await open(directory, "r");
  } catch {
    return;
  }
  try {
    await handle.sync();
  } catch {
    // best-effort
  } finally {
    await handle.close();
  }
}

/**
 * Writes via a temporary sibling file, fsync, and rename — a crash
 * mid-write leaves the previous version intact, and power loss right
 * after this call resolves cannot tear or lose the new one. Mirrors
 * src/storage.rs's `write_atomic`. The temp file is closed before the
 * rename (unlike the Python twin's still-open `fdopen` scope): Windows
 * cannot rename a file that is still open.
 */
async function writeAtomic(path: string, data: Uint8Array): Promise<void> {
  const { mkdir, open, rename, unlink } = await import("node:fs/promises");
  const { dirname, basename, join } = await import("node:path");
  const dir = dirname(path);
  await mkdir(dir, { recursive: true });
  const staged = join(dir, `.${basename(path)}.${crypto.randomUUID()}.tmp`);
  const handle = await open(staged, "w");
  try {
    try {
      await handle.write(data);
      await handle.sync();
    } finally {
      await handle.close();
    }
    await rename(staged, path);
  } catch (error) {
    // The staged file never became `path` — clean up its temporary name
    // rather than leave partial-write litter behind. A failure after a
    // successful `rename` never reaches here (`staged` no longer exists
    // under its temporary name at that point).
    await unlink(staged).catch(() => {});
    throw error;
  }
  await fsyncDir(dir);
}

/** True when a process with `pid` is currently alive. EPERM means "alive
 * but owned by someone else" — still alive. */
function processAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "EPERM";
  }
}

const LOCK_HEARTBEAT_INTERVAL_MS = 5_000;
const LOCK_HEARTBEAT_TIMEOUT_MS = 30_000;
const LEGACY_LOCK_START_MARGIN_MS = 2_000;
/** `/proc/<pid>/stat` counts a start time in clock ticks of USER_HZ
 * (proc(5)), which is 100 on every architecture Node.js runs on. */
const LINUX_CLOCK_TICK_MS = 10;
const STORE_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

interface RunningProcess {
  started: string | null;
  startedAtMs: number | null;
}

const STARTED_UNKNOWN: RunningProcess = { started: null, startedAtMs: null };

/** A process that exited and was not reaped yet (state `Z`) still answers
 * `kill(pid, 0)` (proc(5), ps(1)). */
function hasExited(state: string | undefined): boolean {
  return state === undefined || state.startsWith("Z") || state.startsWith("X");
}

async function linuxProcess(pid: number): Promise<RunningProcess | null> {
  const { readFile } = await import("node:fs/promises");
  let stat: string;
  try {
    stat = await readFile(`/proc/${pid}/stat`, "utf-8");
  } catch {
    return STARTED_UNKNOWN;
  }
  const fieldsAfterCommand = stat.slice(stat.lastIndexOf(")") + 2).split(" ");
  if (hasExited(fieldsAfterCommand[0])) {
    return null;
  }
  const ticks = fieldsAfterCommand[19];
  if (ticks === undefined || !/^\d+$/.test(ticks)) {
    return STARTED_UNKNOWN;
  }
  let bootSeconds: string | undefined;
  try {
    bootSeconds = /^btime (\d+)$/m.exec(await readFile("/proc/stat", "utf-8"))?.[1];
  } catch {
    bootSeconds = undefined;
  }
  return {
    started: ticks,
    startedAtMs:
      bootSeconds === undefined
        ? null
        : Number(bootSeconds) * 1000 + Number(ticks) * LINUX_CLOCK_TICK_MS,
  };
}

async function psProcess(pid: number): Promise<RunningProcess | null> {
  const { execFile } = await import("node:child_process");
  const output = await new Promise<string | null>((resolve) => {
    try {
      execFile(
        "ps",
        ["-o", "stat=,lstart=", "-p", String(pid)],
        { env: { ...process.env, LC_ALL: "C", TZ: "UTC" }, timeout: 5_000 },
        (error, stdout) => resolve(error === null ? stdout : null),
      );
    } catch {
      resolve(null);
    }
  });
  const [state, ...startWords] = (output ?? "").trim().split(/\s+/);
  if (state === undefined || state === "") {
    return STARTED_UNKNOWN;
  }
  if (hasExited(state)) {
    return null;
  }
  const started = startWords.join(" ");
  if (started === "") {
    return STARTED_UNKNOWN;
  }
  const startedAtMs = Date.parse(`${started} UTC`);
  return { started, startedAtMs: Number.isNaN(startedAtMs) ? null : startedAtMs };
}

/** Resolves to `null` when no running process has `pid`. */
async function runningProcess(pid: number): Promise<RunningProcess | null> {
  if (!processAlive(pid)) {
    return null;
  }
  if (process.platform === "linux") {
    return linuxProcess(pid);
  }
  if (process.platform === "win32") {
    return STARTED_UNKNOWN;
  }
  return psProcess(pid);
}

/** A PID names a process only within one boot and one PID namespace on
 * Linux (pid_namespaces(7)), and within one host elsewhere. */
async function pidScope(): Promise<string | null> {
  if (process.platform !== "linux") {
    const { hostname } = await import("node:os");
    return `${process.platform}:${hostname()}`;
  }
  const { readFile, readlink } = await import("node:fs/promises");
  try {
    const bootId = (await readFile("/proc/sys/kernel/random/boot_id", "utf-8")).trim();
    return `linux:${bootId}:${await readlink("/proc/self/ns/pid")}`;
  } catch {
    return null;
  }
}

let ownProcess: Promise<{ scope: string | null; started: string | null }> | undefined;

function describeOwnProcess(): Promise<{ scope: string | null; started: string | null }> {
  ownProcess ??= Promise.all([pidScope(), runningProcess(process.pid)]).then(
    ([scope, own]) => ({ scope, started: own?.started ?? null }),
  );
  return ownProcess;
}

interface LockHolder {
  pid: number;
  details: { scope: string | null; started: string | null; id: string } | null;
}

/** Releases up to 0.13.1 read a lock file with `parseInt` and wrote the PID
 * alone, so the PID stays alone on the first line. */
function formatLockHolder(holder: LockHolder): string {
  return `${holder.pid}\n${JSON.stringify(holder.details)}\n`;
}

function parseLockHolder(text: string): LockHolder | null {
  const [pidLine, detailsLine] = text.split("\n");
  if (pidLine === undefined || !/^\d+$/.test(pidLine.trim())) {
    return null;
  }
  const pid = Number(pidLine.trim());
  let raw: unknown;
  try {
    raw = JSON.parse(detailsLine ?? "");
  } catch {
    return { pid, details: null };
  }
  if (typeof raw !== "object" || raw === null) {
    return { pid, details: null };
  }
  const { scope, started, id } = raw as Record<string, unknown>;
  if (
    (scope !== null && typeof scope !== "string") ||
    (started !== null && typeof started !== "string") ||
    typeof id !== "string" ||
    !STORE_ID.test(id)
  ) {
    return { pid, details: null };
  }
  return { pid, details: { scope, started, id } };
}

async function createExclusively(path: string, content: string): Promise<boolean> {
  const { open } = await import("node:fs/promises");
  let handle;
  try {
    handle = await open(path, "wx");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "EEXIST") {
      return false;
    }
    throw error;
  }
  try {
    try {
      await handle.writeFile(content, "utf-8");
    } finally {
      await handle.close();
    }
  } catch (error) {
    const { rm } = await import("node:fs/promises");
    await rm(path, { force: true }).catch(() => {});
    throw error;
  }
  return true;
}

async function modifiedMsOf(path: string): Promise<number | null> {
  const { stat } = await import("node:fs/promises");
  try {
    return (await stat(path)).mtimeMs;
  } catch {
    return null;
  }
}

function lapsed(modifiedMs: number | null): boolean {
  return modifiedMs === null || Date.now() - modifiedMs >= LOCK_HEARTBEAT_TIMEOUT_MS;
}

async function heartbeatPathOf(directory: string, storeId: string): Promise<string> {
  const { join } = await import("node:path");
  return join(directory, `.${storeId}.alive`);
}

interface LockInspection {
  exists: boolean;
  holderGone: boolean;
  holderHeartbeat: string | null;
}

async function inspectLock(lockPath: string): Promise<LockInspection> {
  const { open } = await import("node:fs/promises");
  const { dirname } = await import("node:path");
  let text: string;
  let modifiedMs: number;
  try {
    const handle = await open(lockPath, "r");
    try {
      modifiedMs = (await handle.stat()).mtimeMs;
      text = await handle.readFile("utf-8");
    } finally {
      await handle.close();
    }
  } catch (error) {
    return {
      exists: (error as NodeJS.ErrnoException).code !== "ENOENT",
      holderGone: true,
      holderHeartbeat: null,
    };
  }
  if (text === "") {
    return { exists: true, holderGone: lapsed(modifiedMs), holderHeartbeat: null };
  }
  const holder = parseLockHolder(text);
  if (holder === null) {
    return { exists: true, holderGone: true, holderHeartbeat: null };
  }
  if (holder.details === null) {
    const running = await runningProcess(holder.pid);
    return {
      exists: true,
      holderGone:
        running === null ||
        (running.startedAtMs !== null &&
          running.startedAtMs > modifiedMs + LEGACY_LOCK_START_MARGIN_MS),
      holderHeartbeat: null,
    };
  }
  const { scope, started, id } = holder.details;
  const holderHeartbeat = await heartbeatPathOf(dirname(lockPath), id);
  if (scope !== null && scope === (await describeOwnProcess()).scope) {
    const running = await runningProcess(holder.pid);
    if (running === null) {
      return { exists: true, holderGone: true, holderHeartbeat };
    }
    if (started !== null && running.started !== null) {
      return { exists: true, holderGone: running.started !== started, holderHeartbeat };
    }
  }
  return {
    exists: true,
    holderGone: lapsed(modifiedMs) && lapsed(await modifiedMsOf(holderHeartbeat)),
    holderHeartbeat,
  };
}

/**
 * One JSON file per document under `directory` — the SDK analogue of
 * `taguru extract`'s `.extract-checkpoints/`. `directory` is never created
 * until the first `save`; a source with nothing checkpointed yet never
 * gets a file.
 *
 * Guards against two concurrent runs on the SAME source silently
 * last-writer-winning each other's checkpoint: the first `save` for a
 * source acquires an advisory, exclusive lock via a sidecar
 * `<checkpoint-file>.lock` file, held for this instance's lifetime (or
 * until `delete`/`close`). A second run's write attempt on the same source
 * rejects with `CheckpointLockedError` instead of racing the first run's
 * writes — another process, or another store instance in this one.
 *
 * Node has no file lock in its stdlib that the OS would release when the
 * process dies (the Python twin has one), so a run that exits without
 * `close()` leaves its lock files behind. The next run takes such a lock
 * over when its holder is gone, and a PID that is alive again — as another
 * process, or as this one in a container that always runs it as PID 1 —
 * does not pass for the holder: the file also records when the holder
 * started and which PID namespace (Linux) or host it ran in. A run in
 * that PID namespace, or on that host, takes the lock over at once. A
 * restarted container is in it only when the kernel gives it the former
 * one's namespace number again, which it does unless another container
 * started in between. From another host or container the holder's process
 * cannot be seen, and neither can its start time on Windows; every instance
 * that holds a lock therefore keeps one `.<id>.alive` file in the
 * directory and refreshes its modification time every 5 seconds, and
 * such a lock is taken over once neither it nor its holder's `.alive`
 * file has been written for 30 seconds. Until then a `save` still
 * rejects. This relies on the two hosts' clocks agreeing to within that
 * span, and a holder whose event loop is blocked for longer than it can
 * lose its locks to a run on another host. `close()`, or the `delete` of
 * the last source held, removes the `.alive` file; a takeover removes the
 * former holder's.
 *
 * A lock file of a release up to 0.13.1 names only a PID and is never
 * refreshed. Its holder counts as gone when no process has the PID, or
 * when the process that has it started after the file was written; where
 * the start time cannot be read (Windows), a live PID still holds it.
 *
 * Best-effort by design, the same advisory posture the Python twin
 * documents: runs that take one stale lock over at the same moment
 * exclude each other through a `<lock-file>.takeover` file, but a release
 * that only writes a PID to the lock file does not take part in that.
 */
export class FilesystemCheckpointStore implements CheckpointStore {
  private readonly directory: string;
  private readonly id = crypto.randomUUID();
  /** source → lock file path, for every lock THIS instance holds. */
  private readonly locks = new Map<string, string>();
  /** source → the acquisition already in flight, so concurrent writes on
   * one instance await the same attempt instead of racing `locks` and
   * self-conflicting on their own half-taken lock. */
  private readonly pendingLocks = new Map<string, Promise<void>>();
  private heartbeat: ReturnType<typeof setInterval> | undefined;
  private heartbeatWrites: Promise<void> = Promise.resolve();

  constructor(directory: string) {
    this.directory = directory;
  }

  private async lockPath(source: string): Promise<string> {
    return (await this.pathFor(source)) + ".lock";
  }

  /**
   * Idempotent within an instance: a source already held here (the common
   * case — every write after a document's first goes through here again)
   * is a no-op. A lock file whose holder is alive — including a DIFFERENT
   * store instance in this process — is contention; one whose holder is
   * gone is a leftover and is taken over.
   */
  private async acquireLock(source: string): Promise<void> {
    const pending = this.pendingLocks.get(source);
    if (pending !== undefined) {
      return pending;
    }
    if (this.locks.has(source)) {
      return;
    }
    const acquisition = this.acquireLockNow(source).finally(() => {
      this.pendingLocks.delete(source);
      return this.stopHeartbeatWhenIdle();
    });
    this.pendingLocks.set(source, acquisition);
    return acquisition;
  }

  private async acquireLockNow(source: string): Promise<void> {
    const { mkdir } = await import("node:fs/promises");
    const { dirname } = await import("node:path");
    const lockPath = await this.lockPath(source);
    await mkdir(dirname(lockPath), { recursive: true });
    await this.startHeartbeat();
    const content = formatLockHolder({
      pid: process.pid,
      details: { ...(await describeOwnProcess()), id: this.id },
    });
    if (!(await createExclusively(lockPath, content))) {
      if (!(await inspectLock(lockPath)).holderGone) {
        throw new CheckpointLockedError(source);
      }
      await this.takeOverLock(source, lockPath, content);
    }
    this.locks.set(source, lockPath);
  }

  private async takeOverLock(source: string, lockPath: string, content: string): Promise<void> {
    const { rm } = await import("node:fs/promises");
    const takeoverPath = `${lockPath}.takeover`;
    if (!(await createExclusively(takeoverPath, ""))) {
      if (!lapsed(await modifiedMsOf(takeoverPath))) {
        throw new CheckpointLockedError(source);
      }
      await rm(takeoverPath, { force: true });
      if (!(await createExclusively(takeoverPath, ""))) {
        throw new CheckpointLockedError(source);
      }
    }
    try {
      const { exists, holderGone, holderHeartbeat } = await inspectLock(lockPath);
      if (!holderGone) {
        throw new CheckpointLockedError(source);
      }
      if (exists) {
        await writeAtomic(lockPath, new TextEncoder().encode(content));
      } else if (!(await createExclusively(lockPath, content))) {
        throw new CheckpointLockedError(source);
      }
      if (holderHeartbeat !== null) {
        await rm(holderHeartbeat, { force: true }).catch(() => {});
      }
    } finally {
      await rm(takeoverPath, { force: true }).catch(() => {});
    }
  }

  private startHeartbeat(): Promise<void> {
    if (this.heartbeat !== undefined) {
      return this.heartbeatWrites;
    }
    this.heartbeat = setInterval(() => {
      void this.refreshHeartbeat();
    }, LOCK_HEARTBEAT_INTERVAL_MS);
    this.heartbeat.unref();
    return this.refreshHeartbeat();
  }

  private refreshHeartbeat(): Promise<void> {
    this.heartbeatWrites = this.heartbeatWrites.then(async () => {
      const { utimes, writeFile } = await import("node:fs/promises");
      const path = await heartbeatPathOf(this.directory, this.id);
      const now = new Date();
      await utimes(path, now, now)
        .catch(() => writeFile(path, ""))
        .catch(() => {});
    });
    return this.heartbeatWrites;
  }

  private stopHeartbeatWhenIdle(): Promise<void> {
    if (this.heartbeat === undefined || this.locks.size > 0 || this.pendingLocks.size > 0) {
      return Promise.resolve();
    }
    clearInterval(this.heartbeat);
    this.heartbeat = undefined;
    this.heartbeatWrites = this.heartbeatWrites.then(async () => {
      const { rm } = await import("node:fs/promises");
      await rm(await heartbeatPathOf(this.directory, this.id), { force: true }).catch(() => {});
    });
    return this.heartbeatWrites;
  }

  private async releaseLock(source: string): Promise<void> {
    const lockPath = this.locks.get(source);
    if (lockPath === undefined) {
      return;
    }
    this.locks.delete(source);
    const { readFile, rm } = await import("node:fs/promises");
    try {
      let content: string;
      try {
        content = await readFile(lockPath, "utf-8");
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === "ENOENT") {
          return;
        }
        this.locks.set(source, lockPath);
        throw error;
      }
      if (parseLockHolder(content)?.details?.id === this.id) {
        await rm(lockPath, { force: true });
      }
    } finally {
      await this.stopHeartbeatWhenIdle();
    }
  }

  /**
   * The file `source` maps to — public so an operator can inspect or
   * remove one document's checkpoints by hand (the SDK has no `--force`
   * equivalent; deleting this file is the manual invalidation path).
   */
  async pathFor(source: string): Promise<string> {
    const { join } = await import("node:path");
    return join(this.directory, await checkpointFileName(source));
  }

  async load(source: string): Promise<Uint8Array | null> {
    const { readFile } = await import("node:fs/promises");
    try {
      return await readFile(await this.pathFor(source));
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") {
        return null;
      }
      throw error;
    }
  }

  async save(source: string, data: Uint8Array): Promise<void> {
    await this.acquireLock(source);
    await writeAtomic(await this.pathFor(source), data);
  }

  async delete(source: string): Promise<void> {
    const { access, rm } = await import("node:fs/promises");
    const path = await this.pathFor(source);
    if (!this.locks.has(source)) {
      try {
        await access(path);
      } catch {
        // Nothing saved for `source` — deleting an already-empty source
        // is not an error, and needs no lock (taking one here would also
        // create the directory a never-saved store must not create).
        return;
      }
      // A run that never saved (every chunk a cache hit) holds no lock —
      // deleting under another LIVE run's advisory lock would destroy
      // THAT run's checkpoint, so take the lock first; contention rejects
      // with CheckpointLockedError and leaves the holder's state alone.
      await this.acquireLock(source);
    }
    await rm(path, { force: true });
    await this.releaseLock(source);
  }

  /**
   * Release every advisory lock this instance still holds, without
   * touching the checkpoint files themselves — the explicit "this run is
   * done with these sources" signal. The OS releases the Python twin's
   * lock when the process dies; a Node lock file outlives an exit that
   * skipped this call — the next run takes it over once its holder is gone
   * (see the class doc).
   */
  async close(): Promise<void> {
    // A snapshot: releaseLock deletes from this.locks as the loop runs.
    for (const source of Array.from(this.locks.keys())) {
      await this.releaseLock(source);
    }
  }
}

/**
 * Best-effort model identity for the checkpoint fingerprint, prefixed with
 * the wrapper's class name so two providers exposing the same model string
 * (e.g. two different "llama3" backends) can never collide. Checked once
 * at `TaguruIngester` construction time so an ingester with an
 * unidentifiable model fails fast (`checkpoint_model_id` is then required)
 * rather than checkpointing under an unstable or degenerate key.
 *
 * Attribute names are the LangChain.js-idiomatic camelCase siblings of the
 * Python twin's `model`/`model_name`/`model_id`/`deployment_name` walk:
 * `model` is current on ChatOpenAI/ChatAnthropic/ChatOllama/
 * ChatBedrockConverse; `modelName` is still populated as a legacy alias on
 * ChatOpenAI/ChatVertexAI; `modelId`/`deploymentName` cover AWS/Azure-style
 * wrappers (AzureChatOpenAI itself inherits ChatOpenAI's `model`, so this
 * walk already resolves it without a fifth name).
 */
export function deriveModelIdentity(llm: BaseChatModel): string | null {
  const attrs = ["model", "modelName", "modelId", "deploymentName"] as const;
  for (const attr of attrs) {
    const value = (llm as unknown as Record<string, unknown>)[attr];
    if (typeof value === "string" && value !== "") {
      return `${llm.constructor.name}:${value}`;
    }
  }
  return null;
}

/**
 * The same compatibility inputs a source file's manifest entry would check,
 * minus anything that shapes only how many corrective turns a chunk takes
 * rather than the validity of an accepted output. Any field mismatch
 * (content edited, model/prompt/questions/fact_budget/structured_output/
 * lossy changed) treats the whole checkpoint file as absent — a settings
 * change can never silently reuse an incompatible cached chunk. Mirrors
 * src/extract.rs's `CheckpointFingerprint` (minus `max_output_tokens`,
 * which has no TypeScript equivalent, and `max_attempts`/`chunk_bytes`,
 * excluded for the same reason as the Rust/Python twins: a validated
 * output does not depend on retry budget, and a chunk-size change just
 * makes today's pieces hash differently — a safe cache miss, not a
 * correctness hazard).
 *
 * Field names are snake_case (matching the SDKs' wire-vocabulary
 * convention) and equal to their on-disk JSON keys.
 */
export interface CheckpointFingerprint {
  sha256: string;
  model: string;
  prompt_version: number;
  context: string;
  questions_n: number;
  no_passage: boolean;
  description: string;
  fact_budget: number;
  structured_output: string;
  lossy: boolean;
  /**
   * The fetched schema document's digest (`""` = no schema). A checkpoint
   * file written before this field existed defaults to `""` on load
   * (`fingerprintFromJson`) — matches a schema-less rerun, the same
   * "new field defaults to the value that changes today's behavior least"
   * precedent every other field here already sets. Mirrors
   * src/extract.rs's `CheckpointFingerprint.schema_digest`.
   */
  schema_digest: string;
  /**
   * `MECHANICAL_RULES_VERSION` when the pieces were accepted. A reused piece
   * skips the mechanical pass, so a piece accepted under fewer removal rules
   * must not be reused once more apply. A file written before this field
   * existed reads as `0`, which no current version equals: it is re-extracted
   * rather than reused. SDK-only — the CLI accepts this gap for itself
   * (ADR 0013 §5).
   */
  mechanical_rules: number;
}

function fingerprintFromJson(data: unknown): CheckpointFingerprint | null {
  if (typeof data !== "object" || data === null) {
    return null;
  }
  const raw = data as Record<string, unknown>;
  const { sha256, model, prompt_version, context, questions_n } = raw;
  const { no_passage, description, fact_budget, structured_output, lossy } = raw;
  const { schema_digest, mechanical_rules } = raw;
  if (
    typeof sha256 !== "string" ||
    typeof model !== "string" ||
    !Number.isInteger(prompt_version) ||
    typeof context !== "string" ||
    !Number.isInteger(questions_n) ||
    typeof no_passage !== "boolean" ||
    typeof description !== "string" ||
    !Number.isInteger(fact_budget) ||
    typeof structured_output !== "string" ||
    typeof lossy !== "boolean" ||
    (schema_digest !== undefined && typeof schema_digest !== "string") ||
    (mechanical_rules !== undefined && !Number.isInteger(mechanical_rules))
  ) {
    return null;
  }
  return {
    sha256,
    model,
    prompt_version: prompt_version as number,
    context,
    questions_n: questions_n as number,
    no_passage,
    description,
    fact_budget: fact_budget as number,
    structured_output,
    lossy,
    schema_digest: typeof schema_digest === "string" ? schema_digest : "",
    mechanical_rules: mechanical_rules === undefined ? 0 : (mechanical_rules as number),
  };
}

function fingerprintsEqual(a: CheckpointFingerprint, b: CheckpointFingerprint): boolean {
  return (
    a.sha256 === b.sha256 &&
    a.model === b.model &&
    a.prompt_version === b.prompt_version &&
    a.context === b.context &&
    a.questions_n === b.questions_n &&
    a.no_passage === b.no_passage &&
    a.description === b.description &&
    a.fact_budget === b.fact_budget &&
    a.structured_output === b.structured_output &&
    a.lossy === b.lossy &&
    a.schema_digest === b.schema_digest &&
    a.mechanical_rules === b.mechanical_rules
  );
}

/**
 * One durable piece of extraction work — a top-level chunk (TypeScript has
 * no length-ladder split rung yet, but the schema and the piece-hash keying
 * already anticipate one, exactly like the Rust/Python twins'
 * `CheckpointPiece` anticipated issue #179's amendment before #210
 * implemented it). Keyed by the piece's OWN content hash rather than
 * `chunk_index` alone, so a resumed run whose chunking differs from a
 * prior one never misattributes a piece's output to the wrong text.
 * `user`/`answer` are stored (not just `output`) so a reused piece can
 * still participate in Stage 2 cross-chunk correction exactly like a
 * freshly-extracted one — `correctCrossChunkIssues` rebuilds a chunk's own
 * conversation from these.
 */
export interface CheckpointPiece {
  /** The chunk's coordinates in ITS run, kept only for the same "chunk i/n"
   * reporting ChunkCompleted already carries — not part of the cache key. */
  chunk_index: number;
  output: ModelOutput;
  /** The exact user turn that produced `output`. */
  user: string;
  /** The model's own final accepted answer text. */
  answer: string;
  /** What the mechanical pass removed from `answer` (ADR 0013), so a reused
   * piece keeps its accounting. A checkpoint written before issue #1098 has
   * no such key and loads with none — right for it, too: its answer was
   * accepted under rules that removed nothing. */
  removed: Removal[];
}

function modelOutputFromJson(data: unknown): ModelOutput | null {
  if (typeof data !== "object" || data === null) {
    return null;
  }
  const raw = data as Record<string, unknown>;
  const { associations, aliases, questions } = raw;
  if (
    !Array.isArray(associations) ||
    !Array.isArray(aliases) ||
    !Array.isArray(questions) ||
    associations.some((item) => typeof item !== "object" || item === null) ||
    aliases.some((item) => typeof item !== "object" || item === null) ||
    questions.some((item) => typeof item !== "object" || item === null)
  ) {
    return null;
  }
  return {
    associations: associations as ModelOutput["associations"],
    aliases: aliases as ModelOutput["aliases"],
    questions: questions as ModelOutput["questions"],
  };
}

function checkpointPieceFromJson(data: unknown): CheckpointPiece | null {
  if (typeof data !== "object" || data === null) {
    return null;
  }
  const raw = data as Record<string, unknown>;
  const { chunk_index, output, user, answer } = raw;
  if (!Number.isInteger(chunk_index) || typeof user !== "string" || typeof answer !== "string") {
    return null;
  }
  const parsedOutput = modelOutputFromJson(output);
  if (parsedOutput === null) {
    return null;
  }
  // Only an absent key is a pre-#1098 piece; an explicit null is corrupt,
  // as the Python twin rules.
  const rawRemoved = "removed" in raw ? raw.removed : [];
  if (!Array.isArray(rawRemoved)) {
    return null;
  }
  const removed: Removal[] = [];
  for (const entry of rawRemoved) {
    const removal = removalFromJson(entry);
    if (removal === null) {
      return null;
    }
    removed.push(removal);
  }
  return { chunk_index: chunk_index as number, output: parsedOutput, user, answer, removed };
}

/**
 * One document's durable checkpoint state: the settings it was extracted
 * under, and every piece completed so far, keyed by content hash.
 * Serialized as one small JSON object, rewritten in full (`writeAtomic`)
 * after every new piece lands — small enough that a read-modify-write-
 * whole-file is simpler, and just as durable, as an append-only log.
 *
 * `pieces` is a `Map` rather than a plain object so a maliciously- or
 * accidentally-shaped on-disk file (e.g. a `"__proto__"` key) can never
 * touch anything but the map's own entries.
 */
export class DocumentCheckpoints {
  readonly fingerprint: CheckpointFingerprint;
  private readonly pieces: Map<string, CheckpointPiece>;
  /**
   * Set by the ingester when another run holds this source's advisory
   * lock (`CheckpointLockedError`): every later save is skipped for this
   * document — one warning, not one per chunk — and the cleanup that
   * runs once the source file lands leaves the OTHER run's on-disk
   * checkpoint alone.
   */
  lockedOut = false;

  private constructor(fingerprint: CheckpointFingerprint, pieces: Map<string, CheckpointPiece>) {
    this.fingerprint = fingerprint;
    this.pieces = pieces;
  }

  static empty(fingerprint: CheckpointFingerprint): DocumentCheckpoints {
    return new DocumentCheckpoints(fingerprint, new Map());
  }

  /**
   * Missing, unreadable, corrupt, or fingerprint-mismatched checkpoints all
   * degrade to "nothing cached" — never an error, and never a false reuse
   * of an incompatible output. A single parse failure anywhere in the file
   * (including one corrupted piece) invalidates the WHOLE file rather than
   * salvaging the pieces that happen to still parse, mirroring the Rust
   * twin's single-parse posture: a partially-trustworthy checkpoint file
   * is treated exactly like an absent one.
   */
  static fromBytes(
    data: Uint8Array | null,
    fingerprint: CheckpointFingerprint,
  ): DocumentCheckpoints {
    const parsed = DocumentCheckpoints.parse(data, fingerprint);
    return parsed ?? DocumentCheckpoints.empty(fingerprint);
  }

  private static parse(
    data: Uint8Array | null,
    fingerprint: CheckpointFingerprint,
  ): DocumentCheckpoints | null {
    if (data === null) {
      return null;
    }
    let raw: unknown;
    try {
      raw = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(data));
    } catch {
      return null;
    }
    if (typeof raw !== "object" || raw === null) {
      return null;
    }
    const container = raw as Record<string, unknown>;
    const loadedFingerprint = fingerprintFromJson(container.fingerprint);
    if (loadedFingerprint === null || !fingerprintsEqual(loadedFingerprint, fingerprint)) {
      return null;
    }
    const rawPieces = container.pieces;
    if (typeof rawPieces !== "object" || rawPieces === null || Array.isArray(rawPieces)) {
      return null;
    }
    const pieces = new Map<string, CheckpointPiece>();
    for (const [key, value] of Object.entries(rawPieces as Record<string, unknown>)) {
      const piece = checkpointPieceFromJson(value);
      if (piece === null) {
        return null;
      }
      pieces.set(key, piece);
    }
    return new DocumentCheckpoints(fingerprint, pieces);
  }

  toBytes(): Uint8Array {
    const payload = {
      fingerprint: this.fingerprint,
      pieces: Object.fromEntries(this.pieces),
    };
    return new TextEncoder().encode(JSON.stringify(payload));
  }

  lookup(pieceHash: string): CheckpointPiece | null {
    return this.pieces.get(pieceHash) ?? null;
  }

  record(pieceHash: string, piece: CheckpointPiece): void {
    this.pieces.set(pieceHash, piece);
  }
}
