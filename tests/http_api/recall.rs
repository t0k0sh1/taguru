//! `POST /recall` (`cross_recall`): fan-out over several contexts at
//! once. Two untested branches from issue #627's audit: `cross_targets`'s
//! upfront existence check aborts naming the LIST-first missing
//! target when several are missing at once (`src/api/recall.rs`'s own
//! `cross_matches_names_a_target_that_does_not_exist` unit test only
//! ever names ONE missing target, via `cross_matches` called
//! directly — it never pins which one is reported when several are
//! missing, nor exercises the HTTP-level `cross_targets` check that
//! runs before `cross_matches` is ever reached), and the mid-loop
//! memory-bound pool cut (`pool.len() >= limit * 2`) still yields the
//! exact global top-`limit` even when it fires before every target has
//! been folded in.

use serde_json::json;

use crate::support::*;

/// Two canonical ids no test ever creates, distinct so a refusal that
/// names one cannot be confused with the other.
const ABSENT_A: &str = "00000000-0000-4000-8000-0000000000a1";
const ABSENT_B: &str = "00000000-0000-4000-8000-0000000000a2";

/// `cross_targets`'s own existence check (`src/api/recall.rs`) walks
/// `contexts` with `.iter().find(...)` — a plain, ordered scan, not a
/// concurrent fan-out — so when several named contexts are missing at
/// once, the refusal must always name the FIRST one by request-list
/// order, deterministically. Deleting a context sweeps it out of any
/// group's membership too (`sweep_context_from_groups`, `delete`'s own
/// doc), so a group can never durably name a member that has already
/// vanished; the ordering guarantee this pins is `contexts`'s own
/// list, not a race.
#[test]
fn cross_recall_aborts_naming_the_first_missing_context_by_list_order() {
    let server = Server::start("recall-fanout-abort");
    server.ok("POST", "/contexts", Some(json!({"name": "stays"})));
    server.ok(
        "POST",
        &format!("/contexts/{}/associations", server.cx("stays")),
        Some(json!([
            {"subject": "蔵", "label": "産地", "object": "灘", "weight": 1.0, "source_id": "a.md"}
        ])),
    );

    let (status, refused) = server.call(
        "POST",
        "/recall",
        Some(json!({"context_ids": [ABSENT_A, ABSENT_B, server.cx("stays")], "cue": "蔵"})),
    );
    assert_eq!(status, 404, "{refused}");
    assert_eq!(refused["code"], json!("no_context"), "{refused}");
    let message = refused["error"].as_str().unwrap();
    assert!(
        message.contains(ABSENT_A),
        "must name the list-first target, not the second: {message}"
    );
    assert!(
        !message.contains(ABSENT_B),
        "must not name the second target instead: {message}"
    );
}

/// The mid-loop memory-bound cut (`src/api/recall.rs`: once the
/// pooled matches reach `limit * 2`, the pool is cut down to the
/// current top-`limit` before the next target's results are even
/// folded in — a streaming top-K, not a single sort at the end).
/// `limit: 5` makes the cut fire after the second of three targets;
/// the third target's weights are deliberately the HIGHEST of all
/// three, so a correct result must show the mid-loop cut did not
/// permanently lock in the first two targets' (weaker) candidates —
/// the final page is exactly that third target's top 5, and `total`
/// still counts every match from all three, cut or not.
#[test]
fn cross_recall_mid_loop_pool_cut_still_yields_the_exact_global_top_limit() {
    let server = Server::start("recall-pool-cut");
    // r1: mid-strength, r2: weak, r3: strongest — target order is the
    // request's own `contexts` list order, not weight order.
    let waves: [(&str, &[f64]); 3] = [
        ("r1", &[10.0, 9.0, 8.0, 7.0, 6.0, 5.0]),
        ("r2", &[4.0, 3.0, 2.0, 1.0, 0.5, 0.4]),
        ("r3", &[20.0, 19.0, 18.0, 17.0, 16.0, 15.0]),
    ];
    for (name, weights) in waves {
        server.ok("POST", "/contexts", Some(json!({"name": name})));
        let ops: Vec<serde_json::Value> = weights
            .iter()
            .enumerate()
            .map(|(i, weight)| {
                json!({
                    "subject": "蔵", "label": "産地", "object": format!("{name}-o{i}"),
                    "weight": weight, "source_id": "a.md",
                })
            })
            .collect();
        server.ok(
            "POST",
            &format!("/contexts/{}/associations", server.cx(name)),
            Some(serde_json::Value::Array(ops)),
        );
    }

    let page = server.ok(
        "POST",
        "/recall",
        Some(json!({"context_ids": [server.cx("r1"), server.cx("r2"), server.cx("r3")], "cue": "蔵", "limit": 5})),
    );
    assert_eq!(page["total"], json!(18), "{page}");
    let matches = page["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 5, "{page}");
    for entry in matches {
        assert_eq!(entry["context_name"], json!("r3"), "{page}");
    }
    let weights: Vec<f64> = matches
        .iter()
        .map(|entry| entry["weight"].as_f64().unwrap())
        .collect();
    assert_eq!(weights, vec![20.0, 19.0, 18.0, 17.0, 16.0], "{page}");
}

/// `TAGURU_CROSS_SEARCH_CONCURRENCY=0` would fan out no work, so the
/// server floors it to the default and SAYS so in its log the first
/// time a cross search reads the knob — an operator who set 0 learns
/// it was not applied as written. A nonzero value is taken as given,
/// with no warning. Both runs answer the same merged page either way.
#[test]
fn cross_recall_warns_once_it_floors_a_zero_concurrency_knob() {
    for (knob, warns) in [("0", true), ("2", false)] {
        let dir = crate::support::common::scratch_dir(&format!("recall-concurrency-{knob}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("taguru.env");
        std::fs::write(&config, format!("TAGURU_CROSS_SEARCH_CONCURRENCY={knob}\n")).unwrap();
        let stderr = dir.join("stderr.log");
        let server = Server::start_with_config(
            &format!("recall-concurrency-{knob}"),
            &config,
            &stderr,
            &[("RUST_LOG", "warn")],
        );
        for name in ["k1", "k2"] {
            server.ok("POST", "/contexts", Some(json!({"name": name})));
            server.ok(
                "POST",
                &format!("/contexts/{}/associations", server.cx(name)),
                Some(json!([
                    {"subject": "蔵", "label": "産地", "object": format!("{name}-o"), "weight": 1.0, "source_id": "a.md"}
                ])),
            );
        }

        let page = server.ok(
            "POST",
            "/recall",
            Some(json!({"context_ids": [server.cx("k1"), server.cx("k2")], "cue": "蔵"})),
        );
        assert_eq!(page["total"], json!(2), "knob {knob}: {page}");

        let log = std::fs::read_to_string(&stderr).unwrap();
        assert_eq!(
            log.contains("TAGURU_CROSS_SEARCH_CONCURRENCY=0 would fan out no work; using 4"),
            warns,
            "knob {knob}: {log}"
        );
    }
}

fn paged_objects(
    server: &Server,
    path: &str,
    body: serde_json::Value,
    key: &[&str],
) -> Vec<String> {
    let mut objects = Vec::new();
    let mut after = serde_json::Value::Null;
    for _ in 0..8 {
        let mut request = body.clone();
        request["limit"] = json!(2);
        request["after"] = after;
        let page = server.ok("POST", path, Some(request));
        assert_eq!(page["total"], json!(5), "{path}: {page}");
        let matches = page["matches"].as_array().unwrap();
        let Some(last) = matches.last() else {
            break;
        };
        objects.extend(
            matches
                .iter()
                .map(|found| found["object"].as_str().unwrap().to_string()),
        );
        after = key
            .iter()
            .map(|field| (field.to_string(), last[*field].clone()))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    objects
}

/// #1292: five edges tied on a weight whose shortest decimal text has
/// seventeen digits (the mean of 0.1 and 0.7 prints as
/// 0.39999999999999997, the mean of 0.05 and 0.8 as
/// 0.42500000000000004). A cursor built from the last match, as a
/// client builds it, has to resume inside the tie on every surface
/// that pages by weight, the router included.
#[test]
fn paging_through_edges_tied_on_an_averaged_weight_returns_each_exactly_once() {
    let shard = Server::start("recall-tied-average");
    let router = Server::start_router(
        "recall-tied-average-router",
        &format!("* = {}\n", shard.base),
        &[],
    );
    let id = shard.create_context("tied");
    let expected: Vec<String> = (0..5).map(|k| format!("o{k}")).collect();
    let single = ["weight", "subject", "label", "object"];
    let cross = ["weight", "context_id", "subject", "label", "object"];

    for (low, high, subject) in [
        (0.1, 0.7, "mean-of-0.1-and-0.7"),
        (0.05, 0.8, "mean-of-0.05-and-0.8"),
    ] {
        let edges: Vec<serde_json::Value> = expected
            .iter()
            .flat_map(|object| {
                [low, high].map(|weight| {
                    json!({"subject": subject, "label": "l", "object": object, "weight": weight})
                })
            })
            .collect();
        shard.ok(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(json!(edges)),
        );

        let stored = shard.ok(
            "POST",
            &format!("/contexts/{id}/query"),
            Some(json!({"subject": subject, "limit": 1})),
        )["matches"][0]["weight"]
            .clone();
        assert_eq!(stored, json!((low + high) / 2.0));
        let routed = router.ok(
            "POST",
            "/query",
            Some(json!({"context_ids": [id], "subject": subject, "limit": 1})),
        )["matches"][0]["weight"]
            .clone();
        assert_eq!(
            routed, stored,
            "the router must hand on the weight the shard holds"
        );

        let surfaces: [(&Server, String, serde_json::Value, &[&str]); 6] = [
            (
                &shard,
                format!("/contexts/{id}/recall"),
                json!({"cue": subject}),
                &single,
            ),
            (
                &shard,
                format!("/contexts/{id}/query"),
                json!({"subject": subject}),
                &single,
            ),
            (
                &shard,
                "/recall".to_string(),
                json!({"context_ids": [id], "cue": subject}),
                &cross,
            ),
            (
                &shard,
                "/query".to_string(),
                json!({"context_ids": [id], "subject": subject}),
                &cross,
            ),
            (
                &router,
                "/recall".to_string(),
                json!({"context_ids": [id], "cue": subject}),
                &cross,
            ),
            (
                &router,
                "/query".to_string(),
                json!({"context_ids": [id], "subject": subject}),
                &cross,
            ),
        ];
        for (index, (server, path, body, key)) in surfaces.into_iter().enumerate() {
            assert_eq!(
                paged_objects(server, &path, body, key),
                expected,
                "{subject}, surface {index} ({path})"
            );
        }
    }
}
