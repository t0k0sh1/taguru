//! Reader annotations (#1208, ADR 0067): a note on a source or one of
//! its paragraphs, written without changing the passage, that survives
//! a re-import (stale when the text changed), goes with an explicit
//! retraction, and travels with a promoted source.

use serde_json::{Value, json};

use crate::support::*;

fn seed(server: &Server, name: &str, text: &str) -> String {
    let id = server.create_context(name);
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"doc.md": text}})),
    );
    id
}

fn annotate(server: &Server, id: &str, body: Value) -> (u16, Value) {
    server.call("POST", &format!("/contexts/{id}/annotations"), Some(body))
}

fn listed(server: &Server, id: &str, source: &str) -> Vec<Value> {
    server.ok(
        "GET",
        &format!("/contexts/{id}/annotations?source_id={source}"),
        None,
    )["annotations"]
        .as_array()
        .unwrap()
        .clone()
}

fn import_passage(server: &Server, id: &str, text: Option<&str>) {
    let mut stream =
        format!("{{\"type\": \"source\", \"context_id\": \"{id}\", \"id\": \"doc.md\"}}\n");
    match text {
        Some(text) => stream.push_str(&format!("{}\n", json!({ "passage": text }))),
        None => stream.push_str(
            "{\"subject\": \"a\", \"label\": \"b\", \"object\": \"c\", \"weight\": 1.0}\n",
        ),
    }
    let (status, body) = post_import(server, &stream, None);
    assert_eq!(status, 200, "{body}");
}

#[test]
fn an_annotation_is_written_listed_and_deleted_without_touching_the_passage() {
    let server = Server::start("annotations-lifecycle");
    let id = seed(&server, "notes", "第1段落。\n\n第2段落。");

    let (status, written) = annotate(
        &server,
        &id,
        json!({"source_id": "doc.md", "paragraph": 1, "body": "2026年版で改訂済み"}),
    );
    assert_eq!(status, 200, "{written}");
    let written = &written["result"];
    assert_eq!(written["source_id"], json!("doc.md"));
    assert_eq!(written["paragraph"], json!(1));
    assert_eq!(written["body"], json!("2026年版で改訂済み"));
    assert_eq!(written["author"], Value::Null, "auth is off");
    assert_eq!(written["stale"], json!(false));
    assert!(written["created_at"].as_u64().unwrap() > 0);
    assert!(written.get("text_sha256").is_none(), "{written}");

    assert_eq!(
        listed(&server, &id, "doc.md"),
        std::slice::from_ref(written)
    );
    let passage = server.ok(
        "POST",
        &format!("/contexts/{id}/sources/lookup"),
        Some(json!({"source_ids": ["doc.md"]})),
    );
    assert_eq!(
        passage["passages"]["doc.md"],
        json!("第1段落。\n\n第2段落。")
    );

    let deleted = server.ok(
        "POST",
        &format!("/contexts/{id}/annotations/delete"),
        Some(json!({"annotation_id": written["id"]})),
    );
    assert_eq!(deleted, json!({"deleted": true, "source_id": "doc.md"}));
    let again = server.ok(
        "POST",
        &format!("/contexts/{id}/annotations/delete"),
        Some(json!({"annotation_id": written["id"]})),
    );
    assert_eq!(again, json!({"deleted": false, "source_id": null}));
    assert!(listed(&server, &id, "doc.md").is_empty());
}

#[test]
fn annotations_survive_a_restart() {
    let server = Server::start("annotations-restart");
    let id = seed(&server, "notes", "本文。");
    let (status, _) = annotate(&server, &id, json!({"source_id": "doc.md", "body": "メモ"}));
    assert_eq!(status, 200);
    let before = listed(&server, &id, "doc.md");

    let data_dir = server.stop_gracefully();
    let server = Server::start_on("annotations-restart", data_dir);
    assert_eq!(listed(&server, &id, "doc.md"), before);
}

#[test]
fn refusals_name_their_cause_and_write_nothing() {
    let server = Server::start("annotations-refusals");
    let id = seed(&server, "notes", "一。\n\n二。");
    let cases = [
        (
            json!({"source_id": "missing.md", "body": "x"}),
            404,
            "no_source",
        ),
        (
            json!({"source_id": "doc.md", "paragraph": 2, "body": "x"}),
            404,
            "no_paragraph",
        ),
        (
            json!({"source_id": "doc.md", "body": ""}),
            400,
            "invalid_argument",
        ),
        (
            json!({"source_id": "doc.md", "body": "x".repeat(4097)}),
            400,
            "invalid_argument",
        ),
        (
            json!({"source_id": "", "body": "x"}),
            400,
            "invalid_argument",
        ),
    ];
    for (body, status, code) in cases {
        let (got, answer) = annotate(&server, &id, body.clone());
        assert_eq!(got, status, "{body} → {answer}");
        assert_eq!(answer["code"], json!(code), "{body} → {answer}");
    }
    let (status, _) = annotate(
        &server,
        &id,
        json!({"source_id": "doc.md", "body": "x".repeat(4096)}),
    );
    assert_eq!(status, 200, "exactly the cap is accepted");
    assert_eq!(listed(&server, &id, "doc.md").len(), 1);

    let (status, answer) = annotate(
        &server,
        "00000000-0000-4000-8000-000000000000",
        json!({"source_id": "doc.md", "body": "x"}),
    );
    assert_eq!(status, 404, "{answer}");
    assert_eq!(answer["code"], json!("no_context"), "{answer}");
}

#[test]
fn a_reimport_keeps_annotations_and_marks_changed_text_stale() {
    let server = Server::start("annotations-reimport");
    let id = seed(&server, "notes", "一。\n\n二。");
    for paragraph in [0, 1] {
        let (status, _) = annotate(
            &server,
            &id,
            json!({"source_id": "doc.md", "paragraph": paragraph, "body": "メモ"}),
        );
        assert_eq!(status, 200);
    }

    import_passage(&server, &id, Some("一。\n\n弐。"));
    let stale: Vec<Value> = listed(&server, &id, "doc.md")
        .iter()
        .map(|annotation| annotation["stale"].clone())
        .collect();
    assert_eq!(stale, [json!(false), json!(true)]);

    import_passage(&server, &id, None);
    assert!(
        listed(&server, &id, "doc.md").is_empty(),
        "an import that leaves no passage takes the annotations with it"
    );
}

#[test]
fn an_explicit_retraction_deletes_the_sources_annotations() {
    let server = Server::start("annotations-retract");
    let id = seed(&server, "notes", "本文。");
    let (status, _) = annotate(&server, &id, json!({"source_id": "doc.md", "body": "メモ"}));
    assert_eq!(status, 200);

    server.ok(
        "POST",
        &format!("/contexts/{id}/sources/retract"),
        Some(json!({"source_id": "doc.md"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"doc.md": "本文。"}})),
    );
    assert!(listed(&server, &id, "doc.md").is_empty());
}

#[test]
fn promotion_carries_annotations_idempotently() {
    let server = Server::start("annotations-promote");
    let scratch = seed(&server, "scratch", "本文。");
    let perm = server.create_context("perm");
    let (status, written) = annotate(
        &server,
        &scratch,
        json!({"source_id": "doc.md", "body": "メモ"}),
    );
    assert_eq!(status, 200);

    for _ in 0..2 {
        server.ok(
            "POST",
            &format!("/contexts/{scratch}/promote"),
            Some(json!({"into": perm, "source_ids": ["doc.md"], "audit": false})),
        );
        assert_eq!(
            listed(&server, &perm, "doc.md"),
            [written["result"].clone()]
        );
    }
    assert_eq!(
        listed(&server, &scratch, "doc.md").len(),
        1,
        "a copy, not a move"
    );

    server.ok(
        "POST",
        &format!("/contexts/{scratch}/promote?dry_run=true"),
        Some(json!({"into": perm, "source_ids": ["doc.md"]})),
    );
    assert_eq!(listed(&server, &perm, "doc.md").len(), 1);
}

#[test]
fn writing_needs_the_write_role_and_records_the_key() {
    let server = Server::start_with_env(
        "annotations-auth",
        &[
            ("TAGURU_API_TOKENS", "scribe:wtok,reader:rtok"),
            (
                "TAGURU_KEY_GRANTS",
                r#"{"scribe": "write", "reader": "read"}"#,
            ),
        ],
    );
    let (status, created) = server.call_with_token(
        "POST",
        "/contexts",
        Some(json!({"name": "notes"})),
        Some("wtok"),
    );
    assert_eq!(status, 200, "{created}");
    let id = created["result"]["id"].as_str().unwrap().to_string();
    server.call_with_token(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"doc.md": "本文。"}})),
        Some("wtok"),
    );

    let body = json!({"source_id": "doc.md", "body": "メモ"});
    let path = format!("/contexts/{id}/annotations");
    let (status, refused) = server.call_with_token("POST", &path, Some(body.clone()), Some("rtok"));
    assert_eq!(status, 403, "{refused}");
    let (status, written) = server.call_with_token("POST", &path, Some(body), Some("wtok"));
    assert_eq!(status, 200, "{written}");
    assert_eq!(written["result"]["author"], json!("scribe"));

    let (status, read) = server.call_with_token(
        "GET",
        &format!("{path}?source_id=doc.md"),
        None,
        Some("rtok"),
    );
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["result"]["annotations"].as_array().unwrap().len(), 1);

    let (status, refused) = server.call_with_token(
        "POST",
        &format!("{path}/delete"),
        Some(json!({"annotation_id": written["result"]["id"]})),
        Some("rtok"),
    );
    assert_eq!(status, 403, "{refused}");
}

fn tool_result(server: &Server, id: u64, name: &str, arguments: Value) -> Value {
    let reply = server.call_tool(id, name, arguments);
    assert!(reply.get("isError").is_none(), "{name} -> {reply}");
    let body: Value = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    body["result"].clone()
}

#[test]
fn the_mcp_tools_annotate_list_and_delete() {
    let server = Server::start("annotations-mcp");
    let id = seed(&server, "notes", "一。\n\n二。");
    let written = tool_result(
        &server,
        1,
        "annotate_passage",
        json!({"context_id": id, "source_id": "doc.md", "paragraph": 0, "body": "メモ"}),
    );
    let annotation_id = written["id"]
        .as_str()
        .expect("the tool returns the annotation")
        .to_string();

    let listed = tool_result(
        &server,
        2,
        "list_annotations",
        json!({"context_id": id, "source_id": "doc.md"}),
    );
    assert_eq!(
        listed["annotations"][0]["id"],
        json!(annotation_id),
        "{listed}"
    );

    let deleted = tool_result(
        &server,
        3,
        "delete_annotation",
        json!({"context_id": id, "annotation_id": annotation_id}),
    );
    assert_eq!(deleted["deleted"], json!(true), "{deleted}");
}

#[test]
fn a_context_at_its_storage_quota_refuses_new_annotations() {
    let capped = "6b2f1c9e-3d4a-4e8b-9f10-2a3b4c5d6e7f";
    let quotas = format!(r#"{{"{capped}": {{"storage_bytes": 1, "cache_bytes": 1048576}}}}"#);
    let server = Server::start_with_env(
        "annotations-quota",
        &[("TAGURU_CONTEXT_QUOTAS", quotas.as_str())],
    );
    server.create_with_id(capped, json!({"name": "capped", "description": "d"}));
    server.ok(
        "POST",
        &format!("/contexts/{capped}/sources"),
        Some(json!({"passages": {"doc.md": "本文。"}})),
    );

    let (status, refused) = annotate(
        &server,
        capped,
        json!({"source_id": "doc.md", "body": "メモ"}),
    );
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");
    assert!(listed(&server, capped, "doc.md").is_empty());
}

#[test]
fn a_promotion_whose_annotation_copy_hits_the_quota_leaves_the_batch_marked_open() {
    let capped = "7c3e2d1f-4b5a-4c9d-8e21-3b4c5d6e7f80";
    let quotas = format!(r#"{{"{capped}": {{"storage_bytes": 1, "cache_bytes": 1048576}}}}"#);
    let server = Server::start_with_env(
        "annotations-promote-quota",
        &[("TAGURU_CONTEXT_QUOTAS", quotas.as_str())],
    );
    let scratch = seed(&server, "scratch", "本文。");
    server.create_with_id(capped, json!({"name": "capped", "description": "d"}));
    let (status, _) = annotate(
        &server,
        &scratch,
        json!({"source_id": "doc.md", "body": "メモ"}),
    );
    assert_eq!(status, 200);

    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{scratch}/promote"),
        Some(json!({"into": capped, "source_ids": ["doc.md"], "audit": false})),
    );
    assert_eq!(status, 507, "{refused}");
    assert_eq!(refused["code"], json!("storage_full"), "{refused}");

    let passage = server.ok(
        "POST",
        &format!("/contexts/{capped}/sources/lookup"),
        Some(json!({"source_ids": ["doc.md"]})),
    );
    assert_eq!(passage["passages"]["doc.md"], json!("本文。"));
    assert!(listed(&server, capped, "doc.md").is_empty());
    let markers: Vec<_> = std::fs::read_dir(&server.data_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(capped) && name.ends_with(".importing"))
        .collect();
    assert_eq!(markers.len(), 1, "{markers:?}");
}
