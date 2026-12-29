//! Cross-cutting server operational behavior: health, body limits, request timeouts.

use serde_json::json;

use crate::support::*;

#[test]
#[cfg(unix)]
fn health_reports_503_while_flushes_fail_and_recovers_after() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let server = Server::start("health503");
    server.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    // The first write creates the WAL file while the directory is
    // still writable; afterwards appends only need the existing file.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(json!([{"subject": "a", "label": "l", "object": "b", "weight": 1.0}])),
    );

    std::fs::set_permissions(&server.data_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Keep the context dirty each round so a tick between our calls
    // cannot leave the flusher idle-and-green.
    let deadline = Instant::now() + Duration::from_secs(10);
    let degraded = loop {
        let _ = server.call(
            "POST",
            &format!("/contexts/{}/associations", server.cx("sake")),
            Some(json!([{"subject": "a", "label": "l", "object": "b", "weight": 0.001}])),
        );
        let (status, body) = server.call("GET", "/health", None);
        if status == 503 {
            break body;
        }
        assert!(Instant::now() < deadline, "health never degraded");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(degraded["status"], json!("error"), "{degraded}");

    std::fs::set_permissions(&server.data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let _ = server.call(
            "POST",
            &format!("/contexts/{}/associations", server.cx("sake")),
            Some(json!([{"subject": "a", "label": "l", "object": "b", "weight": 0.001}])),
        );
        let (status, _) = server.call("GET", "/health", None);
        if status == 200 {
            break;
        }
        assert!(Instant::now() < deadline, "health never recovered");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `GET /version` (ADR 0005 §6): bare JSON, not the `ApiResponse`
/// envelope, every dimension present, and the same facts folded into
/// `GET /protocol`'s trailer so an MCP client learns them from
/// `initialize` without a second connection (ADR 0005 §6 last bullet).
#[test]
fn version_is_bare_json_and_matches_the_protocol_trailer() {
    let server = Server::start("version");

    let (status, body) = server.call("GET", "/version", None);
    assert_eq!(status, 200);
    // Bare, not the envelope: no `status`/`result` wrapper.
    assert!(body.get("status").is_none(), "{body}");
    assert!(body.get("result").is_none(), "{body}");
    assert_eq!(body["http_contract"]["current"], json!(2));
    assert_eq!(body["http_contract"]["supported"], json!([2]));
    assert_eq!(body["mcp_contract"]["current"], json!(2));
    assert_eq!(body["mcp_contract"]["supported"], json!([2]));
    assert_eq!(body["record_formats"], json!(["2026-11-13"]));
    assert!(
        body["image_formats"]
            .as_array()
            .unwrap()
            .contains(&json!(1))
    );
    assert!(
        body["mcp_protocol"]["supported"]
            .as_array()
            .unwrap()
            .contains(&json!("2025-06-18"))
    );

    let (status, protocol_body) = server.call_raw("GET", "/protocol", None, None);
    assert_eq!(status, 200);
    let protocol_text = protocol_body.as_str().expect("/protocol is markdown text");
    assert!(
        protocol_text.contains("\"http_contract\""),
        "the /protocol trailer must carry the same contract-version facts as /version"
    );
}

#[test]
fn a_body_over_the_configured_limit_is_rejected_with_413() {
    let server = Server::start_with_env("bodycap", &[("TAGURU_MAX_BODY_BYTES", "16")]);
    let (status, body) = server.call(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "この説明は16バイトよりずっと長い"})),
    );
    assert_eq!(status, 413);
    // The cap breach speaks the one JSON error shape like every other
    // axis (it used to be axum's plain-text rejection).
    assert_eq!(body["status"], json!("error"), "{body}");
    assert_eq!(body["code"], json!("payload_too_large"), "{body}");
}

fn answer_to_an_import_head_declaring(server: &Server, body_bytes: usize) -> String {
    use std::io::{Read as _, Write as _};

    let address = server.base.trim_start_matches("http://");
    let mut stream = std::net::TcpStream::connect(address).expect("the server accepts");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "POST /import HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/x-ndjson\r\n\
         Content-Length: {body_bytes}\r\nExpect: 100-continue\r\n\r\n"
    )
    .unwrap();
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    while !answer.ends_with(b"\r\n\r\n") {
        let read = stream.read(&mut byte).expect("the server answers the head");
        assert_eq!(read, 1, "the answer ended inside its head");
        answer.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&answer).into_owned();
    let body_bytes = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |length| length.parse().expect("a numeric length"));
    let mut body = vec![0u8; body_bytes];
    stream
        .read_exact(&mut body)
        .expect("the server sends the body it declared");
    head + &String::from_utf8_lossy(&body)
}

#[test]
fn an_import_declaring_a_body_over_the_cap_is_refused_before_the_body_is_invited() {
    let server = Server::start_with_env("bodycap-head", &[("TAGURU_MAX_BODY_BYTES", "1000")]);

    let over = answer_to_an_import_head_declaring(&server, 1001);
    assert!(over.starts_with("HTTP/1.1 413 "), "{over}");
    assert!(over.contains(r#""code":"payload_too_large""#), "{over}");

    let at = answer_to_an_import_head_declaring(&server, 1000);
    assert!(at.starts_with("HTTP/1.1 100 Continue"), "{at}");
}

#[test]
fn a_custom_request_timeout_does_not_disturb_fast_requests() {
    // The deadline actually firing is unit-tested in limits.rs; this
    // pins the wiring — a tight budget must not break normal traffic.
    let server = Server::start_with_env("timeout", &[("TAGURU_REQUEST_TIMEOUT_SECS", "1")]);
    server.ok("POST", "/contexts", Some(json!({"name": "sake", })));
    assert_eq!(server.call("GET", "/contexts", None).0, 200);
}

/// The wall-clock proof for the `block_in_place` deadline work: a
/// multi-batch import large enough that landing every batch takes far
/// longer than the configured budget must still answer in roughly the
/// budget's time, not in the time the whole loop would take to drain.
#[test]
fn a_tight_timeout_cuts_a_multi_batch_import_short_instead_of_running_it_to_completion() {
    const BATCH_COUNT: usize = 8_000;
    let server = Server::start_with_env("timeout-import", &[("TAGURU_REQUEST_TIMEOUT_SECS", "1")]);
    let mut stream = String::new();
    stream.push_str(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-0\", \
         \"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n",
    );
    stream
        .push_str("{\"subject\": \"s0\", \"label\": \"l\", \"object\": \"o0\", \"weight\": 1.0}\n");
    for i in 1..BATCH_COUNT {
        stream.push_str(&format!(
            "{{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-{i}\"}}\n"
        ));
        stream.push_str(&format!(
            "{{\"subject\": \"s{i}\", \"label\": \"l\", \"object\": \"o{i}\", \"weight\": 1.0}}\n"
        ));
    }

    let started = std::time::Instant::now();
    let (status, body) = post_import(&server, &stream, None);
    let elapsed = started.elapsed();

    assert_eq!(status, 408, "{body}");
    assert_eq!(body["code"], json!("timeout"), "{body}");
    // Each fsync-bearing batch costs roughly 10ms, so draining all
    // 8,000 would take over a minute; answering near the 1-second
    // budget instead is the point of this test.
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "took {elapsed:?} — the deadline check inside the batch loop should have cut \
         this short instead of letting every batch land first"
    );
}
