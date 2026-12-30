//! `taguru router` (`route` is a deprecated alias, issue #248 item 9):
//! a stateless scatter-gather router over sharded
//! instances (issue #130) — the write-scaling leg beside the replica
//! pool's read scaling. One URL serves the whole HTTP surface over a
//! static `context`→shard map; `groups` and multi-`context` search
//! span shards with the exact single-instance merge semantics.
//!
//! **What the router is.** A mode of the same binary with no data
//! directory, no lock, and no durable state of any kind — run as many
//! as the load balancer wants. Config is one file (`TAGURU_ROUTE_MAP`,
//! ADR 0058) of two kinds of line plus an optional `* = shard-url`
//! fallback. A `context-id = shard-url` line says which shard holds an
//! existing `context` — a hint the router sends to first, checked by
//! the shards before data is placed, and where an import of that id
//! lands when no shard holds it. A `name = shard-url` line decides
//! where a NEW `context` lands, by the display name a `POST /contexts`
//! body or an import header's `create` block carries; `*` takes the
//! names no line lists. The map hot-reloads
//! (issue #515) exactly like the keyring: SIGHUP, or the map file's
//! own content-digest watch (~5s), swaps it at runtime — a broken
//! edit is refused whole and the old map keeps serving; requests
//! already in flight finish on the snapshot they started with.
//! Moving a `context` between shards, in order: quiesce its writes,
//! `taguru export` it, DELETE it through the router (the old shard
//! drops it — and sweeps it from its `group` projections), point its
//! id line at the new shard, then re-import through the router (the
//! id line now places it there). The
//! delete must precede the re-import (a copy left on the old shard
//! keeps answering that shard's slice of every `group` fan-out —
//! duplicate hits, not just a stale listing — and makes the id a
//! mid-move stray every routed verb refuses), and EVERY router must
//! have reloaded first too: one still holding the old map would route
//! the re-import back to the old shard.
//!
//! **Routing.** Paths and bodies name `contexts` by id (#964). An id
//! the map has no line for is asked of the shards: one
//! `GET /contexts/{id}` per shard, with the caller's own credentials
//! ([`proxy::locate_owner`]; a single-shard map skips it). Each probe
//! is a request every shard's rate limiter charges to the caller's
//! key, so the verdict is cached per map snapshot (seeded with the
//! map's id lines, filled by a probe every shard answered or by a
//! router create, forgotten
//! on the owner's 404/409, on a router DELETE, and with every reload):
//! a steady-state call costs the owner one request, as on a single
//! instance, and only the first touch of an unpinned id costs one
//! probe per shard (every touch, while a shard cannot be asked; a write
//! beside a shard that gives no answer is refused unless the owner is
//! known). `group` writes and `/import` always probe
//! ([`proxy::probe_placement`]) — they place data by the verdict, and a
//! stale one would misplace it — and refuse an id held away from its
//! id line. `context`-scoped
//! verbs proxy verbatim (streamed both ways) to the owning shard, so
//! their responses — including error shapes, 404s, and exports — are
//! the shard's own bytes. `/import` splits the batch stream by each
//! batch's `context_id` (the shard holding the id, else its id line's
//! shard, else the shard the first batch's `create.name` routes to),
//! validates the WHOLE stream
//! first with the same parser the shard runs, and dry-run-preflights
//! every chunk so a stream the single instance would refuse whole is
//! refused whole here too, with nothing applied. A v0.9.7 stream is
//! refused outright: its conversion mints ids on the instance that
//! receives it, so no two shards would agree on them.
//!
//! **Scatter-gather.** `POST /recall`, `/query`, and `/sources/search`
//! fan out to the shards owning the named `context_ids` (all shards
//! when `group_ids` are named) and merge exactly as one instance merges its own
//! `contexts`: the graph verbs by [`crate::api::cross_rank`] (one weight
//! scale, `context`/subject/label/object tiebreak) with `total` summed;
//! the passage verb by per-`context` rank interleaving. Cursors need no
//! composition at all: the `after` cursor is anchored on the last
//! match itself, not on any per-instance position, so the router
//! forwards it verbatim and every shard resumes past the same point.
//!
//! **Groups.** Every `group` exists on every shard under one id; each
//! shard's copy holds the member `contexts` that live on that shard
//! (placed by probing, as above), while
//! child-`group` edges are broadcast whole — identical nesting structure
//! everywhere, so cycle and depth verdicts cannot differ, and a
//! `group`'s transitive closure on one shard is exactly the global
//! closure's slice for that shard. `group` writes rewrite the member
//! lists per shard and broadcast sequentially; reads union the
//! projections. A search naming a `group` therefore just names it to
//! every shard — no expansion round trip.
//!
//! **Partial failure.** A shard that ANSWERS an error fails the whole
//! request, exactly as one failing `context` fails a single instance's
//! cross-`context` search. A shard that cannot be REACHED (connect,
//! timeout, mid-body) degrades the fan-out verbs to labeled partial
//! results: the envelope gains `"unreached": [{shard, context_ids,
//! error}]`, omitted entirely when every shard answered — the same
//! field reaches MCP tool results, whose text is this JSON. Group reads
//! and writes never serve partials (a partially-unioned group would
//! look complete); they answer 502 `shard_unreachable` instead.
//!
//! **Auth is pass-through.** The router forwards `Authorization`
//! verbatim and holds no key store — shards keep enforcing keys,
//! grants, and rate limits, so keyrings must agree across shards.
//! Setting TAGURU_API_TOKEN(S)/TAGURU_KEY_GRANTS on the router is a
//! boot refusal, not a silent no-op: an operator who set them expected
//! enforcement that would not happen. OAuth (TAGURU_PUBLIC_URL) is
//! refused the same way: consent and registration are durable state a
//! stateless fleet cannot hold. `POST /mcp` itself works fully — the
//! same in-process dispatch the server uses, over these proxy routes,
//! with the caller's bearer re-attached to every dispatched call.
//!
//! **Known divergences from one instance, on purpose:**
//! - A group write that shard k refuses or fails leaves shards <k
//!   applied; a single instance applies nothing. A missing grant is
//!   not such a refusal: every shard judges it before the first one
//!   applies, so only a member added in between can still split
//!   the write. A retried PATCH converges. A create converges only
//!   when retried under the same id: a retry without one mints a new
//!   id, so finish with the id the refusal reports, or DELETE it when
//!   the router minted it.
//! - Multi-shard import refusals that survive preflight (mid-apply IO)
//!   number batches within the failing chunk, not the whole stream.
//! - `/metrics` is router-shaped (`taguru_router_*`), not server-shaped.
//! - An id held by two shards (a mid-move stray) is refused with 409
//!   on every routed verb, DELETE included; the stray is deleted on
//!   its shard directly. A cached owner can mask a stray that appears
//!   later, until that owner answers 404/409 or the map reloads.
//! - A cached owner that lost the id outside this router (deleted on
//!   the shard directly, or through another router) answers that one
//!   call with its own 404; the router forgets it and re-probes next.
//! - Renaming a context through the router works, but the map keeps
//!   placing NEW contexts by the names it lists — it never moves one.
//! - `/contexts/{id}/promote` (ADR 0018) proxies whole to the shard
//!   owning the scratch `{id}`, so a destination held by another
//!   shard refuses there (`no_context`) — promotion through the
//!   router requires the pair on one shard. Cross-shard moves stay
//!   what they were: export, delete, remap, re-import.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use taguru::deadline::Deadline;
use tokio::net::TcpListener;
use tower_http::catch_panic::CatchPanicLayer;
use tracing::{Instrument as _, info, warn};

use crate::api::{self, ErrorCode};
use crate::env::{
    DEFAULT_MAX_BODY_BYTES, DEFAULT_MCP_MAX_RESULT_BYTES, env_number, resolve_body_bytes,
    resolve_mcp_max_result_bytes, resolve_timeout_secs,
};

#[path = "route/config.rs"]
mod config;
#[path = "route/cross.rs"]
mod cross;
#[path = "route/endpoints.rs"]
mod endpoints;
#[path = "route/groups.rs"]
mod groups;
#[path = "route/import.rs"]
mod import;
#[path = "route/maintenance.rs"]
mod maintenance;
#[path = "route/proxy.rs"]
mod proxy;
#[path = "route/scatter.rs"]
mod scatter;
#[path = "route/server.rs"]
mod server;
#[path = "route/state.rs"]
mod state;

use config::{RequestMap, RouteMap};
use cross::{cross_query, cross_recall, cross_search_passages, merge_contexts};
use endpoints::{health, proxy_protocol, render_metrics};
use groups::{
    create_group_broadcast, delete_group_broadcast, export_group_union, full_path, merge_groups,
    rename_group_broadcast, union_group, update_group_broadcast,
};
use import::route_import;
use maintenance::{broadcast_flush, broadcast_maintenance};
use proxy::{
    FirstRefusal, Located, ask_shards, forgets_owner, locate_owner, probe_owner, probe_placement,
    proxy_context_root, proxy_context_sub,
};
#[cfg(test)]
use scatter::abort_rank;
use scatter::{gather, plan_scatter, shard_body};
pub(crate) use server::run;
use server::{FAN_OUT_SHARE, PROBE_SHARE, budget, share_of_budget};
use state::{RouterInner, RouterMetrics, RouterState, Unanswered, inject_current_trace};

/// One reached shard's answer, body buffered — the fan-out verbs all
/// carry small JSON bodies. The streaming path ([`proxy_to_shard`])
/// never builds one of these.
struct ShardAnswer {
    status: StatusCode,
    body: Bytes,
}

/// The envelope every shard success wraps its result in; the router
/// re-wraps merged results in its own (see [`RouterResponse`]).
#[derive(Deserialize)]
struct ShardEnvelope<T> {
    result: T,
}

/// The single-instance `{result, status, time}` envelope plus the one
/// router-only field: which shards could not be reached. Serializes
/// byte-identically to the single instance whenever `unreached` is
/// empty — the field vanishes entirely.
#[derive(Serialize)]
struct RouterResponse<T: Serialize> {
    result: T,
    status: &'static str,
    time: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unreached: Vec<Unreached>,
}

/// One unreachable shard in a fan-out: its URL, the ids of the
/// directly-named `contexts` that routed to it (`group` members it may
/// also have held are not enumerable while it is down), and the
/// transport error.
#[derive(Serialize, Clone)]
struct Unreached {
    shard: String,
    context_ids: Vec<String>,
    error: String,
}

fn router_ok<T: Serialize>(result: T, unreached: Vec<Unreached>, started_at: Instant) -> Response {
    (
        StatusCode::OK,
        axum::Json(RouterResponse {
            result,
            status: "ok",
            time: started_at.elapsed().as_secs_f64(),
            // Field order matches the shard envelope's `result, status,
            // time` prefix; `unreached` rides last, when present at all.
            unreached,
        }),
    )
        .into_response()
}

/// A shard's non-success answer, passed through verbatim: the body is
/// the shard's own refusal shape, never a router-invented one.
fn passthrough(answer: ShardAnswer) -> Response {
    (
        answer.status,
        [(header::CONTENT_TYPE, "application/json")],
        answer.body,
    )
        .into_response()
}

/// One broadcast outcome sorted into the three fates every `group`
/// surface shares: a success to fold in, a 404 to remember (mixed
/// answers are drift healing), or a whole-merge refusal — an error
/// status passes through verbatim, and an unreachable shard refuses
/// the union outright, because a partially-unioned `group` row would
/// look complete.
enum MergeFate {
    Success(ShardAnswer),
    NotFound(ShardAnswer),
}

fn merge_fate(
    map: &RouteMap,
    shard: usize,
    outcome: Result<ShardAnswer, String>,
    started_at: Instant,
) -> Result<MergeFate, Box<Response>> {
    match outcome {
        Ok(answer) if answer.status.is_success() => Ok(MergeFate::Success(answer)),
        Ok(answer) if answer.status == StatusCode::NOT_FOUND => Ok(MergeFate::NotFound(answer)),
        Ok(answer) => Err(Box::new(passthrough(answer))),
        Err(error) => Err(Box::new(unreachable_refusal(
            &[Unreached {
                shard: map.url(shard).to_string(),
                context_ids: Vec::new(),
                error,
            }],
            started_at,
        ))),
    }
}

/// 502 for a shard the router could not reach on a path that cannot
/// serve partial results.
fn unreachable_refusal(unreached: &[Unreached], started_at: Instant) -> Response {
    let names: Vec<&str> = unreached.iter().map(|entry| entry.shard.as_str()).collect();
    let first = unreached
        .first()
        .map(|entry| entry.error.as_str())
        .unwrap_or("unreachable");
    api::error(
        ErrorCode::ShardUnreachable,
        format!(
            "shard {} is unreachable ({first}); this request needs every shard it names — \
             retry when the shard (or its LB) answers again",
            names.join(", ")
        ),
        started_at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_route_map_parses_contexts_a_fallback_and_comments() {
        let map = RouteMap::parse(
            "# fleet\nsake = http://a:8248/\nbreweries = http://a:8248\n\nglossary = http://b:8248\n* = http://a:8248\n",
        )
        .expect("a well-formed map parses");
        assert_eq!(map.shards, vec!["http://a:8248", "http://b:8248"]);
        assert_eq!(map.shard_of("sake"), Some(0));
        assert_eq!(map.shard_of("glossary"), Some(1));
        // Unmapped falls to '*'.
        assert_eq!(map.shard_of("brand-new"), Some(0));
    }

    #[test]
    fn the_route_map_refuses_duplicates_and_malformed_lines() {
        let duplicated = RouteMap::parse("sake = http://a:1\nsake = http://b:1\n")
            .expect_err("a context mapped twice is a config bug");
        assert!(duplicated.contains("line 2"), "{duplicated}");
        let starless = RouteMap::parse("* = http://a:1\n* = http://b:1\n")
            .expect_err("two fallbacks contradict each other");
        assert!(starless.contains("line 2"), "{starless}");
        let bare = RouteMap::parse("sake http://a:1\n").expect_err("no '=' is not a mapping");
        assert!(bare.contains("line 1"), "{bare}");
        let scheme = RouteMap::parse("sake = ftp://a:1\n").expect_err("shards speak http(s) only");
        assert!(scheme.contains("http(s)"), "{scheme}");
        let empty =
            RouteMap::parse("# nothing\n").expect_err("a map with no shards routes nothing");
        assert!(empty.contains("no shards"), "{empty}");
        // Without a fallback, unmapped contexts have no shard at all.
        let map = RouteMap::parse("sake = http://a:1\n").unwrap();
        assert_eq!(map.shard_of("unmapped"), None);
    }

    const PINNED: &str = "0190c0de-0000-7000-8000-000000000001";

    /// ADR 0058 §2.1: a canonical UUID key is an id line — it seeds the
    /// owner cache and answers `pinned`, never `shard_of` — and every
    /// other key but `*` is a name line, which never answers `pinned`.
    #[test]
    fn the_route_map_tells_id_lines_from_name_lines() {
        let map = RouteMap::parse(&format!(
            "{PINNED} = http://b:8248\nsake = http://a:8248\n* = http://a:8248\n"
        ))
        .expect("id and name lines mix");
        assert_eq!(map.shards, vec!["http://b:8248", "http://a:8248"]);
        assert_eq!(map.pinned(PINNED), Some(0));
        assert_eq!(
            map.owners.get(PINNED),
            Some(0),
            "an id line seeds the cache"
        );
        assert_eq!(map.owners.len(), 1, "a name line seeds nothing");
        assert_eq!(map.pinned("sake"), None);
        assert_eq!(map.shard_of(PINNED), Some(1), "an id is no create name");
        assert_eq!(map.shard_of("sake"), Some(1));
        // The listed copy of a stray: the id line, else the name's line.
        assert_eq!(map.listing_owner(PINNED, "sake"), Some(0));
        let other = "0190c0de-0000-7000-8000-000000000002";
        assert_eq!(map.listing_owner(other, "sake"), Some(1));
        let unrouted = RouteMap::parse("sake = http://a:1\n").unwrap();
        assert_eq!(unrouted.listing_owner(other, "elsewhere"), None);
    }

    #[test]
    fn the_route_map_refuses_an_id_twice_and_a_misspelled_id() {
        let twice = RouteMap::parse(&format!("{PINNED} = http://a:1\n{PINNED} = http://b:1\n"))
            .expect_err("an id pinned twice is a config bug");
        assert!(twice.contains("line 2"), "{twice}");
        assert!(twice.contains("context id"), "{twice}");
        // Every other spelling the uuid crate reads is refused with the
        // canonical one, never taken for a display name.
        for key in [
            PINNED.to_uppercase(),
            PINNED.replace('-', ""),
            format!("{{{PINNED}}}"),
            format!("urn:uuid:{PINNED}"),
        ] {
            let refused = RouteMap::parse(&format!("# fleet\n{key} = http://a:1\n"))
                .expect_err("a misspelled id would be a silent name line");
            assert!(refused.contains("line 2"), "{key}: {refused}");
            assert!(refused.contains(&format!("'{PINNED}'")), "{key}: {refused}");
        }
        // An id and a name are separate keys: one of each never clashes.
        let both = RouteMap::parse(&format!("{PINNED} = http://a:1\nsake = http://a:1\n"))
            .expect("an id line and a name line are different keys");
        assert_eq!(both.shards.len(), 1);
    }

    /// A bare scheme passes the `http://` prefix check but names no
    /// host — stored, it would fail every dial with a message naming
    /// no line; the parse must refuse it up front instead.
    #[test]
    fn the_route_map_refuses_shard_urls_naming_no_host() {
        for line in [
            "sake = http://\n",
            "sake = https:///path\n",
            // A port-only authority is just as hostless as a bare
            // scheme — the split must isolate the host, not accept
            // ':8248' as one.
            "sake = http://:8248\n",
            "sake = https://:443/path\n",
            // The refusal must not echo the URL: a hostless spelling
            // can still carry a secret in its query, and this error
            // prints at boot and reload.
            "sake = http://?token=hunter2\n",
        ] {
            let refused = RouteMap::parse(line).expect_err("a host-less URL routes nowhere");
            assert!(refused.contains("names no host"), "{refused}");
            assert!(refused.contains("line 1"), "{refused}");
            assert!(
                !refused.contains("hunter2") && !refused.contains("http://"),
                "the refusal must not echo the URL: {refused}"
            );
        }
        // The IPv6 literal's brackets are not a port colon — a
        // bracketed host with a port must keep parsing.
        let map = RouteMap::parse("sake = http://[::1]:8248\n").unwrap();
        assert_eq!(map.url(0), "http://[::1]:8248");
    }

    /// Shard URLs surface in logs and /metrics labels, so userinfo is
    /// refused at parse — and the refusal itself must not echo the
    /// credential it is refusing.
    #[test]
    fn the_route_map_refuses_shard_urls_carrying_credentials() {
        for line in [
            "sake = http://user:hunter2@a:1\n",
            "sake = https://token@a:1/base\n",
            // Single-character userinfo puts the '@' right at the
            // start of the authority — the check must anchor there,
            // not a few bytes past it.
            "sake = http://u@h:1\n",
            "sake = https://u@h:1\n",
        ] {
            let refused = RouteMap::parse(line).expect_err("userinfo must be refused");
            assert!(refused.contains("userinfo"), "{refused}");
            assert!(
                !refused.contains("hunter2") && !refused.contains("token@"),
                "the refusal must not leak the credential: {refused}"
            );
        }
        // '@' PAST the authority is data, not userinfo — a path or
        // query mentioning one must still parse.
        let map = RouteMap::parse("sake = http://a:1/base@v2\n").unwrap();
        assert_eq!(map.url(0), "http://a:1/base@v2");
    }

    #[test]
    fn a_leading_bom_leaves_the_first_line_of_the_route_map_in_force() {
        let named = RouteMap::parse("\u{FEFF}sake = http://b:1\n* = http://a:1\n").unwrap();
        assert_eq!(named.url(named.shard_of("sake").unwrap()), "http://b:1");
        assert_eq!(named.names.keys().collect::<Vec<_>>(), ["sake"]);

        let pinned =
            RouteMap::parse(&format!("\u{FEFF}{PINNED} = http://b:1\n* = http://a:1\n")).unwrap();
        assert_eq!(pinned.url(pinned.pinned(PINNED).unwrap()), "http://b:1");
        assert_eq!(pinned.owners.get(PINNED), pinned.pinned(PINNED));
        assert!(pinned.names.is_empty(), "{:?}", pinned.names);

        let fallback = RouteMap::parse("\u{FEFF}* = http://b:1\nsake = http://a:1\n").unwrap();
        assert_eq!(
            fallback.url(fallback.shard_of("unmapped").unwrap()),
            "http://b:1"
        );
        assert!(!fallback.names.contains_key("\u{FEFF}*"));

        let commented = RouteMap::parse("\u{FEFF}# fleet\nsake = http://b:1\n").unwrap();
        assert_eq!(commented.shards, ["http://b:1"]);
        assert_eq!(commented.names.keys().collect::<Vec<_>>(), ["sake"]);
    }

    #[test]
    fn a_route_map_reads_the_same_with_and_without_a_leading_bom() {
        let text = format!("{PINNED} = http://b:1\nsake = http://a:1\n* = http://c:1\n");
        let plain = RouteMap::parse(&text).unwrap();
        let stamped = RouteMap::parse(&format!("\u{FEFF}{text}")).unwrap();
        assert_eq!(plain.shards, ["http://b:1", "http://a:1", "http://c:1"]);
        assert_eq!(plain.pinned(PINNED), Some(0));
        assert_eq!(plain.shard_of("sake"), Some(1));
        assert_eq!(plain.shard_of("unmapped"), Some(2));
        assert_eq!(stamped.shards, plain.shards);
        assert_eq!(stamped.ids, plain.ids);
        assert_eq!(stamped.names, plain.names);
        assert_eq!(stamped.fallback, plain.fallback);
    }

    #[test]
    fn a_route_map_holding_only_a_bom_names_no_shards() {
        for text in ["\u{FEFF}", "\u{FEFF}\n", "\u{FEFF}# nothing\n"] {
            assert_eq!(
                RouteMap::parse(text).unwrap_err(),
                RouteMap::parse("").unwrap_err(),
                "{text:?}"
            );
        }
        assert_eq!(
            RouteMap::parse("").unwrap_err(),
            "the route map names no shards"
        );
    }

    #[test]
    fn a_bom_anywhere_but_the_start_of_the_route_map_stays_part_of_its_line() {
        let doubled = RouteMap::parse("\u{FEFF}\u{FEFF}sake = http://b:1\n").unwrap();
        assert_eq!(doubled.names.keys().collect::<Vec<_>>(), ["\u{FEFF}sake"]);
        assert_eq!(doubled.shard_of("sake"), None);

        let later = RouteMap::parse("sake = http://a:1\n\u{FEFF}glossary = http://b:1\n").unwrap();
        assert_eq!(later.shard_of("\u{FEFF}glossary"), Some(1));
        assert_eq!(later.shard_of("glossary"), None);

        let inside = RouteMap::parse("sa\u{FEFF}ke = http://a:1\n").unwrap();
        assert_eq!(inside.shard_of("sa\u{FEFF}ke"), Some(0));
        assert_eq!(inside.shard_of("sake"), None);

        assert_eq!(
            RouteMap::parse("sake = http://a:1\n\u{FEFF}# fleet\n").unwrap_err(),
            "line 2: expected 'context-id = shard-url', 'name = shard-url', or '* = shard-url'"
        );
    }

    #[test]
    fn abort_precedence_matches_the_single_instance_check_order() {
        assert!(abort_rank(Some("forbidden")) < abort_rank(Some("no_context")));
        assert!(abort_rank(Some("no_context")) < abort_rank(Some("no_group")));
        assert!(abort_rank(Some("no_group")) < abort_rank(Some("timeout")));
        assert_eq!(abort_rank(None), 3);
    }

    fn state_over(map_text: &str) -> RouterState {
        RouterState {
            inner: Arc::new(RouterInner {
                map: parking_lot::RwLock::new(Arc::new(RouteMap::parse(map_text).unwrap())),
                client: reqwest::Client::new(),
                metrics: RouterMetrics::default(),
                instructions: OnceLock::new(),
            }),
        }
    }

    #[test]
    fn a_reload_reads_a_route_map_saved_with_a_bom() {
        let state = state_over("sake = http://a:1\n");
        assert!(server::reload_route_map(
            &state,
            "\u{FEFF}sake = http://b:2\n".as_bytes(),
            "test",
        ));
        let fresh = state.map();
        assert_eq!(fresh.url(fresh.shard_of("sake").unwrap()), "http://b:2");
    }

    /// The hot-reload contract (issue #515): a valid rewrite swaps the
    /// whole map for NEW requests only — a snapshot already taken
    /// keeps answering the old shard list, which is what makes shard
    /// indices safe across a swap — and a broken rewrite is refused
    /// whole, old map still serving, both outcomes counted.
    #[test]
    fn a_route_map_reload_swaps_whole_or_not_at_all() {
        let state = state_over("sake = http://a:1\n");
        let in_flight = state.map();
        assert!(server::reload_route_map(
            &state,
            b"sake = http://b:2\n* = http://c:3\n",
            "test",
        ));
        let fresh = state.map();
        assert_eq!(
            in_flight.url(in_flight.shard_of("sake").unwrap()),
            "http://a:1"
        );
        assert_eq!(fresh.url(fresh.shard_of("sake").unwrap()), "http://b:2");
        assert_eq!(fresh.url(fresh.shard_of("unmapped").unwrap()), "http://c:3");

        // Refused: a malformed line, then bytes that are not UTF-8.
        assert!(!server::reload_route_map(
            &state,
            b"sake http://no-equals\n",
            "test",
        ));
        assert!(!server::reload_route_map(&state, &[0xff, 0xfe], "test"));
        let kept = state.map();
        assert_eq!(kept.url(kept.shard_of("sake").unwrap()), "http://b:2");

        let reloads = state.inner.metrics.map_reloads.lock();
        assert_eq!(reloads.get("applied"), Some(&1));
        assert_eq!(reloads.get("refused"), Some(&2));
    }
}
