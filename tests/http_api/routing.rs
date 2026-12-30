//! `taguru router` (issue #130): the stateless scatter-gather router.
//! The load-bearing property is EQUIVALENCE — the router over split
//! shards must answer what one instance holding the same contexts
//! answers, for every multi-context verb, merges and cursors and
//! groups and refusals alike — so the core test drives an identical
//! corpus into both topologies through their own front doors and
//! diffs the JSON, with only latency stamps and usage timestamps
//! normalized. The second test covers what has no single-instance
//! analog: a shard dying mid-fleet (labeled partials, pass-through
//! refusals, recovery), and bearer auth passing through untouched.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::support::*;

/// The ids `seed`'s stream gives its three contexts — fixed, so the
/// single instance and the sharded fleet carry the same ones.
const SAKE_ID: &str = "cef2e28b-43f0-4b6c-8201-abab0785399f";
const GLOSSARY_ID: &str = "3f5dcb46-d438-4c49-bd38-6708b01a8d0a";
const BREWERIES_ID: &str = "96ba89e7-84ee-4b65-b772-bdf9ae741e0d";
/// The seeded `group` ids — fixed, so the single instance and the
/// router hold each `group` under the same id (#996).
const JP_ID: &str = "00000000-0000-4000-9000-6a7000000000";
const ALL_ID: &str = "00000000-0000-4000-9000-616c6c000000";
/// Canonical ids no test creates, distinct from each other.
const ABSENT_A: &str = "00000000-0000-4000-8000-0000000000a1";
const ABSENT_B: &str = "00000000-0000-4000-8000-0000000000a2";

/// Fields legitimately different between two servers answering the
/// same question: the latency stamp, the directory's usage timestamps
/// (unix seconds — two runs may straddle a tick), and residency
/// (`loaded` is scheduling truth, not data truth).
fn normalized(value: &Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for key in ["time", "last_read_epoch", "last_write_epoch"] {
                    if map.contains_key(key) {
                        map.insert(key.to_string(), json!(0));
                    }
                }
                if map.contains_key("loaded") {
                    map.insert("loaded".to_string(), json!(false));
                }
                // A group's change token is topology-specific BY
                // DESIGN: each shard hashes the members it holds and
                // the router folds the shard tokens, so the VALUE
                // cannot equal the single instance's (it is already
                // scope-specific on one instance, too). The FIELD must
                // still exist on both sides — canonicalize the value,
                // never remove the key.
                if map.contains_key("fingerprint") {
                    map.insert("fingerprint".to_string(), json!("…"));
                }
                // Context ids are minted per data directory (#964), so
                // the single instance and the fleet can never agree on
                // them — canonicalize UUID-shaped ids, keep the field.
                if let Some(id) = map.get("id").and_then(Value::as_str)
                    && id.len() == 36
                    && id.as_bytes()[8] == b'-'
                {
                    map.insert("id".to_string(), json!("<uuid>"));
                }
                // An error message quoting an id-addressed path (the
                // unknown-path 404) diverges the same way: mask every
                // UUID-shaped run — 36 bytes, hyphens at the fixed
                // offsets, hex elsewhere. Ids are ASCII, so a byte
                // scan can't split a multi-byte char mid-mask.
                if let Some(error) = map.get("error").and_then(Value::as_str) {
                    let bytes = error.as_bytes();
                    let mut out = String::new();
                    let mut index = 0;
                    while index < bytes.len() {
                        let uuid_shaped = index + 36 <= bytes.len()
                            && bytes[index..index + 36]
                                .iter()
                                .enumerate()
                                .all(|(offset, byte)| match offset {
                                    8 | 13 | 18 | 23 => *byte == b'-',
                                    _ => byte.is_ascii_hexdigit(),
                                });
                        if uuid_shaped {
                            out.push_str("<uuid>");
                            index += 36;
                        } else {
                            // Copy the full char, not just one byte.
                            let rest = &error[index..];
                            let ch = rest.chars().next().expect("in-bounds index");
                            out.push(ch);
                            index += ch.len_utf8();
                        }
                    }
                    map.insert("error".to_string(), json!(out));
                }
                for (_, child) in map.iter_mut() {
                    walk(child);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    let mut copy = value.clone();
    walk(&mut copy);
    copy
}

/// One identical corpus, driven through whatever front door `server`
/// is — the single instance directly, the sharded fleet through its
/// router — so the two sides cannot drift by construction. Exercises
/// the router's own write paths while it seeds: proxied creates and
/// passage stores, a multi-batch import whose batches alternate
/// shards, and group writes that need member projection.
fn seed(server: &Server) {
    // The contexts are created by the stream's own create blocks, under
    // fixed ids: the header names a context by id (#965), and the
    // create block's NAME is what the router's route map places on a
    // shard. The same ids on both topologies keep every response
    // comparable without canonicalizing them.
    // sake and breweries live on shard A, glossary on shard B (see the
    // fleet's map) — this stream's batches run A, B, A, so the router
    // must split it into three chunks and reassemble the outcomes in
    // stream order. The weights are chosen to exercise the merge: a
    // |weight| tie across contexts (2.0), an identical triple in two
    // contexts (共通/例/概念 — the cursor's `context` field is what
    // keeps them apart), and a negative weight whose magnitude tops
    // the ranking.
    // The passages ride the stream with a FIXED stored_at (which
    // import preserves, #167) rather than a later HTTP store: the
    // single instance and the router are seeded at different moments,
    // and a store-time stamp straddling a second boundary would make
    // the byte-for-byte export equivalence below flake. doc-a is
    // tagged, so the filtered cross search can prove the router
    // forwards the filter through its scatter-gather re-serialization;
    // both texts share 麹 for the rank-interleaved passage merge.
    let stream = concat!(
        "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"doc-a\", \"create\": {\"name\": \"sake\", \"description\": \"銘柄と蔵元の知識\"}}\n",
        "{\"passage\": \"麹と水で仕込む。\\n\\n辛口の酒は麹の使い方で決まる。\", \
          \"stored_at\": 1700000000, \"tags\": [\"仕込み\"]}\n",
        "{\"subject\": \"青嶺\", \"label\": \"銘柄である\", \"object\": \"酒\", \"weight\": 2.0}\n",
        "{\"subject\": \"辛口\", \"label\": \"特徴\", \"object\": \"酒\", \"weight\": 1.0}\n",
        "{\"subject\": \"共通\", \"label\": \"例\", \"object\": \"概念\", \"weight\": 0.5}\n",
        "{\"type\": \"source\", \"context_id\": \"3f5dcb46-d438-4c49-bd38-6708b01a8d0a\", \"id\": \"doc-b\", \"create\": {\"name\": \"glossary\", \"description\": \"酒の用語集\"}}\n",
        "{\"passage\": \"麹（こうじ）は蒸した米に麹菌を生やしたもの。\", \"stored_at\": 1700000001}\n",
        "{\"subject\": \"辛口\", \"label\": \"意味する\", \"object\": \"甘くない\", \"weight\": 2.0}\n",
        "{\"subject\": \"共通\", \"label\": \"例\", \"object\": \"概念\", \"weight\": 0.5}\n",
        "{\"type\": \"source\", \"context_id\": \"96ba89e7-84ee-4b65-b772-bdf9ae741e0d\", \"id\": \"doc-c\", \"create\": {\"name\": \"breweries\", \"description\": \"蔵元の台帳\"}}\n",
        "{\"subject\": \"青嶺酒造\", \"label\": \"造る\", \"object\": \"青嶺\", \"weight\": -2.5}\n",
        // A schema record (ADR 0009 §13, #384): sake lives on shard A —
        // this proves the router's OWN routing table for schema
        // records (never broadcast, unlike groups) sends it to the
        // right shard rather than reusing whatever shard a nearby
        // batch chunk happened to land on.
        "{\"type\": \"schema\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"mode\": \"warn\", \
          \"closed_labels\": false, \"types\": {}, \"relations\": {}}\n",
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6a7000000000\", \"name\": \"jp\", \"description\": \"日本酒\", \"context_ids\": [\"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"3f5dcb46-d438-4c49-bd38-6708b01a8d0a\"]}\n",
    );
    let (status, outcome) = post_import(server, stream, None);
    assert_eq!(status, 200, "{outcome}");
    assert_eq!(
        outcome["result"]["schemas"][0]["context_id"],
        json!("cef2e28b-43f0-4b6c-8201-abab0785399f"),
        "the router's own schema-routing table must land the record and report it: {outcome}"
    );
    // A nested group whose direct member and child live on different
    // shards: `context_ids` needs projection, `group_ids` broadcasts
    // whole. Both front doors take the same ids, so their answers
    // compare as they are.
    server.ok(
        "POST",
        "/groups",
        Some(
            json!({"id": ALL_ID, "name": "all", "description": "全部", "context_ids": [BREWERIES_ID], "group_ids": [JP_ID]}),
        ),
    );
}

/// `/groups/{id}{suffix}` for the `group` named `name` on each front
/// door — ids are minted per fleet (#995), so the single instance and
/// the router spell the same `group` differently.
fn group_paths(single: &Server, router: &Server, name: &str, suffix: &str) -> (String, String) {
    (
        format!("/groups/{}{suffix}", single.gx(name)),
        format!("/groups/{}{suffix}", router.gx_http(name)),
    )
}

/// Runs one request against both front doors and asserts the answers
/// are identical after normalization. Returns the router's parsed
/// body for follow-up assertions.
fn assert_equivalent(
    single: &Server,
    router: &Server,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Value {
    assert_equivalent_at(single, router, method, path, path, body)
}

/// [`assert_equivalent`] for id-addressed paths, which spell the same
/// context differently per front door (#964: ids are minted per data
/// directory) — everything else identical.
fn assert_equivalent_at(
    single: &Server,
    router: &Server,
    method: &str,
    single_path: &str,
    router_path: &str,
    body: Option<Value>,
) -> Value {
    let path = router_path;
    let (single_status, single_body) = single.call(method, single_path, body.clone());
    let (router_status, router_body) = router.call(method, router_path, body);
    assert_eq!(
        single_status, router_status,
        "{method} {path}: status diverged — single {single_body} vs router {router_body}"
    );
    assert_eq!(
        normalized(&single_body),
        normalized(&router_body),
        "{method} {path}: bodies diverged"
    );
    router_body
}

/// The acceptance test: a three-context corpus, once on a single
/// instance and once split across two shards behind the router, must
/// answer every multi-context verb identically — including the paged
/// resume, whose cursor is anchored on the last match itself and so
/// forwards to every shard verbatim.
#[test]
fn the_router_over_split_shards_answers_exactly_like_one_instance() {
    let single = Server::start("router-eq-single");
    let shard_a = Server::start("router-eq-shard-a");
    let shard_b = Server::start("router-eq-shard-b");
    let router = Server::start_router(
        "router-eq",
        &format!(
            "sake = {}\nbreweries = {}\nglossary = {}\n",
            shard_a.base, shard_a.base, shard_b.base
        ),
        &[],
    );

    seed(&single);
    seed(&router);

    // The schema record's own routing (ADR 0009 §13, #384): the
    // router sent it to shard A alone (never broadcast, unlike
    // groups) — content served back through GET must still match the
    // single instance exactly.
    assert_equivalent_at(
        &single,
        &router,
        "GET",
        &format!("/contexts/{}/schema", single.cx("sake")),
        &format!("/contexts/{}/schema", router.cx_http("sake")),
        None,
    );

    // The seeding itself already proved the import split: now the
    // responses. Cross recall with contexts, with groups (nested),
    // and mixed.
    for body in [
        json!({"context_ids": [SAKE_ID, BREWERIES_ID, GLOSSARY_ID], "cue": "青嶺"}),
        json!({"group_ids": [ALL_ID], "cue": "辛口"}),
        json!({"context_ids": [BREWERIES_ID], "group_ids": [JP_ID], "cue": "青嶺"}),
    ] {
        let answer = assert_equivalent(&single, &router, "POST", "/recall", Some(body));
        assert!(
            answer["result"]["total"].as_u64().unwrap_or(0) > 0,
            "an equivalence over empty results proves nothing: {answer}"
        );
    }

    // Cross query, paged: 4 known matches (glossary 2.0 → sake 1.0 →
    // the 0.5 tie broken by context name), cut at 2, resumed with a
    // cursor built from the last match exactly as a client builds it.
    let page_body = json!({"group_ids": [ALL_ID], "subject": ["共通", "辛口"], "limit": 2});
    let page1 = assert_equivalent(&single, &router, "POST", "/query", Some(page_body));
    let matches = page1["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2, "{page1}");
    let last = &matches[1];
    let after = json!({
        "weight": last["weight"],
        "context_id": last["context_id"],
        "subject": last["subject"],
        "label": last["label"],
        "object": last["object"],
    });
    let page2 = assert_equivalent(
        &single,
        &router,
        "POST",
        "/query",
        Some(
            json!({"group_ids": [ALL_ID], "subject": ["共通", "辛口"], "limit": 2, "after": after}),
        ),
    );
    let matches = page2["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2, "{page2}");
    // The identical-triple pair survives paging because the cursor
    // carries `context`: both 0.5 matches arrive, each tagged.
    assert!(
        matches
            .iter()
            .all(|hit| hit["subject"] == "共通" && hit["weight"] == 0.5),
        "{page2}"
    );

    // The passage merge: per-context rank interleaving, scores
    // per-context, both shard splits and the group path.
    for body in [
        json!({"context_ids": [SAKE_ID, GLOSSARY_ID, BREWERIES_ID], "query": "麹"}),
        json!({"group_ids": [ALL_ID], "query": "麹", "limit": 2}),
    ] {
        let answer = assert_equivalent(&single, &router, "POST", "/sources/search", Some(body));
        assert!(
            !answer["result"]["hits"].as_array().unwrap().is_empty(),
            "{answer}"
        );
        assert!(
            !answer["result"]["plan"]["contexts"]
                .as_array()
                .unwrap()
                .is_empty(),
            "the merged plan must match the single instance's byte for byte: {answer}"
        );
    }

    // The source filter (#167) rides the router's own scatter-gather
    // re-serialization: only the tagged shard answers, and each
    // target's plan carries its eligibility counts — identically to
    // the single instance.
    let filtered = assert_equivalent(
        &single,
        &router,
        "POST",
        "/sources/search",
        Some(
            json!({"context_ids": [SAKE_ID, GLOSSARY_ID], "query": "麹の使い方", "tags": ["仕込み"]}),
        ),
    );
    let hits = filtered["result"]["hits"].as_array().unwrap();
    assert!(
        !hits.is_empty() && hits.iter().all(|hit| hit["context_name"] == "sake"),
        "only the tagged source's context may answer through the router: {filtered}"
    );
    assert_eq!(
        filtered["result"]["plan"]["contexts"][1]["filter"],
        json!({"eligible_sources": 0, "total_sources": 1}),
        "the untagged target reports an empty eligible set: {filtered}"
    );

    // The directories and the group surfaces: unions must equal the
    // single instance's own rows.
    assert_equivalent(&single, &router, "GET", "/contexts", None);
    assert_equivalent(&single, &router, "GET", "/groups", None);
    // `limit=0` is a legitimate keyset query and must floor to a
    // one-row page on both sides (`clamp_page`) — an empty page reads
    // as end-of-collection to the SDK iterators.
    let floored = assert_equivalent(&single, &router, "GET", "/contexts?limit=0", None);
    assert!(
        !floored["result"]["contexts"].as_array().unwrap().is_empty(),
        "{floored}"
    );
    let floored = assert_equivalent(&single, &router, "GET", "/groups?limit=0", None);
    assert!(
        !floored["result"]["groups"].as_array().unwrap().is_empty(),
        "{floored}"
    );
    let (single_jp, router_jp) = group_paths(&single, &router, "jp", "");
    assert_equivalent_at(&single, &router, "GET", &single_jp, &router_jp, None);
    let (single_all, router_all) = group_paths(&single, &router, "all", "");
    assert_equivalent_at(&single, &router, "GET", &single_all, &router_all, None);
    // Every shard holds the router's groups under the router's ids.
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.gx("jp"), router.gx_http("jp"));
        assert_eq!(shard.gx("all"), router.gx_http("all"));
    }
    // The export record: the router unions per-shard projections back
    // into the one line the single instance renders.
    let (single_export_path, router_export_path) = group_paths(&single, &router, "jp", "/export");
    let (single_status, single_export) = single.call("GET", &single_export_path, None);
    let (router_status, router_export) = router.call("GET", &router_export_path, None);
    assert_eq!(single_status, 200);
    assert_eq!(router_status, 200);
    assert_eq!(single_export, router_export, "the exported record diverged");

    // The router's folded fingerprint honors the same contract as a
    // shard's own (its VALUE is topology-specific — see `normalized` —
    // but a member write on either shard must still move it). Mirror
    // the write into the single instance so the corpora stay equal for
    // the assertions below.
    let fingerprint_before = router.ok("GET", &router_jp, None)["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    let member_write =
        json!([{"subject": "甘口", "label": "意味する", "object": "甘い", "weight": 1.0}]);
    router.ok(
        "POST",
        &format!("/contexts/{}/associations", router.cx_http("glossary")),
        Some(member_write.clone()),
    );
    single.ok(
        "POST",
        &format!("/contexts/{}/associations", single.cx("glossary")),
        Some(member_write),
    );
    let fingerprint_after = router.ok("GET", &router_jp, None)["fingerprint"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        fingerprint_before, fingerprint_after,
        "a member write on a shard must move the router's folded token"
    );

    // Group deltas through the router: remove one member (a
    // projection-touching PATCH), compare the returned row, put it
    // back, compare again.
    assert_equivalent_at(
        &single,
        &router,
        "PATCH",
        &single_jp,
        &router_jp,
        Some(json!({"remove_context_ids": [GLOSSARY_ID]})),
    );
    assert_equivalent_at(
        &single,
        &router,
        "PATCH",
        &single_jp,
        &router_jp,
        Some(json!({"add_context_ids": [GLOSSARY_ID]})),
    );
    // Removals are an idempotent set difference on a single instance —
    // never existence-checked — so a name no shard places must not be
    // refused by the router's projection either.
    assert_equivalent_at(
        &single,
        &router,
        "PATCH",
        &single_jp,
        &router_jp,
        Some(json!({"remove_context_ids": [GHOST_ID]})),
    );
    // ADDITIONS keep the existence check — `project_body`'s refusal
    // for an unplaced member must be the shard's own nonexistent-member
    // answer, byte for byte, and leave the group unchanged.
    assert_equivalent_at(
        &single,
        &router,
        "PATCH",
        &single_jp,
        &router_jp,
        Some(json!({"add_context_ids": [GHOST_ID]})),
    );
    assert_equivalent_at(&single, &router, "GET", &single_jp, &router_jp, None);

    // Refusals: naming nothing, an unknown context (first in list
    // order), an unknown group — same code, same message, same status.
    assert_equivalent(
        &single,
        &router,
        "POST",
        "/recall",
        Some(json!({"cue": "x"})),
    );
    assert_equivalent(
        &single,
        &router,
        "POST",
        "/recall",
        Some(json!({"context_ids": [SAKE_ID, ABSENT_A, ABSENT_B], "cue": "x"})),
    );
    assert_equivalent(
        &single,
        &router,
        "POST",
        "/query",
        Some(json!({"group_ids": ["00000000-0000-4000-9000-6e6f67726f75"], "subject": "x"})),
    );

    // Per-context verbs proxy byte-for-byte — a routed read and a
    // routed refusal (unknown subpath falls through to the shard's
    // own 404 shape).
    let single_sake = single.cx("sake");
    let router_sake = router.cx_http("sake");
    assert_equivalent_at(
        &single,
        &router,
        "POST",
        &format!("/contexts/{single_sake}/recall"),
        &format!("/contexts/{router_sake}/recall"),
        Some(json!({"cue": "青嶺"})),
    );
    assert_equivalent_at(
        &single,
        &router,
        "GET",
        &format!("/contexts/{single_sake}/export"),
        &format!("/contexts/{router_sake}/export"),
        None,
    );
    assert_equivalent_at(
        &single,
        &router,
        "POST",
        &format!("/contexts/{single_sake}/unknown-verb"),
        &format!("/contexts/{router_sake}/unknown-verb"),
        None,
    );

    // The MCP transport over the router: the same tool call answers
    // the same content (the tool text is the response JSON — parse it
    // and normalize the latency stamp inside).
    let single_tool = single.call_tool(
        1,
        "recall",
        json!({"context_ids": [SAKE_ID, GLOSSARY_ID], "cue": "辛口"}),
    );
    let router_tool = router.call_tool(
        1,
        "recall",
        json!({"context_ids": [SAKE_ID, GLOSSARY_ID], "cue": "辛口"}),
    );
    assert_eq!(single_tool["isError"], router_tool["isError"]);
    let parse = |tool: &Value| -> Value {
        serde_json::from_str(tool["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(
        normalized(&parse(&single_tool)),
        normalized(&parse(&router_tool)),
        "the MCP recall tool diverged between the router and the single instance"
    );
    // `initialize` hands out the shard's own manual — fetched through
    // the router, it must be the same text a shard serves directly.
    let initialize = json!({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": {}});
    let (_, single_init) = single.call("POST", "/mcp", Some(initialize.clone()));
    let (_, router_init) = router.call("POST", "/mcp", Some(initialize));
    assert_eq!(
        single_init["result"]["instructions"], router_init["result"]["instructions"],
        "the router's initialize must hand out the shards' manual"
    );

    // Deleting a context through the router routes to its shard and
    // the directory merge reflects it — writes are first-class, not a
    // replica-style refusal.
    assert_equivalent_at(
        &single,
        &router,
        "DELETE",
        &format!("/contexts/{}", single.cx("breweries")),
        &format!("/contexts/{}", router.cx_http("breweries")),
        None,
    );
    assert_equivalent(&single, &router, "GET", "/contexts", None);
}

/// What has no single-instance analog: one shard of the fleet dies.
/// Fan-out reads degrade to labeled partials (`unreached` names the
/// shard, its direct contexts, and the transport error), routed verbs
/// and group surfaces refuse crisply with `shard_unreachable`, and the
/// fleet heals the moment the shard is back. Bearer auth passes
/// through the router untouched: the shards' keyring answers, the
/// router holds none.
#[test]
fn a_dead_shard_yields_labeled_partials_and_auth_passes_through() {
    // Two keys on every shard: one with no grant entry for the test's
    // own driving, and one granted `sake` only — the scoped-import case
    // below needs it.
    let grants = format!(
        r#"{{"limited": {{"role": "write", "contexts": ["{}"]}}}}"#,
        fixed_id("sake")
    );
    let keyed = &[
        ("TAGURU_API_TOKENS", "ops:sesame,limited:hush"),
        ("TAGURU_KEY_GRANTS", grants.as_str()),
    ][..];
    let shard_a = Server::start_with_env("router-down-a", keyed);
    let shard_b = Server::start_with_env("router-down-b", keyed);
    let router = Server::start_router(
        "router-down",
        &format!("sake = {}\nglossary = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let token = Some("sesame");

    for (name, shard) in [("sake", &shard_a), ("glossary", &shard_b)] {
        // Created under a fixed id (through the router, which places the
        // header by `create.name`), so the shards' grant can name it.
        let header = json!({
            "type": "source", "context_id": fixed_id(name), "id": "seed:create",
            "create": {"name": name},
        });
        let (status, body) = post_import(&router, &format!("{header}\n"), token);
        assert_eq!(status, 200, "{body}");
        let (status, body) = router.call_with_token(
            "POST",
            &format!("/contexts/{}/associations", shard.cx(name)),
            Some(json!([{"subject": "麹", "label": "関わる", "object": name,
                         "weight": 1.0, "source_id": "s"}])),
            token,
        );
        assert_eq!(status, 200, "{body}");
    }
    let sake_id = shard_a.cx("sake");
    let glossary_id = shard_b.cx("glossary");

    // Auth is the shards': no token → their 401 passes through the
    // router verbatim, fan-out and proxy alike.
    let (status, body) = router.call(
        "POST",
        &format!("/contexts/{sake_id}/recall"),
        Some(json!({"cue": "麹"})),
    );
    assert_eq!(status, 401, "{body}");
    let (status, body) = router.call(
        "POST",
        "/recall",
        Some(json!({"context_ids": [sake_id, glossary_id], "cue": "麹"})),
    );
    assert_eq!(status, 401, "{body}");

    // Healthy fleet: full fan-out, no unreached field at all.
    let (status, body) = router.call_with_token(
        "POST",
        "/recall",
        Some(json!({"context_ids": [sake_id, glossary_id], "cue": "麹"})),
        token,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["total"], 2, "{body}");
    assert!(body.get("unreached").is_none(), "{body}");

    // A context-scoped key whose stream carries an out-of-grant GROUP record:
    // a single instance scope-checks the record's closure before
    // anything applies and answers 403 with nothing landed. The
    // router's preflight must keep that — the in-grant batch ahead of
    // the record must NOT have been applied when the refusal comes
    // back from the group projection on another shard.
    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": \"{sake_id}\", \"id\": \"scoped-doc\"}}\n\
         {{\"subject\": \"密造\", \"label\": \"は\", \"object\": \"だめ\", \"weight\": 1.0}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-6f7665727265\", \"name\": \"overreach\", \"context_ids\": [\"{sake_id}\", \"{glossary_id}\"]}}\n",
    );
    let (status, body) = post_import(&router, &stream, Some("hush"));
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden", "{body}");
    let (status, body) = router.call_with_token(
        "POST",
        &format!("/contexts/{sake_id}/query"),
        Some(json!({"subject": "密造"})),
        token,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["total"], 0,
        "the refused stream's batch must not have landed: {body}"
    );

    let shard_b_base = shard_b.base.clone();
    let glossary_dir = shard_b.stop_hard();

    // The fan-out degrades to a labeled partial: shard A's matches
    // arrive, the envelope names what could not be asked.
    let (status, body) = router.call_with_token(
        "POST",
        "/recall",
        Some(json!({"context_ids": [sake_id, glossary_id], "cue": "麹"})),
        token,
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["total"], 1, "{body}");
    let unreached = body["unreached"]
        .as_array()
        .expect("unreached must be labeled");
    assert_eq!(unreached.len(), 1, "{body}");
    assert_eq!(unreached[0]["context_ids"], json!([glossary_id]), "{body}");
    assert!(
        unreached[0]["shard"]
            .as_str()
            .unwrap()
            .starts_with("http://"),
        "{body}"
    );

    // A routed verb aimed at the dead shard refuses crisply, naming
    // the shard and the context — retryable by design, never a hang.
    let (status, body) = router.call_with_token(
        "POST",
        &format!("/contexts/{glossary_id}/recall"),
        Some(json!({"cue": "麹"})),
        token,
    );
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains(&glossary_id),
        "{body}"
    );

    // Group surfaces never serve a partial union — a thinned member
    // list would look complete.
    let (status, body) = router.call_with_token("GET", "/groups", None, token);
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");

    // The directory stays useful: shard A's rows plus the label.
    let (status, body) = router.call_with_token("GET", "/contexts", None, token);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["total"], 1, "{body}");
    assert_eq!(
        body["unreached"].as_array().map(Vec::len),
        Some(1),
        "{body}"
    );

    // The shard comes back on its own directory AND its own address —
    // the map names that address, so healing means returning to it.
    // The fleet heals with no router restart; the first calls may
    // still land on the router's stale pooled connections, so poll
    // briefly instead of asserting the very first answer.
    let shard_b_addr = shard_b_base.trim_start_matches("http://").to_string();
    let mut env = vec![("TAGURU_ADDR", shard_b_addr.as_str())];
    env.extend_from_slice(keyed);
    let _shard_b = Server::start_on_with_env("router-down-b2", glossary_dir, &env);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let (status, body) = router.call_with_token(
            "POST",
            "/recall",
            Some(json!({"context_ids": [sake_id, glossary_id], "cue": "麹"})),
            token,
        );
        if status == 200 && body["result"]["total"] == 2 && body.get("unreached").is_none() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the fleet never healed after the shard returned: {status} {body}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The router answers its own `/health` locally rather than proxying
/// to a shard (ADR 0002 §10) — its `version` names the router binary
/// itself, beside the existing `router`/`shards` fields.
#[test]
fn the_router_health_names_its_own_version() {
    let shard = Server::start("router-health-shard");
    let router = Server::start_router("router-health", &format!("sake = {}\n", shard.base), &[]);

    let (status, body) = router.call("GET", "/health", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], json!("ok"), "{body}");
    assert_eq!(body["router"], json!(true), "{body}");
    assert_eq!(body["shards"], json!(1), "{body}");
    assert_eq!(body["version"], json!(env!("CARGO_PKG_VERSION")), "{body}");
}

/// Issue #248 item 9: `route` is a deprecated alias for `router`, not
/// just a `--help` synonym — it must dispatch into the exact same
/// running router, answering `/health` identically.
#[test]
fn the_route_alias_dispatches_into_a_real_router_identically_to_router() {
    let shard = Server::start("route-alias-shard");
    let router = Server::start_router_via(
        "route-alias",
        &format!("sake = {}\n", shard.base),
        &[],
        "route",
    );

    let (status, body) = router.call("GET", "/health", None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], json!("ok"), "{body}");
    assert_eq!(body["router"], json!(true), "{body}");
    assert_eq!(body["shards"], json!(1), "{body}");
}

/// `result.schemas` must answer in STREAM order, not shard-number
/// order — `RouteMap` numbers shards by first appearance in the map
/// file, which is independent of a stream's own record order. The
/// map here deliberately lists shard B's URL first (so it becomes
/// shard 0), then sends a stream whose FIRST `schema` record
/// names a shard-A context and whose SECOND names a shard-B one — the
/// two orders disagree, so a router that iterated by shard number
/// instead of original stream index would answer `[ctx_b, ctx_a]`
/// instead of the correct `[ctx_a, ctx_b]`.
#[test]
fn schema_outcomes_answer_in_stream_order_not_shard_number_order() {
    let shard_a = Server::start("router-schema-order-a");
    let shard_b = Server::start("router-schema-order-b");
    let router = Server::start_router(
        "router-schema-order",
        &format!("ctx_b = {}\nctx_a = {}\n", shard_b.base, shard_a.base),
        &[],
    );

    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    let ctx_b = router.ok("POST", "/contexts", Some(json!({"name": "ctx_b", })))["id"].clone();

    let schema_line = |id: &Value| {
        format!(
            "{{\"type\": \"schema\", \"context_id\": {id}, \"mode\": \"warn\", \
             \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
        )
    };
    let stream = format!("{}{}", schema_line(&ctx_a), schema_line(&ctx_b));
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 200, "{body}");
    let schemas = body["result"]["schemas"].as_array().expect("schemas array");
    assert_eq!(
        schemas
            .iter()
            .map(|s| s["context_id"].clone())
            .collect::<Vec<_>>(),
        vec![ctx_a, ctx_b],
        "{body}"
    );
}

/// A router rewrap (a schema record already landed on one shard, then
/// a later one refuses on another) must keep the refusal's
/// STRUCTURED detail, not collapse it into prose the failing shard's
/// own note already carried: `integrity`/`durable_batches` are
/// recomputed from the true cross-shard counts (the failing shard's
/// own view of "0 landed" would otherwise under-report), and `issues`
/// rides through unedited.
#[test]
fn a_router_rewrap_keeps_structured_refusal_detail() {
    let shard_a = Server::start("router-schema-rewrap-a");
    let shard_b = Server::start("router-schema-rewrap-b");
    let router = Server::start_router(
        "router-schema-rewrap",
        &format!("ctx_ok = {}\nghost = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_ok = router.ok("POST", "/contexts", Some(json!({"name": "ctx_ok", })))["id"].clone();
    // The second schema record names an id no shard holds — the router
    // hands it to the first shard (the one holding `ctx_ok`), which
    // refuses it mid-apply, after the first record landed.
    let ghost = "ead6ef03-d61e-460c-933d-6d450c50a1e5";

    let stream = format!(
        "{{\"type\": \"schema\", \"context_id\": {ctx_ok}, \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n\
         {{\"type\": \"schema\", \"context_id\": \"{ghost}\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        body["integrity"],
        json!("durable_prefix"),
        "ctx_ok's schema landed on shard_a before ghost refused on shard_b: {body}"
    );
    assert!(
        body.get("durable_batches").is_none(),
        "durable_batches names batches — this stream carried none: {body}"
    );
    assert!(
        body["issues"]
            .as_array()
            .is_some_and(|issues| !issues.is_empty()),
        "the failing shard's own issue (ghost's missing context) must ride through: {body}"
    );
    assert_eq!(body["code"], json!("no_context"), "{body}");

    // The shard_a install really did land — proof the rewrap's
    // "durable_prefix" claim is true, not just structurally present.
    let installed = router.ok(
        "GET",
        &format!("/contexts/{}/schema", shard_a.cx("ctx_ok")),
        None,
    );
    assert_eq!(installed["mode"], "warn", "{installed}");
}

/// `POST /maintenance/compact` on a fleet where NO shard can be
/// reached must refuse like `POST /flush` does, never answer an
/// empty 200 sweep report that reads as "nothing needed compacting".
#[test]
fn maintenance_refuses_when_every_shard_is_unreachable() {
    // Port 1 needs privileges to bind, so a dial is refused — a dead
    // shard with no port-reuse race.
    let router = Server::start_router("maint-all-down", "sake = http://127.0.0.1:1\n", &[]);

    let (status, body) = router.call("POST", "/maintenance/compact", None);
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    // The sibling verb's guard, for symmetry.
    let (status, body) = router.call("POST", "/flush", None);
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
}

/// A group record already present on one shard and created EMPTY on
/// the rest (drift healing) replaces nothing in the union — the merged
/// outcome must say "unchanged"; a created projection that actually
/// carries members is what earns "replaced".
#[test]
fn group_import_outcome_reflects_the_union_not_any_one_shard() {
    let shard_a = Server::start("gimp-outcome-a");
    let shard_b = Server::start("gimp-outcome-b");
    let router = Server::start_router(
        "gimp-outcome",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.create_context("ctx_a");
    let ctx_b = router.create_context("ctx_b");

    // A record NO shard holds answers "created" — every projection is
    // created, and a created projection carrying members must not slip
    // into the "replaced" arm (this pins the branch order too).
    let stream = &format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-673000000000\", \"name\": \"g0\", \"context_ids\": [\"{ctx_a}\"]}}\n"
    );
    let (status, body) = post_import(&router, stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["groups"][0]["outcome"],
        json!("created"),
        "a brand-new record is created everywhere: {body}"
    );

    // Shard A already holds g's projection; shard B has never heard of
    // it — the drifted state a re-import heals.
    let g = "00000000-0000-4000-9000-670000000000";
    shard_a.ok(
        "POST",
        "/groups",
        Some(json!({"id": g, "name": "g", "context_ids": [ctx_a]})),
    );

    // The same membership shard A already holds: A answers
    // "unchanged", B "created" with an empty projection — nothing in
    // the union changed.
    let stream = &format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"{ctx_a}\"]}}\n"
    );
    let (status, body) = post_import(&router, stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["groups"][0]["outcome"],
        json!("unchanged"),
        "an empty created projection beside unchanged siblings replaced nothing: {body}"
    );
    // The drift healed under the record's id: shard B now holds `g`
    // under it too, so the router lists one row, not one per shard.
    assert_eq!(
        shard_b.gx("g"),
        g,
        "the missing shard restores the record's id"
    );
    assert_eq!(router.gx_http("g"), g);
    // A record new to the fleet landed under ONE id on every shard.
    assert_eq!(shard_a.gx("g0"), shard_b.gx("g0"));

    // The record gains ctx_b: shard B's projection now carries a
    // member, so the union's row really changed.
    let stream = &format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"{ctx_a}\", \"{ctx_b}\"]}}\n"
    );
    let (status, body) = post_import(&router, stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["groups"][0]["outcome"],
        json!("replaced"),
        "{body}"
    );

    // The created-with-members clause on its own: a FRESH fleet where
    // shard D never held g2 at all and the record brings D a member —
    // "created" carrying contexts beside an "unchanged" sibling is
    // what earns "replaced" here, with no shard answering "replaced"
    // itself.
    let shard_c = Server::start("gimp-outcome-c");
    let shard_d = Server::start("gimp-outcome-d");
    let router = Server::start_router(
        "gimp-outcome-2",
        &format!("ctx_c = {}\nctx_d = {}\n", shard_c.base, shard_d.base),
        &[],
    );
    let ctx_c = router.create_context("ctx_c");
    let ctx_d = router.create_context("ctx_d");
    let g2 = "00000000-0000-4000-9000-673200000000";
    shard_c.ok(
        "POST",
        "/groups",
        Some(json!({"id": g2, "name": "g2", "context_ids": [ctx_c]})),
    );
    let stream = &format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-673200000000\", \"name\": \"g2\", \"context_ids\": [\"{ctx_c}\", \"{ctx_d}\"]}}\n"
    );
    let (status, body) = post_import(&router, stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["result"]["groups"][0]["outcome"],
        json!("replaced"),
        "a created projection CARRYING members changes the union: {body}"
    );
    assert_eq!(shard_d.gx("g2"), g2);
}

/// The group union's three-way sort of shard answers: a 404 is drift
/// healing (the other shard's projection still answers the row), but
/// any OTHER error status fails the whole union and passes through
/// verbatim — a 500 swallowed as "not found on that shard" would
/// serve a thinned union that looks complete.
#[test]
fn a_group_union_passes_through_a_shard_error_but_heals_a_404() {
    // Healing first: the group lives on shard A only (drift), shard B
    // answers its own 404 — the union is still the whole group.
    let shard_a = Server::start("gmf-heal-a");
    let shard_b = Server::start("gmf-heal-b");
    let router = Server::start_router(
        "gmf-heal",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = shard_a.create_context("ctx_a");
    let g = shard_a.create_group("g", Some(json!({"context_ids": [ctx_a]})));
    let healed = router.ok("GET", &format!("/groups/{g}"), None);
    assert_eq!(healed["context_ids"], json!([ctx_a]), "{healed}");

    // An erroring shard: same fleet shape, but shard B answers 500 to
    // everything — the union must refuse with the shard's own status,
    // never a 200 built from the surviving projection.
    let broken = FakeShard::start_with_status(500, json!({"code": "internal", "error": "boom"}));
    let router = Server::start_router(
        "gmf-error",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, broken.endpoint),
        &[],
    );
    let (status, body) = router.call("GET", &format!("/groups/{g}"), None);
    assert_eq!(status, 500, "{body}");
    assert_eq!(body["code"], json!("internal"), "{body}");
}

/// #995 decision 2: a create the router broadcasts stops at the first
/// shard that refuses it, the earlier shards keeping the `group`. The
/// refusal keeps the shard's status and code and names the id the
/// router minted and the shards holding it — and a retry under that id
/// converges on the shards that already hold it. A refusal at the FIRST
/// shard applied nothing and passes through untouched.
#[test]
fn a_create_that_stops_partway_names_the_id_and_the_shards_holding_it() {
    let shard_a = Server::start("gpart-a");
    let broken = FakeShard::start_with_status(
        503,
        json!({"status": "error", "code": "unavailable", "error": "boom"}),
    );
    let router = Server::start_router(
        "gpart",
        &format!("a = {}\nb = {}\n", shard_a.base, broken.endpoint),
        &[],
    );
    let (status, refusal) = router.call("POST", "/groups", Some(json!({"name": "g"})));
    assert_eq!(status, 503, "the shard's own status: {refusal}");
    assert_eq!(refusal["code"], json!("unavailable"), "{refusal}");
    let id = shard_a.gx("g");
    let message = refusal["error"].as_str().unwrap();
    assert!(
        message.starts_with("boom; "),
        "the shard's message leads: {message}"
    );
    assert!(
        message.contains(&format!(
            "group '{id}' was already created on {}",
            shard_a.base
        )) && message.contains(&format!("\"id\": \"{id}\""))
            && message.contains(&format!("DELETE /groups/{id}")),
        "{message}"
    );
    // The same create under that id answers shard A's standing row
    // again instead of a conflict.
    let (status, again) = shard_a.call("POST", "/groups", Some(json!({"name": "g", "id": id})));
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["result"]["id"], json!(id));

    // A caller's own id: the message names it and the shards, but
    // suggests no DELETE — the id may name a group that stood before.
    let own = "5d0c1f7e-2b3a-4c8d-9e6f-a1b2c3d4e5f6";
    let (status, refusal) =
        router.call("POST", "/groups", Some(json!({"name": "mine", "id": own})));
    assert_eq!(status, 503, "{refusal}");
    let message = refusal["error"].as_str().unwrap();
    assert!(
        message.contains(&format!("group '{own}' already stands on {}", shard_a.base))
            && message.contains(&format!("\"id\": \"{own}\" to finish"))
            && !message.contains("DELETE"),
        "{message}"
    );

    // The broken shard first: nothing applied anywhere, so its refusal
    // passes through as it is.
    let shard_c = Server::start("gpart-c");
    let router = Server::start_router(
        "gpart-first",
        &format!("a = {}\nb = {}\n", broken.endpoint, shard_c.base),
        &[],
    );
    let (status, refusal) = router.call("POST", "/groups", Some(json!({"name": "h"})));
    assert_eq!(status, 503, "{refusal}");
    assert_eq!(refusal["error"], json!("boom"), "{refusal}");
    assert!(shard_c.try_gx("h").is_none());
}

/// The MCP manual comes from the FIRST shard that answers
/// `GET /protocol` — a dead shard ahead of a live one must not take
/// the manual down with it, and a fleet with no live shard at all
/// still initializes with the router's own local text.
#[test]
fn mcp_instructions_skip_a_dead_shard_and_fall_back_to_local_text() {
    let live = Server::start("mcp-manual-live");
    let router = Server::start_router(
        "mcp-manual",
        &format!("a = http://127.0.0.1:1\nb = {}\n", live.base),
        &[],
    );
    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let (status, init) = router.call("POST", "/mcp", Some(initialize.clone()));
    assert_eq!(status, 200, "{init}");
    let (_, manual) = live.call("GET", "/protocol", None);
    assert_eq!(
        init["result"]["instructions"], manual,
        "the manual must be the live shard's own text, dead shard skipped"
    );

    // No shard alive anywhere: initialize still answers, with the
    // router's local text instead of an error — and that text still
    // carries the version block, since those facts are the router
    // build's own (the same its `GET /version` answers), not a shard's.
    let all_dead = Server::start_router("mcp-manual-dead", "a = http://127.0.0.1:1\n", &[]);
    let (status, init) = all_dead.call("POST", "/mcp", Some(initialize));
    assert_eq!(status, 200, "{init}");
    let text = init["result"]["instructions"]
        .as_str()
        .expect("instructions must be text");
    assert!(!text.is_empty(), "{init}");
    // The version block is the trailer's fenced block — the LAST one in
    // the manual, after the body's own examples.
    let fenced = text
        .rsplit("```json\n")
        .next()
        .and_then(|rest| rest.split("\n```").next())
        .unwrap_or_else(|| panic!("the fallback manual carries the version block: {text}"));
    let block: serde_json::Value = serde_json::from_str(fenced).unwrap();
    let (_, version) = all_dead.call("GET", "/version", None);
    assert_eq!(
        block, version,
        "the fallback's version block is the router's own /version"
    );
    assert!(
        !text.contains("Semantic entry is ON"),
        "no shard answered, so no shard fact may be claimed: {text}"
    );
}

/// With keys on the shards, the manual is a Read-role route like any
/// other (#1239): the router forwards the caller's bearer, so a valid
/// key reads the shards' own manual through `GET /protocol` and MCP
/// `initialize`, and a missing key gets the shard's 401 on the first
/// and the router's local fallback on the second. A manual fetched
/// under one caller's key is never cached for the next caller.
#[test]
fn the_manual_through_the_router_honors_the_callers_bearer() {
    // An embedding model on the shard puts its semantic-tier paragraph
    // in the manual: the one shard fact the router's local fallback
    // cannot claim, so the two manuals differ and the cache check
    // below can tell which one a caller got.
    let keyed = &[
        ("TAGURU_API_TOKENS", "ops:sesame"),
        ("TAGURU_EMBED_URL", "http://127.0.0.1:9/v1/embeddings"),
        ("TAGURU_EMBED_MODEL", "manual-mock"),
    ][..];
    let shard = Server::start_with_env("router-manual-keyed", keyed);
    let router = Server::start_router(
        "router-manual-keyed",
        &format!("sake = {}\n", shard.base),
        &[],
    );
    let (status, manual) = shard.call_with_token("GET", "/protocol", None, Some("sesame"));
    assert_eq!(status, 200, "{manual}");
    assert!(
        manual
            .as_str()
            .is_some_and(|text| text.contains("Semantic entry is ON")),
        "the shard's manual names its embedding model: {manual}"
    );

    let (status, body) = router.call("GET", "/protocol", None);
    assert_eq!(
        status, 401,
        "no key: the shard's refusal passes through: {body}"
    );
    let (status, body) = router.call_with_token("GET", "/protocol", None, Some("sesame"));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, manual, "a valid key reads the shard's own manual");

    let initialize = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let (status, init) =
        router.call_with_token("POST", "/mcp", Some(initialize.clone()), Some("sesame"));
    assert_eq!(status, 200, "{init}");
    assert_eq!(
        init["result"]["instructions"], manual,
        "a valid key's initialize hands out the shard's manual"
    );

    // The keyed fetch above must not have been cached for a caller
    // with no key: that caller still gets the router's local text.
    let (status, init) = router.call("POST", "/mcp", Some(initialize));
    assert_eq!(status, 200, "{init}");
    let text = init["result"]["instructions"]
        .as_str()
        .expect("instructions must be text");
    assert!(!text.is_empty(), "{init}");
    assert!(
        !text.contains("Semantic entry is ON"),
        "a keyed manual must not reach a caller without a key: {text}"
    );
}

/// The preflight is what makes a multi-chunk refusal all-or-nothing:
/// a LATER chunk's dry-run refusal must stop the whole stream before
/// the first chunk ever ships for real — nothing lands, and the
/// refusal is the shard's own body, never a durable-prefix rewrap.
#[test]
fn a_later_chunks_preflight_refusal_leaves_the_earlier_chunk_unapplied() {
    let shard_a = Server::start("preflight-a");
    let shard_b = Server::start("preflight-b");
    let router = Server::start_router(
        "preflight",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    let ctx_b = router.ok("POST", "/contexts", Some(json!({"name": "ctx_b", })))["id"].clone();
    // ctx_b's batch names an alias whose canonical nothing interns —
    // stream-level parsing accepts it, so only the owning shard's own
    // dry run can refuse it.
    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": {ctx_a}, \"id\": \"a.md\"}}\n\
         {{\"subject\": \"x\", \"label\": \"y\", \"object\": \"z\", \"weight\": 1.0}}\n\
         {{\"type\": \"source\", \"context_id\": {ctx_b}, \"id\": \"b.md\"}}\n\
         {{\"alias\": \"p\", \"canonical\": \"nowhere\", \"kind\": \"concept\"}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(
        body["integrity"],
        json!("nothing_written"),
        "a preflight refusal precedes every real apply — the shard's own nothing-written \
         verdict passes through, never a durable-prefix rewrap: {body}"
    );
    let (query_status, hits) = router.call(
        "POST",
        &format!("/contexts/{}/query", shard_a.cx("ctx_a")),
        Some(json!({"subject": "x"})),
    );
    assert_eq!(query_status, 200, "{hits}");
    assert_eq!(
        hits["result"]["total"],
        json!(0),
        "chunk 1 must never have shipped for real: {hits}"
    );
}

/// A refusal with NOTHING landed anywhere must be the shard's own
/// body, unedited — no `integrity` field, no durable-prefix rewrap —
/// whether the refusing record was the stream's only schema or its
/// only group. (Both pass the dry-run preflight — schema scope checks
/// only, group validation runs against live state after the batches —
/// and refuse on the real run with zero batches/schemas ahead of them.)
#[test]
fn a_refusal_with_nothing_landed_passes_the_shards_own_body_through() {
    let shard = Server::start("nothing-landed");
    let router = Server::start_router(
        "nothing-landed-router",
        &format!("ghost = {}\n* = {}\n", shard.base, shard.base),
        &[],
    );

    let schema_only = "{\"type\": \"schema\", \"context_id\": \"ead6ef03-d61e-460c-933d-6d450c50a1e5\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {}, \"relations\": {}}\n";
    let (status, body) = post_import(&router, schema_only, None);
    assert_eq!(status, 404, "{body}");
    assert_ne!(
        body["integrity"],
        json!("durable_prefix"),
        "no batch and no schema landed before this refusal: {body}"
    );

    let group_only = "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"ead6ef03-d61e-460c-933d-6d450c50a1e5\"]}\n";
    let (status, body) = post_import(&router, group_only, None);
    assert_eq!(status, 404, "{body}");
    assert_ne!(
        body["integrity"],
        json!("durable_prefix"),
        "no batch and no schema landed before this refusal either: {body}"
    );
}

/// The inverse: a group refusal AFTER a batch landed must rewrap with
/// the true cross-shard count — `durable_prefix`, naming the one
/// batch — never pass the failing shard's own "nothing reached me"
/// view through.
#[test]
fn a_group_refusal_after_a_landed_batch_rewraps_with_the_durable_count() {
    let shard_a = Server::start("group-rewrap-a");
    let shard_b = Server::start("group-rewrap-b");
    let router = Server::start_router(
        "group-rewrap",
        &format!("ctx_a = {}\nghost = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    // The batch AND a schema land first; the group names `ghost`,
    // which is routable (so the router accepts the stream) but never
    // created, so shard B's live-state validation refuses on the real
    // run — and the rewrap must name BOTH landed counts, the
    // both-nonzero arm of its landed message.
    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": {ctx_a}, \"id\": \"a.md\"}}\n\
         {{\"subject\": \"x\", \"label\": \"y\", \"object\": \"z\", \"weight\": 1.0}}\n\
         {{\"type\": \"schema\", \"context_id\": {ctx_a}, \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"189ac1bb-03ba-433b-b379-89fabbe4757c\", \"ead6ef03-d61e-460c-933d-6d450c50a1e5\"]}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(body["durable_batches"], json!(1), "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("1 source(s) and 1 schema record(s)")),
        "both landed counts must ride the rewrap: {body}"
    );
}

/// The batch half of the landed condition on its own: a group refusal
/// after ONE landed batch — no schema anywhere in the stream — still
/// rewraps with the durable count, and the landed message names the
/// batch alone.
#[test]
fn a_group_refusal_after_only_a_landed_batch_rewraps_with_the_durable_count() {
    let shard_a = Server::start("batch-only-rewrap-a");
    let shard_b = Server::start("batch-only-rewrap-b");
    let router = Server::start_router(
        "batch-only-rewrap",
        &format!("ctx_a = {}\nghost = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": {ctx_a}, \"id\": \"a.md\"}}\n\
         {{\"subject\": \"x\", \"label\": \"y\", \"object\": \"z\", \"weight\": 1.0}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"189ac1bb-03ba-433b-b379-89fabbe4757c\", \"ead6ef03-d61e-460c-933d-6d450c50a1e5\"]}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(body["durable_batches"], json!(1), "{body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(error.contains("1 source(s) landed"), "{body}");
    assert!(
        !error.contains("schema record"),
        "no schema anywhere in this stream: {body}"
    );
}

/// The schema half of the landed condition: a group refusal after a
/// SCHEMA landed (and no batch anywhere in the stream) must still
/// rewrap with the durable count, naming the schema record.
#[test]
fn a_group_refusal_after_a_landed_schema_rewraps_with_the_durable_count() {
    let shard_a = Server::start("schema-group-rewrap-a");
    let shard_b = Server::start("schema-group-rewrap-b");
    let router = Server::start_router(
        "schema-group-rewrap",
        &format!("ctx_a = {}\nghost = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    let stream = format!(
        "{{\"type\": \"schema\", \"context_id\": {ctx_a}, \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n\
         {{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"context_ids\": [\"189ac1bb-03ba-433b-b379-89fabbe4757c\", \"ead6ef03-d61e-460c-933d-6d450c50a1e5\"]}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert!(
        body.get("durable_batches").is_none(),
        "no batch anywhere in this stream: {body}"
    );
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("1 schema record(s)")),
        "{body}"
    );
}

/// A SCHEMA refusal after a batch landed on another shard: the schema
/// loop's own rewrap carries the batch count too, so `durable_batches`
/// and the landed message name the batch the refusing shard never saw.
#[test]
fn a_schema_refusal_after_a_landed_batch_rewraps_with_the_durable_count() {
    let shard_a = Server::start("schema-rewrap-a");
    let shard_b = Server::start("schema-rewrap-b");
    let router = Server::start_router(
        "schema-rewrap",
        &format!("ctx_a = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.ok("POST", "/contexts", Some(json!({"name": "ctx_a", })))["id"].clone();
    // The schema names a context no shard holds, so it falls to the
    // `*` shard, which refuses it on the real run — after shard A's
    // batch landed.
    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": {ctx_a}, \"id\": \"a.md\"}}\n\
         {{\"subject\": \"x\", \"label\": \"y\", \"object\": \"z\", \"weight\": 1.0}}\n\
         {{\"type\": \"schema\", \"context_id\": \"ead6ef03-d61e-460c-933d-6d450c50a1e5\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(body["durable_batches"], json!(1), "{body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("1 source(s) landed"), "{body}");
}

/// A shard that answers success with an envelope the router cannot
/// read still LANDED its chunk — a later refusal's rewrap must count
/// it from the chunk's own batch ranges, not from the parsed
/// outcomes.
#[test]
fn a_rewrap_counts_batches_landed_even_when_an_envelope_is_unreadable() {
    let stub = FakeShard::start(json!({"ok": true}));
    let shard = Server::start("rewrap-count-real");
    let router = Server::start_router(
        "rewrap-count",
        &format!("ghost = {}\nstubbed = {}\n", shard.base, stub.endpoint),
        &[],
    );
    // The batch creates its context on the stub shard by name. `ghost`
    // is never created: the group record naming it passes the dry-run
    // preflight (group validation runs against live state, after the
    // batches) and refuses on the real run — AFTER the stub shard's
    // batch chunk landed.
    let stream = concat!(
        "{\"type\": \"source\", \"context_id\": \"6030dd60-5e04-40cb-8aae-bd67951549b7\", \"id\": \"doc\", \"create\": {\"name\": \"stubbed\"}}\n",
        "{\"subject\": \"a\", \"label\": \"b\", \"object\": \"c\", \"weight\": 1.0}\n",
        "{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000000\", \"name\": \"g\", \"group_ids\": [\"00000000-0000-4000-9000-6e6f77686572\"]}\n",
    );
    let (status, body) = post_import(&router, stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert_eq!(
        body["durable_batches"],
        json!(1),
        "the stub's chunk landed even though its envelope was unreadable: {body}"
    );
}

// ---------------------------------------------------------------------------
// Route-map hot reload (issue #515)

/// Polls until `check` passes or the budget elapses — reloads are
/// asynchronous with respect to the signal / file write that asks for
/// them (same discipline as reload.rs's keyring tests).
fn eventually(budget: Duration, what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

/// One outcome's count out of the router's
/// `taguru_router_map_reloads_total` metric; 0 when the series has
/// not appeared yet.
fn map_reload_count(router: &Server, outcome: &str) -> u64 {
    let (_, body) = router.call("GET", "/metrics", None);
    let prefix = format!("taguru_router_map_reloads_total{{outcome=\"{outcome}\"}} ");
    body.as_str()
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// SIGHUP swaps a rewritten map without a restart: the context's
/// verbs re-route to the shard the new map names. A broken rewrite
/// first: refused whole (counted on /metrics), the old map keeps
/// serving — the same fail-closed shape as the keyring reload. The
/// map-file watch polls every ~5s, so it may fire alongside any
/// SIGHUP these tests send after a rewrite; counter assertions are
/// therefore `>=`, never `==`.
#[cfg(unix)]
#[test]
fn sighup_swaps_the_route_map_and_a_broken_edit_keeps_the_old_map() {
    let shard_a = Server::start("map-hup-a");
    let shard_b = Server::start("map-hup-b");
    let router = Server::start_router("map-hup", &format!("moved = {}\n", shard_a.base), &[]);
    router.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "moved", "description": "hot-reload target"})),
    );
    let moved = shard_a.cx("moved");

    // The broken edit: refused whole, old map still routing.
    let map_path = router.data_dir.join("route-map");
    std::fs::write(&map_path, "moved http://no-equals\n").unwrap();
    router.signal("-HUP");
    eventually(
        Duration::from_secs(10),
        "the refused reload to be counted",
        || map_reload_count(&router, "refused") >= 1,
    );
    let (status, body) = router.call("GET", &format!("/contexts/{moved}"), None);
    assert_eq!(
        status, 200,
        "a refused reload must keep the old map serving: {body}"
    );

    // The real edit: 'moved' now routes to shard B, which never held
    // it — the router answers B's own 404 — while shard A still holds
    // the data, addressed directly.
    std::fs::write(&map_path, format!("moved = {}\n", shard_b.base)).unwrap();
    router.signal("-HUP");
    eventually(
        Duration::from_secs(10),
        "the rewritten map to take over routing",
        || router.call("GET", &format!("/contexts/{moved}"), None).0 == 404,
    );
    assert_eq!(
        shard_a.call("GET", &format!("/contexts/{moved}"), None).0,
        200
    );
    assert!(map_reload_count(&router, "applied") >= 1);
}

/// The map-file watch alone — no signal anywhere — picks up a
/// rewrite, mirroring the ConfigMap/secret-volume flow where nothing
/// can send SIGHUP into the pod.
#[test]
fn the_map_file_watch_swaps_routing_with_no_signal() {
    let shard_a = Server::start("map-watch-a");
    let shard_b = Server::start("map-watch-b");
    let router = Server::start_router("map-watch", &format!("moved = {}\n", shard_a.base), &[]);
    router.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "moved", "description": "watch target"})),
    );
    let moved = shard_a.cx("moved");
    std::fs::write(
        router.data_dir.join("route-map"),
        format!("moved = {}\n", shard_b.base),
    )
    .unwrap();
    // The watch polls every ~5s; the budget gives it two cycles plus
    // scheduling slack.
    eventually(
        Duration::from_secs(15),
        "the watch to swap the map with no signal",
        || router.call("GET", &format!("/contexts/{moved}"), None).0 == 404,
    );
    // Exactly the one edit reloaded: the watch's baseline is the
    // digest of the bytes boot applied, so startup itself must never
    // count as a change and re-apply the same map.
    assert_eq!(
        map_reload_count(&router, "applied"),
        1,
        "one edit, one reload — a boot-time self-reload means the baseline digest is wrong"
    );
}

/// One shard-outcome count out of the router's
/// `taguru_router_shard_requests_total` metric — keyed by shard URL
/// (issue #515: a map reload renumbers indices, so the URL is the
/// only stable identity); 0 when the series has not appeared yet.
fn shard_request_count(router: &Server, shard_url: &str, outcome: &str) -> u64 {
    let (_, body) = router.call("GET", "/metrics", None);
    let prefix = format!(
        "taguru_router_shard_requests_total{{shard=\"{shard_url}\",outcome=\"{outcome}\"}} "
    );
    body.as_str()
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// A context answered by two shards is a mid-move stray: the map's
/// owner must win the merged directory row whichever shard answered
/// first, and the duplicate must leave the total. Both orders are
/// exercised — ctx-a's owner answers before its stray, ctx-b's after
/// — because keep-vs-replace are different arms of the same guard.
#[test]
fn merge_contexts_dedups_a_mid_move_stray_by_map_ownership() {
    // A mid-move stray shares its ID across shards (a move copies the
    // context's files, id and all — #964), so both shards mint the
    // same deterministic sequence here to seed the collision; two rows
    // merely sharing a NAME are two distinct contexts and both stay.
    let deterministic = &[("TAGURU_TEST_DETERMINISTIC_IDS", "1")][..];
    let shard_a = Server::start_with_env("stray-a", deterministic);
    let shard_b = Server::start_with_env("stray-b", deterministic);
    let router = Server::start_router(
        "stray",
        &format!("ctx-a = {}\nctx-b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    // Each context exists on BOTH shards (a mid-move leftover) under
    // the SAME id, with descriptions naming the copy so the winner is
    // observable.
    for (shard, tag) in [(&shard_a, "A"), (&shard_b, "B")] {
        for name in ["ctx-a", "ctx-b"] {
            shard.ok(
                "POST",
                "/contexts",
                Some(json!({"name": name, "description": format!("{name}@{tag}")})),
            );
        }
    }
    assert_eq!(
        shard_a.cx("ctx-a"),
        shard_b.cx("ctx-a"),
        "the seeded stray must actually collide on its id"
    );
    let listing = router.ok("GET", "/contexts", None);
    assert_eq!(
        listing["total"],
        json!(2),
        "each stray must leave the total: {listing}"
    );
    let description_of = |name: &str| -> String {
        listing["contexts"]
            .as_array()
            .expect("directory rows")
            .iter()
            .find(|entry| entry["name"] == json!(name))
            .unwrap_or_else(|| panic!("{name} missing from {listing}"))["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(description_of("ctx-a"), "ctx-a@A");
    assert_eq!(description_of("ctx-b"), "ctx-b@B");
}

/// The operator surface through the router: `/protocol` proxies the
/// first shard's manual, `/flush` and `/maintenance/compact`
/// broadcast and merge, and the per-shard counters key on the shard
/// URL. Thin assertions on purpose — each answer's SHAPE proves the
/// handler ran rather than defaulting to an empty 200.
#[test]
fn operator_verbs_broadcast_and_shard_metrics_key_on_the_url() {
    let shard_a = Server::start("operator-a");
    let shard_b = Server::start("operator-b");
    let router = Server::start_router(
        "operator",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    router.ok(
        "POST",
        "/contexts",
        Some(json!({"name": "sake", "description": "銘柄"})),
    );

    let (status, manual) = router.call("GET", "/protocol", None);
    assert_eq!(status, 200);
    assert!(
        manual.as_str().is_some_and(|text| text.contains("taguru")),
        "the proxied manual must be the shard's own text: {manual}"
    );

    let flushed = router.ok("POST", "/flush", None);
    assert!(
        flushed.is_array(),
        "flush merges the shard lists: {flushed}"
    );

    let swept = router.ok("POST", "/maintenance/compact", None);
    assert!(
        swept["contexts"].is_array(),
        "compact merges per-context outcomes: {swept}"
    );

    assert!(
        shard_request_count(&router, &shard_a.base, "ok") >= 1,
        "the sake shard's successes must count under its URL"
    );
}

/// Group delete broadcasts through the router and answers the
/// single-instance `result: true`; a body no JSON parser accepts is
/// refused in the shard's own extractor shape.
#[test]
fn group_delete_broadcasts_and_a_malformed_body_gets_the_shards_refusal() {
    let shard_a = Server::start("gdel-a");
    let shard_b = Server::start("gdel-b");
    let router = Server::start_router(
        "gdel",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let g = router.create_group("g", Some(json!({"description": "対象"})));
    // The router minted the id and every shard holds it (#995).
    assert_eq!(shard_a.gx("g"), g);
    assert_eq!(shard_b.gx("g"), g);
    let deleted = router.ok("DELETE", &format!("/groups/{g}"), None);
    assert_eq!(deleted, json!(true), "{deleted}");
    assert_eq!(router.call("GET", &format!("/groups/{g}"), None).0, 404);
    // A name in the path is the router's own 400, before any shard.
    let (status, refusal) = router.call("DELETE", "/groups/g", None);
    assert_eq!(status, 400, "{refusal}");

    let (status, refusal) = router.call_raw(
        "POST",
        "/groups",
        Some("not json"),
        Some("application/json"),
    );
    assert_eq!(status, 400, "{refusal}");
    assert!(
        refusal["code"].is_string(),
        "the shard's own refusal shape must pass through: {refusal}"
    );
}

/// Group rename broadcasts through the router: every shard renames the
/// `group` under its one id, and the router answers the
/// single-instance `result: true`.
#[test]
fn group_rename_broadcasts_to_every_shard() {
    let shard_a = Server::start("gren-a");
    let shard_b = Server::start("gren-b");
    let router = Server::start_router(
        "gren",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let g = router.create_group("g", None);
    let renamed = router.ok(
        "POST",
        &format!("/groups/{g}/rename"),
        Some(json!({"to": "h"})),
    );
    assert_eq!(renamed, json!(true), "{renamed}");
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.gx("h"), g, "the id stays, the name moves");
        assert!(shard.try_gx("g").is_none());
    }
    assert_eq!(
        router.ok("GET", &format!("/groups/{g}"), None)["name"],
        json!("h")
    );
}

/// A router import restores a record under the id it carries on every
/// shard (#996), so a `group` new to the fleet is one row behind the
/// router, and importing it again converges.
#[test]
fn a_router_import_lands_a_new_group_under_its_records_id_on_every_shard() {
    let shard_a = Server::start("gimp-id-a");
    let shard_b = Server::start("gimp-id-b");
    let router = Server::start_router(
        "gimp-id",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let fresh = "00000000-0000-4000-9000-667265736800";
    let stream = format!(
        "{{\"type\": \"group\", \"id\": \"{fresh}\", \"name\": \"fresh\", \"context_ids\": []}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["groups"][0]["id"], json!(fresh), "{body}");
    assert_eq!(
        body["result"]["groups"][0]["outcome"],
        json!("created"),
        "{body}"
    );
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.gx("fresh"), fresh);
    }
    let listing = router.ok("GET", "/groups", None);
    assert_eq!(listing["total"], json!(1), "{listing}");
    let (status, again) = post_import(&router, &stream, None);
    assert_eq!(status, 200, "{again}");
    assert_eq!(
        again["result"]["groups"][0]["outcome"],
        json!("unchanged"),
        "{again}"
    );
    // A dry run restores nothing anywhere.
    let other = "00000000-0000-4000-9000-6f7468657200";
    let (status, body) = post_import_dry_run(
        &router,
        &format!(
            "{{\"type\": \"group\", \"id\": \"{other}\", \"name\": \"other\", \"context_ids\": []}}\n"
        ),
        None,
    );
    assert_eq!(status, 200, "{body}");
    for shard in [&shard_a, &shard_b] {
        assert!(shard.try_gx("other").is_none());
    }
}

/// A router import a LATER shard refuses: the shards before it keep
/// the restored record (the documented divergence), the refusing shard
/// and the ones after never restored it, and the refusal keeps the
/// shard's own code while reporting what the earlier shard made
/// durable — never the refusing shard's "nothing written".
#[test]
fn a_later_shard_import_refusal_leaves_the_earlier_shards_restore_in_place() {
    let shard_a = Server::start("gimp-later-a");
    let shard_b = Server::start("gimp-later-b");
    let shard_c = Server::start("gimp-later-c");
    let router = Server::start_router(
        "gimp-later",
        &format!(
            "ctx_a = {}\nctx_b = {}\nctx_c = {}\n",
            shard_a.base, shard_b.base, shard_c.base
        ),
        &[],
    );
    // A child only shard A holds (drift): A restores the record, B is
    // the first to refuse it.
    let kid = "00000000-0000-4000-9000-6b6964000000";
    shard_a.ok("POST", "/groups", Some(json!({"id": kid, "name": "kid"})));
    let stream = format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-667265736800\", \"name\": \"fresh\", \
         \"context_ids\": [], \"group_ids\": [\"{kid}\"]}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], json!("no_group"), "{body}");
    assert_eq!(body["integrity"], json!("durable_prefix"), "{body}");
    assert!(body.get("durable_batches").is_none(), "{body}");
    let message = body["error"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("1 group record(s) on 1 shard(s) landed durably on earlier shards"),
        "{body}"
    );
    assert!(
        message.contains(kid),
        "the shard's own reason stays: {body}"
    );
    assert!(
        shard_a.try_gx("fresh").is_some(),
        "the shard before keeps it"
    );
    for shard in [&shard_b, &shard_c] {
        assert!(shard.try_gx("fresh").is_none(), "never restored there");
    }
}

/// Two records that share a name are two `groups`: each lands on every
/// shard under its own id, and the router lists both.
#[test]
fn a_router_import_restores_groups_sharing_a_name_apart() {
    let shard_a = Server::start("gimp-split-a");
    let shard_b = Server::start("gimp-split-b");
    let router = Server::start_router(
        "gimp-split",
        &format!("ctx_a = {}\nctx_b = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let ctx_a = router.create_context("ctx_a");
    let (one, two) = (
        "00000000-0000-4000-9000-000000000001",
        "00000000-0000-4000-9000-000000000002",
    );
    let stream = format!(
        "{{\"type\": \"group\", \"id\": \"{one}\", \"name\": \"g\", \"context_ids\": [\"{ctx_a}\"]}}\n\
         {{\"type\": \"group\", \"id\": \"{two}\", \"name\": \"g\"}}\n"
    );
    let (status, body) = post_import(&router, &stream, None);
    assert_eq!(status, 200, "{body}");
    let listing = router.ok("GET", "/groups", None);
    let ids: Vec<&str> = listing["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [one, two], "{listing}");
    assert_eq!(
        router.ok("GET", &format!("/groups/{one}"), None)["context_ids"],
        json!([ctx_a])
    );
}

/// One HTTP/1.1 request over a bare socket, the request-target sent
/// byte for byte — an HTTP client library resolves `..` in a path
/// before sending, which is exactly what this test must not do.
/// Returns (status, body).
fn raw_request(base: &str, method: &str, target: &str) -> (u16, Value) {
    use std::io::{Read, Write};
    let authority = base.trim_start_matches("http://");
    let mut stream = std::net::TcpStream::connect(authority).expect("router must accept");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(
        stream,
        "{method} {target} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: 0\r\n\
         Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("router must answer");
    let text = String::from_utf8_lossy(&raw);
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in {text:?}"));
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    let body = serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.to_string()));
    (status, body)
}

/// A dot segment in a context-scoped path is refused by the router
/// itself, before any shard is consulted. The proxy forwards the path
/// verbatim and the outbound URL parse resolves dot segments, so
/// `POST /contexts/sake/../../import` would otherwise reach
/// shard-of(`sake`) as `POST /import` — past the router's own
/// per-batch routing, onto any endpoint the shard hosts. Raw and
/// percent-encoded forms alike; a plain context verb still proxies.
#[test]
fn a_dot_segment_in_a_context_path_never_reaches_a_shard() {
    let shard = FakeShard::start(json!({"status": "ok", "result": true, "time": 0.0}));
    let router = Server::start_router(
        "router-dot-segment",
        &format!("sake = {}\n", shard.endpoint),
        &[],
    );

    for target in [
        "/contexts/sake/../../import",
        "/contexts/sake/%2e%2e/%2e%2e/flush",
        "/contexts/sake/./recall",
        "/contexts/../import",
    ] {
        let (status, body) = raw_request(&router.base, "POST", target);
        assert_eq!(status, 400, "{target}: {body}");
        assert_eq!(body["code"], "invalid_argument", "{target}: {body}");
        assert!(
            body["error"].as_str().unwrap_or("").contains(target),
            "{target}: {body}"
        );
    }
    assert!(
        shard.requests().is_empty(),
        "no dot-segment request may reach the shard: {:?}",
        shard.requests()
    );

    // The same verb without a dot segment is the ordinary hop.
    let (status, body) = raw_request(
        &router.base,
        "POST",
        "/contexts/3f2a9c1e-5b7d-4e86-9a10-0c4d8e2f7a63/recall",
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(shard.requests().len(), 1, "{:?}", shard.requests());
}

/// A percent-encoded `/` passes the raw dot-segment test but decodes
/// to a path that would resolve onto another shard endpoint: over
/// several shards, where the owner is probed, the decoded id is held
/// to the single instance's context-id rule first, so no shard is ever
/// asked for `/health` (or anything else) on the id's behalf.
#[test]
fn an_encoded_slash_in_a_context_id_never_steers_the_owner_probe() {
    let shard_a = FakeShard::start(json!({"status": "ok", "result": true, "time": 0.0}));
    let shard_b = FakeShard::start(json!({"status": "ok", "result": true, "time": 0.0}));
    let router = Server::start_router(
        "router-encoded-slash",
        &format!("sake = {}\n* = {}\n", shard_a.endpoint, shard_b.endpoint),
        &[],
    );
    for target in ["/contexts/..%2F..%2Fhealth", "/contexts/sake"] {
        let (status, body) = raw_request(&router.base, "GET", target);
        assert_eq!(status, 400, "{target}: {body}");
        assert_eq!(body["code"], "invalid_argument", "{target}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or("")
                .contains("is not a context id"),
            "{target}: {body}"
        );
    }
    assert!(
        shard_a.requests().is_empty() && shard_b.requests().is_empty(),
        "no probe may leave the router: {:?} {:?}",
        shard_a.requests(),
        shard_b.requests()
    );
}

#[test]
fn a_group_write_a_later_shard_refuses_for_its_grant_lands_on_no_shard() {
    let (sake, glossary) = (fixed_id("sake"), fixed_id("glossary"));
    let grants = format!(r#"{{"limited": {{"role": "admin", "contexts": ["{sake}"]}}}}"#);
    let keyed = &[
        ("TAGURU_API_TOKENS", "ops:sesame,limited:hush"),
        ("TAGURU_KEY_GRANTS", grants.as_str()),
    ][..];
    let shard_a = Server::start_with_env("router-grant-a", keyed);
    let shard_b = Server::start_with_env("router-grant-b", keyed);
    let router = Server::start_router(
        "router-grant",
        &format!("sake = {}\nglossary = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    for name in ["sake", "glossary"] {
        router.create_fixed_as(name, "", Some("sesame"));
    }
    let create = |token: &str, body: Value| {
        let (status, created) = router.call_with_token("POST", "/groups", Some(body), Some(token));
        assert_eq!(status, 200, "{created}");
        created["result"]["id"].as_str().unwrap().to_string()
    };
    let listed = |shard: &Server| {
        let (status, body) = shard.call_with_token("GET", "/groups", None, Some("sesame"));
        assert_eq!(status, 200, "{body}");
        body["result"].clone()
    };

    let beyond = create(
        "sesame",
        json!({"name": "beyond", "context_ids": [sake, glossary]}),
    );
    let within = create("hush", json!({"name": "within", "context_ids": [sake]}));
    let parent = create("sesame", json!({"name": "parent", "group_ids": [beyond]}));
    let before = (listed(&shard_a), listed(&shard_b));
    let a_full_list: Vec<String> = (0..1000)
        .map(|n| fixed_id(&format!("absent-{n}")))
        .collect();

    for (method, path, body) in [
        (
            "PATCH",
            format!("/groups/{beyond}"),
            Some(json!({"description": "defaced"})),
        ),
        (
            "PATCH",
            format!("/groups/{beyond}"),
            Some(json!({"description": "defaced", "remove_group_ids": a_full_list})),
        ),
        (
            "PATCH",
            format!("/groups/{parent}"),
            Some(json!({"description": "defaced"})),
        ),
        (
            "PATCH",
            format!("/groups/{within}"),
            Some(json!({"add_group_ids": [beyond]})),
        ),
        (
            "PATCH",
            format!("/groups/{within}"),
            Some(json!({"description": "defaced", "remove_group_ids": [beyond]})),
        ),
        (
            "POST",
            format!("/groups/{beyond}/rename"),
            Some(json!({"to": "defaced"})),
        ),
        ("DELETE", format!("/groups/{beyond}"), None),
        (
            "POST",
            "/groups".to_string(),
            Some(json!({"name": "wrapper", "group_ids": [beyond]})),
        ),
    ] {
        let (status, refusal) = router.call_with_token(method, &path, body.clone(), Some("hush"));
        assert_eq!(status, 403, "{method} {path} {body:?}: {refusal}");
        assert_eq!(refusal["code"], "forbidden", "{refusal}");
        assert_eq!(
            (listed(&shard_a), listed(&shard_b)),
            before,
            "{method} {path} {body:?} must land nowhere"
        );
    }

    let wrapper = create("hush", json!({"name": "wrapper", "group_ids": [within]}));
    for (method, path, body) in [
        (
            "PATCH",
            format!("/groups/{within}"),
            Some(json!({"description": "kept", "remove_group_ids": a_full_list})),
        ),
        (
            "PATCH",
            format!("/groups/{wrapper}"),
            Some(json!({"remove_group_ids": [within]})),
        ),
        (
            "PATCH",
            format!("/groups/{wrapper}"),
            Some(json!({"add_group_ids": [within]})),
        ),
        (
            "POST",
            format!("/groups/{within}/rename"),
            Some(json!({"to": "renamed"})),
        ),
    ] {
        let (status, answer) = router.call_with_token(method, &path, body, Some("hush"));
        assert_eq!(status, 200, "{method} {path}: {answer}");
    }
    for shard in [&shard_a, &shard_b] {
        let read = |id: &str| {
            let (status, body) =
                shard.call_with_token("GET", &format!("/groups/{id}"), None, Some("sesame"));
            assert_eq!(status, 200, "{body}");
            body["result"].clone()
        };
        assert_eq!(read(&within)["name"], "renamed");
        assert_eq!(read(&within)["description"], "kept");
        assert_eq!(read(&wrapper)["group_ids"], json!([within]));
    }
    let (status, answer) =
        router.call_with_token("DELETE", &format!("/groups/{within}"), None, Some("hush"));
    assert_eq!(status, 200, "{answer}");
    let (status, answer) =
        router.call_with_token("DELETE", &format!("/groups/{within}"), None, Some("hush"));
    assert_eq!(status, 404, "{answer}");
    assert_eq!(answer["code"], "no_group", "{answer}");
}

#[test]
fn a_group_body_only_the_shard_can_read_lands_on_no_shard() {
    let shard_a = Server::start("gread-a");
    let shard_b = Server::start("gread-b");
    let router = Server::start_router(
        "gread",
        &format!("a = {}\nb = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let standing = router.create_group("standing", None);
    let listed = || {
        (
            shard_a.ok("GET", "/groups", None),
            shard_b.ok("GET", "/groups", None),
        )
    };
    let before = listed();
    let deep = format!("{}{}", "[".repeat(130), "]".repeat(130));
    for unknown in [deep.as_str(), r#""\ud800""#, "1e999"] {
        for (method, path, body) in [
            (
                "PATCH",
                format!("/groups/{standing}"),
                format!(r#"{{"description": "defaced", "unknown": {unknown}}}"#),
            ),
            (
                "POST",
                "/groups".to_string(),
                format!(r#"{{"name": "new", "unknown": {unknown}}}"#),
            ),
        ] {
            let (status, refusal) =
                router.call_raw(method, &path, Some(&body), Some("application/json"));
            assert_eq!(status, 400, "{method} {body}: {refusal}");
            assert_eq!(refusal["code"], "malformed_request", "{refusal}");
            assert_eq!(listed(), before, "{method} {body}");
        }
    }
    let (status, refusal) = router.call_raw("POST", "/groups", None, None);
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["code"], "invalid_argument", "{refusal}");
    assert_eq!(listed(), before);
}

#[test]
fn a_group_write_past_the_rate_limit_lands_on_no_shard() {
    let limited = &[
        ("TAGURU_API_TOKENS", "writer:sesame,reader:look"),
        ("TAGURU_RATE_LIMIT_PER_MIN", "4"),
    ][..];
    let shard_a = Server::start_with_env("glimit-a", limited);
    let shard_b = Server::start_with_env("glimit-b", limited);
    let router = Server::start_router(
        "glimit",
        &format!("a = {}\nb = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let (status, created) = router.call_with_token(
        "POST",
        "/groups",
        Some(json!({"name": "g"})),
        Some("sesame"),
    );
    assert_eq!(status, 200, "{created}");
    let path = format!("/groups/{}", created["result"]["id"].as_str().unwrap());
    for (description, expected) in [("first", 200), ("second", 429)] {
        let (status, answer) = router.call_with_token(
            "PATCH",
            &path,
            Some(json!({"description": description})),
            Some("sesame"),
        );
        assert_eq!(status, expected, "{answer}");
    }
    for shard in [&shard_a, &shard_b] {
        let (status, body) = shard.call_with_token("GET", &path, None, Some("look"));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["result"]["description"], "first");
    }
}

#[test]
fn a_group_write_lands_nowhere_when_a_later_shard_cannot_judge_it() {
    let shard_a = Server::start("gjudge-a");
    let standing = shard_a.create_group("standing", None);
    let before = shard_a.ok("GET", "/groups", None);
    let failing = FakeShard::start_with_status(
        503,
        json!({"status": "error", "code": "unavailable", "error": "boom"}),
    );
    for (tag, later, expected) in [
        ("gjudge-fail", failing.endpoint.as_str(), 503),
        ("gjudge-down", "http://127.0.0.1:1", 502),
    ] {
        let router =
            Server::start_router(tag, &format!("a = {}\nb = {later}\n", shard_a.base), &[]);
        for (method, path, body) in [
            (
                "PATCH",
                format!("/groups/{standing}"),
                Some(json!({"description": "changed"})),
            ),
            (
                "POST",
                format!("/groups/{standing}/rename"),
                Some(json!({"to": "changed"})),
            ),
            ("DELETE", format!("/groups/{standing}"), None),
            (
                "POST",
                "/groups".to_string(),
                Some(json!({"name": "wrapper", "group_ids": [standing]})),
            ),
        ] {
            let (status, refusal) = router.call(method, &path, body);
            assert_eq!(status, expected, "{method} {path}: {refusal}");
            assert_eq!(
                shard_a.ok("GET", "/groups", None),
                before,
                "{method} {path}"
            );
        }
    }
}

/// A context-scoped key naming an in-grant id that no shard holds
/// beside an existing id outside its grant: a single instance checks
/// the grant over the whole request before existence and answers 403,
/// and so does the router - for the cross-context search and for a
/// group's member delta - instead of the first id's 404.
#[test]
fn a_scope_refusal_outranks_an_earlier_missing_id_through_the_router() {
    let ghost = fixed_id("ghost");
    let grants = format!(
        r#"{{"limited": {{"role": "write", "contexts": ["{}", "{ghost}"]}}}}"#,
        fixed_id("sake")
    );
    let keyed = &[
        ("TAGURU_API_TOKENS", "ops:sesame,limited:hush"),
        ("TAGURU_KEY_GRANTS", grants.as_str()),
    ][..];
    let shard_a = Server::start_with_env("router-scope-a", keyed);
    let shard_b = Server::start_with_env("router-scope-b", keyed);
    let router = Server::start_router(
        "router-scope",
        &format!("sake = {}\nglossary = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    for name in ["sake", "glossary"] {
        let header = json!({
            "type": "source", "context_id": fixed_id(name), "id": "seed:create",
            "create": {"name": name},
        });
        let (status, body) = post_import(&router, &format!("{header}\n"), Some("sesame"));
        assert_eq!(status, 200, "{body}");
    }
    let glossary = fixed_id("glossary");
    let search = json!({"context_ids": [ghost, glossary], "cue": "麹"});

    // The single instance's own order, as the reference.
    let (status, body) =
        shard_a.call_with_token("POST", "/recall", Some(search.clone()), Some("hush"));
    assert_eq!(status, 403, "{body}");

    // The out-of-grant id's owner already sits in the router's cache
    // (an admin call touched it), so the router does not probe it on
    // its own way to the held 404 - and still answers its 403.
    let (status, body) = router.call_with_token(
        "GET",
        &format!("/contexts/{glossary}"),
        None,
        Some("sesame"),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = router.call_with_token("POST", "/recall", Some(search), Some("hush"));
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden", "{body}");

    let (status, created) = router.call_with_token(
        "POST",
        "/groups",
        Some(json!({"name": "drinks"})),
        Some("sesame"),
    );
    assert_eq!(status, 200, "{created}");
    let group = created["result"]["id"].as_str().unwrap().to_string();
    let (status, body) = router.call_with_token(
        "PATCH",
        &format!("/groups/{group}"),
        Some(json!({"add_context_ids": [ghost, glossary]})),
        Some("hush"),
    );
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "forbidden", "{body}");

    // Without the out-of-grant id, the missing one is the answer.
    let (status, body) = router.call_with_token(
        "POST",
        "/recall",
        Some(json!({"context_ids": [ghost], "cue": "麹"})),
        Some("hush"),
    );
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["code"], "no_context", "{body}");
}

/// `POST /contexts` through the router refuses the caller first, as a
/// single instance does: no token is a 401 and a context-scoped key a
/// 403 even when the body carries no name or a name no shard owns -
/// cases the router used to answer with its own 400. A caller allowed
/// to create gets the router's own refusals (no name, "no shard
/// owns"), and nothing is created on the way.
#[test]
fn a_create_through_the_router_refuses_the_caller_before_the_body() {
    let grants = format!(
        r#"{{"limited": {{"role": "write", "contexts": ["{}"]}}}}"#,
        fixed_id("sake")
    );
    let keyed = &[
        ("TAGURU_API_TOKENS", "ops:sesame,limited:hush"),
        ("TAGURU_KEY_GRANTS", grants.as_str()),
    ][..];
    let shard_a = Server::start_with_env("router-create-a", keyed);
    let shard_b = Server::start_with_env("router-create-b", keyed);
    let router = Server::start_router(
        "router-create",
        &format!("sake = {}\nglossary = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let unowned = json!({"name": "unmapped"});
    for body in [json!({}), unowned.clone()] {
        let (status, answer) = router.call("POST", "/contexts", Some(body.clone()));
        assert_eq!(status, 401, "{body}: {answer}");
        let (status, answer) =
            router.call_with_token("POST", "/contexts", Some(body.clone()), Some("hush"));
        assert_eq!(status, 403, "{body}: {answer}");
        assert_eq!(answer["code"], "forbidden", "{body}: {answer}");
    }
    // A caller allowed to create gets the router's own refusal for a
    // body it finds no name in - never the body forwarded as is: serde
    // reads a struct from a JSON array too, so a shard could create
    // from what the router cannot route.
    for body in [json!({}), json!(["glossary", "", false, null, null])] {
        let (status, answer) =
            router.call_with_token("POST", "/contexts", Some(body.clone()), Some("sesame"));
        assert_eq!(status, 400, "{body}: {answer}");
        assert!(
            answer["error"]
                .as_str()
                .unwrap_or("")
                .contains("must be JSON carrying the context's name"),
            "{body}: {answer}"
        );
    }
    let (status, answer) =
        router.call_with_token("POST", "/contexts", Some(unowned), Some("sesame"));
    assert_eq!(status, 400, "{answer}");
    assert!(
        answer["error"]
            .as_str()
            .unwrap_or("")
            .contains("no shard owns context 'unmapped'"),
        "{answer}"
    );
    for shard in [&shard_a, &shard_b] {
        let (status, listed) = shard.call_with_token("GET", "/contexts", None, Some("sesame"));
        assert_eq!(status, 200, "{listed}");
        assert_eq!(listed["result"]["total"], 0, "nothing created: {listed}");
    }
}

/// A group write whose body the single-instance extractor would refuse
/// gets that refusal through the router — a non-object body, a member
/// that is not a string — instead of a router panic (500) or a silent
/// drop; and the per-request member cap is judged on the whole list
/// before it is split per shard, so it cannot scale with the shard
/// count. Nothing lands in either case.
#[test]
fn group_writes_refuse_unshaped_bodies_and_overlong_lists_as_one_instance_would() {
    let shard_a = Server::start("gcap-a");
    let shard_b = Server::start("gcap-b");
    let router = Server::start_router(
        "gcap",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let sake = router.create_context("sake");

    // A JSON array is valid JSON and not a group request. (A single
    // instance reads it as a positional struct — serde's doing — and
    // would create the group; the router refuses instead, since a
    // probe to one shard would create it there alone.)
    let (status, refusal) = router.call("POST", "/groups", Some(json!([])));
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["code"], "invalid_argument", "{refusal}");
    assert_eq!(router.ok("GET", "/groups", None)["total"], json!(0));
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.ok("GET", "/groups", None)["total"], json!(0));
    }
    // An id that is not a string is the shard's typed refusal, and one
    // that is not a canonical UUID the router's own 400 — nothing lands
    // either way.
    let (status, refusal) = router.call("POST", "/groups", Some(json!({"name": "g", "id": 42})));
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["code"], "malformed_request", "{refusal}");
    let (status, refusal) = router.call("POST", "/groups", Some(json!({"name": "g", "id": "g"})));
    assert_eq!(status, 400, "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("is not a group id"),
        "{refusal}"
    );
    assert_eq!(router.ok("GET", "/groups", None)["total"], json!(0));

    // A non-string member is refused whole, not dropped — in the
    // shard's own extractor shape (its 422).
    let g = router.create_group("g", Some(json!({"description": "対象"})));
    let (status, refusal) = router.call(
        "PATCH",
        &format!("/groups/{g}"),
        Some(json!({"add_context_ids": [sake, 42]})),
    );
    assert_eq!(status, 422, "{refusal}");
    assert_eq!(refusal["code"], "malformed_request", "{refusal}");
    assert!(
        refusal["error"]
            .as_str()
            .unwrap()
            .contains("add_context_ids[1]"),
        "{refusal}"
    );
    let entry = router.ok("GET", &format!("/groups/{g}"), None);
    assert_eq!(entry["context_ids"], json!([]), "{entry}");

    // 1001 members over two shards: each shard's slice would pass its
    // own cap, so the router judges the whole list.
    let members: Vec<String> = (0..1001)
        .map(|i| format!("00000000-0000-4000-8000-{i:012x}"))
        .collect();
    let (status, refusal) = router.call(
        "PATCH",
        &format!("/groups/{g}"),
        Some(json!({"add_context_ids": members})),
    );
    assert_eq!(status, 400, "{refusal}");
    assert_eq!(refusal["code"], "over_limit", "{refusal}");
    let entry = router.ok("GET", &format!("/groups/{g}"), None);
    assert_eq!(entry["context_ids"], json!([]), "{entry}");
}

/// Ownership probes are requests the shards' rate limiters charge to
/// the caller's key, so the router caches the verdict: a context
/// created through the router is known from its create, one created
/// elsewhere is probed on its first call only, and every later
/// proxied or fan-out call reaches the owner alone — one request, as
/// on a single instance. A router `DELETE` of the context forgets the
/// verdict, so the next call asks the shards again.
#[test]
fn repeated_calls_to_one_context_probe_the_shards_once() {
    let shard_a = Server::start("probe-cache-a");
    let shard_b = Server::start("probe-cache-b");
    let router = Server::start_router(
        "probe-cache",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    // Placed on shard A by name through the router — no probe — and a
    // second context the router has never seen, made on A directly.
    let sake = router.create_context("sake");
    let direct = shard_a.create_context("direct");
    for _ in 0..5 {
        for id in [&sake, &direct] {
            router.ok("GET", &format!("/contexts/{id}"), None);
            router.ok(
                "POST",
                &format!("/contexts/{id}/recall"),
                Some(json!({"cue": "麹"})),
            );
        }
        router.ok(
            "POST",
            "/recall",
            Some(json!({"context_ids": [sake, direct], "cue": "麹"})),
        );
    }
    assert_eq!(
        shard_request_count(&router, &shard_b.base, "http_error"),
        1,
        "only the first call naming the directly-made context may probe shard B \
         (its 404 says 'not here'); the router-made one never probes"
    );
    assert_eq!(shard_request_count(&router, &shard_b.base, "ok"), 0);

    router.ok("DELETE", &format!("/contexts/{sake}"), None);
    let (status, body) = router.call("GET", &format!("/contexts/{sake}"), None);
    assert_eq!(status, 404, "{body}");
    assert_eq!(
        shard_request_count(&router, &shard_b.base, "http_error"),
        2,
        "a deleted context's verdict must be forgotten and re-probed"
    );

    // Deleted behind the router's back: the first search still trusts
    // the cached owner (whose 404 is the answer, as on one instance)
    // and forgets it; the next one asks the shards again.
    shard_a.ok("DELETE", &format!("/contexts/{direct}"), None);
    for expected_probes in [2, 3] {
        let (status, body) = router.call(
            "POST",
            "/recall",
            Some(json!({"context_ids": [direct], "cue": "麹"})),
        );
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["code"], "no_context", "{body}");
        assert_eq!(
            shard_request_count(&router, &shard_b.base, "http_error"),
            expected_probes,
            "a search's stale owner must be forgotten after its 404, and only then"
        );
    }
}

/// `"id": null` is an omitted id to the typed extractor, so the router
/// mints one and broadcasts it: every shard holds the `group` under
/// that one id, each with its own slice of the members.
#[test]
fn a_null_group_id_creates_on_every_shard_under_one_id() {
    let shard_a = Server::start("gnull-a");
    let shard_b = Server::start("gnull-b");
    let router = Server::start_router(
        "gnull",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let sake = router.create_context("sake");
    let row = router.ok(
        "POST",
        "/groups",
        Some(json!({"name": "g", "id": null, "context_ids": [sake]})),
    );
    let id = row["id"].as_str().expect("the created row names its id");
    assert_eq!(shard_a.gx("g"), id, "shard A holds the group under the id");
    assert_eq!(shard_b.gx("g"), id, "shard B holds the group under the id");
    assert_eq!(
        shard_a.ok("GET", &format!("/groups/{id}"), None)["context_ids"],
        json!([sake])
    );
    assert_eq!(
        shard_b.ok("GET", &format!("/groups/{id}"), None)["context_ids"],
        json!([])
    );
    assert_eq!(
        router.ok("GET", &format!("/groups/{id}"), None)["context_ids"],
        json!([sake])
    );
}

/// A v0.9.7 stream converts on the instance that receives it, minting
/// ids there, so the router cannot route it: it refuses whole with a
/// 400 that names where the stream does import, before asking any
/// shard anything.
#[test]
fn a_legacy_import_stream_is_refused_at_the_router_naming_the_alternative() {
    let shard_a = Server::start("legacy-a");
    let shard_b = Server::start("legacy-b");
    let router = Server::start_router(
        "legacy",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let stream = concat!(
        "{\"taguru_batch\": 1, \"context\": \"sake\", \"source\": \"doc\"}\n",
        "{\"subject\": \"a\", \"label\": \"b\", \"object\": \"c\", \"weight\": 1.0}\n",
    );
    for (status, body) in [
        post_import(&router, stream, None),
        post_import_dry_run(&router, stream, None),
    ] {
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["code"], "invalid_argument", "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("v0.9.7"), "{body}");
        assert!(error.contains("single instance"), "{body}");
        assert!(error.contains("each shard directly"), "{body}");
        assert!(error.contains("upgrading-from-0-9-7"), "{body}");
    }
    for shard in [&shard_a, &shard_b] {
        for outcome in ["ok", "http_error"] {
            assert_eq!(
                shard_request_count(&router, &shard.base, outcome),
                0,
                "no shard may be asked about a refused legacy stream"
            );
        }
    }
    assert_eq!(router.ok("GET", "/contexts", None)["total"], json!(0));
}

/// A mid-move stray (one id on two shards) refuses every verb through
/// the router, DELETE included — so the conflict must send the
/// operator to the shard itself, not back to the router. A stray that
/// appears after the router cached the first copy's shard is caught by
/// the next fresh probe (a `group` write), which drops the cached
/// owner so plain proxied calls see the conflict from then on too.
#[test]
fn a_mid_move_conflict_sends_the_operator_to_the_shard() {
    let deterministic = &[("TAGURU_TEST_DETERMINISTIC_IDS", "1")][..];
    let shard_a = Server::start_with_env("conflict-a", deterministic);
    let shard_b = Server::start_with_env("conflict-b", deterministic);
    let router = Server::start_router(
        "conflict",
        &format!("ctx = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let id = shard_a.create_context("ctx");
    // Cached on shard A before the stray exists.
    router.ok("GET", &format!("/contexts/{id}"), None);
    assert_eq!(shard_b.create_context("ctx"), id, "the stray must collide");
    let (status, body) = router.call(
        "POST",
        "/groups",
        Some(json!({"name": "g", "context_ids": [id]})),
    );
    assert_eq!(status, 409, "a group write probes afresh: {body}");
    let (status, body) = router.call("DELETE", &format!("/contexts/{id}"), None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "conflict", "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("DELETE included"), "{body}");
    assert!(error.contains("directly on the shard"), "{body}");
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.call("GET", &format!("/contexts/{id}"), None).0, 200);
    }
}

/// An import never trusts the cache: an id the router last saw on
/// shard A, since deleted there directly, is created where its
/// `create` name routes — and the fresh probe that found it nowhere
/// drops the stale owner, so the next proxied call finds the new copy
/// instead of shard A's 404.
#[test]
fn an_import_past_a_stale_owner_lands_where_its_create_routes() {
    let shard_a = Server::start("stale-import-a");
    let shard_b = Server::start("stale-import-b");
    let router = Server::start_router(
        "stale-import",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let id = shard_a.create_context("sake");
    router.ok("GET", &format!("/contexts/{id}"), None);
    shard_a.ok("DELETE", &format!("/contexts/{id}"), None);
    let header = json!({
        "type": "source", "context_id": id, "id": "doc",
        "create": {"name": "elsewhere"},
    });
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(shard_b.call("GET", &format!("/contexts/{id}"), None).0, 200);
    assert_eq!(shard_a.call("GET", &format!("/contexts/{id}"), None).0, 404);
    let row = router.ok("GET", &format!("/contexts/{id}"), None);
    assert_eq!(row["name"], json!("elsewhere"), "{row}");
}

/// The router re-serializes cross requests before projecting them per
/// shard, which drops the pre-0.10.0 `contexts`/`groups` keys — so it
/// must refuse them itself, as one instance would, rather than forward
/// a request the shards can no longer see was stale.
#[test]
fn the_router_refuses_pre_rename_cross_target_keys() {
    let shard_a = Server::start("xrename-a");
    let shard_b = Server::start("xrename-b");
    let router = Server::start_router(
        "xrename",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    let sake = router.create_context("sake");
    let verbs = [
        ("/recall", json!({"cue": "x"})),
        ("/query", json!({"subject": "x"})),
        ("/sources/search", json!({"query": "x"})),
    ];
    for (path, base) in verbs {
        let mut valid = base.clone();
        valid["context_ids"] = json!([sake]);
        assert_eq!(
            router.call("POST", path, Some(valid.clone())).0,
            200,
            "{path}"
        );
        for (old, new) in [("contexts", "'context_ids'"), ("groups", "'group_ids'")] {
            let mut stale = valid.clone();
            stale[old] = json!(["sake"]);
            let (status, refused) = router.call("POST", path, Some(stale));
            assert_eq!(status, 400, "{path} {old}: {refused}");
            let message = refused["error"].as_str().unwrap();
            assert!(
                message.contains(&format!("'{old}'")) && message.contains(new),
                "{refused}"
            );
        }
    }
}

/// A cached owner that stops answering is forgotten, on the proxy path
/// and on the fan-out path alike: once the context lives on another
/// shard, the next request re-probes and reaches it there, instead of
/// answering 502 (or labeling it unreached) until a map reload.
#[test]
fn an_unreachable_cached_owner_is_forgotten() {
    let shard_a = Server::start("dead-owner-a");
    let shard_b = Server::start("dead-owner-b");
    let router = Server::start_router(
        "dead-owner",
        &format!("sake = {}\n* = {}\n", shard_a.base, shard_b.base),
        &[],
    );
    // Two contexts placed on shard A by name (names need not be unique),
    // and one on shard B; the router caches all three owners.
    let proxied = router.create_context("sake");
    let searched = router.create_context("sake");
    let glossary = router.create_context("glossary");
    for id in [&proxied, &searched, &glossary] {
        router.ok("GET", &format!("/contexts/{id}"), None);
    }

    // Shard A dies; both of its contexts now live on shard B.
    let _ = shard_a.stop_hard();
    shard_b.create_with_id(&proxied, json!({"name": "sake"}));
    shard_b.create_with_id(&searched, json!({"name": "sake"}));

    // Proxy path: one 502 from the cached owner, then the re-probe.
    let path = format!("/contexts/{proxied}");
    assert_eq!(
        router.call("GET", &path, None).0,
        502,
        "the cached owner is down"
    );
    let row = router.ok("GET", &path, None);
    assert_eq!(row["id"], json!(proxied), "re-probed onto shard B: {row}");

    // Fan-out path: the cached owner labels the id unreached once (the
    // envelope's partial), then the next search re-probes and finds it.
    let search = json!({"context_ids": [searched, glossary], "cue": "麹"});
    let (status, first) = router.call("POST", "/recall", Some(search.clone()));
    assert_eq!(status, 200, "{first}");
    assert_eq!(
        first["unreached"][0]["context_ids"],
        json!([searched]),
        "{first}"
    );
    let (status, second) = router.call("POST", "/recall", Some(search));
    assert_eq!(status, 200, "{second}");
    assert!(second.get("unreached").is_none(), "{second}");
}

/// One shard and no `*` fallback: an import `create` block naming a
/// context the map does not route is refused, exactly as with several
/// shards — the router's single-shard shortcut used to skip the
/// existence probe that guards it, so the lone shard created a
/// context `POST /contexts` refuses by the same name. The refusal is
/// that same `invalid_argument`. A routed name still lands.
#[test]
fn a_single_shard_router_refuses_an_import_create_the_map_does_not_route() {
    let shard = Server::start("router-import-one");
    let router = Server::start_router(
        "router-import-one",
        &format!("sake = {}\n", shard.base),
        &[],
    );
    let (status, body) = router.call("POST", "/contexts", Some(json!({"name": "unmapped"})));
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_argument", "{body}");
    let ghost = fixed_id("unmapped");
    let header = json!({
        "type": "source", "context_id": ghost, "id": "seed:create",
        "create": {"name": "unmapped"},
    });
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_argument", "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|error| error.contains("no shard owns context 'unmapped'")),
        "{body}"
    );
    let (status, body) = shard.call("GET", &format!("/contexts/{ghost}"), None);
    assert_eq!(status, 404, "nothing was created on the shard: {body}");

    let header = json!({
        "type": "source", "context_id": fixed_id("sake"), "id": "seed:create",
        "create": {"name": "sake"},
    });
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 200, "{body}");
}

/// ADR 0058 §2.2: an id line is where the router sends first, so a
/// pinned context costs no probe at all — and a line naming the wrong
/// shard is only a hint: that shard's 404 answers once, the router
/// forgets the line, and the next call probes and finds the holder.
#[test]
fn a_pinned_context_needs_no_probe_and_a_wrong_pin_heals_after_one_404() {
    let shard_a = Server::start("pin-a");
    let shard_b = Server::start("pin-b");
    let right = shard_a.create_context("right");
    let wrong = shard_b.create_context("wrong");
    let router = Server::start_router(
        "pin",
        &format!(
            "{right} = {a}\n{wrong} = {a}\n* = {b}\n",
            a = shard_a.base,
            b = shard_b.base
        ),
        &[],
    );
    for _ in 0..3 {
        router.ok("GET", &format!("/contexts/{right}"), None);
        router.ok(
            "POST",
            "/recall",
            Some(json!({"context_ids": [right], "cue": "麹"})),
        );
    }
    assert_eq!(
        shard_request_count(&router, &shard_b.base, "http_error")
            + shard_request_count(&router, &shard_b.base, "ok"),
        0,
        "a pinned context must never probe the other shard"
    );

    let (status, body) = router.call("GET", &format!("/contexts/{wrong}"), None);
    assert_eq!(status, 404, "the pinned shard's own answer: {body}");
    let row = router.ok("GET", &format!("/contexts/{wrong}"), None);
    assert_eq!(row["name"], json!("wrong"), "{row}");
    router.ok("GET", &format!("/contexts/{wrong}"), None);
    assert_eq!(
        shard_request_count(&router, &shard_b.base, "ok"),
        3,
        "one probe found the holder, then two calls went straight to it"
    );
}

/// ADR 0058 §2.3: an id no shard holds lands on its id line's shard,
/// ahead of the line its create name routes to — moving a context is
/// re-pointing one line, not renaming.
#[test]
fn an_import_lands_a_pinned_id_on_its_line_not_where_its_name_routes() {
    let shard_a = Server::start("pin-import-a");
    let shard_b = Server::start("pin-import-b");
    let id = "0190c0de-0000-7000-8000-000000000001";
    let router = Server::start_router(
        "pin-import",
        &format!(
            "{id} = {b}\nsake = {a}\n* = {a}\n",
            a = shard_a.base,
            b = shard_b.base
        ),
        &[],
    );
    let header = json!({
        "type": "source", "context_id": id, "id": "doc",
        "create": {"name": "sake"},
    });
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(shard_b.call("GET", &format!("/contexts/{id}"), None).0, 200);
    assert_eq!(shard_a.call("GET", &format!("/contexts/{id}"), None).0, 404);
}

#[test]
fn a_route_map_saved_with_a_bom_routes_its_first_line() {
    let shard_a = Server::start("bom-map-a");
    let shard_b = Server::start("bom-map-b");

    let named = Server::start_router(
        "bom-map-named",
        &format!(
            "\u{FEFF}alpha = {b}\n* = {a}\n",
            a = shard_a.base,
            b = shard_b.base
        ),
        &[],
    );
    let created = named.ok("POST", "/contexts", Some(json!({"name": "alpha"})));
    let alpha = created["id"].as_str().unwrap();
    assert_eq!(
        shard_b.call("GET", &format!("/contexts/{alpha}"), None).0,
        200
    );
    assert_eq!(
        shard_a.call("GET", &format!("/contexts/{alpha}"), None).0,
        404
    );

    let id = "0190c0de-0000-7000-8000-000000000001";
    let pinned = Server::start_router(
        "bom-map-pinned",
        &format!(
            "\u{FEFF}{id} = {b}\n* = {a}\n",
            a = shard_a.base,
            b = shard_b.base
        ),
        &[],
    );
    let header = json!({
        "type": "source", "context_id": id, "id": "doc",
        "create": {"name": "beta"},
    });
    let (status, body) = post_import(&pinned, &format!("{header}\n"), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(shard_b.call("GET", &format!("/contexts/{id}"), None).0, 200);
    assert_eq!(shard_a.call("GET", &format!("/contexts/{id}"), None).0, 404);
}

/// ADR 0058 §2.2: a write that PLACES data refuses an id one shard
/// holds while the map pins it to another — the move is half-done, and
/// either shard would be a silent guess. Nothing lands anywhere.
#[test]
fn an_id_held_away_from_its_pin_refuses_imports_and_group_writes() {
    let shard_a = Server::start("pin-conflict-a");
    let shard_b = Server::start("pin-conflict-b");
    let id = shard_a.create_context("sake");
    // On its own line's shard: writes go through as before.
    let fine = shard_b.create_context("fine");
    // No `*`: the create name below routes nowhere, which must not let
    // the import skip the pin check.
    let router = Server::start_router(
        "pin-conflict",
        &format!(
            "{id} = {b}\n{fine} = {b}\nother = {a}\n",
            a = shard_a.base,
            b = shard_b.base
        ),
        &[],
    );
    let header = json!({
        "type": "source", "context_id": id, "id": "doc",
        "create": {"name": "unrouted"},
    });
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "conflict", "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.contains(&shard_a.base), "names the holder: {body}");
    assert!(error.contains(&shard_b.base), "names the pin: {body}");
    assert!(error.contains("nothing was applied"), "{body}");
    let (status, body) = router.call(
        "POST",
        "/groups",
        Some(json!({"name": "g", "context_ids": [id]})),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "conflict", "{body}");
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.ok("GET", "/groups", None)["total"], json!(0));
    }
    let sources = shard_a.ok("GET", &format!("/contexts/{id}/sources"), None);
    assert_eq!(sources["total"], json!(0), "{sources}");
    // A schema record and a group record with no batch beside them take
    // their own placement paths, which must check the pin as well.
    let schema = format!(
        "{{\"type\": \"schema\", \"context_id\": \"{id}\", \"mode\": \"warn\", \
         \"closed_labels\": false, \"types\": {{}}, \"relations\": {{}}}}\n"
    );
    let group = format!(
        "{{\"type\": \"group\", \"id\": \"00000000-0000-4000-9000-670000000001\", \
         \"name\": \"g\", \"context_ids\": [\"{id}\"]}}\n"
    );
    for stream in [schema, group] {
        let (status, body) = post_import(&router, &stream, None);
        assert_eq!(status, 409, "{stream}: {body}");
        assert_eq!(body["code"], "conflict", "{body}");
    }
    let (status, body) = shard_a.call("GET", &format!("/contexts/{id}/schema"), None);
    assert_eq!(status, 404, "no schema landed on the holder: {body}");
    for shard in [&shard_a, &shard_b] {
        assert_eq!(shard.ok("GET", "/groups", None)["total"], json!(0));
    }

    let header = json!({"type": "source", "context_id": fine, "id": "doc"});
    let (status, body) = post_import(&router, &format!("{header}\n"), None);
    assert_eq!(status, 200, "a pin that matches its holder places: {body}");
    router.ok(
        "POST",
        "/groups",
        Some(json!({"name": "g", "context_ids": [fine]})),
    );
    assert_eq!(shard_b.ok("GET", "/groups", None)["total"], json!(1));
}

/// ADR 0058 §2.4: of a stray listed by two shards, the copy on the
/// id line's shard is the row — ahead of where its name would route.
#[test]
fn a_listed_stray_keeps_the_copy_its_id_line_names() {
    let deterministic = &[("TAGURU_TEST_DETERMINISTIC_IDS", "1")][..];
    let shard_a = Server::start_with_env("pin-stray-a", deterministic);
    let shard_b = Server::start_with_env("pin-stray-b", deterministic);
    for (shard, tag) in [(&shard_a, "A"), (&shard_b, "B")] {
        shard.ok(
            "POST",
            "/contexts",
            Some(json!({"name": "ctx", "description": format!("ctx@{tag}")})),
        );
    }
    let id = shard_a.cx("ctx");
    assert_eq!(shard_b.cx("ctx"), id, "the seeded stray must collide");
    for (map, expected) in [
        (format!("ctx = {}\n", shard_a.base), "ctx@A"),
        (
            format!("ctx = {}\n{id} = {}\n", shard_a.base, shard_b.base),
            "ctx@B",
        ),
    ] {
        let router = Server::start_router("pin-stray", &map, &[]);
        let listing = router.ok("GET", "/contexts", None);
        assert_eq!(listing["total"], json!(1), "{listing}");
        assert_eq!(
            listing["contexts"][0]["description"],
            json!(expected),
            "{map}: {listing}"
        );
    }
}

/// A `semantic_floor` too large for `f32` reaches the shards clamped,
/// not dropped: the router answers as one instance would (#1289).
#[test]
fn an_out_of_range_semantic_floor_through_the_router_is_clamped_not_dropped() {
    let provider = crate::passages::spawn_fruity_embeddings();
    let shard = Server::start_with_env(
        "router-extreme-floor-shard",
        &[
            ("TAGURU_EMBED_URL", provider.as_str()),
            ("TAGURU_EMBED_MODEL", "fruity-model"),
            ("TAGURU_EMBED_PASSAGES", "1"),
        ],
    );
    let id = shard.create_context("fruit");
    shard.ok(
        "POST",
        &format!("/contexts/{id}/sources"),
        Some(json!({"passages": {"docs/apple.md": "りんごは真っ赤に実った。"}})),
    );
    shard.ok("POST", &format!("/contexts/{id}/embeddings/refresh"), None);
    let router = Server::start_router(
        "router-extreme-floor",
        &format!("fruit = {}\n", shard.base),
        &[],
    );

    for (sent, applied) in [(1e39, 1.0), (-1e39, 0.0)] {
        let page = router.ok(
            "POST",
            "/sources/search",
            Some(json!({"context_ids": [id], "query": "みかん", "semantic_floor": sent})),
        );
        assert_eq!(
            page["plan"]["contexts"][0]["lanes"]["vector"]["floor"],
            json!(applied),
            "a floor of {sent}: {page}"
        );
    }
}

const MUTE_SHARD_BUDGET: Duration = Duration::from_secs(4);
const MUTE_SHARD_BUDGET_ENV: &[(&str, &str)] = &[("TAGURU_REQUEST_TIMEOUT_SECS", "4")];
const NOT_ASKED_AGAIN: &str = "gave an earlier probe no answer, not asked again yet";

fn timed<T>(call: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let answer = call();
    (answer, started.elapsed())
}

fn koji_edge(object: &str) -> Value {
    json!([{"subject": "麹", "label": "関わる", "object": object, "weight": 1.0, "source_id": "s"}])
}

fn healthy_shard_beside_a_mute_one(tag: &str) -> (Server, MuteShard, Server, String, String) {
    let healthy = Server::start(&format!("{tag}-healthy"));
    let mute = MuteShard::start();
    let on_mute = fixed_id(&format!("{tag}-on-mute"));
    let router = Server::start_router(
        tag,
        &format!("sake = {}\n{on_mute} = {}\n", healthy.base, mute.endpoint),
        MUTE_SHARD_BUDGET_ENV,
    );
    let sake = router.create_context("sake");
    router.ok(
        "POST",
        &format!("/contexts/{sake}/associations"),
        Some(koji_edge("酒")),
    );
    (healthy, mute, router, sake, on_mute)
}

#[test]
fn a_shard_that_never_answers_is_labeled_unreached_from_the_first_search_to_the_tenth() {
    let (_healthy, mute, router, sake, on_mute) = healthy_shard_beside_a_mute_one("mute-search");
    let search = json!({"context_ids": [sake, on_mute], "cue": "麹"});
    let mut took = Vec::new();
    for round in 0..10 {
        let ((status, body), elapsed) =
            timed(|| router.call("POST", "/recall", Some(search.clone())));
        assert_eq!(status, 200, "search {round}: {body}");
        assert_eq!(body["result"]["total"], 1, "search {round}: {body}");
        assert_eq!(
            body["unreached"].as_array().map(Vec::len),
            Some(1),
            "search {round}: {body}"
        );
        assert_eq!(
            body["unreached"][0]["shard"],
            json!(mute.endpoint),
            "{body}"
        );
        assert_eq!(
            body["unreached"][0]["context_ids"],
            json!([on_mute]),
            "search {round}: {body}"
        );
        if round == 0 {
            assert!(
                body["unreached"][0]["error"]
                    .as_str()
                    .unwrap()
                    .contains("no answer within"),
                "{body}"
            );
        } else {
            assert_eq!(
                body["unreached"][0]["error"],
                json!(NOT_ASKED_AGAIN),
                "search {round}: {body}"
            );
        }
        took.push(elapsed);
    }
    assert!(took[1..].iter().all(|later| *later <= took[0]), "{took:?}");
}

fn fleet_whose_probes_outlast_the_silence_of_a_mute_shard(
    tag: &str,
) -> (Server, MuteShard, FakeShard, Server, Vec<String>) {
    let healthy = Server::start(&format!("{tag}-healthy"));
    let mute = MuteShard::start();
    let slow = FakeShard::start_answering_after(
        MUTE_SHARD_BUDGET / 10,
        404,
        json!({"status": "error", "time": 0.0, "code": "no_context", "error": "not found"}),
    );
    let probed: Vec<String> = (0..4)
        .map(|index| fixed_id(&format!("{tag}-probed-{index}")))
        .collect();
    let id_lines: String = probed
        .iter()
        .map(|id| format!("{id} = {}\n", healthy.base))
        .collect();
    let router = Server::start_router(
        tag,
        &format!(
            "{id_lines}sake = {}\n* = {}\nslow = {}\n",
            healthy.base, mute.endpoint, slow.endpoint
        ),
        MUTE_SHARD_BUDGET_ENV,
    );
    (healthy, mute, slow, router, probed)
}

#[test]
fn a_search_whose_probes_outlast_the_silence_does_not_wait_for_the_mute_shard_again() {
    let (_healthy, mute, _slow, router, _) =
        fleet_whose_probes_outlast_the_silence_of_a_mute_shard("mute-outlasted-search");
    let sake = router.create_context("sake");
    let nowhere = (0..4).map(|index| fixed_id(&format!("mute-outlasted-nowhere-{index}")));
    let context_ids: Vec<String> = std::iter::once(sake).chain(nowhere).collect();
    let (status, body) = router.call(
        "POST",
        "/recall",
        Some(json!({"context_ids": context_ids, "cue": "麹"})),
    );
    assert_eq!(status, 200, "{body}");
    let unreached = body["unreached"].as_array().unwrap();
    let mute_entry = unreached
        .iter()
        .find(|entry| entry["shard"] == json!(mute.endpoint))
        .unwrap_or_else(|| panic!("{body}"));
    assert_eq!(mute_entry["context_ids"], json!(context_ids[1..]), "{body}");
    assert_eq!(mute_entry["error"], json!(NOT_ASKED_AGAIN), "{body}");
}

#[test]
fn a_group_write_whose_probes_outlast_the_silence_is_refused_before_any_shard_applies_it() {
    let (healthy, mute, _slow, router, members) =
        fleet_whose_probes_outlast_the_silence_of_a_mute_shard("mute-outlasted-group");
    for (index, id) in members.iter().enumerate() {
        healthy.create_with_id(id, json!({"name": format!("sake-{index}")}));
    }
    let (status, body) = router.call(
        "POST",
        "/groups",
        Some(json!({"name": "brewing", "context_ids": members})),
    );
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains(&mute.endpoint),
        "{body}"
    );
    let listed = healthy.ok("GET", "/groups", None);
    assert_eq!(listed["total"], 0, "{listed}");
}

#[test]
fn a_shard_that_never_answers_holds_up_no_request_the_healthy_shard_can_answer() {
    let (healthy, _mute, router, sake, on_mute) = healthy_shard_beside_a_mute_one("mute-bystander");
    let (status, body) = router.call(
        "POST",
        "/recall",
        Some(json!({"context_ids": [sake, on_mute], "cue": "麹"})),
    );
    assert_eq!(status, 200, "{body}");
    let unhurried = MUTE_SHARD_BUDGET / 2;

    let ((status, body), elapsed) = timed(|| {
        router.call(
            "POST",
            "/recall",
            Some(json!({"context_ids": [sake], "cue": "麹"})),
        )
    });
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["result"]["total"], 1, "{body}");
    assert!(body.get("unreached").is_none(), "{body}");
    assert!(elapsed < unhurried, "{elapsed:?}");

    let stream = format!(
        "{{\"type\": \"source\", \"context_id\": \"{sake}\", \"id\": \"doc\"}}\n\
         {{\"subject\": \"麹\", \"label\": \"関わる\", \"object\": \"味噌\", \"weight\": 1.0}}\n"
    );
    for round in 0..2 {
        let ((status, body), elapsed) = timed(|| post_import(&router, &stream, None));
        assert_eq!(status, 200, "import {round}: {body}");
        assert!(elapsed < unhurried, "import {round}: {elapsed:?}");
    }
    let page = healthy.ok(
        "POST",
        &format!("/contexts/{sake}/query"),
        Some(json!({"object": "味噌"})),
    );
    assert_eq!(page["total"], 1, "{page}");

    let ((status, body), elapsed) =
        timed(|| router.call("GET", &format!("/contexts/{sake}"), None));
    assert_eq!(status, 200, "{body}");
    assert!(elapsed < unhurried, "{elapsed:?}");
}

#[test]
fn a_write_whose_owner_only_a_mute_shard_could_name_is_refused_and_lands_on_no_shard() {
    let (healthy, mute, router, _sake, _on_mute) = healthy_shard_beside_a_mute_one("mute-unknown");
    let unknown = fixed_id("mute-unknown-owner");
    let unhurried = MUTE_SHARD_BUDGET / 2;

    let ((status, body), elapsed) = timed(|| {
        router.call(
            "POST",
            &format!("/contexts/{unknown}/associations"),
            Some(koji_edge("醤油")),
        )
    });
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains(&mute.endpoint),
        "{body}"
    );
    assert!(elapsed < unhurried, "{elapsed:?}");

    let header = json!({
        "type": "source", "context_id": unknown, "id": "doc", "create": {"name": "sake"},
    });
    let ((status, body), elapsed) = timed(|| post_import(&router, &format!("{header}\n"), None));
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(elapsed < unhurried, "{elapsed:?}");

    let (status, body) = healthy.call("GET", &format!("/contexts/{unknown}"), None);
    assert_eq!(status, 404, "{body}");
}

#[test]
fn a_group_write_that_finds_a_mute_shard_is_refused_before_any_shard_applies_it() {
    let (healthy, mute, router, sake, _on_mute) = healthy_shard_beside_a_mute_one("mute-group");
    let ((status, body), elapsed) = timed(|| {
        router.call(
            "POST",
            "/groups",
            Some(json!({"name": "brewing", "context_ids": [sake]})),
        )
    });
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains(&mute.endpoint),
        "{body}"
    );
    assert!(elapsed < MUTE_SHARD_BUDGET / 2, "{elapsed:?}");
    let listed = healthy.ok("GET", "/groups", None);
    assert_eq!(listed["total"], 0, "{listed}");
}

fn context_held_beside(tag: &str, other_endpoint: &str, pinned: bool) -> (Server, Server, String) {
    let holder = Server::start(&format!("{tag}-holder"));
    let id = fixed_id(&format!("{tag}-context"));
    holder.create_with_id(&id, json!({"name": "sake"}));
    let pin = if pinned {
        format!("{id} = {}\n", holder.base)
    } else {
        String::new()
    };
    let router = Server::start_router(
        tag,
        &format!("{pin}sake = {}\n* = {other_endpoint}\n", holder.base),
        MUTE_SHARD_BUDGET_ENV,
    );
    (holder, router, id)
}

fn import_of_one_edge(context_id: &str, object: &str) -> String {
    format!(
        "{}\n{}\n",
        json!({"type": "source", "context_id": context_id, "id": "doc"}),
        json!({"subject": "麹", "label": "関わる", "object": object, "weight": 1.0})
    )
}

fn assert_no_edges(holder: &Server, id: &str) {
    let page = holder.ok(
        "POST",
        &format!("/contexts/{id}/query"),
        Some(json!({"subject": "麹"})),
    );
    assert_eq!(page["total"], 0, "{page}");
}

#[test]
fn a_write_is_refused_while_a_second_copy_may_sit_on_a_shard_that_gave_no_answer() {
    let mute = MuteShard::start();
    let (holder, router, id) = context_held_beside("mute-stray", &mute.endpoint, false);
    let write = format!("/contexts/{id}/associations");
    let unhurried = MUTE_SHARD_BUDGET / 2;
    for round in 0..3 {
        let answers = [
            timed(|| router.call("POST", &write, Some(koji_edge("酒")))),
            timed(|| post_import(&router, &import_of_one_edge(&id, "酒"), None)),
            timed(|| router.call("DELETE", &format!("/contexts/{id}"), None)),
        ];
        for ((status, body), elapsed) in answers {
            assert_eq!(status, 502, "round {round}: {body}");
            assert_eq!(body["code"], "shard_unreachable", "{body}");
            let error = body["error"].as_str().unwrap();
            assert!(error.contains(&holder.base), "{body}");
            assert!(error.contains(&mute.endpoint), "{body}");
            assert!(elapsed < unhurried, "round {round}: {elapsed:?}");
        }
    }
    assert_no_edges(&holder, &id);

    mute.answer_every_request_with(json!({
        "status": "ok", "time": 0.0, "result": {"id": id, "name": "sake"},
    }));
    let mut refusal = Value::Null;
    eventually(
        Duration::from_secs(20),
        "the second copy to be reported",
        || {
            let (status, body) = router.call("POST", &write, Some(koji_edge("味噌")));
            assert_ne!(status, 200, "{body}");
            refusal = body;
            status == 409
        },
    );
    assert_eq!(refusal["code"], "conflict", "{refusal}");
    assert_no_edges(&holder, &id);
}

#[test]
fn a_group_naming_a_context_with_a_possible_second_copy_is_created_on_no_shard() {
    let mute = MuteShard::start();
    let (holder, router, id) = context_held_beside("mute-member", &mute.endpoint, false);
    let (status, body) = router.call(
        "POST",
        "/groups",
        Some(json!({"name": "kura", "context_ids": [id]})),
    );
    assert_eq!(status, 502, "{body}");
    assert_eq!(body["code"], "shard_unreachable", "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("second copy"),
        "{body}"
    );
    let listing = holder.ok("GET", "/groups", None);
    assert_eq!(listing["total"], 0, "{listing}");
}

#[test]
fn a_write_never_lands_beside_a_copy_on_a_shard_slower_than_the_probe() {
    let slow = FakeShard::start_answering_after(
        Duration::from_millis(2500),
        200,
        json!({"status": "ok", "time": 0.0, "result": {"id": "copy", "name": "sake"}}),
    );
    let (holder, router, id) = context_held_beside("slow-stray", &slow.endpoint, false);
    for round in 0..4 {
        let (status, body) = router.call(
            "POST",
            &format!("/contexts/{id}/associations"),
            Some(koji_edge("酒")),
        );
        assert_eq!(status, 502, "write {round}: {body}");
    }
    assert_no_edges(&holder, &id);
}

#[test]
fn reads_of_a_context_go_to_its_holder_while_another_shard_gives_no_answer() {
    let mute = MuteShard::start();
    let (holder, router, id) = context_held_beside("mute-reads", &mute.endpoint, false);
    holder.ok(
        "POST",
        &format!("/contexts/{id}/associations"),
        Some(koji_edge("酒")),
    );
    let unhurried = MUTE_SHARD_BUDGET / 2;
    for round in 0..3 {
        let answers = [
            timed(|| {
                router.call(
                    "POST",
                    "/recall",
                    Some(json!({"context_ids": [id], "cue": "麹"})),
                )
            }),
            timed(|| {
                router.call(
                    "POST",
                    &format!("/contexts/{id}/query"),
                    Some(json!({"subject": "麹"})),
                )
            }),
            timed(|| router.call("GET", &format!("/contexts/{id}"), None)),
        ];
        for ((status, body), elapsed) in answers {
            assert_eq!(status, 200, "round {round}: {body}");
            assert!(elapsed < unhurried, "round {round}: {elapsed:?}");
        }
    }
}

#[test]
fn an_id_line_naming_the_holder_lets_writes_through_beside_a_shard_that_gives_no_answer() {
    let mute = MuteShard::start();
    let (holder, router, id) = context_held_beside("mute-pinned", &mute.endpoint, true);
    let (status, body) = router.call(
        "POST",
        &format!("/contexts/{id}/associations"),
        Some(koji_edge("酒")),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = post_import(&router, &import_of_one_edge(&id, "味噌"), None);
    assert_eq!(status, 200, "{body}");
    let page = holder.ok(
        "POST",
        &format!("/contexts/{id}/query"),
        Some(json!({"subject": "麹"})),
    );
    assert_eq!(page["total"], 2, "{page}");
}

#[test]
fn a_shard_that_starts_answering_is_asked_again() {
    let healthy = Server::start("mute-revived-healthy");
    let mute = MuteShard::start();
    let router = Server::start_router(
        "mute-revived",
        &format!("sake = {}\n* = {}\n", healthy.base, mute.endpoint),
        MUTE_SHARD_BUDGET_ENV,
    );
    let sake = router.create_context("sake");
    router.ok(
        "POST",
        &format!("/contexts/{sake}/associations"),
        Some(koji_edge("酒")),
    );
    let revived_id = fixed_id("mute-revived-context");
    let write = format!("/contexts/{revived_id}/associations");
    let (status, body) = router.call("POST", &write, Some(koji_edge("味醂")));
    assert_eq!(status, 502, "{body}");

    mute.answer_every_request_with(json!({
        "status": "ok", "time": 0.0,
        "result": {"total": 0, "matches": [], "plan": {"context_ids": [revived_id]}},
    }));

    eventually(
        Duration::from_secs(20),
        "the revived shard to take the write",
        || router.call("POST", &write, Some(koji_edge("味醂"))).0 == 200,
    );
    let (status, body) = router.call(
        "POST",
        "/recall",
        Some(json!({"context_ids": [sake, revived_id], "cue": "麹"})),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.get("unreached").is_none(), "{body}");
    assert_eq!(
        body["result"]["plan"]["context_ids"],
        json!([sake, revived_id]),
        "{body}"
    );
}

#[test]
fn a_slow_shard_that_answers_inside_its_share_of_the_budget_is_searched() {
    let healthy = Server::start("slow-shard-healthy");
    let on_slow = fixed_id("slow-shard-context");
    let slow = FakeShard::start_answering_after(
        Duration::from_millis(300),
        200,
        json!({
            "status": "ok", "time": 0.0,
            "result": {"total": 0, "matches": [], "plan": {"context_ids": [on_slow]}},
        }),
    );
    let router = Server::start_router(
        "slow-shard",
        &format!("sake = {}\n* = {}\n", healthy.base, slow.endpoint),
        MUTE_SHARD_BUDGET_ENV,
    );
    let sake = router.create_context("sake");
    for asked_of_the_slow_shard in [2, 3] {
        let (status, body) = router.call(
            "POST",
            "/recall",
            Some(json!({"context_ids": [sake, on_slow], "cue": "麹"})),
        );
        assert_eq!(status, 200, "{body}");
        assert!(body.get("unreached").is_none(), "{body}");
        assert_eq!(
            body["result"]["plan"]["context_ids"],
            json!([sake, on_slow]),
            "{body}"
        );
        assert_eq!(slow.requests().len(), asked_of_the_slow_shard);
    }
}

#[test]
fn a_shard_that_refuses_connections_is_labeled_at_once_in_search_after_search() {
    let healthy = Server::start("refusing-shard-healthy");
    let refusing = {
        let closed_at_once = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", closed_at_once.local_addr().unwrap())
    };
    let on_refusing = fixed_id("refusing-shard-context");
    let router = Server::start_router(
        "refusing-shard",
        &format!("sake = {}\n{on_refusing} = {refusing}\n", healthy.base),
        MUTE_SHARD_BUDGET_ENV,
    );
    let sake = router.create_context("sake");
    for round in 0..3 {
        let ((status, body), elapsed) = timed(|| {
            router.call(
                "POST",
                "/recall",
                Some(json!({"context_ids": [sake, on_refusing], "cue": "麹"})),
            )
        });
        assert_eq!(status, 200, "search {round}: {body}");
        assert_eq!(body["unreached"][0]["shard"], json!(refusing), "{body}");
        assert_eq!(
            body["unreached"][0]["context_ids"],
            json!([on_refusing]),
            "search {round}: {body}"
        );
        let error = body["unreached"][0]["error"].as_str().unwrap();
        assert!(error.starts_with("error sending request"), "{body}");
        assert!(!error.contains("no answer"), "{body}");
        assert!(
            elapsed < MUTE_SHARD_BUDGET / 4,
            "search {round}: {elapsed:?}"
        );
    }
}

#[test]
fn a_call_only_a_mute_shard_can_answer_ends_with_the_budget() {
    let mute = MuteShard::start();
    let on_mute = fixed_id("mute-only-context");
    let router = Server::start_router(
        "mute-only",
        &format!("{on_mute} = {}\n", mute.endpoint),
        &[("TAGURU_REQUEST_TIMEOUT_SECS", "1")],
    );
    let ((status, body), elapsed) =
        timed(|| router.call("GET", &format!("/contexts/{on_mute}"), None));
    assert!(status == 408 || status == 502, "{status} {body}");
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
}
