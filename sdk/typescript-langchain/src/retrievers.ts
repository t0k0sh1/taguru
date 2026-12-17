/**
 * TaguruRetriever: the documented retrieval loop as a LangChain.js retriever.
 * The mechanical mirror of the Python `taguru_langchain.TaguruRetriever` —
 * see that module for the full design rationale (opaque cue, both lanes by
 * default, RRF merge, graph-only facts as Documents).
 *
 * The retriever addresses one `context_id`, several `context_ids`, or `group_ids`
 * (each `group` reaches every member `context`, nested children included).
 * Across several `contexts` the graph lane runs per `context` and interleaves by
 * per-`context` rank — the posture the server itself takes for passage scores —
 * and the text lane rides the server's own cross-`context` search.
 *
 * Every target is an id: `context_id`/`context_ids` take the `id` column of
 * `contexts.list()` (#964/#965/#967) and `group_ids` the `id` column of
 * `groups.list()` (#997); `taguru contexts --name NAME` / `taguru groups --name NAME`
 * look one up by name. Every Document's `context` metadata is a context id.
 */

import type { CallbackManagerForRetrieverRun } from "@langchain/core/callbacks/manager";
import { Document } from "@langchain/core/documents";
import { BaseRetriever, type BaseRetrieverInput } from "@langchain/core/retrievers";
import {
  NotFoundError,
  Taguru,
  citationKey,
  type Activation,
  type Annotation,
  type Citation,
  type GroupEntry,
  type Locator,
  type PassageHit,
} from "taguru";

const RRF_K = 60;

const rrf = (rank: number): number => 1.0 / (RRF_K + rank);

export interface TaguruRetrieverFields extends BaseRetrieverInput {
  /** One target `context` id (the `id` column of `contexts.list()`); name at least one of context_id/context_ids/group_ids. */
  context_id?: string;
  /** Several target `context` ids. Display names are not accepted (#965). */
  context_ids?: string[];
  /** `group` ids (the `id` column of `groups.list()`) — each searches every `context` it reaches, nested children included. Display names are not accepted (#997). */
  group_ids?: string[];
  client?: Taguru;
  base_url?: string;
  api_key?: string;
  timeout?: number;
  /**
   * How many Documents to return (default 8). Fixed at construction: unlike
   * the Python package — where LangChain forwards a per-call `k` kwarg
   * (`invoke(query, k=3)`) into `_get_relevant_documents` — LangChain JS gives
   * `_getRelevantDocuments` no per-call channel, so `k` can only be set here.
   */
  k?: number;
  include_graph?: boolean;
  include_text?: boolean;
  include_graph_only_facts?: boolean;
  activate_decay?: number;
  activate_limit?: number;
  text_limit?: number;
  resolve_limit?: number;
  dice_floor?: number;
  semantic_floor?: number;
}

/**
 * Folds one storey of fetched `group` rows into `members` and answers the
 * child `group` ids to fetch next — each id once, however many parents name
 * it (`seen` carries every id already asked for). A `null` entry is a
 * `group` that answered 404 (deleted): it contributes nothing, and the rest
 * of the walk still stands — one unresolvable `group` must not blank out
 * every other member.
 */
function nextStorey(
  entries: Array<GroupEntry | null>,
  seen: Set<string>,
  members: Set<string>,
): string[] {
  const children: string[] = [];
  for (const entry of entries) {
    if (entry === null) {
      continue;
    }
    for (const member of entry.context_ids) {
      members.add(member);
    }
    for (const child of entry.group_ids) {
      if (!seen.has(child)) {
        seen.add(child);
        children.push(child);
      }
    }
  }
  return children;
}

/**
 * Retrieve Documents from Taguru `contexts`, graph lane + text lane.
 *
 * Passage-backed hits carry `page_content` = the verbatim paragraph and
 * metadata `{context, source, paragraph, section, lane, annotations,
 * annotations_omitted, associations?, score?, lanes?}`. `annotations` are
 * readers' notes on the paragraph and on its whole source (newest first, at
 * most 10; `annotations_omitted` counts the rest), kept out of `page_content`
 * so it stays the verbatim paragraph. Graph facts with no stored passage still
 * become Documents (`page_content` = "subject label object", no annotations)
 * when `include_graph_only_facts` is on.
 */
export class TaguruRetriever extends BaseRetriever {
  static lc_name(): string {
    return "TaguruRetriever";
  }

  lc_namespace = ["taguru"];

  readonly context_id: string | undefined;
  readonly context_ids: string[] | undefined;
  readonly group_ids: string[] | undefined;
  readonly k: number;
  readonly include_graph: boolean;
  readonly include_text: boolean;
  readonly include_graph_only_facts: boolean;
  readonly activate_decay: number | undefined;
  readonly activate_limit: number;
  readonly text_limit: number;
  readonly resolve_limit: number;
  readonly dice_floor: number | undefined;
  readonly semantic_floor: number | undefined;

  private readonly client: Taguru;

  constructor(fields: TaguruRetrieverFields) {
    super(fields);
    this.client =
      fields.client ??
      new Taguru({
        base_url: fields.base_url,
        api_key: fields.api_key,
        timeout: fields.timeout,
      });
    this.context_id = fields.context_id;
    this.context_ids = fields.context_ids;
    this.group_ids = fields.group_ids;
    if (
      this.context_id === undefined &&
      (this.context_ids?.length ?? 0) === 0 &&
      (this.group_ids?.length ?? 0) === 0
    ) {
      throw new Error("name a target: context_id, context_ids, or group_ids");
    }
    this.k = fields.k ?? 8;
    this.include_graph = fields.include_graph ?? true;
    this.include_text = fields.include_text ?? true;
    this.include_graph_only_facts = fields.include_graph_only_facts ?? true;
    this.activate_decay = fields.activate_decay;
    this.activate_limit = fields.activate_limit ?? 20;
    this.text_limit = fields.text_limit ?? 5;
    this.resolve_limit = fields.resolve_limit ?? 5;
    this.dice_floor = fields.dice_floor;
    this.semantic_floor = fields.semantic_floor;
  }

  /** Whether retrieval spans several `contexts` (or a `group`'s worth). */
  private isCross(): boolean {
    return (this.context_ids?.length ?? 0) > 0 || (this.group_ids?.length ?? 0) > 0;
  }

  /**
   * Direct `contexts` (`context_id`, then `context_ids`) lead in declaration
   * order; `group`-resolved members follow in id order, overlaps deduped —
   * the server's own cross-search tie order. Targets are context ids, as
   * are the members group records hold. Mirrors the Python
   * `_direct_targets`/`_with_members` pair, so a `context_id` combined with
   * the cross fields is searched — and kept as the fallback when the group
   * walk fails — never dropped.
   *
   * `targets` feeds the graph lane, which runs per `context`. The text lane
   * takes `direct` and `groups` instead and lets the server expand the
   * groups: an expanded member list can exceed the server's 1000-id cap on
   * `context_ids` (one full group plus one direct id is enough), and a
   * refusal there would blank the lane, while `group_ids` resolution has no
   * member cap. `groups` keeps only the named groups that answered: a
   * deleted one would 404 the whole text search, and one whose read failed
   * contributed no members to the graph lane either.
   */
  private async resolveTargets(): Promise<{
    targets: string[];
    direct: string[];
    groups: string[];
  }> {
    const direct: string[] = [];
    if (this.context_id !== undefined) {
      direct.push(this.context_id);
    }
    for (const id of this.context_ids ?? []) {
      if (!direct.includes(id)) {
        direct.push(id);
      }
    }
    // Walk down from the named `groups`, one `groups.get` per `group`
    // reached (#1024), each storey fetched concurrently: only the rows this
    // search needs are read — never the whole directory, whose every row
    // costs the server a fingerprint — in as many round trips as the
    // nesting is deep (at most 3). A walk that fails partway keeps the
    // members already reached beside the direct targets — every sibling of
    // a failed `group` is still fetched and counted, so the outcome does
    // not hang on which fetch settled first — and with no direct target,
    // the failure is the caller's to hear, never an empty search that
    // looks complete.
    const members = new Set<string>();
    const groups: string[] = [];
    if ((this.group_ids?.length ?? 0) > 0) {
      let storey = [...new Set(this.group_ids)];
      const seen = new Set(storey);
      let root = true;
      try {
        while (storey.length > 0) {
          const fetching = storey;
          const settled = await Promise.allSettled(
            fetching.map(async (id) => {
              try {
                return await this.client.groups.get(id);
              } catch (error) {
                if (error instanceof NotFoundError) {
                  return null;
                }
                throw error;
              }
            }),
          );
          const entries: Array<GroupEntry | null> = [];
          let failure: { reason: unknown } | undefined;
          settled.forEach((outcome, index) => {
            if (outcome.status === "fulfilled") {
              entries.push(outcome.value);
              if (root && outcome.value !== null) {
                groups.push(fetching[index]!);
              }
            } else {
              failure ??= outcome;
            }
          });
          root = false;
          storey = nextStorey(entries, seen, members);
          if (failure !== undefined) {
            throw failure.reason;
          }
        }
      } catch (error) {
        if (direct.length === 0) {
          throw error;
        }
      }
    }
    const targets = [...direct];
    for (const id of [...members].sort()) {
      if (!targets.includes(id)) {
        targets.push(id);
      }
    }
    return { targets, direct, groups };
  }

  /** `target` is the context ID, which the Documents' metadata carries
   * too (matching the text lane's own `context_id` tags). */
  private async graphLane(target: string, query: string): Promise<Document[]> {
    const ctx = this.client.context(target);
    const candidates = await ctx.resolve(query, {
      dice_floor: this.dice_floor,
      semantic_floor: this.semantic_floor,
      limit: this.resolve_limit,
    });
    const origins: string[] = [];
    for (const candidate of candidates) {
      if (!origins.includes(candidate.name)) {
        origins.push(candidate.name);
      }
    }
    if (origins.length === 0) {
      return [];
    }
    const page = await ctx.activate(origins, {
      decay: this.activate_decay,
      limit: this.activate_limit,
    });
    const wanted = wantedCitations(page.matches);
    // Wrapped per-pair so a 404 on one citation resolves to null without
    // sifting real errors out of a mixed results list — any OTHER error
    // still propagates, exactly like the sequential loop this replaces did.
    const fetched = await Promise.all(
      wanted.map(async ([source, paragraph]) => {
        try {
          return await ctx.citePassage(source, paragraph);
        } catch (error) {
          if (!(error instanceof NotFoundError)) {
            throw error;
          }
          return null;
        }
      }),
    );
    const citations = new Map<string, Citation | null>();
    wanted.forEach(([source, paragraph], index) => {
      citations.set(citationKey(source, paragraph), fetched[index] ?? null);
    });
    return graphDocuments(page.matches, citations, this.include_graph_only_facts, target);
  }

  // No per-call `k` parameter: LangChain JS does not forward extra kwargs to
  // `_getRelevantDocuments` the way the Python framework does, so `this.k`
  // (set at construction) is authoritative. See the `k` field's note.
  async _getRelevantDocuments(
    query: string,
    _runManager?: CallbackManagerForRetrieverRun,
  ): Promise<Document[]> {
    if (!this.isCross()) {
      const target = this.context_id!;
      let graphDocs: Document[] = [];
      let graphFailed = false;
      let graphError: unknown;
      if (this.include_graph) {
        try {
          graphDocs = await this.graphLane(target, query);
        } catch (error) {
          // Isolated exactly like the cross-context branch isolates each
          // target's graph lane below: one lane failing must not blank
          // out whatever the other lane already found.
          graphFailed = true;
          graphError = error;
        }
      }
      let textHits: PassageHit[] = [];
      let textFailed = false;
      let textError: unknown;
      if (this.include_text) {
        try {
          const page = await this.client.context(target).searchPassages(query, {
            limit: this.text_limit,
          });
          textHits = page.hits;
        } catch (error) {
          textFailed = true;
          textError = error;
        }
      }
      // "Every ENABLED lane failed" — a disabled lane is not a healthy
      // one, so with a single lane enabled its failure alone must raise:
      // an empty result here would read as "nothing found" instead of
      // "retrieval is broken."
      const graphHealthy = this.include_graph && !graphFailed;
      const textHealthy = this.include_text && !textFailed;
      if ((graphFailed || textFailed) && !graphHealthy && !textHealthy) {
        throw graphFailed ? graphError : textError;
      }
      return mergeLanes(graphDocs, textHits, this.k, target);
    }

    const { targets, direct, groups } = await this.resolveTargets();
    let graphDocs: Document[] = [];
    let graphFailed = false;
    // Healthy means a graph request actually ran and answered: with no
    // target (only empty groups named) the lane did nothing, and must
    // not mask a text-lane failure as "nothing found".
    let graphAnswered = false;
    let graphError: unknown;
    if (this.include_graph) {
      // Each target's lane is an independent chain of round trips, and
      // completion order is irrelevant (interleave sorts by rank, then
      // target order) — run them concurrently. allSettled, not all: one
      // target erroring (a deleted context, a transient failure) should
      // not blank out the graph docs every other target already found.
      const settled = await Promise.allSettled(
        targets.map((target) => this.graphLane(target, query)),
      );
      graphDocs = interleave(
        settled.map((outcome) => (outcome.status === "fulfilled" ? outcome.value : [])),
      );
      // The lane failed only when EVERY target did: one healthy target
      // means its emptiness elsewhere is real.
      const rejected = settled.filter((outcome) => outcome.status === "rejected");
      graphAnswered = rejected.length < targets.length;
      if (targets.length > 0 && !graphAnswered) {
        graphFailed = true;
        graphError = rejected[0]!.reason;
      }
    }
    let textHits: PassageHit[] = [];
    let textFailed = false;
    let textError: unknown;
    // No direct id and no named group that answered leaves nothing for the
    // text lane to search: an empty lane, not a failed one (every named
    // group is gone, exactly as the graph lane then has no target).
    if (this.include_text && (direct.length > 0 || groups.length > 0)) {
      // The server's cross_targets validation rejects the WHOLE request
      // if even one named context is gone — without this isolation, a
      // single deleted direct target would silently discard the graph
      // lane's already-fetched results too (see the allSettled
      // isolation just above).
      try {
        const page = await this.client.searchPassages(query, {
          context_ids: direct.length > 0 ? direct : undefined,
          group_ids: groups.length > 0 ? groups : undefined,
          limit: this.text_limit,
        });
        textHits = page.hits;
      } catch (error) {
        textFailed = true;
        textError = error;
      }
    }
    // The single-target branch's rule, across targets: when every ENABLED
    // lane failed, raise — an empty result would read as "nothing found"
    // instead of "retrieval is broken."
    const graphHealthy = graphAnswered;
    const textHealthy = this.include_text && !textFailed;
    if ((graphFailed || textFailed) && !graphHealthy && !textHealthy) {
      throw graphFailed ? graphError : textError;
    }
    return mergeLanes(graphDocs, textHits, this.k);
  }
}

// -- lane assembly (mirrors the Python module's pure functions) -------------------

function wantedCitations(activations: Activation[]): Array<[string, number]> {
  const wanted: Array<[string, number]> = [];
  const seen = new Set<string>();
  for (const activation of activations) {
    for (const attribution of activation.association.attributions) {
      if (attribution.paragraph === null) {
        continue;
      }
      const key = citationKey(attribution.source_id, attribution.paragraph);
      if (!seen.has(key)) {
        seen.add(key);
        wanted.push([attribution.source_id, attribution.paragraph]);
      }
    }
  }
  return wanted;
}

interface AssociationMeta {
  subject: string;
  label: string;
  object: string;
  weight: number;
  strength: number;
  path: string[];
}

function associationMeta(activation: Activation): AssociationMeta {
  const association = activation.association;
  return {
    subject: association.subject,
    label: association.label,
    object: association.object,
    weight: association.weight,
    strength: activation.strength,
    path: [...activation.path],
  };
}

function graphDocuments(
  activations: Activation[],
  citations: Map<string, Citation | null>,
  includeGraphOnlyFacts: boolean,
  context: string,
): Document[] {
  const passageDocs = new Map<string, Document>();
  const ordered: Document[] = [];
  for (const activation of activations) {
    const association = activation.association;
    const located: Array<[string, number]> = [];
    for (const attribution of association.attributions) {
      if (attribution.paragraph === null) {
        continue;
      }
      const key = citationKey(attribution.source_id, attribution.paragraph);
      if (citations.get(key)) {
        located.push([attribution.source_id, attribution.paragraph]);
      }
    }
    if (located.length > 0) {
      for (const [source, paragraph] of located) {
        const key = citationKey(source, paragraph);
        const citation = citations.get(key)!;
        const existing = passageDocs.get(key);
        if (existing === undefined) {
          const document = new Document({
            pageContent: citation.text,
            metadata: {
              context,
              source,
              paragraph,
              section: citation.section,
              locator: locatorMeta(citation.locator),
              lane: "graph",
              ...annotationsMeta(citation.annotations, citation.annotations_omitted),
              associations: [associationMeta(activation)],
            },
          });
          passageDocs.set(key, document);
          ordered.push(document);
        } else {
          (existing.metadata["associations"] as AssociationMeta[]).push(
            associationMeta(activation),
          );
        }
      }
    } else if (includeGraphOnlyFacts) {
      // Real, retrievable knowledge with no verbatim excerpt to ground it in.
      const bestSource = association.attributions[0]?.source_id ?? null;
      ordered.push(
        new Document({
          pageContent: `${association.subject} ${association.label} ${association.object}`,
          metadata: {
            context,
            source: bestSource,
            paragraph: null,
            section: null,
            locator: null,
            lane: "graph",
            ...annotationsMeta(undefined, undefined),
            associations: [associationMeta(activation)],
          },
        }),
      );
    }
  }
  return ordered;
}

/**
 * Per-`context` rank interleaving — activation strengths are ordinal within
 * one call only, so ranks are the currency across `contexts` (the posture the
 * server's own cross-`context` passage merge takes).
 */
export function interleave(perTarget: Document[][]): Document[] {
  const indexed: Array<[number, number, Document]> = [];
  perTarget.forEach((documents, index) => {
    documents.forEach((document, rank) => {
      indexed.push([rank, index, document]);
    });
  });
  indexed.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  return indexed.map(([, , document]) => document);
}

/**
 * A cross-`context` hit names its `context_id`; a per-`context` hit inherits
 * the retriever's own target.
 */
function hitContext(hit: PassageHit, fallback: string | undefined): string | undefined {
  // `??`, not `||`: a hit explicitly tagged with a context — even an
  // empty-string one — must keep it rather than inherit the fallback.
  const tagged = (hit as { context_id?: string }).context_id;
  return tagged ?? fallback;
}

/** A typed locator (taguru ADR 0007 §7) as plain metadata — `kind` and
 * `value` — so a vector store can keep it; `null` when absent. A `table`
 * locator means the paragraph is a table's rows (ADR 0060). */
function locatorMeta(locator: Locator | null | undefined): { kind: string; value: string } | null {
  return locator == null ? null : { kind: locator.kind, value: locator.value };
}

/** One reader's note as Document metadata. */
interface AnnotationMeta {
  id: string;
  body: string;
  paragraph: number | null;
  author: string | null;
  stale: boolean;
  created_at: number;
}

/** Readers' notes (taguru ADR 0067) as plain metadata beside the text — never
 * inside `pageContent` — so a vector store can keep them. The wire leaves
 * both keys out when there are none; the metadata always carries them. */
function annotationsMeta(
  annotations: Annotation[] | undefined,
  omitted: number | undefined,
): { annotations: AnnotationMeta[]; annotations_omitted: number } {
  return {
    annotations: (annotations ?? []).map((annotation) => ({
      id: annotation.id,
      body: annotation.body,
      paragraph: annotation.paragraph ?? null,
      author: annotation.author ?? null,
      stale: annotation.stale,
      created_at: annotation.created_at,
    })),
    annotations_omitted: omitted ?? 0,
  };
}

function textDocument(hit: PassageHit, context: string | undefined): Document {
  const lanes: Record<string, { rank: number; score: number }> = {};
  if (hit.lanes.bm25 !== undefined) {
    lanes["bm25"] = { rank: hit.lanes.bm25.rank, score: hit.lanes.bm25.score };
  }
  if (hit.lanes.vector !== undefined) {
    lanes["vector"] = { rank: hit.lanes.vector.rank, score: hit.lanes.vector.score };
  }
  return new Document({
    pageContent: hit.text,
    metadata: {
      context: context ?? null,
      source: hit.source_id,
      paragraph: hit.paragraph,
      section: hit.section ?? null,
      locator: locatorMeta(hit.locator),
      lane: "text",
      ...annotationsMeta(hit.annotations, hit.annotations_omitted),
      score: hit.score,
      lanes,
    },
  });
}

function mergeLanes(
  graphDocs: Document[],
  textHits: PassageHit[],
  k: number,
  fallbackContext?: string,
): Document[] {
  const scored = new Map<string, { score: number; document: Document }>();

  const keyOf = (document: Document): string => {
    const context = (document.metadata["context"] as string | null | undefined) ?? "";
    if (document.metadata["paragraph"] !== null && document.metadata["paragraph"] !== undefined) {
      return `${context}\u0000${citationKey(document.metadata["source"] as string, document.metadata["paragraph"] as number)}`;
    }
    const associations = (document.metadata["associations"] as AssociationMeta[] | undefined) ?? [];
    const first = associations[0];
    return `fact\u0000${context}\u0000${first?.subject}\u0000${first?.label}\u0000${first?.object}`;
  };

  graphDocs.forEach((document, rank) => {
    const key = keyOf(document);
    const existing = scored.get(key);
    if (existing === undefined) {
      scored.set(key, { score: rrf(rank), document });
    } else {
      // Two graph docs can land on one key (e.g. the same graph-only
      // triple reached via different paths) — merge like the text lane
      // below does, never overwrite the better-ranked document.
      const merged = existing.document.metadata["associations"] as AssociationMeta[] | undefined;
      const extra = document.metadata["associations"] as AssociationMeta[] | undefined;
      if (merged !== undefined && extra !== undefined) {
        merged.push(...extra);
      }
      existing.score += rrf(rank);
    }
  });

  textHits.forEach((hit, rank) => {
    const context = hitContext(hit, fallbackContext);
    const key = `${context ?? ""}\u0000${citationKey(hit.source_id, hit.paragraph)}`;
    const existing = scored.get(key);
    if (existing === undefined) {
      scored.set(key, { score: rrf(rank), document: textDocument(hit, context) });
    } else {
      existing.document.metadata["lane"] = "graph+text";
      existing.document.metadata["score"] = hit.score;
      existing.document.metadata["lanes"] = textDocument(hit, context).metadata["lanes"];
      existing.score += rrf(rank);
    }
  });

  return [...scored.values()]
    .sort((a, b) => b.score - a.score)
    .slice(0, k)
    .map((entry) => entry.document);
}
