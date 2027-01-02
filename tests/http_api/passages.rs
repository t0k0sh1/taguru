//! Passage storage, citation, and paragraph-level search.

use serde_json::{Value, json};

use crate::support::*;

/// The hybrid-search wire contract on a lexical-only server: hits are
/// paragraph-granular, every hit carries its lane evidence, the
/// top-level score stays the raw BM25 number (no semantic lane ran),
/// and the vector key is absent rather than null.
#[test]
fn passage_search_serves_paragraph_hits_with_lane_evidence() {
    let server = Server::start("passage-lanes");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({"passages": {
            "docs/aomine.md": "青嶺酒造は雲居県霧沢町の蔵元である。\n\n\
                原料米には山田錦を使い、精米歩合は50パーセントまで磨く。"
        }})),
    );

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("sake")),
        Some(json!({"query": "精米歩合はどこまで磨く?", "limit": 3})),
    );
    let hit = &page["hits"][0];
    assert_eq!(hit["source_id"], "docs/aomine.md");
    assert_eq!(hit["paragraph"], 1, "the hit names the answering PARAGRAPH");
    assert!(hit["text"].as_str().unwrap().starts_with("原料米"), "{hit}");
    assert_eq!(hit["lanes"]["bm25"]["rank"], 1, "{hit}");
    assert_eq!(
        hit["score"], hit["lanes"]["bm25"]["score"],
        "lexical-only deployments keep raw BM25 score semantics"
    );
    assert!(
        hit["lanes"].get("vector").is_none(),
        "no provider, no vector key: {hit}"
    );

    // The response-level plan (#151): the same story the per-hit
    // evidence cannot tell — the semantic lane never ran here, and why.
    let plan = &page["plan"]["contexts"][0];
    assert_eq!(plan["context_name"], "sake", "{page}");
    assert_eq!(plan["lanes"]["bm25"]["ran"], json!(true), "{page}");
    assert_eq!(plan["lanes"]["vector"]["ran"], json!(false), "{page}");
    assert_eq!(
        plan["lanes"]["vector"]["reason"],
        json!("no embedding provider is configured"),
        "{page}"
    );

    // A zero limit asks for nothing and gets nothing — but still says
    // what it did (nothing, on both lanes).
    let none = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("sake")),
        Some(json!({"query": "精米", "limit": 0})),
    );
    assert_eq!(none["hits"].as_array().unwrap().len(), 0);
    assert_eq!(
        none["plan"]["contexts"][0]["lanes"]["bm25"],
        json!({"ran": false, "reason": "the requested limit is 0"}),
        "{none}"
    );
}

/// The citation endpoint's wire contract: given a known (source,
/// paragraph), it returns the exact verbatim excerpt `search_passages`
/// would show for that same paragraph — sliced through the one shared
/// `PassageRecord::paragraph` accessor, so the two can never disagree —
/// plus the source, and `section`/`locator` always present as keys
/// (never omitted). This source stored neither, so both resolve to
/// `null`; `citation_resolves_the_section_governing_its_paragraph` and
/// `a_locator_stored_via_store_passages_resolves_on_citation` cover the
/// cases where one is actually stored.
/// ADR 0060 §2.8 (#1114): a hit carries the paragraph's section and
/// locator the way `attributions[]` and a citation do — a `table`
/// locator says the hit is a row of that table — on the single-context
/// and the cross-context search alike, and leaves both keys out for a
/// paragraph that has neither (ADR 0005 §5).
#[test]
fn passage_hits_carry_the_paragraphs_section_and_locator() {
    let server = Server::start("passages-hit-placement");
    server.ok("POST", "/contexts", Some(json!({"name": "nas"})));
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("nas")),
        Some(json!({
            "passages": {"docs/matrix.md": "スナップショットの前置き。\n\n\
                | 機能 | OS 5.0 |\n|---|---|\n| スナップショット | ○ |\n\n\
                付録はレプリケーションの補足。"},
            "sections": {"docs/matrix.md": [{"paragraph": 1, "section": "機能対応表"}]},
            "locators": {"docs/matrix.md": [
                {"paragraph": 1, "locator": {"kind": "table", "value": "1"}}
            ]}
        })),
    );
    let by_paragraph = |page: &serde_json::Value| -> Vec<(u64, serde_json::Value)> {
        let mut hits: Vec<(u64, serde_json::Value)> = page["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| (hit["paragraph"].as_u64().unwrap(), hit.clone()))
            .collect();
        hits.sort_by_key(|(paragraph, _)| *paragraph);
        hits
    };

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("nas")),
        Some(json!({"query": "スナップショット", "limit": 5})),
    );
    let hits = by_paragraph(&page);
    assert_eq!(
        hits.iter()
            .map(|(paragraph, _)| *paragraph)
            .collect::<Vec<_>>()[..2],
        [0, 1],
        "{page}"
    );
    let (_, before) = &hits[0];
    assert!(
        before.get("section").is_none() && before.get("locator").is_none(),
        "paragraph 0 precedes the section and has no locator: {before}"
    );
    let (_, table) = &hits[1];
    assert_eq!(table["section"], "機能対応表", "{table}");
    assert_eq!(
        table["locator"],
        json!({"kind": "table", "value": "1"}),
        "{table}"
    );

    // The section extends to the next paragraph; the locator does not.
    let appendix = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("nas")),
        Some(json!({"query": "レプリケーション", "limit": 5})),
    );
    let (_, hit) = by_paragraph(&appendix)
        .into_iter()
        .find(|(paragraph, _)| *paragraph == 2)
        .unwrap_or_else(|| panic!("{appendix}"));
    assert_eq!(hit["section"], "機能対応表", "{hit}");
    assert!(hit.get("locator").is_none(), "{hit}");

    let cross = server.ok(
        "POST",
        "/sources/search",
        Some(json!({"context_ids": [server.cx("nas")], "query": "スナップショット"})),
    );
    let table = cross["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hit| hit["paragraph"] == 1)
        .unwrap_or_else(|| panic!("{cross}"));
    assert_eq!(table["section"], "機能対応表", "{cross}");
    assert_eq!(table["locator"]["kind"], "table", "{cross}");
    let _ = std::fs::remove_dir_all(server.stop_gracefully());
}

#[test]
fn citation_returns_the_verbatim_paragraph_named_by_source_and_paragraph() {
    let server = Server::start("citation-hit");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({"passages": {
            "docs/aomine.md": "青嶺酒造は雲居県霧沢町の蔵元である。\n\n\
                原料米には山田錦を使い、精米歩合は50パーセントまで磨く。"
        }})),
    );

    let citation = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "docs/aomine.md", "paragraph": 1})),
    );
    assert_eq!(
        citation["text"], "原料米には山田錦を使い、精米歩合は50パーセントまで磨く。",
        "{citation}"
    );
    assert_eq!(citation["source_id"], "docs/aomine.md");
    let object = citation.as_object().unwrap();
    assert!(
        object.contains_key("section") && citation["section"].is_null(),
        "section is present and null, never omitted: {citation}"
    );
    assert!(
        object.contains_key("locator") && citation["locator"].is_null(),
        "locator is present and null, never omitted: {citation}"
    );
}

/// #1040: the citation body names its source as `source_id`; the old
/// `{source, paragraph}` body is refused (no compatibility alias), and
/// the corrective body answers with `source_id` in the response.
#[test]
fn citation_refuses_the_old_source_body_and_answers_source_id() {
    let server = Server::start("citation-source-id");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({"passages": {"docs/aomine.md": "一段落だけ。"}})),
    );

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source": "docs/aomine.md", "paragraph": 0})),
    );
    // Well-formed JSON missing a required field: the server-wide 422
    // `malformed_request` shape (see errors.rs), not a 400.
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], json!("malformed_request"), "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("source_id"),
        "the refusal names the missing field: {body}"
    );

    let citation = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "docs/aomine.md", "paragraph": 0})),
    );
    assert_eq!(citation["source_id"], "docs/aomine.md", "{citation}");
    assert_eq!(citation["text"], "一段落だけ。", "{citation}");
    assert!(citation.get("source").is_none(), "{citation}");
}

/// A locator (ADR 0007 §7) stored via `store_passages` resolves on
/// citation exactly like a section does, and is independent of it — a
/// paragraph with no section marker can still carry a locator.
#[test]
fn a_locator_stored_via_store_passages_resolves_on_citation() {
    let server = Server::start("locator-store");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"manual.pdf": "導入。\n\n本編。"},
            "locators": {"manual.pdf": [{"paragraph": 1, "locator": {"kind": "page", "value": "12"}}]}
        })),
    );

    let citation = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "manual.pdf", "paragraph": 1})),
    );
    assert_eq!(
        citation["locator"],
        json!({"kind": "page", "value": "12"}),
        "{citation}"
    );
    assert!(citation["section"].is_null(), "{citation}");

    // Paragraph 0 carries no locator of its own — never a fabricated
    // value, and never the paragraph-1 locator extending backward.
    let citation0 = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "manual.pdf", "paragraph": 0})),
    );
    assert!(citation0["locator"].is_null(), "{citation0}");
}

/// Unknown source, an out-of-range paragraph position, and an unknown
/// context all speak the same `ApiError` shape (never a panic), each
/// with a message naming what was not found.
#[test]
fn citation_reports_clear_errors_for_unknown_source_paragraph_and_context() {
    let server = Server::start("citation-miss");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({"passages": {"docs/aomine.md": "一段落だけ。"}})),
    );

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "docs/ghost.md", "paragraph": 0})),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["status"], json!("error"), "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("docs/ghost.md"),
        "{body}"
    );

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "docs/aomine.md", "paragraph": 9})),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["status"], json!("error"), "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("docs/aomine.md"),
        "{body}"
    );

    let (status, body) = server.call(
        "POST",
        &format!(
            "/contexts/{}/citations",
            "00000000-0000-4000-8000-00000000dead"
        ),
        Some(json!({"source_id": "docs/aomine.md", "paragraph": 0})),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["status"], json!("error"), "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("00000000-0000-4000-8000-00000000dead"),
        "{body}"
    );
}

/// A section stored via import resolves on the citation endpoint too:
/// `AppState::citation` reads it off the very same `PassageRecord` via
/// `section_for`, the accessor `resolve_markers` uses for association
/// attributions, so both report the same label for the same paragraph.
/// The paragraph preceding the first marker still resolves to `null`.
#[test]
fn citation_resolves_the_section_governing_its_paragraph() {
    let server = Server::start("citation-section");
    let batch = "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-sections\", \
                 \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n\
                 {\"passage\": \"蔵の杜氏は高瀬。\\n\\n創業は1907年。\"}\n\
                 {\"paragraph\": 1, \"section\": \"沿革\"}\n";
    let (status, result) = post_import(&server, batch, None);
    assert_eq!(status, 200, "{result}");
    assert_eq!(
        result["result"]["batches"][0]["sections_stored"],
        json!(1),
        "{result}"
    );

    let before = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "doc-sections", "paragraph": 0})),
    );
    assert_eq!(before["text"], "蔵の杜氏は高瀬。", "{before}");
    assert!(
        before["section"].is_null(),
        "paragraph 0 precedes the first marker: {before}"
    );

    let after = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "doc-sections", "paragraph": 1})),
    );
    assert_eq!(after["text"], "創業は1907年。", "{after}");
    assert_eq!(after["section"], json!("沿革"), "{after}");
}

/// doc2query over HTTP: questions ride the store request per source,
/// out-of-range ones are dropped with their count reported (never
/// failing the passage), and questions for a source the request does
/// not carry are refused outright.
#[test]
fn store_passages_accepts_questions_and_reports_the_bookkeeping() {
    let server = Server::start("passage-questions");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    let result = server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"doc": "一つ目。\n\n二つ目。"},
            "questions": {"doc": [
                {"paragraph": 1, "question": "二つ目は何?"},
                {"paragraph": 9, "question": "存在しない段落への質問?"}
            ]}
        })),
    );
    assert_eq!(result["stored"], 1, "{result}");
    assert_eq!(result["questions_stored"], 1, "{result}");
    assert_eq!(result["questions_dropped"], 1, "{result}");

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {},
            "questions": {"ghost": [{"paragraph": 0, "question": "誰の質問?"}]}
        })),
    );
    assert_eq!(status, 400, "{body}");
}

/// Section markers over HTTP: they ride the store request per source
/// exactly like questions, out-of-range ones are dropped with their
/// count reported (never failing the passage), and sections for a
/// source the request does not carry are refused outright.
#[test]
fn store_passages_accepts_sections_and_reports_the_bookkeeping() {
    let server = Server::start("passage-sections");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    let result = server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"doc": "一つ目。\n\n二つ目。"},
            "sections": {"doc": [
                {"paragraph": 1, "section": "沿革"},
                {"paragraph": 9, "section": "存在しない段落"}
            ]}
        })),
    );
    assert_eq!(result["stored"], 1, "{result}");
    assert_eq!(result["sections_stored"], 1, "{result}");
    assert_eq!(result["sections_dropped"], 1, "{result}");

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {},
            "sections": {"ghost": [{"paragraph": 0, "section": "幽霊"}]}
        })),
    );
    assert_eq!(status, 400, "{body}");
}

#[test]
fn store_passages_accepts_locators_and_reports_the_bookkeeping() {
    let server = Server::start("passage-locators");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    let result = server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"doc": "一つ目。\n\n二つ目。"},
            "locators": {"doc": [
                {"paragraph": 1, "locator": {"kind": "page", "value": "12"}},
                {"paragraph": 9, "locator": {"kind": "page", "value": "存在しない段落"}}
            ]}
        })),
    );
    assert_eq!(result["stored"], 1, "{result}");
    assert_eq!(result["locators_stored"], 1, "{result}");
    assert_eq!(result["locators_dropped"], 1, "{result}");

    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {},
            "locators": {"ghost": [{"paragraph": 0, "locator": {"kind": "page", "value": "1"}}]}
        })),
    );
    assert_eq!(status, 400, "{body}");
}

/// The live path proves the same resolution as import: a section set
/// via `POST /sources` (not the batch importer) governs its paragraph
/// on the citation endpoint too, the same way
/// `citation_resolves_the_section_governing_its_paragraph` proves it
/// for import — and the paragraph preceding the first marker still
/// resolves to `null`.
#[test]
fn a_section_stored_via_store_passages_resolves_on_citation() {
    let server = Server::start("store-passages-citation-section");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "蔵の知識"})),
    );
    let result = server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {"doc-sections": "蔵の杜氏は高瀬。\n\n創業は1907年。"},
            "sections": {"doc-sections": [{"paragraph": 1, "section": "沿革"}]}
        })),
    );
    assert_eq!(result["sections_stored"], 1, "{result}");

    let before = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "doc-sections", "paragraph": 0})),
    );
    assert_eq!(before["text"], "蔵の杜氏は高瀬。", "{before}");
    assert!(
        before["section"].is_null(),
        "paragraph 0 precedes the first marker: {before}"
    );

    let after = server.ok(
        "POST",
        &format!("/contexts/{}/citations", server.cx("sake")),
        Some(json!({"source_id": "doc-sections", "paragraph": 1})),
    );
    assert_eq!(after["text"], "創業は1907年。", "{after}");
    assert_eq!(after["section"], json!("沿革"), "{after}");
}

/// /live is the pure liveness probe: 200 whenever the process answers,
/// unauthenticated, unconditional — /health keeps the readiness
/// (write-path) signal.
#[test]
fn live_answers_unauthenticated_even_with_auth_on() {
    let server = Server::start_with_env("http-live", &[("TAGURU_API_TOKEN", "opskey")]);
    let (status, body) = server.call("GET", "/live", None);
    assert_eq!(status, 200);
    assert_eq!(body, json!("ok"));
}

/// A minimal OpenAI-style embeddings endpoint on a local port: every
/// `input` text gets a fixed unit vector by content — りんご texts sit
/// on the first axis, みかん queries at cosine 0.28 to them, anything
/// else orthogonal — so floor arithmetic over the real HTTP transport
/// is as deterministic as the registry tests' in-process mock.
pub(crate) fn spawn_fruity_embeddings() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let body_start = loop {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                    if let Some(at) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        break at + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&buffer[..body_start]).to_string();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                while buffer.len() < body_start + length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                }
                let request: serde_json::Value =
                    serde_json::from_slice(&buffer[body_start..body_start + length]).unwrap();
                let data: Vec<serde_json::Value> = request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|text| {
                        let text = text.as_str().unwrap();
                        let vector = if text.contains("みかん") {
                            let x = 0.28f64;
                            vec![x, (1.0 - x * x).sqrt(), 0.0]
                        } else if text.contains("りんご") {
                            vec![1.0, 0.0, 0.0]
                        } else {
                            vec![0.0, 0.0, 1.0]
                        };
                        json!({ "embedding": vector })
                    })
                    .collect();
                let body = json!({ "data": data }).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    format!("http://{addr}/v1/embeddings")
}

/// The per-request `semantic_floor` override rides every search
/// surface — the single-context handler, the explain handler (which
/// must account for the call actually made), and the cross-context
/// fan-out — through a real embedding round trip: a 0.28-cosine
/// paraphrase hidden by the 0.35 default floor is admitted by an
/// override of 0.2, and the explanation names the floor it ran under.
#[test]
fn search_semantic_floor_override_rides_every_search_surface() {
    let provider = spawn_fruity_embeddings();
    let server = Server::start_with_env(
        "passage-floor-override",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "fruit", "description": "果樹園"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("fruit")),
        Some(json!({"passages": {"docs/apple.md": "りんごは真っ赤に実った。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("fruit")),
        None,
    );

    // Under the default floor the paraphrase stays hidden — and the
    // query shares no bigram with the text, so no lexical rescue. The
    // plan names the floor that hid it: a zero-hit response is now
    // distinguishable from a lane that never ran.
    let hidden = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("fruit")),
        Some(json!({"query": "みかん"})),
    );
    assert_eq!(hidden["hits"].as_array().unwrap().len(), 0, "{hidden}");
    let vector_plan = &hidden["plan"]["contexts"][0]["lanes"]["vector"];
    assert_eq!(vector_plan["ran"], json!(true), "{hidden}");
    assert!(
        (vector_plan["floor"].as_f64().unwrap() - 0.35).abs() < 1e-6,
        "the plan reports the server-default floor: {hidden}"
    );

    // The override admits it: a vector-only hit at cosine 0.28.
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("fruit")),
        Some(json!({"query": "みかん", "semantic_floor": 0.2})),
    );
    assert_eq!(page["hits"].as_array().unwrap().len(), 1, "{page}");
    let hit = &page["hits"][0];
    assert_eq!(hit["source_id"], "docs/apple.md");
    assert!(hit["lanes"].get("bm25").is_none(), "no shared term: {hit}");
    let cosine = hit["lanes"]["vector"]["score"].as_f64().unwrap();
    assert!((cosine - 0.28).abs() < 1e-4, "{hit}");
    let overridden = &page["plan"]["contexts"][0]["lanes"]["vector"];
    assert!(
        (overridden["floor"].as_f64().unwrap() - 0.2).abs() < 1e-6,
        "the plan reports the override, not the default: {page}"
    );

    // The explanation reports the floor of the call being explained.
    let explained = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search/explain", server.cx("fruit")),
        Some(json!({"query": "みかん", "source_id": "docs/apple.md", "semantic_floor": 0.2})),
    );
    assert_eq!(explained["verdict"], json!("served"), "{explained}");
    assert_eq!(explained["vector"]["ran"], json!(true), "{explained}");
    let floor = explained["vector"]["floor"].as_f64().unwrap();
    assert!((floor - 0.2).abs() < 1e-6, "{explained}");

    // The cross-context fan-out forwards the same override, and its
    // plan carries the per-target account under the same key.
    let across = server.ok(
        "POST",
        "/sources/search",
        Some(
            json!({"context_ids": [server.cx("fruit")], "query": "みかん", "semantic_floor": 0.2}),
        ),
    );
    assert_eq!(across["hits"].as_array().unwrap().len(), 1, "{across}");
    assert_eq!(
        across["hits"][0]["context_name"],
        json!("fruit"),
        "{across}"
    );
    assert_eq!(
        across["hits"][0]["source_id"],
        json!("docs/apple.md"),
        "{across}"
    );
    let cross_plan = &across["plan"]["contexts"][0];
    assert_eq!(cross_plan["context_name"], json!("fruit"), "{across}");
    assert!(
        (cross_plan["lanes"]["vector"]["floor"].as_f64().unwrap() - 0.2).abs() < 1e-6,
        "{across}"
    );

    // Two targets, two effective floors: a context's own setting beats
    // the server default only for itself, and the plan reports each —
    // the resolution chain was per-context all along, invisibly.
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "veggie", "description": "菜園"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("veggie")),
        Some(json!({"passages": {"docs/tomato.md": "りんごの隣にトマトが実った。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("veggie")),
        None,
    );
    server.ok(
        "PATCH",
        &format!("/contexts/{}", server.cx("veggie")),
        Some(json!({"semantic_floor": 0.6})),
    );
    let split = server.ok(
        "POST",
        "/sources/search",
        Some(json!({"context_ids": [server.cx("fruit"), server.cx("veggie")], "query": "みかん"})),
    );
    let floors: Vec<f64> = split["plan"]["contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["lanes"]["vector"]["floor"].as_f64().unwrap())
        .collect();
    assert!(
        (floors[0] - 0.35).abs() < 1e-6 && (floors[1] - 0.6).abs() < 1e-6,
        "per-context effective floors, in target order: {split}"
    );
}

/// `TAGURU_EMBED_AUTO` must actually embed on the flusher tick: a
/// context created over HTTP carries a minted id distinct from its
/// display name, and the tick used to hand that NAME to the id-keyed
/// refresh — the lookup missed, the refresh returned "no such context",
/// and nothing was ever embedded, with no log line either way. Both
/// lanes are pinned: the gloss refresh (driven by the flushed list) and
/// the passage refresh (driven by its own dirty flag).
#[test]
fn auto_embed_refreshes_both_lanes_on_the_flusher_tick() {
    let provider = spawn_fruity_embeddings();
    let server = Server::start_with_env(
        "auto-embed-tick",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
            ("TAGURU_EMBED_AUTO", "1"),
            ("TAGURU_FLUSH_SECS", "1"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "fruit", "description": "果樹園"})),
    );
    let id = server.cx("fruit");
    assert_ne!(
        id, "fruit",
        "the regression needs an id distinct from the name"
    );
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"docs/apple.md": "りんごは真っ赤に実った。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{id}/associations"),
        Some(json!([
            {"subject": "りんご", "label": "色", "object": "赤", "weight": 1.0}
        ])),
    );

    // No explicit refresh anywhere: only the ticker may fill the lanes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        let status = server.ok("GET", &format!("/contexts/{id}/embeddings"), None);
        if status.get("glosses").is_some() && status.get("passages").is_some() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the flusher tick never embedded the context: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    assert_eq!(status["glosses"]["model"], "fruity-model", "{status}");
    assert_eq!(status["passages"]["model"], "fruity-model", "{status}");
    assert_eq!(status["passages"]["rows"], 1, "{status}");
}

/// The other half of the tick's gate: without `TAGURU_EMBED_AUTO` the
/// flusher never embeds stored paragraphs, even with
/// `TAGURU_EMBED_PASSAGES` on and a provider configured — passage
/// vectors then come only from an explicit refresh. Waits on flush
/// counts, not wall time: ticks run one after another, so once a second
/// tick has flushed, the first tick's passage step has run to completion.
#[test]
fn passages_stay_unembedded_on_the_tick_without_auto_embed() {
    let provider = spawn_fruity_embeddings();
    let server = Server::start_with_env(
        "no-auto-embed-tick",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
            ("TAGURU_FLUSH_SECS", "1"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "fruit", "description": "果樹園"})),
    );
    let id = server.cx("fruit");
    let flushes_ok = || {
        let (_, body) = server.call("GET", "/metrics", None);
        let text = body.as_str().expect("metrics body is text").to_string();
        text.lines()
            .find_map(|line| line.strip_prefix("taguru_flush_total{outcome=\"ok\"} "))
            .and_then(|count| count.trim().parse::<u64>().ok())
            .expect("taguru_flush_total ok series")
    };
    let wait_for_flushes = |at_least: u64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while flushes_ok() < at_least {
            assert!(
                std::time::Instant::now() < deadline,
                "the flusher never reached {at_least} flush(es)"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    let write = |object: &str| {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([
                {"subject": "りんご", "label": "色", "object": object, "weight": 1.0}
            ])),
        );
    };

    let before = flushes_ok();
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"docs/apple.md": "りんごは真っ赤に実った。"}})),
    );
    write("赤");
    wait_for_flushes(before + 1);
    write("紅");
    wait_for_flushes(before + 2);

    let status = server.ok("GET", &format!("/contexts/{id}/embeddings"), None);
    assert!(
        status.get("passages").is_none() && status.get("glosses").is_none(),
        "the tick embedded without TAGURU_EMBED_AUTO: {status}"
    );
}

#[test]
fn a_tick_that_embeds_no_paragraph_reports_none() {
    let provider = spawn_fruity_embeddings();
    let dir = batch_dir("auto-embed-log");
    let log = dir.join("stderr");
    let server = Server::start_logging_to(
        "auto-embed-log",
        &log,
        &[
            ("TAGURU_LOG_FORMAT", "json"),
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
            ("TAGURU_EMBED_AUTO", "1"),
            ("TAGURU_FLUSH_SECS", "1"),
        ],
    );
    let id = server.create_context("fruit");
    let wait_for_rows = |rows: u64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let status = server.ok("GET", &format!("/contexts/{id}/embeddings"), None);
            if status["passages"]["rows"] == rows {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{rows}: {status}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    };
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"a.md": "りんごは赤い。", "b.md": "みかんは甘い。"}})),
    );
    wait_for_rows(2);

    server.ok(
        "POST",
        &format!("/contexts/{id}/sources/retract"),
        Some(json!({"source_id": "b.md"})),
    );
    wait_for_rows(1);
    let data_dir = server.stop_gracefully();

    let log = std::fs::read_to_string(&log).unwrap();
    let embedded: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["fields"]["message"] == "auto-embedded paragraphs")
        .map(|line| line["fields"]["embedded"].clone())
        .collect();
    assert_eq!(embedded, [2], "{log}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&data_dir);
}
