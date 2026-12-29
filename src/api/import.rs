use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use taguru::context::AliasError;
use taguru::deadline::Deadline;

use crate::groups::BeyondGrant;
use crate::ingest::AliasRejection;
use crate::metrics::ErrorKind;
use crate::registry::{AccessError, AppState};

use super::groups::{beyond_grant_text, scope_refusal, scoped_member_contexts};
use super::{
    AppBytes, AppQuery, ContextIdPath, ErrorCode, GroupIdPath, Issue, RefusalDetail, access_error,
    access_error_noted, collected_validation_message, deadline_exceeded, error, group_not_found,
    key_name, nesting_error_code, ok, ok_with_issues_total, truncate_issues, validation_error,
};

/// `POST /import`'s query string.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ImportQuery {
    /// Report what the stream would do without writing anything — no
    /// `context` created, no source retracted, nothing stored. See
    /// [`crate::ingest::preview_batch`] for which counts are exact and
    /// which are advisory.
    pub dry_run: bool,
}

/// What `POST /import` accomplished — the same numbers the CLI's
/// per-file report line carries.
#[derive(Serialize)]
pub struct ImportOutcome {
    pub context_id: String,
    pub source_id: String,
    pub created: bool,
    pub retracted: usize,
    pub associations: usize,
    pub aliases: usize,
    pub passage_stored: bool,
    /// A stored passage for this source was retracted with no replacement
    /// in the batch — `passage_stored: false` alone cannot tell "never
    /// had one" from "just erased one", so callers get this explicitly.
    pub passage_dropped: bool,
    pub questions_stored: usize,
    pub questions_dropped: usize,
    pub sections_stored: usize,
    pub sections_dropped: usize,
    pub locators_stored: usize,
    pub locators_dropped: usize,
    /// Annotations the batch brought whose id the `context` did not
    /// already hold (ADR 0067); the rest were standing and stay as
    /// they are, so a repeat import reports 0.
    pub annotations_stored: usize,
    /// Association paragraph locators dropped for naming a spot the
    /// batch's passage split does not have — the association itself
    /// still landed. Reported like `questions_dropped`/`sections_dropped`.
    pub association_paragraphs_dropped: usize,
    /// `warn`-mode schema violations this batch's associations raised
    /// (ADR 0009 §8.3) — the true count, surviving the response
    /// envelope's own `issues` truncation. Always 0 for `off`, no
    /// schema, or `strict` (a `strict` violation refuses the batch
    /// instead, so it never reaches an `ImportOutcome` at all).
    pub schema_violations: usize,
}

/// What a `POST /import` body accomplished — one [`ImportOutcome`] per
/// batch, in stream order. Every import answers this shape, a
/// single-batch body included: one shape to parse, not two.
#[derive(Serialize)]
pub struct ImportStreamOutcome {
    pub batches: Vec<ImportOutcome>,
    /// One entry per `schema` record, stream order — absent
    /// entirely for a stream that carried none, keeping the
    /// pre-schema response byte-identical (ADR 0009 §13).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub schemas: Vec<SchemaImportOutcome>,
    /// One entry per `group` record, stream order — absent
    /// entirely for a stream that carried none, keeping the pre-`group`
    /// response byte-identical.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupImportOutcome>,
}

/// What installing one `schema` record accomplished. No
/// outcome verb (unlike [`GroupImportOutcome`]'s "created"/"replaced"/
/// "unchanged"): `put_schema` cannot itself distinguish an install
/// from a no-op PUT of the identical document, and a guessed verb
/// would be worse than none (ADR 0009 §13).
#[derive(Serialize)]
pub struct SchemaImportOutcome {
    pub context_id: String,
    pub mode: &'static str,
    pub types: usize,
    pub relations: usize,
}

/// `pub(crate)`: `import --json` reuses this to build the exact same
/// shape `POST /import`'s response carries, from the same
/// [`crate::schema::SchemaDocument`] [`crate::ingest::
/// apply_schema_record`] returns — one computation, not two that
/// could drift.
pub(crate) fn schema_import_outcome(
    context_id: &str,
    document: &crate::schema::SchemaDocument,
) -> SchemaImportOutcome {
    SchemaImportOutcome {
        context_id: context_id.to_string(),
        mode: document.mode.as_str(),
        types: document.types.len(),
        relations: document.relations.len(),
    }
}

/// What restoring one `group` record accomplished. A restore is a
/// replace of the whole record; the label says what it replaced.
#[derive(Serialize)]
pub struct GroupImportOutcome {
    /// The record's id — the `group` it restored (#996).
    pub id: String,
    pub name: String,
    /// `"created"` | `"replaced"` | `"unchanged"` — the last says the
    /// standing record already matched, so nothing was rewritten.
    pub outcome: &'static str,
    /// Member counts of the record as restored.
    pub contexts: usize,
    pub groups: usize,
}

impl GroupImportOutcome {
    /// The report row for one restored record — `POST /import` and
    /// `import --json` both build it here, so the two cannot drift.
    pub(crate) fn of(
        record: &crate::groups::StoredGroup,
        outcome: crate::registry::GroupRestoreOutcome,
    ) -> Self {
        GroupImportOutcome {
            id: record.id.clone(),
            name: record.name.clone(),
            outcome: outcome.as_str(),
            contexts: record.context_ids.len(),
            groups: record.group_ids.len(),
        }
    }
}

/// `pub(crate)`: `import --json` (issue #371) reuses this to build the
/// exact same shape `POST /import`'s response carries, from the same
/// `Batch`/`Applied` inputs `report()`'s human line already reads —
/// one computation, not two that could drift.
pub(crate) fn import_outcome(
    batch: &crate::ingest::Batch,
    applied: &crate::ingest::Applied,
) -> ImportOutcome {
    ImportOutcome {
        context_id: batch.context_id.clone(),
        source_id: batch.source.clone(),
        created: applied.created,
        retracted: applied.retracted,
        associations: applied.associations,
        aliases: applied.aliases,
        passage_stored: applied.passage_stored,
        passage_dropped: applied.passage_dropped,
        questions_stored: applied.questions_stored,
        questions_dropped: applied.questions_dropped,
        sections_stored: applied.sections_stored,
        sections_dropped: applied.sections_dropped,
        locators_stored: applied.locators_stored,
        locators_dropped: applied.locators_dropped,
        annotations_stored: applied.annotations_stored,
        association_paragraphs_dropped: applied.association_paragraphs_dropped,
        schema_violations: applied.schema_violations,
    }
}

/// Names one predicted alias rejection (issue #182) as a path-addressed
/// [`Issue`]: `batches[{index}]` locates which stream element failed,
/// the alias namespace and spelling locate the mapping, and the kind
/// mirrors what [`AliasError`] itself distinguishes.
fn alias_rejection_issue(batch_index: usize, rejection: &AliasRejection) -> Issue {
    let path = format!(
        "batches[{batch_index}].{}['{}']",
        rejection.namespace.as_str(),
        rejection.alias
    );
    match rejection.error {
        AliasError::UnknownCanonical => Issue::unknown_reference(
            path,
            format!(
                "'{}' already interned as a concept or label this source file's associations use",
                rejection.canonical
            ),
        ),
        AliasError::Conflict => Issue::conflict(
            path,
            format!("resolves to '{}'", rejection.canonical),
            "already resolves to a different record",
        ),
        AliasError::Full(_) => {
            Issue::conflict(path, "context capacity available", "context is full")
        }
    }
}

/// Extends `schema::schema_issues`' batch-relative paths
/// (`associations[{i}]...`, `labels['{alias}']`) with the stream
/// position [`crate::ingest::predicted_schema_rejection`] itself has no
/// way to know (ADR 0009 §8.2's import grammar,
/// `batches[{b}].associations[{a}]...`) — the schema twin of
/// [`alias_rejection_issue`]'s own `batches[{index}]` prefix. Shared by
/// both the strict-refusal arm below and the warn-mode success path, so
/// the two present identical `Issue` values for the same violation (ADR
/// 0009 §8.3).
pub(super) fn schema_issues_in_batch(batch_index: usize, issues: Vec<Issue>) -> Vec<Issue> {
    issues
        .into_iter()
        .map(|issue| Issue {
            path: format!("batches[{batch_index}].{}", issue.path),
            ..issue
        })
        .collect()
}

/// The `integrity` verdict for a mid-stream import refusal (issue
/// #182): `nothing_written` when no batch before this one landed (or
/// this is a `dry_run`, which never writes anything at all regardless
/// of how many batches "previewed clean"), otherwise a
/// `durable_prefix` naming exactly how many did — never implying a
/// subset of THIS batch's own writes was accepted, since every batch
/// is all-or-nothing.
pub(super) fn stream_integrity(
    previewed_or_landed: usize,
    dry_run: bool,
) -> (&'static str, Option<usize>) {
    if dry_run || previewed_or_landed == 0 {
        ("nothing_written", None)
    } else {
        ("durable_prefix", Some(previewed_or_landed))
    }
}

/// The refusal a budget spent partway through [`import_batch`]'s loop
/// answers: each landed batch is durable (retract-then-apply), so the
/// stop is a resumable prefix — the note names the position, and the
/// [`stream_integrity`] fields carry the same claim machine-readably.
pub(super) fn import_budget_refusal(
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
        "request exceeded its budget partway through a multi-source import \
         (TAGURU_REQUEST_TIMEOUT_SECS tunes this)",
        (
            "re-running the preview with more time or a narrower stream is exact",
            "re-POSTing the remaining stream is exact (each source file replaces its \
             predecessor)",
        ),
        started_at,
    )
}

/// Maps one batch's [`ApplyRefusal`](crate::ingest::ApplyRefusal) onto
/// the response, `note` naming which batch of a stream refused (empty
/// for a single-batch body, keeping that path's responses exactly as
/// they were). `batch_index` and `durable_batches` (batches before this
/// one that already landed) feed the structured detail (issue #182) the
/// two provably-atomic arms (`NoContext`, `Rejected`) can carry;
/// `Partial`/`Io`/`Access` cannot prove how much of THIS batch landed,
/// so their prose stays the only account, as before.
#[allow(clippy::too_many_arguments)] // the batch's stream position, spread flat like call_inner's outer context
pub(super) fn import_refusal(
    state: &AppState,
    batch: &crate::ingest::Batch,
    refusal: crate::ingest::ApplyRefusal,
    note: &str,
    batch_index: usize,
    durable_batches: usize,
    dry_run: bool,
    started_at: Instant,
) -> Response {
    match refusal {
        // The five AccessError arms — status, metric, message — live
        // in access_error_noted; import just supplies the batch note.
        crate::ingest::ApplyRefusal::Access(failure) => {
            access_error_noted(state, failure, &batch.context_id, note, started_at)
        }
        // The same statuses and metrics, but this batch already
        // retracted its source's old version, so the shared arm's
        // "nothing was applied" would be false here.
        crate::ingest::ApplyRefusal::AccessPartway {
            passage_stored,
            applied,
            error: failure,
        } => {
            if applied > 0 {
                state.note_write(&batch.context_id);
            }
            let passage = if passage_stored {
                "its passage is stored, "
            } else {
                ""
            };
            let note = format!(
                "{note}the source file is applied only in part ({passage}{applied} operation(s) \
                 are applied, and any earlier version of the source is withdrawn), then: "
            );
            match failure {
                AccessError::Unpersisted(message) => {
                    state.metrics().record_error(ErrorKind::WalRefused);
                    error(
                        ErrorCode::Internal,
                        format!("{note}write not persisted: {message}"),
                        started_at,
                    )
                }
                failure => access_error_noted(state, failure, &batch.context_id, &note, started_at),
            }
        }
        crate::ingest::ApplyRefusal::AnnotationsUnpersisted { applied, message } => {
            if applied > 0 {
                state.note_write(&batch.context_id);
            }
            state.metrics().record_error(ErrorKind::Io);
            error(ErrorCode::Internal, format!("{note}{message}"), started_at)
        }
        refusal @ crate::ingest::ApplyRefusal::NoContext(_) => {
            let (integrity, durable_batches) = stream_integrity(durable_batches, dry_run);
            validation_error(
                ErrorCode::NoContext,
                format!("{note}{}", refusal.text()),
                RefusalDetail {
                    issues: vec![Issue::missing(
                        format!("batches[{batch_index}].create"),
                        "a create block, since the named context does not exist yet",
                    )],
                    issues_total: None,
                    integrity: Some(integrity),
                    durable_batches,
                    retryable_after_correction: Some(true),
                },
                started_at,
            )
        }
        refusal @ (crate::ingest::ApplyRefusal::Io(_)
        | crate::ingest::ApplyRefusal::IoBeforeWrite(_)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("{note}{}", refusal.text()),
                started_at,
            )
        }
        crate::ingest::ApplyRefusal::Partial {
            applied,
            message,
            full,
        } => {
            // The batch got partway: what landed counts as a write,
            // and the status keeps the capacity/conflict distinction
            // every partial write reports.
            if applied > 0 {
                state.note_write(&batch.context_id);
            }
            let code = if full {
                ErrorCode::StorageFull
            } else {
                ErrorCode::Conflict
            };
            error(code, format!("{note}{message}"), started_at)
        }
        // Predicted before anything mutated — no create, no marker,
        // no retraction, so unlike `Partial` above there is no write
        // to note.
        crate::ingest::ApplyRefusal::Rejected(rejection) => {
            let (integrity, durable_batches) = stream_integrity(durable_batches, dry_run);
            let issue = alias_rejection_issue(batch_index, &rejection);
            let message = format!("{note}{}", rejection.text());
            validation_error(
                ErrorCode::Conflict,
                message,
                RefusalDetail {
                    issues: vec![issue],
                    issues_total: None,
                    integrity: Some(integrity),
                    durable_batches,
                    retryable_after_correction: Some(true),
                },
                started_at,
            )
        }
        // Predicted before anything mutated, same position as
        // `Rejected` above — no create, no marker, no retraction, so
        // there is no write to note here either. ADR 0009 §8.1: a
        // reserved-label collision is a namespace conflict (409, like
        // an alias `Conflict`); a domain/range violation is a refused
        // value (400).
        crate::ingest::ApplyRefusal::Schema(rejection) => {
            let (integrity, durable_batches) = stream_integrity(durable_batches, dry_run);
            let code = if rejection.reserved {
                ErrorCode::Conflict
            } else {
                ErrorCode::InvalidArgument
            };
            // The rejection's list is complete (#863); the wire gets
            // MAX_LISTED_ISSUES of it with the true total beside them,
            // in the prose and in `issues_total` alike.
            let what = rejection.what();
            let (listed, total) = truncate_issues(rejection.issues);
            let message = format!(
                "{note}{}",
                collected_validation_message(what, &listed, total)
            );
            let issues = schema_issues_in_batch(batch_index, listed);
            validation_error(
                code,
                message,
                RefusalDetail {
                    issues,
                    issues_total: Some(total),
                    integrity: Some(integrity),
                    durable_batches,
                    retryable_after_correction: Some(true),
                },
                started_at,
            )
        }
    }
}

/// Maps a refused `group` restore onto the response — the `group` half of
/// [`import_refusal`]. `groups` apply after every batch and schema
/// record, so the note says what already landed; re-POSTing the
/// stream is exact (batches replace their sources, records their
/// `groups`).
///
/// `integrity` speaks for EVERYTHING durable by then, the way
/// [`schema_import_refusal`]'s does: the `batches_landed` batches, the
/// `schemas_landed` schema records (installed before the group phase
/// began — a stream may carry no batch at all), and the group records
/// the restore itself already published before an `Io` fault or a
/// spent budget stopped it, whole or trimmed
/// ([`crate::registry::RestoreGroupsError::applied`] and
/// [`crate::registry::RestoreGroupsError::trimmed`] — the `Io` record
/// itself included when its rename landed and only the directory fsync
/// failed: its `.group` file is there, and the next boot registers it).
/// `durable_batches` still names only the batch count — a schema or
/// group record is not a batch, and a resuming client keys on it to
/// know how many batches to skip.
pub(super) fn restore_refusal(
    state: &AppState,
    refusal: crate::registry::RestoreGroupsError,
    batches_landed: usize,
    schemas_landed: usize,
    started_at: Instant,
) -> Response {
    use crate::registry::RestoreGroupsError;
    let code = match &refusal {
        RestoreGroupsError::InvalidName | RestoreGroupsError::Duplicate(_) => {
            ErrorCode::InvalidArgument
        }
        RestoreGroupsError::NoSuchContext { .. } => ErrorCode::NoContext,
        RestoreGroupsError::NoSuchChild { .. } => ErrorCode::NoGroup,
        RestoreGroupsError::OverCap { .. } => ErrorCode::OverLimit,
        RestoreGroupsError::Nesting(violation) => nesting_error_code(violation),
        RestoreGroupsError::Io { .. } => {
            state.metrics().record_error(ErrorKind::Io);
            ErrorCode::Internal
        }
        // A spent budget is not a server fault — the batch-loop timeout
        // records no error either, and the client resumes by re-POSTing.
        RestoreGroupsError::Timeout { .. } => ErrorCode::Timeout,
    };
    let integrity = if batches_landed + schemas_landed + refusal.applied() + refusal.trimmed() == 0
    {
        "nothing_written"
    } else {
        "durable_prefix"
    };
    let durable_batches = (batches_landed > 0).then_some(batches_landed);
    // A budget that ran out mid-restore, or a record that would not
    // persist, leaves a resumable prefix — some group records may have
    // landed, and the batches before them did — and neither is a
    // refusal a corrected stream resolves, so neither claims
    // `retryable_after_correction`. The validation arms, by contrast,
    // wrote nothing in the group phase (`restore_groups` validates the
    // whole set before applying any of it), so whatever is durable is
    // the batches and schema records before it (issue #182).
    match &refusal {
        RestoreGroupsError::Timeout { .. } => validation_error(
            code,
            format!(
                "group restore exceeded its budget with {batches_landed} source file(s) durable \
                 (TAGURU_REQUEST_TIMEOUT_SECS tunes this); {}",
                refusal.text()
            ),
            RefusalDetail {
                integrity: Some(integrity),
                durable_batches,
                ..Default::default()
            },
            started_at,
        ),
        RestoreGroupsError::Io { .. } => validation_error(
            code,
            format!(
                "group restore failed to persist with {batches_landed} source file(s) durable; {}",
                refusal.text()
            ),
            RefusalDetail {
                integrity: Some(integrity),
                durable_batches,
                ..Default::default()
            },
            started_at,
        ),
        _ => validation_error(
            code,
            format!(
                "group records refused with every source file landed ({batches_landed} durable); \
                 fixing the stream and re-POSTing it whole is exact: {}",
                refusal.text()
            ),
            RefusalDetail {
                integrity: Some(integrity),
                durable_batches,
                retryable_after_correction: Some(true),
                ..Default::default()
            },
            started_at,
        ),
    }
}

fn restore_beyond_grant_refusal(
    key: &Option<axum::Extension<crate::auth::AuthKey>>,
    batches_landed: usize,
    schemas_landed: usize,
    started_at: Instant,
) -> Response {
    let integrity = if batches_landed + schemas_landed == 0 {
        "nothing_written"
    } else {
        "durable_prefix"
    };
    validation_error(
        ErrorCode::Forbidden,
        format!(
            "{}; no group record was applied, and {batches_landed} source file(s) and \
             {schemas_landed} schema record(s) are durable",
            beyond_grant_text(key)
        ),
        RefusalDetail {
            integrity: Some(integrity),
            durable_batches: (batches_landed > 0).then_some(batches_landed),
            ..Default::default()
        },
        started_at,
    )
}

/// Maps one `schema` record's [`crate::ingest::SchemaApplyError`]
/// onto the response — the schema twin of [`import_refusal`], simpler
/// because `put_schema` is atomic (no partial-write "how much of this
/// one record landed" question a batch's own refusal has to answer).
/// Every batch of the stream already landed durably by the time a
/// schema record is even reached; nothing past this record (later
/// schemas, every `group`) applies.
pub(super) fn schema_import_refusal(
    state: &AppState,
    context: &str,
    failure: crate::ingest::SchemaApplyError,
    durable_batches_count: usize,
    applied_schemas: usize,
    started_at: Instant,
) -> Response {
    // `integrity` must reflect everything durable so far in the
    // stream, batches AND any schema record that installed before
    // this one failed — `put_schema` is atomic, so an earlier schema
    // of the same stream can already be durably persisted even when
    // zero batches landed (a schemas-only stream). `durable_batches`
    // itself still names only the batch count: a schema is not a
    // batch, and folding the two into one number would mislead a
    // client that uses this field to know how many batches to skip on
    // a corrected resend.
    let integrity = if durable_batches_count + applied_schemas == 0 {
        "nothing_written"
    } else {
        "durable_prefix"
    };
    let durable_batches = (durable_batches_count > 0).then_some(durable_batches_count);
    match &failure {
        crate::ingest::SchemaApplyError::NoContext => validation_error(
            ErrorCode::NoContext,
            format!(
                "schema record: context '{context}' {failure} — nothing past this point \
                 was applied"
            ),
            RefusalDetail {
                issues: vec![Issue::missing(
                    format!("context '{context}'"),
                    "an earlier source file of this stream (or a previous request) creating it, \
                     since a schema record's context must already exist",
                )],
                issues_total: None,
                integrity: Some(integrity),
                durable_batches,
                retryable_after_correction: Some(true),
            },
            started_at,
        ),
        crate::ingest::SchemaApplyError::ReservedAlias(_) => validation_error(
            ErrorCode::InvalidArgument,
            format!(
                "schema record: context '{context}' {failure} — nothing past this point \
                 was applied"
            ),
            RefusalDetail {
                integrity: Some(integrity),
                durable_batches,
                retryable_after_correction: Some(true),
                ..Default::default()
            },
            started_at,
        ),
        crate::ingest::SchemaApplyError::Load(_) => {
            // Unlike `put_schema`'s own Load arm (`src/api/schema.rs`),
            // this event's target is not `taguru::search` — ADR 0008
            // §8's one OTel export exclusion — so it reaches the
            // export layer whenever OTLP is enabled. The detail can
            // name a filesystem path (forbidden by §8) and the context
            // name is never recorded on an event either (§8's
            // per-item rule), so only a low-cardinality reason rides
            // the trace; the response text below still names the
            // context, since the CALLER already sent it.
            tracing::warn!(
                taguru.reason = "schema_load_failed",
                "import schema record failed"
            );
            state.metrics().record_error(ErrorKind::Load);
            error(
                ErrorCode::Internal,
                format!(
                    "schema record: context '{context}' could not be loaded — see server \
                     logs; every source file before it is durable"
                ),
                started_at,
            )
        }
        crate::ingest::SchemaApplyError::Io(_) => {
            tracing::warn!(
                taguru.reason = "schema_write_failed",
                "import schema record failed"
            );
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!(
                    "schema record: context '{context}' schema not persisted — see server \
                     logs; every source file before it is durable"
                ),
                started_at,
            )
        }
    }
}

// Test-only deterministic fault injection for the schema-record loop's
// per-iteration deadline check (issue #620): mirrors `api::groups`'s
// own `expire_fingerprint_loop_after` — a real deadline landing
// between two in-memory iterations cannot be raced reliably, so a
// regression test that needs the check to fire partway through arms
// this instead.
#[cfg(test)]
thread_local! {
    static EXPIRE_SCHEMA_LOOP_AFTER: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn expire_schema_loop_after(remaining: u32) {
    EXPIRE_SCHEMA_LOOP_AFTER.with(|cell| cell.set(Some(remaining)));
}

#[cfg(test)]
fn injected_schema_loop_expiry() -> bool {
    EXPIRE_SCHEMA_LOOP_AFTER.with(|cell| match cell.get() {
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
fn injected_schema_loop_expiry() -> bool {
    false
}

/// The refusal a budget spent partway through the schema-record loop
/// answers (issue #620) — [`import_budget_refusal`]'s twin for this
/// second phase of the stream, which previously had no deadline check
/// at all: a stream carrying many `schema` records could run
/// past `TAGURU_REQUEST_TIMEOUT_SECS` entirely, since each record's
/// `put_schema` (`context` hydration plus two fsyncs) is not free.
/// Accounting mirrors [`schema_import_refusal`]'s own: `durable_batches`
/// names only the batch count (a schema is not a batch), `integrity`
/// folds in `applied_schemas` too, since an earlier schema record of
/// this same stream can already be durable when the budget runs out on
/// a later one.
pub(super) fn schema_import_budget_refusal(
    index: usize,
    total: usize,
    context: &str,
    durable_batches_count: usize,
    applied_schemas: usize,
    started_at: Instant,
) -> Response {
    let integrity = if durable_batches_count + applied_schemas == 0 {
        "nothing_written"
    } else {
        "durable_prefix"
    };
    let durable_batches = (durable_batches_count > 0).then_some(durable_batches_count);
    validation_error(
        ErrorCode::Timeout,
        format!(
            "schema record {} of {total} (context '{context}') not attempted — request \
             exceeded its budget partway through a multi-record schema install \
             (TAGURU_REQUEST_TIMEOUT_SECS tunes this); every source file and schema record \
             before it is durable",
            index + 1,
        ),
        RefusalDetail {
            integrity: Some(integrity),
            durable_batches,
            ..Default::default()
        },
        started_at,
    )
}

/// The "N batches already landed" prefix a multi-batch import prepends
/// to a mid-stream failure — shared by the deadline-exhaustion and the
/// refused-batch cases in [`import_batch`]'s loop, which differ only in
/// the verb for THIS batch and the exact fix to name. A single-batch
/// stream has nothing before it to report, so the note is empty.
pub(super) fn import_batch_note(
    index: usize,
    total: usize,
    batch: &crate::ingest::Batch,
    done: usize,
    dry_run: bool,
    verb: (&str, &str),
    next_step: (&str, &str),
) -> String {
    if total <= 1 {
        return String::new();
    }
    let (verb, clause, next_step) = if dry_run {
        (
            verb.0,
            "previewed clean (dry_run=true; nothing is written)",
            next_step.0,
        )
    } else {
        (verb.1, "landed durably", next_step.1)
    };
    format!(
        "source file {} of {total} (context '{}', source '{}') {verb} — the {done} source file(s) \
         before it {clause}; {next_step}: ",
        index + 1,
        batch.context_id,
        batch.source,
    )
}

/// The shared skeleton behind every mid-stream budget/quota refusal
/// (issue #622 finding 1): [`import_batch_note`]'s prefix, then
/// [`stream_integrity`]'s verdict, then a [`validation_error`] wrapping
/// a [`RefusalDetail`] naming it — the same three-step shape
/// `import_budget_refusal`, the batch loop's own quota check, and
/// `promote.rs`'s `budget_refusal`/`quota_refusal` each used to build
/// independently, differing only in `code`, `body`, and `next_step`'s
/// two halves (dry-run vs real).
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_refusal(
    index: usize,
    total: usize,
    batch: &crate::ingest::Batch,
    landed: usize,
    dry_run: bool,
    code: ErrorCode,
    body: impl std::fmt::Display,
    next_step: (&str, &str),
    started_at: Instant,
) -> Response {
    let note = import_batch_note(
        index,
        total,
        batch,
        landed,
        dry_run,
        ("not previewed", "not attempted"),
        next_step,
    );
    let (integrity, durable_batches) = stream_integrity(landed, dry_run);
    validation_error(
        code,
        format!("{note}{body}"),
        RefusalDetail {
            integrity: Some(integrity),
            durable_batches,
            ..Default::default()
        },
        started_at,
    )
}

/// The advisory `stream_refusal`'s two halves take when a batch was
/// refused for being over its `context`'s storage quota (issue #623
/// finding 6), given by [`quota_refusal_from_apply`]. Never
/// correction-shaped like `import_refusal`'s generic advisory: unlike
/// every other stream refusal, nothing about the request itself is
/// wrong, so the advice only ever shrinks the target or raises its
/// quota.
const QUOTA_NEXT_STEP: (&str, &str) = (
    "re-running the preview against a shrunk context is exact",
    "retracting or compacting the context (or raising its quota), then \
     re-POSTing the remaining stream is exact (each source file replaces its \
     predecessor)",
);

/// Reroutes `apply_batch`'s storage-quota refusal onto the
/// [`stream_refusal`] shape (issue #623 finding 6), instead of
/// `import_refusal`'s generic `Access` arm —
/// bare message, no structured `integrity`/`durable_batches`, and a
/// correction-shaped advisory that doesn't fit an uncorrectable
/// condition. `None` for every other [`crate::ingest::ApplyRefusal`],
/// so the loop's ordinary dispatch still applies to those. `next_step`
/// is threaded in rather than always [`QUOTA_NEXT_STEP`] so
/// `promote.rs` can share this with its own "destination" wording.
#[allow(clippy::too_many_arguments)]
pub(super) fn quota_refusal_from_apply(
    refusal: &crate::ingest::ApplyRefusal,
    index: usize,
    total: usize,
    batch: &crate::ingest::Batch,
    landed: usize,
    dry_run: bool,
    next_step: (&str, &str),
    started_at: Instant,
) -> Option<Response> {
    let crate::ingest::ApplyRefusal::Access(AccessError::QuotaExceeded(message)) = refusal else {
        return None;
    };
    Some(stream_refusal(
        index,
        total,
        batch,
        landed,
        dry_run,
        ErrorCode::StorageFull,
        message.clone(),
        next_step,
        started_at,
    ))
}

/// Serializes v0.9.7 `POST /import` bodies — see [`import_batch`].
static LEGACY_IMPORTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `POST /import` — the batch-file contract (docs/import.html) over
/// HTTP: the body IS one batch file — or a whole stream of batches,
/// as `GET /contexts/{id}/export` renders — applied to the live
/// server with the same validate-first, retract-then-apply semantics
/// as `taguru import`. Each batch states one source's complete truth,
/// so bulk loads and restores reach a running server without a
/// downtime window. The body cap, auth, timeout, and rate limit apply
/// as on any endpoint; embeddings ride the next flush
/// (`TAGURU_EMBED_AUTO`) exactly as live writes do.
///
/// `schema` records (ADR 0009 §13) ride the same stream and
/// install AFTER every batch, BEFORE any `group` — a schema record's
/// `context` may exist only because a batch of this same body just
/// created it, and a schema landing before `groups` restore lets a
/// `group`'s own member-existence check see the `context` as its final
/// self. Each schema record is independent (one `context` each), so the
/// first one that fails refuses the request right there; unlike
/// `groups`' whole-set validation, later schema records and every `group`
/// are simply never reached.
///
/// `group` records ride the same stream and apply LAST — after
/// every batch, wherever they sat — so a `group` and the member
/// `contexts` it names can travel in one body in any order. Restoring a
/// record replaces the whole `group`; the set is validated whole and a
/// refusal applies no `group`, with every batch already durable.
///
/// The response is `{batches: [...]}` in stream order — a single-batch
/// body answers the same shape with one entry, a stream that carried
/// schema records adds `schemas: [...]`, and one that carried `group`
/// records adds `groups: [...]`. A refusal partway through a stream
/// stops there — the batches before it landed durably, and because
/// every batch is retract-then-apply, re-POSTing the whole corrected
/// stream is exact, never
/// double-counted.
///
/// A body in the v0.9.7 release's export format (`taguru_batch`
/// headers naming contexts, name-addressed `taguru_schema` and
/// `taguru_group` records) is migration input (ADR 0057): its names
/// settle on ids against this instance's registry first — a name one
/// standing `context`/`group` carries reuses its id, an absent one is
/// minted, a name several carry refuses 409 `conflict` — and the body
/// then runs as the current-format stream that makes. A context-scoped
/// key's names settle only on the contexts its grant covers, and a name
/// none of them carries refuses 403 `forbidden` naming just that name
/// — the same answer whether or not it exists beyond the grant. Under
/// `?dry_run=true` the ids an absent name would get are minted for the
/// preview only; the real import mints its own.
///
/// `?dry_run=true` reports the same `{batches: [...]}` shape without
/// writing anything — parsing and scope checks still run in full, so a
/// malformed or forbidden stream is refused exactly as it would be for
/// real. Each batch's checks are seeded with what the batches before
/// it would intern, create, assert as types, declare as aliases and
/// replace ([`crate::ingest::PreviewSeeds`]), so a
/// restore whose aliases trail their canonicals — every export — and
/// a fresh-name restore's post-first batches preview clean, exactly
/// as they apply. Two counts per batch, `associations` and `aliases`,
/// are optimistic (see [`crate::ingest::preview_batch`]); every other
/// field is exact. `schema` and `group` records are both
/// a known gap: they apply through a path (`put_schema`,
/// `restore_groups`) that dry-run does not preview, so a stream
/// carrying either is parsed and scope-checked like normal but not
/// previewed — the response omits `schemas`/`groups` entirely rather
/// than report a guess.
pub async fn import_batch(
    State(state): State<AppState>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppQuery(query): AppQuery<ImportQuery>,
    AppBytes(body): AppBytes,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // ADR 0057: a v0.9.7 body settles its names on ids against the
    // registry it sees, and applies them later; two such bodies naming
    // the same absent context would each mint an id for it. One at a
    // time per process, so each resolves against what the one before
    // it wrote (a current-format body carries its own ids and never
    // waits here). The guard lives until the response is built.
    let _legacy_turn = if crate::ingest::is_legacy_stream(&body) {
        Some(LEGACY_IMPORTS.lock().await)
    } else {
        None
    };
    let stream = match crate::ingest::parse_any_stream(&body[..]) {
        Ok(crate::ingest::ParsedStream::Current(stream)) => stream,
        // ADR 0057: a v0.9.7 export stream names its contexts and
        // groups; they settle on ids against this instance's registry
        // here, before any write, so everything below judges and
        // applies an ordinary current-format stream. A refusal (an
        // ambiguous name, a name nothing creates) leaves the instance
        // untouched. A context-scoped key's names settle only on the
        // contexts its grant covers (`resolve_legacy`'s doc): resolving
        // against the whole registry first and judging the grant after
        // would answer a name beyond the grant 403-with-its-id, an
        // absent one 404, and a beyond-the-grant namesake 409 — an
        // existence oracle the grant checks below exist to deny.
        Ok(crate::ingest::ParsedStream::Legacy(legacy)) => {
            let scope = grant.as_ref().map(|axum::Extension(grant)| grant);
            match crate::ingest::resolve_legacy(&state, vec![legacy], scope) {
                Ok(mut streams) => streams.pop().expect("one stream in, one stream out"),
                Err(refusal) => {
                    use crate::ingest::LegacyRefusal;
                    // An out-of-grant name takes the grant refusal's
                    // shape (the checks below): the key named, only
                    // what the caller sent echoed, and no correction
                    // implied — the stream is not wrong, the key is
                    // short of a grant.
                    let (code, retryable_after_correction, message) = match &refusal {
                        LegacyRefusal::OutOfGrant { .. } => (
                            ErrorCode::Forbidden,
                            None,
                            format!("key '{}': {}", key_name(&key), refusal.text()),
                        ),
                        LegacyRefusal::Ambiguous { .. } | LegacyRefusal::DuplicateGroup(_) => {
                            (ErrorCode::Conflict, Some(true), refusal.text())
                        }
                        LegacyRefusal::NoContext { .. } => {
                            (ErrorCode::NoContext, Some(true), refusal.text())
                        }
                        LegacyRefusal::NoGroup { .. } => {
                            (ErrorCode::NoGroup, Some(true), refusal.text())
                        }
                    };
                    return validation_error(
                        code,
                        message,
                        RefusalDetail {
                            integrity: Some("nothing_written"),
                            retryable_after_correction,
                            ..Default::default()
                        },
                        started_at,
                    );
                }
            }
        }
        // Line-numbered, like the CLI's validation pass. Nothing in the
        // stream has been touched yet — a fixed-up resend is exact.
        Err(message) => {
            return validation_error(
                ErrorCode::MalformedRequest,
                message,
                RefusalDetail {
                    integrity: Some("nothing_written"),
                    retryable_after_correction: Some(true),
                    ..Default::default()
                },
                started_at,
            );
        }
    };
    // Import's contexts live in the BODY, out of the route-level
    // authorization check's reach — a context-scoped key is judged
    // here instead, before anything applies.
    if let Some(axum::Extension(grant)) = &grant
        && let Some(refused) = stream
            .batches
            .iter()
            .find(|batch| !grant.allows_context(&batch.context_id))
    {
        return validation_error(
            ErrorCode::Forbidden,
            format!(
                "key '{}' has no grant on context '{}' (source '{}'); nothing \
                 was applied",
                key_name(&key),
                refused.context_id,
                refused.source
            ),
            RefusalDetail {
                integrity: Some("nothing_written"),
                ..Default::default()
            },
            started_at,
        );
    }
    // Schema records are judged by the same context grant as a batch,
    // before anything applies — one step earlier than the group check
    // just below, since schemas install before groups restore (ADR
    // 0009 §13).
    if let Some(axum::Extension(grant)) = &grant
        && let Some((context_id, _)) = stream
            .schemas
            .iter()
            .find(|(context_id, _)| !grant.allows_context(context_id))
    {
        return validation_error(
            ErrorCode::Forbidden,
            format!(
                "key '{}' has no grant on context '{}' (a schema record); nothing \
                 was applied",
                key_name(&key),
                context_id
            ),
            RefusalDetail {
                integrity: Some("nothing_written"),
                ..Default::default()
            },
            started_at,
        );
    }
    // Group records are judged the way every group write is: by the
    // context closure — the standing record's and the prospective
    // one's both — before anything applies. The records' own member
    // ids are what the caller sent, so a refusal may name them; the
    // rest of the closure (standing members, children's members) is
    // what `GET /groups` hides from a scoped key, so a refusal reached
    // only through it names no id ([`scope_refusal`]). Gated on the
    // grant first: a key with no grant never pays for the closure read.
    if grant.is_some()
        && !stream.groups.is_empty()
        && let Some(refusal) = scope_refusal(
            &grant,
            &key,
            stream.groups.iter().flat_map(|record| &record.context_ids),
            &state.group_restore_involves(&stream.groups),
            started_at,
        )
    {
        return refusal;
    }
    let total = stream.batches.len();
    // Each batch is a create/retract_source/store_passages/add_associations/
    // add_aliases sequence — fsync-bearing writes, same as every other
    // mutating endpoint — run back to back; keep the whole loop off the
    // async worker rather than just one call in it.
    let outcome = tokio::task::block_in_place(|| {
        let mut outcomes: Vec<ImportOutcome> = Vec::with_capacity(total);
        // `warn`-mode schema violations (ADR 0009 §8.3), accumulated
        // across every batch in the stream with this batch's own
        // `batches[{index}]` prefix already applied. `warn_issues` is
        // capped as it is collected, not just at the end — a large
        // `warn`-mode stream must not first pile up a multiple of
        // `MAX_LISTED_ISSUES` (one batch's worth each) only to discard
        // the excess. `warn_total`, unlike the list, is never capped —
        // `ok_with_issues_total` (`src/api.rs`) needs the true
        // cross-batch count, which `warn_issues.len()` alone could no
        // longer answer once the cap trims a later batch's
        // contribution; each batch's own `ImportOutcome.schema_violations`
        // carries its individual count regardless of either total.
        let mut warn_issues: Vec<Issue> = Vec::new();
        let mut warn_total: usize = 0;
        // Dry run only: what earlier batches of this stream would have
        // interned by the time each batch applies for real — see
        // [`crate::ingest::PreviewSeeds`].
        let mut seeds = crate::ingest::PreviewSeeds::default();
        for (index, batch) in stream.batches.iter().enumerate() {
            // Each landed batch is durable (retract-then-apply), so a
            // budget that runs out partway is safe to report as a
            // resumable prefix rather than an all-or-nothing failure.
            if deadline.expired() {
                return Err(Box::new(import_budget_refusal(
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
                    seeds.absorb(&state, batch);
                }
                previewed
            } else {
                crate::ingest::apply_batch(&state, batch, deadline)
            };
            match applied {
                Ok(applied) => {
                    // Import is retract-then-apply — destructive — and both
                    // the context and the replaced source live in the BODY,
                    // out of the access log's reach. One audit line each.
                    // `dry_run` marks the ones that wrote nothing.
                    tracing::info!(
                        target: "taguru::audit",
                        key = %key_name(&key),
                        context = %batch.context_id,
                        source = %batch.source,
                        created = applied.created,
                        retracted = applied.retracted,
                        associations = applied.associations,
                        dry_run = query.dry_run,
                        "import source applied",
                    );
                    outcomes.push(import_outcome(batch, &applied));
                    warn_total += applied.schema_violations;
                    if warn_issues.len() < crate::api::MAX_LISTED_ISSUES {
                        warn_issues.extend(schema_issues_in_batch(index, applied.schema_issues));
                        warn_issues.truncate(crate::api::MAX_LISTED_ISSUES);
                    }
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
                            context = %batch.context_id,
                            source = %batch.source,
                            ops_written = refusal.ops_written(),
                            reason = %refusal.text(),
                            "import source refused",
                        );
                    }
                    // Caught here, not by the generic Access arm below
                    // (issue #623 finding 6): `apply_batch` admits each
                    // growing batch against the storage quota once,
                    // before its first write (issue #136's batch-
                    // granular check, #1212's whole-batch admission),
                    // so the stop is a resumable prefix like a spent
                    // deadline — and it deserves that structured
                    // detail, not the generic Access arm's bare message
                    // and correction-shaped "fixing the stream"
                    // wording, which does not fit a condition no
                    // request edit can correct.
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
                            "fixing the stream and re-running the preview is exact",
                            "fixing the stream and re-POSTing it whole is exact (each source file \
                             replaces its predecessor)",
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
        // Schemas install after every batch, before groups restore
        // (ADR 0009 §13): a schema record's context may exist only
        // because a batch of THIS SAME stream just created it. Like
        // `group` records, `put_schema` has no read-only twin
        // to preview through, so a dry run skips this entirely — the
        // response omits `schemas` rather than report a guess. Unlike
        // groups (one whole SET validated together), each schema
        // record names one independent context, so the first one that
        // fails refuses the request right there — every batch before
        // it stays durable, nothing past it (later schemas, every
        // group) applies.
        let mut schema_outcomes: Vec<SchemaImportOutcome> = Vec::new();
        if !query.dry_run {
            for (index, (context, installed)) in stream.schemas.iter().enumerate() {
                // Batch-granular like the loop above (issue #620):
                // each landed batch AND each installed schema record
                // is durable, so a budget that runs out partway is
                // safe to report as a resumable prefix.
                if deadline.expired() || injected_schema_loop_expiry() {
                    return Err(Box::new(schema_import_budget_refusal(
                        index,
                        stream.schemas.len(),
                        context,
                        outcomes.len(),
                        schema_outcomes.len(),
                        started_at,
                    )));
                }
                match crate::ingest::apply_schema_record(&state, context, installed.clone()) {
                    Ok(document) => {
                        tracing::info!(
                            target: "taguru::audit",
                            key = %key_name(&key),
                            context = %context,
                            mode = document.mode.as_str(),
                            "import schema record installed",
                        );
                        schema_outcomes.push(schema_import_outcome(context, &document));
                    }
                    Err(failure) => {
                        return Err(Box::new(schema_import_refusal(
                            &state,
                            context,
                            failure,
                            outcomes.len(),
                            schema_outcomes.len(),
                            started_at,
                        )));
                    }
                }
            }
        }
        // Groups apply LAST — after every batch — so a record and the
        // member contexts it names can ride one stream in any order.
        // `group` records apply through a separate path
        // (`restore_groups`) that has no read-only twin, so a dry run
        // skips them entirely — the response omits `groups` rather than
        // report a guess.
        let mut group_outcomes: Vec<GroupImportOutcome> = Vec::new();
        if !stream.groups.is_empty() && !query.dry_run {
            let restored = match state.group_restore_within(grant.as_deref(), &stream.groups) {
                Ok(groups) => groups.restore(&stream.groups, deadline),
                Err(BeyondGrant) => {
                    return Err(Box::new(restore_beyond_grant_refusal(
                        &key,
                        total,
                        schema_outcomes.len(),
                        started_at,
                    )));
                }
            };
            match restored {
                Ok(restored) => {
                    for (record, applied) in &restored {
                        // A restore replaces the whole record —
                        // destructive like the batches above, and just
                        // as far out of the access log's reach.
                        tracing::info!(
                            target: "taguru::audit",
                            key = %key_name(&key),
                            group = %record.name,
                            group_id = %record.id,
                            outcome = applied.as_str(),
                            contexts = record.context_ids.len(),
                            children = record.group_ids.len(),
                            "import group record applied",
                        );
                        group_outcomes.push(GroupImportOutcome::of(record, *applied));
                    }
                }
                Err(refusal) => {
                    return Err(Box::new(restore_refusal(
                        &state,
                        refusal,
                        total,
                        schema_outcomes.len(),
                        started_at,
                    )));
                }
            }
        }
        Ok((
            outcomes,
            schema_outcomes,
            group_outcomes,
            warn_issues,
            warn_total,
        ))
    });
    let (outcomes, schema_outcomes, group_outcomes, warn_issues, warn_total) = match outcome {
        Ok(applied) => applied,
        Err(refusal) => return *refusal,
    };
    ok_with_issues_total(
        ImportStreamOutcome {
            batches: outcomes,
            schemas: schema_outcomes,
            groups: group_outcomes,
        },
        warn_issues,
        warn_total,
        started_at,
    )
}

/// `POST /contexts/{id}/compact` — rebuild the image without the
/// dead weight the append-only format accumulates (retracted edges,
/// unlinked attributions, arena slack), then try to persist the
/// result before answering — a flush that can't publish still leaves
/// the graph compacted in memory, so the call still answers 200; see
/// `image_persisted` on the response for whether the rebuild actually
/// reached disk. An admin verb (the role table's fail-closed default);
/// the `context`'s own requests wait out the rebuild, every other
/// `context` is untouched. Content is preserved — the response says
/// what was shed and what the footprint became.
pub async fn compact_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    match tokio::task::block_in_place(|| state.compact_context(&id, deadline)) {
        Ok(outcome) => {
            // Maintenance that rewrites the image is audit-worthy even
            // though no knowledge changes.
            tracing::info!(
                target: "taguru::audit",
                key = %key_name(&key),
                context = %id,
                bytes_before = outcome.bytes_before,
                bytes_after = outcome.bytes_after,
                dead_edges = outcome.dead_edges,
                aliases_dropped = outcome.aliases_dropped,
                image_persisted = outcome.image_persisted,
                "context compacted",
            );
            ok(outcome, started_at)
        }
        Err(failure) => access_error(&state, failure, &id, started_at),
    }
}

/// `GET /contexts/{id}/export` — the `context` back out as the import
/// batch stream (docs/import.html): one batch per source in source-id
/// order, the create block on the first, the alias table on the last,
/// sourceless weight in a reserved `export:unsourced` batch. The
/// response body IS the stream (JSON Lines, not the JSON envelope):
/// save it, and `taguru import` or `POST /import` restores it —
/// per-source retract-then-apply, so re-importing is idempotent.
/// Materialized under one registry fence (a concurrent write cannot
/// shear the graph against the passages) and rendered off the async
/// runtime, the way vocabulary/audit steps aside.
pub async fn export_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // The stream's `context_id` fields carry the path's id and the
    // first batch's create block the display name (#965), so an exported
    // stream round-trips through `POST /import` as-is — onto a server
    // that already holds the id, or one that lacks it.
    let rendered = tokio::task::block_in_place(|| {
        state
            .export_context(&id, deadline)
            .map(|snapshot| crate::export::render(&id, &snapshot, deadline))
    });
    export_response(&state, &id, rendered, deadline, started_at)
}

/// Maps [`export_context`]'s materialize-and-render outcome onto the
/// response — the stream itself, or which refusal a render failure is.
pub(super) fn export_response(
    state: &AppState,
    name: &str,
    rendered: Result<Result<crate::export::Rendered, String>, AccessError>,
    deadline: Deadline,
    started_at: Instant,
) -> Response {
    match rendered {
        Ok(Ok(rendered)) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "application/x-ndjson; charset=utf-8",
            )],
            rendered.stream,
        )
            .into_response(),
        // Mirrors search_passages: render()'s own loop over a large
        // context's associations/aliases can outlast the budget after
        // export_context's entry check already passed — reclassify by
        // asking the same deadline again rather than by matching
        // render()'s message text. Logged, not discarded (issue #620):
        // render() can also fail on a real id collision (the arm
        // below), so a message that happens to land after the budget
        // expired must not vanish silently if it was actually that.
        Ok(Err(message)) if deadline.expired() => {
            // Neither of render()'s two Err(String) shapes ever carries
            // caller data (the reserved-id message names only the fixed
            // EMPTY_SOURCE constant; the other is DeadlineExceeded's own
            // Display), but a raw String is still not the "stable,
            // low-cardinality code" ADR 0008 §8 asks for — classify by
            // which of the two fixed shapes this is instead of logging
            // the text itself.
            let reason = if message.contains("reserved by export") {
                "reserved_id_collision"
            } else {
                "deadline_only"
            };
            tracing::warn!(reason, "export render failed under a spent budget");
            deadline_exceeded(started_at)
        }
        // A real source colliding with a reserved export id — the one
        // thing a context can hold that the stream cannot say.
        Ok(Err(message)) => error(ErrorCode::Conflict, message, started_at),
        Err(failure) => access_error(state, failure, name, started_at),
    }
}

/// `GET /groups/{id}/export` — the `group` back out as its import
/// record: one `group` line (JSON Lines body, not the JSON
/// envelope), [`export_context`]'s twin one storey up. `POST /import`
/// (or `taguru import`) restores it by replacing the whole record, so
/// re-importing is idempotent; the members must exist at import time,
/// and batches of the same stream apply first. For a `context`-scoped
/// key the members are the grant's slice, exactly as
/// `GET /groups/{id}` serves them — the export IS that key's view,
/// and restoring it elsewhere carries only what the key could see. The
/// record carries the `group`'s id, so restoring it lands on the same
/// `group` (#996).
pub async fn export_group(
    State(state): State<AppState>,
    GroupIdPath(id): GroupIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
) -> Response {
    let started_at = Instant::now();
    let Some(view) = state.group(&id) else {
        return group_not_found(&id, started_at);
    };
    let filtered = crate::groups::StoredGroup {
        id: view.id,
        name: view.name,
        description: view.record.description,
        context_ids: scoped_member_contexts(view.record.context_ids, &grant),
        // Children stay whole, as on the row: labels, not content.
        group_ids: view.record.group_ids,
    };
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "application/x-ndjson; charset=utf-8",
        )],
        crate::export::render_group(&filtered),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContextMeta;

    fn scratch_state(tag: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-import-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AppState::boot(dir, usize::MAX, None).unwrap()
    }

    fn schema_line(context_id: &str) -> String {
        format!(
            "{{\"type\": \"schema\", \"context_id\": \"{context_id}\", \"mode\": \"warn\", \
             \"closed_labels\": false, \"types\": {{\"Brewery\": {{}}}}, \
             \"relations\": {{}}}}\n"
        )
    }

    async fn call_import(state: &AppState, body: &str) -> Response {
        call_import_as(state, body, None).await
    }

    /// [`call_import`] under `grant` — the extension the auth layer
    /// attaches for a key `TAGURU_KEY_GRANTS` names.
    async fn call_import_as(
        state: &AppState,
        body: &str,
        grant: Option<crate::auth::KeyGrant>,
    ) -> Response {
        import_batch(
            State(state.clone()),
            None,
            grant.map(axum::Extension),
            axum::Extension(Deadline::unbounded()),
            AppQuery(ImportQuery::default()),
            AppBytes(axum::body::Bytes::from(body.to_string())),
        )
        .await
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scoped_import_refuses_a_group_that_gained_an_out_of_grant_member_meanwhile() {
        let state = scratch_state("group-grew-meanwhile");
        state.create("sake", ContextMeta::default()).unwrap();
        state.create("beer", ContextMeta::default()).unwrap();
        let (sake, beer) = (state.id_of("sake"), state.id_of("beer"));
        let kura = state
            .create_group(
                None,
                "kura",
                String::new(),
                [sake.clone()].into(),
                Default::default(),
            )
            .unwrap()
            .id;
        let grant = crate::auth::KeyGrant {
            role: crate::auth::Role::Admin,
            contexts: Some(std::sync::Arc::new([sake.clone()].into())),
        };
        let sources = 60;
        let mut body = schema_line(&sake);
        for index in 0..sources {
            body.push_str(&format!(
                "{{\"type\": \"source\", \"context_id\": \"{sake}\", \"id\": \"doc{index}\"}}\n\
                 {{\"subject\": \"s{index}\", \"label\": \"l\", \"object\": \"o\", \"weight\": 1.0}}\n"
            ));
        }
        body.push_str(&format!(
            "{{\"type\": \"group\", \"id\": \"{kura}\", \"name\": \"replaced\", \
             \"context_ids\": [\"{sake}\"]}}\n"
        ));
        let untouched = state.context_revision(&sake).unwrap().graph;
        let import = tokio::spawn({
            let state = state.clone();
            async move { call_import_as(&state, &body, Some(grant)).await }
        });
        while state.context_revision(&sake).unwrap().graph == untouched {
            assert!(!import.is_finished(), "the import never wrote a source");
            tokio::task::yield_now().await;
        }
        state
            .update_group(
                &kura,
                None,
                [beer.clone()].into(),
                Default::default(),
                Default::default(),
                Default::default(),
            )
            .unwrap();

        let response = import.await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let refusal = json_body(response).await;
        assert_eq!(refusal["code"], "forbidden", "{refusal}");
        assert_eq!(refusal["integrity"], "durable_prefix", "{refusal}");
        assert_eq!(refusal["durable_batches"], sources, "{refusal}");
        let message = refusal["error"].as_str().unwrap();
        assert!(
            message.contains("60 source file(s) and 1 schema record(s) are durable"),
            "{refusal}"
        );
        assert!(!message.contains(&beer), "{refusal}");
        let standing = state.group(&kura).unwrap();
        assert_eq!(standing.name, "kura");
        assert_eq!(standing.record.context_ids, [sake, beer].into());
    }

    #[tokio::test]
    async fn a_group_restore_beyond_the_grant_counts_everything_that_landed() {
        for (batches, schemas, integrity, durable_batches) in [
            (0, 0, "nothing_written", serde_json::Value::Null),
            (0, 1, "durable_prefix", serde_json::Value::Null),
            (2, 0, "durable_prefix", serde_json::json!(2)),
        ] {
            let refusal = json_body(restore_beyond_grant_refusal(
                &None,
                batches,
                schemas,
                Instant::now(),
            ))
            .await;
            assert_eq!(refusal["integrity"], integrity, "{refusal}");
            assert_eq!(refusal["durable_batches"], durable_batches, "{refusal}");
        }
    }

    /// A context-scoped admin key POSTing a v0.9.7 stream gets ONE
    /// answer for a context name beyond its grant and for a name
    /// nothing carries (create block or not) — the same 403, never the
    /// standing context's id, never a 404/409 — while a name its grant
    /// covers still imports. A group record's member names are judged
    /// the same way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_scoped_keys_v097_import_cannot_tell_a_context_beyond_its_grant_from_an_absent_one() {
        let state = scratch_state("legacy-scoped-oracle");
        let kura = state.create("kura", ContextMeta::default()).unwrap();
        let wine = state.create("wine", ContextMeta::default()).unwrap();
        let grant = crate::auth::KeyGrant {
            role: crate::auth::Role::Admin,
            contexts: Some(std::sync::Arc::new(std::collections::HashSet::from([
                kura.clone()
            ]))),
        };
        let batch = |name: &str| {
            format!(
                "{{\"taguru_batch\":1,\"context\":\"{name}\",\"source\":\"a.md\",\
                 \"create\":{{\"description\":\"\"}}}}\n\
                 {{\"subject\":\"a\",\"label\":\"b\",\"object\":\"c\",\"weight\":1.0}}\n"
            )
        };
        let member = |name: &str| {
            format!("{{\"taguru_group\":1,\"name\":\"g\",\"contexts\":[\"{name}\"]}}\n")
        };
        for body in [batch as fn(&str) -> String, member as fn(&str) -> String] {
            let beyond = call_import_as(&state, &body("wine"), Some(grant.clone())).await;
            assert_eq!(beyond.status(), StatusCode::FORBIDDEN);
            let beyond = json_body(beyond).await;
            let absent = call_import_as(&state, &body("ghost"), Some(grant.clone())).await;
            assert_eq!(absent.status(), StatusCode::FORBIDDEN);
            let absent = json_body(absent).await;
            assert_eq!(beyond["code"], ErrorCode::Forbidden.as_str(), "{beyond}");
            let text = beyond["error"].as_str().unwrap();
            assert!(
                !text.contains(&wine),
                "the standing id must not leak: {text}"
            );
            assert_eq!(
                text.replace("wine", "ghost"),
                absent["error"].as_str().unwrap(),
                "a standing name and an absent one must read alike"
            );
            assert_eq!(beyond["integrity"], "nothing_written", "{beyond}");
            assert_eq!(absent["integrity"], "nothing_written", "{absent}");
        }
        assert!(
            state.directory().iter().all(|row| row.name != "ghost"),
            "the absent name's create block must not have minted a context"
        );

        let response = call_import_as(&state, &batch("kura"), Some(grant)).await;
        let body = json_body(response).await;
        assert_eq!(body["status"], "ok", "{body}");
        assert_eq!(body["result"]["batches"][0]["context_id"], kura, "{body}");
    }

    /// A group restore stopped by a spent budget or an `Io` fault after
    /// fsyncing records, or refused after a schema record already
    /// installed, must not claim `nothing_written` — and only the
    /// validation arm invites a corrected resend.
    #[tokio::test]
    async fn restore_refusal_counts_landed_group_and_schema_records_as_written() {
        use crate::registry::RestoreGroupsError;
        let state = scratch_state("restore-refusal-integrity");
        let refuse =
            |refusal, schemas| restore_refusal(&state, refusal, 0, schemas, Instant::now());

        let body = json_body(refuse(
            RestoreGroupsError::Timeout {
                applied: 1,
                trimmed: 0,
            },
            0,
        ))
        .await;
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert!(body["durable_batches"].is_null(), "{body}");

        let body = json_body(refuse(
            RestoreGroupsError::Io {
                group: "00000000-0000-4000-9000-000000000001".to_string(),
                applied: 1,
                trimmed: 0,
                error: std::io::Error::other("disk gone"),
            },
            0,
        ))
        .await;
        assert_eq!(body["code"], ErrorCode::Internal.as_str(), "{body}");
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert!(
            body["retryable_after_correction"].is_null(),
            "a disk fault is not something a corrected stream resolves: {body}"
        );

        let body = json_body(refuse(RestoreGroupsError::Duplicate("g".to_string()), 1)).await;
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["retryable_after_correction"], true, "{body}");

        // A trimmed record is a write too, though none landed whole
        // (#1170).
        let body = json_body(refuse(
            RestoreGroupsError::Timeout {
                applied: 0,
                trimmed: 1,
            },
            0,
        ))
        .await;
        assert_eq!(body["integrity"], "durable_prefix", "{body}");

        // Nothing anywhere: the honest `nothing_written` still stands.
        let body = json_body(refuse(
            RestoreGroupsError::Timeout {
                applied: 0,
                trimmed: 0,
            },
            0,
        ))
        .await;
        assert_eq!(body["integrity"], "nothing_written", "{body}");
        let body = json_body(refuse(
            RestoreGroupsError::Io {
                group: "00000000-0000-4000-9000-000000000001".to_string(),
                applied: 0,
                trimmed: 0,
                error: std::io::Error::other("disk gone"),
            },
            0,
        ))
        .await;
        assert_eq!(body["integrity"], "nothing_written", "{body}");
    }

    /// End to end: the stream's only group record publishes (its rename
    /// lands) but its directory fsync fails. The `.group` file is
    /// there and the next boot registers it, so the response must not
    /// claim `nothing_written` — before the fix the record went
    /// uncounted and the refusal denied a file the disk held.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_group_record_published_before_its_fsync_failed_reports_a_durable_prefix() {
        use crate::storage::{clear_publish_sync_fault, fail_publish_syncs_after};
        let state = scratch_state("group-published-unsynced");
        let sake = state.create("sake", ContextMeta::default()).unwrap();
        let group = "00000000-0000-4000-9000-000000000001";
        let body = format!(
            "{{\"type\": \"group\", \"id\": \"{group}\", \"name\": \"g\", \
             \"context_ids\": [\"{sake}\"]}}\n"
        );
        // `block_in_place` off a worker thread runs inline, so the
        // thread-local fault reaches the restore's write.
        fail_publish_syncs_after(0);
        let body = json_body(call_import(&state, &body).await).await;
        assert!(
            !clear_publish_sync_fault(),
            "the group's publish sync must fail"
        );
        assert_eq!(body["code"], ErrorCode::Internal.as_str(), "{body}");
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert!(
            state.group(group).is_some(),
            "memory must hold the record its file holds"
        );
    }

    /// End to end: a schema record installs, then the stream's group
    /// record is refused — the response must own up to the schema.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_group_refusal_after_a_schema_record_installed_reports_a_durable_prefix() {
        let state = scratch_state("group-refusal-after-schema");
        let sake = state.create("sake", ContextMeta::default()).unwrap();
        let body = format!(
            "{}{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-000000000001\", \
             \"name\": \"g\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\"]}}\n",
            schema_line(&sake)
        );
        let body = json_body(call_import(&state, &body).await).await;
        assert_eq!(body["code"], ErrorCode::NoContext.as_str(), "{body}");
        assert!(has_installed_schema(&state, "sake"), "the schema landed");
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert!(body["durable_batches"].is_null(), "{body}");
    }

    /// A batch that got partway (`Partial`) wrote something: its
    /// context's write counter moves exactly when `applied > 0`.
    #[test]
    fn a_partial_refusal_counts_as_a_write_only_when_something_landed() {
        let state = scratch_state("partial-note-write");
        state.create("sake", ContextMeta::default()).unwrap();
        let context_id = state.id_of("sake");
        let stream = format!(
            "{{\"type\": \"source\", \"context_id\": \"{context_id}\", \"id\": \"a.md\"}}\n"
        );
        let parsed = crate::ingest::parse_stream(std::io::Cursor::new(stream)).unwrap();
        let batch = &parsed.batches[0];
        let refuse = |applied: usize| {
            import_refusal(
                &state,
                batch,
                crate::ingest::ApplyRefusal::Partial {
                    applied,
                    message: "boom".to_string(),
                    full: false,
                },
                "",
                0,
                0,
                false,
                Instant::now(),
            )
        };
        let writes = || state.directory_entry("sake").unwrap().usage.writes;

        assert_eq!(writes(), 0);
        refuse(0);
        assert_eq!(writes(), 0, "nothing landed: not a write");
        refuse(3);
        assert_eq!(writes(), 1, "three ops landed: one write noted");
    }

    /// A batch the registry refused partway already retracted its
    /// source: the answer keeps the status the plain refusal has, says
    /// what landed, and never says "nothing was applied".
    #[tokio::test]
    async fn a_refusal_partway_says_what_landed_and_notes_the_write() {
        let state = scratch_state("partway-note-write");
        state.create("sake", ContextMeta::default()).unwrap();
        let batch = one_batch(&state.id_of("sake"));
        let refuse = async |refusal| {
            let response = import_refusal(
                &state,
                &batch,
                refusal,
                "note: ",
                0,
                0,
                false,
                Instant::now(),
            );
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            (status, body["error"].as_str().unwrap().to_string())
        };
        let partway = |passage_stored, applied, error| crate::ingest::ApplyRefusal::AccessPartway {
            passage_stored,
            applied,
            error,
        };
        let unannotated = |applied| crate::ingest::ApplyRefusal::AnnotationsUnpersisted {
            applied,
            message: "annotations lost".to_string(),
        };
        let writes = || state.directory_entry("sake").unwrap().usage.writes;

        let (status, message) = refuse(partway(
            true,
            0,
            AccessError::Unpersisted("disk full".to_string()),
        ))
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            message,
            "note: the source file is applied only in part (its passage is stored, 0 \
             operation(s) are applied, and any earlier version of the source is withdrawn), \
             then: write not persisted: disk full"
        );
        assert_eq!(writes(), 0, "no op landed: not a write");

        let (status, message) = refuse(partway(false, 3, AccessError::DeadlineExceeded)).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert!(message.contains("(3 operation(s)"), "{message}");
        assert!(message.contains("exceeded its budget"), "{message}");
        assert_eq!(writes(), 1);

        let (status, message) = refuse(unannotated(0)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(message, "note: annotations lost");
        assert_eq!(writes(), 1, "no op landed: not a write");
        refuse(unannotated(4)).await;
        assert_eq!(writes(), 2);
    }

    /// `true` once `context` has an installed schema, `false` for a
    /// schema-free (or nonexistent) `context` — never distinguishes the
    /// two, since every scenario these tests build already knows which
    /// `contexts` exist.
    fn has_installed_schema(state: &AppState, context: &str) -> bool {
        matches!(state.schema_of(&state.id_of(context)), Some(Ok(Some(_))))
    }

    /// issue #620 (所見5): a budget spent partway through the
    /// schema-record loop must refuse with the SAME resumable-prefix
    /// accounting `import_budget_refusal` uses for the batch loop —
    /// pins `schema_import_budget_refusal`'s arithmetic and field
    /// wiring for the "no batch of THIS stream landed" shape (a
    /// schema-only stream against pre-existing `contexts`).
    #[tokio::test(flavor = "multi_thread")]
    async fn schema_loop_reports_a_resumable_prefix_when_the_budget_dies_on_the_second_record() {
        let state = scratch_state("schema-loop-budget-no-batches");
        state.create("sake", ContextMeta::default()).unwrap();
        state.create("bunko", ContextMeta::default()).unwrap();
        let body = format!(
            "{}{}",
            schema_line(&state.id_of("sake")),
            schema_line(&state.id_of("bunko"))
        );

        // The first record installs for real; the second's deadline
        // check reports expired — proving the check runs on a LATER
        // iteration, not only before the loop starts.
        expire_schema_loop_after(1);
        let response = call_import(&state, &body).await;

        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("schema record 2 of 2"),
            "{body}"
        );
        assert_eq!(
            body["integrity"], "durable_prefix",
            "one schema record (bunko is durable_batches-free) already installed — {body}"
        );
        assert!(
            body.get("durable_batches").is_none() || body["durable_batches"].is_null(),
            "no BATCH of this stream landed — only a schema record did, which \
             durable_batches never counts — {body}"
        );
        // The response's own claim, checked against what actually
        // landed (issue #620 review): moving the deadline check to
        // AFTER `apply_schema_record` would answer the same Timeout
        // body while installing bunko's schema anyway — only reading
        // persisted state catches that.
        assert!(
            has_installed_schema(&state, "sake"),
            "the first record must have actually installed"
        );
        assert!(
            !has_installed_schema(&state, "bunko"),
            "the second record must NOT have installed — \"not attempted\" must be true"
        );
    }

    /// issue #620 (所見5): the "a batch of this stream also landed"
    /// shape — pins `durable_batches`'s own presence (the field-
    /// deletion mutant) and the `>` boundary distinguishing it from
    /// `>=`/`==` at a nonzero count.
    #[tokio::test(flavor = "multi_thread")]
    async fn schema_loop_counts_a_landed_batch_of_the_same_stream_in_durable_batches() {
        let state = scratch_state("schema-loop-budget-with-batch");
        let body = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", \
             \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n"
            .to_string()
            + &schema_line("cef2e28b-43f0-4b6c-8201-abab0785399f");

        // The batch lands; the schema loop's very first iteration
        // reports expired.
        expire_schema_loop_after(0);
        let response = call_import(&state, &body).await;

        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("schema record 1 of 1"),
            "{body}"
        );
        assert_eq!(
            body["integrity"], "durable_prefix",
            "the batch that just created 'sake' is durable — {body}"
        );
        assert_eq!(body["durable_batches"], 1, "{body}");
        // Persisted-state check (issue #620 review): "not attempted"
        // must mean the schema record never actually installed.
        assert!(
            !has_installed_schema(&state, "sake"),
            "the only record must NOT have installed — the budget died on its own first check"
        );
    }

    fn one_batch(context_id: &str) -> crate::ingest::Batch {
        let stream = crate::ingest::parse_stream(
            format!(
                "{{\"type\": \"source\", \"context_id\": \"{context_id}\", \"id\": \"a.md\"}}\n"
            )
            .as_bytes(),
        )
        .unwrap();
        stream.batches.into_iter().next().unwrap()
    }

    /// issue #623 finding 6: `apply_batch`'s `QuotaExceeded` reroutes
    /// onto `stream_refusal`'s shape — same code, structured
    /// `integrity`/`durable_batches`, and advisory — instead of the
    /// generic `Access` arm's bare message.
    #[tokio::test]
    async fn quota_refusal_from_apply_reroutes_an_apply_quota_refusal() {
        let batch = one_batch("cef2e28b-43f0-4b6c-8201-abab0785399f");
        let refusal = crate::ingest::ApplyRefusal::Access(AccessError::QuotaExceeded(
            "context 'sake' is at its storage quota".to_string(),
        ));
        let response = quota_refusal_from_apply(
            &refusal,
            0,
            2,
            &batch,
            1,
            false,
            QUOTA_NEXT_STEP,
            Instant::now(),
        )
        .expect("QuotaExceeded must reroute to stream_refusal");
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::StorageFull.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("re-POSTing the remaining stream"),
            "the shrink-shaped advisory, not the generic correction-shaped one: {body}"
        );
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 1, "{body}");
    }

    /// Every other `ApplyRefusal` still falls through to the caller's
    /// own generic dispatch (`import_refusal`) — this only intercepts
    /// `Access(QuotaExceeded(_))`.
    #[test]
    fn quota_refusal_from_apply_ignores_every_other_refusal_kind() {
        let batch = one_batch("cef2e28b-43f0-4b6c-8201-abab0785399f");
        let refusal = crate::ingest::ApplyRefusal::Io("disk full".to_string());
        assert!(
            quota_refusal_from_apply(
                &refusal,
                0,
                1,
                &batch,
                0,
                false,
                QUOTA_NEXT_STEP,
                Instant::now(),
            )
            .is_none()
        );
        let refusal = crate::ingest::ApplyRefusal::Access(AccessError::NotFound);
        assert!(
            quota_refusal_from_apply(
                &refusal,
                0,
                1,
                &batch,
                0,
                false,
                QUOTA_NEXT_STEP,
                Instant::now(),
            )
            .is_none()
        );
    }

    /// `warn` across a multi-batch stream: the envelope's
    /// `schema_violations` is the SUM of every batch's own count, not
    /// just the last batch's (or none at all) — the stream accumulates
    /// it one applied batch at a time.
    #[tokio::test(flavor = "multi_thread")]
    async fn warn_violations_sum_across_every_batch_of_the_stream() {
        let state = scratch_state("warn-total-sum");
        let context_id = state.create("sake", ContextMeta::default()).unwrap();
        // Installed up front: a stream's own schema record lands only
        // after every batch, so it would judge none of them.
        let document: crate::schema::SchemaDocument = serde_json::from_value(serde_json::json!({
            "type": "schema",
            "mode": "warn",
            "closed_labels": false,
            "types": {"Brewery": {"is_a": []}, "Person": {"is_a": []}},
            "relations": {"杜氏": {"domain": ["Brewery"], "range": ["Person"]}}
        }))
        .unwrap();
        state
            .put_schema(&context_id, crate::schema::install(document).unwrap())
            .unwrap()
            .unwrap();
        let violations = |source: &str, subjects: &[&str]| {
            let mut batch = format!(
                "{{\"type\": \"source\", \"context_id\": \"{context_id}\", \"id\": \"{source}\"}}\n"
            );
            for subject in subjects {
                batch.push_str(&format!(
                    "{{\"subject\": \"{subject}\", \"label\": \"schema:type\", \"object\": \
                     \"Person\", \"weight\": 1.0}}\n\
                     {{\"subject\": \"{subject}\", \"label\": \"杜氏\", \"object\": \"青嶺酒造\", \
                     \"weight\": 1.0}}\n"
                ));
            }
            batch
        };
        let body = format!(
            "{}{}",
            violations("a.md", &["田中", "佐藤"]),
            violations("b.md", &["鈴木", "高橋", "伊藤"]),
        );

        let response = call_import(&state, &body).await;

        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "ok", "{body}");
        assert_eq!(
            body["result"]["batches"][0]["schema_violations"], 2,
            "{body}"
        );
        assert_eq!(
            body["result"]["batches"][1]["schema_violations"], 3,
            "{body}"
        );
        assert_eq!(body["schema_violations"], 5, "{body}");
        assert_eq!(body["issues"].as_array().unwrap().len(), 5, "{body}");
    }

    /// #1212: a batch refused after its first write leaves the source
    /// half-applied, so it leaves an audit line as a landed one does;
    /// a refusal that wrote nothing — an absent context, an import
    /// marker that would not persist — or a dry run leaves none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_refused_after_its_first_write_leaves_an_audit_line() {
        let state = scratch_state("refused-audit");
        let header = "{\"type\": \"source\", \"context_id\": \
                      \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-1\"";
        let associations = "{\"subject\": \"蔵\", \"label\": \"杜氏\", \"object\": \"高瀬\", \
                            \"weight\": 1.0}\n\
                            {\"subject\": \"蔵\", \"label\": \"産地\", \"object\": \"灘\", \
                            \"weight\": 1.0}\n";
        let creating = format!("{header}, \"create\": {{\"name\": \"sake\"}}}}\n{associations}");
        let uncreated = format!("{header}}}\n{associations}");
        let logs = crate::registry::test_support::capture_logs(tracing::Level::INFO);

        let preview = import_batch(
            State(state.clone()),
            None,
            None,
            axum::Extension(Deadline::unbounded()),
            AppQuery(ImportQuery { dry_run: true }),
            AppBytes(axum::body::Bytes::from(uncreated.clone())),
        )
        .await;
        assert_eq!(preview.status(), StatusCode::NOT_FOUND);
        let absent = call_import(&state, &uncreated).await;
        assert_eq!(absent.status(), StatusCode::NOT_FOUND);
        assert!(
            !logs.text().contains("import source refused"),
            "{}",
            logs.text()
        );

        crate::registry::force_write_rejection_at_op(false, 1);
        let refused = call_import(&state, &creating).await;
        assert_eq!(refused.status(), StatusCode::INSUFFICIENT_STORAGE);
        let text = logs.text();
        let line = text
            .lines()
            .find(|line| line.contains("import source refused"))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(line.contains("taguru::audit"), "{line}");
        assert!(line.contains("key=-"), "{line}");
        assert!(
            line.contains("context=cef2e28b-43f0-4b6c-8201-abab0785399f"),
            "{line}"
        );
        assert!(line.contains("source=doc-1"), "{line}");
        assert!(line.contains("ops_written=1"), "{line}");
        assert!(line.contains("reason=applied 1 association(s)"), "{line}");

        crate::storage::fail_persistence_ops_after(0);
        let unmarked = call_import(&state, &uncreated).await;
        crate::storage::clear_persistence_fault();
        assert_eq!(unmarked.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = json_body(unmarked).await;
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("import marker not persisted"),
            "{body}"
        );
        assert_eq!(
            logs.text().matches("import source refused").count(),
            1,
            "a refusal before the first write adds no line: {}",
            logs.text()
        );
    }
}
