//! `POST /import`: splits the batch stream by each batch's
//! `context_id` header — the shard already holding the id, else the
//! shard the first batch's `create.name` routes to — dry-run-
//! preflights every chunk against the owning shards, then dispatches
//! in stream order — the same all-or-nothing shape a single instance
//! gives one stream.

use super::*;

/// The shard that answers for an import record whose context id no
/// shard holds and that names no route: any shard would refuse it the
/// same way, so the router asks the first.
const FIRST_SHARD: usize = 0;

pub(super) async fn route_import(
    State(state): State<RouterState>,
    headers: HeaderMap,
    axum::Extension(deadline): axum::Extension<Deadline>,
    api::AppQuery(query): api::AppQuery<api::ImportQuery>,
    api::AppBytes(body): api::AppBytes,
) -> Response {
    let started_at = Instant::now();
    let map = state.map();
    // A v0.9.7 stream (`taguru_batch` headers naming contexts) is a
    // migration input: the shard that converts it resolves names
    // against its own registry and mints the missing ids at random, so
    // no shard's conversion agrees with another's and the router could
    // not route the converted batches. Refused before any shard is
    // asked, naming the two places the conversion is whole.
    if crate::ingest::is_legacy_stream(&body) {
        return legacy_stream_refusal(started_at);
    }
    // The same whole-stream validation a shard would run, so a
    // malformed stream refuses here with the same message and the same
    // stream-level line numbers.
    let stream = match crate::ingest::parse_stream(&body[..]) {
        Ok(stream) => stream,
        Err(message) => return api::error(ErrorCode::MalformedRequest, message, started_at),
    };
    let slices = crate::ingest::split_batches(&body);
    debug_assert_eq!(slices.len(), stream.batches.len());
    // Route every batch before anything ships: a stream naming an
    // unroutable context refuses whole, like any other invalid stream.
    let mut chunks: Vec<(usize, Vec<std::ops::Range<usize>>)> = Vec::new();
    // The stream's headers carry ids (#965): an id some shard already
    // holds routes to that shard (asked once per distinct id; one held
    // away from its id line is refused, ADR 0058 §2.2), and an id
    // nobody holds yet lands on its id line's shard, else where its
    // create block's NAME routes. Later batches and schema records of
    // the same id follow the first batch's verdict.
    let mut owner_of: BTreeMap<String, usize> = BTreeMap::new();
    for (batch, range) in stream.batches.iter().zip(slices) {
        let shard = match owner_of.get(&batch.context_id) {
            Some(shard) => *shard,
            None => {
                // A create block whose name the map routes nowhere is
                // refused when no shard holds the id — the refusal
                // `POST /contexts` gives the same name. That verdict
                // hinges on existence, so it always asks the shards:
                // `probe_owner`'s single-shard shortcut would answer
                // `Shard(only)` without asking and let the lone shard
                // create a context the map does not route.
                let pinned = map.pinned(&batch.context_id);
                let unrouted_create = pinned.is_none()
                    && batch
                        .create
                        .as_ref()
                        .is_some_and(|spec| map.shard_of(&spec.name).is_none());
                let located = if unrouted_create {
                    let shards: Vec<usize> = map.all().collect();
                    ask_shards(
                        &state,
                        &map,
                        &shards,
                        &batch.context_id,
                        &headers,
                        deadline,
                        started_at,
                    )
                    .await
                } else {
                    probe_placement(
                        &state,
                        &map,
                        &batch.context_id,
                        &headers,
                        deadline,
                        started_at,
                    )
                    .await
                };
                let shard = match located {
                    Located::Shard(shard) => shard,
                    Located::Answered(response) => return response,
                    Located::Unconfirmed { refusal, .. } | Located::Unreached { refusal, .. } => {
                        return refusal;
                    }
                    Located::Missing => match (pinned, &batch.create) {
                        (Some(shard), _) => shard,
                        (None, Some(spec)) => {
                            // The refusal `POST /contexts` gives the same
                            // name — a bad input, not a missing context:
                            // nothing holds the id, and the map says
                            // nowhere it may be created.
                            let Some(shard) = map.shard_of(&spec.name) else {
                                return api::error(
                                    ErrorCode::InvalidArgument,
                                    format!(
                                        "source '{}': no shard owns context '{}' (create name \
                                         '{}', id '{}'): add a route-map entry for it, or a \
                                         '*' fallback for unmapped contexts (TAGURU_ROUTE_MAP); \
                                         nothing was applied",
                                        batch.source, spec.name, spec.name, batch.context_id
                                    ),
                                    started_at,
                                );
                            };
                            shard
                        }
                        // No shard holds the id and nothing says where to
                        // create it: ask the first shard, which refuses in
                        // its own words at the stage a single instance
                        // would — the router stays equivalent instead of
                        // inventing a refusal of its own.
                        (None, None) => FIRST_SHARD,
                    },
                };
                owner_of.insert(batch.context_id.clone(), shard);
                shard
            }
        };
        match chunks.last_mut() {
            Some((last_shard, ranges)) if *last_shard == shard => ranges.push(range),
            _ => chunks.push((shard, vec![range])),
        }
    }
    let assemble = |ranges: &[std::ops::Range<usize>]| {
        let mut chunk = Vec::new();
        for range in ranges {
            chunk.extend_from_slice(&body[range.clone()]);
        }
        Bytes::from(chunk)
    };
    // Schema records route to exactly the ONE shard owning their
    // context — never broadcast, unlike group records below, which
    // can span several — refused whole up front too, before anything
    // ships, the same posture as the batch loop just above (ADR 0009
    // §13).
    let mut schema_shards: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, (context_id, _)) in stream.schemas.iter().enumerate() {
        let shard = match owner_of.get(context_id) {
            Some(shard) => *shard,
            None => {
                match probe_placement(&state, &map, context_id, &headers, deadline, started_at)
                    .await
                {
                    Located::Shard(shard) => shard,
                    Located::Answered(response) => return response,
                    Located::Unconfirmed { refusal, .. } | Located::Unreached { refusal, .. } => {
                        return refusal;
                    }
                    // An id no shard holds: the first shard refuses it in
                    // its own words, as for a batch above.
                    Located::Missing => FIRST_SHARD,
                }
            }
        };
        schema_shards.entry(shard).or_default().push(index);
    }
    // Each owning shard's schema lines, rendered once — preflighted
    // below beside the batch chunks, then applied after them.
    let schema_lines_for = |shard: usize| -> String {
        let mut lines = String::new();
        if let Some(indices) = schema_shards.get(&shard) {
            for &index in indices {
                let (context, installed) = &stream.schemas[index];
                lines.push_str(&crate::export::render_schema(context, installed.document()));
            }
        }
        lines
    };
    // A group record's members are ids (#965): each lands on the shard
    // that holds it — the batch loop's verdict for an id this stream
    // creates, a probe for one it only names. An id nobody holds goes
    // to the first shard, which refuses the missing member in its own
    // words, as a single instance would.
    let mut member_shard: BTreeMap<String, usize> = BTreeMap::new();
    for record in &stream.groups {
        for member in &record.context_ids {
            if member_shard.contains_key(member) {
                continue;
            }
            let shard = match owner_of.get(member) {
                Some(shard) => *shard,
                None => {
                    match probe_placement(&state, &map, member, &headers, deadline, started_at)
                        .await
                    {
                        Located::Shard(shard) => shard,
                        Located::Answered(response) => return response,
                        Located::Unconfirmed { refusal, .. }
                        | Located::Unreached { refusal, .. } => {
                            return refusal;
                        }
                        Located::Missing => FIRST_SHARD,
                    }
                }
            };
            member_shard.insert(member.clone(), shard);
        }
    }
    // Each shard's projected group-record stream, rendered once —
    // preflighted below beside the batch chunks, then applied last.
    // Every record carries its id (#996), so every shard restores the
    // same `group` under the same id, as a `POST /groups` broadcast
    // creates it (ADR 0050 §2.4).
    let group_lines_for = |shard: usize| -> String {
        let mut lines = String::new();
        for record in &stream.groups {
            let projected = crate::groups::StoredGroup {
                context_ids: record
                    .context_ids
                    .iter()
                    .filter(|member| member_shard.get(*member) == Some(&shard))
                    .cloned()
                    .collect(),
                ..record.clone()
            };
            lines.push_str(&crate::export::render_group(&projected));
        }
        lines
    };
    // Preflight: every batch chunk AND every projected group stream
    // dry-runs first, so a refusal a single instance would answer with
    // nothing applied — malformed batches, a scoped key beyond its
    // grant on a batch context or on a group record's closure — is
    // answered the same way here, with nothing applied on any shard.
    // (A real dry_run request IS its own preflight. Group VALIDATION
    // against live state still runs after the batches land, exactly
    // where the single instance runs it.)
    let preflight_query = "/import?dry_run=true";
    let real_query = if query.dry_run {
        "/import?dry_run=true"
    } else {
        "/import"
    };
    if !query.dry_run {
        let group_shards: Vec<usize> = if stream.groups.is_empty() {
            Vec::new()
        } else {
            map.all().collect()
        };
        let preflights = chunks
            .iter()
            .map(|(shard, ranges)| (*shard, assemble(ranges)))
            .chain(
                schema_shards
                    .keys()
                    .map(|&shard| (shard, Bytes::from(schema_lines_for(shard)))),
            )
            .chain(
                group_shards
                    .iter()
                    .map(|&shard| (shard, Bytes::from(group_lines_for(shard)))),
            );
        for (shard, chunk) in preflights {
            match state
                .call_shard(
                    &map,
                    shard,
                    Method::POST,
                    preflight_query,
                    &headers,
                    Some(chunk),
                    deadline,
                )
                .await
            {
                Ok(answer) if answer.status.is_success() => {}
                Ok(answer) => return passthrough(answer),
                Err(error) => {
                    return unreachable_refusal(
                        &[Unreached {
                            shard: map.url(shard).to_string(),
                            context_ids: Vec::new(),
                            error,
                        }],
                        started_at,
                    );
                }
            }
        }
    }
    // The real run, chunk by chunk in stream order. A refusal that
    // survived preflight (mid-apply IO, a budget spent partway) stops
    // here exactly as it stops a single instance partway: the batches
    // before it landed durably, and re-POSTing the stream is exact.
    let mut batches: Vec<Value> = Vec::new();
    // Landed counts are tallied from each chunk's own batch ranges (and
    // each schema request's own record indices below), never from the
    // parsed outcome arrays: a shard that answered success with an
    // envelope this router could not read still applied its chunk, and
    // a later refusal's "N landed durably" note must count it.
    let mut batches_landed = 0usize;
    for (index, (shard, ranges)) in chunks.iter().enumerate() {
        match state
            .call_shard(
                &map,
                *shard,
                Method::POST,
                real_query,
                &headers,
                Some(assemble(ranges)),
                deadline,
            )
            .await
        {
            Ok(answer) if answer.status.is_success() => {
                batches_landed += ranges.len();
                if let Ok(envelope) = serde_json::from_slice::<ShardEnvelope<Value>>(&answer.body)
                    && let Some(outcomes) = envelope.result.get("batches").and_then(Value::as_array)
                {
                    batches.extend(outcomes.iter().cloned());
                }
            }
            Ok(answer) => {
                return rewrap_import_refusal(
                    answer,
                    Landed {
                        batches: batches_landed,
                        ..Landed::default()
                    },
                    !query.dry_run && index > 0,
                    started_at,
                );
            }
            Err(error) => {
                return unreachable_refusal(
                    &[Unreached {
                        shard: map.url(*shard).to_string(),
                        context_ids: Vec::new(),
                        error,
                    }],
                    started_at,
                );
            }
        }
    }
    // Schema records install after every batch, before groups restore
    // (ADR 0009 §13) — one request per OWNING shard (never broadcast,
    // unlike groups below). A dry run dispatches them too (with
    // dry_run forwarded): the owning shard still parses and
    // scope-checks the record exactly as a single instance's dry run
    // does, while omitting it from the preview (ADR 0009 §13; no
    // read-only twin `put_schema` can preview through).
    // Keyed by the record's ORIGINAL index in `stream.schemas`, not by
    // shard: `schema_shards` iterates in shard-number order, which is
    // not stream order, so accumulating into a plain `Vec` here would
    // silently reorder `result.schemas` relative to what one instance
    // (or a different route-map split) answers for the identical
    // stream — the same equivalence `taguru router`'s own doc promises
    // for every other verb.
    let mut schemas_by_index: BTreeMap<usize, Value> = BTreeMap::new();
    let mut schemas_landed = 0usize;
    for (&shard, indices) in &schema_shards {
        match state
            .call_shard(
                &map,
                shard,
                Method::POST,
                real_query,
                &headers,
                Some(Bytes::from(schema_lines_for(shard))),
                deadline,
            )
            .await
        {
            Ok(answer) if answer.status.is_success() => {
                schemas_landed += indices.len();
                if let Ok(envelope) = serde_json::from_slice::<ShardEnvelope<Value>>(&answer.body)
                    && let Some(outcomes) = envelope.result.get("schemas").and_then(Value::as_array)
                {
                    // `schema_lines_for(shard)` rendered `indices` in
                    // this same order, so the shard's own response
                    // order matches it position for position.
                    for (&index, outcome) in indices.iter().zip(outcomes.iter()) {
                        schemas_by_index.insert(index, outcome.clone());
                    }
                }
            }
            Ok(answer) => {
                let landed = Landed {
                    batches: batches_landed,
                    schemas: schemas_landed,
                    ..Landed::default()
                };
                return rewrap_import_refusal(
                    answer,
                    landed,
                    !query.dry_run && landed.any(),
                    started_at,
                );
            }
            Err(error) => {
                return unreachable_refusal(
                    &[Unreached {
                        shard: map.url(shard).to_string(),
                        context_ids: Vec::new(),
                        error,
                    }],
                    started_at,
                );
            }
        }
    }
    let schemas: Vec<Value> = schemas_by_index.into_values().collect();
    // Group records apply LAST, after every batch (and every schema) —
    // the same order the stream contract promises — projected per
    // shard and broadcast. A dry run dispatches them too (with
    // dry_run forwarded): the shards still parse and scope-check the
    // records exactly as a single instance's dry run does, while
    // omitting them from the preview.
    let mut groups: Vec<Value> = Vec::new();
    if !stream.groups.is_empty() {
        let mut per_group: BTreeMap<usize, Vec<GroupOutcomeWire>> = BTreeMap::new();
        let mut group_shards_landed = 0usize;
        for shard in map.all() {
            match state
                .call_shard(
                    &map,
                    shard,
                    Method::POST,
                    real_query,
                    &headers,
                    Some(Bytes::from(group_lines_for(shard))),
                    deadline,
                )
                .await
            {
                Ok(answer) if answer.status.is_success() => {
                    group_shards_landed += 1;
                    if let Ok(envelope) =
                        serde_json::from_slice::<ShardEnvelope<GroupsOnlyWire>>(&answer.body)
                    {
                        for (position, outcome) in envelope.result.groups.into_iter().enumerate() {
                            per_group.entry(position).or_default().push(outcome);
                        }
                    }
                }
                Ok(answer) => {
                    // The shards before this one hold the restored
                    // records (documented divergence), so the refusal
                    // reports them as landed; a retry restores the same
                    // ids again, so it converges.
                    let landed = Landed {
                        batches: batches_landed,
                        schemas: schemas_landed,
                        groups: stream.groups.len(),
                        group_shards: group_shards_landed,
                    };
                    return rewrap_import_refusal(
                        answer,
                        landed,
                        !query.dry_run && landed.any(),
                        started_at,
                    );
                }
                Err(error) => {
                    return unreachable_refusal(
                        &[Unreached {
                            shard: map.url(shard).to_string(),
                            context_ids: Vec::new(),
                            error,
                        }],
                        started_at,
                    );
                }
            }
        }
        for (_, outcomes) in per_group {
            let Some(first) = outcomes.first() else {
                continue;
            };
            // The label is claimed from the UNION's view, not any one
            // shard's: a projection created empty beside unchanged
            // siblings adds nothing to the union, so the record as a
            // whole is unchanged — while a created projection carrying
            // members (or any shard actually replacing its own copy)
            // means the union's row really changed.
            let outcome = if outcomes.iter().all(|entry| entry.outcome == "created") {
                "created"
            } else if outcomes.iter().any(|entry| {
                entry.outcome == "replaced" || (entry.outcome == "created" && entry.contexts > 0)
            }) {
                "replaced"
            } else {
                "unchanged"
            };
            groups.push(json!({
                "id": first.id,
                "name": first.name,
                "outcome": outcome,
                // Projections partition the member set, so the true
                // count is their sum; the child-group list is
                // broadcast whole, so any shard's count is the count.
                "contexts": outcomes.iter().map(|entry| entry.contexts).sum::<usize>(),
                "groups": first.groups,
            }));
        }
    }
    let mut result = json!({"batches": batches});
    if !schemas.is_empty() {
        result["schemas"] = json!(schemas);
    }
    if !groups.is_empty() {
        result["groups"] = json!(groups);
    }
    api::ok(result, started_at)
}

/// The refusal for a v0.9.7 stream through the router: nothing was
/// applied, and the message names where the same stream DOES import —
/// a single instance (which converts it whole), or each shard directly
/// with the part of the stream that shard should hold.
fn legacy_stream_refusal(started_at: Instant) -> Response {
    api::error(
        ErrorCode::InvalidArgument,
        "this is a v0.9.7 import stream (`taguru_batch` headers): the router cannot route it, \
         because converting it mints context ids on the receiving instance; import it into a \
         single instance, or into each shard directly (POST /import on the shard), then serve \
         that data through the router — see docs/import.html#upgrading-from-0-9-7; nothing \
         was applied",
        started_at,
    )
}

/// What earlier requests of one import already made durable, counted
/// across shards: source batches and schema records on the shards that
/// own them, and the stream's `group` records on every shard the
/// broadcast reached before the refusal.
#[derive(Clone, Copy, Default)]
struct Landed {
    batches: usize,
    schemas: usize,
    groups: usize,
    group_shards: usize,
}

impl Landed {
    fn any(self) -> bool {
        self.batches > 0 || self.schemas > 0 || self.group_shards > 0
    }

    fn describe(self) -> String {
        let mut parts = Vec::new();
        if self.batches > 0 {
            parts.push(format!("{} source(s)", self.batches));
        }
        if self.schemas > 0 {
            parts.push(format!("{} schema record(s)", self.schemas));
        }
        if self.group_shards > 0 {
            parts.push(format!(
                "{} group record(s) on {} shard(s)",
                self.groups, self.group_shards
            ));
        }
        parts.join(" and ")
    }
}

#[derive(Deserialize)]
struct GroupsOnlyWire {
    #[serde(default)]
    groups: Vec<GroupOutcomeWire>,
}

#[derive(Deserialize)]
struct GroupOutcomeWire {
    id: String,
    name: String,
    outcome: String,
    contexts: usize,
    groups: usize,
}

/// A shard refusal from the real (post-preflight) import run, with the
/// cross-chunk truth prepended when earlier chunks, schema records OR
/// group records already landed on a different shard — the failing
/// shard's own note counts only what reached IT, never what an earlier
/// request to a different shard already made durable. Each loop passes
/// only the counts it can have reached ([`Landed`]'s later fields stay
/// 0 before their own loop starts), so the batch loop's wording is
/// unchanged.
///
/// `integrity`/`durable_batches` are RECOMPUTED here from the true
/// cross-shard counts, never copied from the failing shard's own
/// body: that shard only knows what reached IT (0, for a shard whose
/// own request carried nothing before the refusal), which would
/// under-report exactly the way `schema_import_refusal`'s own fix
/// avoids for a single instance. `issues`/`retryable_after_correction`
/// ARE copied verbatim — they describe the failing shard's own
/// refusal (which `context`, which cap), a claim the cross-shard
/// `context` does not change.
fn rewrap_import_refusal(
    answer: ShardAnswer,
    landed: Landed,
    other_landed: bool,
    started_at: Instant,
) -> Response {
    if !other_landed {
        return passthrough(answer);
    }
    let (code, message, issues, retryable) = match serde_json::from_slice::<Value>(&answer.body) {
        Ok(body) => (
            body.get("code")
                .and_then(Value::as_str)
                .unwrap_or("internal")
                .to_string(),
            body.get("error")
                .and_then(Value::as_str)
                .unwrap_or("shard refusal with an unreadable body")
                .to_string(),
            body.get("issues").cloned(),
            body.get("retryable_after_correction").cloned(),
        ),
        Err(_) => (
            "internal".to_string(),
            String::from_utf8_lossy(&answer.body).into_owned(),
            None,
            None,
        ),
    };
    let landed_text = landed.describe();
    let mut rewrapped = json!({
        "status": "error",
        "code": code,
        "error": format!(
            "{landed_text} landed durably on earlier shards before this refusal (re-POSTing the \
             whole stream is exact — each source file replaces its predecessor, each schema install \
             is independent, each group record lands under its own id); the refusing shard says: \
             {message}"
        ),
        // `other_landed` is true only when at least one of the
        // counts is nonzero, so this is always "durable_prefix" here
        // — the `!other_landed` early return above is what answers
        // "nothing_written" (the failing shard's own body, unedited).
        "integrity": "durable_prefix",
        "time": started_at.elapsed().as_secs_f64(),
    });
    if landed.batches > 0 {
        rewrapped["durable_batches"] = json!(landed.batches);
    }
    if let Some(issues) = issues {
        rewrapped["issues"] = issues;
    }
    if let Some(retryable) = retryable {
        rewrapped["retryable_after_correction"] = retryable;
    }
    (
        answer.status,
        [(header::CONTENT_TYPE, "application/json")],
        rewrapped.to_string(),
    )
        .into_response()
}
