//! `POST /contexts/{id}/promote` (ADR 0018): graph-path promotion —
//! the named scratch sources move into an established destination
//! `context` as export → filter → re-head → import → audit, one
//! request, built from the same machinery the manual runbook uses
//! (docs/promotion.html). No LLM anywhere in the path: the scratch's
//! structure is already right, so the transfer is the export/import
//! round trip, never a re-extraction. The judgment points stay with
//! the caller — WHICH sources to promote (this request's input), what
//! to do with the audit's candidates (its output), and when to retire
//! the promoted scratch (`retract_source`, never here).

use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

use axum::extract::State;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use taguru::deadline::Deadline;

use crate::limits::HeavyOpsLimiter;
use crate::metrics::ErrorKind;
use crate::registry::{AccessError, AppState};

use super::consolidation::{
    CONSOLIDATION_DETECTOR, ConsolidationAudit, DEFAULT_COSINE_FLOOR, DEFAULT_DICE_FLOOR,
    DEFAULT_EVIDENCE_CAP, contradiction_section, merge_section, staleness_section,
};
use super::import::{
    ImportOutcome, import_batch_note, import_outcome, import_refusal, quota_refusal_from_apply,
    schema_issues_in_batch, stream_refusal,
};
use super::{
    AppJson, AppQuery, ContextIdPath, ErrorCode, Issue, RefusalDetail, access_error,
    deadline_exceeded, error, key_name, ok_with_issues_total, overlong, truncate_issues,
    validation_error,
};

#[derive(Debug, Deserialize)]
pub struct PromoteRequest {
    /// The destination `context`'s id — must already exist; promote
    /// never creates one.
    pub into: String,
    /// The scratch source ids to promote. Every one must exist in the
    /// promoting `context` (a passage or a live attribution) or the
    /// request refuses whole — under retract-then-apply a mistyped
    /// session id would otherwise no-op silently.
    pub source_ids: Vec<String>,
    /// Omitted means true: after a real apply, the destination gets
    /// the default consolidation audit (ADR 0012 — all three checks,
    /// default ceilings) and its candidates ride back under `audit`.
    pub audit: Option<bool>,
}

/// `?dry_run=true`: preview the same `{batches: [...]}` with nothing
/// written — [`crate::ingest::preview_batch`]'s counts, no audit
/// (nothing landed to audit).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PromoteQuery {
    pub dry_run: bool,
}

/// What one promotion accomplished: `/import`'s per-batch outcome
/// shape (one entry per promoted source, source-id order), the alias
/// accounting, and the landing zone's audit candidates.
#[derive(Serialize)]
pub struct PromoteOutcome {
    pub batches: Vec<ImportOutcome>,
    /// Scratch aliases whose canonical had no live edge in the
    /// promoted slice — left behind, and counted rather than silent
    /// (the export render's own accounting).
    pub aliases_dropped: usize,
    /// The destination's consolidation audit after the apply —
    /// candidates for the caller to judge, never applications. Absent
    /// on `dry_run`, on `audit: false`, and when the audit itself
    /// could not run (`audit_skipped` says why).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit: Option<ConsolidationAudit>,
    /// Why `audit` is absent when it was supposed to run
    /// (`"overloaded"` — the heavy-ops ceiling, `"deadline_exceeded"`,
    /// `"no_context"`, `"metadata_unreadable"`, `"unavailable"`) — the
    /// writes above are already durable by audit time, so an audit
    /// failure degrades to this note instead of failing a request
    /// whose batches landed. `audit_consolidation` re-runs it
    /// standalone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_skipped: Option<&'static str>,
}

#[allow(clippy::too_many_arguments)] // one axum extractor per concern; the router supplies them all
pub async fn promote_sources(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    axum::Extension(heavy_ops): axum::Extension<HeavyOpsLimiter>,
    AppQuery(query): AppQuery<PromoteQuery>,
    AppJson(request): AppJson<PromoteRequest>,
) -> Response {
    let started_at = Instant::now();
    if request.source_ids.is_empty() {
        return error(
            ErrorCode::InvalidArgument,
            "'source_ids' must name at least one source id to promote — choosing which \
             sources are the keepers is the caller's judgment, never a default",
            started_at,
        );
    }
    if let Some(refusal) = overlong("source_ids", request.source_ids.len(), started_at) {
        return refusal;
    }
    // `into` is a context id, like the path's (#965): anything else is
    // refused as one before any other check can misread it.
    if !crate::registry::is_context_id(&request.into) {
        return error(
            ErrorCode::InvalidArgument,
            format!(
                "'into' '{}' is not a context id: it takes the id column of GET /contexts \
                 (a lowercase hyphenated UUID), not the context's name",
                request.into
            ),
            started_at,
        );
    }
    if request.into == id {
        return error(
            ErrorCode::InvalidArgument,
            format!(
                "'into' names the promoting context '{id}' itself — promotion moves \
                 sources into a DIFFERENT, established context"
            ),
            started_at,
        );
    }
    // The reserved export ids are stream artifacts, not sources: the
    // unsourced residual deliberately cannot travel with a promotion
    // (only NAMED sources' shares move), and the empty sentinel labels
    // a header-only batch. Naming either is refused rather than left
    // to surprise — without this, a literal `export:unsourced`
    // attribution (a prior import round trip's residue) would slip
    // through the filter as sourceless weight.
    if let Some(reserved) = [
        taguru::context::UNSOURCED_SOURCE,
        crate::export::EMPTY_SOURCE,
    ]
    .iter()
    .find(|id| request.source_ids.iter().any(|source| source == *id))
    {
        return error(
            ErrorCode::InvalidArgument,
            format!(
                "source id '{reserved}' is reserved by export — promotion moves named \
                 sources' own shares; sourceless weight cannot travel"
            ),
            started_at,
        );
    }
    // The destination lives in the BODY, out of the route-level
    // authorization check's reach — a context-scoped key is judged
    // here instead, before anything applies (`/import`'s discipline).
    if let Some(axum::Extension(grant)) = &grant
        && !grant.allows_context(&request.into)
    {
        return validation_error(
            ErrorCode::Forbidden,
            format!(
                "key '{}' has no grant on context '{}' ('into'); nothing was applied",
                key_name(&key),
                request.into
            ),
            RefusalDetail {
                integrity: Some("nothing_written"),
                ..Default::default()
            },
            started_at,
        );
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Promote never creates the destination — checked up front so a
    // typo'd name refuses before the scratch is even materialized (a
    // deletion between here and the apply is still caught: the create
    // blocks are stripped below, so `apply_batch` answers NoContext).
    if !state.context_id_exists(&request.into) {
        return validation_error(
            ErrorCode::NoContext,
            format!(
                "context '{}' ('into') does not exist — promotion lands in an \
                 established context and never creates one; create it first",
                request.into
            ),
            RefusalDetail {
                integrity: Some("nothing_written"),
                retryable_after_correction: Some(true),
                ..Default::default()
            },
            started_at,
        );
    }
    let requested: BTreeSet<String> = request.source_ids.iter().cloned().collect();
    let snapshot = match tokio::task::block_in_place(|| state.export_context(&id, deadline)) {
        Ok(snapshot) => snapshot,
        Err(failure) => return access_error(&state, failure, &id, started_at),
    };
    // Every requested id must exist in the scratch — as a passage or a
    // live attribution — or the request refuses whole, naming the
    // absentees path-addressed. Nothing has been written yet.
    let available = crate::export::available_sources(&snapshot);
    let issues: Vec<Issue> = request
        .source_ids
        .iter()
        .enumerate()
        .filter(|(_, source)| !available.contains(source.as_str()))
        .map(|(index, source)| {
            Issue::unknown_reference(
                format!("source_ids[{index}]"),
                format!("'{source}' stored in context '{id}' as a passage or a live attribution"),
            )
        })
        .collect();
    if !issues.is_empty() {
        // Pre-truncated via `truncate_issues` (issue #623 finding 5) —
        // the message below already names the true total, and passing
        // it as `issues_total` tells `validation_error` not to also
        // truncate and append its own "(N issues total; showing the
        // first 20)", which would otherwise print the same count twice
        // in one string. `associations_refusal` (`api/associations.rs`)
        // and `store_passages` (`sources.rs`) follow the same shape.
        let (issues, total) = truncate_issues(issues);
        return validation_error(
            ErrorCode::NoSource,
            format!(
                "{total} of the named source id(s) exist(s) nowhere in context '{id}' — \
                 under retract-then-apply a mistyped id would no-op silently, so the \
                 whole request refuses instead; nothing was applied",
            ),
            RefusalDetail {
                issues,
                issues_total: Some(total),
                integrity: Some("nothing_written"),
                retryable_after_correction: Some(true),
                ..Default::default()
            },
            started_at,
        );
    }
    // The transfer IS the export/import round trip: filter the
    // snapshot to the keepers, render an ordinary import stream headed
    // at the destination, parse it back, apply batch by batch.
    let filtered = crate::export::filter_to_sources(snapshot, &requested);
    let rendered = match tokio::task::block_in_place(|| {
        crate::export::render(&request.into, &filtered, deadline)
    }) {
        Ok(rendered) => rendered,
        // The reserved-id refusal above leaves the deadline as
        // render's only reachable error here; the fallback keeps a
        // future render error honest rather than mislabeled.
        Err(message) => return render_refusal(message, deadline, started_at),
    };
    let mut stream = match crate::ingest::parse_stream(rendered.stream.as_bytes()) {
        Ok(stream) => stream,
        // Unreachable by construction — the stream is our own render —
        // but a refusal here must not pretend anything was applied.
        Err(message) => {
            state.metrics().record_error(ErrorKind::Io);
            return error(
                ErrorCode::Internal,
                format!("promotion stream failed to re-parse: {message}"),
                started_at,
            );
        }
    };
    let total = stream.batches.len();
    let outcome = tokio::task::block_in_place(|| {
        let mut outcomes: Vec<ImportOutcome> = Vec::with_capacity(total);
        // `warn`-mode schema violations from the DESTINATION's schema,
        // accumulated exactly as `/import` accumulates them.
        let mut warn_issues: Vec<Issue> = Vec::new();
        let mut warn_total: usize = 0;
        // Dry run only: what earlier batches of this stream would have
        // interned by the time each batch applies for real — see
        // [`crate::ingest::PreviewSeeds`].
        let mut seeds = crate::ingest::PreviewSeeds::default();
        for (index, batch) in stream.batches.iter_mut().enumerate() {
            // Promotion lands in an established context, never mints
            // one — see [`crate::ingest::Batch::strip_create`].
            batch.strip_create();
            if deadline.expired() || injected_promote_loop_expiry() {
                return Err(Box::new(budget_refusal(
                    index,
                    total,
                    batch,
                    outcomes.len(),
                    query.dry_run,
                    started_at,
                )));
            }
            let applied = if query.dry_run {
                let previewed = crate::ingest::preview_batch(&state, batch, &seeds);
                if previewed.is_ok() {
                    seeds.absorb(batch);
                }
                previewed
            } else {
                batch.carry_annotations_from(&id);
                crate::ingest::apply_batch(&state, batch, deadline)
            };
            match applied {
                Ok(applied) => {
                    // Retract-then-apply into the destination is as
                    // destructive as an import, and both context and
                    // source live in the body — one audit line each,
                    // naming the scratch the truth came FROM.
                    tracing::info!(
                        target: "taguru::audit",
                        key = %key_name(&key),
                        from = %id,
                        context = %batch.context_id,
                        source = %batch.source,
                        retracted = applied.retracted,
                        associations = applied.associations,
                        dry_run = query.dry_run,
                        "promote source applied",
                    );
                    outcomes.push(import_outcome(batch, &applied));
                    warn_total += applied.schema_violations;
                    // Unconditional extend-then-truncate: each batch's
                    // own issues are already capped, so the transient
                    // overshoot is bounded at one batch's worth — and
                    // unlike a length guard there is no boundary
                    // comparison whose off-by-one the truncate would
                    // silently mask.
                    warn_issues.extend(schema_issues_in_batch(index, applied.schema_issues));
                    warn_issues.truncate(crate::api::MAX_LISTED_ISSUES);
                }
                Err(refusal) => {
                    // The success line's twin (#1212): a refused batch
                    // past its first write leaves the source half-
                    // applied under an open import marker, and the
                    // context and source still live only in the body.
                    if !query.dry_run && refusal.wrote_anything() {
                        tracing::info!(
                            target: "taguru::audit",
                            key = %key_name(&key),
                        from = %id,
                            context = %batch.context_id,
                            source = %batch.source,
                            ops_written = refusal.ops_written(),
                            reason = %refusal.text(),
                            "promote source refused",
                        );
                    }
                    // Caught here, not by the generic Access arm below
                    // (issue #623 finding 6), for the same reason
                    // `import.rs`'s own loop catches it: an over-quota
                    // destination is no fault of the request, so the
                    // generic Access arm's bare message and
                    // correction-shaped "fixing the scratch" wording
                    // do not fit it.
                    if let Some(response) = quota_refusal_from_apply(
                        &refusal,
                        index,
                        total,
                        batch,
                        outcomes.len(),
                        query.dry_run,
                        QUOTA_NEXT_STEP,
                        started_at,
                    ) {
                        return Err(Box::new(response));
                    }
                    let note = import_batch_note(
                        index,
                        total,
                        batch,
                        outcomes.len(),
                        query.dry_run,
                        ("would be refused", "refused"),
                        (
                            "fixing the scratch (or the destination) and re-running the \
                             preview is exact",
                            "fixing the scratch (or the destination) and re-calling \
                             promote is exact (each source file replaces its predecessor)",
                        ),
                    );
                    return Err(Box::new(import_refusal(
                        &state,
                        batch,
                        refusal,
                        &note,
                        index,
                        outcomes.len(),
                        query.dry_run,
                        started_at,
                    )));
                }
            }
        }
        Ok((outcomes, warn_issues, warn_total))
    });
    let (outcomes, warn_issues, warn_total) = match outcome {
        Ok(applied) => applied,
        Err(refusal) => return *refusal,
    };
    // The landing zone's audit (runbook step 4), bundled so the step
    // people skip runs by default — candidates only; judging them and
    // applying judgments stay ordinary follow-up calls. By this point
    // every batch above is durable, so an audit failure degrades to
    // `audit_skipped` instead of failing a request that already wrote.
    // The audit is the request's only heavy half (ADR 0012 §8: every
    // consolidation section is O(edges) or worse), so it alone spends
    // a heavy-ops permit — `audit_drift`'s conditional pattern — held
    // for the whole `landing_audit` call; at the ceiling it degrades
    // (`"overloaded"`) rather than shedding the completed write.
    let (audit, audit_skipped) = if query.dry_run || !request.audit.unwrap_or(true) {
        (None, None)
    } else {
        match heavy_ops.try_acquire() {
            Err(_shed) => (None, Some("overloaded")),
            Ok(_permit) => {
                match tokio::task::block_in_place(|| landing_audit(&state, &request.into, deadline))
                {
                    Ok(audit) => (Some(audit), None),
                    Err(reason) => (None, Some(reason)),
                }
            }
        }
    };
    ok_with_issues_total(
        PromoteOutcome {
            batches: outcomes,
            aliases_dropped: rendered.aliases_dropped,
            audit,
            audit_skipped,
        },
        warn_issues,
        warn_total,
        started_at,
    )
}

/// The destination's consolidation audit with `audit_consolidation`'s
/// own defaults — all three checks, limit 100, evidence cap
/// [`DEFAULT_EVIDENCE_CAP`], floors [`DEFAULT_DICE_FLOOR`]/
/// [`DEFAULT_COSINE_FLOOR`]. Tuned re-runs belong to the standalone
/// endpoint (fingerprint reuse makes them cheap); the error is a
/// machine-readable reason for [`PromoteOutcome::audit_skipped`],
/// never a refusal.
fn landing_audit(
    state: &AppState,
    into: &str,
    deadline: Deadline,
) -> Result<ConsolidationAudit, &'static str> {
    // `into` is the destination's id, which the audit reads are keyed
    // on. One that stopped resolving — a delete won the race — is the
    // same "no_context" degrade a deleted destination always was.
    let hidden = state.hidden_label(into);
    let effective: HashMap<String, u64> = match state.source_effective_times(into) {
        None => return Err("no_context"),
        Some(Err(io_error)) => {
            tracing::warn!(context = %into, "source metadata read failed: {io_error}");
            state.metrics().record_error(ErrorKind::Load);
            return Err("metadata_unreadable");
        }
        Some(Ok(map)) => map,
    };
    let merge = merge_section(
        state,
        into,
        DEFAULT_DICE_FLOOR,
        DEFAULT_COSINE_FLOOR,
        DEFAULT_EVIDENCE_CAP,
        100,
        hidden,
        deadline,
    )
    .map_err(audit_skip_reason)?;
    let contradiction = state
        .read_context(into, |context| {
            contradiction_section(context, &effective, 100, deadline)
        })
        .and_then(std::convert::identity)
        .map_err(audit_skip_reason)?;
    let staleness = state
        .read_context(into, |context| {
            staleness_section(context, &effective, 0, 100, deadline)
        })
        .and_then(std::convert::identity)
        .map_err(audit_skip_reason)?;
    Ok(ConsolidationAudit {
        detector: CONSOLIDATION_DETECTOR.to_string(),
        merge: Some(merge),
        contradiction: Some(contradiction),
        staleness: Some(staleness),
    })
}

/// Maps a render failure onto the response. Reachable only when the
/// budget dies inside the render (the reserved-id refusal runs before
/// it, so the Conflict fallback is future-proofing, not a live path).
#[mutants::skip] // both arms need a deadline that expires mid-render; timing cannot be pinned deterministically in tests
fn render_refusal(message: String, deadline: Deadline, started_at: Instant) -> Response {
    if deadline.expired() {
        deadline_exceeded(started_at)
    } else {
        error(ErrorCode::Conflict, message, started_at)
    }
}

/// The advisory `stream_refusal`'s two halves take when a promote
/// batch was refused for being over its destination's storage quota
/// (issue #623 finding 6). `import.rs`'s own `QUOTA_NEXT_STEP` says
/// "context"/"re-POSTing the remaining stream"; this says
/// "destination"/"re-calling promote" — the two never merge into one
/// shared constant since promote's target is never the source stream's
/// own `context`.
const QUOTA_NEXT_STEP: (&str, &str) = (
    "re-running the preview against a shrunk destination is exact",
    "retracting or compacting the destination (or raising its quota), then \
     re-calling promote is exact (each source file replaces its predecessor)",
);

// Test-only countdown that makes the apply loop's deadline check report
// expired after `remaining` batches have landed — `import.rs`'s
// `expire_schema_loop_after` for this loop. A real budget can only be
// raced against wall-clock time, which faster CI hardware outruns.
#[cfg(test)]
thread_local! {
    static EXPIRE_PROMOTE_LOOP_AFTER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn expire_promote_loop_after(remaining: u32) {
    EXPIRE_PROMOTE_LOOP_AFTER.with(|cell| cell.set(Some(remaining)));
}

#[cfg(test)]
fn injected_promote_loop_expiry() -> bool {
    EXPIRE_PROMOTE_LOOP_AFTER.with(|cell| match cell.get() {
        Some(0) => {
            cell.set(None);
            true
        }
        Some(remaining) => {
            cell.set(Some(remaining - 1));
            false
        }
        None => false,
    })
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — mirrors api.rs's injected_deadline_race
fn injected_promote_loop_expiry() -> bool {
    false
}

/// The refusal a budget spent partway through the apply loop answers —
/// `/import`'s own resumable-prefix contract, promote's wording.
fn budget_refusal(
    index: usize,
    total: usize,
    batch: &crate::ingest::Batch,
    landed: usize,
    dry_run: bool,
    started_at: Instant,
) -> Response {
    stream_refusal(
        index,
        total,
        batch,
        landed,
        dry_run,
        ErrorCode::Timeout,
        "request exceeded its budget partway through the promotion \
         (TAGURU_REQUEST_TIMEOUT_SECS tunes this)",
        (
            "re-running the preview with more time or fewer sources is exact",
            "re-calling promote with the same sources is exact (each source file replaces its \
             predecessor)",
        ),
        started_at,
    )
}

#[mutants::skip] // every arm needs the audit to fail AFTER a durable apply — a deadline dying between the two, or the destination vanishing mid-request; neither race can be pinned deterministically in tests
fn audit_skip_reason(failure: AccessError) -> &'static str {
    match failure {
        AccessError::DeadlineExceeded => "deadline_exceeded",
        AccessError::NotFound => "no_context",
        _ => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContextMeta;

    fn scratch_state(tag: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-promote-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AppState::boot(dir, usize::MAX, None).unwrap()
    }

    /// `budget_refusal`: the apply loop's per-batch deadline check
    /// trips after the first batch has landed — a resumable-prefix 408
    /// that names how many batches are durable, and the batches after
    /// the cut never land.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_budget_spent_mid_loop_refuses_with_the_landed_prefix() {
        let state = scratch_state("budget-refusal");
        state.create("scratch", ContextMeta::default()).unwrap();
        state.create("perm", ContextMeta::default()).unwrap();
        let scratch = state.id_of("scratch");
        let perm = state.id_of("perm");
        let stream: String = (0..3)
            .map(|i| {
                format!(
                    "{{\"type\": \"source\", \"context_id\": \"{scratch}\", \"id\": \"s{i}\"}}\n\
                     {{\"passage\": \"段落 {i}\"}}\n"
                )
            })
            .collect();
        let seeded = super::super::import::import_batch(
            State(state.clone()),
            None,
            None,
            axum::Extension(Deadline::unbounded()),
            AppQuery(super::super::import::ImportQuery::default()),
            super::super::AppBytes(axum::body::Bytes::from(stream)),
        )
        .await;
        assert_eq!(seeded.status(), 200);

        expire_promote_loop_after(1);
        let response = promote_sources(
            State(state.clone()),
            ContextIdPath(scratch),
            None,
            None,
            axum::Extension(Deadline::unbounded()),
            axum::Extension(HeavyOpsLimiter::new(1)),
            AppQuery(PromoteQuery::default()),
            AppJson(PromoteRequest {
                into: perm.clone(),
                source_ids: vec!["s0".into(), "s1".into(), "s2".into()],
                audit: Some(false),
            }),
        )
        .await;

        assert_eq!(response.status(), 408);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("budget partway through the promotion"),
            "{body}"
        );
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 1, "{body}");

        // The claim checked against what actually landed: the first
        // source moved, the ones after the cut did not.
        let wanted = vec!["s0".to_string(), "s1".to_string(), "s2".to_string()];
        let (passages, missing, _) = state.lookup_passages(&perm, &wanted).unwrap().unwrap();
        assert!(passages.contains_key("s0"), "{passages:?}");
        assert_eq!(missing, ["s1", "s2"], "{passages:?}");
    }

    /// #1212: a promoted batch refused after its first write leaves an
    /// audit line naming the scratch it came from, as a landed one does;
    /// one refused at its quota admission, having written nothing,
    /// leaves none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_refused_after_its_first_write_leaves_an_audit_line() {
        const CAPPED: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";
        let dir = std::env::temp_dir().join(format!(
            "taguru-api-promote-refused-audit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot_with(
            dir,
            usize::MAX,
            None,
            crate::registry::BootOptions {
                context_quotas: std::collections::HashMap::from([(
                    CAPPED.to_string(),
                    crate::registry::ContextQuota {
                        storage_bytes: Some(1),
                        cache_bytes: None,
                    },
                )]),
                ..crate::registry::BootOptions::default()
            },
        )
        .unwrap();
        state.create("scratch", ContextMeta::default()).unwrap();
        state.create("perm", ContextMeta::default()).unwrap();
        state
            .create_if_absent(CAPPED, "capped", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let scratch = state.id_of("scratch");
        let perm = state.id_of("perm");
        let promote = |into: String| {
            promote_sources(
                State(state.clone()),
                ContextIdPath(scratch.clone()),
                None,
                None,
                axum::Extension(Deadline::unbounded()),
                axum::Extension(HeavyOpsLimiter::new(1)),
                AppQuery(PromoteQuery::default()),
                AppJson(PromoteRequest {
                    into,
                    source_ids: vec!["s0".into()],
                    audit: Some(false),
                }),
            )
        };
        let seeded = super::super::import::import_batch(
            State(state.clone()),
            None,
            None,
            axum::Extension(Deadline::unbounded()),
            AppQuery(super::super::import::ImportQuery::default()),
            super::super::AppBytes(axum::body::Bytes::from(format!(
                "{{\"type\": \"source\", \"context_id\": \"{scratch}\", \"id\": \"s0\"}}\n\
                 {{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \"weight\": 1.0}}\n\
                 {{\"subject\": \"蔵\", \"label\": \"産地\", \"object\": \"灘\", \"weight\": 1.0}}\n"
            ))),
        )
        .await;
        assert_eq!(seeded.status(), 200);
        assert_eq!(promote(CAPPED.to_string()).await.status(), 200);
        let logs = crate::registry::test_support::capture_logs(tracing::Level::INFO);

        let over_quota = promote(CAPPED.to_string()).await;
        assert_eq!(over_quota.status(), 507);
        assert!(
            !logs.text().contains("promote source refused"),
            "a batch refused before its first write leaves no line: {}",
            logs.text()
        );

        crate::registry::force_write_rejection_at_op(false, 1);
        let response = promote(perm.clone()).await;

        assert_eq!(response.status(), 507);
        let text = logs.text();
        let line = text
            .lines()
            .find(|line| line.contains("promote source refused"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(line.contains("taguru::audit"), "{line}");
        assert!(line.contains(&format!("from={scratch}")), "{line}");
        assert!(line.contains(&format!("context={perm}")), "{line}");
        assert!(line.contains("source=s0"), "{line}");
        assert!(line.contains("ops_written=1"), "{line}");
    }
}
