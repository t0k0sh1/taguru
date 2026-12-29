//! `strict`/`warn` on `POST /import` (#382, S4 of #218's ADR 0009
//! split, §7.2/§8.2/§8.3): `predicted_schema_rejection` wired into
//! `apply_batch`/`preview_batch` as the schema twin of
//! `predicted_alias_rejection`. `off`/no-schema byte-identical
//! behavior, `strict` refusing before anything mutates (400, a
//! `batches[{b}].associations[{a}]...`-addressed `Issue`,
//! `nothing_written`/`durable_prefix`), `warn` proceeding with the
//! same `Issue` values riding the success envelope's `issues`, and the
//! reserved `schema:type` label's batch-local guard (409, mode-
//! independent). The associations endpoint's own pre-write arm is
//! S5/#383; `src/schema/check.rs` unit-tests `schema_issues` itself.

use serde_json::{Value, json};

use crate::support::*;

/// One relation (`杜氏`: domain `Brewery`, range `Person`) — enough to
/// exercise a domain violation without needing the range side too.
fn document(mode: &str) -> serde_json::Value {
    json!({
        "type": "schema",
        "mode": mode,
        "closed_labels": false,
        "types": {
            "Brewery": {"is_a": []},
            "Person": {"is_a": []}
        },
        "relations": {
            "杜氏": {"domain": ["Brewery"], "range": ["Person"]}
        }
    })
}

/// A domain violation: `田中` typed `Person` (disjoint from `杜氏`'s
/// declared `domain: [Brewery]`), asserted in the same batch as the
/// fact that types it — ADR 0009 §7.2's union-before-judgment, so line
/// order inside the batch does not matter. `青嶺酒造` (the object) is
/// never typed, so only the subject side violates (§6.1: untyped never
/// violates).
fn domain_violation_batch() -> String {
    "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\"}\n\
     {\"subject\": \"田中\", \"label\": \"schema:type\", \"object\": \"Person\", \"weight\": 1.0}\n\
     {\"subject\": \"田中\", \"label\": \"杜氏\", \"object\": \"青嶺酒造\", \"weight\": 1.0}\n"
        .to_string()
}

fn seed(server: &Server, mode: &str) {
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "d"}),
    );
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(document(mode)),
    );
}

fn associations_count(server: &Server) -> serde_json::Value {
    server.ok("GET", &format!("/contexts/{}", server.cx("sake")), None)["stats"]["associations"]
        .clone()
}

/// `strict`: the domain violation refuses the whole batch before
/// anything mutates — 400 `invalid_argument`, a path-addressed
/// `domain` issue, `nothing_written`, and (unlike a bare error message)
/// the context's stats prove nothing landed.
#[test]
fn strict_domain_violation_refuses_and_writes_nothing() {
    let server = Server::start("schema-import-strict-domain");
    seed(&server, "strict");

    let (status, body) = post_import(&server, &domain_violation_batch(), None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_argument", "{body}");
    assert_eq!(
        body["issues"][0]["path"],
        json!("batches[0].associations[1].subject"),
        "{body}"
    );
    assert_eq!(body["issues"][0]["kind"], json!("domain"), "{body}");
    assert_eq!(body["integrity"], json!("nothing_written"), "{body}");

    assert_eq!(
        associations_count(&server),
        json!(0),
        "a strict schema refusal must not write the type assertion or the fact either"
    );
}

/// Same violation, `?dry_run=true`: the preview refuses identically —
/// `preview_batch` and `apply_batch` share `predicted_schema_rejection`
/// so the two entrances cannot disagree.
#[test]
fn strict_domain_violation_dry_run_refuses_the_same_way() {
    let server = Server::start("schema-import-strict-dry-run");
    seed(&server, "strict");

    let (status, body) = post_import_dry_run(&server, &domain_violation_batch(), None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["issues"][0]["path"],
        json!("batches[0].associations[1].subject"),
        "{body}"
    );
    assert_eq!(associations_count(&server), json!(0), "{body}");
}

/// A `strict` refusal on the second batch of a stream leaves the first
/// batch's write standing — `durable_prefix`, naming exactly how many
/// batches landed (ADR 0009 §8.2).
#[test]
fn strict_domain_violation_on_a_later_batch_reports_a_durable_prefix() {
    let server = Server::start("schema-import-strict-prefix");
    seed(&server, "strict");

    let clean_batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"clean.md\"}\n\
                        {\"subject\": \"alpha\", \"label\": \"connects_to\", \"object\": \"beta\", \
                        \"weight\": 1.0}\n";
    let stream = format!("{clean_batch}{}", domain_violation_batch());

    let (status, body) = post_import(&server, &stream, None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(body["durable_batches"], json!(1), "{body}");
    assert_eq!(
        body["issues"][0]["path"],
        json!("batches[1].associations[1].subject"),
        "the second batch's own index, not the first: {body}"
    );
    assert_eq!(
        associations_count(&server),
        json!(1),
        "the first (clean) batch's association must survive the second batch's refusal"
    );
}

/// `warn`: the batch is applied — `schema_violations` counts the
/// violation, and the success envelope's `issues` carries the exact
/// same `Issue` (ADR 0009 §8.3: "`Issue` values are byte-identical
/// between `warn` and `strict` — only the HTTP status differs").
#[test]
fn warn_domain_violation_applies_and_reports_the_same_issue() {
    let server = Server::start("schema-import-warn");
    seed(&server, "warn");

    let (status, body) = post_import(&server, &domain_violation_batch(), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["batches"][0]["schema_violations"],
        json!(1),
        "{body}"
    );
    assert_eq!(
        body["issues"][0]["path"],
        json!("batches[0].associations[1].subject"),
        "{body}"
    );
    assert_eq!(body["issues"][0]["kind"], json!("domain"), "{body}");

    // Unlike `strict`, the batch actually landed: both the type
    // assertion and the fact.
    assert_eq!(associations_count(&server), json!(2), "{body}");
}

/// `count` independent domain violations in one batch (distinct
/// subjects/objects, so none of them collide) — for exercising the
/// envelope's cross-batch `issues` cap independently of any one
/// batch's own truncation.
fn many_domain_violations_batch(source: &str, count: usize) -> String {
    let mut batch = format!(
        "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"{source}\"}}\n"
    );
    for i in 0..count {
        batch.push_str(&format!(
            "{{\"subject\": \"P{i}\", \"label\": \"schema:type\", \"object\": \"Person\", \
             \"weight\": 1.0}}\n\
             {{\"subject\": \"P{i}\", \"label\": \"杜氏\", \"object\": \"O{i}\", \"weight\": \
             1.0}}\n"
        ));
    }
    batch
}

/// `warn` across a multi-batch stream whose combined violations exceed
/// `MAX_LISTED_ISSUES` (ADR 0009 §8.3): the envelope's `issues` caps at
/// 20 regardless of how many batches contributed, while each batch's
/// own `ImportOutcome.schema_violations` keeps its full, untruncated
/// count — the cap is the envelope's, not lost from the per-batch
/// tally.
#[test]
fn warn_across_batches_caps_the_envelope_but_not_each_batchs_own_count() {
    let server = Server::start("schema-import-warn-cap");
    seed(&server, "warn");

    let stream = format!(
        "{}{}",
        many_domain_violations_batch("a.md", 11),
        many_domain_violations_batch("b.md", 11)
    );
    let (status, body) = post_import(&server, &stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["batches"][0]["schema_violations"],
        json!(11),
        "{body}"
    );
    assert_eq!(
        body["result"]["batches"][1]["schema_violations"],
        json!(11),
        "{body}"
    );
    assert_eq!(
        body["issues"].as_array().unwrap().len(),
        20,
        "22 violations occurred but the envelope must cap at MAX_LISTED_ISSUES: {body}"
    );
}

/// `warn`, `?dry_run=true`: the preview reports the same violation
/// count without writing anything.
#[test]
fn warn_domain_violation_dry_run_previews_the_count() {
    let server = Server::start("schema-import-warn-dry-run");
    seed(&server, "warn");

    let (status, body) = post_import_dry_run(&server, &domain_violation_batch(), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["batches"][0]["schema_violations"],
        json!(1),
        "{body}"
    );
    assert_eq!(associations_count(&server), json!(0), "{body}");
}

/// `off` (and, by construction, no schema at all): the response is
/// byte-identical to today's — no `issues` field rides the envelope at
/// all, and `schema_violations` is 0, even though the same batch would
/// violate the schema under `warn`/`strict`.
#[test]
fn off_mode_never_reports_a_violation_and_omits_issues_entirely() {
    let server = Server::start("schema-import-off");
    seed(&server, "off");

    let (status, body) = post_import(&server, &domain_violation_batch(), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["batches"][0]["schema_violations"],
        json!(0),
        "{body}"
    );
    assert!(
        body.as_object().unwrap().get("issues").is_none(),
        "`issues` must be entirely absent, not an empty array: {body}"
    );
}

/// ADR 0009 §7.2's ordering guarantee: a fact op typed later in the
/// SAME batch validates identically to one typed earlier — `SchemaEnv`
/// is built in full before any op is judged.
#[test]
fn a_type_declared_after_the_fact_it_types_still_validates() {
    let server = Server::start("schema-import-order");
    seed(&server, "strict");

    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\"}\n\
                 {\"subject\": \"田中\", \"label\": \"杜氏\", \"object\": \"青嶺酒造\", \
                 \"weight\": 1.0}\n\
                 {\"subject\": \"田中\", \"label\": \"schema:type\", \"object\": \"Brewery\", \
                 \"weight\": 1.0}\n";
    let (status, body) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(associations_count(&server), json!(2), "{body}");
}

/// ADR 0009 §6.3 guard 2's batch-local bullet: this batch's own
/// `labels` alias resolving to the reserved `schema:type` refuses —
/// mode-independent, so `off` refuses it exactly like `warn`/`strict`
/// would (the gate is "a schema document exists," never "mode != off").
/// Distinct status/kind from a domain violation: a namespace conflict
/// (409 `conflict`), not a refused value.
#[test]
fn a_batch_label_alias_resolving_to_the_reserved_label_refuses_in_every_mode() {
    let server = Server::start("schema-import-reserved");
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "d"}),
    );
    // Interns `schema:type` as an ordinary label before any schema
    // exists (guard 1) — the same precedent
    // `schema.rs::a_label_alias_resolving_to_the_reserved_type_label_refuses_the_put`
    // uses for `PUT /schema` itself.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(
            json!([{"subject": "某社", "label": "schema:type", "object": "Brewery",
                      "weight": 1.0, "source_id": "pre.md"}]),
        ),
    );
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(document("off")),
    );

    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\"}\n\
                 {\"alias\": \"種別\", \"canonical\": \"schema:type\", \"kind\": \"label\"}\n";
    let (status, body) = post_import(&server, batch, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "conflict", "{body}");
    assert_eq!(
        body["issues"][0]["path"],
        json!("batches[0].labels['種別']"),
        "{body}"
    );
    assert_eq!(body["integrity"], json!("nothing_written"), "{body}");
    assert_eq!(
        associations_count(&server),
        json!(1),
        "only the pre-seeded association — the refused batch wrote nothing: {body}"
    );
}

const SAKE: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";

fn source(id: &str, lines: &[Value]) -> String {
    let mut text = format!(
        "{}\n",
        json!({"type": "source", "context_id": SAKE, "id": id})
    );
    for line in lines {
        text.push_str(&format!("{line}\n"));
    }
    text
}

fn edge(subject: &str, label: &str, object: &str) -> Value {
    json!({"subject": subject, "label": label, "object": object, "weight": 1.0})
}

fn refusal_of(status: u16, body: &Value) -> Value {
    json!({
        "status": status,
        "code": body["code"],
        "issues": body["issues"],
        "issues_total": body["issues_total"],
    })
}

fn dry_run_then_import(server: &Server, stream: &str) -> ((u16, Value), (u16, Value)) {
    let previewed = post_import_dry_run(server, stream, None);
    let applied = post_import(server, stream, None);
    (previewed, applied)
}

#[test]
fn a_dry_run_refuses_a_fact_an_earlier_source_of_the_stream_types_out_of_the_domain() {
    let server = Server::start("schema-import-stream-type-refused");
    seed(&server, "strict");
    let stream = format!(
        "{}{}",
        source("types.md", &[edge("田中", "schema:type", "Person")]),
        source("facts.md", &[edge("田中", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 400, "{applied}");
    assert_eq!(
        applied["issues"][0]["path"],
        json!("batches[1].associations[0].subject"),
        "{applied}"
    );
    assert_eq!(
        refusal_of(previewed_status, &previewed),
        refusal_of(applied_status, &applied),
        "dry run: {previewed}\nimport: {applied}"
    );
    assert_eq!(
        previewed["integrity"],
        json!("nothing_written"),
        "{previewed}"
    );
    assert_eq!(applied["integrity"], json!("durable_prefix"), "{applied}");
    assert_eq!(applied["durable_batches"], json!(1), "{applied}");
}

#[test]
fn a_dry_run_accepts_a_fact_an_earlier_source_of_the_stream_types_into_the_domain() {
    let server = Server::start("schema-import-stream-type-accepted");
    seed(&server, "strict");
    let stream = format!(
        "{}{}",
        source("types.md", &[edge("青嶺酒造", "schema:type", "Brewery")]),
        source("facts.md", &[edge("青嶺酒造", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 200, "{applied}");
    assert_eq!(previewed_status, 200, "{previewed}");
    assert_eq!(
        previewed["result"]["batches"], applied["result"]["batches"],
        "dry run: {previewed}\nimport: {applied}"
    );
}

#[test]
fn a_dry_run_accepts_a_fact_once_an_earlier_source_of_the_stream_corrects_the_type() {
    let server = Server::start("schema-import-stream-type-corrected");
    seed(&server, "strict");
    let (status, body) = post_import(
        &server,
        &source("types.md", &[edge("青嶺酒造", "schema:type", "Person")]),
        None,
    );
    assert_eq!(status, 200, "{body}");
    let stream = format!(
        "{}{}",
        source("types.md", &[edge("青嶺酒造", "schema:type", "Brewery")]),
        source("facts.md", &[edge("青嶺酒造", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 200, "{applied}");
    assert_eq!(previewed_status, 200, "{previewed}");
    assert_eq!(
        previewed["result"]["batches"], applied["result"]["batches"],
        "dry run: {previewed}\nimport: {applied}"
    );
}

#[test]
fn a_dry_run_keeps_a_type_another_source_still_asserts_after_the_stream_replaces_one() {
    let server = Server::start("schema-import-stream-type-kept");
    seed(&server, "strict");
    for id in ["types.md", "other.md"] {
        let (status, body) = post_import(
            &server,
            &source(id, &[edge("田中", "schema:type", "Person")]),
            None,
        );
        assert_eq!(status, 200, "{body}");
    }
    let stream = format!(
        "{}{}",
        source("types.md", &[]),
        source("facts.md", &[edge("田中", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 400, "{applied}");
    assert_eq!(
        refusal_of(previewed_status, &previewed),
        refusal_of(applied_status, &applied),
        "dry run: {previewed}\nimport: {applied}"
    );
}

#[test]
fn a_dry_run_judges_a_fact_through_the_aliases_earlier_sources_of_the_stream_declare() {
    let server = Server::start("schema-import-stream-aliases");
    seed(&server, "strict");
    let stream = format!(
        "{}{}{}",
        source(
            "types.md",
            &[
                edge("田中", "schema:type", "Person"),
                edge("蔵", "杜氏", "高瀬"),
                json!({"alias": "タナカ", "canonical": "田中", "kind": "concept"}),
                json!({"alias": "とうじ", "canonical": "杜氏", "kind": "label"}),
            ]
        ),
        source("more.md", &[edge("佐藤", "schema:type", "Person")]),
        source(
            "facts.md",
            &[
                edge("タナカ", "杜氏", "高瀬"),
                edge("佐藤", "とうじ", "高瀬"),
            ]
        ),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 400, "{applied}");
    assert_eq!(applied["issues_total"], json!(2), "{applied}");
    assert_eq!(
        refusal_of(previewed_status, &previewed),
        refusal_of(applied_status, &applied),
        "dry run: {previewed}\nimport: {applied}"
    );
}

#[test]
fn a_warn_dry_run_counts_the_violations_an_earlier_source_of_the_stream_causes() {
    let server = Server::start("schema-import-stream-type-warn");
    seed(&server, "warn");
    let stream = format!(
        "{}{}",
        source("types.md", &[edge("田中", "schema:type", "Person")]),
        source("facts.md", &[edge("田中", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 200, "{applied}");
    assert_eq!(
        applied["result"]["batches"][1]["schema_violations"],
        json!(1),
        "{applied}"
    );
    assert_eq!(previewed_status, 200, "{previewed}");
    assert_eq!(
        previewed["result"]["batches"], applied["result"]["batches"],
        "dry run: {previewed}\nimport: {applied}"
    );
    assert_eq!(previewed["issues"], applied["issues"], "{previewed}");
}

#[test]
fn a_dry_run_does_not_let_a_sibling_contexts_earlier_source_type_a_concept() {
    let server = Server::start("schema-import-stream-type-sibling");
    seed(&server, "strict");
    let sibling = "0b0b7f4e-6f6f-4c0a-9d53-2f5c8b1f6a10";
    let stream = format!(
        "{}\n{}\n{}",
        json!({"type": "source", "context_id": sibling, "id": "types.md", "create": {"name": "other"}}),
        edge("田中", "schema:type", "Person"),
        source("facts.md", &[edge("田中", "杜氏", "高瀬")]),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 200, "{applied}");
    assert_eq!(previewed_status, 200, "{previewed}");
}

fn alias_chain(kind: &str, prefix: &str, onto: &str, hops: usize) -> Vec<Value> {
    (1..=hops)
        .map(|hop| {
            let canonical = if hop == 1 {
                onto.to_string()
            } else {
                format!("{prefix}{}", hop - 1)
            };
            json!({"alias": format!("{prefix}{hop}"), "canonical": canonical, "kind": kind})
        })
        .collect()
}

#[test]
fn a_dry_run_follows_a_long_chain_of_aliases_an_earlier_source_of_the_stream_declares() {
    let server = Server::start("schema-import-stream-alias-chain");
    seed(&server, "strict");
    let mut declaring = vec![
        edge("田中", "schema:type", "Person"),
        edge("蔵", "杜氏", "高瀬"),
    ];
    declaring.extend(alias_chain("concept", "c", "田中", 6));
    declaring.extend(alias_chain("label", "l", "杜氏", 6));
    let stream = format!(
        "{}{}",
        source("types.md", &declaring),
        source(
            "facts.md",
            &[edge("c6", "杜氏", "高瀬"), edge("田中", "l6", "高瀬")]
        ),
    );

    let ((previewed_status, previewed), (applied_status, applied)) =
        dry_run_then_import(&server, &stream);

    assert_eq!(applied_status, 400, "{applied}");
    assert_eq!(applied["issues_total"], json!(2), "{applied}");
    assert_eq!(
        refusal_of(previewed_status, &previewed),
        refusal_of(applied_status, &applied),
        "dry run: {previewed}\nimport: {applied}"
    );
}
