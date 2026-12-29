//! The community verbs and `taguru communities` (issue #166) end to
//! end: the analysis stream carries its revision snapshot, search
//! refuses honestly before an artifact exists and verdicts staleness
//! after one does, the MCP tool routes, and the CLI derives
//! incrementally — an unchanged graph re-runs with zero LLM calls.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::support::*;

/// A raw-body GET — the analysis stream is JSON Lines, which the JSON
/// envelope helpers cannot parse.
fn get_ndjson(server: &Server, path: &str) -> (u16, String) {
    let request = ureq::http::Request::builder()
        .method("GET")
        .uri(format!("{}{path}", server.base))
        .body(())
        .expect("request must assemble");
    let mut response = test_agent().run(request).expect("request must run");
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .read_to_string()
        .expect("body must read");
    (status, body)
}

/// Creates the default communities artifact of the source context named
/// `source_name`: under the id the server derives from the source's id
/// (#966), named `{source_name}::communities`. Returns the artifact's id.
fn create_artifact(server: &Server, source_name: &str) -> String {
    let id = communities_artifact_id(&server.cx(source_name));
    server.create_with_id(&id, json!({"name": format!("{source_name}::communities")}));
    id
}

/// Two 4-cliques with NO bridge: exactly two leaf communities and —
/// with nothing to merge above them — exactly one level, so every
/// LLM-call count below is deterministic.
fn seed_two_cliques(server: &Server, name: &str) {
    server.ok("POST", "/contexts", Some(json!({"name": name})));
    let mut ops = Vec::new();
    for group in ["a", "b"] {
        let members: Vec<String> = (1..=4).map(|index| format!("{group}{index}")).collect();
        for (index, subject) in members.iter().enumerate() {
            for object in &members[index + 1..] {
                ops.push(json!({
                    "subject": subject,
                    "label": "近い",
                    "object": object,
                    "weight": 2.0,
                }));
            }
        }
    }
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx(name)),
        Some(Value::Array(ops)),
    );
}

fn analysis_fingerprints(server: &Server, name: &str) -> (Vec<Value>, Vec<Value>) {
    let (status, body) = get_ndjson(
        server,
        &format!("/contexts/{}/communities", server.cx(name)),
    );
    assert_eq!(status, 200, "{body}");
    let communities: Vec<Value> = body
        .lines()
        .skip(1)
        .map(|line| {
            let community: Value = serde_json::from_str(line).expect("every line parses");
            json!([community["id"], community["fingerprint"]])
        })
        .collect();
    let audit = server.ok(
        "POST",
        &format!("/contexts/{}/consolidation/audit", server.cx(name)),
        Some(json!({"checks": ["contradiction"]})),
    );
    let candidates: Vec<Value> = audit["contradiction"]["candidates"]
        .as_array()
        .expect("the audit lists its candidates")
        .iter()
        .map(|candidate| json!([candidate["kind"], candidate["fingerprint"]]))
        .collect();
    (communities, candidates)
}

/// Issue #1328: edges asserted 0.5, 0.5 and 0.8 hold the sum 1.8, which
/// the mean times the count does not give back.
#[test]
fn fingerprints_hold_through_replay_compaction_and_restart() {
    let no_flush_before_the_kill = [("TAGURU_FLUSH_SECS", "3600")];
    let server = Server::start_with_env("communities-compaction", &no_flush_before_the_kill);
    server.ok("POST", "/contexts", Some(json!({"name": "corpus"})));
    let mut ops = Vec::new();
    for object in ["a", "b"] {
        for weight in [0.5, 0.5, 0.8] {
            ops.push(json!({"subject": "s", "label": "l", "object": object, "weight": weight}));
        }
    }
    for (weight, source) in [
        (0.5, "宣伝"),
        (0.5, "宣伝"),
        (0.8, "宣伝"),
        (-0.1, "doc-2024"),
        (-0.1, "doc-2024"),
    ] {
        ops.push(json!({
            "subject": "s", "label": "l", "object": "c", "weight": weight, "source_id": source,
        }));
    }
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("corpus")),
        Some(Value::Array(ops)),
    );
    let written = analysis_fingerprints(&server, "corpus");
    assert_eq!(written.0.len(), 1, "{written:?}");
    assert!(
        written
            .1
            .iter()
            .any(|candidate| candidate[0] == "contested"),
        "{written:?}"
    );

    let data_dir = server.stop_hard();
    let server = Server::start_on("communities-compaction", data_dir);
    assert_eq!(analysis_fingerprints(&server, "corpus"), written, "replay");

    server.ok(
        "POST",
        &format!("/contexts/{}/compact", server.cx("corpus")),
        Some(json!({})),
    );
    assert_eq!(
        analysis_fingerprints(&server, "corpus"),
        written,
        "compaction"
    );

    let data_dir = server.stop_gracefully();
    let server = Server::start_on("communities-compaction", data_dir);
    assert_eq!(
        analysis_fingerprints(&server, "corpus"),
        written,
        "restart on the compacted image"
    );
}

#[test]
fn a_graph_with_a_concept_tied_between_two_communities_is_analyzed() {
    let server = Server::start_with_env("communities-tie", &[("TAGURU_REQUEST_TIMEOUT_SECS", "5")]);
    server.ok("POST", "/contexts", Some(json!({"name": "tied"})));
    let association = |subject: usize, object: usize| {
        json!({
            "subject": format!("n{subject}"),
            "label": "近い",
            "object": format!("n{object}"),
            "weight": 0.8,
        })
    };
    let pairs = [
        (0, 2),
        (0, 6),
        (1, 5),
        (1, 6),
        (2, 3),
        (3, 5),
        (3, 6),
        (4, 5),
        (5, 6),
    ];
    let ops: Vec<Value> = (0..7)
        .map(|concept| association(concept, concept))
        .chain(pairs.iter().map(|&(a, b)| association(a, b)))
        .collect();
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("tied")),
        Some(Value::Array(ops)),
    );

    let (status, body) = get_ndjson(
        &server,
        &format!("/contexts/{}/communities", server.cx("tied")),
    );
    assert_eq!(status, 200, "{body}");
    let header: Value = serde_json::from_str(body.lines().next().expect("a header line"))
        .expect("the header must parse");
    assert_eq!(header["concept_count"], 7);
    assert_eq!(header["communities"], 2);
}

#[test]
fn the_analysis_stream_carries_the_partition_and_its_revision_snapshot() {
    let server = Server::start("communities-analysis");
    seed_two_cliques(&server, "corpus");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("corpus")), None)["revision"]["graph"]
            .as_u64()
            .expect("a revision");

    let (status, body) = get_ndjson(
        &server,
        &format!("/contexts/{}/communities", server.cx("corpus")),
    );
    assert_eq!(status, 200, "{body}");
    let lines: Vec<Value> = body
        .lines()
        .map(|line| serde_json::from_str(line).expect("every line parses"))
        .collect();
    let header = &lines[0];
    assert_eq!(header["type"], "communities");
    assert_eq!(header["version"], "2026-11-13");
    // The header names the analyzed context by id (#966).
    assert_eq!(header["context_id"], json!(server.cx("corpus")));
    assert!(header.get("context").is_none(), "{header}");
    assert_eq!(header["algorithm"], "louvain-cc/1");
    assert_eq!(header["revision"]["graph"].as_u64(), Some(revision));
    assert_eq!(header["concept_count"], 8);
    assert_eq!(header["levels"], 1);
    let communities = &lines[1..];
    assert_eq!(
        communities.len(),
        header["communities"].as_u64().unwrap() as usize
    );
    assert_eq!(communities.len(), 2);
    for community in communities {
        assert_eq!(community["level"], 0);
        assert_eq!(community["concept_count"], 4);
        assert_eq!(community["members"].as_array().unwrap().len(), 4);
        let fingerprint = community["fingerprint"].as_str().unwrap();
        assert_eq!(fingerprint.len(), 16, "an fnv64 hex digest: {fingerprint}");
        assert!(
            community["members"][0]["strength"].as_f64().unwrap() > 0.0,
            "members carry their intra-community strength"
        );
    }

    let (status, _) = server.call(
        "GET",
        "/contexts/00000000-0000-4000-8000-00000000dead/communities",
        None,
    );
    assert_eq!(status, 404);
}

#[test]
fn search_refuses_without_an_artifact_and_verdicts_staleness_with_one() {
    let server = Server::start("communities-search");
    seed_two_cliques(&server, "sci");

    // No artifact: a refusal that names the build command — absence of
    // analysis must never read as an empty corpus.
    let (status, refusal) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "何がテーマか"})),
    );
    assert_eq!(status, 404, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("taguru communities"),
        "{refusal}"
    );
    // The missing artifact is named by the id the server looked it up
    // under — and only by that id: no context carries it, so there is no
    // display name to put beside it.
    let missing_id = communities_artifact_id(&server.cx("sci"));
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains(&format!("context '{missing_id}' does not exist")),
        "{refusal}"
    );

    // Build the artifact by hand through the same API the CLI uses.
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    create_artifact(&server, "sci");
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4},
        ],
    });
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({
            "passages": {
                "community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。",
                "communities:manifest": manifest.to_string(),
            },
            // What `taguru communities` writes beside every summary: its
            // own fingerprint, read back from the same record (ADR 0056).
            "tags": {"community:L0-0": ["community-fingerprint:00aa00aa00aa00aa"]},
        })),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sci::communities")),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 6.0},
            {"subject": "community:L0-0", "label": "contains", "object": "a2", "weight": 4.0},
        ])),
    );

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(
        page["derived_id"],
        json!(communities_artifact_id(&server.cx("sci")))
    );
    assert_eq!(page["derived_name"], "sci::communities");
    assert_eq!(page["stale"], false, "{page}");
    assert_eq!(page["algorithm"], "louvain-cc/1");
    let hit = &page["hits"][0];
    assert_eq!(hit["community_id"], "L0-0");
    // The manifest's fingerprint rides the hit: the identity that
    // survives a re-run, where `community_id` does not (ADR 0056).
    assert_eq!(hit["fingerprint"], "00aa00aa00aa00aa", "{page}");
    assert_eq!(hit["level"], 0);
    assert_eq!(hit["concept_count"], 4);
    assert!(hit["text"].as_str().unwrap().contains("夏目漱石"));
    let members = hit["members"].as_array().unwrap();
    assert_eq!(members[0]["name"], "a1", "strongest member first");
    assert_eq!(page["plan"]["contexts"][0]["context_name"], "sci");

    // A source-graph write flips the verdict IMMEDIATELY — the cached
    // entry cannot answer, because the source's current graph revision
    // is part of the cache key's params.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sci")),
        Some(json!([
            {"subject": "a1", "label": "新事実", "object": "z9", "weight": 1.0},
        ])),
    );
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(page["stale"], true, "{page}");
    let recorded = page["revision"]["recorded_graph"].as_u64().unwrap();
    let current = page["revision"]["current_graph"].as_u64().unwrap();
    assert!(current > recorded, "{page}");

    // A `derived_id` override pointing nowhere is the same honest refusal.
    let (status, refusal) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石", "derived_id": GHOST_ID})),
    );
    assert_eq!(status, 404, "{refusal}");
    assert!(
        refusal["error"].as_str().unwrap().contains(GHOST_ID),
        "{refusal}"
    );
}

/// #562 item 7: one `search_communities` call must bump the aggregate
/// `taguru_searches_total{op="search_communities"}` exactly once, even
/// though it touches two contexts (the real source and the derived
/// artifact) — each still gets its own per-context `usage.reads` row.
#[test]
fn a_single_search_counts_the_aggregate_once_and_both_contexts_reads() {
    let server = Server::start("communities-search-counts");
    seed_two_cliques(&server, "sci");

    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    create_artifact(&server, "sci");
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4},
        ],
    });
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({"passages": {
            "community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。",
            "communities:manifest": manifest.to_string(),
        }})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sci::communities")),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 6.0},
            {"subject": "community:L0-0", "label": "contains", "object": "a2", "weight": 4.0},
        ])),
    );

    server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );

    let (status, body) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    let text = body.as_str().expect("metrics body is text, not JSON");
    assert!(
        text.contains("taguru_searches_total{op=\"search_communities\",outcome=\"hit\"} 1"),
        "one search over two contexts must bump the aggregate exactly once: {text}"
    );

    let source = server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None);
    assert_eq!(source["usage"]["reads"], json!(1), "{source}");
    let derived = server.ok(
        "GET",
        &format!("/contexts/{}", server.cx("sci::communities")),
        None,
    );
    assert_eq!(derived["usage"]["reads"], json!(1), "{derived}");
}

#[test]
fn the_search_communities_tool_routes_through_mcp() {
    let server = Server::start("communities-mcp");
    seed_two_cliques(&server, "mcp-src");
    let result = server.call_tool(
        1,
        "search_communities",
        json!({"context_id": server.cx("mcp-src"), "query": "テーマ"}),
    );
    // No artifact yet: the tool surfaces the server's refusal — with
    // the build command — as a tool error, not an empty result.
    assert_eq!(result["isError"], true, "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("taguru communities"),
        "{result}"
    );
}

/// A chat stub that answers every completion with a unique, searchable
/// summary and records each request body.
fn stub_chat(replies: Arc<Mutex<Vec<String>>>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let index = {
                let mut replies = replies.lock().unwrap();
                replies.push(String::from_utf8_lossy(&body).into_owned());
                replies.len()
            };
            let content = format!("要約: この共同体のテーマは主題{index}です。");
            let payload =
                json!({"choices": [{"message": {"role": "assistant", "content": content}}]})
                    .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len(),
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    url
}

/// One `taguru communities` run, hermetic like every other binary
/// spawn.
fn run_communities(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    common::scrub_taguru_env(&mut command)
        .arg("communities")
        .args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("communities must run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn the_cli_derives_incrementally_and_dry_run_writes_nothing() {
    let server = Server::start("communities-cli");
    seed_two_cliques(&server, "corp");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];

    // First run: two leaf communities, two summaries, one artifact.
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("2 generated, 0 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 2);
    // The chat body carries exactly the base keys: communities rides
    // extract's ChatClient without ever engaging its structured-output
    // or output-budget options, and a defaulted request must not grow.
    let first: serde_json::Value =
        serde_json::from_str(&requests.lock().unwrap()[0]).expect("a JSON chat body");
    assert_eq!(
        first
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["messages", "model", "temperature"],
        "{first}"
    );
    let prompts = requests.lock().unwrap().join("\n");
    assert!(
        prompts.contains("近い"),
        "leaf prompts carry the induced relations: {prompts}"
    );

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("corp")),
        Some(json!({"query": "共同体のテーマ"})),
    );
    assert_eq!(page["stale"], false, "{page}");
    assert!(!page["hits"].as_array().unwrap().is_empty());
    let hit = &page["hits"][0];
    assert!(hit["text"].as_str().unwrap().contains("要約"));
    assert_eq!(hit["members"].as_array().unwrap().len(), 4);
    assert_eq!(hit["concept_count"], 4);
    // The run tagged each summary with its fingerprint, so the hit
    // reports the same digest the analysis gave that community.
    let (status, analysis) = get_ndjson(
        &server,
        &format!("/contexts/{}/communities", server.cx("corp")),
    );
    assert_eq!(status, 200, "{analysis}");
    let analyzed: Value = analysis
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["id"] == hit["community_id"])
        .expect("the hit's community is in the analysis");
    assert_eq!(hit["fingerprint"], analyzed["fingerprint"], "{page}");

    // Membership landed as queryable edges on the artifact.
    let community = hit["community_id"].as_str().unwrap();
    let members = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("corp::communities")),
        Some(json!({"subject": format!("community:{community}"), "label": "contains"})),
    );
    assert_eq!(members["total"], 4, "{members}");

    // Unchanged graph: the re-run reuses every summary — zero LLM
    // calls is the whole point of the fingerprints.
    let (code, stdout, _) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("0 generated, 2 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 2);

    // One clique's content moves: exactly that community re-summarizes.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("corp")),
        Some(json!([
            {"subject": "a1", "label": "近い", "object": "a2", "weight": 1.0},
        ])),
    );

    // --dry-run sees the pending work but writes nothing and calls
    // nobody — it must succeed with no extract env at all.
    let derived_before = server.ok(
        "GET",
        &format!("/contexts/{}", server.cx("corp::communities")),
        None,
    )["revision"]
        .clone();
    let (code, stdout, _) = run_communities(
        &["--context", &server.cx("corp"), "--dry-run", &server.base],
        &[],
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("1 would generate"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 2);
    let derived_after = server.ok(
        "GET",
        &format!("/contexts/{}", server.cx("corp::communities")),
        None,
    )["revision"]
        .clone();
    assert_eq!(derived_before, derived_after, "a dry run must not write");

    let (code, stdout, _) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("1 generated, 1 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 3);
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("corp")),
        Some(json!({"query": "共同体のテーマ"})),
    );
    assert_eq!(
        page["stale"], false,
        "the refreshed artifact is current: {page}"
    );

    // A torn artifact: the manifest promises a summary the store no
    // longer holds. The graph is unchanged (zero fresh communities),
    // so this is exactly the case where the chat client must still
    // come up — the run repairs the hole with one LLM call.
    let community = page["hits"][0]["community_id"]
        .as_str()
        .unwrap()
        .to_string();
    server.ok(
        "POST",
        &format!(
            "/contexts/{}/sources/retract",
            server.cx("corp::communities")
        ),
        Some(json!({"source_id": format!("community:{community}")})),
    );
    let (code, stdout, _) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("1 generated, 1 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 4);
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("corp")),
        Some(json!({"query": "共同体のテーマ"})),
    );
    assert!(
        !page["hits"].as_array().unwrap().is_empty(),
        "the repaired artifact serves again: {page}"
    );
}

/// A torn earlier run that REWROTE a summary: its batch for one
/// positional id landed with another cluster's text and fingerprint
/// tag, its manifest never did. The next run must not reuse that text
/// under the old manifest's fingerprint for the id — it re-summarizes
/// (ADR 0056: a hit's fingerprint describes the text it serves).
#[test]
fn a_summary_a_torn_run_rewrote_is_resummarized_not_reused() {
    let server = Server::start("communities-torn-rewrite");
    seed_two_cliques(&server, "corp");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("2 generated, 0 reused"), "{stdout}");

    let derived = server.cx("corp::communities");
    let listed = server.ok(
        "GET",
        &format!("/contexts/{derived}/sources?prefix=community:"),
        None,
    );
    let entries = listed["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{listed}");
    let rewritten = entries[0]["id"].as_str().unwrap().to_string();
    let other_tag = entries[1]["tags"][0].as_str().unwrap().to_string();
    assert!(other_tag.starts_with("community-fingerprint:"), "{listed}");
    // What the torn run left: the other community's text and tag under
    // this id, the manifest untouched.
    server.ok(
        "POST",
        &format!("/contexts/{derived}/sources"),
        Some(json!({
            "passages": {rewritten.as_str(): "別の共同体の要約。"},
            "tags": {rewritten.as_str(): [other_tag]},
        })),
    );

    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("1 generated, 1 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 3);
    let looked = server.ok(
        "POST",
        &format!("/contexts/{derived}/sources/lookup"),
        Some(json!({"source_ids": [rewritten.as_str()]})),
    );
    let text = looked["passages"][rewritten.as_str()].as_str().unwrap();
    assert!(!text.contains("別の共同体"), "{looked}");
    let relisted = server.ok(
        "GET",
        &format!("/contexts/{derived}/sources?prefix=community:"),
        None,
    );
    assert_eq!(
        relisted["entries"][0]["tags"], entries[0]["tags"],
        "the re-summarized record carries its own fingerprint again: {relisted}"
    );
}

// --- community_hits: untested refusal/degradation branches -----------------

/// The artifact's own manifest builder, `search_refuses_without_an_
/// artifact_and_verdicts_staleness_with_one`'s setup factored out so
/// the branches below can each mutate one field of an otherwise valid
/// artifact.
fn seed_manifest_artifact(server: &Server, derived: &str, manifest: &Value) {
    let source_name = derived
        .strip_suffix("::communities")
        .expect("a default artifact name");
    create_artifact(server, source_name);
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx(derived)),
        Some(json!({"passages": {
            "community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。",
            "communities:manifest": manifest.to_string(),
        }})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx(derived)),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 6.0},
            {"subject": "community:L0-0", "label": "contains", "object": "a2", "weight": 4.0},
        ])),
    );
}

/// A `communities:manifest` record that fails to parse as JSON — the
/// artifact exists, but its identity record is corrupt, distinct from
/// no artifact at all (which answers "build one", not a 409).
#[test]
fn search_reports_conflict_when_the_manifest_record_does_not_parse() {
    let server = Server::start("communities-manifest-corrupt");
    seed_two_cliques(&server, "sci");
    create_artifact(&server, "sci");
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({"passages": {
            "communities:manifest": "{not valid json",
        }})),
    );

    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["code"], json!("conflict"), "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("does not parse"),
        "{refused}"
    );
    // The artifact exists, so the message names it the way an operator
    // reads it: display name, then the id in parentheses.
    let artifact_id = communities_artifact_id(&server.cx("sci"));
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains(&format!("'sci::communities ({artifact_id})'")),
        "{refused}"
    );
}

/// A manifest that parses but is not one this build reads (ADR 0042):
/// the shape earlier releases stored names no `type`; another kind of
/// record names the wrong one; another format revision, or a null one,
/// is not this build's. Each answers 409 and says to rebuild — never a
/// search served off a record whose shape was guessed at.
#[test]
fn search_reports_conflict_when_the_manifest_is_not_this_builds_format() {
    let server = Server::start("communities-manifest-format");
    seed_two_cliques(&server, "sci");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    let body = |stamp: Value| {
        let mut manifest = json!({
            "algorithm": "louvain-cc/1",
            "source_context_id": server.cx("sci"),
            "revision": revision,
            "levels": 1,
            "communities": [
                {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4},
            ],
        });
        for (key, value) in stamp.as_object().unwrap() {
            manifest[key] = value.clone();
        }
        manifest
    };
    // Seed the artifact once; every case after it rewrites the manifest.
    seed_manifest_artifact(
        &server,
        "sci::communities",
        &body(json!({"type": "communities_manifest"})),
    );
    for (stamp, expected) in [
        (json!({"taguru_communities": 1}), "no `type` column"),
        (
            json!({"type": "consolidation_manifest"}),
            "type 'consolidation_manifest' is not 'communities_manifest'",
        ),
        (
            json!({"type": "communities_manifest", "version": "2008-10-17"}),
            "version '2008-10-17' is not a format",
        ),
    ] {
        overwrite_manifest(
            &server,
            "sci::communities",
            &body(stamp.clone()).to_string(),
        );
        let (status, refused) = server.call(
            "POST",
            &format!("/contexts/{}/communities/search", server.cx("sci")),
            Some(json!({"query": "夏目漱石"})),
        );
        assert_eq!(status, 409, "{stamp}: {refused}");
        assert_eq!(refused["code"], json!("conflict"), "{refused}");
        let message = refused["error"].as_str().unwrap();
        assert!(
            message.contains("is not a manifest this build reads") && message.contains(expected),
            "{stamp}: {message}"
        );
        assert!(message.contains("taguru communities"), "{message}");
    }

    // An explicit null version is a value, not the omission the column
    // allows: the record does not even parse.
    overwrite_manifest(
        &server,
        "sci::communities",
        &body(json!({"type": "communities_manifest", "version": null})).to_string(),
    );
    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("does not parse"),
        "{refused}"
    );

    // Naming the type and no version is this build's own: served.
    overwrite_manifest(
        &server,
        "sci::communities",
        &body(json!({"type": "communities_manifest"})).to_string(),
    );
    let (status, served) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(status, 200, "{served}");
}

/// A manifest whose `source_context` names a DIFFERENT context than
/// the one the search was made against — the artifact answers for
/// somebody else's graph, so serving it would silently mislabel it.
#[test]
fn search_reports_conflict_when_the_manifest_names_a_different_source_context() {
    let server = Server::start("communities-manifest-mismatch");
    seed_two_cliques(&server, "sci");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": GHOST_ID,
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4},
        ],
    });
    seed_manifest_artifact(&server, "sci::communities", &manifest);

    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["code"], json!("conflict"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.contains(GHOST_ID), "{message}");
    assert!(message.contains("sci"), "{message}");
}

/// `check_derived_scope`'s Forbidden: the auth middleware already
/// cleared the PATH context ('sci'), but the DERIVED artifact context
/// ('sci::communities') is a second read target named in the body, and
/// a context-scoped key without a grant on it must be refused just as
/// it would be for the path context — otherwise a context-scoped key
/// could read any context by aiming a search's `derived` field at it.
#[test]
fn search_reports_forbidden_when_the_scoped_key_has_no_grant_on_the_derived_context() {
    let grants = format!(
        r#"{{"reader": {{"role": "read", "contexts": ["{}"]}}}}"#,
        fixed_id("sci")
    );
    let server = Server::start_with_env(
        "communities-derived-scope",
        &[
            ("TAGURU_API_TOKENS", "boss:atok,reader:rtok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let admin = |method: &str, path: &str, body: Option<Value>| {
        server.call_with_token(method, path, body, Some("atok"))
    };
    server.create_fixed_as("sci", "", Some("atok"));
    // The same 4-clique graph `seed_two_cliques` seeds, over an
    // authenticated admin token so the derived-scope grant below can
    // be scoped to a real, non-empty source graph.
    let members: Vec<String> = (1..=4).map(|index| format!("a{index}")).collect();
    let mut ops = Vec::new();
    for (index, subject) in members.iter().enumerate() {
        for object in &members[index + 1..] {
            ops.push(json!({"subject": subject, "label": "近い", "object": object, "weight": 2.0}));
        }
    }
    admin(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sci")),
        Some(Value::Array(ops)),
    );
    let revision =
        admin("GET", &format!("/contexts/{}", server.cx("sci")), None).1["revision"].clone();
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4},
        ],
    });
    let artifact_id = communities_artifact_id(&fixed_id("sci"));
    server.create_with_id_as(
        &artifact_id,
        json!({"name": "sci::communities"}),
        Some("atok"),
    );
    admin(
        "POST",
        &format!("/contexts/{artifact_id}/sources"),
        Some(json!({"passages": {
            "community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。",
            "communities:manifest": manifest.to_string(),
        }})),
    );
    admin(
        "POST",
        &format!("/contexts/{artifact_id}/associations"),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 6.0},
        ])),
    );

    let (status, refused) = server.call_with_token(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
        Some("rtok"),
    );
    assert_eq!(status, 403, "{refused}");
    assert_eq!(refused["code"], json!("forbidden"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    // The refusal names the artifact by id — the id the grant needs —
    // and nothing else the registry knows about it.
    assert!(message.contains(&artifact_id), "{message}");
    assert!(!message.contains("sci::communities"), "{message}");
}

/// `MEMBERS_PER_HIT` (12): a community's `contains` membership beyond
/// the cap is truncated, `members_truncated` says so rather than
/// silently dropping the tail — `community_hits` reads membership
/// straight off the artifact's own graph, so this needs no community
/// DETECTION run at all, just `contains` edges asserted directly.
#[test]
fn search_truncates_membership_past_members_per_hit_and_flags_it() {
    let server = Server::start("communities-members-cap");
    seed_two_cliques(&server, "sci");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 13},
        ],
    });
    create_artifact(&server, "sci");
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({"passages": {
            "community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。",
            "communities:manifest": manifest.to_string(),
        }})),
    );
    // 13 members, strongest first by weight — one past MEMBERS_PER_HIT.
    let members: Vec<Value> = (0..13)
        .map(|i| {
            json!({
                "subject": "community:L0-0", "label": "contains",
                "object": format!("m{i:02}"), "weight": (13 - i) as f64,
            })
        })
        .collect();
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sci::communities")),
        Some(Value::Array(members)),
    );

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    let hit = &page["hits"][0];
    assert_eq!(hit["members_truncated"], json!(true), "{page}");
    let served = hit["members"].as_array().unwrap();
    let names: Vec<&str> = served
        .iter()
        .map(|member| member["name"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = (0..12).map(|i| format!("m{i:02}")).collect();
    assert_eq!(
        names, expected,
        "strongest-first order, m12 excluded: {page}"
    );
}

/// A community summary is searchable (its passage and `contains`
/// membership exist in the artifact) but the manifest's `communities`
/// array does not list it — a torn artifact, one write behind the
/// other. `level`/`parent`/`concept_count` all come from the manifest
/// fact lookup (`facts.get(summary.id)`), so absence there must
/// degrade those three fields to null rather than panic or fabricate
/// zeros.
#[test]
fn search_omits_manifest_facts_for_a_community_the_manifest_does_not_list() {
    let server = Server::start("communities-manifest-torn");
    seed_two_cliques(&server, "sci");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    // The manifest's own `communities` array is empty — L0-0 is
    // searchable (passage + contains edges below) but unlisted.
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 1,
        "communities": [],
    });
    seed_manifest_artifact(&server, "sci::communities", &manifest);

    let page = server.ok(
        "POST",
        &format!("/contexts/{}/communities/search", server.cx("sci")),
        Some(json!({"query": "夏目漱石"})),
    );
    let hit = &page["hits"][0];
    assert_eq!(hit["community_id"], json!("L0-0"), "{page}");
    // Absent, not null: the contract omits a manifest fact it lacks.
    for field in ["level", "parent_id", "fingerprint", "concept_count"] {
        assert!(hit.get(field).is_none(), "{field} must be omitted: {page}");
    }
    // Membership itself is unaffected — it comes straight off the
    // graph, not the manifest.
    assert_eq!(hit["members"].as_array().unwrap().len(), 2, "{page}");
}

/// Mid-rewrite, a summary can already be the new run's while the
/// manifest (written last) is still the previous run's, under the same
/// positional id. The hit reports the summary's own fingerprint and
/// takes no manifest facts from an entry describing other content; a
/// summary from before summaries carried a fingerprint keeps the id-only
/// join and reports no fingerprint (ADR 0056).
#[test]
fn search_joins_manifest_facts_only_to_the_summary_they_describe() {
    let server = Server::start("communities-manifest-generation");
    seed_two_cliques(&server, "sci");
    let revision =
        server.ok("GET", &format!("/contexts/{}", server.cx("sci")), None)["revision"].clone();
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("sci"),
        "revision": revision,
        "levels": 2,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 4,
             "parent": "L1-0"},
        ],
    });
    seed_manifest_artifact(&server, "sci::communities", &manifest);
    let search = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/communities/search", server.cx("sci")),
            Some(json!({"query": "夏目漱石"})),
        )
    };

    // Untagged (an artifact from before this build): id-only join.
    let page = search();
    let hit = &page["hits"][0];
    assert!(hit.get("fingerprint").is_none(), "{page}");
    assert_eq!(hit["level"], 0, "{page}");
    assert_eq!(hit["parent_id"], "L1-0", "{page}");
    assert_eq!(hit["concept_count"], 4, "{page}");

    // The new run's summary landed under L0-0; the manifest has not.
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({
            "passages": {"community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。"},
            "tags": {"community:L0-0": ["community-fingerprint:ffff0000ffff0000"]},
        })),
    );
    let page = search();
    let hit = &page["hits"][0];
    assert_eq!(hit["community_id"], "L0-0", "{page}");
    assert_eq!(hit["fingerprint"], "ffff0000ffff0000", "{page}");
    for field in ["level", "parent_id", "concept_count"] {
        assert!(hit.get(field).is_none(), "{field} is the old run's: {page}");
    }

    // Once the summary and the manifest agree, the facts come back.
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sci::communities")),
        Some(json!({
            "passages": {"community:L0-0": "夏目漱石と明治の文学者たちの交流についての要約。"},
            "tags": {"community:L0-0": ["community-fingerprint:00aa00aa00aa00aa"]},
        })),
    );
    let page = search();
    let hit = &page["hits"][0];
    assert_eq!(hit["fingerprint"], "00aa00aa00aa00aa", "{page}");
    assert_eq!(hit["parent_id"], "L1-0", "{page}");
    assert_eq!(hit["concept_count"], 4, "{page}");
}

// --- #753: derive-flow branches the #551 sweep found untested -------------

/// Replaces the artifact's manifest passage wholesale through the same
/// retract-then-apply door everything else uses.
fn overwrite_manifest(server: &Server, derived: &str, manifest_text: &str) {
    let batch = format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": server.cx(derived), "id": "communities:manifest"}),
        json!({"passage": manifest_text}),
    );
    let (status, body) = server.call_raw(
        "POST",
        "/import",
        Some(&batch),
        Some("application/x-ndjson"),
    );
    assert_eq!(status, 200, "{body}");
}

/// A vanished community — present in the previous manifest, absent
/// from the new analysis — retracts its stored source; the survivor's
/// batch is rewritten in place and stays queryable. An unchanged
/// re-run afterwards needs no extract env at all.
#[test]
fn a_vanished_community_is_retracted_and_the_survivor_kept() {
    let server = Server::start("communities-vanish");
    server.ok("POST", "/contexts", Some(json!({"name": "corp"})));
    let mut ops = Vec::new();
    for (group, source) in [("a", "a.md"), ("b", "b.md")] {
        let members: Vec<String> = (1..=4).map(|index| format!("{group}{index}")).collect();
        for (index, subject) in members.iter().enumerate() {
            for object in &members[index + 1..] {
                ops.push(json!({
                    "subject": subject, "label": "近い", "object": object,
                    "weight": 2.0, "source_id": source,
                }));
            }
        }
    }
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("corp")),
        Some(Value::Array(ops)),
    );

    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("2 generated, 0 reused"), "{stdout}");
    assert!(
        !stdout.contains("vanished") && !stdout.contains("algorithm changed"),
        "a first run neither retracts nor rebuilds: {stdout}"
    );

    // An unchanged graph re-runs WITHOUT the extract env — the chat
    // client only comes up when something actually needs summarizing.
    let (code, stdout, stderr) =
        run_communities(&["--context", &server.cx("corp"), &server.base], &[]);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("0 generated, 2 reused"), "{stdout}");

    // Clique b's whole source retracts: the new analysis holds one
    // community, and the run must retract exactly the vanished one.
    server.ok(
        "POST",
        &format!("/contexts/{}/sources/retract", server.cx("corp")),
        Some(json!({"source_id": "b.md"})),
    );
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("1 vanished community retracted"),
        "{stdout}"
    );
    assert!(
        stdout.contains("0 generated, 1 reused"),
        "the survivor's fingerprint is unchanged — no re-summarizing: {stdout}"
    );
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "retraction costs zero LLM calls"
    );

    // The survivor's membership still answers; the vanished id's
    // source is gone from the artifact.
    let survivors = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("corp::communities")),
        Some(json!({"subject": "community:L0-0", "label": "contains"})),
    );
    assert_eq!(survivors["total"], 4, "{survivors}");
    let looked = server.ok(
        "POST",
        &format!(
            "/contexts/{}/sources/lookup",
            server.cx("corp::communities")
        ),
        Some(json!({"source_ids": ["community:L0-1"]})),
    );
    assert!(
        looked["passages"]["community:L0-1"].is_null(),
        "the vanished community's summary must be retracted: {looked}"
    );
}

/// A manifest whose algorithm differs marks every fingerprint
/// incomparable: the report says so and every summary regenerates. A
/// manifest that does not PARSE is a refusal that names the way out —
/// never a silent full rebuild.
#[test]
fn a_changed_algorithm_rebuilds_and_a_mangled_manifest_refuses() {
    let server = Server::start("communities-rebuild");
    seed_two_cliques(&server, "corp");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, _) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 2);

    // The REAL stored manifest with ONLY its algorithm changed — the
    // fingerprints inside would all match, so only the comparability
    // rule forces the rebuild.
    let stored = server.ok(
        "POST",
        &format!(
            "/contexts/{}/sources/lookup",
            server.cx("corp::communities")
        ),
        Some(json!({"source_ids": ["communities:manifest"]})),
    );
    let mut manifest: Value =
        serde_json::from_str(stored["passages"]["communities:manifest"].as_str().unwrap())
            .expect("the stored manifest parses");
    manifest["algorithm"] = json!("other/1");
    overwrite_manifest(&server, "corp::communities", &manifest.to_string());
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("algorithm changed: previous fingerprints incomparable"),
        "{stdout}"
    );
    assert!(stdout.contains("2 generated, 0 reused"), "{stdout}");
    assert_eq!(requests.lock().unwrap().len(), 4);

    // Mangled bytes where the manifest should be: a human's problem,
    // said out loud.
    overwrite_manifest(&server, "corp::communities", "not a manifest at all");
    let (code, _stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("does not parse"), "{stderr}");
    assert!(
        stderr.contains("delete the artifact context to rebuild"),
        "{stderr}"
    );

    // A manifest an earlier format revision wrote — the v0.9.7
    // release's untyped `taguru_communities` record, or a typed one
    // stamped with an earlier revision — is incomparable, not an error:
    // the run rebuilds and says why (SHOULD-FIX 3).
    let mut calls = 4;
    for manifest in [
        json!({
            "taguru_communities": 1, "algorithm": "louvain-cc/1", "source_context": "corp",
            "revision": {"graph": 1, "passages": 0, "config": 0}, "levels": 1, "communities": [],
        }),
        json!({
            "type": "communities_manifest", "version": "2026-10-01", "algorithm": "louvain-cc/1",
            "source_context_id": server.cx("corp"),
            "revision": {"graph": 1, "passages": 0, "config": 0}, "levels": 1, "communities": [],
        }),
    ] {
        overwrite_manifest(&server, "corp::communities", &manifest.to_string());
        let (code, stdout, stderr) = run_communities(
            &["--context", &server.cx("corp"), &server.base],
            &extract_env,
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stdout.contains("manifest from an earlier format revision"),
            "{stdout}"
        );
        assert!(stdout.contains("2 generated, 0 reused"), "{stdout}");
        calls += 2;
        assert_eq!(requests.lock().unwrap().len(), calls);
    }

    // A manifest of a NEWER revision is not this build's to judge.
    let mut newer: Value = manifest.clone();
    newer["version"] = json!("2099-01-01");
    overwrite_manifest(&server, "corp::communities", &newer.to_string());
    let (code, _stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("is not a manifest this build reads"),
        "{stderr}"
    );
    assert!(
        stderr.contains("delete the artifact context to rebuild"),
        "{stderr}"
    );
}

/// A graph Louvain aggregates twice — two super-clusters of three
/// 3-cliques each, ring-bridged inside — exercises the parent branch
/// end to end: parent prompts quote child summaries, `includes` edges
/// land in the artifact, and search serves parents alongside leaves.
#[test]
fn a_two_level_graph_summarizes_parents_from_their_children() {
    let server = Server::start("communities-levels");
    server.ok("POST", "/contexts", Some(json!({"name": "deep"})));
    let mut ops = Vec::new();
    let sides = [["a", "b", "c"], ["d", "e", "f"]];
    for cliques in &sides {
        for prefix in cliques {
            let members: Vec<String> = (1..=3).map(|index| format!("{prefix}{index}")).collect();
            for (index, subject) in members.iter().enumerate() {
                for object in &members[index + 1..] {
                    ops.push(json!({
                        "subject": subject, "label": "近い", "object": object, "weight": 1.0,
                    }));
                }
            }
        }
        for index in 0..cliques.len() {
            let (p, q) = (cliques[index], cliques[(index + 1) % cliques.len()]);
            ops.push(json!({
                "subject": format!("{p}1"), "label": "橋", "object": format!("{q}1"),
                "weight": 1.5,
            }));
        }
    }
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("deep")),
        Some(Value::Array(ops)),
    );

    // The graph really is two levels — the test's premise, pinned so a
    // future algorithm change fails HERE and not in a prompt assert.
    let (status, body) = get_ndjson(
        &server,
        &format!("/contexts/{}/communities", server.cx("deep")),
    );
    assert_eq!(status, 200, "{body}");
    let header: Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert_eq!(header["levels"], 2, "{header}");
    let parents = body
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|community| community["level"] == json!(1))
        .collect::<Vec<_>>();
    assert_eq!(parents.len(), 2, "{body}");
    let total = header["communities"].as_u64().unwrap() as usize;

    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("deep"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains(&format!("{total} generated, 0 reused")),
        "{stdout}"
    );

    // Parent prompts are built FROM the child summaries — the leaves
    // summarize first, and each parent prompt quotes their text.
    let prompts = requests.lock().unwrap().clone();
    assert_eq!(prompts.len(), total);
    let parent_prompts: Vec<&String> = prompts
        .iter()
        .filter(|prompt| prompt.contains("sub-communities"))
        .collect();
    assert_eq!(parent_prompts.len(), 2, "one prompt per parent");
    assert!(
        parent_prompts.iter().all(|prompt| prompt.contains("主題")),
        "a parent prompt quotes its children's summaries: {parent_prompts:?}"
    );

    // Hierarchy landed as queryable `includes` edges.
    let parent_id = parents[0]["id"].as_str().unwrap();
    let children = parents[0]["child_ids"].as_array().unwrap();
    let includes = server.ok(
        "POST",
        &format!("/contexts/{}/query", server.cx("deep::communities")),
        Some(json!({"subject": format!("community:{parent_id}"), "label": "includes"})),
    );
    assert_eq!(includes["total"], json!(children.len()), "{includes}");
    let mut edge_objects: Vec<String> = includes["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| edge["object"].as_str().unwrap().to_string())
        .collect();
    edge_objects.sort();
    let mut child_sources: Vec<String> = children
        .iter()
        .map(|child| format!("community:{}", child.as_str().unwrap()))
        .collect();
    child_sources.sort();
    assert_eq!(
        edge_objects, child_sources,
        "every child id has exactly its own includes edge"
    );
}

/// `--group` derives one artifact per member context, child groups
/// included transitively; a group reaching no contexts refuses by
/// name; `--into` aims a single-context artifact at a chosen id.
#[test]
fn group_traversal_derives_each_member_and_into_renames() {
    let server = Server::start("communities-group");
    seed_two_cliques(&server, "m1");
    seed_two_cliques(&server, "m2");
    server.ok(
        "POST",
        "/groups",
        group_body("child", Some(json!({"context_ids": [server.cx("m2")]}))),
    );
    server.ok(
        "POST",
        "/groups",
        group_body(
            "kura",
            Some(json!({"context_ids": [server.cx("m1")], "group_ids": [server.gx("child")]})),
        ),
    );
    server.ok(
        "POST",
        "/groups",
        group_body("hollow", Some(json!({"context_ids": []}))),
    );

    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];

    // `--group` takes the id (#995), and the row's children are ids
    // too (#996).
    let hollow = server.gx("hollow");
    let (code, _stdout, stderr) =
        run_communities(&["--group", &hollow, &server.base], &extract_env);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains(&format!("group '{hollow}' reaches no contexts")),
        "{stderr}"
    );
    let (code, _stdout, stderr) = run_communities(&["--group", "kura", &server.base], &extract_env);
    assert_eq!(code, 1, "a name is not an id: {stderr}");
    assert!(stderr.contains("is not a group id"), "{stderr}");

    let kura = server.gx("kura");
    let (code, stdout, stderr) = run_communities(&["--group", &kura, &server.base], &extract_env);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("context 'm1'"), "{stdout}");
    assert!(stdout.contains("context 'm2'"), "{stdout}");
    for derived in ["m1::communities", "m2::communities"] {
        let (status, _) = server.call("GET", &format!("/contexts/{}", server.cx(derived)), None);
        assert_eq!(status, 200, "the member artifact '{derived}' must exist");
    }

    // --into aims one context's artifact at a chosen id (a name is a
    // usage error: it would match no context).
    let into = "7a3c9e10-5b2d-4f68-9c41-0d8e2b6a1f35";
    let (code, _stdout, stderr) = run_communities(
        &[
            "--context",
            &server.cx("m1"),
            "--into",
            "renamed",
            &server.base,
        ],
        &extract_env,
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("'renamed' is not a context id"), "{stderr}");
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("m1"), "--into", into, &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains(into), "{stdout}");
    let row = server.ok("GET", &format!("/contexts/{into}"), None);
    assert_eq!(
        row["name"],
        json!("m1::communities"),
        "the create block names it by default: {row}"
    );

    // A second `group` named "child" changes nothing: kura's row names
    // its child by id (#996), so the walk reaches exactly the one it
    // bundles.
    server.ok("POST", "/groups", group_body("child", None));
    let (code, stdout, stderr) = run_communities(&["--group", &kura, &server.base], &extract_env);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("context 'm2'"), "{stdout}");
}

/// `--json` serializes the reports themselves — one object per
/// context, machine-readable counts, nothing human-formatted on
/// stdout.
#[test]
fn json_mode_emits_the_report_structs() {
    let server = Server::start("communities-json");
    seed_two_cliques(&server, "corp");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chat_url = stub_chat(Arc::clone(&requests));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_communities(
        &["--context", &server.cx("corp"), "--json", &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let reports: Value = serde_json::from_str(&stdout).expect("stdout must be the JSON reports");
    let report = &reports[0];
    assert_eq!(report["context"], json!("corp"), "{report}");
    assert_eq!(
        report["derived_id"],
        json!(communities_artifact_id(&server.cx("corp"))),
        "{report}"
    );
    assert_eq!(
        report["derived_name"],
        json!("corp::communities"),
        "{report}"
    );
    assert_eq!(report["summaries_generated"], json!(2), "{report}");
    assert_eq!(report["summaries_reused"], json!(0), "{report}");
    assert_eq!(report["dry_run"], json!(false), "{report}");
}

/// `search_communities` ranks with ONE extra slot beyond the caller's
/// limit, so the manifest passage (always a candidate — its JSON text
/// shares terms with any query about the corpus' own vocabulary) can
/// be filtered out below without costing a community hit. The source
/// context's name rides inside the manifest JSON, making a query for
/// it the worst case: the manifest ranks, and without the extra slot
/// one real community would be crowded off a full page.
#[test]
fn the_manifest_slot_never_crowds_a_community_off_a_full_page() {
    let server = Server::start("communities-manifest-slot");
    // The source context's NAME carries the query term, so the
    // manifest (which embeds `source_context`) matches the query.
    server.ok("POST", "/contexts", Some(json!({"name": "酒造りの記録"})));
    let source_id = server.cx("酒造りの記録");
    server.ok(
        "POST",
        &format!("/contexts/{source_id}/associations"),
        Some(json!([{"subject": "a1", "label": "l", "object": "a2", "weight": 1.0}])),
    );
    let revision = server.ok("GET", &format!("/contexts/{source_id}"), None)["revision"].clone();

    create_artifact(&server, "酒造りの記録");
    let derived_id = server.cx("酒造りの記録::communities");
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": server.cx("酒造りの記録"),
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 2},
        ],
    });
    // The manifest text carries the query's full bigram run (inside
    // `source_context`); the community summary shares only its first
    // two bigrams and dilutes them in filler — so for this query the
    // manifest OUTRANKS the community, and only the extra slot keeps
    // the community reachable at all.
    server.ok(
        "POST",
        &format!("/contexts/{derived_id}/sources"),
        Some(json!({"passages": {
            "community:L0-0": "酒造りについて。蔵人は冬の朝に井戸の水を汲み、\
                               米を蒸し、麹室で麹を育て、槽で搾るまでの永い\
                               仕事を淡々と続けた。",
            "communities:manifest": manifest.to_string(),
        }})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{derived_id}/associations"),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 2.0},
        ])),
    );

    let page = server.ok(
        "POST",
        &format!("/contexts/{source_id}/communities/search"),
        Some(json!({"query": "酒造りの記録", "limit": 1})),
    );
    let communities: Vec<&str> = page["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["community_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        communities,
        vec!["L0-0"],
        "the community must fill the page — the manifest's higher rank is \
         absorbed by the extra slot, never at the community's expense: {page}"
    );
}

/// Builds a one-community artifact for the source context `source_id`
/// by hand, under the default artifact id the server derives from it
/// (#966), and returns that id.
fn seed_artifact_by_id(server: &Server, source_id: &str, summary: &str) -> String {
    let revision = server.ok("GET", &format!("/contexts/{source_id}"), None)["revision"].clone();
    let artifact_id = communities_artifact_id(source_id);
    server.create_with_id(&artifact_id, json!({"name": "twin::communities"}));
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": source_id,
        "revision": revision,
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 2},
        ],
    });
    server.ok(
        "POST",
        &format!("/contexts/{artifact_id}/sources"),
        Some(json!({"passages": {
            "community:L0-0": summary,
            "communities:manifest": manifest.to_string(),
        }})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{artifact_id}/associations"),
        Some(json!([
            {"subject": "community:L0-0", "label": "contains", "object": "a1", "weight": 6.0},
        ])),
    );
    artifact_id
}

/// The derived artifact is tied to its source by ID (#966): two
/// contexts sharing a display name each find their own artifact, a
/// rename of the source detaches nothing, an artifact whose manifest
/// names a different source is refused, and a `derived_id` that is not
/// an id is a 400 rather than a lookup by name.
#[test]
fn a_rename_or_a_twin_name_never_detaches_the_artifact_from_its_source() {
    let server = Server::start("communities-by-id");
    let a = server.create_context("twin");
    let b = server.create_context("twin");
    for id in [&a, &b] {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!([{"subject": "a1", "label": "近い", "object": "a2", "weight": 2.0}])),
        );
    }
    let art_a = seed_artifact_by_id(&server, &a, "甲の共同体: 夏目漱石の交流。");
    let art_b = seed_artifact_by_id(&server, &b, "乙の共同体: 夏目漱石の交流。");
    assert_ne!(art_a, art_b, "two sources, two artifacts");

    let search = |source: &str, body: Value| {
        server.call(
            "POST",
            &format!("/contexts/{source}/communities/search"),
            Some(body),
        )
    };
    for (source, artifact, marker) in [(&a, &art_a, "甲"), (&b, &art_b, "乙")] {
        let (status, page) = search(source, json!({"query": "夏目漱石"}));
        assert_eq!(status, 200, "{page}");
        assert_eq!(page["result"]["derived_id"], json!(artifact), "{page}");
        assert!(
            page["result"]["hits"][0]["text"]
                .as_str()
                .unwrap()
                .contains(marker),
            "each source reads ITS artifact: {page}"
        );
    }

    // Renaming the source moves no id, so the artifact still answers.
    server.ok(
        "POST",
        &format!("/contexts/{a}/rename"),
        Some(json!({"to": "renamed"})),
    );
    let (status, page) = search(&a, json!({"query": "夏目漱石"}));
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["result"]["derived_id"], json!(art_a), "{page}");
    assert_eq!(
        page["result"]["plan"]["contexts"][0]["context_name"],
        "renamed"
    );

    // An override aimed at the OTHER source's artifact: its manifest
    // names that source's id, so it is refused, not served.
    let (status, refused) = search(&a, json!({"query": "夏目漱石", "derived_id": art_b}));
    assert_eq!(status, 409, "{refused}");
    assert!(
        refused["error"].as_str().unwrap().contains(&b),
        "the refusal names the id the manifest recorded: {refused}"
    );

    // A name where an id belongs is a 400, never a lookup by name.
    let (status, refused) = search(
        &a,
        json!({"query": "夏目漱石", "derived_id": "twin::communities"}),
    );
    assert_eq!(status, 400, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("'twin::communities' is not a context id"),
        "{refused}"
    );
}

/// `communities/search`'s pre-0.10.0 `derived` key is refused by name,
/// naming `derived_id` — dropped, it silently searched the DEFAULT
/// artifact instead of the one the caller named. The MCP tool forwards
/// it so the refusal reaches tool callers too.
#[test]
fn the_pre_rename_derived_key_is_refused_by_name() {
    let server = Server::start("communities-renamed-derived");
    let sake = server.create_context("sake");
    let (status, refused) = server.call(
        "POST",
        &format!("/contexts/{sake}/communities/search"),
        Some(json!({"query": "蔵", "derived": "sake::communities"})),
    );
    assert_eq!(status, 400, "{refused}");
    assert_eq!(refused["code"], json!("invalid_argument"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(message.contains("'derived'"), "{refused}");
    assert!(message.contains("'derived_id'"), "{refused}");

    let answer = server.call_tool(
        1,
        "search_communities",
        json!({"context_id": sake, "query": "蔵", "derived": "sake::communities"}),
    );
    assert_eq!(answer["isError"], json!(true), "{answer}");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("'derived_id'"), "{text}");
}
