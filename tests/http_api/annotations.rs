//! Reader annotations (#1208, ADR 0067): a note on a source or one of
//! its paragraphs, written without changing the passage, that survives
//! a re-import (stale when the text changed), goes with an explicit
//! retraction, travels with a promoted source, and rides the export
//! into a restore.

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
fn an_export_restores_its_annotations_whole_and_a_repeat_adds_none() {
    let server = Server::start("annotations-export");
    let id = seed(&server, "sake", "壱。\n\n弐。");
    for body in [
        json!({"source_id": "doc.md", "paragraph": 1, "body": "二段落目"}),
        json!({"source_id": "doc.md", "body": "全体"}),
    ] {
        assert_eq!(annotate(&server, &id, body).0, 200);
    }
    import_passage(&server, &id, Some("壱。\n\n改。"));
    let before = listed(&server, &id, "doc.md");
    assert_eq!(before[0]["stale"], true);

    let (status, exported) = server.call("GET", &format!("/contexts/{id}/export"), None);
    assert_eq!(status, 200, "{exported}");
    let stream = exported.as_str().unwrap().to_string();
    assert_eq!(stream.matches("\"annotation\"").count(), 2, "{stream}");

    server.ok("DELETE", &format!("/contexts/{id}"), None);
    let (status, previewed) = post_import_dry_run(&server, &stream, None);
    assert_eq!(status, 200, "{previewed}");
    assert_eq!(previewed["result"]["batches"][0]["annotations_stored"], 2);
    let (status, restored) = post_import(&server, &stream, None);
    assert_eq!(status, 200, "{restored}");
    assert_eq!(restored["result"]["batches"][0]["annotations_stored"], 2);
    assert_eq!(
        listed(&server, &id, "doc.md"),
        before,
        "ids, times and staleness return"
    );

    let (status, repeated) = post_import(&server, &stream, None);
    assert_eq!(status, 200, "{repeated}");
    assert_eq!(repeated["result"]["batches"][0]["annotations_stored"], 0);
    assert_eq!(listed(&server, &id, "doc.md"), before);
}

#[test]
fn a_promotion_dry_run_counts_the_annotations_it_would_add() {
    let server = Server::start("annotations-promote-preview");
    let scratch = seed(&server, "scratch", "本文。");
    let perm = server.create_context("perm");
    assert_eq!(
        annotate(
            &server,
            &scratch,
            json!({"source_id": "doc.md", "body": "メモ"})
        )
        .0,
        200
    );
    let promote = |dry_run: bool| {
        server.ok(
            "POST",
            &format!("/contexts/{scratch}/promote?dry_run={dry_run}"),
            Some(json!({"into": perm, "source_ids": ["doc.md"], "audit": false})),
        )["batches"][0]["annotations_stored"]
            .clone()
    };
    assert_eq!(promote(true), 1);
    assert_eq!(promote(false), 1);
    assert_eq!(promote(true), 0);
    assert_eq!(promote(false), 0);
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
        &[("TAGURU_CONTEXT_QUOTAS", quotas.as_str()), NO_FLUSH],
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
fn a_promotion_whose_passage_crosses_the_quota_still_carries_its_annotations() {
    let capped = "7c3e2d1f-4b5a-4c9d-8e21-3b4c5d6e7f80";
    let quotas = format!(r#"{{"{capped}": {{"storage_bytes": 1, "cache_bytes": 1048576}}}}"#);
    let server = Server::start_with_env(
        "annotations-promote-quota",
        &[("TAGURU_CONTEXT_QUOTAS", quotas.as_str()), NO_FLUSH],
    );
    let scratch = seed(&server, "scratch", "本文。");
    server.create_with_id(capped, json!({"name": "capped", "description": "d"}));
    let (status, _) = annotate(
        &server,
        &scratch,
        json!({"source_id": "doc.md", "body": "メモ"}),
    );
    assert_eq!(status, 200);

    server.ok(
        "POST",
        &format!("/contexts/{scratch}/promote"),
        Some(json!({"into": capped, "source_ids": ["doc.md"], "audit": false})),
    );

    let carried = listed(&server, capped, "doc.md");
    assert_eq!(carried.len(), 1, "{carried:?}");
    assert_eq!(carried[0]["body"], json!("メモ"));
    let markers: Vec<_> = std::fs::read_dir(&server.data_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".importing"))
        .collect();
    assert!(markers.is_empty(), "{markers:?}");
    let (status, refused) = annotate(
        &server,
        capped,
        json!({"source_id": "doc.md", "body": "もう一つ"}),
    );
    assert_eq!(status, 507, "{refused}");
}

fn search(server: &Server, id: &str, query: &str) -> Value {
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources/search"),
        Some(json!({"query": query})),
    )
}

fn bodies(annotations: &Value) -> Vec<&str> {
    annotations
        .as_array()
        .unwrap_or_else(|| panic!("no annotations in {annotations}"))
        .iter()
        .map(|annotation| annotation["body"].as_str().unwrap())
        .collect()
}

fn note(server: &Server, id: &str, paragraph: Option<u32>, body: &str) -> String {
    let (status, written) = annotate(
        server,
        id,
        json!({"source_id": "doc.md", "paragraph": paragraph, "body": body}),
    );
    assert_eq!(status, 200, "{written}");
    written["result"]["id"].as_str().unwrap().to_string()
}

#[test]
fn reads_show_the_paragraphs_and_the_whole_sources_notes_newest_first() {
    let server = Server::start("annotations-reads");
    let id = seed(&server, "notes", "杜氏は高瀬。\n\n蔵は1832年創業。");
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"plain.md": "杜氏の話。"}})),
    );
    note(&server, &id, None, "全体: 2019年の資料");
    note(&server, &id, Some(0), "段落0: 杜氏は2024年に交代");
    note(&server, &id, Some(1), "段落1: 創業年は諸説あり");

    let cite = |paragraph: u32| {
        server.ok(
            "POST",
            &format!("/contexts/{id}/citations"),
            Some(json!({"source_id": "doc.md", "paragraph": paragraph})),
        )
    };
    let first = cite(0);
    assert_eq!(
        bodies(&first["annotations"]),
        ["段落0: 杜氏は2024年に交代", "全体: 2019年の資料"]
    );
    assert_eq!(first["text"], json!("杜氏は高瀬。"));
    assert!(first.get("annotations_omitted").is_none(), "{first}");
    assert_eq!(
        bodies(&cite(1)["annotations"]),
        ["段落1: 創業年は諸説あり", "全体: 2019年の資料"]
    );

    let lookup = server.ok(
        "POST",
        &format!("/contexts/{id}/sources/lookup"),
        Some(json!({"source_ids": ["doc.md", "plain.md"]})),
    );
    assert_eq!(
        bodies(&lookup["annotations"]["doc.md"]),
        [
            "段落1: 創業年は諸説あり",
            "段落0: 杜氏は2024年に交代",
            "全体: 2019年の資料"
        ]
    );
    assert!(lookup["annotations"].get("plain.md").is_none(), "{lookup}");
    assert!(lookup.get("annotations_omitted").is_none(), "{lookup}");

    let hits = search(&server, &id, "杜氏")["hits"].clone();
    let hit = |source: &str| {
        hits.as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["source_id"] == json!(source))
            .unwrap_or_else(|| panic!("{source} not in {hits}"))
            .clone()
    };
    let annotated = hit("doc.md");
    assert_eq!(annotated["paragraph"], json!(0));
    assert_eq!(
        bodies(&annotated["annotations"]),
        ["段落0: 杜氏は2024年に交代", "全体: 2019年の資料"]
    );
    assert_eq!(annotated["text"], json!("杜氏は高瀬。"));
    let bare = hit("plain.md");
    assert!(bare.get("annotations").is_none(), "{bare}");
}

#[test]
fn a_read_marks_a_note_stale_once_its_text_changed() {
    let server = Server::start("annotations-read-stale");
    let id = seed(&server, "notes", "旧い本文。");
    note(&server, &id, Some(0), "要確認");
    import_passage(&server, &id, Some("新しい本文。"));

    let cited = server.ok(
        "POST",
        &format!("/contexts/{id}/citations"),
        Some(json!({"source_id": "doc.md", "paragraph": 0})),
    );
    assert_eq!(cited["annotations"][0]["stale"], json!(true), "{cited}");
}

#[test]
fn a_repeated_search_shows_a_new_note_and_drops_a_deleted_one() {
    let server = Server::start("annotations-search-cache");
    let id = seed(&server, "notes", "杜氏は高瀬。");
    let before = search(&server, &id, "杜氏");
    assert!(before["hits"][0].get("annotations").is_none(), "{before}");

    let annotation_id = note(&server, &id, Some(0), "交代済み");
    let annotated = search(&server, &id, "杜氏");
    assert_eq!(bodies(&annotated["hits"][0]["annotations"]), ["交代済み"]);

    server.ok(
        "POST",
        &format!("/contexts/{id}/annotations/delete"),
        Some(json!({"annotation_id": annotation_id})),
    );
    let after = search(&server, &id, "杜氏");
    assert!(after["hits"][0].get("annotations").is_none(), "{after}");
}

#[test]
fn a_read_shows_the_ten_newest_notes_and_counts_the_rest() {
    let server = Server::start("annotations-shown-cap");
    let id = seed(&server, "notes", "杜氏は高瀬。");
    for n in 0..12 {
        note(&server, &id, Some(0), &format!("メモ{n}"));
    }
    let newest: Vec<String> = (2..12).rev().map(|n| format!("メモ{n}")).collect();

    let cited = server.ok(
        "POST",
        &format!("/contexts/{id}/citations"),
        Some(json!({"source_id": "doc.md", "paragraph": 0})),
    );
    assert_eq!(bodies(&cited["annotations"]), newest);
    assert_eq!(cited["annotations_omitted"], json!(2));

    let hit = &search(&server, &id, "杜氏")["hits"][0];
    assert_eq!(bodies(&hit["annotations"]), newest);
    assert_eq!(hit["annotations_omitted"], json!(2));

    let lookup = server.ok(
        "POST",
        &format!("/contexts/{id}/sources/lookup"),
        Some(json!({"source_ids": ["doc.md"]})),
    );
    assert_eq!(bodies(&lookup["annotations"]["doc.md"]), newest);
    assert_eq!(lookup["annotations_omitted"], json!({"doc.md": 2}));
    assert_eq!(listed(&server, &id, "doc.md").len(), 12);
}

#[test]
fn a_cross_context_search_shows_each_contexts_own_notes() {
    let server = Server::start("annotations-cross-search");
    let annotated = seed(&server, "annotated", "杜氏は高瀬。");
    let bare = seed(&server, "bare", "杜氏は佐藤。");
    note(&server, &annotated, Some(0), "交代済み");

    let page = server.ok(
        "POST",
        "/sources/search",
        Some(json!({"context_ids": [annotated, bare], "query": "杜氏"})),
    );
    let hits = page["hits"].as_array().unwrap();
    let by_text = |text: &str| {
        hits.iter()
            .find(|hit| hit["text"] == json!(text))
            .unwrap_or_else(|| panic!("{text} not in {page}"))
    };
    assert_eq!(
        bodies(&by_text("杜氏は高瀬。")["annotations"]),
        ["交代済み"]
    );
    assert!(
        by_text("杜氏は佐藤。").get("annotations").is_none(),
        "{page}"
    );
}

fn seed_evidence(server: &Server, name: &str) -> String {
    let id = seed(server, name, "青嶺酒造の杜氏は高瀬である。");
    server.ok(
        "POST",
        &format!("/contexts/{id}/associations"),
        Some(json!([
            {"subject": "青嶺酒造", "label": "杜氏", "object": "高瀬", "weight": 1.0,
             "source_id": "doc.md", "paragraph": 0},
        ])),
    );
    id
}

#[test]
fn assembled_evidence_carries_notes_and_charges_them_to_the_budget() {
    let server = Server::start("annotations-evidence");
    let id = seed_evidence(&server, "notes");
    let assemble = || {
        server.ok(
            "POST",
            &format!("/contexts/{id}/evidence"),
            Some(json!({"origins": ["青嶺酒造"]})),
        )
    };
    let before = assemble();
    let note_body = "2024年に杜氏交代";
    note(&server, &id, Some(0), note_body);
    let after = assemble();

    let passage = after["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["kind"] == json!("passage"))
        .unwrap_or_else(|| panic!("no passage item in {after}"));
    assert_eq!(bodies(&passage["passage"]["annotations"]), [note_body]);
    assert_eq!(
        bodies(&after["citations"][0]["citation"]["annotations"]),
        [note_body]
    );
    let used = |package: &Value| package["budget"]["bytes_used"].as_u64().unwrap();
    assert!(
        used(&after) > used(&before) + 2 * note_body.len() as u64,
        "{before}\n{after}"
    );
}

#[test]
fn retrieve_over_mcp_passes_notes_through_on_citations_and_hits() {
    let server = Server::start("annotations-retrieve");
    let id = seed_evidence(&server, "notes");
    note(&server, &id, Some(0), "交代済み");

    let reply = server.call_tool(
        1,
        "retrieve",
        json!({
            "context_id": id, "origins": ["青嶺酒造"],
            "text_fallback_query": "杜氏は高瀬である",
            "text_fallback_only_if_empty": false
        }),
    );
    assert!(reply.get("isError").is_none(), "{reply}");
    let envelope: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        bodies(&envelope["citations"][0]["citation"]["annotations"]),
        ["交代済み"]
    );
    assert_eq!(
        bodies(&envelope["passage_hits"][0]["annotations"]),
        ["交代済み"]
    );
}
