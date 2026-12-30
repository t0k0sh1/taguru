//! Per-context quotas over HTTP (issue #136): the storage ceiling
//! refuses growth with the documented 507 `storage_full` contract
//! while the shrink paths stay open, `/import` stops at the capped
//! batch as a resumable prefix, and both the declared ceilings and
//! the refusal count surface on `/metrics` beside the #137 families.

use serde_json::json;

use super::support::{NO_FLUSH, Server, post_import, post_import_dry_run};

#[test]
fn storage_quota_refuses_growth_with_507_and_keeps_the_ways_down_open() {
    let server = Server::start_with_env(
        "storage-quota",
        &[
            (
                "TAGURU_CONTEXT_QUOTAS",
                r#"{"5a194219-907f-4bed-a835-23b4776c9948": {"storage_bytes": 1, "cache_bytes": 1048576}}"#,
            ),
            ("TAGURU_METRICS_PER_CONTEXT", "1"),
            NO_FLUSH,
        ],
    );

    // Creation is never gated — the declaration waits for the name.
    server.create_with_id(
        "5a194219-907f-4bed-a835-23b4776c9948",
        json!({"name": "capped", "description": "quota'd tenant"}),
    );
    // The first write lands (nothing on disk yet); its WAL append
    // alone carries the family past the one-byte ceiling, so the
    // second growth write refuses with the documented contract.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("capped")),
        Some(json!([{
            "subject": "蔵", "label": "杜氏", "object": "高瀬",
            "weight": 1.0, "source_id": "keep.md"
        }])),
    );
    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{}/associations", server.cx("capped")),
        Some(json!([{
            "subject": "蔵", "label": "銘柄", "object": "青嶺",
            "weight": 1.0, "source_id": "keep.md"
        }])),
    );
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.contains("storage quota"), "{message}");
    assert!(message.contains("retract or compact"), "{message}");

    // Passages are the other growth entrance — same contract.
    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{}/sources", server.cx("capped")),
        Some(json!({"passages": {"keep.md": "原文の段落。"}})),
    );
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");

    // The ways down the refusal names stay open at the ceiling.
    server.ok(
        "POST",
        &format!("/contexts/{}/sources/retract", server.cx("capped")),
        Some(json!({"source_id": "keep.md"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/compact", server.cx("capped")),
        None,
    );

    // An uncapped sibling writes freely through all of it.
    server.create_with_id(
        "ad95d5fa-651b-486d-8923-fe1238d24a4f",
        json!({"name": "free", "description": "no quota"}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("free")),
        Some(json!([{
            "subject": "蔵", "label": "杜氏", "object": "高瀬",
            "weight": 1.0, "source_id": "keep.md"
        }])),
    );

    // The declared ceilings ride the per-context families; the
    // refusals count on their own series; an uncapped context renders
    // no quota series at all.
    let (status, body) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    let text = body.as_str().expect("metrics body is text, not JSON");
    assert!(
        text.contains(&format!("taguru_context_quota_bytes{{context=\"capped\",context_id=\"{}\",resource=\"storage\"}} 1\n", server.cx("capped"))),
        "{text}"
    );
    assert!(
        text.contains(
            &format!("taguru_context_quota_bytes{{context=\"capped\",context_id=\"{}\",resource=\"cache\"}} 1048576\n", server.cx("capped"))
        ),
        "{text}"
    );
    assert!(
        !text.contains(&format!(
            "taguru_context_quota_bytes{{context=\"free\",context_id=\"{}\"",
            server.cx("free")
        )),
        "an uncapped context renders no quota series"
    );
    let refusals = text
        .lines()
        .find_map(|line| {
            line.strip_prefix("taguru_storage_quota_refusals_total ")
                .and_then(|value| value.trim().parse::<u64>().ok())
        })
        .expect("the refusal counter renders");
    assert_eq!(refusals, 2, "one graph refusal, one passages refusal");
}

/// `/import` stops at the first batch whose target context is at its
/// ceiling — a resumable prefix like a spent deadline — after landing
/// every batch before it. A dry run previews straight through: its
/// capacity answers are advisory by documented contract.
#[test]
fn import_stops_at_the_capped_batch_as_a_resumable_prefix() {
    let server = Server::start_with_env(
        "import-quota",
        &[
            (
                "TAGURU_CONTEXT_QUOTAS",
                r#"{"5a194219-907f-4bed-a835-23b4776c9948": {"storage_bytes": 1}}"#,
            ),
            NO_FLUSH,
        ],
    );

    // Put the capped context at its ceiling before the import.
    server.create_with_id(
        "5a194219-907f-4bed-a835-23b4776c9948",
        json!({"name": "capped", "description": "quota'd tenant"}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("capped")),
        Some(json!([{
            "subject": "蔵", "label": "杜氏", "object": "高瀬",
            "weight": 1.0, "source_id": "keep.md"
        }])),
    );

    let stream = concat!(
        "{\"type\": \"source\", \"context_id\": \"ad95d5fa-651b-486d-8923-fe1238d24a4f\", \"id\": \"a.md\", ",
        "\"create\": {\"name\": \"free\", \"description\": \"uncapped\"}}\n",
        "{\"subject\": \"蔵\", \"label\": \"銘柄\", \"object\": \"青嶺\", \"weight\": 1.0}\n",
        "{\"type\": \"source\", \"context_id\": \"5a194219-907f-4bed-a835-23b4776c9948\", \"id\": \"b.md\"}\n",
        "{\"subject\": \"蔵\", \"label\": \"産地\", \"object\": \"灘\", \"weight\": 1.0}\n",
    );
    let (status, previewed) = post_import_dry_run(&server, stream, None);
    assert_eq!(status, 200, "{previewed}");

    let (status, refused) = post_import(&server, stream, None);
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.contains("storage quota"), "{message}");
    assert!(
        message.contains("source file 2 of 2"),
        "the refusal names the resumable position: {message}"
    );
    // The machine-readable half of the same resumable-prefix claim
    // (issue #182): exactly one batch is durable, and the fields say
    // so without parsing the prose.
    assert_eq!(refused["integrity"], json!("durable_prefix"), "{refused}");
    assert_eq!(refused["durable_batches"], json!(1), "{refused}");
    // `stream_refusal` never names an `Issue` (issue #623 finding 5) —
    // `issues_total` stays at its true value of zero and is omitted
    // entirely, the same as `issues` itself already is.
    assert!(
        !refused.as_object().unwrap().contains_key("issues_total"),
        "a refusal with no issues at all must not carry issues_total: {refused}"
    );

    // The uncapped batch before the stop landed whole — the created
    // context AND its association line, not just the create block.
    let directory = server.ok("GET", "/contexts", None);
    let free = directory["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|context| context["name"] == "free")
        .expect("free was created by the landed batch")
        .clone();
    assert_eq!(free["stats"]["associations"], json!(1), "{free}");

    // A header-only batch is a pure source retraction — the
    // import-shaped way down in size — so it passes the admission at
    // the very ceiling that refused the growth batch above.
    let retract_stream = "{\"type\": \"source\", \"context_id\": \"5a194219-907f-4bed-a835-23b4776c9948\", \"id\": \"keep.md\"}\n";
    let (status, retracted) = post_import(&server, retract_stream, None);
    assert_eq!(status, 200, "{retracted}");
}

/// A quota is keyed by the context's id (#966), so a rename moves it
/// nowhere: the renamed context keeps its ceiling, and an uncapped
/// sibling renamed to the old name inherits nothing.
#[test]
fn a_quota_follows_the_id_through_a_rename() {
    let server = Server::start_with_env(
        "quota-rename",
        &[
            (
                "TAGURU_CONTEXT_QUOTAS",
                r#"{"5a194219-907f-4bed-a835-23b4776c9948": {"storage_bytes": 1}}"#,
            ),
            NO_FLUSH,
        ],
    );
    server.create_with_id(
        "5a194219-907f-4bed-a835-23b4776c9948",
        json!({"name": "capped"}),
    );
    server.create_with_id(
        "ad95d5fa-651b-486d-8923-fe1238d24a4f",
        json!({"name": "free"}),
    );
    let capped = "5a194219-907f-4bed-a835-23b4776c9948";
    let free = "ad95d5fa-651b-486d-8923-fe1238d24a4f";
    let write = |id: &str, object: &str| {
        server.call(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([{
                "subject": "蔵", "label": "杜氏", "object": object,
                "weight": 1.0, "source_id": "keep.md"
            }])),
        )
    };
    // The first write lands; its WAL bytes carry the family past the
    // one-byte ceiling, so the second refuses.
    assert_eq!(write(capped, "高瀬").0, 200);

    // Swap the display names: the ceiling stays with the id.
    server.ok(
        "POST",
        &format!("/contexts/{capped}/rename"),
        Some(json!({"to": "free"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{free}/rename"),
        Some(json!({"to": "capped"})),
    );
    let (status, refused) = write(capped, "青嶺");
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");
    // The id is in the message, beside the name — the key the operator
    // edits TAGURU_CONTEXT_QUOTAS by.
    assert!(
        refused["error"].as_str().unwrap().contains(capped),
        "{refused}"
    );
    // The sibling now NAMED "capped" is still uncapped.
    for object in ["一", "二", "三"] {
        assert_eq!(write(free, object).0, 200);
    }
}
