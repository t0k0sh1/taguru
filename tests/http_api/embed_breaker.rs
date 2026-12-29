use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::support::*;

const LONGEST_ACCEPTED_INPUT: usize = 200;

struct StubEmbeddings {
    url: String,
    index_calls: Arc<AtomicUsize>,
}

fn spawn_stub_embeddings(index_delay: Duration) -> StubEmbeddings {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let index_calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&index_calls);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let counted = Arc::clone(&counted);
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
                let headers = String::from_utf8_lossy(&buffer[..body_start]).to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0);
                while buffer.len() < body_start + length {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                    }
                }
                let request: Value =
                    serde_json::from_slice(&buffer[body_start..body_start + length]).unwrap();
                let inputs = request["input"].as_array().cloned().unwrap_or_default();
                if headers.contains("x-taguru-embed-purpose: index") {
                    let call = counted.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(index_delay + index_delay / 8 * (call % 3) as u32);
                }
                let too_long = inputs.iter().any(|input| {
                    input
                        .as_str()
                        .is_some_and(|text| text.len() > LONGEST_ACCEPTED_INPUT)
                });
                let response = if too_long {
                    let body = r#"{"error":"input is too long"}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let data: Vec<Value> = inputs
                        .iter()
                        .map(|_| json!({ "embedding": [1.0, 0.0, 0.0] }))
                        .collect();
                    let body = json!({ "data": data }).to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    StubEmbeddings {
        url: format!("http://{addr}/v1/embeddings"),
        index_calls,
    }
}

fn breaker_metric(server: &Server, name: &str) -> u64 {
    let (status, body) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    let text = body.as_str().expect("metrics body is text");
    let line_start = format!("taguru_embedding_breaker_{name} ");
    text.lines()
        .find_map(|line| line.strip_prefix(line_start.as_str())?.trim().parse().ok())
        .unwrap_or_else(|| panic!("metric '{line_start}' not found in scrape"))
}

fn create_quiet_context_with_one_embedded_passage(server: &Server) {
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "quiet", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("quiet")),
        Some(json!({"passages": {"docs/ore.md": "琥珀は樹脂の化石である。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("quiet")),
        None,
    );
}

fn assert_quiet_context_is_served_from_the_vector_lane(server: &Server, query: &str) {
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("quiet")),
        Some(json!({"query": query})),
    );
    assert_eq!(
        page["plan"]["contexts"][0]["lanes"]["vector"]["ran"],
        json!(true),
        "{page}"
    );
    assert_eq!(page["hits"][0]["source_id"], json!("docs/ore.md"), "{page}");
}

#[test]
fn queries_the_provider_rejects_leave_the_vector_lane_to_other_contexts() {
    let provider = spawn_stub_embeddings(Duration::ZERO);
    let server = Server::start_with_env(
        "embed-breaker-rejected-input",
        &[
            ("TAGURU_EMBED_URL", provider.url.as_str()),
            ("TAGURU_EMBED_MODEL", "stub-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    create_quiet_context_with_one_embedded_passage(&server);
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "noisy", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("noisy")),
        Some(json!({"passages": {"docs/log.md": "ログは毎晩ローテートされる。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("noisy")),
        None,
    );

    for round in 0..4 {
        let over_long = format!("{round} {}", "x".repeat(LONGEST_ACCEPTED_INPUT + 1));
        let page = server.ok(
            "POST",
            &format!("/contexts/{}/sources/search", server.cx("noisy")),
            Some(json!({"query": over_long})),
        );
        let vector = &page["plan"]["contexts"][0]["lanes"]["vector"];
        assert_eq!(vector["ran"], json!(false), "{page}");
        assert!(
            vector["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("HTTP 400")),
            "{page}"
        );
    }

    assert_quiet_context_is_served_from_the_vector_lane(&server, "こはくいろ");
    assert_eq!(breaker_metric(&server, "state"), 0);
    assert_eq!(breaker_metric(&server, "opened_total"), 0);
}

#[test]
fn a_parallel_refresh_cut_by_its_deadline_leaves_the_vector_lane_to_other_contexts() {
    const PASSAGES: usize = 3072;
    let provider = spawn_stub_embeddings(Duration::from_millis(400));
    let server = Server::start_with_env(
        "embed-breaker-refresh-deadline",
        &[
            ("TAGURU_EMBED_URL", provider.url.as_str()),
            ("TAGURU_EMBED_MODEL", "stub-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
            ("TAGURU_EMBED_PARALLEL", "3"),
            ("TAGURU_REQUEST_TIMEOUT_SECS", "2"),
        ],
    );
    create_quiet_context_with_one_embedded_passage(&server);
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "bulk", "description": "d"})),
    );
    for batch in (0..PASSAGES).collect::<Vec<_>>().chunks(256) {
        let passages: serde_json::Map<String, Value> = batch
            .iter()
            .map(|index| (format!("docs/{index}.md"), json!(format!("段落 {index}"))))
            .collect();
        server.ok(
            "POST",
            &format!("/contexts/{}/sources", server.cx("bulk")),
            Some(json!({ "passages": passages })),
        );
    }

    let calls_before = provider.index_calls.load(Ordering::SeqCst);
    let (status, refreshed) = server.call(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("bulk")),
        None,
    );
    let calls = provider.index_calls.load(Ordering::SeqCst) - calls_before;
    assert_ne!(
        status, 200,
        "the refresh must run out of budget: {refreshed}"
    );
    assert!(
        (6..PASSAGES / 128).contains(&calls),
        "the provider must answer some chunks before the deadline cuts the rest: {calls}"
    );

    assert_quiet_context_is_served_from_the_vector_lane(&server, "こはくいろ");
    assert_eq!(breaker_metric(&server, "opened_total"), 0);
}
