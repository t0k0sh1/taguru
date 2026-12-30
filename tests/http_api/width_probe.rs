//! A provider changing vector width behind a stable model name (#133):
//! a `dimensions` setting is a request-time parameter on modern models,
//! so the same model id can legitimately answer a different width. The
//! sidecars record the width they were built with, the serve paths
//! refuse to score across a mismatch AND SAY SO — before this, resolve
//! answered `[]` with explain prescribing a floor no value could
//! satisfy, and search served an empty page whose plan claimed the
//! vector lane ran — and the next refresh detects the change, wipes,
//! and re-embeds both stores, counted on /metrics.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use crate::support::*;

/// One counter value scraped off /metrics.
fn metric(server: &Server, line_start: &str) -> u64 {
    let (status, body) = server.call("GET", "/metrics", None);
    assert_eq!(status, 200);
    let text = body.as_str().expect("metrics body is text");
    text.lines()
        .find_map(|line| {
            line.strip_prefix(line_start)
                .and_then(|rest| rest.trim().parse::<u64>().ok())
        })
        .unwrap_or_else(|| panic!("metric '{line_start}' not found in scrape"))
}

fn width_rebuilds(server: &Server, store: &str) -> u64 {
    metric(
        server,
        &format!("taguru_embedding_width_rebuilds_total{{store=\"{store}\"}}"),
    )
}

/// An embeddings stub whose vector width is adjustable at runtime:
/// every input answers with a unit vector [1, 0, ...] of the current
/// width — the states under test are width gates, not similarity
/// arithmetic.
fn spawn_width_embeddings(width: Arc<AtomicUsize>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let width = Arc::clone(&width);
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
                let request: Value =
                    serde_json::from_slice(&buffer[body_start..body_start + length]).unwrap();
                let input_len = request["input"].as_array().map_or(0, Vec::len);
                let dim = width.load(Ordering::Relaxed);
                let data: Vec<Value> = (0..input_len)
                    .map(|_| {
                        let mut vector = vec![0.0; dim];
                        vector[0] = 1.0;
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

/// The whole arc, in the order an operator lives it: sidecars built at
/// one width serve; the provider's width changes behind the same model
/// name; every serve surface names the mismatch instead of shipping
/// silent zeros; one refresh wipes, re-embeds (counted), and heals.
#[test]
fn a_width_change_is_named_on_every_surface_and_one_refresh_heals_it() {
    let width = Arc::new(AtomicUsize::new(3));
    let provider = spawn_width_embeddings(Arc::clone(&width));
    let server = Server::start_with_env(
        "width-change",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "titan-v2"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "mine", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("mine")),
        Some(json!([{"subject": "琥珀", "label": "分類", "object": "宝石", "weight": 1.0}])),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("mine")),
        Some(json!({"passages": {"docs/ore.md": "琥珀は樹脂の化石である。"}})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("mine")),
        None,
    );

    // Both tiers serve at the built width: a cue/query sharing no
    // spelling with anything stored reaches vectors alone (the stub's
    // identical unit vectors put cosine at 1.0).
    let resolved = server.ok(
        "POST",
        &format!("/contexts/{}/resolve", server.cx("mine")),
        Some(json!({"cue": "べっこう"})),
    );
    assert_eq!(resolved[0]["tier"], json!("semantic"), "{resolved}");
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("mine")),
        Some(json!({"query": "こはくいろ"})),
    );
    assert_eq!(page["hits"][0]["source_id"], json!("docs/ore.md"), "{page}");

    // The provider now answers width 4 behind the same model name.
    // Fresh cue/query strings on every call below: the cue cache must
    // not mask the change.
    width.store(4, Ordering::Relaxed);

    // Search: an empty page whose plan NAMES the mismatch — before
    // #133 it claimed `{"ran": true}` here.
    let reason = "stored vectors are 3-dimensional but the model now answers 4 \
                  (a dimensions setting changed behind its name) — they are \
                  never served, and the next refresh re-embeds";
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("mine")),
        Some(json!({"query": "とうめいなたから"})),
    );
    assert_eq!(page["hits"], json!([]), "{page}");
    assert_eq!(
        page["plan"]["contexts"][0]["lanes"]["vector"],
        json!({"ran": false, "reason": reason}),
        "{page}"
    );

    // Search explain: the same sentence, not `Ran {cosine: None}`'s
    // "no current embedding yet" misdiagnosis.
    let explained = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search/explain", server.cx("mine")),
        Some(json!({"query": "とうめいなたから", "source_id": "docs/ore.md"})),
    );
    assert_eq!(explained["vector"]["ran"], json!(false), "{explained}");
    assert_eq!(explained["vector"]["reason"], json!(reason), "{explained}");

    // Resolve folds to empty exactly like a model change (the tier is
    // best-effort by contract)…
    let resolved = server.ok(
        "POST",
        &format!("/contexts/{}/resolve", server.cx("mine")),
        Some(json!({"cue": "むかしのじゅし"})),
    );
    assert_eq!(resolved, json!([]), "{resolved}");
    // …and explain names the width, where it used to report the 0.0
    // sentinel as a measured cosine and prescribe an unreachable floor.
    let explained = server.ok(
        "POST",
        &format!("/contexts/{}/resolve/explain", server.cx("mine")),
        Some(json!({"cue": "むかしのじゅし", "expected": "琥珀"})),
    );
    assert_eq!(
        explained["verdict"],
        json!("semantic_not_run"),
        "{explained}"
    );
    assert_eq!(
        explained["semantic"]["reason"],
        json!(
            "gloss vectors are 3-dimensional but the model now answers 4 \
             (a dimensions setting changed behind its name) — awaiting re-embed"
        ),
        "{explained}"
    );
    assert!(explained["semantic"]["cosine"].is_null(), "{explained}");

    // One refresh heals both stores — and the wipes are counted, not
    // just warned about.
    assert_eq!(width_rebuilds(&server, "gloss"), 0);
    assert_eq!(width_rebuilds(&server, "passages"), 0);
    let refreshed = server.ok(
        "POST",
        &format!("/contexts/{}/embeddings/refresh", server.cx("mine")),
        None,
    );
    assert_eq!(refreshed["glosses"]["embedded"], json!(3), "{refreshed}");
    assert_eq!(refreshed["passages"]["embedded"], json!(1), "{refreshed}");
    assert_eq!(width_rebuilds(&server, "gloss"), 1);
    assert_eq!(width_rebuilds(&server, "passages"), 1);

    let resolved = server.ok(
        "POST",
        &format!("/contexts/{}/resolve", server.cx("mine")),
        Some(json!({"cue": "アンバー"})),
    );
    assert_eq!(resolved[0]["tier"], json!("semantic"), "{resolved}");
    let page = server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", server.cx("mine")),
        Some(json!({"query": "アンバーのそう"})),
    );
    assert_eq!(page["hits"][0]["source_id"], json!("docs/ore.md"), "{page}");
    assert_eq!(
        page["plan"]["contexts"][0]["lanes"]["vector"]["ran"],
        json!(true),
        "{page}"
    );
}

#[test]
fn wordings_used_before_a_width_change_reach_the_vectors_after_the_refresh() {
    let width = Arc::new(AtomicUsize::new(3));
    let provider = spawn_width_embeddings(Arc::clone(&width));
    let server = Server::start_with_env(
        "width-change-same-wording",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "titan-v2"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "mine", "description": "d"})),
    );
    let context = format!("/contexts/{}", server.cx("mine"));
    server.ok(
        "POST",
        &format!("{context}/associations"),
        Some(json!([{"subject": "琥珀", "label": "分類", "object": "宝石", "weight": 1.0}])),
    );
    server.ok(
        "POST",
        &format!("{context}/sources"),
        Some(json!({"passages": {"docs/ore.md": "琥珀は樹脂の化石である。"}})),
    );
    let wording = "こはくいろ";
    let ask =
        |surface: &str, body: Value| server.ok("POST", &format!("{context}/{surface}"), Some(body));
    let change_width_and_refresh = || {
        width.fetch_add(1, Ordering::Relaxed);
        server.ok("POST", &format!("{context}/embeddings/refresh"), None);
    };
    change_width_and_refresh();
    ask("sources/search", json!({"query": wording}));

    change_width_and_refresh();
    let page = ask("sources/search", json!({"query": wording}));
    assert_eq!(page["hits"][0]["source_id"], json!("docs/ore.md"), "{page}");

    change_width_and_refresh();
    let explained = ask(
        "sources/search/explain",
        json!({"query": wording, "source_id": "docs/ore.md"}),
    );
    assert_eq!(explained["vector"]["ran"], json!(true), "{explained}");

    change_width_and_refresh();
    let resolved = ask("resolve", json!({"cue": wording}));
    assert_eq!(resolved[0]["tier"], json!("semantic"), "{resolved}");

    change_width_and_refresh();
    let explained = ask(
        "resolve/explain",
        json!({"cue": wording, "expected": "琥珀"}),
    );
    assert_eq!(explained["semantic"]["cosine"], json!(1.0), "{explained}");
}

#[test]
fn a_paraphrase_of_a_wording_used_before_a_width_change_is_served_from_the_semantic_cache() {
    let width = Arc::new(AtomicUsize::new(3));
    let provider = spawn_width_embeddings(Arc::clone(&width));
    let server = Server::start_with_env(
        "width-change-paraphrase",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "titan-v2"),
            ("TAGURU_EMBED_PASSAGES", "1"),
            ("TAGURU_SEMANTIC_CACHE_THRESHOLD", "0.9"),
        ],
    );
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "mill", "description": "d"})),
    );
    let context = format!("/contexts/{}", server.cx("mill"));
    server.ok(
        "POST",
        &format!("{context}/sources"),
        Some(json!({"passages": {"docs/mill.md": "The mill produces fresh oysters."}})),
    );
    let refresh = || {
        server.ok("POST", &format!("{context}/embeddings/refresh"), None);
    };
    let search = |query: &str| {
        server.ok(
            "POST",
            &format!("{context}/sources/search"),
            Some(json!({ "query": query })),
        );
    };
    refresh();
    search("does the mill produce oysters");
    width.store(4, Ordering::Relaxed);
    refresh();
    search("does the mill produce oysters");

    search("are oysters produced by the mill");

    let hits = metric(&server, "taguru_semantic_cache_total{outcome=\"hit\"}");
    assert_eq!(hits, 1);
}

#[test]
fn a_cross_context_search_buys_one_query_embedding_while_every_context_awaits_a_refresh() {
    let width = Arc::new(AtomicUsize::new(3));
    let provider = spawn_width_embeddings(Arc::clone(&width));
    let env = [
        ("TAGURU_EMBED_URL", provider.as_str()),
        ("TAGURU_EMBED_MODEL", "titan-v2"),
        ("TAGURU_EMBED_PASSAGES", "1"),
        ("TAGURU_SEMANTIC_CACHE_THRESHOLD", "0.9"),
    ];
    let server = Server::start_with_env("width-change-cross", &env);
    let ids: Vec<String> = (0..8)
        .map(|at| {
            let id = server.create_context(&format!("mill-{at}"));
            server.ok(
                "POST",
                &format!("/contexts/{id}/sources"),
                Some(json!({"passages": {"docs/mill.md": "The mill produces fresh oysters."}})),
            );
            server.ok("POST", &format!("/contexts/{id}/embeddings/refresh"), None);
            id
        })
        .collect();
    let data_dir = server.stop_gracefully();
    width.store(4, Ordering::Relaxed);
    let server = Server::start_on_with_env("width-change-cross", data_dir, &env);
    let bought = || {
        metric(
            &server,
            "taguru_embedding_requests_total{operation=\"resolve\",outcome=\"ok\"}",
        )
    };

    server.ok(
        "POST",
        &format!("/contexts/{}/sources/search", ids[0]),
        Some(json!({"query": "oysters"})),
    );
    assert_eq!(bought(), 1);

    let page = server.ok(
        "POST",
        "/sources/search",
        Some(json!({"query": "oysters", "context_ids": ids})),
    );
    let searched = page["plan"]["contexts"].as_array().unwrap();
    assert_eq!(searched.len(), ids.len(), "{page}");
    for context in searched {
        assert_eq!(context["lanes"]["vector"]["ran"], json!(false), "{page}");
    }
    assert_eq!(bought(), 1);
}

#[test]
fn a_replica_reaches_the_vectors_its_writer_embedded_at_a_new_width() {
    let width = Arc::new(AtomicUsize::new(3));
    let provider = spawn_width_embeddings(Arc::clone(&width));
    let bucket = common::scratch_dir("width-change-bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let bucket_url = format!("file://{}", bucket.display());
    let env = [
        ("TAGURU_EMBED_URL", provider.as_str()),
        ("TAGURU_EMBED_MODEL", "titan-v2"),
        ("TAGURU_EMBED_PASSAGES", "1"),
        ("TAGURU_REPLICATE_URL", bucket_url.as_str()),
        ("TAGURU_REPLICATE_INTERVAL_MS", "100"),
    ];
    let writer = Server::start_with_env("width-change-writer", &env);
    let id = writer.create_context("mine");
    writer.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"docs/ore.md": "琥珀は樹脂の化石である。"}})),
    );
    let refresh = || writer.ok("POST", &format!("/contexts/{id}/embeddings/refresh"), None);
    refresh();
    let replica = Server::start_with_env(
        "width-change-replica",
        &[
            &env[..],
            &[
                ("TAGURU_REPLICA", "1"),
                ("TAGURU_WRITER_URL", "http://writer.internal:8248"),
            ],
        ]
        .concat(),
    );
    let replica_finds_it = || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            let (status, page) = replica.call(
                "POST",
                &format!("/contexts/{id}/sources/search"),
                Some(json!({"query": "こはくいろ"})),
            );
            if status == 200 && page["result"]["hits"][0]["source_id"] == json!("docs/ore.md") {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    };
    assert!(replica_finds_it());

    width.store(4, Ordering::Relaxed);
    refresh();
    let sidecar = format!("{id}.pvectors.bin");
    let written = std::fs::read(writer.data_dir.join(&sidecar)).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::fs::read(replica.data_dir.join(&sidecar)).ok().as_ref() != Some(&written) {
        assert!(std::time::Instant::now() < deadline, "the replica lags");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    assert!(replica_finds_it());
    let _ = std::fs::remove_dir_all(bucket);
}
