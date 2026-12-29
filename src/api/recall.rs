use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::response::Response;

use serde::{Deserialize, Serialize};

use taguru::context::{Association, Context};
use taguru::deadline::Deadline;

use crate::metrics::{ErrorKind, RetrievalCacheOp, SearchOp};
use crate::registry::{AccessError, AppState};
use crate::schema::InstalledSchema;

use super::aliases::{OneOrMany, as_refs, validate_positions};
use super::groups::{scope_allows, scope_refusal};
use super::invalid_context_ids;
use super::{
    AppJson, ContextIdPath, CrossMatchPage, DEFAULT_MATCH_LIMIT, ErrorCode, MAX_MATCH_LIMIT,
    MatchCursor, MatchPage, MatchPlan, access_error, associations_out, bounded_parallel_map,
    cache_and_serve, clamp, cross_associations_out, cross_job_panic, cross_search_concurrency,
    deadline_exceeded, error, group_not_found, invalid_group_ids, not_found, ok, overlong, page,
    replay_cached_search, search_log_enabled,
};

#[derive(Debug, Deserialize)]
pub struct RecallRequest {
    pub cue: String,
    /// Omitted means 100.
    pub limit: Option<usize>,
    /// Resume past a previous page's last match — see [`MatchCursor`].
    pub after: Option<MatchCursor>,
    /// Optional assertion-time window (ADR 0011), half-open
    /// `[since, until)`, epoch seconds — only associations an
    /// in-window source attests, weights re-derived from those
    /// attributions alone. Same contract as passage search's window;
    /// `since >= until` is refused.
    pub since: Option<u64>,
    pub until: Option<u64>,
}

/// GRAPH ops (recall/query) never carry passage lanes — the inert
/// `lane_hits` [`cache_and_serve`] takes on every call in this file
/// (issue #622 finding 5).
const NO_PASSAGE_LANES: [u64; 3] = [0, 0, 0];

/// The shared half of every retrieval-cache probe in this file (issue
/// #622 finding 5, mirrors `sources.rs`'s own `passage_search_cache_probe`
/// from #605): looks the key up, replays a hit's side effects onto the
/// usual counters, and hands the entry back for the caller to log and
/// serve. `tracing::info!` stays with each caller — field names are
/// macro-time identifiers, not runtime strings, so the log line is the
/// one thing that cannot be shared (the same limit
/// `passage_search_cache_probe`'s own doc names).
fn graph_cache_probe(
    state: &AppState,
    key: &Option<crate::registry::RetrievalKey>,
) -> Option<crate::registry::CachedRetrieval> {
    let key = key.as_ref()?;
    let found = state.retrieval_lookup(key)?;
    replay_cached_search(state, key, &found);
    Some(found)
}

pub async fn recall(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<RecallRequest>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Minted before the search on purpose — see `retrieval_key`. The
    // leading tag keeps this variant's keys disjoint from the cross
    // variant's (same op, different response shape); the limit goes in
    // clamped so an omitted limit and an explicit default share one
    // entry.
    let key = state.retrieval_key(
        RetrievalCacheOp::Recall,
        std::slice::from_ref(&id),
        serde_json::to_string(&(
            "recall",
            &request.cue,
            clamp(request.limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT),
            request.after.as_ref(),
            // Distinct windows are distinct entries (ADR 0011 §8); the
            // [graph, passages] lane pair this op already keys on covers
            // the metadata this result now depends on.
            request.since,
            request.until,
        ))
        .ok(),
    );
    if let Some(found) = graph_cache_probe(&state, &key) {
        if search_log_enabled() {
            tracing::info!(
                target: "taguru::search",
                context = %id,
                op = "recall",
                cue = %request.cue,
                hits = found.log_hits,
                cached = true,
                "search",
            );
        }
        return ok(found.payload.as_ref(), started_at);
    }
    let window_names =
        match super::sources::resolve_window(&state, &id, request.since, request.until, started_at)
        {
            Ok(names) => names,
            Err(refusal) => return *refusal,
        };
    match state.read_context(&id, |context| match &window_names {
        None => context.recall(&request.cue),
        Some(names) => {
            let window = context.source_window(names.iter().map(String::as_str));
            context.recall_within(&request.cue, &window)
        }
    }) {
        Ok(result) => {
            let (total, matches) = page(result, request.limit, request.after.as_ref());
            state.note_search(SearchOp::Recall, &id, total == 0);
            if search_log_enabled() {
                tracing::info!(
                    target: "taguru::search",
                    context = %id,
                    op = "recall",
                    cue = %request.cue,
                    hits = total,
                    "search",
                );
            }
            let matches = associations_out(&state, &id, matches);
            cache_and_serve(
                &state,
                key,
                &MatchPage {
                    total,
                    matches,
                    plan: Some(MatchPlan {
                        context_ids: vec![id.clone()],
                    }),
                },
                vec![total == 0],
                NO_PASSAGE_LANES,
                total,
                0.0,
                None,
                started_at,
            )
        }
        Err(failure) => access_error(&state, failure, &id, started_at),
    }
}

/// Vets a cross-`context` search's target list — the directly named
/// `context_ids` plus every `context` the listed `group_ids` reach, nested
/// children included — and returns it deduped: direct ids lead in
/// first-appearance order, `group`-resolved members follow in id
/// order (the tie order the passage merge documents). Refused, in
/// order: naming nothing at all (a search of nothing is a client bug,
/// not an empty result — and emphatically not "every `context`"); either
/// list over the input-items cap; a direct id that is not a context id
/// (a name, say — 400, before any lookup); a direct id beyond the key's
/// grant ([`scope_refusal`] — whole-request, and before existence, so
/// grants cannot probe ids); the first
/// direct id that does not exist (`no_context`, before any `context` is
/// searched); a `group_ids` value that is not a group id (400, before
/// any lookup); and the first `group` id no `group` holds (`no_group` —
/// `group` rows are visible to every key, so that refusal probes
/// nothing). `group`-RESOLVED members beyond the grant are
/// dropped, not refused: a context-scoped key searches its slice of a
/// `group` exactly as `GET /groups` shows it that slice
/// ([`group_entry`]) — refusing would name out-of-grant members and
/// leak what the listing hides. The slice can come up empty; a legal
/// request that resolves to nothing is an empty result, not an error.
///
/// The `no_context` check above is a SNAPSHOT (issue #620): a target
/// can still vanish between this call and the per-target fetch
/// `cross_matches` runs afterward. That later fetch, not this one, is
/// the authoritative answer to "does this `context` still exist" —
/// `resolve_cross_type_schemas` (below) documents the same window for
/// its own per-target lookup, and `cross_matches`'s own doc names what
/// happens when a target loses the race.
pub(super) fn cross_targets(
    state: &AppState,
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    key: &Option<axum::Extension<crate::auth::AuthKey>>,
    context_ids: Vec<String>,
    group_ids: Vec<String>,
    started_at: Instant,
) -> Result<CrossTargets, Box<Response>> {
    if context_ids.is_empty() && group_ids.is_empty() {
        return Err(Box::new(error(
            ErrorCode::InvalidArgument,
            "'context_ids' or 'group_ids' must name at least one target",
            started_at,
        )));
    }
    for (field, count) in [
        ("context_ids", context_ids.len()),
        ("group_ids", group_ids.len()),
    ] {
        if let Some(refusal) = overlong(field, count, started_at) {
            return Err(Box::new(refusal));
        }
    }
    if let Some(refusal) = invalid_context_ids("context_ids", &context_ids, started_at) {
        return Err(Box::new(refusal));
    }
    if let Some(refusal) = invalid_group_ids("group_ids", &group_ids, started_at) {
        return Err(Box::new(refusal));
    }
    let mut seen = BTreeSet::new();
    let mut ids: Vec<String> = context_ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    if let Some(refusal) = scope_refusal(grant, key, &ids, std::iter::empty(), started_at) {
        return Err(Box::new(refusal));
    }
    // A missing listed context refuses now, exactly as the old
    // existence snapshot did.
    for id in &ids {
        if !state.context_id_exists(id) {
            return Err(Box::new(access_error(
                state,
                AccessError::NotFound,
                id,
                started_at,
            )));
        }
    }
    // Resolution is skipped outright when no groups were named: a
    // context-only search must never queue behind a group write's
    // fsync on the groups lock (see the registry field's doc).
    if !group_ids.is_empty() {
        let resolved = match state.resolve_groups(&group_ids) {
            Ok(resolved) => resolved,
            Err(missing) => return Err(Box::new(group_not_found(&missing, started_at))),
        };
        for id in resolved {
            if scope_allows(grant, &id) && seen.insert(id.clone()) {
                ids.push(id);
            }
        }
    }
    let names: Vec<String> = ids.iter().map(|id| state.name_of_stem(id)).collect();
    Ok(CrossTargets {
        names: names.into(),
        ids: ids.into(),
    })
}

/// [`cross_targets`]'s answer: the effective target list, resolved
/// and scope-filtered — the ids every data path, pool, cursor and
/// cache key takes, aligned index-for-index with the display names the
/// wire rows (`context_name`) and the logs show.
pub(super) struct CrossTargets {
    pub(super) names: Arc<[String]>,
    pub(super) ids: Arc<[String]>,
}

/// The cross pool's trim threshold: double the page, so the trim keeps
/// the top `limit` with slack. Any threshold at or above `limit` keeps
/// results identical (the trim itself preserves the top of the pool),
/// which makes the whole predicate invisible to output tests — the
/// unit pin in this file's tests is what holds it in place.
pub(crate) fn cross_pool_needs_trim(pool_len: usize, limit: usize) -> bool {
    pool_len >= limit * 2
}

impl CrossTargets {
    /// id → display name over the aligned lists — ids are unique within
    /// one resolved request (the dedup in [`cross_targets`]), so the
    /// map loses nothing. Display names may repeat; that is why the
    /// pools and cursors key on the id.
    pub(super) fn name_of_id(&self) -> BTreeMap<&str, &str> {
        self.ids
            .iter()
            .map(String::as_str)
            .zip(self.names.iter().map(String::as_str))
            .collect()
    }
}

/// One cross-`context` result page: the pre-cut total, the surviving
/// `(context, association)` pairs in page order, and — aligned with
/// the target list — whether each target's own search came back empty
/// (what the retrieval cache replays through `note_search` on a hit).
type CrossPage = (usize, Vec<(String, Association)>, Vec<bool>);

/// [`MatchCursor`], cross-`context`: `(subject, label, object)` only
/// identifies an edge *within* one `context`'s `edge_ids` map, so two
/// different target `contexts` can each hold an edge with the identical
/// triple — `context_id` joins the key as a fifth field to keep the
/// merged pool's order total (the id, not the display name: names
/// repeat, #965). Every wire match already carries
/// `context_id` ([`CrossMatch`]'s flattened shape), so a client builds
/// this from the last match it received exactly as it builds
/// [`MatchCursor`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossMatchCursor {
    pub weight: f64,
    pub context_id: String,
    pub subject: String,
    pub label: String,
    pub object: String,
}

/// [`CrossMatchCursor`]'s rank key for one pooled `(context id,
/// association)` pair.
fn cross_key<'a>(
    context: &'a str,
    found: &'a Association,
) -> (f64, &'a str, &'a str, &'a str, &'a str) {
    (
        found.weight,
        context,
        found.subject.as_str(),
        found.label.as_str(),
        found.object.as_str(),
    )
}

/// [`rank`], cross-`context`: the same strongest-|weight|-first order
/// with `context` spliced in ahead of the `(subject, label, object)`
/// tiebreak. A separate small function rather than one generalized
/// N-tuple comparator — the two key shapes are concretely different
/// arities, and this codebase prefers explicit small functions over
/// generic machinery built for two call sites.
pub(crate) fn cross_rank(
    a: (f64, &str, &str, &str, &str),
    b: (f64, &str, &str, &str, &str),
) -> std::cmp::Ordering {
    b.0.abs()
        .total_cmp(&a.0.abs())
        .then_with(|| a.1.cmp(b.1))
        .then_with(|| a.2.cmp(b.2))
        .then_with(|| a.3.cmp(b.3))
        .then_with(|| a.4.cmp(b.4))
}

/// [`page_by`], cross-`context`: same cursor-then-sort-then-cut contract,
/// ranked by [`cross_rank`] instead of [`rank`]. Not generic over the
/// pooled shape the way `page_by` is — `targets` is taken directly
/// rather than folded into a `key` closure, since a closure generic
/// enough to cover any `T` would have to name its output's borrows
/// with a single elided lifetime tied to the per-item `&T` it is
/// handed, and `targets` (this function's own parameter, borrowed for
/// its whole call) does not fit that shape: it outlives any one
/// comparison, but a `for<'r> Fn(&'r T) -> (..., &'r str, ...)` bound
/// cannot say so.
pub(super) fn cross_page_by(
    mut matches: Vec<(usize, Association)>,
    limit: Option<usize>,
    after: Option<&CrossMatchCursor>,
    ids: &[String],
) -> (usize, Vec<(usize, Association)>) {
    let total = matches.len();
    let limit = clamp(limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT);
    if let Some(cursor) = after {
        let seat = (
            cursor.weight,
            cursor.context_id.as_str(),
            cursor.subject.as_str(),
            cursor.label.as_str(),
            cursor.object.as_str(),
        );
        matches.retain(|(index, found)| {
            let k = cross_key(&ids[*index], found);
            // Same reasoning as `page_by`: `(context, subject, label,
            // object)` alone already identifies the edge the cursor
            // names, so a weight that moved between pages can never
            // make that same edge outrank its own cursor a second time.
            if (k.1, k.2, k.3, k.4) == (seat.1, seat.2, seat.3, seat.4) {
                return false;
            }
            cross_rank(k, seat) == std::cmp::Ordering::Greater
        });
    }
    matches
        .sort_by(|(ia, a), (ib, b)| cross_rank(cross_key(&ids[*ia], a), cross_key(&ids[*ib], b)));
    matches.truncate(limit);
    (total, matches)
}

/// The shared middle of the cross-`context` graph searches: gather every
/// target's search concurrently ([`bounded_parallel_map`], bounded by
/// [`cross_search_concurrency`]), pool the matches, cut past the
/// limit, and only then tag the survivors with their `context` ids —
/// tagging every match up front would allocate thousands of strings
/// just to throw them away. [`cross_page_by`] makes every cut, so
/// there is exactly one comparator.
///
/// The in-loop cut holds the MEMORY bound: it fires at twice the limit
/// and comes back to the limit, so the pool never holds more than
/// twice the limit plus one target's matches, and each firing discards
/// at least `limit` entries. It filters by the *same* `after` cursor as
/// the closing cut, not `None` — a cursor-blind mid-loop cut would,
/// whenever the cursor sits deep in the ranking, keep only the
/// strongest raw-weight items (exactly the ones that rank *before* the
/// cursor and get discarded at the close anyway) while prematurely
/// discarding the weaker, legitimately-after-cursor items a deep page
/// actually needs. This is safe and exact: "ranks strictly after the
/// cursor" is a pure per-item predicate independent of pool
/// membership, so `retain` commutes with the incremental union the
/// loop performs, and top-K-after-filter stays monotonic under
/// superset growth — whatever a prefix pool's filtered-and-cut
/// survivors exclude, every superset's does too.
///
/// Every target's fetch now lands concurrently rather than in list
/// order, so "the first per-`context` failure aborts the whole response"
/// means the first failure in target-list order once every fetch has
/// landed, not the first one hit in real time — the response is
/// identical either way, since a read has nothing to half-apply and
/// every fetch has to land before any cut can run.
///
/// This is where `cross_targets`'s existence snapshot gets its
/// authoritative answer (issue #620): a target that vanished in the
/// window between the two calls surfaces here as an ordinary
/// [`AccessError::NotFound`](crate::registry::AccessError::NotFound),
/// which `access_error` turns into the same whole-response abort as
/// any other per-target failure — the non-panicking twin of this
/// function's own caught-panic path below (`bounded_parallel_map`'s
/// `Err(panicked)` arm).
async fn cross_matches(
    state: &AppState,
    targets: &CrossTargets,
    op: SearchOp,
    limit: Option<usize>,
    after: Option<&CrossMatchCursor>,
    search: impl Fn(&str, &Context) -> Vec<Association> + Send + Sync + 'static,
    started_at: Instant,
) -> Result<CrossPage, Box<Response>> {
    let ids = &targets.ids;
    let limit = clamp(limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT);
    let permits = cross_search_concurrency().min(ids.len().max(1));
    let owned_ids = Arc::clone(ids);
    let job_state = state.clone();
    let fetched = match bounded_parallel_map(ids.len(), permits, move |index| {
        // The id addresses, and is the key the search closure reports
        // under.
        let id = &owned_ids[index];
        job_state.read_context(id, |context| search(id, context))
    })
    .await
    {
        Ok(fetched) => fetched,
        Err(panicked) => {
            return Err(Box::new(cross_job_panic(
                state,
                &targets.names[panicked.index],
                started_at,
            )));
        }
    };

    let mut total = 0;
    let mut pool: Vec<(usize, Association)> = Vec::new();
    let mut empties = Vec::with_capacity(ids.len());
    for (index, outcome) in fetched.into_iter().enumerate() {
        match outcome {
            Ok(matches) => {
                state.note_search(op, &targets.ids[index], matches.is_empty());
                empties.push(matches.is_empty());
                total += matches.len();
                pool.extend(matches.into_iter().map(|found| (index, found)));
                if cross_pool_needs_trim(pool.len(), limit) {
                    pool = cross_page_by(pool, Some(limit), after, ids).1;
                }
            }
            Err(failure) => {
                return Err(Box::new(access_error(
                    state,
                    failure,
                    &ids[index],
                    started_at,
                )));
            }
        }
    }
    let (_, pool) = cross_page_by(pool, Some(limit), after, ids);
    let tagged = pool
        .into_iter()
        .map(|(index, association)| (ids[index].clone(), association))
        .collect();
    Ok((total, tagged, empties))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrossRecallRequest {
    /// `context` ids (the id column of `GET /contexts`, #965) — no
    /// names, no patterns.
    #[serde(default)]
    pub context_ids: Vec<String>,
    /// `group` ids (the id column of `GET /groups`, #996) — each adds
    /// every `context` it reaches, nested children included. Overlaps,
    /// with `context_ids` or between `groups`, dedupe silently: a
    /// `context` is searched once however many ways it was named.
    #[serde(default)]
    pub group_ids: Vec<String>,
    /// The pre-0.10.0 target keys, which held names; caught only to be
    /// refused by name ([`super::cross_target_rename_refusal`]).
    #[serde(default, skip_serializing)]
    pub contexts: super::RenamedField,
    #[serde(default, skip_serializing)]
    pub groups: super::RenamedField,
    pub cue: String,
    /// Omitted means 100.
    pub limit: Option<usize>,
    /// Resume past a previous page's last match — see
    /// [`CrossMatchCursor`].
    pub after: Option<CrossMatchCursor>,
    /// Declared but refused (ADR 0011 §8 scopes the assertion-time
    /// window to the single-`context` lanes): named here so a windowed
    /// cross call fails loudly instead of running silently unwindowed
    /// — request bodies ignore unknown fields, which would otherwise
    /// turn a typo'd expectation into wrong results.
    pub since: Option<u64>,
    pub until: Option<u64>,
}

/// Refuses a cross-`context` search that asked for an assertion-time
/// window — see the field doc on [`CrossRecallRequest::since`]; the
/// single-`context` lanes are the windowed surface (ADR 0011 §8).
fn refuse_cross_window(
    since: Option<u64>,
    until: Option<u64>,
    started_at: Instant,
) -> Option<Response> {
    (since.is_some() || until.is_some()).then(|| {
        error(
            ErrorCode::InvalidArgument,
            "since/until are not supported on cross-context search — window one context at a time"
                .to_string(),
            started_at,
        )
    })
}

/// [`cross_query`]'s per-target sibling of `query`'s own schema
/// resolution: every target's installed schema (absent entries mean no
/// schema, ADR 0009 §6.3 guard 1), resolved for ALL targets up front —
/// each `schema_of` slow path takes that target's own write lock, so
/// like every other per-`context` lookup this handler needs, it cannot
/// run from inside `cross_matches`'s `read_context` closures. A target
/// that vanished between `cross_targets`'s existence check and here is
/// left absent rather than refused here: the real per-target fetch
/// inside `cross_matches` answers "does this `context` still exist" on
/// its own, and repeating that refusal here would only race it. A load
/// failure aborts the whole response, mirroring `cross_matches`'s own
/// "first per-`context` failure aborts" contract.
///
/// Deliberately sequential, not `bounded_parallel_map`'d like
/// `cross_matches`'s own fan-out (issue #620): `schema_of`'s common
/// case is already resolved without touching disk (a read lock plus an
/// `Arc` clone — see its own doc), so the usual per-target cost this
/// loop pays is cheap and parallelizing it would buy nothing. Only the
/// rare slow path (a context mid-hydration, or a rename's freshly
/// registered entry) falls through to `ensure_hot`, and that path
/// takes THAT target's own write lock — running it from a fan-out
/// would only manufacture contention on a lock nothing else here needs
/// to hold, for a case this loop already runs infrequently.
fn resolve_cross_type_schemas(
    state: &AppState,
    targets: &CrossTargets,
    started_at: Instant,
) -> Result<BTreeMap<String, Arc<InstalledSchema>>, Box<Response>> {
    let mut schemas = BTreeMap::new();
    for (name, id) in targets.names.iter().zip(targets.ids.iter()) {
        match tokio::task::block_in_place(|| state.schema_to_judge_by(id)) {
            None | Some(Ok(None)) => {}
            Some(Ok(Some(schema))) => {
                schemas.insert(id.clone(), schema);
            }
            Some(Err(message)) => {
                // ADR 0008 §7: no span-event field is ever named `error`
                // — tracing-opentelemetry special-cases exactly that
                // name into an exception event / ERROR status. The
                // detail (which can name a filesystem path) rides the
                // message text instead, matching the interpolated style
                // `resolve.rs`'s own provider-failure log already uses.
                tracing::warn!(context = %name, "schema load failed: {message}");
                state.metrics().record_error(ErrorKind::Load);
                return Err(Box::new(error(
                    ErrorCode::Internal,
                    format!("context '{name}' schema could not be loaded — see server logs"),
                    started_at,
                )));
            }
        }
    }
    Ok(schemas)
}

/// [`recall`] across several named `contexts` at once, every match
/// tagged with the `context` it came from. `total` sums the per-`context`
/// match counts, and past the limit the strongest |weight| survives
/// exactly as within one `context` — weights share one scale (evidence
/// mass), so the cut means the same thing across `contexts`. `contexts`
/// are searched concurrently (bounded by [`cross_search_concurrency`]);
/// the first per-`context` failure aborts the whole response (a read has
/// nothing to half-apply).
pub async fn cross_recall(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<CrossRecallRequest>,
) -> Response {
    let started_at = Instant::now();
    // Symmetric with `recall`'s own front-of-handler gate (issue #620):
    // a spent budget is refused before anything runs, not just before
    // the retrieval-cache/search work below.
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    if let Some(refusal) = refuse_cross_window(request.since, request.until, started_at) {
        return refusal;
    }
    if let Some(refusal) =
        super::cross_target_rename_refusal(&request.contexts, &request.groups, started_at)
    {
        return refusal;
    }
    let targets = match cross_targets(
        &state,
        &grant,
        &key,
        request.context_ids,
        request.group_ids,
        started_at,
    ) {
        Ok(targets) => targets,
        Err(refusal) => return *refusal,
    };
    // A second gate: `cross_targets` can do real I/O (`resolve_groups`
    // fsyncs behind the groups lock), so this catches a budget spent
    // during THAT work, not just before it started.
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Keyed on the RESOLVED target list, in effective order: group
    // indirection and the key's scope filtering are already
    // materialized into it, so two credentials share an entry exactly
    // when their grants resolve this request identically — which is
    // when sharing is safe.
    let key = state.retrieval_key(
        RetrievalCacheOp::Recall,
        &targets.ids,
        serde_json::to_string(&(
            "cross_recall",
            &request.cue,
            clamp(request.limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT),
            request.after.as_ref(),
        ))
        .ok(),
    );
    if let Some(found) = graph_cache_probe(&state, &key) {
        if search_log_enabled() {
            tracing::info!(
                target: "taguru::search",
                contexts = %targets.names.join(","),
                op = "recall",
                cue = %request.cue,
                hits = found.log_hits,
                cached = true,
                "search",
            );
        }
        return ok(found.payload.as_ref(), started_at);
    }
    // Computed before `search` moves `cue` out of `request`.
    let cue_log = request.cue.clone();
    let outcome = cross_matches(
        &state,
        &targets,
        SearchOp::Recall,
        request.limit,
        request.after.as_ref(),
        move |_id, context| context.recall(&request.cue),
        started_at,
    )
    .await;
    let (total, page, target_empty) = match outcome {
        Ok(result) => result,
        Err(refusal) => return *refusal,
    };
    if search_log_enabled() {
        tracing::info!(
            target: "taguru::search",
            contexts = %targets.names.join(","),
            op = "recall",
            cue = %cue_log,
            hits = total,
            "search",
        );
    }
    let matches = cross_associations_out(&state, &targets.name_of_id(), page);
    cache_and_serve(
        &state,
        key,
        &CrossMatchPage {
            total,
            matches,
            plan: Some(MatchPlan {
                context_ids: targets.ids.to_vec(),
            }),
        },
        target_empty,
        NO_PASSAGE_LANES,
        total,
        0.0,
        None,
        started_at,
    )
}

#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    pub subject: Option<OneOrMany>,
    pub label: Option<OneOrMany>,
    pub object: Option<OneOrMany>,
    /// ADR 0009 §12: an OR-set of declared types the SUBJECT must carry
    /// (`is_a`-expanded), applied after the position pins, never a
    /// substitute for one — `subject`/`label`/`object` still pin the
    /// query, this only narrows what comes back. Gated by §6.3's single
    /// condition (an installed schema document), not by `mode`; a
    /// schema-free `context` answers empty for any non-empty filter,
    /// exactly as it has no types to filter on.
    pub subject_types: Option<OneOrMany>,
    /// The same filter, applied to the OBJECT side.
    pub object_types: Option<OneOrMany>,
    /// Omitted means 100.
    pub limit: Option<usize>,
    /// Resume past a previous page's last match — see [`MatchCursor`].
    pub after: Option<MatchCursor>,
    /// Optional assertion-time window (ADR 0011) — see
    /// [`RecallRequest::since`]; identical contract on every graph
    /// lane.
    pub since: Option<u64>,
    pub until: Option<u64>,
}

/// Whether `subject_types`/`object_types` name at least one type — the
/// only condition under which `query`/`cross_query` ever resolve a
/// schema document at all, so a filter-free call keeps the exact
/// zero-cost path it always took.
fn has_type_filter(subject_types: &Option<OneOrMany>, object_types: &Option<OneOrMany>) -> bool {
    !as_refs(subject_types).is_empty() || !as_refs(object_types).is_empty()
}

/// The same per-position length cap [`validate_positions`] applies to
/// `subject`/`label`/`object`, extended to the type filters — they are
/// list-shaped input too. Kept separate from `validate_positions`
/// rather than folded in: a type filter is never an anchor (it cannot
/// satisfy "at least one position pinned" on its own).
fn overlong_type_filters(
    subject_types: &Option<OneOrMany>,
    object_types: &Option<OneOrMany>,
    started_at: Instant,
) -> Option<Response> {
    [
        ("subject_types", subject_types),
        ("object_types", object_types),
    ]
    .into_iter()
    .find_map(|(field, position)| overlong(field, as_refs(position).len(), started_at))
}

/// ADR 0009 §12's `query` type filter, applied to `query_any`'s output
/// before paging — so `total` reflects the filtered count, exactly as
/// every other `query`/`recall` cut already does. `schema` is `None`
/// for a `context` with no installed schema document (§6.3 guard 1),
/// under which a non-empty filter can only ever match nothing: no
/// concept in that `context` has ever been typed. Scoped to exactly the
/// concepts these matches mention, on whichever side(s) a filter was
/// asked for — the same narrowest-read discipline
/// `schema::expanded_type_sets` documents.
fn type_filter(
    context: &Context,
    schema: Option<&InstalledSchema>,
    subject_types: &Option<OneOrMany>,
    object_types: &Option<OneOrMany>,
    matches: Vec<Association>,
) -> Vec<Association> {
    let subject_wanted: BTreeSet<&str> = as_refs(subject_types).into_iter().collect();
    let object_wanted: BTreeSet<&str> = as_refs(object_types).into_iter().collect();
    if subject_wanted.is_empty() && object_wanted.is_empty() {
        return matches;
    }
    let Some(schema) = schema else {
        return Vec::new();
    };
    let mut concepts: BTreeSet<&str> = BTreeSet::new();
    if !subject_wanted.is_empty() {
        concepts.extend(matches.iter().map(|assoc| assoc.subject.as_str()));
    }
    if !object_wanted.is_empty() {
        concepts.extend(matches.iter().map(|assoc| assoc.object.as_str()));
    }
    let concepts: Vec<&str> = concepts.into_iter().collect();
    let types = crate::schema::expanded_type_sets(context, schema, &concepts);
    let matches_wanted = |concept: &str, wanted: &BTreeSet<&str>| {
        wanted.is_empty()
            || types
                .get(concept)
                .is_some_and(|declared| declared.iter().any(|t| wanted.contains(t.as_str())))
    };
    matches
        .into_iter()
        .filter(|assoc| {
            matches_wanted(&assoc.subject, &subject_wanted)
                && matches_wanted(&assoc.object, &object_wanted)
        })
        .collect()
}

pub async fn query(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<QueryRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = validate_positions(
        &request.subject,
        &request.label,
        &request.object,
        started_at,
    ) {
        return refusal;
    }
    if let Some(refusal) =
        overlong_type_filters(&request.subject_types, &request.object_types, started_at)
    {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Same shape as `recall`'s key: tagged against the cross variant,
    // pin lists in position order, limit pre-clamped. ADR 0009 §12's
    // type filters ride the same key — a filtered and an unfiltered
    // call for identical positions must never share a cached page.
    let key = state.retrieval_key(
        RetrievalCacheOp::Query,
        std::slice::from_ref(&id),
        serde_json::to_string(&(
            "query",
            as_refs(&request.subject),
            as_refs(&request.label),
            as_refs(&request.object),
            as_refs(&request.subject_types),
            as_refs(&request.object_types),
            clamp(request.limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT),
            request.after.as_ref(),
            // Distinct windows are distinct entries (ADR 0011 §8).
            request.since,
            request.until,
        ))
        .ok(),
    );
    if let Some(found) = graph_cache_probe(&state, &key) {
        if search_log_enabled() {
            tracing::info!(
                target: "taguru::search",
                context = %id,
                op = "query",
                subject = %as_refs(&request.subject).join(","),
                label = %as_refs(&request.label).join(","),
                object = %as_refs(&request.object).join(","),
                hits = found.log_hits,
                cached = true,
                "search",
            );
        }
        return ok(found.payload.as_ref(), started_at);
    }
    // ADR 0009 §12/§6.3: resolved before `read_context` — the same
    // deadlock rule `describe`/`explore` follow (`AppState::hidden_label`'s
    // own doc): `schema_of`'s slow path takes this entry's write lock,
    // which a `read_context` closure already holds the read side of.
    // Skipped entirely when neither filter was asked for.
    let schema = if has_type_filter(&request.subject_types, &request.object_types) {
        match tokio::task::block_in_place(|| state.schema_to_judge_by(&id)) {
            None => return not_found(&id, started_at),
            Some(Ok(schema)) => schema,
            Some(Err(message)) => {
                // ADR 0008 §7: no span-event field is ever named `error`
                // — tracing-opentelemetry special-cases exactly that
                // name into an exception event / ERROR status. The
                // detail (which can name a filesystem path) rides the
                // message text instead, matching the interpolated style
                // `resolve.rs`'s own provider-failure log already uses.
                tracing::warn!(context = %id, "schema load failed: {message}");
                state.metrics().record_error(ErrorKind::Load);
                return error(
                    ErrorCode::Internal,
                    format!("context '{id}' schema could not be loaded — see server logs"),
                    started_at,
                );
            }
        }
    } else {
        None
    };
    let window_names =
        match super::sources::resolve_window(&state, &id, request.since, request.until, started_at)
        {
            Ok(names) => names,
            Err(refusal) => return *refusal,
        };
    match state.read_context(&id, |context| {
        let matches = match &window_names {
            None => context.query_any(
                &as_refs(&request.subject),
                &as_refs(&request.label),
                &as_refs(&request.object),
            ),
            Some(names) => {
                let window = context.source_window(names.iter().map(String::as_str));
                context.query_any_within(
                    &as_refs(&request.subject),
                    &as_refs(&request.label),
                    &as_refs(&request.object),
                    &window,
                )
            }
        };
        type_filter(
            context,
            schema.as_deref(),
            &request.subject_types,
            &request.object_types,
            matches,
        )
    }) {
        Ok(result) => {
            let (total, matches) = page(result, request.limit, request.after.as_ref());
            state.note_search(SearchOp::Query, &id, total == 0);
            if search_log_enabled() {
                tracing::info!(
                    target: "taguru::search",
                    context = %id,
                    op = "query",
                    subject = %as_refs(&request.subject).join(","),
                    label = %as_refs(&request.label).join(","),
                    object = %as_refs(&request.object).join(","),
                    hits = total,
                    "search",
                );
            }
            let matches = associations_out(&state, &id, matches);
            cache_and_serve(
                &state,
                key,
                &MatchPage {
                    total,
                    matches,
                    plan: Some(MatchPlan {
                        context_ids: vec![id.clone()],
                    }),
                },
                vec![total == 0],
                NO_PASSAGE_LANES,
                total,
                0.0,
                None,
                started_at,
            )
        }
        Err(failure) => access_error(&state, failure, &id, started_at),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CrossQueryRequest {
    /// `context` ids (the id column of `GET /contexts`, #965) — no
    /// names, no patterns.
    #[serde(default)]
    pub context_ids: Vec<String>,
    /// `group` ids, resolved and deduped as in [`CrossRecallRequest`].
    #[serde(default)]
    pub group_ids: Vec<String>,
    /// The pre-0.10.0 target keys — see [`CrossRecallRequest::contexts`].
    #[serde(default, skip_serializing)]
    pub contexts: super::RenamedField,
    #[serde(default, skip_serializing)]
    pub groups: super::RenamedField,
    pub subject: Option<OneOrMany>,
    pub label: Option<OneOrMany>,
    pub object: Option<OneOrMany>,
    /// [`QueryRequest::subject_types`], cross-`context` — evaluated
    /// per-target against that target's own installed schema (or none).
    pub subject_types: Option<OneOrMany>,
    /// [`QueryRequest::object_types`], cross-`context`.
    pub object_types: Option<OneOrMany>,
    /// Omitted means 100.
    pub limit: Option<usize>,
    /// Resume past a previous page's last match — see
    /// [`CrossMatchCursor`].
    pub after: Option<CrossMatchCursor>,
    /// Declared but refused — see [`CrossRecallRequest::since`].
    pub since: Option<u64>,
    pub until: Option<u64>,
}

/// [`query`] across several named `contexts` at once — the same
/// cross-`context` contract as [`cross_recall`]: tagged matches, summed
/// `total`, strongest |weight| past the limit, first per-`context`
/// failure aborts.
pub async fn cross_query(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<CrossQueryRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = refuse_cross_window(request.since, request.until, started_at) {
        return refusal;
    }
    if let Some(refusal) =
        super::cross_target_rename_refusal(&request.contexts, &request.groups, started_at)
    {
        return refusal;
    }
    if let Some(refusal) = validate_positions(
        &request.subject,
        &request.label,
        &request.object,
        started_at,
    ) {
        return refusal;
    }
    if let Some(refusal) =
        overlong_type_filters(&request.subject_types, &request.object_types, started_at)
    {
        return refusal;
    }
    // Symmetric with `query`'s own gate (issue #620): checked here,
    // after the free validations above and before `cross_targets`'s
    // I/O, the same position `query` checks it relative to its own
    // pre-search validation.
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let targets = match cross_targets(
        &state,
        &grant,
        &key,
        request.context_ids,
        request.group_ids,
        started_at,
    ) {
        Ok(targets) => targets,
        Err(refusal) => return *refusal,
    };
    // A second gate: `cross_targets` can do real I/O (`resolve_groups`
    // fsyncs behind the groups lock), so this catches a budget spent
    // during THAT work, not just before it started — same reasoning as
    // `cross_recall`'s own second gate.
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Same resolved-target keying as `cross_recall` — see the comment
    // there. ADR 0009 §12's type filters ride the key exactly as they
    // do in `query`.
    let key = state.retrieval_key(
        RetrievalCacheOp::Query,
        &targets.ids,
        serde_json::to_string(&(
            "cross_query",
            as_refs(&request.subject),
            as_refs(&request.label),
            as_refs(&request.object),
            as_refs(&request.subject_types),
            as_refs(&request.object_types),
            clamp(request.limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT),
            request.after.as_ref(),
        ))
        .ok(),
    );
    if let Some(found) = graph_cache_probe(&state, &key) {
        if search_log_enabled() {
            tracing::info!(
                target: "taguru::search",
                contexts = %targets.names.join(","),
                op = "query",
                subject = %as_refs(&request.subject).join(","),
                label = %as_refs(&request.label).join(","),
                object = %as_refs(&request.object).join(","),
                hits = found.log_hits,
                cached = true,
                "search",
            );
        }
        return ok(found.payload.as_ref(), started_at);
    }
    // ADR 0009 §12/§6.3: every target's schema, resolved before
    // `cross_matches` fans out — see `resolve_cross_type_schemas`'s own
    // doc for why it cannot run from inside a target's `read_context`
    // closure. Skipped entirely when neither filter was asked for.
    let schemas = if has_type_filter(&request.subject_types, &request.object_types) {
        match resolve_cross_type_schemas(&state, &targets, started_at) {
            Ok(schemas) => schemas,
            Err(refusal) => return *refusal,
        }
    } else {
        BTreeMap::new()
    };
    // Computed before `search` moves `subject`/`label`/`object` out of
    // `request` — `OneOrMany` has no `Clone` to fall back on.
    let subject_log = as_refs(&request.subject).join(",");
    let label_log = as_refs(&request.label).join(",");
    let object_log = as_refs(&request.object).join(",");
    let outcome = cross_matches(
        &state,
        &targets,
        SearchOp::Query,
        request.limit,
        request.after.as_ref(),
        move |target, context| {
            let matches = context.query_any(
                &as_refs(&request.subject),
                &as_refs(&request.label),
                &as_refs(&request.object),
            );
            type_filter(
                context,
                schemas.get(target).map(Arc::as_ref),
                &request.subject_types,
                &request.object_types,
                matches,
            )
        },
        started_at,
    )
    .await;
    let (total, page, target_empty) = match outcome {
        Ok(result) => result,
        Err(refusal) => return *refusal,
    };
    if search_log_enabled() {
        tracing::info!(
            target: "taguru::search",
            contexts = %targets.names.join(","),
            op = "query",
            subject = %subject_log,
            label = %label_log,
            object = %object_log,
            hits = total,
            "search",
        );
    }
    let matches = cross_associations_out(&state, &targets.name_of_id(), page);
    cache_and_serve(
        &state,
        key,
        &CrossMatchPage {
            total,
            matches,
            plan: Some(MatchPlan {
                context_ids: targets.ids.to_vec(),
            }),
        },
        target_empty,
        NO_PASSAGE_LANES,
        total,
        0.0,
        None,
        started_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContextMeta;

    /// The cross pool's trim predicate, pinned literally: any threshold
    /// at or above 1× keeps results identical (the trim preserves the
    /// top of the pool), so no output test can hold the 2× slack — or
    /// the comparison's direction — in place.
    #[test]
    fn the_cross_pool_trims_at_double_the_page() {
        assert!(cross_pool_needs_trim(10, 5));
        assert!(!cross_pool_needs_trim(9, 5));
        assert!(cross_pool_needs_trim(0, 0));
    }

    /// A fresh, on-disk-backed [`AppState`] — the same construction
    /// `api::groups`'s own `scratch_state` uses, kept local for the
    /// same reason its doc gives: `registry::test_support` is a
    /// private module this file cannot name from outside `registry`.
    fn scratch_state(tag: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-recall-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AppState::boot(dir, usize::MAX, None).unwrap()
    }

    /// A deadline that has already elapsed by the time it is checked —
    /// mirrors `api::groups`'s own `already_expired_deadline`.
    fn already_expired_deadline() -> Deadline {
        let deadline = Deadline::after(std::time::Duration::ZERO);
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert!(deadline.expired(), "a zero budget must read as expired");
        deadline
    }

    /// Regression for issue #620 (所見8): `cross_recall` must refuse a
    /// spent budget before `cross_targets` does any work, symmetric
    /// with `recall`'s own front-of-handler gate. Naming a `context`
    /// that does not exist makes the ordering observable without a
    /// fault-injection hook: if the deadline gate ran only AFTER
    /// `cross_targets` (the pre-fix order), this would answer 404
    /// `no_context` instead of the timeout asserted below.
    #[tokio::test]
    async fn cross_recall_refuses_an_already_expired_deadline_before_resolving_targets() {
        let state = scratch_state("cross-recall-expired");
        let deadline = already_expired_deadline();
        let request = CrossRecallRequest {
            context_ids: vec!["00000000-0000-4000-8000-00000000dead".to_string()],
            group_ids: Vec::new(),
            contexts: Default::default(),
            groups: Default::default(),
            cue: "AAA".to_string(),
            limit: None,
            after: None,
            since: None,
            until: None,
        };

        let response = cross_recall(
            State(state),
            None,
            None,
            axum::Extension(deadline),
            AppJson(request),
        )
        .await;

        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error", "{body}");
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
    }

    /// Regression for issue #620 (所見8): same as the `cross_recall`
    /// test above, for `cross_query` — symmetric with `query`'s own
    /// gate, checked after the free validations and before
    /// `cross_targets`'s I/O.
    #[tokio::test]
    async fn cross_query_refuses_an_already_expired_deadline_before_resolving_targets() {
        let state = scratch_state("cross-query-expired");
        let deadline = already_expired_deadline();
        let request = CrossQueryRequest {
            context_ids: vec!["00000000-0000-4000-8000-00000000dead".to_string()],
            group_ids: Vec::new(),
            contexts: Default::default(),
            groups: Default::default(),
            subject: Some(OneOrMany::One("蔵".to_string())),
            label: None,
            object: None,
            subject_types: None,
            object_types: None,
            limit: None,
            after: None,
            since: None,
            until: None,
        };

        let response = cross_query(
            State(state),
            None,
            None,
            axum::Extension(deadline),
            AppJson(request),
        )
        .await;

        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error", "{body}");
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
    }

    /// issue #620: a target that vanishes in the window between
    /// `cross_targets`'s existence check and `cross_matches`'s own
    /// per-target fetch must abort the whole response, naming that
    /// target — the non-panicking twin of `bounded_parallel_map`'s
    /// caught-panic path (see `cross_matches`'s own doc). Driving that
    /// exact race isn't reachable deterministically, so this calls
    /// `cross_matches` directly with a target that was never created —
    /// the same `AccessError::NotFound` a deleted-mid-race target
    /// would produce, since `read_context` cannot distinguish "never
    /// existed" from "existed, then vanished".
    #[tokio::test(flavor = "multi_thread")]
    async fn cross_matches_names_a_target_that_does_not_exist() {
        let state = scratch_state("missing-target");
        let alive = state.create("alive", ContextMeta::default()).unwrap();
        let targets = CrossTargets {
            names: Arc::from(vec!["alive".to_string(), "ghost".to_string()]),
            // "ghost" resolved to nothing — `cross_targets` keeps the
            // name itself as the id so this fetch stays the
            // authoritative not-found.
            ids: Arc::from(vec![alive, "ghost".to_string()]),
        };

        let outcome = cross_matches(
            &state,
            &targets,
            SearchOp::Recall,
            None,
            None,
            |_name, _context| Vec::new(),
            Instant::now(),
        )
        .await;

        let refusal = *outcome.expect_err("a missing target must abort the response");
        assert_eq!(refusal.status(), axum::http::StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(refusal.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::NoContext.as_str());
        assert!(body["error"].as_str().unwrap().contains("ghost"), "{body}");
    }
}
