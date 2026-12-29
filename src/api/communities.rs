//! The community verbs (issue #166). Two surfaces with one artifact
//! between them:
//!
//! - `GET /contexts/{id}/communities` — detection on the live graph
//!   ([`taguru::context::Context::communities`]), streamed as JSON
//!   Lines like the export: a header line carrying the revision
//!   snapshot the analysis was cut at, then one line per community.
//!   This is the derivation half `taguru communities` orchestrates —
//!   compute-heavy, so it rides the heavy-ops gate beside compact and
//!   the vocabulary audit, and uncached (an analysis dump would evict
//!   the retrieval cache's working set for one offline caller).
//! - `POST /contexts/{id}/communities/search` — the global-search
//!   surface over a previously derived artifact: ranked community
//!   summaries with membership, and an honest staleness verdict. The
//!   artifact is an ordinary `context` (default `{name}::communities`),
//!   so the ranking IS `search_passages` against it — both lanes,
//!   floors, plan and all — and the response rides the retrieval
//!   cache under its own op.
//!
//! The revision-before-analysis order in the compute verb is
//! deliberate and mirrors `retrieval_key`'s key-before-search rule: a
//! write landing between the two leaves the recorded revision OLDER
//! than the analyzed graph, so the derived artifact can only err
//! toward reporting itself stale — never toward claiming freshness it
//! does not have.

use std::collections::BTreeMap;
use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use taguru::context::CommunityAnalysis;
use taguru::deadline::Deadline;

use crate::metrics::{RetrievalCacheOp, SearchOp};
use crate::registry::{AppState, ContextRevision};

use super::sources::{SearchContextPlan, SearchPlan, passages_unreadable};
use super::{
    AppJson, ContextIdPath, ErrorCode, MAX_MATCH_LIMIT, access_error, cache_and_serve, clamp,
    deadline_exceeded, error, invalid_context_ids, not_found, ok, replay_cached_search,
    search_log_enabled,
};

/// The display name a source `context`'s artifact is created under by
/// default (a label only — nothing looks an artifact up by it, #966).
pub(crate) fn derived_context_name(source: &str) -> String {
    format!("{source}::communities")
}

/// The id a source `context`'s artifact lives under by default: derived
/// from the SOURCE'S ID, so the pair stays tied through renames and
/// duplicate display names, and the offline `taguru communities` and
/// the server find the same artifact without asking each other (#966).
/// `search` accepts an override (`derived_id`) for artifacts built with
/// `taguru communities --into`.
pub(crate) fn derived_context_id_of(source_id: &str) -> String {
    crate::registry::derived_context_id(&format!("{source_id}::communities"))
}

/// The reserved source id carrying the derivation record inside a
/// derived `context`.
pub(crate) const MANIFEST_SOURCE: &str = "communities:manifest";

/// Every community's summary is stored under `community:{id}`.
pub(crate) const COMMUNITY_SOURCE_PREFIX: &str = "community:";

/// Tag a summary source carries naming its community's fingerprint
/// (ADR 0056). Written in the same import batch as the summary text, so
/// a search reads both from one record: the fingerprint a hit reports
/// always describes the text it serves, even mid-rewrite, when the
/// manifest (written last) can still describe the previous run.
pub(crate) const FINGERPRINT_TAG_PREFIX: &str = "community-fingerprint:";

/// The summary source's own fingerprint, from its tags; `None` for an
/// artifact built before summaries carried one.
fn summary_fingerprint(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find_map(|tag| tag.strip_prefix(FINGERPRINT_TAG_PREFIX))
}

/// Membership edges in a derived `context`: `community:{id} —contains→
/// member concept`, weighted by the member's intra-community strength.
pub(crate) const CONTAINS_LABEL: &str = "contains";

/// Hierarchy edges in a derived `context`: `community:{parent}
/// —includes→ community:{child}`.
pub(crate) const INCLUDES_LABEL: &str = "includes";

/// Member concepts served per hit — a digest for the reading LLM; the
/// full membership stays queryable on the artifact itself.
const MEMBERS_PER_HIT: usize = 12;

/// The derivation record — the passage text of [`MANIFEST_SOURCE`],
/// written by `taguru communities`, read back by `search` for the
/// staleness verdict and per-hit community facts. It names its `type`
/// ([`MANIFEST_TYPE`]) and the format `version` like every record
/// (ADR 0042); [`CommunitiesManifest::judge`] is the one check both
/// readers run.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CommunitiesManifest {
    #[serde(rename = "type", default)]
    pub record_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::format::version_column",
        skip_serializing_if = "Option::is_none"
    )]
    pub version: Option<String>,
    pub algorithm: String,
    /// The ID of the `context` the artifact was derived from — `search`
    /// refuses a `derived_id` override pointing at another `context`'s
    /// artifact. An id, not a name: a rename or a second context with
    /// the same display name cannot redirect it (#966).
    pub source_context_id: String,
    /// The source `context`'s revision at derivation time (snapshotted
    /// BEFORE the analysis — see the module doc for why that order).
    pub revision: ContextRevision,
    pub levels: usize,
    pub communities: Vec<ManifestCommunity>,
}

/// One community's identity in the manifest: what `search` needs per
/// hit, and what the next derivation run diffs fingerprints against.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ManifestCommunity {
    pub id: String,
    pub level: usize,
    pub fingerprint: String,
    pub concept_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// The `type` of the stored derivation record.
pub(crate) const MANIFEST_TYPE: &str = "communities_manifest";

/// The `type` of the analysis stream's header line.
pub(crate) const ANALYSIS_TYPE: &str = "communities";

impl CommunitiesManifest {
    /// The `type` and `version` a manifest this build writes carries.
    pub(crate) fn stamp() -> (Option<String>, Option<String>) {
        (
            Some(MANIFEST_TYPE.to_string()),
            Some(crate::format::FORMAT_VERSION.to_string()),
        )
    }

    /// Refuses a record that parsed but is not a manifest of this
    /// build's format — another `type`, none at all (everything stored
    /// before ADR 0042), or another `version`.
    pub(crate) fn judge(&self) -> Result<(), String> {
        crate::format::check_type(self.record_type.as_deref(), MANIFEST_TYPE)?;
        crate::format::check_version(self.version.as_deref())
    }
}

/// `GET /contexts/{id}/communities` — the analysis stream. The body
/// is JSON Lines, not the JSON envelope (the export's rule): a header
/// object first, then one line per community, leaves first.
pub async fn analyze_communities(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Revision BEFORE analysis — the safe-staleness order (module doc).
    let Some(revision) = state.context_revision(&id) else {
        return not_found(&id, started_at);
    };
    // Off the async worker: detection sweeps every edge, and a cold
    // context loads first — the audit endpoints' rule.
    let outcome = tokio::task::block_in_place(|| {
        state.read_context(&id, |context| context.communities(deadline))
    });
    match outcome {
        Err(failure) => access_error(&state, failure, &id, started_at),
        Ok(Err(_)) => deadline_exceeded(started_at),
        // The header names the analyzed context by id (`context_id`,
        // #966 — the column the #965 rename of the others left).
        Ok(Ok(analysis)) => match render_analysis(&id, revision, &analysis) {
            Some(body) => (
                StatusCode::OK,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "application/x-ndjson; charset=utf-8",
                )],
                body,
            )
                .into_response(),
            // Unreachable for these types (no non-string keys, no
            // non-finite floats survive the weight cap) — refuse
            // loudly rather than stream half a body.
            None => error(
                ErrorCode::Internal,
                "the analysis did not serialize",
                started_at,
            ),
        },
    }
}

/// The analysis stream's body: header line, then one community per
/// line. `None` only if serialization itself refuses.
fn render_analysis(
    id: &str,
    revision: ContextRevision,
    analysis: &CommunityAnalysis,
) -> Option<String> {
    #[derive(Serialize)]
    struct Header<'a> {
        #[serde(rename = "type")]
        record_type: &'static str,
        version: &'static str,
        context_id: &'a str,
        algorithm: &'a str,
        revision: ContextRevision,
        concept_count: usize,
        edge_count: usize,
        levels: usize,
        communities: usize,
    }
    let mut body = serde_json::to_string(&Header {
        record_type: ANALYSIS_TYPE,
        version: crate::format::FORMAT_VERSION,
        context_id: id,
        algorithm: analysis.algorithm,
        revision,
        concept_count: analysis.concept_count,
        edge_count: analysis.edge_count,
        levels: analysis.levels,
        communities: analysis.communities.len(),
    })
    .ok()?;
    body.push('\n');
    for community in &analysis.communities {
        body.push_str(&serde_json::to_string(community).ok()?);
        body.push('\n');
    }
    Some(body)
}

#[derive(Debug, Deserialize)]
pub struct SearchCommunitiesRequest {
    pub query: String,
    /// Omitted means 5, `search_passages`' default.
    pub limit: Option<usize>,
    /// One-call override of the artifact's semantic-lane floor — the
    /// same knob `search_passages` takes, applied to the same search.
    #[serde(default, deserialize_with = "super::deserialize_unit_floor")]
    pub semantic_floor: Option<f32>,
    /// The artifact `context`'s id; omitted means the default artifact
    /// of the path's `context` ([`derived_context_id_of`]). For
    /// artifacts built with `--into`.
    pub derived_id: Option<String>,
    /// The pre-0.10.0 key, which held the artifact's name; caught only
    /// to be refused by name ([`super::renamed_field_refusal`]) — dropped
    /// silently it would search the DEFAULT artifact instead.
    #[serde(default)]
    pub derived: super::RenamedField,
}

/// [`search_communities`]' result: the staleness verdict beside the
/// ranked summaries it qualifies.
#[derive(Serialize, Deserialize)]
pub struct CommunityPage {
    /// The artifact `context` that answered, by id and display name.
    pub derived_id: String,
    pub derived_name: String,
    /// The algorithm that built it — comparable against the analysis
    /// verb's current one.
    pub algorithm: String,
    /// True when the source `context`'s graph moved since derivation —
    /// the summaries describe an older graph; re-run
    /// `taguru communities` to refresh them.
    pub stale: bool,
    pub revision: CommunityRevisions,
    pub plan: SearchPlan,
    pub hits: Vec<CommunityHit>,
}

/// The two graph revisions the staleness verdict compares.
#[derive(Serialize, Deserialize)]
pub struct CommunityRevisions {
    pub recorded_graph: u64,
    pub current_graph: u64,
}

/// One ranked community: the matched summary paragraph plus the
/// community's manifest facts and its strongest members. Manifest
/// fields are absent when the artifact is mid-rewrite and the manifest
/// does not (yet) describe this summary — the summary landed before its
/// manifest line, or the manifest is the previous run's and its entry
/// for this id carries a different fingerprint — served honestly rather
/// than dropped.
#[derive(Debug, Serialize, Deserialize)]
pub struct CommunityHit {
    /// Community id (`L0-3`), valid only within the analysis that built
    /// the artifact (ADR 0056) — a re-run of `taguru communities` can
    /// give the same id to a different cluster. Its summary source is
    /// `community:L0-3` on the artifact; `fingerprint` is the identity
    /// that survives re-runs.
    pub community_id: String,
    pub score: f32,
    /// The matched paragraph of the summary; the whole summary is one
    /// `sources/lookup` away on the artifact.
    pub text: String,
    pub paragraph: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// The summary's own content digest, read from the same record as
    /// `text` (its `community-fingerprint:` tag): equal across re-runs
    /// exactly when the summarized content is equal, so it is what a
    /// caller keeping a community beyond one analysis compares. Absent
    /// for an artifact built before summaries carried it, until its next
    /// `taguru communities` run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concept_count: Option<usize>,
    /// Strongest member concepts (leaf communities; parents carry
    /// their children as `includes` edges on the artifact instead).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<CommunityHitMember>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub members_truncated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommunityHitMember {
    pub name: String,
    pub strength: f64,
}

/// One passage hit kept for the response, pre-join: its community id,
/// the summary's own fingerprint tag, the ranking evidence, and which
/// lanes surfaced it.
struct RankedSummary {
    id: String,
    fingerprint: Option<String>,
    score: f32,
    text: String,
    paragraph: u32,
    bm25: bool,
    vector: bool,
}

/// [`community_hits`]'s success case: a real artifact was found and
/// searched. Carries everything both callers need to build their own
/// response shape — [`search_communities`]'s `CommunityPage`, #305's
/// `assemble_evidence` communities lane — without either recomputing
/// it.
pub(crate) struct CommunityLaneFound {
    pub(crate) algorithm: String,
    pub(crate) stale: bool,
    pub(crate) recorded_graph: u64,
    pub(crate) hits: Vec<CommunityHit>,
    /// The artifact search's own lane account — `search_communities`
    /// serializes this into `plan.contexts[0].lanes` and uses
    /// `transiently_degraded()` to keep a transiently degraded semantic
    /// lane out of the retrieval cache; #305 folds it into one
    /// coarser `LanePlan`.
    pub(crate) lanes: crate::registry::PassageSearchLanes,
    /// Per-lane hit counts (bm25-only, fused, vector-only), for the
    /// same `taguru_passage_hits_total` metric `search_passages`
    /// feeds — recorded inside [`community_hits`] itself since it is
    /// ordinary per-hit lane accounting, not caching.
    pub(crate) lane_hits: [u64; 3],
}

/// [`community_hits`]'s result: either [`CommunityLaneFound`], or "no
/// artifact" — the manifest `context`, or its manifest record, does not
/// exist. Every OTHER failure (a malformed manifest, an artifact
/// derived from a different source `context`, a read error, or the
/// deadline running out) is returned as a ready-to-serve `Response`
/// instead, identical to what this function's own callers built
/// before this extraction — `search_communities` returns it unchanged;
/// #305's `assemble_evidence` propagates it as the whole call's
/// failure rather than degrading, since ADR 0006 §11 names only "no
/// artifact" as this lane's degrade.
pub(crate) enum CommunityLaneOutcome {
    Found(CommunityLaneFound),
    NoArtifact(String),
}

/// Reclassifies the artifact search's own `io::Error` as a timeout
/// when the budget was also spent by the time it surfaced — logged,
/// not discarded (issue #620), the same reasoning as
/// `search_passages`'s own budget/io-error race. Pulled out on its own
/// so the guard can be `#[mutants::skip]`ped: unlike
/// `search_passages`/`explain_search_passages`/`cross_search_passages`
/// (whose tests force a genuine io::Error by writing straight to a
/// `context`'s passages snapshot before its first touch), this read is
/// the SECOND passage-store touch of one `community_hits` call — the
/// manifest lookup just above it already cached the store, so forcing
/// THAT read to succeed while THIS one fails needs an eviction
/// deterministically timed between the two, which is not otherwise
/// this fix's concern.
#[mutants::skip] // needs this call's own io::Error independent of the manifest read that shares its passage-store cache; not reachable deterministically without an eviction hook
fn community_search_io_failure(
    state: &AppState,
    io_error: std::io::Error,
    deadline: Deadline,
    started_at: Instant,
) -> Response {
    if deadline.expired() {
        tracing::warn!(kind = ?io_error.kind(), "passage read failed under a spent budget");
        return deadline_exceeded(started_at);
    }
    passages_unreadable(state, io_error, started_at)
}

/// The shared half of a communities search: manifest lookup and
/// validation, the artifact search itself, and per-hit membership —
/// everything between a cache miss and a response shape, which
/// [`search_communities`] and #305's `assemble_evidence` both need.
/// Caching, `note_search`, and structured logging stay in each caller,
/// since the two observe this lane differently (one `context` vs. two,
/// and `assemble_evidence` has no retrieval cache of its own for this
/// feature — ADR 0006 §5.4). `current_graph` is the source `context`'s
/// revision the caller already read (`state.context_revision`), passed
/// in rather than re-read here so both callers snapshot it exactly
/// once, before this function's own work begins.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::result_large_err)] // the Err IS the response served next
pub(crate) fn community_hits(
    state: &AppState,
    source_id: &str,
    derived_id: &str,
    query: &str,
    limit: usize,
    semantic_floor: Option<f32>,
    current_graph: u64,
    deadline: Deadline,
    started_at: Instant,
) -> Result<CommunityLaneOutcome, Response> {
    // Display names for the messages only — every lookup below is by id.
    let source_name = state.name_of_stem(source_id);
    let derived = match state.name_of_stem(derived_id) {
        name if name == derived_id => derived_id.to_string(),
        name => format!("{name} ({derived_id})"),
    };
    // No artifact context at all — the shared verdict both the
    // manifest lookup and the artifact search below answer with,
    // since either one finding the context gone means the same thing.
    let no_artifact_context = || {
        CommunityLaneOutcome::NoArtifact(format!(
            "no communities artifact for '{source_name}': context '{derived}' does not \
             exist — run `taguru communities` to build it"
        ))
    };

    // The manifest is the artifact's identity: no artifact context, or
    // an artifact without its record, both answer "build one" rather
    // than an empty result — absence of analysis is not an empty
    // corpus.
    let manifest = tokio::task::block_in_place(|| {
        state.lookup_passages(
            derived_id,
            std::slice::from_ref(&MANIFEST_SOURCE.to_string()),
        )
    });
    let manifest = match manifest {
        None => return Ok(no_artifact_context()),
        Some(Err(io_error)) => return Err(passages_unreadable(state, io_error, started_at)),
        Some(Ok((mut passages, _missing, _))) => match passages.remove(MANIFEST_SOURCE) {
            None => {
                return Ok(CommunityLaneOutcome::NoArtifact(format!(
                    "context '{derived}' holds no '{MANIFEST_SOURCE}' record — run \
                     `taguru communities` to (re)build the artifact"
                )));
            }
            Some(text) => match serde_json::from_str::<CommunitiesManifest>(&text) {
                Err(parse_error) => {
                    return Err(error(
                        ErrorCode::Conflict,
                        format!(
                            "the '{MANIFEST_SOURCE}' record in '{derived}' does not parse \
                             ({parse_error}) — rebuild the artifact with `taguru communities`"
                        ),
                        started_at,
                    ));
                }
                Ok(manifest) => match manifest.judge() {
                    Ok(()) => manifest,
                    Err(judgment) => {
                        return Err(error(
                            ErrorCode::Conflict,
                            format!(
                                "the '{MANIFEST_SOURCE}' record in '{derived}' is not a \
                                 manifest this build reads ({judgment}) — rebuild the \
                                 artifact with `taguru communities`"
                            ),
                            started_at,
                        ));
                    }
                },
            },
        },
    };
    // The manifest records the source's ID (the CLI writes it), compared
    // to the one the caller addressed.
    if manifest.source_context_id != source_id {
        return Err(error(
            ErrorCode::Conflict,
            format!(
                "artifact '{derived}' was derived from context {}, not '{source_name}' \
                 ({source_id})",
                manifest.source_context_id
            ),
            started_at,
        ));
    }
    let stale = manifest.revision.graph != current_graph;
    let facts: BTreeMap<&str, &ManifestCommunity> = manifest
        .communities
        .iter()
        .map(|community| (community.id.as_str(), community))
        .collect();

    // The ranking IS search_passages against the artifact — one extra
    // slot absorbs the manifest source ranking for the query, which is
    // filtered out below. No source filter: the artifact's sources are
    // synthetic `community:{id}` rows that carry no user metadata, so
    // a filter here could only ever exclude everything.
    let outcome = tokio::task::block_in_place(|| {
        state.search_passages(derived_id, query, limit + 1, semantic_floor, None, deadline)
    });
    let found = match outcome {
        None => return Ok(no_artifact_context()),
        Some(Err(io_error)) => {
            return Err(community_search_io_failure(
                state, io_error, deadline, started_at,
            ));
        }
        Some(Ok(found)) => found,
    };

    let mut lane_hits = [0u64; 3];
    let mut ranked: Vec<RankedSummary> = Vec::new();
    for hit in &found.hits {
        let Some(id) = hit.source.strip_prefix(COMMUNITY_SOURCE_PREFIX) else {
            continue;
        };
        ranked.push(RankedSummary {
            id: id.to_string(),
            fingerprint: summary_fingerprint(&hit.record.meta.tags).map(str::to_string),
            score: hit.score,
            text: hit.text.clone(),
            paragraph: hit.index,
            bm25: hit.bm25.is_some(),
            vector: hit.vector.is_some(),
        });
    }
    ranked.truncate(limit);
    for summary in &ranked {
        state
            .metrics()
            .record_passage_hit(summary.bm25, summary.vector);
        match (summary.bm25, summary.vector) {
            (true, false) => lane_hits[0] += 1,
            (true, true) => lane_hits[1] += 1,
            (false, true) => lane_hits[2] += 1,
            (false, false) => {}
        }
    }

    // Membership for the served hits, straight off the artifact's own
    // graph — `contains` edges, strongest members first.
    let members = tokio::task::block_in_place(|| {
        state.read_context(derived_id, |context| {
            ranked
                .iter()
                .map(|summary| {
                    let subject = format!("{COMMUNITY_SOURCE_PREFIX}{}", summary.id);
                    let mut all: Vec<(String, f64)> = context
                        .query(Some(&subject), Some(CONTAINS_LABEL), None)
                        .into_iter()
                        .map(|association| (association.object, association.weight))
                        .collect();
                    all.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()).then_with(|| a.0.cmp(&b.0)));
                    let truncated = all.len() > MEMBERS_PER_HIT;
                    all.truncate(MEMBERS_PER_HIT);
                    (all, truncated)
                })
                .collect::<Vec<_>>()
        })
    });
    let members = match members {
        Ok(members) => members,
        Err(failure) => return Err(access_error(state, failure, derived_id, started_at)),
    };

    let hits: Vec<CommunityHit> = ranked
        .into_iter()
        .zip(members)
        .map(|(summary, (members, members_truncated))| {
            // Manifest facts join by the positional id, which a re-run
            // can reassign: mid-rewrite the summary may already be the
            // new run's while the manifest (written last) is still the
            // old one's. A summary that names its fingerprint takes the
            // facts only from the manifest entry with that same
            // fingerprint; one built before summaries carried it falls
            // back to the id alone and reports no fingerprint.
            let fact = facts.get(summary.id.as_str()).filter(|fact| {
                summary
                    .fingerprint
                    .as_deref()
                    .is_none_or(|own| own == fact.fingerprint)
            });
            CommunityHit {
                level: fact.map(|fact| fact.level),
                parent_id: fact.and_then(|fact| fact.parent.clone()),
                fingerprint: summary.fingerprint,
                concept_count: fact.map(|fact| fact.concept_count),
                community_id: summary.id,
                score: summary.score,
                text: summary.text,
                paragraph: summary.paragraph,
                members: members
                    .into_iter()
                    .map(|(name, strength)| CommunityHitMember { name, strength })
                    .collect(),
                members_truncated,
            }
        })
        .collect();

    Ok(CommunityLaneOutcome::Found(CommunityLaneFound {
        algorithm: manifest.algorithm,
        stale,
        recorded_graph: manifest.revision.graph,
        hits,
        lanes: found.lanes,
        lane_hits,
    }))
}

/// The auth middleware checked the PATH `context`; the artifact is a
/// second read target (a communities artifact) and gets the same
/// per-`context` grant check — otherwise a context-scoped key could read
/// any `context` by naming it here. Shared by `search_communities` and
/// #305's `assemble_evidence` communities lane, the two callers that
/// ever name a second, derived `context` this way. Grants list ids
/// (#966), so the artifact needs its own id in the grant — the id
/// `GET /contexts` shows once the artifact is built.
pub(crate) fn check_derived_scope(
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    source_id: &str,
    derived_id: &str,
    started_at: Instant,
) -> Option<Response> {
    let Some(axum::Extension(grant)) = grant else {
        return None;
    };
    (!grant.allows_context(derived_id)).then(|| {
        error(
            ErrorCode::Forbidden,
            format!(
                "this key's scope does not extend to the artifact context \
                 '{derived_id}' — grant it alongside '{source_id}'"
            ),
            started_at,
        )
    })
}

pub async fn search_communities(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<SearchCommunitiesRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) =
        super::renamed_field_refusal(&[(&request.derived, "derived", "'derived_id'")], started_at)
    {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let limit = clamp(request.limit, 5, MAX_MATCH_LIMIT);
    if let Some(derived_id) = &request.derived_id
        && let Some(refusal) =
            invalid_context_ids("derived_id", std::slice::from_ref(derived_id), started_at)
    {
        return refusal;
    }
    let derived_id = request
        .derived_id
        .clone()
        .unwrap_or_else(|| derived_context_id_of(&id));
    if let Some(refusal) = check_derived_scope(&grant, &id, &derived_id, started_at) {
        return refusal;
    }
    // The source context anchors the staleness verdict; its absence is
    // this verb's 404 whatever the artifact holds.
    let Some(current) = state.context_revision(&id) else {
        return not_found(&id, started_at);
    };
    // Minted before manifest read and search — see `retrieval_key`.
    // The artifact rides the key as a target (passages/config lanes);
    // the SOURCE graph revision rides the params, so a source write
    // re-keys the staleness verdict the cached payload states.
    let key = state.retrieval_key(
        RetrievalCacheOp::SearchCommunities,
        &[derived_id.clone(), id.clone()],
        serde_json::to_string(&(
            "search_communities",
            &request.query,
            limit,
            request.semantic_floor,
            current.graph,
        ))
        .ok(),
    );
    if let Some(key) = &key
        && let Some(found) = state.retrieval_lookup(key)
    {
        replay_cached_search(&state, key, &found);
        if search_log_enabled() {
            tracing::info!(
                target: "taguru::search",
                context = %id,
                op = "search_communities",
                cue = %request.query,
                hits = found.log_hits,
                top_score = f64::from(found.log_top_score),
                cached = true,
                "search",
            );
        }
        return ok(found.payload.as_ref(), started_at);
    }

    let found = match community_hits(
        &state,
        &id,
        &derived_id,
        &request.query,
        limit,
        request.semantic_floor,
        current.graph,
        deadline,
        started_at,
    ) {
        Ok(CommunityLaneOutcome::Found(found)) => found,
        Ok(CommunityLaneOutcome::NoArtifact(reason)) => {
            return error(ErrorCode::NoContext, reason, started_at);
        }
        Err(response) => return response,
    };

    let empty = found.hits.is_empty();
    // One search, one aggregate count: `name` (the real, requested
    // context) is what `note_search` bumps `taguru_searches_total`
    // for. The artifact (the community-detection artifact) still gets its
    // own per-context read row via `note_read` — same as `note_search`
    // would give it — just without a second aggregate increment (#562
    // item 7; the aggregate and per-context families are coupled in
    // one call, `gauges.rs`'s `note_search`, so counting both contexts
    // in it was the only way to update per-context for the artifact too).
    state.note_search(SearchOp::SearchCommunities, &id, empty);
    state.note_read(&derived_id, empty);
    if search_log_enabled() {
        tracing::info!(
            target: "taguru::search",
            context = %id,
            op = "search_communities",
            cue = %request.query,
            hits = found.hits.len(),
            top_score = found.hits.first().map_or(0.0, |hit| f64::from(hit.score)),
            stale = found.stale,
            "search",
        );
    }
    // A transiently degraded semantic lane must not be pinned — the
    // same rule as search_passages.
    let key = key.filter(|_| !found.lanes.transiently_degraded());
    let payload = CommunityPage {
        derived_name: state.name_of_stem(&derived_id),
        derived_id,
        algorithm: found.algorithm,
        stale: found.stale,
        revision: CommunityRevisions {
            recorded_graph: found.recorded_graph,
            current_graph: current.graph,
        },
        // The plan entry names the SOURCE context — the caller asked
        // about it; which artifact answered is `derived_id`'s job.
        plan: SearchPlan {
            contexts: vec![SearchContextPlan::of(
                &id,
                &state.name_of_stem(&id),
                &found.lanes,
                None,
            )],
        },
        hits: found.hits,
    };
    let top_score = payload.hits.first().map_or(0.0, |hit| hit.score);
    let log_hits = payload.hits.len();
    cache_and_serve(
        &state,
        key,
        &payload,
        vec![empty, empty],
        found.lane_hits,
        log_hits,
        top_score,
        None,
        started_at,
    )
}
