//! The exact-match retrieval cache end to end: hits skip the search
//! path (visible on /metrics), invalidation follows exactly the
//! revision lanes each surface depends on, granted keys share entries
//! only when their grants resolve a request identically, and a
//! recreated name never serves its old incarnation's results.

use serde_json::{Value, json};

use crate::support::*;

/// One counter/gauge value scraped off /metrics. `line_start` is the
/// full name-plus-labels prefix, so `taguru_x{a="b"}` never matches
/// `taguru_x_longer{...}`.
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

fn cache_hits(server: &Server, op: &str) -> u64 {
    metric(
        server,
        &format!("taguru_retrieval_cache_total{{op=\"{op}\",outcome=\"hit\"}}"),
    )
}

fn cache_misses(server: &Server, op: &str) -> u64 {
    metric(
        server,
        &format!("taguru_retrieval_cache_total{{op=\"{op}\",outcome=\"miss\"}}"),
    )
}

fn assoc(subject: &str, label: &str, object: &str) -> Value {
    json!([{"subject": subject, "label": label, "object": object,
            "weight": 1.0, "source_id": "a.md"}])
}

/// The core loop: an identical recall answers from the cache with a
/// byte-identical page, a graph write invalidates exactly that
/// context's entries while a sibling's survive, and every page of a
/// cursor walk caches independently. `taguru_searches_total` keeps
/// counting served retrievals across hits, so dashboards read
/// continuously whichever way a response was computed.
#[test]
fn an_identical_recall_hits_the_cache_and_a_write_invalidates_only_its_context() {
    let server = Server::start("rcache-recall");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(assoc("蔵", "杜氏", "高瀬")),
    );

    let recall = |context: &str| {
        server.ok(
            "POST",
            &format!("/contexts/{}/recall", server.cx(context)),
            Some(json!({"cue": "蔵"})),
        )
    };
    let first = recall("sake");
    let second = recall("sake");
    assert_eq!(first, second, "a hit serves the identical page");
    assert_eq!(cache_misses(&server, "recall"), 1);
    assert_eq!(cache_hits(&server, "recall"), 1);
    assert_eq!(
        metric(
            &server,
            "taguru_searches_total{op=\"recall\",outcome=\"hit\"}"
        ),
        2,
        "the searches family counts served retrievals, hits included"
    );

    // A graph write moves the graph lane: the next identical recall
    // recomputes and sees the new edge.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(assoc("蔵", "創業", "1832")),
    );
    let third = recall("sake");
    assert_eq!(third["total"], 2, "the recomputed page carries the write");
    assert_eq!(cache_misses(&server, "recall"), 2);
    assert_eq!(cache_hits(&server, "recall"), 1);

    // A sibling's entries ride out the other context's writes.
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "bunko", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("bunko")),
        Some(assoc("蔵", "所蔵", "古文書")),
    );
    recall("bunko");
    recall("bunko");
    assert_eq!(cache_hits(&server, "recall"), 2);
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(assoc("蔵", "銘柄", "青嶺")),
    );
    recall("bunko");
    assert_eq!(
        cache_hits(&server, "recall"),
        3,
        "a write to sake must not invalidate bunko's entry"
    );

    // Cursor pages are ordinary key parameters: each page caches on
    // its own, and repeating a page hits it.
    let paged = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("sake")),
        Some(json!({"cue": "蔵", "limit": 1})),
    );
    let after = &paged["matches"][0];
    let page_two = json!({"cue": "蔵", "limit": 1, "after": {
        "weight": after["weight"], "subject": after["subject"],
        "label": after["label"], "object": after["object"]}});
    let first_serve = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("sake")),
        Some(page_two.clone()),
    );
    let second_serve = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("sake")),
        Some(page_two),
    );
    assert_eq!(first_serve, second_serve);
    assert_eq!(cache_hits(&server, "recall"), 4);

    assert!(
        metric(&server, "taguru_retrieval_cache_entries") > 0,
        "filled entries show on the gauge"
    );
    assert!(metric(&server, "taguru_retrieval_cache_bytes") > 0);
}

/// The per-lane contract, both directions: a passage search ignores
/// graph writes but recomputes on passage and config (floor, refresh)
/// changes — and a recall ignores config changes. The lane-contribution
/// family keeps counting per served response across hits.
#[test]
fn passage_search_and_recall_invalidate_along_their_own_lanes_only() {
    let server = Server::start("rcache-lanes");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "pass", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("pass")),
        Some(json!({"passages": {"a.md": "青嶺は端麗辛口の酒である。"}})),
    );

    let search = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/sources/search", server.cx("pass")),
            Some(json!({"query": "端麗"})),
        )
    };
    let first = search();
    let second = search();
    assert_eq!(first, second);
    assert_eq!(cache_misses(&server, "search_passages"), 1);
    assert_eq!(cache_hits(&server, "search_passages"), 1);
    assert_eq!(
        metric(
            &server,
            "taguru_passage_lane_contributions_total{lane=\"bm25_only\"}"
        ),
        2,
        "lane contributions count served hits, cached serves included"
    );

    // A graph write is invisible to the passage lanes.
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("pass")),
        Some(assoc("青嶺", "味", "端麗辛口")),
    );
    search();
    assert_eq!(
        cache_hits(&server, "search_passages"),
        2,
        "a graph write must not invalidate a passage search"
    );

    // A passage store moves the passages lane...
    server.ok(
        "POST",
        &format!("/contexts/{}/sources", server.cx("pass")),
        Some(json!({"passages": {"b.md": "端麗な味わいの純米酒。"}})),
    );
    search();
    assert_eq!(cache_misses(&server, "search_passages"), 2);
    // ...and a config change (the context's own floor) the config lane.
    server.ok(
        "PATCH",
        &format!("/contexts/{}", server.cx("pass")),
        Some(json!({"semantic_floor": 0.4})),
    );
    search();
    assert_eq!(cache_misses(&server, "search_passages"), 3);

    // The reverse direction: recall keys on (graph, passages), so a
    // config change leaves its entries standing.
    let recall = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/recall", server.cx("pass")),
            Some(json!({"cue": "青嶺"})),
        )
    };
    recall();
    recall();
    assert_eq!(cache_hits(&server, "recall"), 1);
    server.ok(
        "PATCH",
        &format!("/contexts/{}", server.cx("pass")),
        Some(json!({"semantic_floor": 0.6})),
    );
    recall();
    assert_eq!(
        cache_hits(&server, "recall"),
        2,
        "a config change must not invalidate a recall"
    );
}

/// ADR 0009 §5.2: unlike a bare config change (`PATCH .../{name}`,
/// asserted above to leave recall's entries standing — recall keys on
/// `[graph, passages]`, not `config`), a schema `PUT` additionally
/// re-mints `cache_identity`, which every op's key carries regardless
/// of lane. A schema change can alter what a FUTURE type-filtered
/// query returns, so it must invalidate every cached retrieval for the
/// context, recall included — the coarse, whole-context cost the ADR
/// accepts rather than adding a fourth revision lane.
#[test]
fn a_schema_put_invalidates_recall_unlike_a_bare_config_change() {
    let server = Server::start("rcache-schema-put");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(assoc("青嶺酒造", "杜氏", "高瀬")),
    );

    let recall = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/recall", server.cx("sake")),
            Some(json!({"cue": "青嶺"})),
        )
    };
    recall();
    recall();
    assert_eq!(cache_hits(&server, "recall"), 1);

    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(json!({
            "type": "schema",
            "mode": "off",
            "closed_labels": false,
            "types": {},
            "relations": {}
        })),
    );
    recall();
    assert_eq!(
        cache_misses(&server, "recall"),
        2,
        "a schema PUT must invalidate every cached retrieval for the context, not just \
         the config lane a bare metadata PATCH leaves alone"
    );

    // The other half of the same contract: `put_schema` skips the
    // digest/revision bump and never re-mints `cache_identity` when the
    // document is byte-identical to what is already installed, so a
    // repeated PUT must not evict the entry the miss just above cached.
    server.ok(
        "PUT",
        &format!("/contexts/{}/schema", server.cx("sake")),
        Some(json!({
            "type": "schema",
            "mode": "off",
            "closed_labels": false,
            "types": {},
            "relations": {}
        })),
    );
    recall();
    assert_eq!(
        cache_hits(&server, "recall"),
        2,
        "an identical schema PUT is a no-op and must not invalidate the cache"
    );
}

/// Scope isolation falls out of resolved-target keying: two keys whose
/// grants slice a group differently resolve different target lists and
/// never share an entry — while two keys reaching the identical
/// single-context request do share, which is safe because the
/// middleware already vetted both.
#[test]
fn granted_keys_share_entries_exactly_when_their_grants_resolve_alike() {
    let grants = format!(
        r#"{{"narrow": {{"role": "read", "contexts": ["{x}"]}},
            "wide": {{"role": "read", "contexts": ["{x}", "{y}"]}}}}"#,
        x = fixed_id("x"),
        y = fixed_id("y"),
    );
    let server = Server::start_with_env(
        "rcache-grants",
        &[
            ("TAGURU_API_TOKENS", "boss:atok,narrow:ntok,wide:wtok"),
            ("TAGURU_KEY_GRANTS", grants.as_str()),
        ],
    );
    let call = |method: &str, path: &str, body: Option<Value>, token: &str| {
        let (status, parsed) = server.call_with_token(method, path, body, Some(token));
        assert_eq!(status, 200, "{method} {path} -> {parsed}");
        parsed["result"].clone()
    };
    for context in ["x", "y"] {
        server.create_fixed_as(context, "d", Some("atok"));
        call(
            "POST",
            &format!("/contexts/{}/associations", server.cx(context)),
            Some(assoc("蔵", "在処", context)),
            "atok",
        );
    }
    call(
        "POST",
        "/groups",
        group_body(
            "g",
            Some(
                json!({"description": "", "context_ids": [server.cx("x"), server.cx("y")], "group_ids": []}),
            ),
        ),
        "atok",
    );

    let cross = json!({"group_ids": [server.gx("g")], "cue": "蔵"});
    let wide_page = call("POST", "/recall", Some(cross.clone()), "wtok");
    assert_eq!(wide_page["total"], 2, "the wide grant reaches both members");
    let narrow_page = call("POST", "/recall", Some(cross.clone()), "ntok");
    assert_eq!(
        narrow_page["total"], 1,
        "the narrow grant sees its slice of the group, never the wide key's page"
    );
    assert_eq!(
        cache_hits(&server, "recall"),
        0,
        "different resolved target lists must not share an entry"
    );
    assert_eq!(cache_misses(&server, "recall"), 2);
    call("POST", "/recall", Some(cross.clone()), "ntok");
    call("POST", "/recall", Some(cross), "wtok");
    assert_eq!(
        cache_hits(&server, "recall"),
        2,
        "each grant hits its own entry on repeat"
    );

    // Single-context requests pass the middleware's grant check before
    // the handler, so identical requests share safely across keys.
    let single = json!({"cue": "蔵"});
    call(
        "POST",
        &format!("/contexts/{}/recall", server.cx("x")),
        Some(single.clone()),
        "ntok",
    );
    call(
        "POST",
        &format!("/contexts/{}/recall", server.cx("x")),
        Some(single),
        "wtok",
    );
    assert_eq!(
        cache_hits(&server, "recall"),
        3,
        "the wide key reuses the narrow key's single-context fill"
    );
}

/// Revisions restart at zero on delete+recreate, so the counters alone
/// could collide a recreated context's key with the old incarnation's
/// entry — the per-incarnation identity in the key is what keeps the
/// old page unreachable.
#[test]
fn a_recreated_context_never_serves_the_old_incarnations_results() {
    let server = Server::start("rcache-recreate");
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "re", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("re")),
        Some(assoc("蔵", "杜氏", "高瀬")),
    );
    let recall = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/recall", server.cx("re")),
            Some(json!({"cue": "蔵"})),
        )
    };
    let cached = recall();
    recall();
    assert_eq!(cached["matches"][0]["object"], "高瀬");
    assert_eq!(cache_hits(&server, "recall"), 1);

    // Recreate and drive the graph lane back to the exact value the
    // cached entry was keyed at (one applied op → graph = 1).
    server.ok("DELETE", &format!("/contexts/{}", server.cx("re")), None);
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "re", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("re")),
        Some(assoc("蔵", "杜氏", "別人")),
    );
    let fresh = recall();
    assert_eq!(
        fresh["matches"][0]["object"], "別人",
        "colliding revisions must not resurrect the old incarnation's page"
    );
    assert_eq!(cache_hits(&server, "recall"), 1, "no further hit");
    assert_eq!(cache_misses(&server, "recall"), 2);
}

/// Compaction physically drops retracted edges from the context it
/// rebuilds, but no write accompanies it — nothing bumps the graph
/// lane. A cache entry filled just before a compact must not go on
/// answering with content compaction just removed.
#[test]
fn compaction_invalidates_cache_entries_filled_before_it() {
    let server = Server::start_with_env("rcache-compact", &[NO_FLUSH]);
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("sake")),
        Some(assoc("蔵", "廃止銘柄", "旧銘")),
    );

    let recall = || {
        server.ok(
            "POST",
            &format!("/contexts/{}/recall", server.cx("sake")),
            Some(json!({"cue": "蔵"})),
        )
    };
    let filled = recall();
    assert_eq!(
        filled["matches"][0]["object"], "旧銘",
        "the live edge is visible before retraction"
    );
    recall();
    assert_eq!(cache_hits(&server, "recall"), 1);

    // Retracting the source zeroes the edge (recall keeps serving it,
    // by contract, until compaction sheds it) and moves the graph
    // lane, so the cache recomputes and caches the zeroed-but-still-
    // present edge.
    server.ok(
        "POST",
        &format!("/contexts/{}/sources/retract", server.cx("sake")),
        Some(json!({"source_id": "a.md"})),
    );
    let retracted = recall();
    assert_eq!(retracted["matches"][0]["weight"], 0.0);
    recall();
    assert_eq!(cache_hits(&server, "recall"), 2);

    // Compaction removes the dead edge outright, with no accompanying
    // write to move the graph lane. The identical recall must not go
    // on serving the pre-compaction (cached) page.
    let outcome = server.ok(
        "POST",
        &format!("/contexts/{}/compact", server.cx("sake")),
        None,
    );
    assert_eq!(outcome["dead_edges"], 1, "{outcome}");
    let after = recall();
    assert!(
        after["matches"].as_array().unwrap().is_empty(),
        "the compacted-away edge must not still be served from cache: {after}"
    );
}

/// `TAGURU_RETRIEVAL_CACHE_BYTES=0` is the operator escape hatch:
/// every request computes fresh, and the cache families stay silent —
/// no fake misses from a cache nobody is running.
#[test]
fn a_zero_budget_disables_the_cache_and_its_counters() {
    let server = Server::start_with_env("rcache-off", &[("TAGURU_RETRIEVAL_CACHE_BYTES", "0")]);
    server.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "off", "description": "d"})),
    );
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("off")),
        Some(assoc("蔵", "杜氏", "高瀬")),
    );
    let first = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("off")),
        Some(json!({"cue": "蔵"})),
    );
    let second = server.ok(
        "POST",
        &format!("/contexts/{}/recall", server.cx("off")),
        Some(json!({"cue": "蔵"})),
    );
    assert_eq!(first, second, "disabled changes how, never what");
    assert_eq!(cache_hits(&server, "recall"), 0);
    assert_eq!(cache_misses(&server, "recall"), 0);
    assert_eq!(metric(&server, "taguru_retrieval_cache_entries"), 0);
}

/// The resolved target list is part of the key IN ORDER: the cross
/// passage merge breaks rank ties by target-list order, so the same
/// set named in a different order is a different result — and must be
/// a different entry.
#[test]
fn cross_passage_search_keys_on_target_order() {
    let server = Server::start("rcache-order");
    for context in ["cx", "cy"] {
        server.ok(
            "POST",
            "/contexts",
            Some(json!({"name": context, "description": "d"})),
        );
        server.ok(
            "POST",
            &format!("/contexts/{}/sources", server.cx(context)),
            Some(json!({"passages": {"a.md": format!("{context}の蔵は端麗な酒を醸す。")}})),
        );
    }
    let search = |names: &[&str]| {
        let ids: Vec<String> = names.iter().map(|name| server.cx(name)).collect();
        server.ok(
            "POST",
            "/sources/search",
            Some(json!({"context_ids": ids, "query": "端麗"})),
        )
    };
    search(&["cx", "cy"]);
    search(&["cx", "cy"]);
    assert_eq!(cache_hits(&server, "search_passages"), 1);
    search(&["cy", "cx"]);
    assert_eq!(
        cache_misses(&server, "search_passages"),
        2,
        "a reordered target list is a different result, so a different key"
    );
}

/// issue #621: `cross_search_passages` must tally lane contributions
/// against the MERGED, truncated page it actually serves — not
/// against each target's own pre-merge hits. Three targets each carry
/// two matching paragraphs (six candidates total), but `limit: 2`
/// means only two are ever served; counting before the merge would
/// report six here (three times the true number), and a cache hit
/// would then replay that inflated count again on every subsequent
/// hit instead of the real one.
#[test]
fn cross_passage_search_tallies_lane_hits_against_the_served_page_not_every_target() {
    let server = Server::start("rcache-lane-overcount");
    for context in ["cx", "cy", "cz"] {
        server.ok(
            "POST",
            "/contexts",
            Some(json!({"name": context, "description": "d"})),
        );
        server.ok(
            "POST",
            &format!("/contexts/{}/sources", server.cx(context)),
            Some(json!({
                "passages": {
                    "a.md": format!(
                        "{context}の一段落目は端麗である。\n\n{context}の二段落目も端麗である。"
                    ),
                },
            })),
        );
    }
    let search = || {
        server.ok(
            "POST",
            "/sources/search",
            Some(json!({"context_ids": [server.cx("cx"), server.cx("cy"), server.cx("cz")], "query": "端麗", "limit": 2})),
        )
    };

    let first = search();
    assert_eq!(
        first["hits"].as_array().unwrap().len(),
        2,
        "limit: 2 must still cap the served page — {first}"
    );
    assert_eq!(
        metric(
            &server,
            "taguru_passage_lane_contributions_total{lane=\"bm25_only\"}"
        ),
        2,
        "must count the 2 SERVED hits, not the 6 candidates the three targets \
         found before the merge truncated them"
    );

    // A cache hit must replay the same served count, not re-add the
    // (already wrong, pre-fix) pre-merge total on top.
    let second = search();
    assert_eq!(first, second);
    assert_eq!(cache_hits(&server, "search_passages"), 1);
    assert_eq!(
        metric(
            &server,
            "taguru_passage_lane_contributions_total{lane=\"bm25_only\"}"
        ),
        4,
        "one fresh serve (2) plus one cache-hit replay (2), never 6+6"
    );
}

/// A cross-context response must never be cached when ANY target's
/// semantic lane hit a transient embedding failure — `embedding_failed`
/// is accumulated with OR across every target in the merge loop, so
/// one degraded target already vetoes the whole merged response's
/// cache key (mirrors the single-context handler's own fill-must-not-
/// pin rule, #602 item 2). Both targets fail identically here (one
/// broken provider), which is enough: an AND-accumulation regression
/// would leave the flag `false` from the very first target onward and
/// let the response get cached, so the second identical call would
/// wrongly register as a cache HIT instead of a fresh miss.
#[test]
fn cross_passage_search_never_caches_a_response_degraded_by_embedding_failure() {
    let server = Server::start_with_env(
        "rcache-embed-degrade",
        &[
            ("TAGURU_EMBED_URL", "http://127.0.0.1:9/v1/embeddings"),
            ("TAGURU_EMBED_MODEL", "unreachable-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    for context in ["cx", "cy"] {
        server.ok(
            "POST",
            "/contexts",
            Some(json!({"name": context, "description": "d"})),
        );
        server.ok(
            "POST",
            &format!("/contexts/{}/sources", server.cx(context)),
            Some(json!({"passages": {"a.md": format!("{context}の蔵は端麗な酒を醸す。")}})),
        );
    }
    let search = || {
        server.ok(
            "POST",
            "/sources/search",
            Some(json!({"context_ids": [server.cx("cx"), server.cx("cy")], "query": "端麗"})),
        )
    };
    let first = search();
    assert!(
        !first["hits"].as_array().unwrap().is_empty(),
        "BM25 must still answer despite the degraded semantic lane: {first}"
    );
    search();
    assert_eq!(
        cache_hits(&server, "search_passages"),
        0,
        "a degraded fill must never be pinned into the retrieval cache"
    );
    assert_eq!(cache_misses(&server, "search_passages"), 2);
}

fn vector_floor(page: &Value) -> f64 {
    page["plan"]["contexts"][0]["lanes"]["vector"]["floor"]
        .as_f64()
        .unwrap_or_else(|| panic!("the vector lane must have run: {page}"))
}

fn assert_an_out_of_range_floor_answers_only_its_own_request(
    server: &Server,
    path: &str,
    request: Value,
) {
    let search = |floor: Option<f64>| {
        let mut body = request.clone();
        if let Some(floor) = floor {
            body["semantic_floor"] = json!(floor);
        }
        server.ok("POST", path, Some(body))
    };

    let above = search(Some(1e39));
    assert_eq!(vector_floor(&above), 1.0, "{path}: {above}");
    assert!(above["hits"].as_array().unwrap().is_empty(), "{above}");

    let plain = search(None);
    assert!(
        (vector_floor(&plain) - 0.2).abs() < 1e-6,
        "{path}: a search without a floor runs under the stored one: {plain}"
    );
    assert!(!plain["hits"].as_array().unwrap().is_empty(), "{plain}");

    let below = search(Some(-1e39));
    assert_eq!(vector_floor(&below), 0.0, "{path}: {below}");
}

/// A `semantic_floor` too large for `f32` is clamped like any other
/// out-of-range floor, and its page is never served to a search that
/// names no floor (#1289).
#[test]
fn an_out_of_range_semantic_floor_never_answers_a_search_without_one() {
    let provider = crate::passages::spawn_fruity_embeddings();
    let server = Server::start_with_env(
        "rcache-extreme-floor",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    let passage = "りんごは真っ赤に実った。";
    let source = server.create_context("fruit");
    let artifact = communities_artifact_id(&source);
    server.create_with_id(&artifact, json!({"name": "fruit::communities"}));
    let manifest = json!({
        "type": "communities_manifest",
        "algorithm": "louvain-cc/1",
        "source_context_id": source,
        "revision": server.ok("GET", &format!("/contexts/{source}"), None)["revision"],
        "levels": 1,
        "communities": [
            {"id": "L0-0", "level": 0, "fingerprint": "00aa00aa00aa00aa", "concept_count": 2},
        ],
    });
    for (id, passages) in [
        (&source, json!({"docs/apple.md": passage})),
        (
            &artifact,
            json!({"community:L0-0": passage, "communities:manifest": manifest.to_string()}),
        ),
    ] {
        server.ok(
            "PATCH",
            &format!("/contexts/{id}"),
            Some(json!({"semantic_floor": 0.2})),
        );
        server.ok(
            "POST",
            &format!("/contexts/{id}/sources"),
            Some(json!({"passages": passages})),
        );
        server.ok("POST", &format!("/contexts/{id}/embeddings/refresh"), None);
    }

    for (path, request) in [
        (
            format!("/contexts/{source}/sources/search"),
            json!({"query": "みかん"}),
        ),
        (
            "/sources/search".to_string(),
            json!({"query": "みかん", "context_ids": [source]}),
        ),
        (
            format!("/contexts/{source}/communities/search"),
            json!({"query": "みかん"}),
        ),
    ] {
        assert_an_out_of_range_floor_answers_only_its_own_request(&server, &path, request);
    }
}
