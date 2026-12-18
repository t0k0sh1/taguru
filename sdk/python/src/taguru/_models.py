"""Response models, mirroring the server's wire shapes field-for-field.

All models are frozen dataclasses decoded tolerantly (unknown fields are
ignored — the protocol promises additive-only evolution; absent optional
fields are omitted on the wire, not null, and decode to ``None``).

Weight semantics worth knowing: ``Association.weight`` is the per-assertion
average (sum/count); each ``Attribution.weight`` inside it is that source's
raw cumulative sum.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

__all__ = [
    "Activation",
    "ActivationPage",
    "AddAssociationsResult",
    "AliasEntry",
    "AliasPage",
    "Annotation",
    "AnnotationList",
    "Association",
    "Attribution",
    "AuditAliases",
    "AuditNames",
    "BatchApplyResult",
    "Bm25Explain",
    "BudgetLimits",
    "BudgetUsage",
    "ChangeEvent",
    "ChangesPage",
    "Citation",
    "CitationEntry",
    "CitationRef",
    "CommunityHit",
    "CommunityHitMember",
    "CommunityPage",
    "CommunityRevisions",
    "CompactOutcome",
    "ConceptDescription",
    "ContextMeta",
    "ContextPage",
    "ContextRevision",
    "ContextStats",
    "ContextUsage",
    "Corroboration",
    "CrossAssociation",
    "CrossMatchPage",
    "CrossPassageHit",
    "CrossPassagePage",
    "DeleteAnnotationOutcome",
    "DirectoryEntry",
    "DriftAudit",
    "EmbeddingsGlossesStatus",
    "EmbeddingsPassagesStatus",
    "EmbeddingsStatus",
    "EvidenceItem",
    "EvidenceLanesPlan",
    "EvidencePackage",
    "EvidencePlan",
    "ExplorePage",
    "FilterPlan",
    "GroupEntry",
    "GroupImportOutcome",
    "GroupPage",
    "ImportOutcome",
    "ImportResult",
    "Issue",
    "LabelPage",
    "LabelUsage",
    "LaneEvidence",
    "LanePlan",
    "LaneRank",
    "LexicalExplain",
    "Locator",
    "MatchPage",
    "MatchPlan",
    "NearestGloss",
    "NearestResolution",
    "NearestSpellings",
    "OmittedCandidate",
    "PassageHit",
    "PassageLanes",
    "PassageLookup",
    "PassagePage",
    "PathsPage",
    "PromoteOutcome",
    "RankingExplain",
    "Recollection",
    "RefreshBreakdown",
    "RefreshOutcome",
    "RelationDef",
    "RerankerPlan",
    "ResolveExplanation",
    "ResolveRanking",
    "RetractAssociationOutcome",
    "RetractOutcome",
    "RetrievalResult",
    "SchemaAudit",
    "SchemaDocument",
    "SchemaImportOutcome",
    "SchemaViolation",
    "SearchContextPlan",
    "SearchExplanation",
    "SearchLanesPlan",
    "SearchPlan",
    "SelectionPlan",
    "SemanticExplain",
    "SourceEntry",
    "SourcePage",
    "StoredPassages",
    "TermContribution",
    "TieredResolution",
    "Trail",
    "TwinPair",
    "TypeDef",
    "Unreached",
    "UnsourcedEdge",
    "VectorExplain",
    "VocabularyAudit",
]


@dataclass(slots=True, frozen=True)
class LabelUsage:
    label: str
    count: int


@dataclass(slots=True, frozen=True)
class ContextStats:
    associations: int
    concepts: int
    labels: int
    sources: int
    footprint_bytes: int
    dead_edges: int
    dead_attributions: int
    arena_slack: int
    unsourced_edges: int
    unsourced_weight: float
    top_concepts: list[LabelUsage]
    label_sample: list[str]


@dataclass(slots=True, frozen=True)
class ContextUsage:
    reads: int
    empty_reads: int
    writes: int
    last_read_epoch: int
    last_write_epoch: int


@dataclass(slots=True, frozen=True)
class ContextMeta:
    description: str
    pinned: bool
    dice_floor: float | None = None
    semantic_floor: float | None = None


@dataclass(slots=True, frozen=True)
class ContextRevision:
    """Change counters a retrieval cache keys on: graph writes, passage
    writes, and config/embedding changes count independently, so a
    consumer watches only the lanes it depends on. Compare for equality
    only, and re-check after a server restart."""

    graph: int
    passages: int
    config: int


@dataclass(slots=True, frozen=True)
class DirectoryEntry:
    """One ``context`` directory row. ``id`` is the server-minted UUID every
    path takes; ``name`` is the display name — free-form and not unique."""

    id: str
    name: str
    description: str
    pinned: bool
    loaded: bool
    stats: ContextStats
    usage: ContextUsage
    dice_floor: float | None = None
    semantic_floor: float | None = None
    #: ``None`` only from a server that predates the field.
    revision: ContextRevision | None = None
    #: The installed schema's own ``mode`` (``"off"``/``"warn"``/
    #: ``"strict"``), echoed read-only so a caller can route without a
    #: second ``get_schema`` call. ``None`` for a ``context`` that never
    #: installed one — never ``"off"`` standing in for "no document" —
    #: and, transiently, for a schema recorded but not yet resolved
    #: locally (a replica mid-hydration); also from a server predating
    #: the field.
    schema_mode: str | None = None


@dataclass(slots=True, frozen=True)
class Unreached:
    """One shard a ``taguru router`` could not reach during a fan-out read:
    its URL, the directly-named ``context_ids`` that routed to it (``group``
    members it may also hold are not enumerable while it is down), and the
    transport error. A page carrying any of these is PARTIAL — rows or hits
    that shard holds are missing, not absent — so retry before trusting
    absence, uniqueness, or a ``total``."""

    shard: str
    context_ids: list[str]
    error: str


@dataclass(slots=True, frozen=True)
class ContextPage:
    """One page of the ``context`` directory. ``total`` is the whole population.

    ``unreached`` is empty except from a ``taguru router`` that could not
    reach every shard — see :class:`Unreached`."""

    total: int
    contexts: list[DirectoryEntry]
    unreached: list[Unreached] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class GroupEntry:
    """One ``group`` row: member ``context`` ids bundled many-to-many, plus child ``groups``.

    ``context_ids`` holds the ids (the ``id`` column of the directory), never
    names (#965). For a ``context``-scoped key it carries only the members the
    grant allows; ``group_ids`` (child ``group`` ids, #996 — labels, not
    content) is never filtered.
    ``id`` is the ``group``'s server-minted id, which every ``group`` call takes;
    ``name`` is its display name — a label, not unique.
    """

    id: str
    name: str
    description: str
    context_ids: list[str]
    group_ids: list[str]
    #: Change token over the transitive member ``context_ids``' revisions —
    #: same equality-only contract as ``ContextRevision``. Empty only
    #: from a server that predates the field.
    fingerprint: str = ""


@dataclass(slots=True, frozen=True)
class GroupPage:
    """One page of the ``group`` directory. ``total`` is the whole population."""

    total: int
    groups: list[GroupEntry]


@dataclass(slots=True, frozen=True)
class Locator:
    """A typed citation locator (page/slide/sheet/table position, ADR 0007 §7).

    ``kind`` is an open string (``"page"``, ``"slide"``, ``"sheet"``,
    ``"table"``, and whatever a future connector needs); ``value`` is
    free text since its natural representation varies by kind
    (``"12"``, ``"A1:C4"``). Independent of ``section`` — unlike it, a
    locator does not extend to the next paragraph.
    """

    kind: str
    value: str


@dataclass(slots=True, frozen=True)
class Attribution:
    """One source's contribution to an association. ``weight`` is raw cumulative."""

    source_id: str
    weight: float
    count: int
    paragraph: int | None = None
    section: str | None = None
    locator: Locator | None = None


@dataclass(slots=True, frozen=True)
class Association:
    """One (subject, label, object) edge. ``weight`` is the per-assertion average."""

    subject: str
    label: str
    object: str
    weight: float
    count: int
    attributions: list[Attribution] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class MatchPlan:
    """The execution plan of a graph search (#151): the ``context_ids`` actually
    consulted, in effective order. For the cross variants that is the
    RESOLVED target list — ``groups`` expanded, the key's grants applied —
    which the tagged matches alone cannot reconstruct when a target came
    up empty. ``None`` from servers predating the field, and always for
    the non-search :class:`MatchPage` producers (``unreachable_from`` —
    an audit, not a search)."""

    context_ids: list[str]


@dataclass(slots=True, frozen=True)
class MatchPage:
    """Ranked matches. ``total`` above ``len(matches)`` means truncation."""

    total: int
    matches: list[Association]
    plan: MatchPlan | None = None


@dataclass(slots=True, frozen=True)
class CrossAssociation(Association):
    """An :class:`Association` tagged with the ``context`` it came from.

    The tag is what makes a cross-``context`` match actionable — every follow-up
    (citations, lookups, activate) is a per-``context`` call, which takes the
    ``context_id``; ``context_name`` is the display name (#965).
    """

    context_id: str = ""
    context_name: str = ""


@dataclass(slots=True, frozen=True)
class CrossMatchPage:
    """:class:`MatchPage` across ``contexts``: same truncation contract, every
    match tagged. Weights share one scale (evidence mass), so the cut past
    ``total`` means the same thing across ``contexts``. A non-empty
    ``unreached`` (``taguru router`` only) marks the page partial — see
    :class:`Unreached`."""

    total: int
    matches: list[CrossAssociation]
    plan: MatchPlan | None = None
    unreached: list[Unreached] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class Recollection:
    distance: int
    path: list[str]
    association: Association


@dataclass(slots=True, frozen=True)
class ExplorePage:
    total: int
    matches: list[Recollection]


@dataclass(slots=True, frozen=True)
class Activation:
    """``strength`` is an ordering within one call — never compare across calls."""

    strength: float
    path: list[str]
    association: Association


@dataclass(slots=True, frozen=True)
class ActivationPage:
    total: int
    matches: list[Activation]


@dataclass(slots=True, frozen=True)
class Trail:
    """One path from an origin to a target: the concept trail plus every
    association walked, in order. ``strength`` is the weakest link
    (smallest raw cumulative ``|sum|`` along the trail) — an ordering
    within one call, never comparable across calls."""

    distance: int
    path: list[str]
    strength: float
    associations: list[Association] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class PathsPage:
    """Trails, shortest first. ``capped`` means enumeration hit the
    server's budget, so ``total`` is a lower bound."""

    total: int
    capped: bool
    matches: list[Trail]


@dataclass(slots=True, frozen=True)
class ChangeEvent:
    """One recorded content change. ``type`` — what the event is —
    decides which optional fields ride along: ``associations_added``/
    ``aliases_added``/``aliases_removed`` carry ``count``;
    ``source_stored``/``source_retracted``/``annotations_changed`` carry
    ``source_id``;
    ``association_retracted`` carries ``subject``/``label``/``object``;
    ``schema_updated`` carries ``mode``. Unknown future types decode
    too — treat them as "something changed"."""

    seq: int
    type: str
    count: int | None = None
    subject: str | None = None
    label: str | None = None
    object: str | None = None
    source_id: str | None = None
    mode: str | None = None


@dataclass(slots=True, frozen=True)
class ChangesPage:
    """One page of the change feed. ``next`` is the cursor to pass as
    the next call's ``since``; ``more`` means events past ``limit`` are
    already waiting (poll again immediately)."""

    events: list[ChangeEvent]
    next: str
    more: bool


@dataclass(slots=True, frozen=True)
class TieredResolution:
    """One resolve candidate. ``tier`` is ``"lexical"`` or ``"semantic"``.

    ``kind`` (lexical only) is ``"exact"``/``"alias"``/``"containment"``/
    ``"fuzzy"`` — never adopt a containment/fuzzy hit on score alone; read
    ``gloss`` first. ``types`` (top candidates only) are the candidate's
    declared entity types, present only when the ``context`` has an installed
    schema and the candidate carries a type assertion.
    """

    name: str
    score: float
    tier: str
    kind: str | None = None
    gloss: str | None = None
    types: list[str] | None = None


@dataclass(slots=True, frozen=True)
class NearestResolution:
    """One stored spelling near a cue. ``kind`` names the lexical relation
    (``"exact"``/``"alias"``/``"containment"``/``"fuzzy"``)."""

    name: str
    score: float
    kind: str


@dataclass(slots=True, frozen=True)
class NearestGloss:
    """A concept whose gloss embedding sits nearest the cue's."""

    name: str
    cosine: float


@dataclass(slots=True, frozen=True)
class NearestSpellings:
    """Nearest stored spellings for a ``not_in_vocabulary`` verdict — the
    fix (register an alias) is one step away. ``semantic_note`` explains a
    missing semantic list (no provider, no gloss)."""

    lexical: list[NearestResolution]
    semantic: list[NearestGloss]
    semantic_note: str | None = None


@dataclass(slots=True, frozen=True)
class LexicalExplain:
    """The lexical tier's account: the Dice/coverage ``score`` the resolver
    gave (cue → canonical) next to the ``floor`` in effect. ``confident`` is
    whether the tier's best candidate cleared 0.5 — the predicate deciding
    if the semantic tier joins at all."""

    floor: float
    confident: bool
    score: float | None = None
    kind: str | None = None


@dataclass(slots=True, frozen=True)
class SemanticExplain:
    """The semantic tier's account: whether it ``entered`` this call, the
    ``reason`` when it could not, and the expected name's gloss ``cosine``
    against the ``floor`` when the sweep ran. ``cap`` is the fixed count the
    tier serves (not a request knob)."""

    entered: bool
    reason: str | None = None
    floor: float | None = None
    cosine: float | None = None
    rank: int | None = None
    cap: int | None = None


@dataclass(slots=True, frozen=True)
class ResolveRanking:
    """Where the canonical stands against the served list: its ``rank`` and
    ``tier`` when present, and a ``limit_to_reach`` verified by rerunning the
    real serve computation."""

    limit: int
    served: bool
    rank: int | None = None
    tier: str | None = None
    score: float | None = None
    limit_to_reach: int | None = None


@dataclass(slots=True, frozen=True)
class ResolveExplanation:
    """Why a name did (or didn't) resolve for a cue. ``verdict`` is machine-
    readable, ``summary`` human-readable, the rest is evidence: which tiers
    ran, what they scored, and how the expected name ranked. A diagnosed
    miss is a success — every explain call is a 200."""

    verdict: str
    summary: str
    cue: str
    expected: str
    in_vocabulary: bool
    canonical: str | None = None
    expected_kind: str | None = None
    lexical: LexicalExplain | None = None
    semantic: SemanticExplain | None = None
    ranking: ResolveRanking | None = None
    nearest: NearestSpellings | None = None


@dataclass(slots=True, frozen=True)
class ConceptDescription:
    concept: str
    as_subject: list[LabelUsage]
    as_object: list[LabelUsage]
    #: The concept's declared types; empty for a schema-free ``context`` or an
    #: untyped concept (the two are indistinguishable here on purpose).
    types: list[str] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class LabelPage:
    total: int
    labels: list[str]


@dataclass(slots=True, frozen=True)
class TypeDef:
    """One entity type's `is_a` parents (ADR 0009 §6.2) — an undeclared
    parent is legal, a leaf ancestor with nothing further above it."""

    is_a: list[str] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class RelationDef:
    """One relation label's domain/range constraint (ADR 0009 §6). An
    empty side is unconstrained, never "matches anything"."""

    domain: list[str] = field(default_factory=list)
    range: list[str] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class SchemaDocument:
    """A ``context``'s schema document — the same shape
    `{stem}.schema.json`/`GET /contexts/{name}/schema` persist and
    serve, mirrored field-for-field from `src/schema.rs`'s
    `SchemaDocument` (ADR 0009 §5.3).

    ``type`` is always ``"schema"`` — the document says what it is (ADR
    0043). ``version`` is the format revision, a date string; leave it
    ``None`` to mean the running server's own — the server states it in
    whatever it installs and serves, so a fetched document always carries
    it."""

    type: str
    mode: str
    closed_labels: bool
    types: dict[str, TypeDef]
    relations: dict[str, RelationDef]
    version: str | None = None


@dataclass(slots=True, frozen=True)
class AuditNames:
    """One of :class:`SchemaAudit`'s name lists: the true count of
    names the check surfaced, and a name-ordered prefix capped
    server-side (at 100)."""

    total: int
    names: list[str]


@dataclass(slots=True, frozen=True)
class AuditAliases:
    """:class:`AuditNames`'s sibling for ``reserved_alias_conflicts``
    (``alias -> canonical``, not a bare name set), capped the same way."""

    total: int
    aliases: dict[str, str]


@dataclass(slots=True, frozen=True)
class SchemaViolation:
    """One live association the schema audit flagged, alongside every
    issue it raised."""

    association: Association
    issues: list[Issue]


@dataclass(slots=True, frozen=True)
class SchemaAudit:
    """ADR 0009 §10's schema audit: five independent read-only checks over
    the live graph in one response — candidates for review, not verdicts.

    Only ``violations`` pages (``total`` stays constant across pages,
    like every other match list); the other four lists each carry
    their own true count with a capped prefix.
    """

    total: int
    violations: list[SchemaViolation]
    untyped_concepts: AuditNames
    undeclared_types: AuditNames
    unknown_labels: AuditNames
    reserved_alias_conflicts: AuditAliases


@dataclass(slots=True, frozen=True)
class AliasPage:
    """One page of aliases; the cursor spans both namespaces (concepts first)."""

    total: int
    concepts: dict[str, str]
    labels: dict[str, str]


@dataclass(slots=True, frozen=True)
class AliasEntry:
    """A flattened alias row as yielded by ``iter_aliases``."""

    namespace: str  # "concept" | "label"
    alias: str
    canonical: str


@dataclass(slots=True, frozen=True)
class SourceEntry:
    """One listed source with its metadata (#167). ``stored_at`` is the
    server's stamp (epoch seconds), ``date`` the user-supplied document
    time; a source stored before metadata existed lists as bare."""

    id: str
    stored_at: int | None = None
    date: int | None = None
    tags: list[str] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class SourcePage:
    """One page of listed sources: each entry is a source id with its
    metadata beside it. ``total`` counts every matching source."""

    total: int
    entries: list[SourceEntry] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class StoredPassages:
    """A dropped question/section/locator named a paragraph its passage's split lacks."""

    stored: int
    questions_stored: int
    questions_dropped: int
    sections_stored: int
    sections_dropped: int
    locators_stored: int
    locators_dropped: int


@dataclass(slots=True, frozen=True)
class Annotation:
    """A reader's note on a stored source (#1208, ADR 0067), written without
    changing the passage. ``paragraph`` is ``None`` for a whole-source note.
    ``stale`` turns true once the text the note was written against changes.
    ``author`` names the API key that wrote it, ``None`` on a server without
    keys. ``created_at`` is epoch seconds."""

    id: str
    source_id: str
    body: str
    created_at: int
    paragraph: int | None = None
    author: str | None = None
    stale: bool = False


@dataclass(slots=True, frozen=True)
class AnnotationList:
    """Every note on one source, in write order (oldest first), with no cap."""

    annotations: list[Annotation] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class DeleteAnnotationOutcome:
    """``deleted=False`` means no note had that id; ``source_id`` names the
    source the deleted note was on."""

    deleted: bool
    source_id: str | None = None


@dataclass(slots=True, frozen=True)
class PassageLookup:
    """Whole passages by source id. ``annotations`` holds every note on each
    returned source, paragraph and whole-source alike (newest first, at most
    10 per source; ``annotations_omitted`` counts the rest)."""

    passages: dict[str, str]
    missing: list[str]
    annotations: dict[str, list[Annotation]] = field(default_factory=dict)
    annotations_omitted: dict[str, int] = field(default_factory=dict)


@dataclass(slots=True, frozen=True)
class LaneEvidence:
    rank: int
    score: float


@dataclass(slots=True, frozen=True)
class PassageLanes:
    """Per-lane evidence; a lane the server didn't run is omitted (None)."""

    bm25: LaneEvidence | None = None
    vector: LaneEvidence | None = None


@dataclass(slots=True, frozen=True)
class PassageHit:
    """One paragraph hit from ``search_passages``. ``text`` is that paragraph alone.
    ``section``/``locator`` place the paragraph in its source as
    :class:`Attribution` does (a ``table`` locator: the hit is a table's rows);
    ``None`` when the paragraph has none. ``annotations`` are the paragraph's
    notes and its source's whole-source notes (newest first, at most 10;
    ``annotations_omitted`` counts the rest)."""

    source_id: str
    paragraph: int
    score: float
    text: str
    lanes: PassageLanes = field(default_factory=PassageLanes)
    section: str | None = None
    locator: Locator | None = None
    annotations: list[Annotation] = field(default_factory=list)
    annotations_omitted: int = 0


@dataclass(slots=True, frozen=True)
class CrossPassageHit(PassageHit):
    """A :class:`PassageHit` tagged with its ``context`` (``context_id`` plus the
    display ``context_name``). ``score`` compares within one ``context`` only —
    the cross-``context`` order is rank interleaving."""

    context_id: str = ""
    context_name: str = ""


@dataclass(slots=True, frozen=True)
class LanePlan:
    """One lane's verdict for a whole search call (#151): it ran (the vector
    lane also names the effective cosine ``floor`` it swept under — the
    resolved override → ``context`` setting → server default chain), or it did
    not and ``reason`` says why, in the same prose ``explain_search`` uses."""

    ran: bool
    reason: str | None = None
    floor: float | None = None


@dataclass(slots=True, frozen=True)
class SearchLanesPlan:
    """Both lanes' verdicts, mirroring the per-hit ``lanes`` shape."""

    bm25: LanePlan
    vector: LanePlan


@dataclass(slots=True, frozen=True)
class FilterPlan:
    """The source filter's account for one searched ``context`` (#167): how
    many sources were eligible to answer, out of how many the ``context``
    stores — present exactly when the request carried a filter."""

    eligible_sources: int
    total_sources: int


@dataclass(slots=True, frozen=True)
class SearchContextPlan:
    """One searched ``context``'s account within a :class:`SearchPlan`."""

    context_id: str
    context_name: str
    lanes: SearchLanesPlan
    filter: FilterPlan | None = None


@dataclass(slots=True, frozen=True)
class SearchPlan:
    """The execution plan of one passage search (#151): one entry per
    ``context`` actually searched, in effective order. What the per-hit lane
    evidence cannot say — "the semantic lane never ran here, and this is
    why" — lives here, so a lexical-only answer is distinguishable from a
    fused one without a separate explain call."""

    contexts: list[SearchContextPlan]


@dataclass(slots=True, frozen=True)
class PassagePage:
    """``search_passages``' response: the :class:`SearchPlan` beside the
    hits it accounts for."""

    plan: SearchPlan
    hits: list[PassageHit]


@dataclass(slots=True, frozen=True)
class CrossPassagePage:
    """:class:`PassagePage` across contexts: the same wrap, every hit
    tagged. A non-empty ``unreached`` (``taguru router`` only) marks the
    page partial — see :class:`Unreached`."""

    plan: SearchPlan
    hits: list[CrossPassageHit]
    unreached: list[Unreached] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class CommunityHitMember:
    """One member concept of a ranked community, with its intra-community
    strength (the membership edge's weight on the artifact)."""

    name: str
    strength: float


@dataclass(slots=True, frozen=True)
class CommunityHit:
    """One ranked community from ``search_communities``: the matched summary
    paragraph plus the community's manifest facts. The manifest fields are
    ``None`` when the artifact is mid-rewrite and this summary landed before
    its manifest line — served honestly rather than dropped.

    ``community_id`` (``"L0-3"``) is positional and valid only within the
    analysis that built the artifact: a re-run of ``taguru communities``
    can give the same id to a different cluster. ``fingerprint`` is the
    identity that survives re-runs — equal exactly when the summarized
    content is equal."""

    community_id: str
    score: float
    text: str
    paragraph: int
    level: int | None = None
    parent_id: str | None = None
    fingerprint: str | None = None
    concept_count: int | None = None
    members: list[CommunityHitMember] = field(default_factory=list)
    members_truncated: bool = False


@dataclass(slots=True, frozen=True)
class CommunityRevisions:
    """The two source-graph revisions the staleness verdict compares."""

    recorded_graph: int
    current_graph: int


@dataclass(slots=True, frozen=True)
class CommunityPage:
    """``search_communities``' response: ranked community summaries and the
    verdict that qualifies them — ``stale`` means the source graph moved
    since the artifact was derived (the summaries describe an older graph;
    re-run ``taguru communities`` to refresh)."""

    derived_id: str
    derived_name: str
    algorithm: str
    stale: bool
    revision: CommunityRevisions
    plan: SearchPlan
    hits: list[CommunityHit]


@dataclass(slots=True, frozen=True)
class TermContribution:
    """One query term against the target paragraph: ``df`` paragraphs carry
    it corpus-wide (its ``idf`` follows), the target carries it ``tf`` times,
    adding ``contribution`` to the BM25 score. ``tf`` 0 with a high ``df`` is
    the "matched only ubiquitous bigrams" signature."""

    term: str
    tf: float
    df: int
    idf: float
    contribution: float


@dataclass(slots=True, frozen=True)
class Bm25Explain:
    """The lexical lane's evidence: the target's ``rank`` in that lane, its
    BM25 ``score``, and the score's per-term addends."""

    score: float
    terms: list[TermContribution]
    rank: int | None = None


@dataclass(slots=True, frozen=True)
class VectorExplain:
    """The vector lane's evidence — or the ``reason`` there is none.
    ``cosine`` is the target's best across its rows, floor or no floor."""

    ran: bool
    reason: str | None = None
    floor: float | None = None
    cosine: float | None = None
    rank: int | None = None


@dataclass(slots=True, frozen=True)
class RankingExplain:
    """Where the target stands in the fused ranking ``search_passages``
    truncates: its ``rank`` against ``ranked`` scored candidates, the
    ``cutoff_score`` the ``limit`` served down to, and a ``limit_to_reach``
    verified by rerunning the real serve computation."""

    fused: bool
    ranked: int
    limit: int
    served: bool
    rank: int | None = None
    score: float | None = None
    cutoff_score: float | None = None
    limit_to_reach: int | None = None


@dataclass(slots=True, frozen=True)
class SearchExplanation:
    """Why a source did (or didn't) appear for a query. ``verdict`` is
    machine-readable, ``summary`` human-readable, the rest is evidence: the
    query's ``query_terms``, the lexical/vector lanes, and the ranking. A
    diagnosed miss is a success — every explain call is a 200."""

    verdict: str
    summary: str
    source_id: str
    paragraph: int | None = None
    paragraphs: int | None = None
    paragraph_named: bool | None = None
    query_terms: list[str] | None = None
    paragraph_terms: list[str] | None = None
    bm25: Bm25Explain | None = None
    vector: VectorExplain | None = None
    ranking: RankingExplain | None = None


@dataclass(slots=True, frozen=True)
class Citation:
    """One verbatim paragraph. ``section``/``locator`` are null when absent.
    ``annotations`` are the paragraph's notes and its source's whole-source
    notes (newest first, at most 10; ``annotations_omitted`` counts the rest)."""

    text: str
    source_id: str
    section: str | None = None
    locator: Locator | None = None
    annotations: list[Annotation] = field(default_factory=list)
    annotations_omitted: int = 0


@dataclass(slots=True, frozen=True)
class RetractOutcome:
    associations_touched: int
    passage_removed: bool


@dataclass(slots=True, frozen=True)
class RetractAssociationOutcome:
    """``retracted=False`` means the triple named no live edge — nothing
    changed. ``attributions_removed`` counts the per-source records
    unlinked with the edge (0 for one carrying only unsourced weight)."""

    retracted: bool
    attributions_removed: int


@dataclass(slots=True, frozen=True)
class RefreshBreakdown:
    embedded: int
    total: int
    skipped_over_limit: int | None = None


@dataclass(slots=True, frozen=True)
class RefreshOutcome:
    embedded: int
    total: int
    glosses: RefreshBreakdown | None = None
    passages: RefreshBreakdown | None = None


@dataclass(slots=True, frozen=True)
class EmbeddingsGlossesStatus:
    """The gloss vector sidecar's identity and size."""

    model: str
    width: int
    concepts: int
    labels: int


@dataclass(slots=True, frozen=True)
class EmbeddingsPassagesStatus:
    """The passage vector sidecar's identity and size."""

    model: str
    width: int
    rows: int


@dataclass(slots=True, frozen=True)
class EmbeddingsStatus:
    """``GET /contexts/{name}/embeddings``: the provider configured now
    beside the (model, width) each vector sidecar was actually built
    with. ``provider_model`` is ``None`` when embeddings are off; a
    missing lane means nothing of that kind has been embedded yet.
    """

    provider_model: str | None
    glosses: EmbeddingsGlossesStatus | None = None
    passages: EmbeddingsPassagesStatus | None = None


@dataclass(slots=True, frozen=True)
class TwinPair:
    a: str
    b: str
    score: float


@dataclass(slots=True, frozen=True)
class VocabularyAudit:
    """Fork candidates, not verdicts — adjudicate each pair."""

    lexical_concepts: list[TwinPair]
    lexical_labels: list[TwinPair]
    semantic_concepts: list[TwinPair]
    semantic_labels: list[TwinPair]
    semantic_note: str | None = None


@dataclass(slots=True, frozen=True)
class UnsourcedEdge:
    """One edge carrying weight no named source explains. ``unsourced_weight``
    can be negative."""

    unsourced_weight: float
    unsourced_count: int
    association: Association


@dataclass(slots=True, frozen=True)
class DriftAudit:
    """Graph-vs-archive drift: unsourced weight, dead-canonical aliases, and
    (opt-in) the same fork candidates :class:`VocabularyAudit` finds."""

    total: int
    unsourced: list[UnsourcedEdge]
    dead_concept_aliases: dict[str, str]
    dead_label_aliases: dict[str, str]
    twins: VocabularyAudit | None = None


@dataclass(slots=True, frozen=True)
class CompactOutcome:
    """What one ``compact`` accomplished.

    ``passages_compacted`` says whether the passage log was rewritten too
    (dropping retracted sources' text); ``False`` when there was no passage
    history to rewrite or that rewrite failed — never fatal, the graph
    compaction already succeeded. ``image_persisted`` says whether the
    rebuilt image these numbers describe was durably published, and
    ``False`` has two meanings the response cannot tell apart: the image
    never landed (most plausibly a full disk) — the ``context`` keeps its
    previous image, the numbers describe a rebuild that was NOT applied,
    and the remedy is to compact again once the cause is fixed — or it
    landed but its directory fsync failed even after the server's one
    retry — the ``context`` already runs on the compacted image and
    refuses writes until the next flush re-publishes it durably.
    Both default as the server's own decoder does for a response
    predating them: ``image_persisted`` to ``True`` (such a server never
    reported a publish failure apart from the call's own error),
    ``passages_compacted`` to ``False``.
    """

    bytes_before: int
    bytes_after: int
    dead_edges: int
    aliases_dropped: int
    passages_compacted: bool = False
    image_persisted: bool = True


@dataclass(slots=True, frozen=True)
class Issue:
    """One path-addressed schema violation (ADR 0009 §8.1/§8.3).

    The same four fields a ``strict`` refusal's error body lists — under
    ``warn`` they ride the success envelope instead, because the write
    went ahead. ``path`` names the offending element of the request,
    ``kind`` is the violation kind (e.g. ``"range"``,
    ``"unknown_reference"``), and ``expected``/``actual`` say what the
    schema wanted versus what the request carried.
    """

    path: str
    kind: str
    expected: str
    actual: str


@dataclass(slots=True, frozen=True)
class SchemaImportOutcome:
    """What installing one ``schema`` record via import accomplished.

    No outcome verb (unlike :class:`GroupImportOutcome`): the install
    cannot distinguish itself from a no-op PUT of the identical document
    (ADR 0009 §13).
    """

    context_id: str
    mode: str
    types: int
    relations: int


@dataclass(slots=True, frozen=True)
class AddAssociationsResult:
    """What ``add_associations`` accomplished, warn-mode issues included.

    ``issues`` is the (possibly truncated) violation list from the
    response envelope; ``schema_violations`` is the true count behind it
    (ADR 0009 §8.3). Both are empty/zero for ``off`` mode, no schema, or
    a fully conforming write — and a ``strict`` violation raises instead,
    so it never reaches this type.
    """

    applied: int
    issues: list[Issue] = field(default_factory=list)
    schema_violations: int = 0


@dataclass(slots=True, frozen=True)
class ImportOutcome:
    """Outcome of one applied source (retract-then-apply)."""

    context_id: str
    source_id: str
    created: bool
    retracted: int
    associations: int
    aliases: int
    passage_stored: bool
    passage_dropped: bool
    questions_stored: int
    questions_dropped: int
    sections_stored: int
    sections_dropped: int
    locators_stored: int
    locators_dropped: int
    association_paragraphs_dropped: int
    #: ``warn``-mode schema violations this source's associations raised
    #: (ADR 0009 §8.3). Defaulted for a server predating this field.
    schema_violations: int = 0
    #: Annotations the source brought whose id the ``context`` did not
    #: already hold (ADR 0067); a repeat import reports 0. Defaulted for a
    #: server predating this field.
    annotations_stored: int = 0


@dataclass(slots=True, frozen=True)
class GroupImportOutcome:
    """Outcome of restoring one ``group`` record via import.

    A restore is a replace of the whole record; ``outcome`` is one of
    ``"created"``, ``"replaced"``, or ``"unchanged"``. ``contexts``/``groups``
    are the member counts of the record as restored; ``id`` is the
    restored ``group``'s id, which the record carried (#996).
    """

    id: str
    name: str
    outcome: str
    contexts: int
    groups: int


@dataclass(slots=True, frozen=True)
class ImportResult:
    """What ``POST /import`` accomplished: per-source outcomes plus any
    ``group`` restores and ``schema`` installs.

    ``issues``/``schema_violations`` are the response envelope's
    warn-mode carrier (ADR 0009 §8.3), stream-wide; each source's own
    :attr:`ImportOutcome.schema_violations` breaks the count down
    per source, surviving ``issues``' truncation.
    """

    batches: list[ImportOutcome]
    groups: list[GroupImportOutcome]
    schemas: list[SchemaImportOutcome] = field(default_factory=list)
    issues: list[Issue] = field(default_factory=list)
    schema_violations: int = 0


@dataclass(slots=True, frozen=True)
class PromoteOutcome:
    """What ``POST /contexts/{name}/promote`` accomplished (ADR 0018):
    each named source moved whole from this (scratch) ``context`` into
    ``into``, ``/import``'s own per-source outcome shape.

    ``audit`` mirrors :meth:`AsyncContext.audit_consolidation`'s own
    untyped shape (a ``ConsolidationAudit`` server-side) — absent on a
    dry run, on ``audit=False``, and when the audit itself could not
    run (``audit_skipped`` then says why).
    """

    batches: list[ImportOutcome]
    aliases_dropped: int
    audit: dict[str, Any] | None = None
    audit_skipped: str | None = None


@dataclass(slots=True, frozen=True)
class BatchApplyResult:
    """Outcome of ``add_associations_batched``: batches are independent writes.

    ``issues``/``schema_violations`` aggregate every batch's warn-mode
    carrier (ADR 0009 §8.3), in batch order.
    """

    applied: int
    batches: int
    issues: list[Issue] = field(default_factory=list)
    schema_violations: int = 0


@dataclass(slots=True, frozen=True)
class RetrievalResult:
    """Everything one ``retrieve()`` pass gathered.

    ``resolved`` keeps every candidate (with glosses) so a lookalike anchor is
    never hidden from the calling LLM. ``citations`` is keyed by
    ``(source, paragraph)`` — build keys with :func:`taguru.citation_key`.
    """

    resolved: dict[str, list[TieredResolution]]
    outline: dict[str, ConceptDescription | None]
    associations: list[Association]
    activations: list[Activation]
    citations: dict[tuple[str, int], Citation]
    passage_hits: list[PassageHit]
    search_plan: SearchPlan | None = None
    """The fallback search's :class:`SearchPlan` — ``None`` when no text
    fallback ran, so "the search never happened" and "the semantic lane
    was skipped" stay distinguishable."""


# --- assemble_evidence (#216, #305, #306; ADR 0006 §10) ---


@dataclass(slots=True, frozen=True)
class LaneRank:
    """One lane's contribution to an :class:`EvidenceItem`'s fused rank.
    ``lane`` is an open string: ``"graph_query"``, ``"graph_activate"``,
    ``"passage_bm25"``, ``"passage_vector"``, ``"passage_fused"``, or
    ``"community"`` today, with more possible later."""

    lane: str
    rank: int


@dataclass(slots=True, frozen=True)
class CitationRef:
    """A ``(source_id, paragraph)`` locator with no citation text attached
    — the text itself lives exactly once, keyed the same way, in the
    package's top-level ``citations``."""

    source_id: str
    paragraph: int


@dataclass(slots=True, frozen=True)
class Corroboration:
    """Every independent source an admitted association/activation
    item's underlying evidence traces back to. Present only for that
    item kind, and only when it has at least one citation."""

    source_ids: list[str] = field(default_factory=list)
    attributions: list[CitationRef] = field(default_factory=list)


@dataclass(slots=True, frozen=True)
class EvidenceItem:
    """One admitted piece of evidence from ``assemble_evidence`` (ADR
    0006 §10). Exactly one of ``association``/``passage``/``community``
    is set, selected by ``kind`` — an open string (``"association"``,
    ``"passage"``, ``"community"``, or a future value) — embedding the
    *existing* wire type verbatim rather than a parallel evidence-only
    type. ``bytes``/``estimated_tokens`` are this item's own content-only
    contribution, excluding those two fields themselves."""

    candidate_id: str
    kind: str
    fused_rank: int
    lane_ranks: list[LaneRank]
    citation_refs: list[CitationRef]
    bytes: int
    estimated_tokens: int
    corroboration: Corroboration | None = None
    contradicts: list[str] = field(default_factory=list)
    """The ``candidate_id`` of every other item in this item's
    contradiction group (ADR 0006 §9) — empty when it contradicts
    nothing, never omitted-vs-empty ambiguity."""
    association: Association | None = None
    passage: PassageHit | None = None
    community: CommunityHit | None = None


@dataclass(slots=True, frozen=True)
class CitationEntry:
    """One resolved citation, keyed by ``(source_id, paragraph)``, shared
    by every :class:`EvidenceItem` whose ``citation_refs`` names it."""

    source_id: str
    paragraph: int
    citation: Citation


@dataclass(slots=True, frozen=True)
class BudgetLimits:
    """The three resolved, independent hard ceilings a call ran under —
    what actually applied, not only the request's raw input."""

    max_items: int
    max_bytes: int
    max_tokens: int


@dataclass(slots=True, frozen=True)
class BudgetUsage:
    """The three-budget account after selection finished."""

    items_used: int
    bytes_used: int
    tokens_used: int
    limits: BudgetLimits


@dataclass(slots=True, frozen=True)
class OmittedCandidate:
    """A candidate that did not make it into ``items``. ``reason`` is
    one of ``"duplicate_passage"``, ``"budget_exceeded"``, or
    ``"contradiction_group_exceeds_budget"`` (open string).
    ``duplicate_of`` is present only for ``reason ==
    "duplicate_passage"`` and names the *surviving* ``candidate_id``,
    never a locator."""

    candidate_id: str
    kind: str
    reason: str
    duplicate_of: str | None = None


@dataclass(slots=True, frozen=True)
class EvidenceLanesPlan:
    """One :class:`LanePlan` per retrieval lane ``assemble_evidence``
    fans out to — the same shape ``search_passages``'s own
    ``plan.contexts[].lanes`` already uses."""

    resolve: LanePlan
    query: LanePlan
    activate: LanePlan
    passages: LanePlan
    communities: LanePlan
    citations: LanePlan


@dataclass(slots=True, frozen=True)
class SelectionPlan:
    """The selection pipeline's own account of what it did, beyond the
    per-item/per-omission detail."""

    dedup_dropped: int
    contradiction_groups: int
    diversity_tier_width: int


@dataclass(slots=True, frozen=True)
class RerankerPlan:
    """Whether a reranker is configured, whether it actually ran for
    this call, its model identity on success, and a machine-readable
    ``reason`` token on any degrade (never a non-2xx error): one of
    ``"not_configured"``, ``"model_mismatch"``, ``"empty_pool"``,
    ``"invalid_permutation"``, ``"circuit_open"``, ``"timeout"``, or
    ``"provider_error"`` (open string)."""

    configured: bool
    ran: bool
    model: str | None = None
    reason: str | None = None


@dataclass(slots=True, frozen=True)
class EvidencePlan:
    """Everything ``assemble_evidence``'s response carries beyond the
    selected items/citations/budget themselves."""

    lanes: EvidenceLanesPlan
    selection: SelectionPlan
    reranker: RerankerPlan


@dataclass(slots=True, frozen=True)
class EvidencePackage:
    """The full result of one ``assemble_evidence`` call (ADR 0006
    §10). ``omitted`` is capped like other issue lists;
    ``omitted_total``/``omitted_by_reason`` are always exact, so
    truncation of the itemized list is never silent."""

    items: list[EvidenceItem]
    citations: list[CitationEntry]
    budget: BudgetUsage
    omitted: list[OmittedCandidate]
    omitted_total: int
    omitted_by_reason: dict[str, int]
    plan: EvidencePlan
