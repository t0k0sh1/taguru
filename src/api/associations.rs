use std::collections::BTreeMap;
use std::time::Instant;

use axum::extract::State;
use axum::response::Response;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use taguru::deadline::Deadline;

use crate::metrics::ErrorKind;
use crate::registry::{AppState, AssocOp};
use crate::schema::{IssuePath, SchemaCheckInput, SchemaEnv, SchemaMode, schema_issues};

use super::{
    AppJson, ContextIdPath, ErrorCode, Issue, MAX_ASSOCIATION_WEIGHT, MAX_ASSOCIATIONS_PER_REQUEST,
    MAX_NAME_BYTES, RefusalDetail, access_error, check_bounded_len, collected_validation_message,
    deadline_exceeded, describe_value, empty, error, interpret_bounded_text, key_name, ok,
    ok_with_issues, oversized, partial_write_error, truncate_issues, validation_error,
};

/// `source_id`'s shape: omitted (or null) means the ordinary unsourced
/// association — see [`AssocOp::source`] — but a source id that IS
/// present is a string like any other and must carry something, or it
/// would intern a real, permanent source id that unrelated callers'
/// mistakes then silently merge into.
///
/// [`crate::export::EMPTY_SOURCE`] is refused: export reserves it for
/// the header-only batch of an empty context and refuses to render a
/// context whose weight is attributed to it, so accepting it here would
/// make the context's backup unrenderable. Its sibling
/// [`taguru::context::UNSOURCED_SOURCE`] stays accepted — it means
/// "sourceless" everywhere (export folds it back into the residual it
/// renders under that same id), so an attribution to it exports as
/// exactly what it says.
///
/// The pre-#1039 key `source` is refused by name: the walk ignores keys
/// it does not know, so an old caller's `source` would otherwise land
/// its facts unsourced — provenance lost without a word.
fn interpret_source(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    issues: &mut Vec<Issue>,
) -> Option<String> {
    if obj.contains_key("source") {
        issues.push(Issue::wrong_type(
            format!("{path}.source"),
            "absent — the source is named by source_id (#1039)",
            &obj["source"],
        ));
    }
    match obj.get("source_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text == crate::export::EMPTY_SOURCE => {
            issues.push(Issue::conflict(
                format!("{path}.source_id"),
                "a source id export does not reserve",
                format!("'{text}', reserved by export for its own stream"),
            ));
            None
        }
        Some(Value::String(text)) => {
            if check_bounded_len(text, format!("{path}.source_id"), MAX_NAME_BYTES, issues) {
                Some(text.clone())
            } else {
                None
            }
        }
        Some(other) => {
            issues.push(Issue::wrong_type(
                format!("{path}.source_id"),
                "a string",
                other,
            ));
            None
        }
    }
}

/// A weight the graph must never accumulate, refused whole like every
/// other rejected item: JSON cannot carry Infinity or NaN, but it
/// carries 1e300 just fine, and saturation never washes out of an edge.
fn interpret_weight(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    issues: &mut Vec<Issue>,
) -> f64 {
    let full_path = format!("{path}.weight");
    let expected = format!("a finite number with |weight| <= {MAX_ASSOCIATION_WEIGHT}");
    match obj.get("weight") {
        None | Some(Value::Null) => {
            issues.push(Issue::missing(full_path, expected));
            0.0
        }
        Some(Value::Number(number)) => {
            let weight = number.as_f64().unwrap_or(f64::NAN);
            if !weight.is_finite() || weight.abs() > MAX_ASSOCIATION_WEIGHT {
                issues.push(Issue::range(
                    full_path,
                    expected,
                    describe_value(obj.get("weight").unwrap()),
                ));
                0.0
            } else {
                weight
            }
        }
        Some(other) => {
            issues.push(Issue::wrong_type(full_path, expected, other));
            0.0
        }
    }
}

/// Zero-based paragraph position within the source — meaningless
/// without one, so `apply_op` only ever honors it alongside `source_id`.
fn interpret_paragraph(
    obj: &serde_json::Map<String, Value>,
    path: &str,
    issues: &mut Vec<Issue>,
) -> Option<u32> {
    match obj.get("paragraph") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Number(number)) => {
            match number.as_u64().and_then(|value| u32::try_from(value).ok()) {
                Some(paragraph) => Some(paragraph),
                None => {
                    issues.push(Issue::wrong_type(
                        format!("{path}.paragraph"),
                        "a non-negative integer paragraph index",
                        value,
                    ));
                    None
                }
            }
        }
        Some(other) => {
            issues.push(Issue::wrong_type(
                format!("{path}.paragraph"),
                "a non-negative integer paragraph index",
                other,
            ));
            None
        }
    }
}

/// Interprets the `associations` request body as a lenient JSON walk
/// (issue #182), collecting every item's issues in one pass instead of
/// rejecting the whole batch at the first bad field — mirroring, for
/// this REST write, the same collect-all discipline ADR 0001 §8 already
/// gives a retrying LLM's answer (`extract.rs::interpret_model_output`).
/// Returns the built ops on a clean pass; the built-so-far ops are
/// discarded (never returned) the moment any issue is found, since the
/// whole batch is refused together — `nothing_written`.
fn interpret_associations(value: &Value) -> Result<Vec<AssocOp>, Vec<Issue>> {
    let Some(array) = value.as_array() else {
        return Err(vec![Issue::wrong_type("associations", "an array", value)]);
    };
    let mut issues = Vec::new();
    let mut ops = Vec::with_capacity(array.len());
    for (index, item) in array.iter().enumerate() {
        let path = format!("associations[{index}]");
        let Some(obj) = item.as_object() else {
            issues.push(Issue::wrong_type(path, "an object", item));
            continue;
        };
        let subject = interpret_bounded_text(obj, "subject", &path, MAX_NAME_BYTES, &mut issues);
        let label = interpret_bounded_text(obj, "label", &path, MAX_NAME_BYTES, &mut issues);
        let object = interpret_bounded_text(obj, "object", &path, MAX_NAME_BYTES, &mut issues);
        let weight = interpret_weight(obj, &path, &mut issues);
        let source = interpret_source(obj, &path, &mut issues);
        let paragraph = interpret_paragraph(obj, &path, &mut issues);
        ops.push(AssocOp {
            subject,
            label,
            object,
            weight,
            source,
            paragraph,
        });
    }
    if issues.is_empty() {
        Ok(ops)
    } else {
        Err(issues)
    }
}

/// A batch of assertions — the arguments of `associate` /
/// `associate_from` as JSON fields, walked into [`AssocOp`] (the WAL
/// payload) by [`interpret_associations`].
/// A batch is the natural write unit: one document's extracted facts,
/// one request, one lock acquisition, one WAL fsync.
pub async fn add_associations(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(body): AppJson<Value>,
) -> Response {
    let started_at = Instant::now();
    // Refused before the write lock is even taken, and before the
    // per-item walk below: nothing of an oversized batch is applied,
    // and there is no point diagnosing thousands of items nothing will
    // ever write.
    if let Some(array) = body.as_array()
        && array.len() > MAX_ASSOCIATIONS_PER_REQUEST
    {
        return error(
            ErrorCode::OverLimit,
            format!(
                "batch of {} associations exceeds the per-request limit of \
                 {MAX_ASSOCIATIONS_PER_REQUEST}; split the ingest",
                array.len()
            ),
            started_at,
        );
    }
    let associations = match interpret_associations(&body) {
        Ok(associations) => associations,
        Err(issues) => return associations_refusal(issues, started_at),
    };
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }

    // ADR 0009 §7.3: the schema check runs entirely before
    // `state.add_associations` below, so `strict` never reaches the
    // non-atomic partial-write arm — the same position the
    // shape-validation refusal above already occupies. `schema_of` is
    // resolved OUTSIDE `read_context`: its slow path takes the entry's
    // write lock, which would deadlock under `read_context`'s own read
    // lock (`AppState::hidden_label`'s own doc), so the ordering here
    // mirrors `audit_vocabulary` (`src/api/vocabulary.rs:97-115`).
    let schema = tokio::task::block_in_place(|| state.schema_to_judge_by(&id));
    let installed = match schema {
        // No such context, or a context that has never installed a
        // schema — the overwhelming common case. Skip the check
        // entirely; a missing context still gets its ordinary 404 from
        // `state.add_associations`'s own `AccessError::NotFound` below.
        None | Some(Ok(None)) => None,
        Some(Ok(Some(installed))) => Some(installed),
        // A schema recorded but currently unreadable maps CONSERVATIVELY
        // to a hard refusal — `crate::schema`'s own module doc: every
        // trouble case there is a refusal, never a silent fallback, and
        // this must not be the one write path that quietly skips
        // enforcement because a read failed. Unlike a schema violation,
        // no correction on the caller's side fixes this.
        Some(Err(message)) => {
            tracing::warn!(context = %id, load_error = %message, "schema load failed");
            state.metrics().record_error(ErrorKind::Load);
            return validation_error(
                ErrorCode::Internal,
                format!("context '{id}' schema could not be loaded — see server logs"),
                RefusalDetail {
                    integrity: Some("nothing_written"),
                    retryable_after_correction: Some(false),
                    ..Default::default()
                },
                started_at,
            );
        }
    };
    let mut warn_issues = Vec::new();
    if let Some(installed) = installed {
        // This route has no inline label-alias declaration (no
        // `labels` field), and never retracts a source — each item
        // carries its own optional `source_id` (§7.3's "there is no
        // source retraction on this path").
        let declared_labels = BTreeMap::new();
        let env = match state.read_context(&id, |context| {
            SchemaEnv::build(
                context,
                SchemaCheckInput {
                    schema: installed.clone(),
                    ops: &associations,
                    declared_labels: &declared_labels,
                    retracted_source: None,
                    earlier: None,
                },
            )
        }) {
            Ok(env) => env,
            Err(failure) => return access_error(&state, failure, &id, started_at),
        };
        let check = schema_issues(&env, &associations, IssuePath::Request { prefix: "" });
        let mode = installed.document().mode;
        // #388, S10 of #218's ADR 0009 split §15: this is one of the
        // two write entrances a schema actually gates (the other is
        // `predicted_schema_rejection`'s `Apply` purpose), so it — and
        // only it — feeds `taguru_schema_checks_total`.
        state.note_schema_check(&id, check.outcome(mode), check.violations.len());
        // ADR 0009 §6.3 guard 2: a reserved-label conflict refuses
        // regardless of mode — this route has no inline `labels`
        // declaration today, so `reserved` is always empty in
        // practice, but the dispatch does not assume that.
        if !check.reserved.is_empty() {
            return associations_refusal(check.reserved, started_at);
        }
        if !check.violations.is_empty() && mode == SchemaMode::Strict {
            return associations_refusal(check.violations, started_at);
        }
        // `warn`: ride the violations out in the success envelope
        // instead of refusing. Empty on `off` (`schema_issues` never
        // populates `violations` when the document's mode is `off`).
        warn_issues = check.violations;
    }

    let total = associations.len();
    // The write stages ops in the WAL and fsyncs before returning, so
    // keep it off the async worker like `store_passages` and the flush.
    match tokio::task::block_in_place(|| state.add_associations(&id, associations, deadline)) {
        Err(failure) => access_error(&state, failure, &id, started_at),
        Ok(Ok(applied)) => {
            // An empty batch reaches here as `applied == 0`: nothing
            // was written, so the counter must not move either — the
            // same rule the partial-write arm below already applies.
            if applied > 0 {
                state.note_write(&id);
            }
            if warn_issues.is_empty() {
                ok(applied, started_at)
            } else {
                ok_with_issues(applied, warn_issues, started_at)
            }
        }
        // Items before the failing one are applied (each item is
        // all-or-nothing in the library); report how far the batch got.
        // Association writes only fail on capacity today, but the
        // shared mapping must not assume that.
        Ok(Err(partial)) => {
            partial_write_error(&state, &id, partial, started_at, |applied, message| {
                format!("applied {applied} of {total} associations, then: {message}")
            })
        }
    }
}

/// The one collect-all refusal shape both the shape-validation pass
/// (`interpret_associations`) and the schema pre-write check dispatch
/// into: `integrity: "nothing_written"`, since neither ever reaches the
/// write below, and correctable by definition (ADR 0009 §8.2:
/// "`retryable_after_correction` is `Some(true)` always — a schema
/// violation is by definition correctable").
fn associations_refusal(issues: Vec<Issue>, started_at: Instant) -> Response {
    let (issues, total) = truncate_issues(issues);
    let message = collected_validation_message("the associations batch", &issues, total);
    validation_error(
        ErrorCode::InvalidArgument,
        message,
        RefusalDetail {
            issues,
            issues_total: Some(total),
            integrity: Some("nothing_written"),
            retryable_after_correction: Some(true),
            ..Default::default()
        },
        started_at,
    )
}

#[derive(Debug, Deserialize)]
pub struct RetractAssociationRequest {
    pub subject: String,
    pub label: String,
    pub object: String,
}

/// What one association retraction accomplished. `retracted: false`
/// means the triple named no live edge — unknown names, no such edge,
/// or one already fully retracted — and nothing was changed, the same
/// found-nothing honesty `retract_source` answers with.
#[derive(Serialize)]
pub struct RetractAssociationOutcome {
    pub retracted: bool,
    /// How many per-source attribution records were unlinked with the
    /// edge (0 for an edge carrying only unsourced weight).
    pub attributions_removed: usize,
}

/// Withdraws one `(subject, label, object)` association outright —
/// the surgical correction for a fact that should never have been
/// asserted, where `retract_source` would discard the whole
/// document's contribution. A fact that is merely CONTESTED wants a
/// negative-weight assertion instead, which preserves the dispute.
pub async fn retract_association(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<RetractAssociationRequest>,
) -> Response {
    let started_at = Instant::now();
    for (field, value) in [
        ("subject", &request.subject),
        ("label", &request.label),
        ("object", &request.object),
    ] {
        if let Some(refusal) = empty(field, value, started_at) {
            return refusal;
        }
        if let Some(refusal) = oversized(field, value, MAX_NAME_BYTES, started_at) {
            return refusal;
        }
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // The write stages a WAL op and fsyncs before returning; keep it
    // off the async worker like every other write path.
    let outcome = tokio::task::block_in_place(|| {
        state.retract_association(&id, &request.subject, &request.label, &request.object)
    });
    match outcome {
        Err(failure) => access_error(&state, failure, &id, started_at),
        Ok(unlinked) => {
            // The retracted TRIPLE lives in the body, so the access log
            // alone cannot say what was withdrawn — the audit line can
            // (destructive, like retract_source and the deletes).
            tracing::info!(
                target: "taguru::audit",
                key = %key_name(&key),
                context = %id,
                subject = %request.subject,
                label = %request.label,
                object = %request.object,
                retracted = unlinked.is_some(),
                attributions_removed = unlinked.unwrap_or(0),
                "association retracted",
            );
            // A retraction that found nothing changed nothing; only an
            // effective one counts as a write.
            if unlinked.is_some() {
                state.note_write(&id);
            }
            ok(
                RetractAssociationOutcome {
                    retracted: unlinked.is_some(),
                    attributions_removed: unlinked.unwrap_or(0),
                },
                started_at,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::ContextMeta;

    /// A schema recorded in the sidecar but unreadable on disk must
    /// refuse the write with a verdict no correction fixes: nothing
    /// landed, and resending the same (or any corrected) body will not
    /// help. The unresolved-digest state is the one a replica refresh
    /// leaves (resident schema dropped, digest re-read from the
    /// sidecar); corrupting the schema file then makes `schema_of`
    /// itself fail.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreadable_schema_refuses_as_nothing_written_and_not_retryable() {
        let dir = std::env::temp_dir().join(format!(
            "taguru-api-associations-schema-unreadable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();
        let document = crate::schema::SchemaDocument {
            record_type: crate::schema::SchemaType::Schema,
            version: Some(crate::format::FORMAT_VERSION.to_string()),
            mode: SchemaMode::Strict,
            closed_labels: false,
            types: BTreeMap::from([("Brewery".to_string(), crate::schema::TypeDef::default())]),
            relations: BTreeMap::new(),
        };
        state
            .put_schema(&id, crate::schema::install(document).unwrap())
            .unwrap()
            .unwrap();
        let stem = state.stem_of("sake").unwrap();
        state.replica_refresh(&stem);
        std::fs::write(crate::registry::schema_path(&dir, &stem), b"not json").unwrap();
        assert!(
            matches!(state.schema_of(&id), Some(Err(_))),
            "sanity: the corrupt schema file must make schema_of itself fail"
        );

        let response = add_associations(
            State(state),
            ContextIdPath(id),
            axum::Extension(Deadline::unbounded()),
            AppJson(serde_json::json!([
                {"subject": "青嶺酒造", "label": "所在", "object": "新潟", "weight": 1.0}
            ])),
        )
        .await;

        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Internal.as_str(), "{body}");
        assert_eq!(body["integrity"], "nothing_written", "{body}");
        assert_eq!(body["retryable_after_correction"], false, "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `export:empty` is refused as a `source_id` (export refuses to
    /// render weight attributed to it), while `export:unsourced` — the
    /// id export itself renders sourceless weight under, and folds back
    /// in on the way out — stays an accepted spelling of "sourceless".
    #[test]
    fn the_export_empty_sentinel_is_refused_as_a_source_id() {
        let item = |source: &str| {
            serde_json::json!([
                {"subject": "a", "label": "b", "object": "c", "weight": 1.0, "source_id": source}
            ])
        };
        let Err(issues) = interpret_associations(&item(crate::export::EMPTY_SOURCE)) else {
            panic!("the export:empty sentinel must be refused");
        };
        let paths: Vec<&str> = issues.iter().map(|issue| issue.path.as_str()).collect();
        assert_eq!(paths, ["associations[0].source_id"]);
        assert_eq!(issues[0].kind, "conflict");

        let ops = interpret_associations(&item(taguru::context::UNSOURCED_SOURCE))
            .expect("export:unsourced means sourceless and stays accepted");
        assert_eq!(
            ops[0].source.as_deref(),
            Some(taguru::context::UNSOURCED_SOURCE)
        );
    }
}
