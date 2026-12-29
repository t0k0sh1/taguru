/**
 * The Taguru client. Mirrors the Python SDK surface exactly: identical
 * structure, vocabulary, arguments, and returns — method names differ only by
 * casing convention (search_passages ↔ searchPassages), data fields are the
 * wire's own snake_case in both languages.
 */

import { incompatibility, parseVersionBody, VERSION_PATH } from "./contract.js";
import {
  IncompatibleServerError,
  NotFoundError,
  ShardUnreachableError,
  TaguruError,
  TransportError,
} from "./errors.js";
import type {
  Activation,
  ActivationPage,
  AddAssociationsResult,
  AliasEntry,
  AliasPage,
  Annotation,
  AnnotationList,
  AssocOp,
  Association,
  BatchApplyResult,
  BudgetRequest,
  ChangesPage,
  Citation,
  CommunityPage,
  CompactOutcome,
  ConceptDescription,
  ContextMeta,
  ContextPage,
  CrossMatchCursor,
  CrossMatchPage,
  CrossPassagePage,
  DeleteAnnotationOutcome,
  DirectoryEntry,
  DriftAudit,
  EmbeddingsStatus,
  EvidencePackage,
  ExploreCursor,
  ExplorePage,
  GroupEntry,
  GroupPage,
  ImportResult,
  Issue,
  LabelPage,
  LocatorSpec,
  MatchCursor,
  MatchPage,
  OneOrMany,
  PassageHit,
  PassageLookup,
  PassagePage,
  PathsPage,
  PromoteOutcome,
  QuestionSpec,
  RefreshOutcome,
  RerankRequest,
  ResolveExplanation,
  RetractAssociationOutcome,
  RetractOutcome,
  RetrievalResult,
  SchemaAudit,
  SchemaDocument,
  SearchExplanation,
  SearchPlan,
  SectionSpec,
  SourcePage,
  StoredPassages,
  TieredResolution,
  Unreached,
  VocabularyAudit,
} from "./models.js";
import { citationKey, crossMatchCursor, matchCursor } from "./models.js";
import * as tracing from "./tracing.js";
import {
  DEFAULT_RETRIES,
  type RetryClass,
  backoffDelay,
  parseRetryAfter,
  shouldRetryStatus,
  shouldRetryTransport,
} from "./retry.js";
import {
  DEFAULT_BASE_URL,
  DEFAULT_TIMEOUT_SECS,
  ENV_TOKEN,
  ENV_URL,
  MAX_BATCH_BYTES,
  MAX_OPS_PER_REQUEST,
  batchAssociations,
  describeError,
  dropUndefined,
  encodeName,
  errorFromResponse,
  isPreConnectFailure,
  normalizeHeaders,
  normalizeImportOutcomes,
  requestTimeoutMillis,
  requireSeconds,
  sleep,
  sortedEntries,
  unwrapEnvelope,
  unwrapEnvelopeFull,
} from "./transport.js";

export interface TaguruOptions {
  /** Server base URL; defaults to $TAGURU_URL then http://127.0.0.1:8248. */
  base_url?: string;
  /**
   * Bearer token; defaults to $TAGURU_API_TOKEN (unset means the server runs
   * unauthenticated — dev mode).
   */
  api_key?: string;
  /**
   * Per-request budget in seconds. Matches the server's own default; raise
   * both together when the server calls an embedding provider. Fractions
   * count to the millisecond. `undefined` and `null` mean the default.
   * Zero, a negative value and NaN throw `RangeError`, and any other value
   * that is not a number throws `TypeError`. A value above 2,147,483
   * seconds (about 24.8 days), `Infinity` included, counts as 2,147,483.
   */
  timeout?: number;
  /** Additional attempts after the first, for retry-safe failures. */
  retries?: number;
  /** Extra headers sent on every request. */
  headers?: Record<string, string>;
  /** Injectable fetch (tests, non-Node runtimes). */
  fetch?: typeof fetch;
}

interface SendOptions {
  params?: Record<string, unknown>;
  jsonBody?: unknown;
  content?: string | Uint8Array;
  contentType?: string;
  retry?: RetryClass;
  retries?: number;
}

interface SentResponse {
  status: number;
  headers: Headers;
  text: string;
}

/** Client for one Taguru server. */
export class Taguru {
  readonly contexts: Contexts;
  readonly groups: Groups;

  private readonly baseUrl: string;
  private readonly apiKey: string | undefined;
  private readonly retries: number;
  private readonly timeoutMs: number;
  private readonly headers: Record<string, string>;
  private readonly fetchImpl: typeof fetch;
  // One-time compatibility preflight state (ADR 0005 §3.8, §6) — see
  // `ensureContract`. No constructor option to disable it: that would
  // be exactly the footgun ADR 0005 §5/§7 exist to remove.
  private contractChecked = false;
  // The in-flight probe every concurrent caller awaits, so a
  // `Promise.all` of several calls doesn't let all but the first skip
  // waiting for it — see `ensureContract`'s doc comment.
  private contractCheckPromise: Promise<void> | null = null;
  // Set only when the probe confirms a disjoint `http_contract` range.
  // A confirmed incompatibility must keep blocking every later call,
  // not just the ones racing the original probe — `contractChecked`
  // alone can't distinguish "confirmed fine" from "confirmed broken,"
  // so this is what `ensureContract` rethrows on every call after the
  // first.
  private contractError: IncompatibleServerError | null = null;

  constructor(options: TaguruOptions = {}) {
    const env = typeof process !== "undefined" ? process.env : undefined;
    // `||`, not `??`: an empty string (explicit "" or a blank env var) falls
    // through to the next source, matching the Python SDK's `base_url or env
    // or DEFAULT` — an unusable URL should never win over the default.
    this.baseUrl = (options.base_url || env?.[ENV_URL] || DEFAULT_BASE_URL).replace(/\/+$/, "");
    // Same `||` rationale: an explicit "" api_key (an unset secret in a
    // config template) must fall through to the env var, not silently
    // disable auth.
    this.apiKey = options.api_key || env?.[ENV_TOKEN];
    this.retries = options.retries ?? DEFAULT_RETRIES;
    this.timeoutMs = requestTimeoutMillis(options.timeout ?? DEFAULT_TIMEOUT_SECS);
    this.headers = normalizeHeaders(options.headers ?? {});
    if (this.apiKey) {
      this.headers["authorization"] = `Bearer ${this.apiKey}`;
    }
    this.fetchImpl = options.fetch ?? fetch;
    this.contexts = new Contexts(this);
    this.groups = new Groups(this);
  }

  // -- transport ---------------------------------------------------------

  /**
   * Confirm, once per client, that the server speaks an `http_contract`
   * version this SDK also speaks (ADR 0005 §3.8, §6) — before the first
   * real request, not after a confusing decode failure.
   *
   * Fails closed only on positive proof the two ranges share nothing
   * (see `contract.incompatibility`). Every absence of information is
   * fail-open: a 404 (any server predating this endpoint — pre-0.6
   * servers speak `http_contract: 1` in substance, and the first real
   * request is where such a pairing fails), a
   * non-JSON body, a missing/malformed `http_contract` key. `GET
   * /version` is auth-exempt and outside the rate limiter and
   * in-flight ceiling (`PROBE_EXEMPT` server-side), so this costs no
   * permit — only one small request, once, over the client's whole
   * lifetime.
   *
   * Every concurrent caller awaits the SAME in-flight probe (via
   * `contractCheckPromise`) rather than racing past it the moment one
   * of them marks the check "started": with a merely synchronous
   * `contractChecked` flag, a `Promise.all` of several calls on one
   * client would let every caller but the first skip waiting for the
   * probe entirely — reordering which request actually reaches the
   * network first, and letting a real incompatibility surface on only
   * one of them instead of all.
   *
   * `@internal` rather than `private`: `Context.exportStream` calls
   * this across the class boundary, the same reason `send`/`streamUrl`
   * are `@internal`-but-public.
   *
   * @internal
   */
  async ensureContract(): Promise<void> {
    if (this.contractChecked) {
      // A confirmed incompatibility keeps blocking every call after
      // the first, not just the ones that raced the original probe.
      if (this.contractError !== null) {
        throw this.contractError;
      }
      return;
    }
    this.contractCheckPromise ??= this.probeContract();
    await this.contractCheckPromise;
  }

  private async probeContract(): Promise<void> {
    try {
      let response: SentResponse;
      try {
        // `sendCore`, not `send`: `send` calls `ensureContract` first,
        // which would await `contractCheckPromise` — the very promise
        // this function's own execution IS, before it has settled.
        response = await this.sendCore("GET", VERSION_PATH, { retries: 0 });
      } catch (error) {
        // A transport failure means nothing was learned; leave
        // `contractChecked` false so the next call (once this
        // in-flight promise clears below) retries the probe.
        if (!(error instanceof TransportError)) {
          this.contractChecked = true;
        }
        return;
      }
      let payload: unknown;
      try {
        payload = JSON.parse(response.text);
      } catch {
        this.contractChecked = true;
        return;
      }
      const seen = parseVersionBody(payload);
      if (seen === null) {
        this.contractChecked = true;
        return;
      }
      const error = incompatibility(seen, this.baseUrl);
      this.contractChecked = true;
      if (error !== null) {
        this.contractError = error;
        throw error;
      }
    } finally {
      this.contractCheckPromise = null;
    }
  }

  /** @internal */
  async send(method: string, path: string, options: SendOptions = {}): Promise<SentResponse> {
    await this.ensureContract();
    return this.sendCore(method, path, options);
  }

  private async sendCore(
    method: string,
    path: string,
    options: SendOptions = {},
  ): Promise<SentResponse> {
    let url = this.baseUrl + path;
    if (options.params !== undefined) {
      const params = new URLSearchParams();
      for (const [key, value] of Object.entries(dropUndefined(options.params))) {
        params.set(key, String(value));
      }
      const query = params.toString();
      if (query) {
        url += `?${query}`;
      }
    }
    const headers: Record<string, string> = { ...this.headers };
    await tracing.injectHeaders(headers);
    let body: string | Uint8Array | undefined = options.content;
    if (options.jsonBody !== undefined) {
      body = JSON.stringify(options.jsonBody);
      headers["content-type"] = "application/json";
    } else if (options.content !== undefined && options.contentType !== undefined) {
      headers["content-type"] = options.contentType;
    }
    const retryClass = options.retry ?? "safe";
    const maxAttempts = (options.retries ?? this.retries) + 1;
    let attempt = 0;
    for (;;) {
      let response: Response;
      let bodyText: string;
      try {
        response = await this.fetchImpl(url, {
          method,
          headers,
          body: body as BodyInit | undefined,
          redirect: "manual",
          signal: AbortSignal.timeout(this.timeoutMs),
        });
      } catch (error) {
        // A pre-connect failure never reached the server; anything after
        // that is ambiguous (the request may have executed).
        const ambiguous = !isPreConnectFailure(error);
        attempt += 1;
        if (attempt < maxAttempts && shouldRetryTransport(ambiguous, retryClass)) {
          await sleep(backoffDelay(attempt - 1));
          continue;
        }
        throw new TransportError(describeError(error), { cause: error });
      }
      try {
        // Read inside the same budget: `AbortSignal.timeout` keeps running
        // through the body, and a drop mid-body rejects here too. Both
        // throw raw DOMException/TypeError, so they are wrapped like a
        // failed fetch — otherwise they would skip the retry policy, slip
        // past `catch (e instanceof TaguruError)`, and make the contract
        // probe record "checked" off a response it never read. The headers
        // already arrived, so the request reached the server: always
        // ambiguous, whatever code the failure carries.
        bodyText = await response.text();
      } catch (error) {
        attempt += 1;
        if (attempt < maxAttempts && shouldRetryTransport(true, retryClass)) {
          await sleep(backoffDelay(attempt - 1));
          continue;
        }
        throw new TransportError(describeError(error), { cause: error });
      }
      if (!response.ok || response.redirected) {
        attempt += 1;
        if (
          attempt < maxAttempts &&
          !response.redirected &&
          shouldRetryStatus(response.status, retryClass)
        ) {
          const delay = parseRetryAfter(response.headers.get("retry-after"));
          await sleep(delay ?? backoffDelay(attempt - 1));
          continue;
        }
        throw errorFromResponse(response, bodyText);
      }
      return { status: response.status, headers: response.headers, text: bodyText };
    }
  }

  /** @internal */
  async requestJson(method: string, path: string, options: SendOptions = {}): Promise<unknown> {
    const response = await this.send(method, path, options);
    return unwrapEnvelope(response.status, response.text);
  }

  /**
   * @internal `requestJson` plus the envelope's carriers beside `result` —
   * see `unwrapEnvelopeFull`.
   */
  async requestJsonFull(
    method: string,
    path: string,
    options: SendOptions = {},
  ): Promise<{
    result: unknown;
    issues: Issue[];
    schema_violations: number;
    unreached: Unreached[];
  }> {
    const response = await this.send(method, path, options);
    return unwrapEnvelopeFull(response.status, response.text);
  }

  /** @internal */
  streamUrl(path: string): {
    url: string;
    headers: Record<string, string>;
    fetchImpl: typeof fetch;
    timeoutMs: number;
  } {
    return {
      url: this.baseUrl + path,
      headers: { ...this.headers },
      fetchImpl: this.fetchImpl,
      timeoutMs: this.timeoutMs,
    };
  }

  // -- server-level operations -------------------------------------------

  /** Readiness probe: throws ServiceUnavailableError while degraded. */
  async health(): Promise<void> {
    await this.send("GET", "/health", { retries: 0 });
  }

  /** Liveness probe: succeeds as long as the process answers at all. */
  async live(): Promise<void> {
    await this.send("GET", "/live", { retries: 0 });
  }

  /** Prometheus exposition text (not the JSON envelope). */
  async metrics(): Promise<string> {
    return (await this.send("GET", "/metrics")).text;
  }

  /** The client protocol document (markdown) this server ships. */
  async protocol(): Promise<string> {
    return (await this.send("GET", "/protocol")).text;
  }

  /**
   * Persist every dirty `context` now; returns their names (admin role).
   *
   * Throws {@link ShardUnreachableError} when a `taguru router` answered 200
   * but could not reach some shards (the envelope's `unreached`): their dirty
   * `context`s were not flushed, so the returned names would look like a
   * complete flush. `status` is that 200 and `body` the `unreached` entries.
   */
  async flush(): Promise<string[]> {
    const response = await this.send("POST", "/flush");
    const { result, unreached } = unwrapEnvelopeFull(response.status, response.text);
    if (unreached.length > 0) {
      throw new ShardUnreachableError(
        `flush reached only part of the cluster: ${unreached.length} shard(s) unreachable`,
        { status: response.status, code: "shard_unreachable", body: unreached },
      );
    }
    return (result as unknown[]).map(String);
  }

  /**
   * Apply an NDJSON source stream (the format `export` produces). Each
   * record applies one source via retract-then-apply, so re-importing is
   * idempotent. `batches` is normalized to an array even for a single
   * source; `groups` carries one entry per `group` record the stream
   * restored.
   */
  async importBatches(data: string | Uint8Array): Promise<ImportResult> {
    const response = await this.send("POST", "/import", {
      content: data,
      contentType: "application/x-ndjson",
    });
    const { result, issues, schema_violations } = unwrapEnvelopeFull(
      response.status,
      response.text,
    );
    return normalizeImportOutcomes(result, issues, schema_violations);
  }

  /** Apply an NDJSON source file (see `importBatches`). */
  async importFile(path: string): Promise<ImportResult> {
    const { readFile } = await import("node:fs/promises");
    return this.importBatches(await readFile(path));
  }

  /**
   * Poll `live` then `health` until both pass or `timeout` elapses. Both
   * options are seconds. A `timeout` of zero or less probes once and
   * `Infinity` waits without limit; `interval` is the pause between probes,
   * cut to the time left, so the last probe starts once `timeout` has
   * elapsed.
   * A NaN `timeout` and a negative or NaN `interval` throw `RangeError`;
   * an option that is neither a number nor `undefined` or `null` throws
   * `TypeError`.
   */
  async waitUntilReady(options: { timeout?: number; interval?: number } = {}): Promise<void> {
    const timeout = options.timeout ?? 30.0;
    const interval = options.interval ?? 0.5;
    requireSeconds("timeout", timeout);
    requireSeconds("interval", interval);
    if (Number.isNaN(timeout)) {
      throw new RangeError("timeout must be a number of seconds, got NaN");
    }
    if (!(interval >= 0)) {
      throw new RangeError(`interval must be a non-negative number of seconds, got ${interval}`);
    }
    // Monotonic clock: a wall-clock jump (NTP step, sleep/resume) must not
    // fire the deadline early or defer it. Mirrors the Python SDK's
    // time.monotonic().
    const deadline = performance.now() + timeout * 1000;
    let lastError: TaguruError | null = null;
    for (;;) {
      try {
        await this.live();
        await this.health();
        return;
      } catch (error) {
        if (error instanceof IncompatibleServerError) {
          // Not a readiness fault waiting can fix — an SDK/server
          // pairing that shares no `http_contract` version stays
          // incompatible for as long as `timeout` gives it to retry,
          // so throw immediately instead of stalling every caller of
          // `waitUntilReady` for the full budget.
          throw error;
        }
        lastError = error instanceof TaguruError ? error : new TaguruError(describeError(error));
      }
      const remainingSecs = (deadline - performance.now()) / 1000;
      if (remainingSecs <= 0) {
        throw lastError ?? new TaguruError(`server not ready after ${timeout} seconds`);
      }
      await sleep(Math.min(interval, remainingSecs));
    }
  }

  /**
   * A handle bound to one `context` by its id — the `id` column of
   * `contexts.list()` / `contexts.create()` (no network call).
   */
  context(contextId: string): Context {
    return new Context(this, contextId);
  }

  // -- cross-`context` search ------------------------------------------------

  /**
   * Recall across several `contexts` at once, every match tagged. `context_ids`
   * takes context ids (never names, #965); each `group_ids` entry (a `group` id, #996) searches every `context` the `group`
   * reaches (nested children included), overlaps deduped. At least one of
   * the two must name something. Weights share one scale, so past the limit
   * the strongest |weight| survives exactly as within one `context`. `after`
   * resumes past the previous page's last match; `total` stays constant
   * across pages.
   */
  async recall(
    cue: string,
    options: {
      context_ids?: string[];
      group_ids?: string[];
      limit?: number;
      after?: CrossMatchCursor;
    } = {},
  ): Promise<CrossMatchPage> {
    const { result, unreached } = await this.requestJsonFull("POST", "/recall", {
      jsonBody: dropUndefined({
        context_ids: options.context_ids,
        group_ids: options.group_ids,
        cue,
        limit: options.limit,
        after: options.after ? crossMatchCursor(options.after) : undefined,
      }),
    });
    return { ...(result as Omit<CrossMatchPage, "unreached">), unreached };
  }

  /**
   * Exact-position query across several `contexts` at once, matches tagged;
   * the same target contract as `recall`. `subject_types`/`object_types`
   * further narrow by declared entity type (`is_a`-expanded) when a
   * target has an installed schema; a schema-free target answers empty
   * for a non-empty filter.
   */
  async query(
    options: {
      context_ids?: string[];
      group_ids?: string[];
      subject?: OneOrMany;
      label?: OneOrMany;
      object?: OneOrMany;
      subject_types?: OneOrMany;
      object_types?: OneOrMany;
      limit?: number;
      after?: CrossMatchCursor;
    } = {},
  ): Promise<CrossMatchPage> {
    const { result, unreached } = await this.requestJsonFull("POST", "/query", {
      jsonBody: dropUndefined({
        context_ids: options.context_ids,
        group_ids: options.group_ids,
        subject: options.subject,
        label: options.label,
        object: options.object,
        subject_types: options.subject_types,
        object_types: options.object_types,
        limit: options.limit,
        after: options.after ? crossMatchCursor(options.after) : undefined,
      }),
    });
    return { ...(result as Omit<CrossMatchPage, "unreached">), unreached };
  }

  /**
   * Paragraph search across several `contexts` at once, hits tagged. Passage
   * scores do NOT share a scale across `contexts` (BM25 statistics are
   * corpus-local), so the merged order is rank interleaving — every
   * `context`'s best hit first; `score` compares within one `context` only.
   * `semantic_floor` overrides every target's vector-lane cosine floor for
   * this call (it floors only that lane; BM25-only hits still return). The
   * page's `plan` names every `context` actually searched and each lane's
   * verdict there — see `SearchPlan`.
   */
  async searchPassages(
    query: string,
    options: {
      context_ids?: string[];
      group_ids?: string[];
      limit?: number;
      semantic_floor?: number;
      tags?: string[];
      since?: number;
      until?: number;
    } = {},
  ): Promise<CrossPassagePage> {
    const { result, unreached } = await this.requestJsonFull("POST", "/sources/search", {
      jsonBody: dropUndefined({
        context_ids: options.context_ids,
        group_ids: options.group_ids,
        query,
        limit: options.limit,
        semantic_floor: options.semantic_floor,
        tags: options.tags,
        since: options.since,
        until: options.until,
      }),
    });
    return { ...(result as Omit<CrossPassagePage, "unreached">), unreached };
  }

  /**
   * Release resources. The fetch-based transport holds no persistent state,
   * so this is a no-op kept for surface parity with the Python SDK.
   */
  close(): void {
    // no-op
  }
}

/** The `context` directory: directory-level CRUD. */
export class Contexts {
  constructor(private readonly client: Taguru) {}

  /**
   * One directory page, sorted by `(name, id)`.
   *
   * The keyset cursor is the last row shown: `after` its `name` and
   * `after_id` its `id` (names are not unique, so the id breaks ties).
   * `pinned` narrows to that pinned state; unlike the cursor, it counts
   * toward `total`.
   */
  async list(
    options: { limit?: number; after?: string; after_id?: string; pinned?: boolean } = {},
  ): Promise<ContextPage> {
    const { result, unreached } = await this.client.requestJsonFull("GET", "/contexts", {
      params: {
        limit: options.limit,
        after: options.after,
        after_id: options.after_id,
        pinned: options.pinned,
      },
    });
    return { ...(result as Omit<ContextPage, "unreached">), unreached };
  }

  /**
   * Walk every directory page transparently. Rows only: a router's
   * `unreached` report has no row to ride on, so a caller that must know
   * whether the walk was complete pages with `list` instead.
   */
  async *iter(
    options: { limit?: number; pinned?: boolean } = {},
  ): AsyncGenerator<DirectoryEntry, void, undefined> {
    let after: string | undefined;
    let afterId: string | undefined;
    for (;;) {
      const page = await this.list({
        limit: options.limit,
        after,
        after_id: afterId,
        pinned: options.pinned,
      });
      if (page.contexts.length === 0) {
        return;
      }
      yield* page.contexts;
      // A short page is not the last one: a concurrent delete can shorten
      // it while later rows remain, so page until an empty page.
      const last = page.contexts[page.contexts.length - 1]!;
      after = last.name;
      afterId = last.id;
    }
  }

  async get(contextId: string): Promise<DirectoryEntry> {
    const result = await this.client.requestJson("GET", `/contexts/${encodeName(contextId)}`);
    return result as DirectoryEntry;
  }

  async exists(contextId: string): Promise<boolean> {
    try {
      await this.get(contextId);
    } catch (error) {
      if (error instanceof NotFoundError) {
        return false;
      }
      throw error;
    }
    return true;
  }

  /**
   * Create a `context` and return its directory row — `id` included, the
   * value every other call addresses it by.
   *
   * `name` is a display string and NOT unique: creating a name again mints
   * a second, distinct `context`.
   */
  async create(
    name: string,
    options: {
      description?: string;
      pinned?: boolean;
      dice_floor?: number;
      semantic_floor?: number;
    } = {},
  ): Promise<DirectoryEntry> {
    const result = await this.client.requestJson("POST", "/contexts", {
      jsonBody: dropUndefined({
        name,
        description: options.description ?? "",
        pinned: options.pinned ?? false,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
      }),
      retry: "unsafe_on_ambiguous",
    });
    return result as DirectoryEntry;
  }

  /** Update metadata; an omitted field is left unchanged. */
  async update(
    contextId: string,
    options: {
      description?: string;
      pinned?: boolean;
      dice_floor?: number;
      semantic_floor?: number;
    } = {},
  ): Promise<ContextMeta> {
    const result = await this.client.requestJson("PATCH", `/contexts/${encodeName(contextId)}`, {
      jsonBody: dropUndefined({
        description: options.description,
        pinned: options.pinned,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
      }),
    });
    return result as ContextMeta;
  }

  /** Delete a `context`, files included (admin role). */
  async delete(contextId: string): Promise<boolean> {
    const result = await this.client.requestJson("DELETE", `/contexts/${encodeName(contextId)}`, {
      // A repeat delete 404s, so a phantom retry after an ambiguous
      // transport failure would surface as NotFoundError even though
      // the first delete already applied.
      retry: "unsafe_on_ambiguous",
    });
    return Boolean(result);
  }

  /**
   * Rename a `context` (admin role): a display-name change and nothing
   * else — the id, the files, and every path stay put. Names are not
   * unique, so `to` may already be in use.
   */
  async rename(contextId: string, to: string): Promise<boolean> {
    const result = await this.client.requestJson(
      "POST",
      `/contexts/${encodeName(contextId)}/rename`,
      {
        jsonBody: { to },
        retry: "unsafe_on_ambiguous",
      },
    );
    return Boolean(result);
  }
}

/**
 * The `group` directory: flat `context` bundles (many-to-many) that may nest
 * child `groups` — a shallow DAG, at most 3 storeys, never cyclic — as the
 * addressing unit cross-`context` search builds on.
 */
export class Groups {
  constructor(private readonly client: Taguru) {}

  /**
   * One directory page, ordered by `(name, id)`. The keyset cursor is the
   * last row shown: `after` its `name` and `after_id` its `id` (names are
   * not unique, so the id breaks ties).
   */
  async list(
    options: { limit?: number; after?: string; after_id?: string } = {},
  ): Promise<GroupPage> {
    const result = await this.client.requestJson("GET", "/groups", {
      params: { limit: options.limit, after: options.after, after_id: options.after_id },
    });
    return result as GroupPage;
  }

  /** Walk every directory page transparently. */
  async *iter(options: { limit?: number } = {}): AsyncGenerator<GroupEntry, void, undefined> {
    let after: string | undefined;
    let afterId: string | undefined;
    for (;;) {
      const page = await this.list({ limit: options.limit, after, after_id: afterId });
      if (page.groups.length === 0) {
        return;
      }
      yield* page.groups;
      // A short page is not the last one: a concurrent delete can shorten
      // it while later rows remain, so page until an empty page.
      const last = page.groups[page.groups.length - 1]!;
      after = last.name;
      afterId = last.id;
    }
  }

  async get(groupId: string): Promise<GroupEntry> {
    const result = await this.client.requestJson("GET", `/groups/${encodeName(groupId)}`);
    return result as GroupEntry;
  }

  async exists(groupId: string): Promise<boolean> {
    try {
      await this.get(groupId);
    } catch (error) {
      if (error instanceof NotFoundError) {
        return false;
      }
      throw error;
    }
    return true;
  }

  /**
   * Create a `group` and return its row — `id` included, which every other
   * `group` call takes. `name` is a label, not unique: creating a name again
   * makes a second `group`. Every listed member — a `context` (by id) or a
   * child `group` (each by id) — must already exist; a `group` and a `context`
   * may share the same name without conflict.
   *
   * `group_id` creates the `group` under that id (a canonical UUID) instead
   * of one the server mints. A create under an id that already stands
   * answers that row when the record is identical and throws
   * `ConflictError` when it differs — so the call converges on retry, and it
   * is how a create a router stopped partway is finished.
   */
  async create(
    name: string,
    options: {
      group_id?: string;
      description?: string;
      context_ids?: string[];
      group_ids?: string[];
    } = {},
  ): Promise<GroupEntry> {
    const result = await this.client.requestJson("POST", "/groups", {
      jsonBody: dropUndefined({
        name,
        id: options.group_id,
        description: options.description ?? "",
        context_ids: options.context_ids,
        group_ids: options.group_ids,
      }),
      // Under a caller's id a repeat converges, so an ambiguous failure
      // is safe to retry; a minted id is not.
      retry: options.group_id !== undefined ? "safe" : "unsafe_on_ambiguous",
    });
    return result as GroupEntry;
  }

  /**
   * Delta membership update (removals first); returns the updated row.
   * Removing a non-member is an idempotent no-op; only additions demand the
   * member exists. The result holds at most 1,000 member `contexts` and 1,000
   * child `groups` — past that, split into nested child `groups`.
   */
  async update(
    groupId: string,
    options: {
      description?: string;
      add_context_ids?: string[];
      remove_context_ids?: string[];
      add_group_ids?: string[];
      remove_group_ids?: string[];
    } = {},
  ): Promise<GroupEntry> {
    const result = await this.client.requestJson("PATCH", `/groups/${encodeName(groupId)}`, {
      jsonBody: dropUndefined({
        description: options.description,
        add_context_ids: options.add_context_ids,
        remove_context_ids: options.remove_context_ids,
        add_group_ids: options.add_group_ids,
        remove_group_ids: options.remove_group_ids,
      }),
    });
    return result as GroupEntry;
  }

  /** Delete the bundling only — member `contexts` and child `groups` stay. */
  async delete(groupId: string): Promise<boolean> {
    const result = await this.client.requestJson("DELETE", `/groups/${encodeName(groupId)}`, {
      // A repeat delete 404s, so a phantom retry after an ambiguous
      // transport failure would surface as NotFoundError even though
      // the first delete already applied.
      retry: "unsafe_on_ambiguous",
    });
    return Boolean(result);
  }

  /**
   * Rename a `group` (admin role): a display-name change and nothing else —
   * the id and every parent nesting it stay put. Names are not unique, so
   * `to` may already be in use.
   */
  async rename(groupId: string, to: string): Promise<boolean> {
    const result = await this.client.requestJson(
      "POST",
      `/groups/${encodeName(groupId)}/rename`,
      {
        jsonBody: { to },
        retry: "unsafe_on_ambiguous",
      },
    );
    return Boolean(result);
  }

  /**
   * The `group` as one import-stream record (a `group` JSON line);
   * `importBatches` restores it as a whole-record replace.
   */
  async export(groupId: string): Promise<string> {
    return (await this.client.send("GET", `/groups/${encodeName(groupId)}/export`)).text;
  }
}

/**
 * Operations bound to one `context`, named after the server's own vocabulary.
 * Method names mirror `GET /protocol` and the MCP tool names, so knowledge of
 * one surface transfers to the others.
 */
export class Context {
  readonly contextId: string;
  private readonly path: string;

  constructor(
    private readonly client: Taguru,
    contextId: string,
  ) {
    this.contextId = contextId;
    this.path = `/contexts/${encodeName(contextId)}`;
  }

  private async post(suffix: string, jsonBody?: unknown, retry?: RetryClass): Promise<unknown> {
    return this.client.requestJson("POST", this.path + suffix, { jsonBody, retry });
  }

  /** `post` plus the envelope's warn-mode carrier — see `unwrapEnvelopeFull`. */
  private async postFull(
    suffix: string,
    jsonBody?: unknown,
    retry?: RetryClass,
  ): Promise<{ result: unknown; issues: Issue[]; schema_violations: number }> {
    return this.client.requestJsonFull("POST", this.path + suffix, { jsonBody, retry });
  }

  // -- entry resolution ---------------------------------------------------

  /**
   * Concept candidates for a cue. Read `gloss` before adopting a
   * containment/fuzzy hit — never adopt a lookalike on score alone.
   */
  async resolve(
    cue: string,
    options: { dice_floor?: number; semantic_floor?: number; limit?: number } = {},
  ): Promise<TieredResolution[]> {
    const result = await this.post(
      "/resolve",
      dropUndefined({
        cue,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
        limit: options.limit,
      }),
    );
    return result as TieredResolution[];
  }

  /** Relation-label candidates for a cue. */
  async resolveLabel(
    cue: string,
    options: { dice_floor?: number; semantic_floor?: number; limit?: number } = {},
  ): Promise<TieredResolution[]> {
    const result = await this.post(
      "/resolve_label",
      dropUndefined({
        cue,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
        limit: options.limit,
      }),
    );
    return result as TieredResolution[];
  }

  /**
   * Why `expected` did (or didn't) resolve for `cue`, under the exact
   * overrides the questioned call used. A diagnosed miss is a 200 — read the
   * `verdict`, then the tier evidence beneath it.
   */
  async explainResolve(
    cue: string,
    expected: string,
    options: { dice_floor?: number; semantic_floor?: number; limit?: number } = {},
  ): Promise<ResolveExplanation> {
    const result = await this.post(
      "/resolve/explain",
      dropUndefined({
        cue,
        expected,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
        limit: options.limit,
      }),
    );
    return result as ResolveExplanation;
  }

  /** {@link explainResolve} for relation labels. */
  async explainResolveLabel(
    cue: string,
    expected: string,
    options: { dice_floor?: number; semantic_floor?: number; limit?: number } = {},
  ): Promise<ResolveExplanation> {
    const result = await this.post(
      "/resolve_label/explain",
      dropUndefined({
        cue,
        expected,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
        limit: options.limit,
      }),
    );
    return result as ResolveExplanation;
  }

  // -- graph reads ---------------------------------------------------------

  /**
   * Associations whose subject/object entry-matches the cue. `after`
   * resumes past the previous page's last match; `total` stays constant
   * across pages.
   *
   * `since`/`until` (epoch seconds, half-open `[since, until)`) window
   * the graph by assertion time: only facts an in-window-dated source
   * attests, weights re-derived from those attributions alone
   * (ADR 0011). `until` alone reads as-of.
   */
  async recall(
    cue: string,
    options: { limit?: number; after?: MatchCursor; since?: number; until?: number } = {},
  ): Promise<MatchPage> {
    const result = await this.post(
      "/recall",
      dropUndefined({
        cue,
        limit: options.limit,
        after: options.after ? matchCursor(options.after) : undefined,
        since: options.since,
        until: options.until,
      }),
    );
    return result as MatchPage;
  }

  /**
   * Exact-position query; each position takes one name or an OR-set.
   * `subject_types`/`object_types` further narrow by declared entity type
   * (`is_a`-expanded) when this `context` has an installed schema; a
   * schema-free `context` answers empty for a non-empty filter.
   *
   * `since`/`until` (epoch seconds, half-open `[since, until)`) window
   * the graph by assertion time: only facts an in-window-dated source
   * attests, weights re-derived from those attributions alone
   * (ADR 0011). `until` alone reads as-of.
   */
  async query(
    options: {
      subject?: OneOrMany;
      label?: OneOrMany;
      object?: OneOrMany;
      subject_types?: OneOrMany;
      object_types?: OneOrMany;
      limit?: number;
      after?: MatchCursor;
      since?: number;
      until?: number;
    } = {},
  ): Promise<MatchPage> {
    const result = await this.post(
      "/query",
      dropUndefined({
        subject: options.subject,
        label: options.label,
        object: options.object,
        subject_types: options.subject_types,
        object_types: options.object_types,
        limit: options.limit,
        after: options.after ? matchCursor(options.after) : undefined,
        since: options.since,
        until: options.until,
      }),
    );
    return result as MatchPage;
  }

  /** Label outline (counts per role); null for an unknown concept. */
  async describe(concept: string): Promise<ConceptDescription | null> {
    const result = await this.post("/describe", { concept });
    return (result ?? null) as ConceptDescription | null;
  }

  /**
   * Exhaustive hop-annotated walk (truncation keeps the nearest). `after`
   * resumes past the previous page's last recollection; `total` stays
   * constant across pages.
   *
   * `since`/`until` (epoch seconds, half-open `[since, until)`) window
   * the graph by assertion time: only facts an in-window-dated source
   * attests, weights re-derived from those attributions alone
   * (ADR 0011). `until` alone reads as-of.
   */
  async explore(
    origins: string | string[],
    options: {
      max_depth?: number;
      limit?: number;
      after?: ExploreCursor;
      since?: number;
      until?: number;
    } = {},
  ): Promise<ExplorePage> {
    const result = await this.post(
      "/explore",
      dropUndefined({
        origins: typeof origins === "string" ? [origins] : origins,
        max_depth: options.max_depth,
        limit: options.limit,
        after: options.after,
        since: options.since,
        until: options.until,
      }),
    );
    return result as ExplorePage;
  }

  /**
   * Every simple path from an origin to a target, shortest first. Each trail
   * carries the whole concept `path` plus its associations in walk order;
   * `capped` means enumeration hit the server's budget, so `total` is a
   * lower bound.
   */
  async paths(
    origins: string | string[],
    targets: string | string[],
    options: { max_depth?: number; limit?: number } = {},
  ): Promise<PathsPage> {
    const result = await this.post(
      "/paths",
      dropUndefined({
        origins: typeof origins === "string" ? [origins] : origins,
        targets: typeof targets === "string" ? [targets] : targets,
        max_depth: options.max_depth,
        limit: options.limit,
      }),
    );
    return result as PathsPage;
  }

  /**
   * One page of the change feed: content-change events after the opaque
   * cursor `since`. Omit `since` to start tailing — an empty page whose
   * `next` is the position to poll from, the bootstrap right after a full
   * sync. A lost position (server restart, delete-and-recreate, or falling
   * further behind than the feed retains) surfaces the server's 410
   * `stale_cursor` refusal: run a full resync, then tail again from a
   * fresh cursor.
   */
  async changes(options: { since?: string; limit?: number } = {}): Promise<ChangesPage> {
    const result = await this.client.requestJson("GET", `${this.path}/changes`, {
      params: { since: options.since, limit: options.limit },
    });
    return result as ChangesPage;
  }

  /**
   * Spreading activation from origins, strongest first.
   *
   * `since`/`until` (epoch seconds, half-open `[since, until)`) window
   * the graph by assertion time: only facts an in-window-dated source
   * attests, weights re-derived from those attributions alone
   * (ADR 0011). `until` alone reads as-of.
   */
  async activate(
    origins: string | string[],
    options: { decay?: number; limit?: number; since?: number; until?: number } = {},
  ): Promise<ActivationPage> {
    const result = await this.post(
      "/activate",
      dropUndefined({
        origins: typeof origins === "string" ? [origins] : origins,
        decay: options.decay,
        limit: options.limit,
        since: options.since,
        until: options.until,
      }),
    );
    return result as ActivationPage;
  }

  /**
   * Coverage audit: associations not reachable from the origins. `after`
   * resumes past the previous page's last match; `total` stays constant
   * across pages.
   */
  async unreachableFrom(
    origins: string | string[],
    options: { limit?: number; after?: MatchCursor } = {},
  ): Promise<MatchPage> {
    const result = await this.post(
      "/unreachable_from",
      dropUndefined({
        origins: typeof origins === "string" ? [origins] : origins,
        limit: options.limit,
        after: options.after ? matchCursor(options.after) : undefined,
      }),
    );
    return result as MatchPage;
  }

  /**
   * One page of the relation vocabulary (canonical labels only).
   *
   * `prefix` narrows to labels starting with that text; unlike
   * `after`, it counts toward `total`.
   */
  async listLabels(
    options: { limit?: number; after?: string; prefix?: string } = {},
  ): Promise<LabelPage> {
    const result = await this.client.requestJson("GET", `${this.path}/labels`, {
      params: { limit: options.limit, after: options.after, prefix: options.prefix },
    });
    return result as LabelPage;
  }

  async *iterLabels(
    options: { limit?: number; prefix?: string } = {},
  ): AsyncGenerator<string, void, undefined> {
    let after: string | undefined;
    for (;;) {
      const page = await this.listLabels({ limit: options.limit, after, prefix: options.prefix });
      if (page.labels.length === 0) {
        return;
      }
      yield* page.labels;
      // A short page is not the last one: a concurrent delete can shorten
      // it while later rows remain, so page until an empty page.
      after = page.labels[page.labels.length - 1]!;
    }
  }

  /**
   * The `context`'s schema document (ADR 0009 §5) — the entity types
   * and relation domain/range constraints `POST
   * /contexts/{name}/schema/audit`, `taguru extract --schema`, and
   * both LangChain ingesters read.
   *
   * Rejects with `NotFoundError` when the `context` has no schema
   * installed (or does not exist) — the same 404 `listLabels`/friends
   * already give.
   */
  async getSchema(): Promise<SchemaDocument> {
    const result = await this.client.requestJson("GET", `${this.path}/schema`);
    return result as SchemaDocument;
  }

  /**
   * Install (or replace) the `context`'s schema document; returns it as
   * installed (ADR 0009 §5). Refuses (400) a document whose `relations`
   * declare the reserved `schema:type` label, and refuses to install over
   * a persisted label alias resolving to it — rename the alias first
   * (§6.3). Installing changes what `strict` refuses from this point on;
   * dry-run a candidate with `validateSchema` before flipping.
   */
  async putSchema(document: SchemaDocument): Promise<SchemaDocument> {
    const result = await this.client.requestJson("PUT", `${this.path}/schema`, {
      jsonBody: document,
    });
    return result as SchemaDocument;
  }

  /**
   * Judge every live association against the installed document (ADR 0009
   * §10) — the pre-existing violations `strict` can never surface on its
   * own, since a write entrance only judges a write as it happens.
   * Candidates for review, not verdicts; nothing is auto-fixed. `after`
   * resumes past the previous page's last violation; `total` stays
   * constant across pages. Throws NotFoundError when the `context` has no
   * schema installed (404 `no_schema`).
   */
  async auditSchema(
    options: { limit?: number; after?: MatchCursor } = {},
  ): Promise<SchemaAudit> {
    const result = await this.post(
      "/schema/audit",
      dropUndefined({ limit: options.limit, after: options.after }),
    );
    return result as SchemaAudit;
  }

  /**
   * The same judgment as `auditSchema`, but over a PROPOSED document that
   * is never persisted — the pre-flight to run before a `strict` flip
   * (ADR 0009 §10). Works identically whether the `context` already has a
   * schema or none at all.
   */
  async validateSchema(
    document: SchemaDocument,
    options: { limit?: number; after?: MatchCursor } = {},
  ): Promise<SchemaAudit> {
    const result = await this.post(
      "/schema/validate",
      dropUndefined({ document, limit: options.limit, after: options.after }),
    );
    return result as SchemaAudit;
  }

  // -- graph writes ---------------------------------------------------------

  /**
   * Assert a batch of associations.
   *
   * Returns the applied count plus, for a `context` whose schema runs in
   * `warn` mode, the schema violations the write raised anyway (ADR 0009
   * §8.3) — check `result.issues` where a `strict` `context` would have
   * thrown. Weight ACCUMULATES on re-assertion, so this call is never
   * blindly retried after an ambiguous transport failure. Server cap:
   * 10,000 per request (use `addAssociationsBatched` to send it in batches).
   */
  async addAssociations(associations: AssocOp[]): Promise<AddAssociationsResult> {
    const { result, issues, schema_violations } = await this.postFull(
      "/associations",
      associations,
      "unsafe_on_ambiguous",
    );
    return { applied: Number(result), issues, schema_violations };
  }

  /**
   * `addAssociations` in batches, for arbitrarily many associations.
   * Batches are independent requests: a failure mid-way leaves earlier
   * batches applied (that is why this is a separate, opt-in method).
   * `issues`/`schema_violations` aggregate every batch's warn-mode carrier,
   * in batch order.
   */
  async addAssociationsBatched(
    associations: AssocOp[],
    options: { batch_size?: number; max_batch_bytes?: number } = {},
  ): Promise<BatchApplyResult> {
    const batchSize = options.batch_size ?? MAX_OPS_PER_REQUEST;
    const maxBatchBytes = options.max_batch_bytes ?? MAX_BATCH_BYTES;
    let applied = 0;
    let batches = 0;
    const issues: Issue[] = [];
    let schemaViolations = 0;
    for (const batch of batchAssociations(associations, batchSize, maxBatchBytes)) {
      const outcome = await this.addAssociations(batch);
      applied += outcome.applied;
      issues.push(...outcome.issues);
      schemaViolations += outcome.schema_violations;
      batches += 1;
    }
    return { applied, batches, issues, schema_violations: schemaViolations };
  }

  /**
   * Withdraw one (subject, label, object) association outright. Every
   * source's contribution to that one edge goes — where `retractSource`
   * withdraws a whole document's. Names resolve through aliases;
   * `retracted: false` means the triple named no live edge and nothing
   * changed. The surgical correction for a fact that should never have been
   * asserted; a fact that is merely CONTESTED wants a negative-weight
   * assertion instead. Never blindly retried after an ambiguous transport
   * failure: a repeat of an APPLIED retract answers `retracted: false`,
   * reporting "nothing changed" for a call that did change the graph.
   */
  async retractAssociation(
    subject: string,
    label: string,
    object: string,
  ): Promise<RetractAssociationOutcome> {
    const result = await this.post(
      "/associations/retract",
      { subject, label, object },
      "unsafe_on_ambiguous",
    );
    return result as RetractAssociationOutcome;
  }

  // -- passages / sources ----------------------------------------------------

  /**
   * Register source-id → full-text passages (replaces per source). Store the
   * document as-is: the server splits paragraphs on blank lines.
   * `questions`/`sections` attach per-paragraph doc2query questions and
   * section labels. `locators` attaches typed citation locators (ADR 0007
   * §7 — a page/slide/sheet/table position), independent of `sections`:
   * unlike a section, a locator does not extend to the next paragraph.
   */
  async storePassages(
    passages: Record<string, string>,
    options: {
      questions?: Record<string, QuestionSpec[]>;
      sections?: Record<string, SectionSpec[]>;
      locators?: Record<string, LocatorSpec[]>;
      tags?: Record<string, string[]>;
      dates?: Record<string, number>;
    } = {},
  ): Promise<StoredPassages> {
    const body: Record<string, unknown> = { passages };
    if (options.questions !== undefined) {
      body["questions"] = options.questions;
    }
    if (options.sections !== undefined) {
      body["sections"] = options.sections;
    }
    if (options.locators !== undefined) {
      body["locators"] = options.locators;
    }
    if (options.tags !== undefined) {
      body["tags"] = options.tags;
    }
    if (options.dates !== undefined) {
      body["dates"] = options.dates;
    }
    const result = await this.post("/sources", body);
    return result as StoredPassages;
  }

  /** Fetch whole passages by source id. */
  async lookupPassages(sourceIds: string[]): Promise<PassageLookup> {
    const result = await this.post("/sources/lookup", { source_ids: sourceIds });
    return result as PassageLookup;
  }

  /**
   * Paragraph search (BM25 fused with embeddings where configured). Phrase
   * the query as an answer, not a question — a plausible declarative sentence
   * lands nearer the text you hope to find. `semantic_floor` overrides the
   * vector lane's cosine floor for this call — over the `context` setting,
   * over the server default (it floors only that lane; BM25-only hits still
   * return). `tags` (any-of) and the half-open `[since, until)` epoch-second
   * window over each source's `date ?? stored_at` pre-filter which sources
   * may answer, before either lane runs — a source without the respective
   * metadata never matches, and the plan's `filter` block reports how many
   * sources were eligible. The page's `plan` says whether the semantic lane
   * actually ran — and why not, when it did not — see `SearchPlan`.
   */
  async searchPassages(
    query: string,
    options: {
      limit?: number;
      semantic_floor?: number;
      tags?: string[];
      since?: number;
      until?: number;
    } = {},
  ): Promise<PassagePage> {
    const result = await this.post(
      "/sources/search",
      dropUndefined({
        query,
        limit: options.limit,
        semantic_floor: options.semantic_floor,
        tags: options.tags,
        since: options.since,
        until: options.until,
      }),
    );
    return result as PassagePage;
  }

  /**
   * Global search over this `context`'s community-summary artifact (built
   * offline by `taguru communities`) — corpus-overview questions passage
   * search answers poorly. Hits are ranked LLM summaries of densely
   * connected concept clusters, each with its hierarchy level, member
   * concepts, and sizes; the page's `stale` flag means the source graph
   * moved since derivation. `derived_id` is the artifact `context`'s id when it
   * was built with `--into` (default: the id derived from this `context`'s
   * own). A missing
   * artifact throws with the build command in the message — it is not an
   * empty result.
   */
  async searchCommunities(
    query: string,
    options: { limit?: number; semantic_floor?: number; derived_id?: string } = {},
  ): Promise<CommunityPage> {
    const result = await this.post(
      "/communities/search",
      dropUndefined({
        query,
        limit: options.limit,
        semantic_floor: options.semantic_floor,
        derived_id: options.derived_id,
      }),
    );
    return result as CommunityPage;
  }

  /**
   * Community detection on the live graph (NDJSON text: a header line,
   * then one line per community, leaves first). Compute-heavy
   * (heavy-ops gated) — most callers want `searchCommunities` instead,
   * which serves a pre-built summary artifact. This is the derivation
   * half `taguru communities` itself orchestrates.
   */
  async analyzeCommunities(): Promise<string> {
    return (await this.client.send("GET", `${this.path}/communities`)).text;
  }

  /**
   * Why `sourceId` did (or didn't) surface for `query`. Omit `paragraph` to
   * explain the source's best showing; name one (0-based) to interrogate it.
   * Pass the `semantic_floor` — and the `tags`/`since`/`until` filter — of
   * the search call being explained, or the explanation accounts for a call
   * nobody made (a source the filter excludes verdicts `filtered_out`). A
   * diagnosed miss is a 200 — read the `verdict`, then the lane evidence.
   */
  async explainSearchPassages(
    query: string,
    sourceId: string,
    options: {
      paragraph?: number;
      limit?: number;
      semantic_floor?: number;
      tags?: string[];
      since?: number;
      until?: number;
    } = {},
  ): Promise<SearchExplanation> {
    const result = await this.post(
      "/sources/search/explain",
      dropUndefined({
        query,
        source_id: sourceId,
        paragraph: options.paragraph,
        limit: options.limit,
        semantic_floor: options.semantic_floor,
        tags: options.tags,
        since: options.since,
        until: options.until,
      }),
    );
    return result as SearchExplanation;
  }

  /**
   * Withdraw one source's contributions (diff sync before re-ingest).
   * `dry_run: true` previews the same `{associations_touched,
   * passage_removed}` with nothing written. Full erasure — the withdrawn
   * bytes physically off disk — is retract, then `compact`. A real retract
   * is never blindly retried after an ambiguous transport failure: a repeat
   * of an APPLIED one answers zero touched and nothing removed. A dry run
   * writes nothing, so its repeat previews the same and stays safe.
   */
  async retractSource(
    sourceId: string,
    options: { dry_run?: boolean } = {},
  ): Promise<RetractOutcome> {
    const result = await this.client.requestJson("POST", `${this.path}/sources/retract`, {
      params: { dry_run: options.dry_run ? true : undefined },
      jsonBody: { source_id: sourceId },
      retry: options.dry_run ? "safe" : "unsafe_on_ambiguous",
    });
    return result as RetractOutcome;
  }

  async listSources(
    options: { limit?: number; after?: string; prefix?: string } = {},
  ): Promise<SourcePage> {
    const result = await this.client.requestJson("GET", `${this.path}/sources`, {
      params: { limit: options.limit, after: options.after, prefix: options.prefix },
    });
    return result as SourcePage;
  }

  async *iterSources(
    options: { limit?: number; prefix?: string } = {},
  ): AsyncGenerator<string, void, undefined> {
    let after: string | undefined;
    for (;;) {
      const page = await this.listSources({ limit: options.limit, after, prefix: options.prefix });
      if (page.entries.length === 0) {
        return;
      }
      for (const entry of page.entries) {
        yield entry.id;
      }
      // A short page is not the last one: a concurrent delete can shorten
      // it while later rows remain, so page until an empty page.
      after = page.entries[page.entries.length - 1]!.id;
    }
  }

  /** One verbatim paragraph by source id and paragraph locator. */
  async citePassage(sourceId: string, paragraph: number): Promise<Citation> {
    const result = await this.post("/citations", { source_id: sourceId, paragraph });
    return result as Citation;
  }

  // -- annotations -------------------------------------------------------------

  /**
   * Leave a note on a stored source without changing it (#1208).
   *
   * `paragraph` (0-based) pins the note to one paragraph; without it the note
   * covers the whole source. Citations, search hits, lookups, `retrieve` and
   * `assembleEvidence` show the note beside the text, and it reads back
   * `stale: true` once that text changes. Notes cannot be edited: delete one
   * and write another. Never blindly retried after an ambiguous transport
   * failure: there is no idempotency key, so a repeat would leave the note
   * twice.
   */
  async annotatePassage(
    sourceId: string,
    body: string,
    options: { paragraph?: number } = {},
  ): Promise<Annotation> {
    const result = await this.post(
      "/annotations",
      { source_id: sourceId, paragraph: options.paragraph, body },
      "unsafe_on_ambiguous",
    );
    return result as Annotation;
  }

  /** Every note on one source, paragraph and whole-source alike, oldest first. */
  async listAnnotations(sourceId: string): Promise<AnnotationList> {
    const result = await this.client.requestJson("GET", `${this.path}/annotations`, {
      params: { source_id: sourceId },
    });
    return result as AnnotationList;
  }

  /**
   * Delete one note by id; `deleted: false` means no note had that id. Never
   * blindly retried after an ambiguous transport failure: a repeat of an
   * applied delete answers `deleted: false`.
   */
  async deleteAnnotation(annotationId: string): Promise<DeleteAnnotationOutcome> {
    const result = await this.post(
      "/annotations/delete",
      { annotation_id: annotationId },
      "unsafe_on_ambiguous",
    );
    return result as DeleteAnnotationOutcome;
  }

  // -- aliases -----------------------------------------------------------------

  /**
   * One alias page; the cursor spans both namespaces (concepts first), so
   * `after` takes "concept:<alias>" or "label:<alias>".
   *
   * `prefix` narrows to aliases (either namespace) starting with that
   * text; unlike `after`, it counts toward `total`.
   */
  async getAliases(
    options: { limit?: number; after?: string; prefix?: string } = {},
  ): Promise<AliasPage> {
    const result = await this.client.requestJson("GET", `${this.path}/aliases`, {
      params: { limit: options.limit, after: options.after, prefix: options.prefix },
    });
    return result as AliasPage;
  }

  /** Walk both alias namespaces as a flat stream of entries. */
  async *iterAliases(
    options: { limit?: number; prefix?: string } = {},
  ): AsyncGenerator<AliasEntry, void, undefined> {
    let after: string | undefined;
    for (;;) {
      const page = await this.getAliases({ limit: options.limit, after, prefix: options.prefix });
      const count = Object.keys(page.concepts).length + Object.keys(page.labels).length;
      if (count === 0) {
        return;
      }
      let last = after;
      // The server's cursor tracks a BTreeMap<String, String> byte order;
      // plain `Object.entries` would instead sort integer-like keys ("2",
      // "10") numerically ahead of string keys, desyncing `last` from what
      // the server considers "past" and skipping or repeating aliases.
      for (const [alias, canonical] of sortedEntries(page.concepts)) {
        yield { namespace: "concept", alias, canonical };
        last = `concept:${alias}`;
      }
      for (const [alias, canonical] of sortedEntries(page.labels)) {
        yield { namespace: "label", alias, canonical };
        last = `label:${alias}`;
      }
      // A short page is not the last one: a concurrent delete can shorten
      // it while later rows remain, so page until an empty page.
      after = last;
    }
  }

  /**
   * Register alias → canonical spellings; returns the applied count. Aliases
   * are entry-only: results always carry the canonical spelling.
   * Re-registering an identical pair succeeds as a no-op (verified against
   * the server), so this call is retry-safe.
   */
  async addAliases(
    options: { concepts?: Record<string, string>; labels?: Record<string, string> } = {},
  ): Promise<number> {
    const result = await this.post("/aliases", {
      concepts: options.concepts ?? {},
      labels: options.labels ?? {},
    });
    return Number(result);
  }

  /** Withdraw alias spellings (canonical names are refused). */
  async removeAliases(
    options: { concepts?: string[]; labels?: string[] } = {},
  ): Promise<number> {
    const result = await this.client.requestJson("DELETE", `${this.path}/aliases`, {
      jsonBody: { concepts: options.concepts ?? [], labels: options.labels ?? [] },
    });
    return Number(result);
  }

  // -- maintenance ---------------------------------------------------------------

  /** Spelling/synonym fork candidates — candidates, not verdicts. */
  async auditVocabulary(
    options: { dice_floor?: number; cosine_floor?: number } = {},
  ): Promise<VocabularyAudit> {
    const result = await this.post(
      "/vocabulary/audit",
      dropUndefined({ dice_floor: options.dice_floor, cosine_floor: options.cosine_floor }),
    );
    return result as VocabularyAudit;
  }

  /**
   * Graph-vs-archive drift audit: unsourced weight (worst-first,
   * paginated) and dead-canonical aliases, always; vocabulary fork
   * candidates too when `include_twins` is set.
   *
   * `after` resumes past the previous page's last unsourced match;
   * `total` stays constant across pages.
   */
  async auditDrift(
    options: {
      unsourced_floor?: number;
      limit?: number;
      after?: MatchCursor;
      include_twins?: boolean;
      dice_floor?: number;
      cosine_floor?: number;
    } = {},
  ): Promise<DriftAudit> {
    const result = await this.post(
      "/drift/audit",
      dropUndefined({
        unsourced_floor: options.unsourced_floor,
        limit: options.limit,
        after: options.after ? matchCursor(options.after) : undefined,
        include_twins: options.include_twins ?? false,
        dice_floor: options.dice_floor,
        cosine_floor: options.cosine_floor,
      }),
    );
    return result as DriftAudit;
  }

  /**
   * Merge / contradiction / staleness candidates (ADR 0012). `checks`
   * (required, non-empty) selects which checks run; every candidate carries a
   * `fingerprint` over its own evidence — judge once per fingerprint,
   * reuse the judgment until it moves. Candidates, never verdicts:
   * apply through ordinary writes. Served as parsed JSON in the
   * endpoint's own shape.
   *
   * Each section is its ranked first `limit` candidates beside its exact
   * `total`. `after` walks EVERY candidate of a check instead: give the
   * check `""` to start, then the `fingerprint` of the last candidate
   * received, until `total` candidates are held. A walked check answers
   * in ascending fingerprint order, not ranked.
   */
  async auditConsolidation(
    checks: string[],
    options: {
      limit?: number;
      after?: { merge?: string; contradiction?: string; staleness?: string };
      evidence_cap?: number;
      dice_floor?: number;
      cosine_floor?: number;
      floor_secs?: number;
    } = {},
  ): Promise<Record<string, unknown>> {
    const result = await this.post(
      "/consolidation/audit",
      dropUndefined({
        checks,
        limit: options.limit,
        after: options.after,
        evidence_cap: options.evidence_cap,
        dice_floor: options.dice_floor,
        cosine_floor: options.cosine_floor,
        floor_secs: options.floor_secs,
      }),
    );
    return result as Record<string, unknown>;
  }

  /**
   * Re-embed new/changed glosses (diff-only, idempotent). Throws
   * EmbeddingUnavailableError (501) when the server has no provider
   * configured.
   */
  async refreshEmbeddings(): Promise<RefreshOutcome> {
    const result = await this.post("/embeddings/refresh");
    return result as RefreshOutcome;
  }

  /**
   * The embedding identity: the provider configured now beside the
   * (model, width) each vector sidecar was actually built with.
   * `provider_model` is `null` when embeddings are off; a missing lane
   * means nothing of that kind has been embedded yet (the two models
   * disagreeing means a refresh is needed).
   */
  async embeddingsStatus(): Promise<EmbeddingsStatus> {
    const result = await this.client.requestJson("GET", `${this.path}/embeddings`);
    return result as EmbeddingsStatus;
  }

  /**
   * Rebuild the image without dead records (admin role). Check
   * `image_persisted` before trusting `bytes_after` — see `CompactOutcome`
   * for its two `false` meanings.
   */
  async compact(): Promise<CompactOutcome> {
    const result = (await this.post("/compact")) as Omit<
      CompactOutcome,
      "passages_compacted" | "image_persisted"
    > &
      Partial<Pick<CompactOutcome, "passages_compacted" | "image_persisted">>;
    return {
      ...result,
      // A server predating the fields omits both; see `CompactOutcome`.
      passages_compacted: result.passages_compacted ?? false,
      image_persisted: result.image_persisted ?? true,
    };
  }

  // -- promotion -----------------------------------------------------------------

  /**
   * Move named scratch sources whole into the established `context`
   * `into` (ADR 0018) — the export/import round trip in one call,
   * without re-extraction. `into` is the destination's id (the `id` of
   * its directory row), not its name (#965).
   *
   * Each source moves whole (passage, date, tags, only its own share
   * of every edge's weight); source ids survive, and applying is
   * per-source retract-then-apply — re-promoting is idempotent. `into`
   * must already exist (never created here). A named source missing
   * from this (scratch) `context` refuses the WHOLE request.
   * `options.audit` omitted means `true`: after a real apply, the
   * destination gets the default consolidation audit (all three
   * checks) riding back as candidates, never applied.
   * `options.dry_run: true` previews the same `batches` shape and
   * writes nothing.
   */
  async promote(
    into: string,
    sourceIds: string[],
    options: { audit?: boolean; dry_run?: boolean } = {},
  ): Promise<PromoteOutcome> {
    const result = await this.client.requestJson("POST", `${this.path}/promote`, {
      params: { dry_run: options.dry_run ? true : undefined },
      jsonBody: dropUndefined({ into, source_ids: sourceIds, audit: options.audit }),
    });
    return result as PromoteOutcome;
  }

  // -- export ------------------------------------------------------------------------

  /** The `context` as an import source stream (NDJSON text). */
  async export(): Promise<string> {
    return (await this.client.send("GET", `${this.path}/export`)).text;
  }

  /**
   * Stream the export body without buffering it whole (no retry).
   *
   * The timeout is re-armed on every read from the body, not held once against the whole
   * download — a large export must not be cut off just because it runs
   * longer than one request's timeout budget as long as bytes keep arriving.
   */
  async *exportStream(): AsyncGenerator<Uint8Array, void, undefined> {
    // The one call site that reaches the network without going through
    // `send` (ADR 0005 §3.8) — a source-stream export can be a client's only
    // call, so the compatibility preflight has to run here explicitly
    // too. `streamUrl` is synchronous, so it can't hide this itself.
    await this.client.ensureContract();
    const { url, headers, fetchImpl, timeoutMs } = this.client.streamUrl(`${this.path}/export`);
    await tracing.injectHeaders(headers);
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const arm = (): void => {
      clearTimeout(timer);
      timer = setTimeout(
        () => controller.abort(new DOMException("This operation was aborted", "TimeoutError")),
        timeoutMs,
      );
    };
    try {
      arm();
      const response = await fetchImpl(url, {
        method: "GET",
        headers,
        redirect: "manual",
        signal: controller.signal,
      });
      if (!response.ok || response.redirected) {
        throw errorFromResponse(response, await response.text());
      }
      if (response.body === null) {
        return;
      }
      const reader = response.body.getReader();
      // Whether the body ended or failed on its own. Leaving the loop any
      // other way is the consumer abandoning the stream (a `break`, a
      // `return`, or a throw out of its `for await` body).
      let settled = false;
      try {
        for (;;) {
          let chunk: ReadableStreamReadResult<Uint8Array>;
          try {
            chunk = await reader.read();
          } catch (error) {
            settled = true;
            throw error;
          }
          // Stop the clock the instant a chunk lands, before handing
          // control to the consumer via yield — otherwise the timer
          // armed for this read keeps running through however long the
          // consumer takes to come back for the next one (writing the
          // chunk to disk, say), charging that time against a budget
          // meant only for the network wait.
          clearTimeout(timer);
          if (chunk.done) {
            settled = true;
            return;
          }
          yield chunk.value;
          arm();
        }
      } finally {
        if (!settled) {
          // An abandoned body left unread keeps its connection open
          // until the server finishes sending into a buffer no one reads;
          // cancelling releases the connection now.
          await reader.cancel();
        }
        reader.releaseLock();
      }
    } catch (error) {
      // Bypasses `sendCore` (see above), so it must wrap connection
      // failures in TransportError itself — a caller catching TaguruError
      // must not miss a failed connect or a mid-stream connection drop.
      if (error instanceof TaguruError) {
        throw error;
      }
      throw new TransportError(describeError(error), { cause: error });
    } finally {
      clearTimeout(timer);
    }
  }

  /**
   * Stream the export straight to a file, atomically.
   *
   * Written to a sibling temp file and renamed into place, so a failed or
   * interrupted export never leaves a truncated file at `path`.
   */
  async exportToFile(path: string): Promise<void> {
    const { open, rename, unlink } = await import("node:fs/promises");
    const { dirname, basename, join } = await import("node:path");
    const { randomUUID } = await import("node:crypto");
    const tmpPath = join(dirname(path), `.${basename(path)}.${randomUUID()}.tmp`);
    const handle = await open(tmpPath, "w");
    try {
      try {
        for await (const chunk of this.exportStream()) {
          await handle.write(chunk);
        }
      } finally {
        await handle.close();
      }
    } catch (error) {
      await unlink(tmpPath).catch(() => {});
      throw error;
    }
    await rename(tmpPath, path);
  }

  // -- evidence assembly ---------------------------------------------------------------

  /**
   * Server-side evidence assembly (#216, ADR 0006): the same five lanes
   * `retrieve` composes client-side — resolve, query (only when `labels`
   * pins the facets), activate, search passages, and optionally search
   * community summaries — fused, deduplicated, and selected within an
   * explicit byte/token/item budget in one round trip.
   *
   * Unlike `retrieve`, this is opt-in per call and never mutates default
   * behavior: omitting `budget`/`rerank` still returns a deterministic
   * package under the server's own defaults (40 items / 65536 bytes / 4000
   * tokens), and a configured reranker that fails degrades to that same
   * deterministic order rather than throwing — see
   * `EvidencePackage.plan.reranker`.
   */
  async assembleEvidence(
    origins: OneOrMany,
    options: {
      labels?: OneOrMany;
      dice_floor?: number;
      semantic_floor?: number;
      resolve_limit?: number;
      activate_decay?: number;
      activate_limit?: number;
      text_fallback_query?: string;
      search_limit?: number;
      include_communities?: boolean;
      budget?: BudgetRequest;
      rerank?: RerankRequest;
    } = {},
  ): Promise<EvidencePackage> {
    const result = await this.post(
      "/evidence",
      dropUndefined({
        origins: typeof origins === "string" ? [origins] : origins,
        labels:
          options.labels === undefined
            ? undefined
            : typeof options.labels === "string"
              ? [options.labels]
              : options.labels,
        dice_floor: options.dice_floor,
        semantic_floor: options.semantic_floor,
        resolve_limit: options.resolve_limit,
        activate_decay: options.activate_decay,
        activate_limit: options.activate_limit,
        text_fallback_query: options.text_fallback_query,
        search_limit: options.search_limit,
        include_communities: options.include_communities,
        budget: options.budget,
        rerank: options.rerank,
      }),
    );
    return result as EvidencePackage;
  }

  // -- high-level retrieval loop -------------------------------------------------------

  /**
   * The documented retrieval loop as one call: resolve each cue →
   * (describe) → activate (and `query` when `labels` pins the facets) →
   * batch citations for every located attribution → optional text-lane
   * fallback.
   *
   * The cues must already be extracted entity names — decomposing a question,
   * judging lookalikes, and phrasing a declarative `text_fallback_query` are
   * the calling LLM's job. Every resolve candidate (gloss included) is
   * returned so an auto-picked anchor is never hidden.
   */
  async retrieve(
    origins: string | string[],
    options: {
      labels?: OneOrMany;
      dice_floor?: number;
      semantic_floor?: number;
      resolve_limit?: number;
      auto_pick?: boolean;
      activate_decay?: number;
      activate_limit?: number;
      describe_first?: boolean;
      fetch_citations?: boolean;
      text_fallback_query?: string;
      text_fallback_only_if_empty?: boolean;
      search_limit?: number;
    } = {},
  ): Promise<RetrievalResult> {
    const cues = typeof origins === "string" ? [origins] : [...origins];
    const autoPick = options.auto_pick ?? true;
    const describeFirst = options.describe_first ?? true;
    const fetchCitations = options.fetch_citations ?? true;
    const onlyIfEmpty = options.text_fallback_only_if_empty ?? true;

    return tracing.span(tracing.ROOT_SPAN, async (root) => {
      root.count(tracing.ATTR_ORIGIN_COUNT, cues.length);
      const resolved: Record<string, TieredResolution[]> = {};
      const anchors: string[] = [];
      await tracing.span(tracing.SPAN_RESOLVE, async () => {
        // Each cue's resolve is independent — fetch them concurrently, then
        // fold in cue order so `resolved`/`anchors` stay deterministic.
        const perCue = await Promise.all(
          cues.map((cue) =>
            this.resolve(cue, {
              dice_floor: options.dice_floor,
              semantic_floor: options.semantic_floor,
              limit: options.resolve_limit,
            }),
          ),
        );
        cues.forEach((cue, index) => {
          const candidates = perCue[index]!;
          resolved[cue] = candidates;
          const picked = autoPick ? candidates[0]?.name : cue;
          if (picked !== undefined && !anchors.includes(picked)) {
            anchors.push(picked);
          }
        });
      });
      root.count(tracing.ATTR_ANCHOR_COUNT, anchors.length);

      const outline: Record<string, ConceptDescription | null> = {};
      let activations: Activation[] = [];
      const associations: Association[] = [];
      const seenTriples = new Set<string>();
      const tripleKey = (a: Association) => `${a.subject}\u0000${a.label}\u0000${a.object}`;
      if (anchors.length > 0) {
        if (describeFirst) {
          await tracing.span(tracing.SPAN_DESCRIBE, async () => {
            const described = await Promise.all(anchors.map((anchor) => this.describe(anchor)));
            anchors.forEach((anchor, index) => {
              outline[anchor] = described[index] ?? null;
            });
          });
        } else {
          root.skip("describe_disabled");
        }

        if (options.labels !== undefined) {
          await tracing.span(tracing.SPAN_QUERY, async () => {
            const matched = await this.query({ subject: anchors, label: options.labels });
            for (const match of matched.matches) {
              const key = tripleKey(match);
              if (!seenTriples.has(key)) {
                seenTriples.add(key);
                associations.push(match);
              }
            }
          });
        } else {
          root.skip("labels_absent");
        }

        await tracing.span(tracing.SPAN_ACTIVATE, async () => {
          const page = await this.activate(anchors, {
            decay: options.activate_decay,
            limit: options.activate_limit,
          });
          activations = page.matches;
          for (const activation of activations) {
            const key = tripleKey(activation.association);
            if (!seenTriples.has(key)) {
              seenTriples.add(key);
              associations.push(activation.association);
            }
          }
        });
      } else {
        root.skip("no_anchors");
      }
      root.count(tracing.ATTR_ASSOCIATION_COUNT, associations.length);
      root.count(tracing.ATTR_ACTIVATION_COUNT, activations.length);

      const citations = new Map<string, Citation>();
      if (fetchCitations) {
        await tracing.span(tracing.SPAN_CITATIONS, async (citationsSpan) => {
          const wanted: Array<[string, number]> = [];
          const wantedKeys = new Set<string>();
          for (const association of associations) {
            for (const attribution of association.attributions) {
              if (attribution.paragraph === null) {
                continue;
              }
              const key = citationKey(attribution.source_id, attribution.paragraph);
              if (!wantedKeys.has(key)) {
                wantedKeys.add(key);
                wanted.push([attribution.source_id, attribution.paragraph]);
              }
            }
          }
          let missing = 0;
          // Each citation is its own round trip with per-item error
          // handling — fetch them concurrently instead of serially.
          const fetched = await Promise.all(
            wanted.map(async ([source, paragraph]) => {
              try {
                return [
                  citationKey(source, paragraph),
                  await this.citePassage(source, paragraph),
                ] as const;
              } catch (error) {
                // The locator points at a passage that was never stored (or
                // was retracted) — the graph fact itself still stands.
                if (!(error instanceof NotFoundError)) {
                  throw error;
                }
                missing += 1;
                return null;
              }
            }),
          );
          for (const entry of fetched) {
            if (entry !== null) {
              citations.set(entry[0], entry[1]);
            }
          }
          citationsSpan.citationMissing(missing);
        });
      } else {
        root.skip("citations_disabled");
      }
      root.count(tracing.ATTR_CITATION_RETURNED, citations.size);

      let passage_hits: PassageHit[] = [];
      let search_plan: SearchPlan | undefined;
      if (
        options.text_fallback_query !== undefined &&
        (!onlyIfEmpty || associations.length === 0)
      ) {
        root.flag(tracing.ATTR_FALLBACK_RAN, true);
        await tracing.span(tracing.SPAN_PASSAGE_FALLBACK, async () => {
          const page = await this.searchPassages(options.text_fallback_query as string, {
            limit: options.search_limit,
          });
          passage_hits = page.hits;
          search_plan = page.plan;
        });
      } else {
        root.flag(tracing.ATTR_FALLBACK_RAN, false);
        root.skip(
          options.text_fallback_query === undefined
            ? "fallback_not_requested"
            : "fallback_suppressed",
        );
      }
      root.count(tracing.ATTR_PASSAGE_HIT_COUNT, passage_hits.length);

      return {
        resolved,
        outline,
        associations,
        activations,
        citations,
        passage_hits,
        search_plan,
      };
    });
  }
}
