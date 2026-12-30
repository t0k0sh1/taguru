//! The consolidation audit (ADR 0012), end to end: caller-selected
//! sections, merge candidates corroborated structurally with types
//! attached, contradiction groups joined with assertion times and
//! ranked by measured functional tendency, contested edges with both
//! sides named, staleness gaps with an honest undatable count — and
//! fingerprints that hold still until the evidence moves.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::support::*;

/// One corpus exercising every section: spelling twins sharing
/// structure, a dated supersession under a functional-tendency label,
/// a sign-contested edge, and an undatable associations-only source.
fn seed(server: &Server) {
    server.create_with_id(
        "cef2e28b-43f0-4b6c-8201-abab0785399f",
        json!({"name": "sake", "description": "整理"}),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            // The twins: two spellings of one brewery, two shared facts,
            // one distinct fact each.
            {"subject": "青嶺酒造", "label": "銘柄", "object": "青嶺", "weight": 1.0, "source_id": "doc-a"},
            {"subject": "青嶺酒蔵", "label": "銘柄", "object": "青嶺", "weight": 1.0, "source_id": "doc-b"},
            {"subject": "青嶺酒造", "label": "所在地", "object": "霧沢町", "weight": 1.0, "source_id": "doc-a"},
            {"subject": "青嶺酒蔵", "label": "所在地", "object": "霧沢町", "weight": 1.0, "source_id": "doc-b"},
            {"subject": "青嶺酒造", "label": "創業", "object": "1907", "weight": 1.0, "source_id": "doc-a"},
            {"subject": "青嶺酒蔵", "label": "杜氏", "object": "高瀬", "weight": 1.0, "source_id": "doc-b"},
            // The supersession: 杜氏 is one-object for two subjects,
            // two-object for this one — old fact dated 1000, new 2000.
            {"subject": "蔵A", "label": "杜氏", "object": "高瀬", "weight": 1.0, "source_id": "doc-2019"},
            {"subject": "蔵A", "label": "杜氏", "object": "青山", "weight": 1.0, "source_id": "doc-2024"},
            {"subject": "蔵B", "label": "杜氏", "object": "田中", "weight": 1.0, "source_id": "doc-2019"},
            // The dispute: one edge, two sources, opposite signs.
            {"subject": "蔵A", "label": "行う", "object": "大量生産", "weight": 1.0, "source_id": "宣伝"},
            {"subject": "蔵A", "label": "行う", "object": "大量生産", "weight": -2.0, "source_id": "doc-2024"},
            // Staleness: 蔵A's 銘柄 fact is only attested at 1000 while
            // its neighborhood reaches 2000; this one is undatable.
            {"subject": "蔵A", "label": "銘柄", "object": "初霜", "weight": 1.0, "source_id": "doc-2019"},
            {"subject": "蔵C", "label": "銘柄", "object": "幻", "weight": 1.0, "source_id": "doc-undated"},
        ])),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("sake")),
        Some(json!({
            "passages": {
                "doc-2019": "旧情報。", "doc-2024": "新情報。", "宣伝": "宣伝文。",
                "doc-a": "表記Aの資料。", "doc-b": "表記Bの資料。"
            },
            "dates": {"doc-2019": 1000, "doc-2024": 2000, "宣伝": 1500}
        })),
    );
}

fn audit(server: &Server, body: Value) -> Value {
    server.ok(
        "POST",
        &format!("/contexts/{}/consolidation/audit", server.cx("sake")),
        Some(body),
    )
}

#[test]
fn sections_detect_join_and_fingerprint_their_candidates() {
    let server = Server::start("consolidation-audit");
    seed(&server);

    let report = audit(
        &server,
        json!({"checks": ["merge", "contradiction", "staleness"]}),
    );
    assert_eq!(report["detector"], json!("consolidation/1"));

    // Merge: the spelling twins surface with their shared structure.
    let merge = &report["merge"];
    assert_eq!(merge["total"], json!(1), "{merge}");
    let pair = &merge["candidates"][0];
    assert_eq!(pair["tier"], json!("lexical"));
    assert_eq!(pair["shared_total"], json!(2), "銘柄 and 所在地");
    assert_eq!(pair["only_a_total"], json!(1));
    assert_eq!(pair["only_b_total"], json!(1));
    assert_eq!(pair["overlap"], json!(0.5));

    // Contradiction: the grouped kind leads (ranked by measured
    // functional tendency), rows dated; the contested edge follows
    // with both sides named.
    let contradiction = &report["contradiction"];
    assert_eq!(contradiction["total"], json!(2), "{contradiction}");
    let grouped = &contradiction["candidates"][0];
    assert_eq!(grouped["kind"], json!("objects"));
    assert_eq!(grouped["subject"], json!("蔵A"));
    assert_eq!(grouped["label"], json!("杜氏"));
    // Three 杜氏 subjects (蔵A with two objects, 蔵B and 青嶺酒蔵 with
    // one each): tendency 2/3.
    assert_eq!(grouped["functional_tendency"], json!(2.0 / 3.0));
    let objects = grouped["objects"].as_array().unwrap();
    assert_eq!(objects[0]["object"], json!("高瀬"));
    assert_eq!(objects[0]["latest"], json!(1000));
    assert_eq!(objects[1]["object"], json!("青山"));
    assert_eq!(objects[1]["latest"], json!(2000));
    let contested = &contradiction["candidates"][1];
    assert_eq!(contested["kind"], json!("contested"));
    assert_eq!(contested["supporting_source_ids"], json!(["宣伝"]));
    assert_eq!(contested["disputing_source_ids"], json!(["doc-2024"]));

    // Staleness: 蔵A's 銘柄 fact (latest 1000) trails its own
    // neighborhood (2000); the undatable edge is counted, not guessed.
    let staleness = &report["staleness"];
    assert_eq!(staleness["undatable"], json!(1), "{staleness}");
    let stale = staleness["candidates"].as_array().unwrap();
    assert!(
        stale
            .iter()
            .any(|candidate| candidate["label"] == json!("銘柄")
                && candidate["gap"] == json!(1000)),
        "{staleness}"
    );

    // Fingerprints hold still across identical audits…
    let again = audit(&server, json!({"checks": ["contradiction"]}));
    assert_eq!(
        again["contradiction"]["candidates"][0]["fingerprint"],
        grouped["fingerprint"]
    );
    // …and move when the evidence moves.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "蔵A", "label": "杜氏", "object": "青山", "weight": 1.0, "source_id": "doc-2025"}
        ])),
    );
    let moved = audit(&server, json!({"checks": ["contradiction"]}));
    assert_ne!(
        moved["contradiction"]["candidates"][0]["fingerprint"],
        grouped["fingerprint"]
    );

    // Truncation is honest: limit cuts the page, never the total.
    let cut = audit(&server, json!({"checks": ["contradiction"], "limit": 1}));
    assert_eq!(cut["contradiction"]["total"], json!(2), "{cut}");
    assert_eq!(
        cut["contradiction"]["candidates"].as_array().unwrap().len(),
        1
    );

    // The selector is honest: unrequested sections are absent, an
    // empty or unknown selector refuses.
    let only_merge = audit(&server, json!({"checks": ["merge"]}));
    assert!(only_merge.get("contradiction").is_none());
    assert!(only_merge.get("staleness").is_none());
    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/consolidation/audit", server.cx("sake")),
        Some(json!({"checks": []})),
    );
    assert_eq!(status, 400, "{body}");
    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/consolidation/audit", server.cx("sake")),
        Some(json!({"checks": ["typo"]})),
    );
    assert_eq!(status, 400, "{body}");
    // Past the shared list ceiling: `dedup` folds only consecutive
    // repeats, so an alternating list this long would otherwise pass
    // both selector guards.
    let alternating: Vec<&str> = ["merge", "contradiction"]
        .into_iter()
        .cycle()
        .take(1001)
        .collect();
    let (status, body) = server.call(
        "POST",
        &format!("/contexts/{}/consolidation/audit", server.cx("sake")),
        Some(json!({"checks": alternating})),
    );
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], json!("over_limit"), "{body}");
    let (status, _) = server.call(
        "POST",
        &format!(
            "/contexts/{}/consolidation/audit",
            "00000000-0000-4000-8000-00000000dead"
        ),
        Some(json!({"checks": ["staleness"]})),
    );
    assert_eq!(status, 404);
}

/// `floor_secs` is inclusive (issue #620): 蔵A's 銘柄 fact gaps its
/// neighborhood by exactly 1000 (latest 1000 vs. neighborhood 2000,
/// per the seed comment above), so a floor of exactly 1000 must still
/// surface it — only a floor PAST the gap excludes it. Pins the `<`
/// boundary `staleness_section`'s gap filter runs on.
#[test]
fn floor_secs_is_inclusive_of_a_gap_exactly_at_the_floor() {
    let server = Server::start("consolidation-audit-floor-secs");
    seed(&server);

    let at_floor = audit(
        &server,
        json!({"checks": ["staleness"], "floor_secs": 1000}),
    );
    let stale = at_floor["staleness"]["candidates"].as_array().unwrap();
    assert!(
        stale
            .iter()
            .any(|candidate| candidate["label"] == json!("銘柄") && candidate["gap"] == json!(1000)),
        "a gap exactly at floor_secs must still be a candidate — {at_floor}"
    );

    let past_floor = audit(
        &server,
        json!({"checks": ["staleness"], "floor_secs": 1001}),
    );
    let stale = past_floor["staleness"]["candidates"].as_array().unwrap();
    assert!(
        !stale
            .iter()
            .any(|candidate| candidate["label"] == json!("銘柄") && candidate["gap"] == json!(1000)),
        "a gap one below floor_secs must be excluded — {past_floor}"
    );
}

/// A chat stub answering every completion with a valid judgment —
/// fenced, because real models decorate — and counting the calls.
fn stub_judge(calls: Arc<Mutex<usize>>) -> String {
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
            *calls.lock().unwrap() += 1;
            let content = "```json\n{\"verdict\": \"apply\", \"action\": \"alias\", \
                           \"rationale\": \"同一の蔵\"}\n```";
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

fn run_consolidation(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    common::scrub_taguru_env(&mut command)
        .arg("consolidation")
        .args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("consolidation must run");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The judge verb end to end (ADR 0012 §5): judgments are keyed by
/// fingerprint, dismissals and re-runs reuse them with zero LLM
/// calls, and only moved evidence re-judges.
#[test]
fn the_cli_judges_incrementally_by_fingerprint() {
    let server = Server::start("consolidation-cli");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];

    // Dry-run first: names the work, calls nothing, writes nothing.
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), "--dry-run", &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("5 to judge, 0 reused"), "{stdout}");
    assert_eq!(*calls.lock().unwrap(), 0);

    // First real run: every candidate judged once, artifact written.
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("judged 5 (5 apply, 0 dismiss), 0 reused"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5);
    let stored = server.ok(
        "POST",
        &format!(
            "/contexts/{}/sources/lookup",
            server.cx("sake::consolidation")
        ),
        Some(json!({"source_ids": ["consolidation:manifest"]})),
    );
    let manifest: Value = serde_json::from_str(
        stored["passages"]["consolidation:manifest"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["type"], json!("consolidation_manifest"));
    assert_eq!(manifest["version"], json!("2026-11-13"));
    assert_eq!(manifest["detector"], json!("consolidation/1"));
    // The manifest names the source by id, and the artifact lives under
    // the id derived from the source's (#966) — no name is a key.
    assert_eq!(manifest["context_id"], json!(server.cx("sake")));
    assert_eq!(
        server.cx("sake::consolidation"),
        fixed_id(&format!("{}::consolidation", server.cx("sake")))
    );

    // Second run over the unchanged graph: zero LLM calls.
    let (code, stdout, _) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0);
    assert!(
        stdout.contains("judgments up to date (5 reused, no LLM calls)"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5);

    // Moved evidence re-judges exactly the moved candidate.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([
            {"subject": "蔵A", "label": "杜氏", "object": "青山", "weight": 1.0, "source_id": "doc-2024b"}
        ])),
    );
    let (code, stdout, _) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 4 reused"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 6);
}

/// A rename of the source detaches nothing (#966): the artifact is
/// addressed by the id derived from the source's, so the next run finds
/// the stored judgments and reuses every one — zero LLM calls — and
/// `--into` takes an id (a name is a usage error).
#[test]
fn a_source_rename_keeps_its_judgments_and_into_takes_an_id() {
    let server = Server::start("consolidation-rename");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let sake = server.cx("sake");
    let (code, stdout, stderr) =
        run_consolidation(&["--context", &sake, &server.base], &extract_env);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(*calls.lock().unwrap(), 5);

    server.ok(
        "POST",
        &format!("/contexts/{sake}/rename"),
        Some(json!({"to": "kura"})),
    );
    let (code, stdout, stderr) =
        run_consolidation(&["--context", &sake, &server.base], &extract_env);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("judgments up to date (5 reused, no LLM calls)"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5, "no judgment was redone");

    let (code, _stdout, stderr) = run_consolidation(
        &["--context", &sake, "--into", "elsewhere", &server.base],
        &extract_env,
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("'elsewhere' is not a context id"),
        "{stderr}"
    );
}

/// A chat stub that never answers the required JSON shape.
fn stub_junk() -> String {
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
            let payload = json!({"choices": [{"message": {"role": "assistant",
                "content": "判定できませんでした。"}}]})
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

/// A model that never answers the JSON shape fails the run loudly —
/// exit 1, every candidate asked once and counted as failed, no
/// artifact written — instead of storing junk judgments.
#[test]
fn a_shapeless_judgment_fails_the_run_and_writes_nothing() {
    let server = Server::start("consolidation-cli-junk");
    seed(&server);
    let chat_url = stub_junk();
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &[
            ("TAGURU_EXTRACT_URL", chat_url.as_str()),
            ("TAGURU_EXTRACT_MODEL", "stub-model"),
        ],
    );
    assert_eq!(code, 1, "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.contains("not the required JSON shape"), "{stderr}");
    assert_eq!(stderr.matches(" was not judged: ").count(), 5, "{stderr}");
    assert!(
        stderr.contains("taguru: consolidation: 5 candidate(s) could not be judged"),
        "{stderr}"
    );
    assert!(
        stdout.contains("judged 0 (0 apply, 0 dismiss), 0 reused, 5 failed → "),
        "{stdout}"
    );
    assert!(!stdout.contains("up to date"), "{stdout}");
    assert!(
        server.try_cx("sake::consolidation").is_none(),
        "a failed run must not have created the artifact"
    );
}

/// Issue #751: a base URL no request could leave on — unparseable, or
/// a scheme ureq does not speak — is a usage error (exit 2), caught
/// before drive() prints its "consolidation → URL" target line, the
/// same upfront refusal every other client verb gives it.
#[test]
fn a_malformed_url_is_a_usage_error_caught_before_the_target_line() {
    let (code, _stdout, stderr) =
        run_consolidation(&["--context", "sake", "--url", "not a url at all"], &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("is not a usable base URL"), "{stderr}");
    assert!(
        !stderr.contains("consolidation →"),
        "the refusal must land before the target line: {stderr}"
    );

    let (code, _stdout, stderr) =
        run_consolidation(&["--context", "sake", "--url", "ftp://127.0.0.1:9"], &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("--url only supports http/https"),
        "{stderr}"
    );
}

// --- #753: judge-flow branches the #551 sweep found untested ---------------

/// A chat stub that dismisses everything — the counter twin of
/// `stub_judge`'s all-apply answers.
fn stub_dismiss(calls: Arc<Mutex<usize>>) -> String {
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
            *calls.lock().unwrap() += 1;
            let content = "{\"verdict\": \"dismiss\", \"action\": \"benign twins\", \
                           \"rationale\": \"別の蔵\"}";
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

/// Replaces the judgment artifact's manifest passage wholesale — the
/// same retract-then-apply door the CLI itself writes through.
fn overwrite_manifest(server: &Server, manifest_text: &str) {
    let batch = format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": server.cx("sake::consolidation"),
               "id": "consolidation:manifest"}),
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

/// A dismissal is a first-class judgment: counted as one in the
/// report and reused without an LLM call exactly like an apply.
#[test]
fn a_dismissal_is_counted_and_reused_like_any_judgment() {
    let server = Server::start("consolidation-dismiss");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_dismiss(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("judged 5 (0 apply, 5 dismiss), 0 reused"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5);

    let (code, stdout, _) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("judgments up to date (5 reused, no LLM calls)"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5);
}

/// A server whose audit answers a different detector is refused
/// before anything is judged or written — fingerprints from another
/// detector would be incomparable.
#[test]
fn a_foreign_server_detector_is_refused_outright() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        let responses = [
            // GET /health for the skew preflight, the id's directory
            // row (the default artifact name comes from it, #964),
            // then the audit.
            json!({"status": "ok"}).to_string(),
            json!({"result": {"id": "sake-id", "name": "sake"}}).to_string(),
            json!({"result": {"detector": "consolidation/999"}}).to_string(),
        ];
        for body in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // One `read` may return part of the request line; keep
            // reading until the headers end so the recorded line is whole.
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let request = String::from_utf8_lossy(&request);
            seen.lock()
                .unwrap()
                .push(request.lines().next().unwrap_or("").to_string());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let (code, _stdout, stderr) = run_consolidation(
        &["--context", "sake-id", "--url", &format!("http://{addr}")],
        &[],
    );
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("is not this build's (consolidation/1)"),
        "{stderr}"
    );
    // The refusal is side-effect free: the health preflight and the
    // audit itself are the ONLY requests — nothing was written.
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(requests[0].starts_with("GET /health"), "{requests:?}");
    assert!(
        requests[1].starts_with("GET /contexts/sake-id"),
        "{requests:?}"
    );
    assert!(
        requests[2].starts_with("POST /contexts/sake-id/consolidation/audit"),
        "{requests:?}"
    );
}

/// A stored manifest naming another detector re-judges everything,
/// loudly; a wrong or missing format stamp refuses outright — a
/// mangled artifact must never be silently diffed against.
#[test]
fn a_changed_stored_detector_rejudges_and_a_bad_stamp_refuses() {
    let server = Server::start("consolidation-restamp");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, _) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(*calls.lock().unwrap(), 5);

    // Same format, different detector: every judgment re-costs, and
    // stderr says why.
    overwrite_manifest(
        &server,
        &json!({"type": "consolidation_manifest", "detector": "consolidation/0", "context": "sake"})
            .to_string(),
    );
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stderr.contains("detector changed (consolidation/0 → consolidation/1)"),
        "{stderr}"
    );
    assert!(
        stdout.contains("judged 5 (5 apply, 0 dismiss), 0 reused"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 10);

    // The re-judge wrote a CURRENT manifest back — a third run reuses
    // everything instead of re-costing five judgments per run.
    let stored = server.ok(
        "POST",
        &format!(
            "/contexts/{}/sources/lookup",
            server.cx("sake::consolidation")
        ),
        Some(json!({"source_ids": ["consolidation:manifest"]})),
    );
    let manifest: Value = serde_json::from_str(
        stored["passages"]["consolidation:manifest"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["detector"], json!("consolidation/1"), "{manifest}");
    let (code, stdout, _) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("judgments up to date (5 reused, no LLM calls)"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 10);

    // A manifest that is not one this build reads is refused, and the
    // refusal judges nothing and rewrites nothing (ADR 0042): another
    // format revision that is not an earlier one, another kind of
    // record, a null version, and an untyped record that is not the
    // v0.9.7 release's `taguru_consolidation` one.
    for (stored_manifest, expected) in [
        (
            json!({"type": "consolidation_manifest", "version": "2008-10-17",
                   "detector": "consolidation/1", "context": "sake"}),
            "version '2008-10-17' is not a format",
        ),
        (
            json!({"type": "communities_manifest", "detector": "consolidation/1", "context": "sake"}),
            "type 'communities_manifest' is not 'consolidation_manifest'",
        ),
        (
            json!({"type": "consolidation_manifest", "version": null,
                   "detector": "consolidation/1", "context": "sake"}),
            "version null is not a string",
        ),
        (
            json!({"consolidation": 1, "detector": "consolidation/1", "context": "sake"}),
            "no `type` column",
        ),
    ] {
        let text = stored_manifest.to_string();
        overwrite_manifest(&server, &text);
        let (code, _stdout, stderr) = run_consolidation(
            &["--context", &server.cx("sake"), &server.base],
            &extract_env,
        );
        assert_eq!(code, 1, "{text}: {stderr}");
        assert!(
            stderr.contains("the stored manifest is not one this build reads")
                && stderr.contains(expected),
            "{text}: {stderr}"
        );
        assert_eq!(*calls.lock().unwrap(), 10, "a refusal judges nothing");
        let stored = server.ok(
            "POST",
            &format!(
                "/contexts/{}/sources/lookup",
                server.cx("sake::consolidation")
            ),
            Some(json!({"source_ids": ["consolidation:manifest"]})),
        );
        assert_eq!(
            stored["passages"]["consolidation:manifest"]
                .as_str()
                .unwrap(),
            text,
            "a refusal must not rewrite the manifest it refused"
        );
    }

    // A manifest an earlier format revision wrote — the v0.9.7
    // release's untyped `taguru_consolidation` record, or a typed one
    // stamped with an earlier revision — is incomparable, not refused:
    // every candidate re-judges, and the manifest is rewritten as this
    // build's (SHOULD-FIX 3).
    let mut expected_calls = 10;
    for stored_manifest in [
        json!({"taguru_consolidation": 1, "detector": "consolidation/1", "context": "sake"}),
        json!({"type": "consolidation_manifest", "version": "2026-10-01",
               "detector": "consolidation/1", "context_id": server.cx("sake")}),
    ] {
        overwrite_manifest(&server, &stored_manifest.to_string());
        let (code, stdout, stderr) = run_consolidation(
            &["--context", &server.cx("sake"), &server.base],
            &extract_env,
        );
        assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
        assert!(
            stderr.contains("the stored manifest is from an earlier format revision"),
            "{stderr}"
        );
        expected_calls += 5;
        assert_eq!(
            *calls.lock().unwrap(),
            expected_calls,
            "every candidate re-judges"
        );
    }

    // The version column is optional on read: a manifest that names its
    // type and no version is this build's own, and everything is reused.
    overwrite_manifest(
        &server,
        &json!({"type": "consolidation_manifest", "detector": "consolidation/1", "context": "sake"})
            .to_string(),
    );
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("judgments up to date (5 reused, no LLM calls)"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), expected_calls);
}

/// A subset run (`--checks merge`) over a manifest from an earlier
/// format revision re-judges its own checks and withdraws the other
/// checks' judgments, which that manifest made incomparable — so the
/// next full run re-judges them instead of reusing them under the
/// current manifest the subset run wrote.
#[test]
fn a_subset_run_over_an_earlier_manifest_leaves_no_stale_judgment_behind() {
    let server = Server::start("consolidation-subset-earlier");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let full = ["--context", &server.cx("sake"), &server.base];
    let (code, stdout, _) = run_consolidation(&full, &extract_env);
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(*calls.lock().unwrap(), 5);

    overwrite_manifest(
        &server,
        &json!({"type": "consolidation_manifest", "version": "2026-10-01",
                "detector": "consolidation/1", "context": "sake"})
        .to_string(),
    );
    let subset = [
        "--context",
        &server.cx("sake"),
        "--checks",
        "merge",
        &server.base,
    ];
    let (code, stdout, stderr) = run_consolidation(&subset, &extract_env);
    assert_eq!(code, 0, "stdout: {stdout}\nstderr: {stderr}");
    let merges = *calls.lock().unwrap() - 5;
    assert!(
        (1..5).contains(&merges),
        "the fixture must split across checks: {merges} merge judgment(s)"
    );
    assert!(
        stdout.contains(&format!("withdrew {} incomparable judgment(s)", 5 - merges)),
        "{stdout}"
    );

    // The full run re-judges exactly what the subset run withdrew.
    let (code, stdout, _) = run_consolidation(&full, &extract_env);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains(&format!("judged {} ", 5 - merges))
            && stdout.contains(&format!("{merges} reused")),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 10);
}

fn seed_stale(server: &Server, name: &str, count: usize) -> String {
    let id = server.create_context(name);
    let mut edges: Vec<Value> = (0..count)
        .map(|n| {
            json!({"subject": "蔵", "label": format!("銘柄{n:05}"), "object": "酒",
                   "weight": 1.0, "source_id": "old"})
        })
        .collect();
    edges.push(json!({"subject": "蔵", "label": "杜氏", "object": "高瀬",
                      "weight": 1.0, "source_id": "new"}));
    for chunk in edges.chunks(1000) {
        server.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!(chunk)),
        );
    }
    server.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({
            "passages": {"old": "旧情報。", "new": "新情報。"},
            "dates": {"old": 1000, "new": 2000}
        })),
    );
    id
}

#[test]
fn every_candidate_of_a_section_is_judged_up_to_and_just_past_the_default_page() {
    judges_every_candidate("consolidation-counts", &[0, 1, 100, 101]);
}

#[test]
fn every_candidate_of_a_section_is_judged_over_several_default_pages() {
    judges_every_candidate("consolidation-counts-250", &[250]);
}

fn judges_every_candidate(tag: &str, counts: &[usize]) {
    let server = Server::start_with_env(tag, &[("TAGURU_WAL", "0")]);
    for &count in counts {
        let id = seed_stale(&server, &format!("stale-{count}"), count);
        let (code, stdout, stderr) = run_consolidation(
            &[
                "--context",
                &id,
                "--checks",
                "staleness",
                "--dry-run",
                &server.base,
            ],
            &[],
        );
        assert_eq!(
            code, 0,
            "{count}: a dry run needs no model: {stdout}\n{stderr}"
        );
        assert!(
            stdout.contains(&format!(
                "dry run: {count} to judge, 0 reused, nothing written"
            )),
            "{count}: {stdout}"
        );
        every_unstored_candidate_is_asked_for_and_every_stored_one_reused(&server, &id, count, 0);
    }
}

const CANDIDATES_PER_REQUEST: usize = 99;
const USABLE_REPLIES_PER_REQUEST: usize = 10;

fn is_usable_reply(call: usize) -> bool {
    (call - 1) % CANDIDATES_PER_REQUEST < USABLE_REPLIES_PER_REQUEST
}

fn reply_that_keeps_imports_small(call: usize) -> Reply {
    if is_usable_reply(call) {
        Reply::Judgment
    } else {
        Reply::Junk
    }
}

fn every_unstored_candidate_is_asked_for_and_every_stored_one_reused(
    server: &Server,
    id: &str,
    count: usize,
    already_stored: usize,
) {
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| {
        reply_that_keeps_imports_small(call)
    });
    let run = || {
        *calls.lock().unwrap() = 0;
        let (code, stdout, stderr) = run_consolidation(
            &["--context", id, "--checks", "staleness", &server.base],
            &[
                ("TAGURU_EXTRACT_URL", chat_url.as_str()),
                ("TAGURU_EXTRACT_MODEL", "stub-model"),
            ],
        );
        (code, stdout, stderr, *calls.lock().unwrap())
    };

    if already_stored < count {
        let asked = count - already_stored;
        let judged = (1..=asked).filter(|&call| is_usable_reply(call)).count();
        let failed = asked - judged;
        let unfinished = if failed == 0 {
            String::new()
        } else {
            format!(", {failed} failed")
        };
        let (code, stdout, stderr, called) = run();
        assert_eq!(code, i32::from(failed > 0), "{count}: {stdout}\n{stderr}");
        assert!(
            stdout.contains(&format!(
                "judged {judged} ({judged} apply, 0 dismiss), {already_stored} reused{unfinished} → "
            )),
            "{count}: {stdout}\n{stderr}"
        );
        assert_eq!(called, asked, "{count}");
        let stored = store_the_missing_judgments_in_one_write(server, id);
        assert_eq!(stored, already_stored + judged, "{count}");
    }

    let (code, stdout, stderr, called) = run();
    assert_eq!(code, 0, "{count}: {stdout}\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "judgments up to date ({count} reused, no LLM calls)"
        )),
        "{count}: {stdout}"
    );
    assert_eq!(called, 0, "{count}");
}

fn store_the_missing_judgments_in_one_write(server: &Server, id: &str) -> usize {
    let artifact = fixed_id(&format!("{id}::consolidation"));
    let stored = stored_judgment_ids(server, &artifact);
    let missing: serde_json::Map<String, Value> = walk(server, id, "staleness", 1000)
        .0
        .iter()
        .map(|fingerprint| format!("judgment:{fingerprint}"))
        .filter(|source| !stored.contains(source))
        .map(|source| (source, json!("{}")))
        .collect();
    if !missing.is_empty() {
        server.ok(
            "POST",
            &format!("/contexts/{artifact}/sources"),
            Some(json!({"passages": missing})),
        );
    }
    stored.len()
}

fn fingerprints(section: &Value) -> Vec<String> {
    section["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|candidate| candidate["fingerprint"].as_str().unwrap().to_string())
        .collect()
}

fn walk(server: &Server, id: &str, check: &str, limit: usize) -> (Vec<String>, usize) {
    let mut walked = Vec::new();
    let mut after = String::new();
    let mut pages = 0;
    loop {
        let report = server.ok(
            "POST",
            &format!("/contexts/{id}/consolidation/audit"),
            Some(json!({"checks": [check], "limit": limit, "after": {check: after}})),
        );
        pages += 1;
        let page = fingerprints(&report[check]);
        let Some(last) = page.last() else {
            return (walked, pages);
        };
        after = last.clone();
        walked.extend(page);
    }
}

#[test]
fn a_request_without_after_answers_its_ranked_first_page_as_before() {
    let server = Server::start("consolidation-ranked-page");
    let id = seed_stale(&server, "stale", 250);
    let path = format!("/contexts/{id}/consolidation/audit");

    let default = server.ok("POST", &path, Some(json!({"checks": ["staleness"]})));
    assert_eq!(default["staleness"]["total"], json!(250));
    let labels: Vec<&str> = default["staleness"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate["label"].as_str().unwrap())
        .collect();
    let ranked: Vec<String> = (0..100).map(|n| format!("銘柄{n:05}")).collect();
    assert_eq!(
        labels, ranked,
        "equal gaps rank by (subject, label, object)"
    );

    let cut = server.ok(
        "POST",
        &path,
        Some(json!({"checks": ["staleness"], "limit": 3})),
    );
    assert_eq!(cut["staleness"]["total"], json!(250));
    assert_eq!(
        fingerprints(&cut["staleness"]),
        fingerprints(&default["staleness"])[..3]
    );
}

#[test]
fn after_walks_every_candidate_once_in_fingerprint_order() {
    let server = Server::start("consolidation-walk");
    let id = seed_stale(&server, "stale", 250);
    let path = format!("/contexts/{id}/consolidation/audit");
    let whole = server.ok(
        "POST",
        &path,
        Some(json!({"checks": ["staleness"], "limit": 1000})),
    );
    let mut expected = fingerprints(&whole["staleness"]);
    assert_eq!(expected.len(), 250);
    expected.sort();

    let (walked, pages) = walk(&server, &id, "staleness", 100);
    assert_eq!(walked, expected, "ascending, none skipped, none repeated");
    assert_eq!(pages, 4, "100 + 100 + 50, then the empty page that ends it");

    let page = server.ok(
        "POST",
        &path,
        Some(json!({"checks": ["staleness"], "limit": 100, "after": {"staleness": expected[99]}})),
    );
    assert_eq!(
        page["staleness"]["total"],
        json!(250),
        "total names the whole check on every page"
    );
    assert_eq!(fingerprints(&page["staleness"]), expected[100..200]);

    let (exact, pages) = walk(&server, &id, "staleness", 250);
    assert_eq!(exact, expected);
    assert_eq!(
        pages, 2,
        "a page of exactly the remainder, then the empty one"
    );
}

#[test]
fn a_walk_skips_no_candidate_when_the_ranking_moves_between_pages() {
    let server = Server::start("consolidation-walk-rerank");
    let id = server.create_context("rerank");
    let associations = format!("/contexts/{id}/associations");
    let path = format!("/contexts/{id}/consolidation/audit");
    let mut edges = Vec::new();
    for n in 0..30 {
        for object in ["甲", "乙"] {
            edges.push(
                json!({"subject": format!("蔵a{n:02}"), "label": "杜氏", "object": object,
                              "weight": 1.0, "source_id": "doc"}),
            );
            edges.push(
                json!({"subject": format!("蔵b{n:02}"), "label": "産地", "object": object,
                              "weight": 1.0, "source_id": "doc"}),
            );
        }
    }
    edges.push(
        json!({"subject": "蔵a-single", "label": "杜氏", "object": "甲",
                      "weight": 1.0, "source_id": "doc"}),
    );
    server.ok("POST", &associations, Some(json!(edges)));

    let ranked = |limit: usize| {
        server.ok(
            "POST",
            &path,
            Some(json!({"checks": ["contradiction"], "limit": limit})),
        )["contradiction"]
            .clone()
    };
    let before = ranked(1000);
    assert_eq!(before["total"], json!(60));
    assert_eq!(before["candidates"][0]["label"], json!("杜氏"));
    let mut expected = fingerprints(&before);
    expected.sort();

    let first = server.ok(
        "POST",
        &path,
        Some(json!({"checks": ["contradiction"], "limit": 25, "after": {"contradiction": ""}})),
    );
    let mut walked = fingerprints(&first["contradiction"]);
    assert_eq!(walked.len(), 25);

    let singles: Vec<Value> = (0..200)
        .map(|n| {
            json!({"subject": format!("蔵c{n:03}"), "label": "産地", "object": "甲",
                   "weight": 1.0, "source_id": "doc"})
        })
        .collect();
    server.ok("POST", &associations, Some(json!(singles)));
    let after = ranked(1000);
    assert_eq!(
        after["candidates"][0]["label"],
        json!("産地"),
        "the ranking moved: {after}"
    );
    let mut unmoved = fingerprints(&after);
    unmoved.sort();
    assert_eq!(unmoved, expected, "no candidate's own evidence moved");

    loop {
        let page = server.ok(
            "POST",
            &path,
            Some(json!({"checks": ["contradiction"], "limit": 25,
                        "after": {"contradiction": walked.last().unwrap()}})),
        );
        let page = fingerprints(&page["contradiction"]);
        if page.is_empty() {
            break;
        }
        walked.extend(page);
    }
    assert_eq!(walked, expected, "every candidate exactly once");
}

#[test]
fn each_check_walks_under_its_own_cursor() {
    let server = Server::start("consolidation-walk-sections");
    seed(&server);
    let path = format!("/contexts/{}/consolidation/audit", server.cx("sake"));
    let ranked = audit(
        &server,
        json!({"checks": ["merge", "contradiction", "staleness"]}),
    );
    let walked = audit(
        &server,
        json!({"checks": ["merge", "contradiction", "staleness"],
               "after": {"contradiction": "", "staleness": ""}}),
    );
    assert_eq!(
        walked["merge"], ranked["merge"],
        "a check without a cursor stays ranked"
    );
    for check in ["contradiction", "staleness"] {
        let mut expected = fingerprints(&ranked[check]);
        expected.sort();
        assert!(expected.len() >= 2, "{check}: {ranked}");
        assert_eq!(fingerprints(&walked[check]), expected, "{check}");
        assert_eq!(walked[check]["total"], ranked[check]["total"], "{check}");

        let rest = audit(
            &server,
            json!({"checks": [check], "after": {check: expected[0]}}),
        );
        assert_eq!(fingerprints(&rest[check]), expected[1..], "{check}");
    }
    let contested = walked["contradiction"]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|candidate| candidate["kind"] == json!("contested"))
        .count();
    assert_eq!(contested, 1, "both kinds are walked: {walked}");

    let via_tool = server.call_tool(
        7,
        "audit_consolidation",
        json!({"context_id": server.cx("sake"), "checks": ["staleness"],
               "after": {"staleness": ""}}),
    );
    let text = via_tool["content"][0]["text"].as_str().unwrap();
    let via_tool: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        fingerprints(&via_tool["result"]["staleness"]),
        fingerprints(&walked["staleness"]),
        "the MCP tool forwards `after`"
    );

    for (body, code) in [
        (
            json!({"checks": ["staleness"], "after": {"merge": ""}}),
            "invalid_argument",
        ),
        (
            json!({"checks": ["staleness"], "after": {"staleness": "ABCDEF0123456789"}}),
            "invalid_argument",
        ),
        (
            json!({"checks": ["staleness"], "after": {"staleness": "abc"}}),
            "invalid_argument",
        ),
        (
            json!({"checks": ["staleness"], "after": {"staleness": "0123456789abcdefg"}}),
            "invalid_argument",
        ),
        (
            json!({"checks": ["staleness"], "after": {"stale": ""}}),
            "malformed_request",
        ),
    ] {
        let (status, answer) = server.call("POST", &path, Some(body.clone()));
        assert!(status == 400 || status == 422, "{body}: {status} {answer}");
        assert_eq!(answer["code"], json!(code), "{body}: {answer}");
    }
}

#[test]
fn a_check_past_one_audit_page_is_listed_whole() {
    let server = Server::start_with_env("consolidation-walked-run", &[("TAGURU_WAL", "0")]);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    for count in [1000usize, 2500] {
        let id = seed_stale(&server, &format!("stale-{count}"), count);
        let (code, stdout, stderr) = run_consolidation(
            &[
                "--context",
                &id,
                "--checks",
                "staleness",
                "--dry-run",
                &server.base,
            ],
            &extract_env,
        );
        assert_eq!(code, 0, "{count}: {stderr}");
        assert_eq!(
            stdout.lines().last(),
            Some(format!("dry run: {count} to judge, 0 reused, nothing written").as_str()),
            "{count}"
        );
        assert_eq!(stdout.matches("would judge staleness").count(), count);
    }

    let id = seed_stale(&server, "mixed", 1001);
    server.ok(
        "POST",
        &format!("/contexts/{id}/associations"),
        Some(json!([
            {"subject": "蔵X", "label": "杜氏", "object": "甲", "weight": 1.0, "source_id": "old"},
            {"subject": "蔵X", "label": "杜氏", "object": "乙", "weight": 1.0, "source_id": "old"},
            {"subject": "蔵Y", "label": "行う", "object": "大量生産", "weight": 1.0, "source_id": "new"},
            {"subject": "蔵Y", "label": "行う", "object": "大量生産", "weight": -2.0, "source_id": "new2"},
        ])),
    );
    let report = server.ok(
        "POST",
        &format!("/contexts/{id}/consolidation/audit"),
        Some(json!({"checks": ["merge", "contradiction", "staleness"]})),
    );
    assert_eq!(report["staleness"]["total"], json!(1001));
    assert_eq!(report["contradiction"]["total"], json!(2));
    let count = 1003 + report["merge"]["total"].as_u64().unwrap() as usize;

    let (code, stdout, stderr) =
        run_consolidation(&["--context", &id, "--dry-run", &server.base], &extract_env);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout.lines().last(),
        Some(format!("dry run: {count} to judge, 0 reused, nothing written").as_str())
    );
    assert_eq!(stdout.matches("would judge staleness").count(), 1001);
    assert_eq!(stdout.matches("would judge contradiction").count(), 2);
    assert_eq!(*calls.lock().unwrap(), 0, "a dry run judges nothing");
}

fn stub_judge_failing_at(calls: Arc<Mutex<usize>>, failing: usize) -> String {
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
            let call = {
                let mut calls = calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let content = if call == failing {
                "判定できません"
            } else {
                "{\"verdict\": \"apply\", \"action\": \"alias\", \"rationale\": \"同一の蔵\"}"
            };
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

fn judged_and_reused(stdout: &str) -> (usize, usize) {
    let summary = stdout
        .lines()
        .find(|line| line.starts_with("judged "))
        .unwrap_or_else(|| panic!("no summary line: {stdout}"));
    let number_before = |marker: &str| -> usize {
        let head = &summary[..summary.find(marker).expect(marker)];
        head.rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    (number_before(" ("), number_before(" reused"))
}

#[test]
fn a_run_after_an_interrupted_one_judges_what_is_left() {
    let server = Server::start("consolidation-interrupted");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_failing_at(Arc::clone(&calls), 3);
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let args = ["--context", &server.cx("sake"), &server.base];

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stderr.contains("was not the required JSON shape"),
        "{stderr}"
    );
    assert!(!stdout.contains("up to date"), "{stdout}");
    assert_eq!(judged_and_reused(&stdout), (4, 0), "{stdout}");
    assert_eq!(*calls.lock().unwrap(), 5);

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 0, "{stderr}");
    let (judged, reused) = judged_and_reused(&stdout);
    assert_eq!(
        (judged, reused),
        (1, 4),
        "only the failed candidate: {stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5 + judged);

    let (code, stdout, _) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 0);
    assert_eq!(
        stdout.trim_end(),
        "judgments up to date (5 reused, no LLM calls)"
    );
    assert_eq!(*calls.lock().unwrap(), 5 + judged);
}

type RecordedRequests = Arc<Mutex<Vec<(String, String)>>>;

fn scripted_server(responses: Vec<String>) -> (String, RecordedRequests) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    std::thread::spawn(move || {
        for body in responses {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            let _ = reader.read_line(&mut request_line);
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
            let mut sent = vec![0u8; content_length];
            let _ = reader.read_exact(&mut sent);
            seen.lock().unwrap().push((
                request_line.trim().to_string(),
                String::from_utf8_lossy(&sent).into_owned(),
            ));
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = (&stream).write_all(response.as_bytes());
        }
    });
    (base, requests)
}

fn staleness_page(total: usize, fingerprints: &[&str]) -> String {
    let candidates: Vec<Value> = fingerprints
        .iter()
        .map(|fingerprint| {
            json!({"subject": "蔵", "label": "銘柄", "object": fingerprint, "latest": 1000,
                   "neighborhood_latest": 2000, "gap": 1000, "source_ids": ["old"],
                   "fingerprint": fingerprint})
        })
        .collect();
    json!({"result": {"detector": "consolidation/1",
                      "staleness": {"total": total, "undatable": 0, "candidates": candidates}}})
    .to_string()
}

fn preamble() -> Vec<String> {
    vec![
        json!({"status": "ok"}).to_string(),
        json!({"result": {"id": "sake-id", "name": "sake"}}).to_string(),
    ]
}

const FP1: &str = "1111111111111111";
const FP2: &str = "2222222222222222";
const FP3: &str = "3333333333333333";
const FP4: &str = "4444444444444444";

#[test]
fn a_server_that_does_not_page_fails_the_run_naming_what_is_out_of_reach() {
    for dry_run in [false, true] {
        let mut responses = preamble();
        responses.extend([
            staleness_page(3, &[FP2]),
            staleness_page(3, &[FP2]),
            staleness_page(3, &[FP2]),
        ]);
        let (base, requests) = scripted_server(responses);
        let mut args = vec!["--context", "sake-id", "--checks", "staleness"];
        if dry_run {
            args.push("--dry-run");
        }
        args.extend(["--url", base.as_str()]);
        let (code, stdout, stderr) = run_consolidation(&args, &[]);
        assert_eq!(code, 1, "{stdout}\n{stderr}");
        assert_eq!(stdout, "", "nothing is reported as judged or up to date");
        assert!(
            stderr.contains(&format!(
                "did not page its staleness candidates past '{FP2}': 1 of 3 were listed"
            )),
            "{stderr}"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5, "{requests:?}");
        let sent: Vec<Value> = requests[2..]
            .iter()
            .map(|(line, body)| {
                assert!(
                    line.starts_with("POST /contexts/sake-id/consolidation/audit"),
                    "{line}"
                );
                serde_json::from_str(body).unwrap()
            })
            .collect();
        assert_eq!(sent[0], json!({"checks": ["staleness"], "limit": 1000}));
        assert_eq!(
            sent[1],
            json!({"checks": ["staleness"], "limit": 1000, "after": {"staleness": ""}})
        );
        assert_eq!(
            sent[2],
            json!({"checks": ["staleness"], "limit": 1000, "after": {"staleness": FP2}})
        );
    }
}

#[test]
fn a_listing_that_does_not_add_up_to_its_total_fails_the_run() {
    for (pages, complaint) in [
        (
            vec![staleness_page(3, &[FP1, FP2]), staleness_page(3, &[])],
            "the staleness candidates changed while they were listed (2 listed, 3 reported)",
        ),
        (
            vec![
                staleness_page(3, &[FP1, FP2]),
                staleness_page(3, &[FP3, FP4]),
            ],
            "the staleness candidates changed while they were listed (4 listed, 3 reported)",
        ),
        (
            vec![staleness_page(2, &[FP1, FP2]), staleness_page(2, &[FP3])],
            "the staleness candidates changed while they were listed (3 listed, 2 reported)",
        ),
        (
            vec![staleness_page(3, &[FP2, FP1])],
            "did not page its staleness candidates past '': 0 of 3 were listed",
        ),
    ] {
        let mut responses = preamble();
        responses.push(staleness_page(3, &[FP1]));
        responses.extend(pages);
        let (base, _requests) = scripted_server(responses);
        let (code, stdout, stderr) = run_consolidation(
            &[
                "--context",
                "sake-id",
                "--checks",
                "staleness",
                "--dry-run",
                "--url",
                &base,
            ],
            &[],
        );
        assert_eq!(code, 1, "{complaint}: {stdout}\n{stderr}");
        assert_eq!(stdout, "", "{complaint}");
        assert!(stderr.contains(complaint), "{stderr}");
        assert!(stderr.contains("nothing was judged"), "{stderr}");
    }

    let mut responses = preamble();
    responses.extend([
        staleness_page(3, &[FP1]),
        staleness_page(3, &[FP1, FP2]),
        staleness_page(2, &[]),
        json!({"result": {"passages": {}, "missing": []}}).to_string(),
    ]);
    let (base, requests) = scripted_server(responses);
    let (code, stdout, stderr) = run_consolidation(
        &[
            "--context",
            "sake-id",
            "--checks",
            "staleness",
            "--dry-run",
            "--url",
            &base,
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout.lines().last(),
        Some("dry run: 2 to judge, 0 reused, nothing written")
    );
    assert_eq!(requests.lock().unwrap().len(), 6);
}

#[test]
fn stored_judgments_are_looked_up_past_the_lookup_ceiling() {
    let fingerprints: Vec<String> = (0..1001).map(|n| format!("{n:016x}")).collect();
    let listed: Vec<&str> = fingerprints.iter().map(String::as_str).collect();
    let manifest = json!({"type": "consolidation_manifest", "version": "2026-11-13",
                          "detector": "consolidation/1", "context_id": "sake-id"})
    .to_string();
    let stored = |fingerprints: &[&str], manifest: Option<&str>| {
        let mut passages = serde_json::Map::new();
        if let Some(manifest) = manifest {
            passages.insert("consolidation:manifest".into(), json!(manifest));
        }
        for fingerprint in fingerprints {
            passages.insert(format!("judgment:{fingerprint}"), json!("{}"));
        }
        json!({"result": {"passages": passages, "missing": []}}).to_string()
    };
    let mut responses = preamble();
    responses.extend([
        staleness_page(1001, &listed[..1]),
        staleness_page(1001, &listed[..1000]),
        staleness_page(1001, &listed[1000..]),
        staleness_page(1001, &[]),
        stored(&listed[..999], Some(&manifest)),
        stored(&listed[999..], None),
    ]);
    let (base, requests) = scripted_server(responses);
    let (code, stdout, stderr) = run_consolidation(
        &[
            "--context",
            "sake-id",
            "--checks",
            "staleness",
            "--url",
            &base,
        ],
        &[],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(
        stdout.trim_end(),
        "judgments up to date (1001 reused, no LLM calls)"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests.len(),
        8,
        "{:?}",
        requests.iter().map(|(line, _)| line).collect::<Vec<_>>()
    );
    let asked: Vec<Vec<String>> = requests[6..]
        .iter()
        .map(|(line, body)| {
            assert!(line.starts_with("POST /contexts/"), "{line}");
            assert!(line.contains("/sources/lookup"), "{line}");
            let body: Value = serde_json::from_str(body).unwrap();
            serde_json::from_value(body["source_ids"].clone()).unwrap()
        })
        .collect();
    assert_eq!(asked[0].len(), 1000);
    assert_eq!(asked[0][0], "consolidation:manifest");
    assert_eq!(asked[1].len(), 2);
    let mut judgments: Vec<String> = asked.concat()[1..].to_vec();
    judgments.sort();
    let expected: Vec<String> = fingerprints
        .iter()
        .map(|fingerprint| format!("judgment:{fingerprint}"))
        .collect();
    assert_eq!(judgments, expected);
}

enum Reply {
    Judgment,
    Junk,
    Status(u16),
    Hang,
}

fn stub_judge_replying(
    calls: Arc<Mutex<usize>>,
    reply: impl Fn(usize, &str) -> Reply + Send + 'static,
) -> String {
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
            let call = {
                let mut calls = calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let (status, content) = match reply(call, &String::from_utf8_lossy(&body)) {
                Reply::Judgment => (
                    "200 OK".to_string(),
                    "{\"verdict\": \"apply\", \"action\": \"alias\", \"rationale\": \"同一の蔵\"}",
                ),
                Reply::Junk => ("200 OK".to_string(), "判定できません"),
                Reply::Status(code) => (format!("{code} Refused"), "refused"),
                Reply::Hang => {
                    std::thread::sleep(std::time::Duration::from_secs(120));
                    continue;
                }
            };
            let payload =
                json!({"choices": [{"message": {"role": "assistant", "content": content}}]})
                    .to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len(),
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    url
}

fn stored_judgment_ids(server: &Server, artifact_id: &str) -> Vec<String> {
    let page = server.ok(
        "GET",
        &format!("/contexts/{artifact_id}/sources?limit=1000"),
        None,
    );
    page["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .filter(|id| id.starts_with("judgment:"))
        .map(str::to_string)
        .collect()
}

fn merge_fingerprint(server: &Server) -> String {
    audit(server, json!({"checks": ["merge"]}))["merge"]["candidates"][0]["fingerprint"]
        .as_str()
        .expect("the seed holds one merge candidate")
        .to_string()
}

#[test]
fn a_candidate_that_never_gets_a_usable_reply_costs_the_others_nothing() {
    let server = Server::start("consolidation-one-unusable");
    seed(&server);
    let unusable = merge_fingerprint(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), {
        let unusable = unusable.clone();
        move |_, body| {
            if body.contains(&unusable) {
                Reply::Junk
            } else {
                Reply::Judgment
            }
        }
    });
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let args = ["--context", &server.cx("sake"), &server.base];

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(*calls.lock().unwrap(), 5, "{stdout}\n{stderr}");
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("judged 4 (4 apply, 0 dismiss), 0 reused, 1 failed → "),
        "{stdout}"
    );
    assert!(!stdout.contains("up to date"), "{stdout}");
    assert!(
        stderr.contains(&format!("consolidation: merge {unusable} was not judged: "))
            && stderr.contains("was not the required JSON shape"),
        "{stderr}"
    );
    assert!(
        stderr.contains("1 candidate(s) could not be judged"),
        "{stderr}"
    );
    let artifact = server.cx("sake::consolidation");
    let stored = stored_judgment_ids(&server, &artifact);
    assert_eq!(stored.len(), 4, "{stored:?}");
    assert!(
        !stored.contains(&format!("judgment:{unusable}")),
        "{stored:?}"
    );

    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), "--dry-run", &server.base],
        &extract_env,
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("dry run: 1 to judge, 4 reused, nothing written"),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 5);

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert_eq!(
        *calls.lock().unwrap(),
        6,
        "only the failed candidate is asked again"
    );
    assert!(
        stdout.contains("judged 0 (0 apply, 0 dismiss), 4 reused, 1 failed → "),
        "{stdout}"
    );
    assert!(!stdout.contains("up to date"), "{stdout}");
    assert_eq!(stored_judgment_ids(&server, &artifact).len(), 4);

    let healed_calls = Arc::new(Mutex::new(0usize));
    let healed_url = stub_judge(Arc::clone(&healed_calls));
    let healed_env = [
        ("TAGURU_EXTRACT_URL", healed_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let (code, stdout, stderr) = run_consolidation(&args, &healed_env);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert_eq!(
        stdout.lines().last(),
        Some(
            format!("judged 1 (1 apply, 0 dismiss), 4 reused → 'sake::consolidation' ({artifact})")
                .as_str()
        )
    );
    assert_eq!(*healed_calls.lock().unwrap(), 1);

    let (code, stdout, _) = run_consolidation(&args, &healed_env);
    assert_eq!(code, 0);
    assert_eq!(
        stdout.trim_end(),
        "judgments up to date (5 reused, no LLM calls)"
    );
    assert_eq!(*healed_calls.lock().unwrap(), 1);
}

#[test]
fn requests_the_provider_refuses_for_their_content_never_stop_the_run() {
    let server = Server::start("consolidation-refused-input");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| match call {
        1 => Reply::Status(400),
        2 => Reply::Status(413),
        3 => Reply::Status(422),
        4 => Reply::Status(400),
        _ => Reply::Judgment,
    });
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &[
            ("TAGURU_EXTRACT_URL", chat_url.as_str()),
            ("TAGURU_EXTRACT_MODEL", "stub-model"),
        ],
    );
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert_eq!(*calls.lock().unwrap(), 5, "{stderr}");
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 0 reused, 4 failed → "),
        "{stdout}"
    );
    for status in [400, 413, 422] {
        assert!(
            stderr.contains(&format!(" was not judged: chat endpoint answered {status}")),
            "{stderr}"
        );
    }
    assert!(
        stderr.contains("taguru: consolidation: 4 candidate(s) could not be judged"),
        "{stderr}"
    );
    let stored = stored_judgment_ids(&server, &server.cx("sake::consolidation"));
    assert_eq!(stored.len(), 1, "{stored:?}");
}

#[test]
fn three_failed_calls_in_a_row_stop_the_run_with_the_earlier_judgments_stored() {
    let server = Server::start("consolidation-provider-down");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| {
        if (2..=4).contains(&call) {
            Reply::Status(401)
        } else {
            Reply::Judgment
        }
    });
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let args = ["--context", &server.cx("sake"), &server.base];

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert_eq!(
        *calls.lock().unwrap(),
        4,
        "no call follows the third failed one: {stderr}"
    );
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 0 reused, 3 failed, 1 left unjudged → "),
        "{stdout}"
    );
    assert!(!stdout.contains("up to date"), "{stdout}");
    assert_eq!(
        stderr
            .matches(" was not judged: chat endpoint answered 401")
            .count(),
        3,
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "taguru: consolidation: stopped after the model call failed for 3 candidates in a \
             row; 3 candidate(s) could not be judged and 1 were not asked for"
        ),
        "{stderr}"
    );
    let artifact = server.cx("sake::consolidation");
    assert_eq!(stored_judgment_ids(&server, &artifact).len(), 1);

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("judged 4 (4 apply, 0 dismiss), 1 reused → "),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 8);
    assert_eq!(stored_judgment_ids(&server, &artifact).len(), 5);
}

#[test]
fn failed_calls_that_are_not_in_a_row_cost_the_other_candidates_nothing() {
    let server = Server::start("consolidation-provider-flaky");
    seed(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| match call {
        1 | 2 | 5 => Reply::Status(401),
        3 => Reply::Junk,
        _ => Reply::Judgment,
    });
    let (code, stdout, stderr) = run_consolidation(
        &["--context", &server.cx("sake"), &server.base],
        &[
            ("TAGURU_EXTRACT_URL", chat_url.as_str()),
            ("TAGURU_EXTRACT_MODEL", "stub-model"),
        ],
    );
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert_eq!(*calls.lock().unwrap(), 5, "{stderr}");
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 0 reused, 4 failed → "),
        "{stdout}"
    );
    assert!(!stderr.contains("stopped"), "{stderr}");
    assert_eq!(
        stored_judgment_ids(&server, &server.cx("sake::consolidation")).len(),
        1
    );
}

#[test]
fn a_failed_candidate_keeps_no_judgment_from_an_incomparable_manifest() {
    let server = Server::start("consolidation-incomparable-failed");
    seed(&server);
    let unusable = merge_fingerprint(&server);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), {
        let unusable = unusable.clone();
        move |call, body| {
            if (6..=10).contains(&call) && body.contains(&unusable) {
                Reply::Junk
            } else {
                Reply::Judgment
            }
        }
    });
    let extract_env = [
        ("TAGURU_EXTRACT_URL", chat_url.as_str()),
        ("TAGURU_EXTRACT_MODEL", "stub-model"),
    ];
    let args = ["--context", &server.cx("sake"), &server.base];
    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    let artifact = server.cx("sake::consolidation");
    assert_eq!(stored_judgment_ids(&server, &artifact).len(), 5);

    overwrite_manifest(
        &server,
        &json!({"type": "consolidation_manifest", "version": "2026-10-01",
                "detector": "consolidation/1", "context": "sake"})
        .to_string(),
    );
    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert_eq!(*calls.lock().unwrap(), 10);
    assert!(
        stdout.contains("judged 4 (4 apply, 0 dismiss), 0 reused, 1 failed → "),
        "{stdout}"
    );
    let stored = stored_judgment_ids(&server, &artifact);
    assert_eq!(stored.len(), 4, "{stored:?}");
    assert!(
        !stored.contains(&format!("judgment:{unusable}")),
        "the judgment the earlier revision stored must not pass for this run's: {stored:?}"
    );

    let (code, stdout, stderr) = run_consolidation(&args, &extract_env);
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 4 reused → "),
        "{stdout}"
    );
    assert_eq!(*calls.lock().unwrap(), 11);
}

#[test]
fn a_run_killed_while_judging_keeps_every_batch_it_imported() {
    let server = Server::start_with_env("consolidation-killed", &[("TAGURU_WAL", "0")]);
    let id = seed_stale(&server, "stale-killed", 101);
    let artifact = fixed_id(&format!("{id}::consolidation"));
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| {
        if call == CANDIDATES_PER_REQUEST + 2 {
            Reply::Hang
        } else {
            reply_that_keeps_imports_small(call)
        }
    });
    let stderr_path = batch_dir("consolidation-killed-stderr").join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_taguru"));
    common::scrub_taguru_env(&mut command)
        .args(["consolidation", "--context", &id, "--checks", "staleness"])
        .arg(&server.base)
        .env("TAGURU_EXTRACT_URL", &chat_url)
        .env("TAGURU_EXTRACT_MODEL", "stub-model")
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&stderr_path).unwrap());
    let mut child = command.spawn().expect("consolidation must start");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    let mut reached = true;
    while *calls.lock().unwrap() < CANDIDATES_PER_REQUEST + 2 {
        if std::time::Instant::now() > deadline || child.try_wait().unwrap().is_some() {
            reached = false;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = child.kill();
    child.wait().unwrap();
    assert!(
        reached,
        "the run never waited on the second batch's call: {}",
        std::fs::read_to_string(&stderr_path).unwrap()
    );
    let stored = stored_judgment_ids(&server, &artifact);
    assert_eq!(
        stored.len(),
        USABLE_REPLIES_PER_REQUEST,
        "the first batch landed before the run was killed"
    );

    every_unstored_candidate_is_asked_for_and_every_stored_one_reused(
        &server,
        &id,
        101,
        stored.len(),
    );
}

#[test]
fn every_import_request_carries_its_judgments_and_then_the_manifest() {
    let fingerprints: Vec<String> = (0..100).map(|n| format!("{n:016x}")).collect();
    let listed: Vec<&str> = fingerprints.iter().map(String::as_str).collect();
    let imported = json!({"result": {"batches": []}, "status": "ok"}).to_string();
    let mut responses = preamble();
    responses.extend([
        staleness_page(100, &listed),
        json!({"result": {"passages": {}, "missing": []}}).to_string(),
        imported.clone(),
        imported,
    ]);
    let (base, requests) = scripted_server(responses);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge(Arc::clone(&calls));
    let (code, stdout, stderr) = run_consolidation(
        &[
            "--context",
            "sake-id",
            "--checks",
            "staleness",
            "--url",
            &base,
        ],
        &[
            ("TAGURU_EXTRACT_URL", chat_url.as_str()),
            ("TAGURU_EXTRACT_MODEL", "stub-model"),
        ],
    );
    assert_eq!(code, 0, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("judged 100 (100 apply, 0 dismiss), 0 reused → "),
        "{stdout}"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 6, "{stderr}");
    let sources = |body: &str| -> Vec<Value> {
        body.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|record| record["type"] == json!("source"))
            .collect()
    };
    let first = sources(&requests[4].1);
    let second = sources(&requests[5].1);
    assert!(
        requests[4].0.starts_with("POST /import"),
        "{}",
        requests[4].0
    );
    assert_eq!(first.len(), 100, "99 judgments and the manifest");
    assert_eq!(second.len(), 2, "the last judgment and the manifest");
    for request in [&first, &second] {
        let (manifest, judgments) = request.split_last().unwrap();
        assert_eq!(manifest["id"], json!("consolidation:manifest"));
        assert!(
            judgments
                .iter()
                .all(|source| source["id"].as_str().unwrap().starts_with("judgment:")),
            "{judgments:?}"
        );
    }
    let creating: Vec<&Value> = first
        .iter()
        .chain(&second)
        .filter(|source| source.get("create").is_some())
        .collect();
    assert_eq!(creating.len(), 1, "{creating:?}");
    assert_eq!(creating[0], &first[0]);
}

#[test]
fn a_first_group_without_a_judgment_leaves_the_create_block_to_the_next() {
    let fingerprints: Vec<String> = (0..100).map(|n| format!("{n:016x}")).collect();
    let listed: Vec<&str> = fingerprints.iter().map(String::as_str).collect();
    let mut responses = preamble();
    responses.extend([
        staleness_page(100, &listed),
        json!({"result": {"passages": {}, "missing": []}}).to_string(),
        json!({"result": {"batches": []}, "status": "ok"}).to_string(),
    ]);
    let (base, requests) = scripted_server(responses);
    let calls = Arc::new(Mutex::new(0usize));
    let chat_url = stub_judge_replying(Arc::clone(&calls), |call, _| {
        if call <= 99 {
            Reply::Junk
        } else {
            Reply::Judgment
        }
    });
    let (code, stdout, stderr) = run_consolidation(
        &[
            "--context",
            "sake-id",
            "--checks",
            "staleness",
            "--url",
            &base,
        ],
        &[
            ("TAGURU_EXTRACT_URL", chat_url.as_str()),
            ("TAGURU_EXTRACT_MODEL", "stub-model"),
        ],
    );
    assert_eq!(code, 1, "{stdout}\n{stderr}");
    assert!(
        stdout.contains("judged 1 (1 apply, 0 dismiss), 0 reused, 99 failed → "),
        "{stdout}"
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5, "{stderr}");
    let sources: Vec<Value> = requests[4]
        .1
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|record| record["type"] == json!("source"))
        .collect();
    assert_eq!(sources.len(), 2, "{sources:?}");
    assert_eq!(
        sources[0]["id"],
        json!(format!("judgment:{}", fingerprints[99]))
    );
    assert!(sources[0].get("create").is_some(), "{}", sources[0]);
    assert_eq!(sources[1]["id"], json!("consolidation:manifest"));
}
