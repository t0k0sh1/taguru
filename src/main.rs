mod anchoring;
mod api;
mod auth;
mod benchmark;
mod bm25;
mod breaker;
mod calibrate;
mod cli;
mod clock;
mod communities;
mod compact;
mod config;
mod consolidation;
#[cfg(test)]
mod context_proptest;
// The same file lib.rs includes — see src/crc32c.rs for why the
// checksum primitive is dual-included instead of exported.
mod crc32c;
mod embedding;
mod env;
mod estimate;
mod evalset;
mod evaluate;
mod export;
mod extract;
mod format;
mod groups;
mod hash;
mod hydrate;
mod ingest;
mod inspect;
mod limits;
mod log_text;
mod lookup;
mod mcp;
mod measure;
mod metrics;
mod oauth;
mod oauth_http;
mod paragraph;
mod passages;
mod registry;
mod remote;
mod remote_mcp;
mod replica;
mod route;
mod schema;
mod sensitive;
mod sha256;
mod ship;
mod storage;
mod trace;
mod wal;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use api::evidence::rerank::{EvidenceReranker, HttpReranker};
use axum::Router;
use axum::routing::{get, post};
use env::{
    DEFAULT_MAX_BODY_BYTES, DEFAULT_MCP_MAX_RESULT_BYTES, env_bool, env_number, env_text,
    needs_off_loopback_warning, resolve_body_bytes, resolve_flush_secs, resolve_heavy_ops,
    resolve_mcp_max_result_bytes, resolve_per_minute, resolve_timeout_secs,
};
use registry::{AccessError, AppState, parallel_map};
use taguru::deadline::Deadline;
use tokio::net::TcpListener;
use tower_http::catch_panic::CatchPanicLayer;
use tracing::{error, info, warn};

/// Configuration comes from the environment — or from a KEY=VALUE file
/// (`--config FILE` / `TAGURU_CONFIG=FILE`, the `docker --env-file`
/// dialect; real environment variables win over the file). Everything
/// is boot-time except the auth table — `TAGURU_API_TOKEN`,
/// `TAGURU_API_TOKENS`, `TAGURU_KEY_GRANTS` — which hot-reloads on
/// SIGHUP and when the `--config` file changes (see
/// [`spawn_keyring_reload_tasks`]), so key rotation never costs the
/// restart everything else legitimately does:
/// - `TAGURU_DATA_DIR`: where `context` images and sidecars live (default
///   `data`). Disk is the source of truth; memory is a cache over it.
/// - `TAGURU_CACHE_BYTES`: resident budget for unpinned loaded `contexts`
///   (default 512 MiB). Past it, least-recently-used `contexts` are
///   flushed and dropped; pinned `contexts` live outside the budget.
/// - `TAGURU_FLUSH_SECS`: how often dirty `contexts` are persisted (default
///   5). With the WAL on this is image-freshness cadence; writes also
///   persist on eviction and on graceful shutdown (SIGINT/SIGTERM).
/// - `TAGURU_WAL`: per-`context` write-ahead log for acknowledged graph
///   writes (default on). `0`/`false` restores the flush-interval
///   crash-loss window.
/// - `TAGURU_ADDR`: bind address (default 127.0.0.1:8248 — "TAGU" on a
///   phone keypad, clear of the defaults Taguru tends to sit beside:
///   3000 Next.js/Grafana, 8000 FastAPI/Chroma, 8080 Weaviate, 11434
///   Ollama, 6333 Qdrant. Port 0 picks a free port and the resolved
///   address is printed).
/// - `RUST_LOG`: log filter (default `info`), standard EnvFilter syntax.
/// - `TAGURU_LOG_FORMAT`: `json` for one JSON object per log line;
///   anything else keeps the human-readable format. Logs go to stderr.
/// - `TAGURU_LOG_SEARCHES`: `1` emits one `taguru::search` event line
///   per retrieval (`context`, op, cue, hits) for keyword analysis in
///   the log pipeline. Off by default: cues are memory content, and
///   the standard log stream carries no content.
/// - `TAGURU_METRICS_PER_CONTEXT`: adds the `taguru_context_*` gauge
///   families (disk bytes by file family, resident bytes, pinned,
///   counts) to `/metrics` — `1`/`all` for every `context`, N ≥ 2 for
///   the top-N by disk size. Off by default: per-`context` labels ×
///   many `contexts` is a Prometheus cardinality cost an operator
///   should choose, not inherit.
/// - `TAGURU_MAX_CONCURRENT_HEAVY_OPS`: shared ceiling for concurrent
///   vocabulary audits (including a drift audit's `include_twins`) and
///   per-`context` compactions (default 2; 0 disables). Excess calls are
///   shed immediately with 503 + `Retry-After`.
/// - `TAGURU_AUTO_COMPACT`: ratio-triggered auto-compaction (default
///   on) — each flusher tick rebuilds at most the one worst `context`
///   whose dead ratio exceeds `TAGURU_AUTO_COMPACT_RATIO` (default
///   0.5, i.e. dead weight outgrew live content), behind the heavy-ops
///   ceiling above. `0`/`false` restores manual-only compaction for
///   operators who prefer scheduled quiet-window sweeps.
/// - `TAGURU_CONTEXT_QUOTAS`: per-`context` ceilings, one JSON object in
///   the `TAGURU_KEY_GRANTS` mold, keyed by context ID (a display name
///   refuses boot) — `{"<context id>": {"storage_bytes": N,
///   "cache_bytes": M}}`, each field optional but never both absent.
///   `storage_bytes` refuses growth writes (507 `storage_full`) once
///   the `context`'s on-disk family reaches it; retract/compact/delete
///   stay open. `cache_bytes` bounds the `context`'s resident share:
///   under cache pressure a `context` past it is evicted first. A broken
///   declaration refuses boot, like broken credentials.
/// - `OTEL_EXPORTER_OTLP_ENDPOINT` (or the `_TRACES_` variant): turns
///   on OTLP/HTTP span export — one span per request, parented from an
///   inbound `traceparent` or `X-Amzn-Trace-Id`, `trace_id` stamped
///   into the access log. The other standard `OTEL_*` variables
///   (service name, headers, batch cadence) apply. Unset: no tracing.
fn main() {
    // Argument handling runs before ANY runtime, listener, or
    // telemetry exists: `taguru version` and friends must never start
    // a server (`--help` used to).
    let command = cli::dispatch();
    // Which auth variables the SHELL set is only observable before the
    // config file is folded into the environment below — the keyring
    // hot reload needs that distinction to mirror boot precedence
    // (env wins over file) at every reload.
    let auth_source = auth::AuthSource::capture(command.config().cloned());
    // The config file becomes environment variables HERE, while the
    // process is still single-threaded (set_var's soundness condition)
    // and before init_telemetry reads RUST_LOG/OTEL_* — file values
    // must steer those too.
    // The digest of what was applied seeds the config watch's change
    // baseline (#942): the watch must not take its own first read as
    // the baseline, or a rotation landing between this read and that
    // one is recorded as already seen and never applied.
    let boot_digest = command.config().map(|path| config::load_config(path));
    match command {
        cli::Command::Serve(serve_args) => serve(serve_args, auth_source, boot_digest),
        cli::Command::Route(route_args) => route::run(route_args.config),
    }
}

#[tokio::main]
async fn serve(
    serve_args: cli::ServeArgs,
    auth_source: auth::AuthSource,
    boot_config_digest: Option<String>,
) {
    // The subscriber must exist before anything can log — the
    // env_number warnings just below would otherwise be dropped
    // silently (tracing has no default subscriber and no buffering).
    let tracer_provider = init_telemetry();

    let mut config = registry::BootConfig::from_env();
    let flush_secs = resolve_flush_secs(env_number("TAGURU_FLUSH_SECS", 5));
    let max_body_bytes =
        resolve_body_bytes(env_number("TAGURU_MAX_BODY_BYTES", DEFAULT_MAX_BODY_BYTES));
    let mcp_max_result_bytes = resolve_mcp_max_result_bytes(env_number(
        "TAGURU_MCP_MAX_RESULT_BYTES",
        DEFAULT_MCP_MAX_RESULT_BYTES,
    ));
    let timeout_secs = resolve_timeout_secs(env_number("TAGURU_REQUEST_TIMEOUT_SECS", 30));
    let rate_per_minute = resolve_per_minute(
        "TAGURU_RATE_LIMIT_PER_MIN",
        env_number("TAGURU_RATE_LIMIT_PER_MIN", 0),
    );
    let rate_limiter = Arc::new(limits::RateLimiter::new(rate_per_minute));
    let rate_limit_disabled = rate_limiter.is_disabled();
    if !rate_limit_disabled {
        info!(per_minute = rate_per_minute, "per-key rate limit enabled");
    }
    // The in-flight ceiling defaults ON: without it nothing bounds
    // concurrent request growth under overload but the OS itself. 256
    // is far above any healthy load for a single node while still
    // being a real valve; 0 disables.
    let max_concurrent = env_number("TAGURU_MAX_CONCURRENT_REQUESTS", 256);
    if max_concurrent > 0 {
        info!(
            max_in_flight = max_concurrent,
            "in-flight request ceiling enabled (past it: 503 + Retry-After)"
        );
    }
    let max_concurrent_heavy = resolve_heavy_ops(env_number("TAGURU_MAX_CONCURRENT_HEAVY_OPS", 2));
    if max_concurrent_heavy > 0 {
        info!(
            max_concurrent_heavy,
            "heavy-operation ceiling enabled for vocabulary audits and context compactions"
        );
    }
    // One pool for every whole-context sweep, manual or automatic: the
    // routes gate on it below, and the flusher's auto-compaction takes
    // a permit from the same pool — so background housekeeping and
    // operator-invoked heavy calls contend on one ceiling instead of
    // stacking two.
    let heavy_ops_limiter = limits::HeavyOpsLimiter::new(max_concurrent_heavy);
    // Failed-auth attempts are throttled per source IP (default
    // 10/min; 0 disables) — a back-off signal, not a brute-force
    // barrier; see `auth::Gate`.
    let auth_fail_per_minute = resolve_per_minute(
        "TAGURU_AUTH_FAIL_LIMIT_PER_MIN",
        env_number("TAGURU_AUTH_FAIL_LIMIT_PER_MIN", 10),
    );
    let fail_limiter = Arc::new(limits::RateLimiter::new(auth_fail_per_minute));
    if !fail_limiter.is_disabled() {
        info!(
            per_minute = auth_fail_per_minute,
            "failed-auth throttle enabled (per source IP)"
        );
    }

    // Misconfigured credentials refuse to boot: a keyring that
    // silently dropped an entry would surface as an auth hole.
    let keyring = match env_text("TAGURU_API_TOKEN")
        .and_then(|single| auth::Keyring::parse(single, env_text("TAGURU_API_TOKENS")?))
        .and_then(|mut keyring| {
            // The pre-0.10.0 grants name refuses boot instead of arming
            // no grant at all (see `auth::RETIRED_GRANTS_VAR`); a
            // `--config` file's copy is in the environment by now too.
            auth::refuse_retired_grants_var(std::env::var_os(auth::RETIRED_GRANTS_VAR).is_some())?;
            // Grants are part of the same credential story: a grant that
            // silently failed to arm is an authorization hole.
            keyring.apply_grants(env_text("TAGURU_KEY_GRANTS")?.as_deref())?;
            Ok(keyring)
        }) {
        Ok(keyring) => keyring,
        Err(error) => {
            tracing::error!(%error, "refusing to start with broken credentials");
            std::process::exit(1);
        }
    };
    let auth_configured = !keyring.is_disabled();
    if auth_configured {
        info!(
            keys = keyring.key_count(),
            granted = keyring.granted_key_count(),
            "bearer auth enabled"
        );
    } else {
        warn!(
            "TAGURU_API_TOKEN(S) is not set: the API accepts UNAUTHENTICATED requests \
             (fine on localhost, never on an exposed address)"
        );
    }
    // The swappable handle every auth surface reads through — SIGHUP
    // and the config-file watch (armed after boot, below) rotate the
    // table at runtime without a restart. The digest of the config
    // bytes boot just applied seeds its reload ledger (#942).
    let keyring = auth::SharedKeyring::with_config_digest(keyring, boot_config_digest);

    // Declared quotas share the credential story's failure posture: a
    // ceiling that silently failed to arm is an unbounded `context`.
    config.context_quotas = match env_text("TAGURU_CONTEXT_QUOTAS")
        .and_then(|json| registry::parse_context_quotas(json.as_deref()))
    {
        Ok(quotas) => quotas,
        Err(error) => {
            tracing::error!(%error, "refusing to start with a broken quota declaration");
            std::process::exit(1);
        }
    };
    if !config.context_quotas.is_empty() {
        info!(
            contexts = config.context_quotas.len(),
            "per-context quotas declared"
        );
    }

    // TAGURU_PUBLIC_URL turns on OAuth for the remote MCP transport —
    // the URL doubles as issuer and audience, so OAuth without it
    // would mint tokens for an address nobody can verify.
    let oauth_public_url = match std::env::var("TAGURU_PUBLIC_URL") {
        Ok(url) if !url.trim().is_empty() => {
            if !auth_configured {
                tracing::error!(
                    "TAGURU_PUBLIC_URL is set but no API key is: the OAuth consent \
                     step delegates an EXISTING key, so configure TAGURU_API_TOKEN(S) first"
                );
                std::process::exit(1);
            }
            Some(url)
        }
        Ok(_) => {
            // Present-but-blank is almost always a templating accident
            // (e.g. `${PUBLIC_URL:-}` with an unset upstream var), not an
            // intentional opt-out — unlike every other env var this file
            // reads, silently treating it as absent would leave OAuth
            // disabled with no boot-time signal that anything was wrong.
            warn!(
                "TAGURU_PUBLIC_URL is set but empty: treating OAuth as disabled — \
                 unset the variable entirely if that's intended"
            );
            None
        }
        Err(_) => None,
    };

    // Raised the moment the stop signal lands (see the graceful-
    // shutdown future below): an in-flight provider wait is abandoned
    // rather than holding the drain for the provider timeout.
    let embed_shutdown = embedding::ShutdownFlag::default();
    let embedder = embedding::provider_from_env(embed_shutdown.clone());
    if let Some(embedder) = &embedder {
        info!(model = embedder.model(), "semantic entry tier enabled");
        // Each provider attempt is bounded by the smaller of
        // TAGURU_EMBED_TIMEOUT_SECS and the request's remaining budget,
        // so a slow provider is cut at the request deadline (the
        // semantic lane degrades for that request) instead of holding
        // the request past its own timeout. Say which knob is the
        // effective ceiling when the budgets cross.
        let embed_timeout = env_number("TAGURU_EMBED_TIMEOUT_SECS", 60).max(1);
        if timeout_secs < embed_timeout {
            info!(
                request_timeout_secs = timeout_secs,
                embed_timeout_secs = embed_timeout,
                "the request budget is under TAGURU_EMBED_TIMEOUT_SECS: a slow provider \
                 call is cut at the request's remaining budget and its lane degrades \
                 for that request — raise TAGURU_REQUEST_TIMEOUT_SECS if the provider \
                 legitimately needs its full ceiling"
            );
        }
    }
    let auto_embed = embedder.is_some() && env_bool("TAGURU_EMBED_AUTO", false);
    if auto_embed {
        info!("auto embedding refresh enabled (runs with each flush)");
    }

    // The optional evidence reranker (#307, ADR 0006 §12) — absent
    // config disables the tier entirely, at no network or credential
    // cost; `POST /contexts/{id}/evidence` selection stays fully
    // deterministic either way.
    let reranker = HttpReranker::from_env();
    if let Some(reranker) = &reranker {
        info!(model = reranker.model(), "evidence reranker enabled");
    }
    let reranker = reranker.map(|provider| Arc::new(provider) as Arc<dyn EvidenceReranker>);

    // /protocol tells connecting agents which optional tiers are live;
    // the model name is captured here because the provider itself moves
    // into the state.
    let protocol_trailer = api::protocol_trailer(
        embedder.as_ref().map(|provider| provider.model()),
        auto_embed,
    );
    // MCP initialize hands out exactly what GET /protocol serves —
    // both transports, one manual.
    let mcp_instructions = Arc::new(api::protocol_text(Some(&protocol_trailer)));
    if let Some(floor) = config.semantic_floor {
        info!(floor, "semantic floor default recalibrated");
    }

    // Replication: resolve the URL BEFORE boot so a typo'd
    // TAGURU_REPLICATE_URL refuses to start (a misspelled bucket
    // silently shipping nowhere is the one failure an operator cannot
    // see coming), while an unreachable-but-well-formed bucket only
    // degrades — the shipper retries in the background.
    let replicate =
        ship::ReplicateConfig::from_env().map(|replicate| match ship::open_store(&replicate.url) {
            Ok((store, root)) => (replicate, store, root),
            Err(error) => {
                tracing::error!(%error, "TAGURU_REPLICATE_URL is not usable");
                std::process::exit(1);
            }
        });
    // Read replica (issue #129): same bucket machinery, opposite role —
    // hydrate continuously, never claim, never ship, refuse writes.
    let replica_mode = serve_args.replica || env_bool("TAGURU_REPLICA", false);
    if replica_mode && replicate.is_none() {
        tracing::error!(
            "--replica needs TAGURU_REPLICATE_URL: a replica IS the bucket lineage, \
             served locally — without a bucket there is nothing to replicate"
        );
        std::process::exit(1);
    }
    let ship_progress = (!replica_mode)
        .then(|| {
            replicate
                .as_ref()
                .map(|_| Arc::new(ship::ShipProgress::new(config.wal_max_bytes)))
        })
        .flatten();

    // Boot-from-bucket (issue #128): decide once — before the registry
    // opens — whether this directory is the lineage's own tip (boot as
    // ever), a cache to re-verify, or empty and about to hydrate; and
    // whether starting here needs the operator's stated takeover
    // intent. A refusal here is deliberate: it is the guard rail that
    // keeps "starting a writer against a bucket" an explicit act. A
    // replica takes the sibling path: always a cache, never a claimant,
    // no guard to trip (it deposes nobody).
    let take_over = serve_args.take_over || env_bool("TAGURU_TAKEOVER", false);
    // The intent only means something to a writer claiming a bucket.
    // Warned, not refused: main.rs refuses only a configuration that
    // cannot run (`--replica` without a bucket, above), and an
    // ignored acknowledgment harms nothing — `TAGURU_TAKEOVER=1` in a
    // shared env file can reach a replica service legitimately — but
    // silence let an operator believe a takeover was armed.
    if take_over && (replica_mode || replicate.is_none()) {
        tracing::warn!(
            "--take-over / TAGURU_TAKEOVER is ignored: {}",
            if replica_mode {
                "a replica claims nothing, so it deposes nobody"
            } else {
                "without TAGURU_REPLICATE_URL there is no bucket writer to depose"
            }
        );
    }
    let (hydrator, claimed, retire_on_failure, dir_lock) = match &replicate {
        Some((replicate, store, root)) if replica_mode => {
            match hydrate::prepare_replica(store, root, &replicate.url, &config.data_dir).await {
                Ok(hydrator) => (Some(hydrator), None, None, None),
                Err(error) => {
                    tracing::error!(%error, "refusing to start");
                    std::process::exit(1);
                }
            }
        }
        Some((replicate, store, root)) => {
            match hydrate::prepare_and_claim(
                store,
                root,
                &replicate.url,
                &config.data_dir,
                take_over,
            )
            .await
            {
                Ok(prepared) => (
                    prepared.hydrator,
                    prepared.claimed,
                    prepared.retire_on_failure,
                    Some(prepared.dir_lock),
                ),
                Err(error) => {
                    tracing::error!(%error, "refusing to start");
                    std::process::exit(1);
                }
            }
        }
        None => (None, None, None, None),
    };
    let boot_heartbeat = match (claimed, &replicate) {
        (Some(generation), Some((_, store, root))) => Some(ship::beat_until_aborted(
            Arc::clone(store),
            root,
            generation,
        )),
        _ => None,
    };
    let replica_info = replica_mode.then(|| {
        Arc::new(replica::ReplicaInfo::new(
            std::env::var("TAGURU_WRITER_URL")
                .ok()
                .map(|url| url.trim().to_string())
                .filter(|url| !url.is_empty()),
        ))
    });

    let state = match config.boot(
        embedder,
        reranker,
        ship_progress.clone(),
        hydrator.clone(),
        replica_info.clone(),
        dir_lock,
    ) {
        Ok(state) => state,
        // A held lock or an unreadable directory is an operator
        // problem, not a bug: one line, no backtrace.
        Err(error) => {
            if let (Some(generation), Some((_, store, root))) = (retire_on_failure, &replicate) {
                ship::retire_generation(store, root, generation).await;
            }
            tracing::error!(%error, "data directory is not usable");
            std::process::exit(1);
        }
    };

    let oauth = oauth_public_url.map(|url| {
        let oauth = Arc::new(oauth::Oauth::open(&url, &config.data_dir));
        info!(issuer = %oauth.public_url(), "oauth enabled for remote MCP");
        oauth
    });

    // Every periodic task spawned below, stopped in order before the
    // final flush (see `stop_background_tasks`).
    let mut background: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    if replica_mode {
        // No flusher: a replica never has dirty state to persist, and
        // its disk belongs to the tailer. (This is also why a replica
        // never auto-compacts — its images belong to the primary.) The
        // scrape flips into replica shape here, once, for the
        // process's lifetime.
        state.metrics().set_replica_mode();
    } else {
        background.push(spawn_flusher(
            state.clone(),
            flush_secs,
            auto_embed,
            heavy_ops_limiter.clone(),
        ));
    }

    // AFTER boot, so the pinned preload's eager hydration went first —
    // the fill mops up whatever first touch has not reached, closing
    // the window in which the bucket's only complete generation is
    // the predecessor's. A replica has no fill thread: its tailer's
    // first pass does exactly this job, and keeps doing it forever.
    if !replica_mode && let Some(hydrator) = &hydrator {
        let registry = state.clone();
        hydrator.spawn_background_fill(move |stem| registry.reread_moved_sidecar(stem));
    }

    // Key rotation without a restart (issue #134): SIGHUP and the
    // config-file watch swap the auth table at runtime. Replicas
    // included — they enforce the same credentials on their read
    // surface and rotate on the same schedule as the writer.
    background.extend(spawn_keyring_reload_tasks(
        keyring.clone(),
        auth_source,
        state.clone(),
    ));

    let shipper = match &replicate {
        Some((replicate, store, root)) if !replica_mode => {
            info!(
                url = %replicate.url,
                interval_ms = replicate.interval.as_millis() as u64,
                "replication enabled — shipping the data directory continuously"
            );
            Some(ship::spawn(
                Arc::clone(store),
                root.clone(),
                ship::ReplicateConfig {
                    url: replicate.url.clone(),
                    interval: replicate.interval,
                },
                config.data_dir.clone(),
                ship_progress
                    .clone()
                    .expect("progress exists whenever a writer replicates"),
                state.clone(),
                hydrator.clone(),
                take_over,
                claimed,
            ))
        }
        _ => None,
    };
    if let Some(heartbeat) = boot_heartbeat {
        heartbeat.abort();
    }
    let tailer = match &replicate {
        Some((replicate, store, root)) if replica_mode => {
            info!(
                url = %replicate.url,
                interval_ms = replicate.interval.as_millis() as u64,
                "replica mode — tailing the bucket lineage; writes are refused"
            );
            Some(replica::spawn(
                Arc::clone(store),
                root.clone(),
                ship::ReplicateConfig {
                    url: replicate.url.clone(),
                    interval: replicate.interval,
                },
                config.data_dir.clone(),
                state.clone(),
                Arc::clone(
                    hydrator
                        .as_ref()
                        .expect("a replica boot always has a hydrator"),
                ),
                Arc::clone(
                    replica_info
                        .as_ref()
                        .expect("replica info exists whenever replica_mode does"),
                ),
            ))
        }
        _ => None,
    };

    let app =
        routes(Some(protocol_trailer), heavy_ops_limiter, state.clone()).with_state(state.clone());

    // POST /mcp speaks the MCP Streamable HTTP transport over these
    // same routes. The dispatch handle is captured BEFORE the outer
    // middleware stack goes on, so a tool call that already passed
    // auth, the timeout, and the body cap at /mcp is not re-charged
    // inside — one client request, one budget, one log line — but it
    // DOES carry its own authorization layer, so a key's grant
    // is enforced on each dispatched tool call exactly as on the raw
    // API. ("No body cap inside" is explicit: an extractor that finds
    // no DefaultBodyLimit extension falls back to axum's hardcoded
    // 2 MiB default, which would silently cap dispatched tool calls
    // below the operator's TAGURU_MAX_BODY_BYTES.)
    let mcp_dispatch = app
        .clone()
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(axum::middleware::from_fn(auth::enforce_authorization));
    let app = app.route(
        "/mcp",
        post(
            move |deadline: axum::Extension<Deadline>,
                  key: Option<axum::Extension<auth::AuthKey>>,
                  grant: Option<axum::Extension<auth::KeyGrant>>,
                  headers: axum::http::HeaderMap,
                  body: axum::body::Bytes| {
                remote_mcp::serve(
                    mcp_dispatch.clone(),
                    Arc::clone(&mcp_instructions),
                    key.map(|extension| extension.0),
                    grant.map(|extension| extension.0),
                    headers,
                    body,
                    mcp_max_result_bytes,
                    deadline.0,
                )
            },
        ),
    );
    // OAuth's discovery and grant endpoints ride the same stack (rate
    // limited, logged) but are exempted from bearer auth inside the
    // gate — they exist to create credentials.
    let app = match &oauth {
        Some(oauth) => app.merge(oauth_http::router(oauth_http::OauthState {
            oauth: Arc::clone(oauth),
            keyring: keyring.clone(),
            // The consent form shares the bearer gate's failed-auth
            // throttle: a wrong key there is a wrong credential too.
            fail_limiter: Arc::clone(&fail_limiter),
        })),
        None => app,
    };
    // The replica gate AGAIN, outside the merges: a `.layer()` wraps
    // only the routes already on the router it is called on, so the
    // copy inside `routes()` (which the /mcp dispatch clone needs)
    // never reaches the OAuth router merged above — whose grant and
    // token POSTs would otherwise mutate a replica's cache-owned
    // credential store. Idempotent on the shared routes (both copies
    // judge identically); the OAuth discovery GETs still pass, the
    // mutating POSTs refuse like every other write.
    let app = app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        api::replica_gate,
    ));
    // `routes()` applies its own CatchPanicLayer (see the comment at
    // its end) before this function ever adds the /mcp route or merges
    // the OAuth router above, so — for the exact same reason the auth
    // layer below has to come after both — that inner layer never
    // reaches either surface. Re-applying it here, still innermost
    // relative to auth/rate-limit/timeout/concurrency/metrics below,
    // means a panic dispatched through /mcp or raised inside an OAuth
    // handler answers 500 through `api::panic_response` instead of
    // dropping the connection out from under those layers.
    let app = app.layer({
        let state = state.clone();
        CatchPanicLayer::custom(move |payload| api::panic_response(payload, &state))
    });
    // Authorization wraps every OUTER route — the context API, the
    // /mcp endpoint itself, and the merged OAuth routes — now that all
    // are registered. `.layer()` only covers routes already on the
    // router, so this MUST come after the /mcp route and the oauth
    // merge above; layering it earlier (as this once did) silently
    // left both surfaces unchecked. Idempotent on auth-exempt routes:
    // enforce_authorization no-ops when no AuthKey extension is present.
    // Keyring-free: it judges the grant the bearer gate resolves and
    // stamps, so both layers see one table per request even across a
    // hot reload.
    let app = app.layer(axum::middleware::from_fn(auth::enforce_authorization));
    let gate = Arc::new(auth::Gate {
        keyring: keyring.clone(),
        oauth: oauth.clone(),
        fail_limiter,
    });
    let app = app
        // Layers wrap only the routes registered above and nest by
        // call order — later .layer() calls sit outside earlier ones.
        // Body limit innermost, then the per-key rate gate (inside
        // auth: budget is spent only by authenticated keys), then
        // auth, then the timeout (its budget covers auth and body
        // handling too), and metrics outermost: every response — 401,
        // 408, 413, 429 — lands in the access log and the RED metrics.
        .layer(axum::extract::DefaultBodyLimit::max(max_body_bytes))
        .layer(axum::middleware::from_fn_with_state(
            rate_limiter,
            limits::enforce_rate_limit,
        ))
        .layer(axum::middleware::from_fn_with_state(
            gate,
            auth::require_bearer,
        ))
        .layer(axum::middleware::from_fn_with_state(
            Duration::from_secs(timeout_secs as u64),
            limits::enforce_timeout,
        ))
        // The in-flight ceiling sits outside the timeout: a shed must
        // be the cheapest possible response — no auth, no body read,
        // no handler — while still landing in the access log below.
        .layer(axum::middleware::from_fn_with_state(
            (max_concurrent, state.clone()),
            limits::enforce_concurrency,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            metrics::track_http,
        ));

    let addr = std::env::var("TAGURU_ADDR").unwrap_or_else(|_| "127.0.0.1:8248".to_string());
    let listener = match TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(bind_error) => {
            // The one boot failure an operator hits routinely deserves
            // a diagnosis, not a panic backtrace.
            tracing::error!(
                %addr,
                error = %bind_error,
                "cannot bind — is the port already in use, or the address not local? \
                 Set TAGURU_ADDR to change where the server listens"
            );
            if let (Some(generation), Some((_, store, root))) = (retire_on_failure, &replicate) {
                ship::retire_generation(store, root, generation).await;
            }
            std::process::exit(1);
        }
    };
    // Print the RESOLVED address: with port 0 the OS picks one, and
    // whoever spawned us (integration tests included) reads it here.
    // This stdout line is a contract — logging changes must not touch it.
    println!("listening on {}", listener.local_addr().unwrap());
    // Off-loopback with no per-key budget: one chatty client owns the
    // whole server. README says to turn the limit on when the server
    // leaves localhost — say it where the operator is looking. Pulled
    // into a predicate so the condition has a unit test; the message
    // hedges on 0.0.0.0 since the Dockerfile binds it by default just
    // so `-p`/a Service can publish the port, which isn't proof this
    // process is actually reachable beyond its own namespace.
    if needs_off_loopback_warning(listener.local_addr().unwrap().ip(), rate_limit_disabled) {
        warn!(
            "listening beyond loopback with TAGURU_RATE_LIMIT_PER_MIN off — 0.0.0.0 \
             alone doesn't mean exposed (a container needs it just to publish the \
             port at all); set a per-key budget once the server is actually \
             reachable beyond this host"
        );
    }
    // "ready" only after the socket exists: everything an operator
    // needs to sanity-check the deployment, in one line, at the moment
    // requests can actually arrive.
    info!(
        addr = %listener.local_addr().unwrap(),
        contexts = state.context_count(),
        data_dir = %config.data_dir.display(),
        cache_mib = config.cache_bytes / (1024 * 1024),
        flush_secs,
        wal_enabled = config.wal_enabled,
        wal_max_mib = config.wal_max_bytes / (1024 * 1024),
        passages_wal_max_mib = config.passages_wal_max_bytes / (1024 * 1024),
        max_body_mib = max_body_bytes / (1024 * 1024),
        mcp_max_result_mib = mcp_max_result_bytes / (1024 * 1024),
        timeout_secs,
        auth_enabled = auth_configured,
        "server ready",
    );
    // `with_connect_info` puts each caller's SocketAddr in the request
    // extensions — the per-source-IP throttles (failed-auth in the gate,
    // the anonymous request budget) read it from there. Without it those
    // fall back to a single shared bucket.
    // Built HERE — before the graceful-shutdown block, which axum
    // spawns as its own task and which therefore runs no earlier than
    // that task's first poll (#892): `shutdown_signal()` installs the
    // handlers when called, so the SIGTERM window is closed at this
    // line, not at the block's first poll.
    let shutdown = shutdown_signal();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let embed_shutdown = embed_shutdown.clone();
        async move {
            shutdown.await;
            // Before axum begins the drain: any in-flight (or future)
            // embedding provider wait gives up promptly, so the drain
            // waits for requests, never for the provider timeout.
            embed_shutdown.begin();
        }
    })
    .await
    .unwrap();

    // The periodic tasks first: none may tick into the final flush
    // below or outlive the runtime (#898).
    stop_background_tasks(background).await;
    // Nothing dirty may outlive the process: one final flush.
    tokio::task::block_in_place(|| state.flush_dirty());
    // Usage counters skip the WAL by design; the graceful stop is
    // where purely-read contexts get theirs onto disk.
    tokio::task::block_in_place(|| state.persist_usage());
    info!("flushed dirty contexts on shutdown");
    // AFTER the final flush, so the shipper's last cycle carries the
    // images that flush just published — the bucket ends as current as
    // the disk. Best-effort by nature: an unreachable bucket already
    // has the un-shipped tail counted in its lag metric, and holding
    // shutdown hostage to it would trade a bounded RPO for an unbounded
    // stop.
    if let Some(shipper) = shipper {
        shipper.shutdown().await;
        info!("replication drained on shutdown");
    }
    // The tailer stops between polls (or mid-apply, at the next stem
    // boundary): nothing to drain — a replica's disk state is exactly
    // as durable as the last applied diff, and the next boot
    // re-verifies it against the bucket anyway.
    if let Some(tailer) = tailer {
        tokio::task::block_in_place(|| tailer.shutdown());
        info!("replica tailer stopped on shutdown");
    }
    // The batch worker still owns the last spans; hand them to the
    // collector before the process ends.
    if let Some(provider) = tracer_provider
        && let Err(error) = tokio::task::block_in_place(|| provider.shutdown())
    {
        warn!(error = %error, "trace export flush on shutdown failed");
    }
}

/// Every HTTP route the server answers, mapped to its api:: handler —
/// the same table `POST /mcp` dispatches into. Off-axis errors answer
/// in the ApiError shape too: unknown paths, and known paths hit with
/// the wrong verb.
fn routes(
    protocol_trailer: Option<String>,
    heavy_ops_limiter: limits::HeavyOpsLimiter,
    state: AppState,
) -> Router<AppState> {
    let heavy_routes = Router::new()
        .route("/contexts/{id}/compact", post(api::compact_context))
        .route(
            "/contexts/{id}/vocabulary/audit",
            post(api::audit_vocabulary),
        )
        // Community detection sweeps every edge of the graph — the
        // same full-scan class as the vocabulary audit.
        .route("/contexts/{id}/communities", get(api::analyze_communities))
        // ADR 0009 §10: both O(edges), with no cheap default path —
        // unlike `audit_drift` just below, neither ever conditionally
        // skips the full scan, so both join this unconditional group
        // rather than carrying the limiter as an extension.
        .route("/contexts/{id}/schema/audit", post(api::audit_schema))
        // ADR 0012 §8: every consolidation section is O(edges) or
        // worse (the merge sweep is pairwise) — no cheap default to
        // protect, so the unconditional group, not drift's pattern.
        .route(
            "/contexts/{id}/consolidation/audit",
            post(api::audit_consolidation),
        )
        .route("/contexts/{id}/schema/validate", post(api::validate_schema))
        .route_layer(axum::middleware::from_fn_with_state(
            heavy_ops_limiter.clone(),
            limits::enforce_heavy_ops,
        ));

    // `include_twins` runs the same CPU-bound pairwise scan
    // audit_vocabulary does, but only when the request body asks for
    // it — the default drift audit is a cheap O(n) sweep. So this
    // route carries the limiter as an extension instead of sharing
    // the unconditional gate above; `audit_drift` only spends a
    // permit while its expensive branch actually runs.
    let drift_audit_route = Router::new()
        .route("/contexts/{id}/drift/audit", post(api::audit_drift))
        // Promote (ADR 0018) is a write bundle whose default epilogue
        // is the full consolidation audit — heavy only in that branch
        // (`audit: false` and dry runs never touch it), so it carries
        // the limiter as an extension like `audit_drift` rather than
        // gating the write half behind the unconditional ceiling. At
        // the ceiling the audit DEGRADES (`audit_skipped:
        // "overloaded"`) instead of shedding: the batches are already
        // durable by audit time, and a 503 would hide a completed
        // write.
        .route("/contexts/{id}/promote", post(api::promote_sources))
        .route_layer(axum::Extension(heavy_ops_limiter));

    Router::new()
        .route("/health", get(metrics::health))
        .route("/live", get(metrics::live))
        .route("/metrics", get(metrics::render))
        .route("/version", get(metrics::version))
        .route(
            "/protocol",
            get(move || api::protocol(protocol_trailer.clone())),
        )
        .route("/flush", post(api::flush_all))
        .route("/maintenance/compact", post(api::maintenance_compact))
        .route("/import", post(api::import_batch))
        .route(
            "/contexts",
            get(api::list_contexts).post(api::create_context),
        )
        .route(
            "/contexts/{id}",
            get(api::get_context)
                .patch(api::update_context)
                .delete(api::delete_context),
        )
        .route("/groups", get(api::list_groups).post(api::create_group))
        .route(
            "/groups/{id}",
            get(api::get_group)
                .patch(api::update_group)
                .delete(api::delete_group),
        )
        .route("/groups/{id}/export", get(api::export_group))
        .route("/groups/{id}/rename", post(api::rename_group))
        // The cross-context searches: the per-context operation of the
        // same name, run across several contexts named in the body.
        .route("/recall", post(api::cross_recall))
        .route("/query", post(api::cross_query))
        .route("/sources/search", post(api::cross_search_passages))
        .route("/contexts/{id}/export", get(api::export_context))
        .route("/contexts/{id}/rename", post(api::rename_context))
        .route("/contexts/{id}/associations", post(api::add_associations))
        .route(
            "/contexts/{id}/associations/retract",
            post(api::retract_association),
        )
        .route("/contexts/{id}/recall", post(api::recall))
        .route("/contexts/{id}/query", post(api::query))
        .route("/contexts/{id}/describe", post(api::describe))
        .route("/contexts/{id}/explore", post(api::explore))
        .route("/contexts/{id}/activate", post(api::activate))
        .route("/contexts/{id}/paths", post(api::paths))
        .route("/contexts/{id}/changes", get(api::changes))
        .route("/contexts/{id}/resolve", post(api::resolve))
        .route("/contexts/{id}/resolve/explain", post(api::explain_resolve))
        .route("/contexts/{id}/resolve_label", post(api::resolve_label))
        .route(
            "/contexts/{id}/resolve_label/explain",
            post(api::explain_resolve_label),
        )
        .route("/contexts/{id}/labels", get(api::labels))
        .route(
            "/contexts/{id}/schema",
            get(api::get_schema).put(api::put_schema),
        )
        .route(
            "/contexts/{id}/aliases",
            get(api::list_aliases)
                .post(api::add_aliases)
                .delete(api::remove_aliases),
        )
        .route(
            "/contexts/{id}/sources",
            get(api::list_sources).post(api::store_passages),
        )
        .route("/contexts/{id}/sources/lookup", post(api::lookup_passages))
        .route("/contexts/{id}/sources/search", post(api::search_passages))
        .route(
            "/contexts/{id}/sources/search/explain",
            post(api::explain_search_passages),
        )
        .route(
            "/contexts/{id}/communities/search",
            post(api::search_communities),
        )
        .route("/contexts/{id}/evidence", post(api::assemble_evidence))
        .route("/contexts/{id}/sources/retract", post(api::retract_source))
        .route(
            "/contexts/{id}/annotations",
            get(api::list_annotations).post(api::annotate),
        )
        .route(
            "/contexts/{id}/annotations/delete",
            post(api::delete_annotation),
        )
        .route("/contexts/{id}/citations", post(api::citation))
        .route("/contexts/{id}/embeddings", get(api::embeddings_status))
        .route(
            "/contexts/{id}/embeddings/refresh",
            post(api::refresh_embeddings),
        )
        .route(
            "/contexts/{id}/unreachable_from",
            post(api::unreachable_from),
        )
        .merge(heavy_routes)
        .merge(drift_audit_route)
        .fallback(api::unknown_path)
        .method_not_allowed_fallback(api::method_not_allowed)
        // Innermost on purpose: `routes()` is cloned for the /mcp
        // in-process dispatch too (see `mcp_dispatch` below), so a
        // panic inside a dispatched tool call is caught right here,
        // same as one from an ordinary HTTP handler — neither takes
        // down the connection task out from under the metrics/
        // access-log/trace middleware layered on further out. Also why
        // this needs `state` passed in rather than reusing `serve()`'s
        // own outer CatchPanicLayer below: `record_error` inside
        // `panic_response` is the only signal a dispatched call's panic
        // leaves behind, since the /mcp response itself stays 200 (see
        // `panic_response`'s doc comment).
        .layer(CatchPanicLayer::custom({
            let state = state.clone();
            move |payload| api::panic_response(payload, &state)
        }))
        // Outside the panic catcher, inside everything `serve()` adds:
        // a no-op on a writer, the write-refusal on a replica — and,
        // because the /mcp dispatch clones this router, the refusal
        // covers dispatched write TOOLS exactly like raw HTTP verbs.
        .layer(axum::middleware::from_fn_with_state(
            state,
            api::replica_gate,
        ))
}

/// How often the config-file watch re-hashes its target. Well under
/// the kubelet's own secret-sync cadence (about a minute), and one
/// small-file read per tick — the same bytes a reload is about to
/// parse anyway — cheap enough to hardcode rather than grow another
/// knob.
const CONFIG_WATCH_INTERVAL: Duration = Duration::from_secs(5);

/// How long [`read_off_worker`] waits for a config/route-map reload —
/// its file read, mostly — before treating that tick as unreadable,
/// and how long a SIGHUP's [`read_off_worker_queued`] waits before it
/// logs that it is still waiting. Comfortably above what even a slow
/// network mount needs for these small files, and well under
/// `CONFIG_WATCH_INTERVAL` so a genuinely stalled mount never piles up
/// unfinished reloads across ticks.
const CONFIG_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// One watched path's off-worker state: whether a [`read_off_worker`]
/// (or [`read_off_worker_queued`]) thread for it is still running from
/// an earlier call — set the instant that thread starts, cleared only
/// when its work (the read, and the judging behind it) actually
/// returns or unwinds, however long that takes. Share one, as an
/// `Arc`, between every caller that can read the same path — a
/// periodic tick and its SIGHUP handler — so a mount that is still
/// stuck from the last attempt never gets a second thread piled
/// behind the first.
#[derive(Default)]
pub(crate) struct ReadInFlight {
    busy: std::sync::atomic::AtomicBool,
    /// Signalled each time `busy` clears, waking a SIGHUP queued behind
    /// the work that held it.
    settled: tokio::sync::Notify,
}

/// Spawns `work`'s thread for a caller that has just claimed
/// `in_flight.busy`; the receiver yields `work`'s answer. The claim is
/// released — and a queued SIGHUP woken — the moment `work` returns or
/// unwinds: a panicking reload must not leave the path busy for good,
/// every later tick skipped and every later SIGHUP queued behind
/// nothing.
fn spawn_holding<T: Send + 'static>(
    in_flight: &Arc<ReadInFlight>,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> tokio::sync::oneshot::Receiver<Option<T>> {
    struct Release(Arc<ReadInFlight>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0
                .busy
                .store(false, std::sync::atomic::Ordering::Release);
            self.0.settled.notify_one();
        }
    }
    let release = Release(Arc::clone(in_flight));
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // Scoped so `release` drops before `tx` sends — or, on unwind,
        // before `tx` drops: whoever sees this call finish must find the
        // path already free.
        let outcome = {
            let _release = release;
            work()
        };
        let _ = tx.send(outcome);
    });
    rx
}

/// Runs `work` — one whole reload, starting with the read of its
/// watched file — off a plain OS thread, not tokio's blocking pool,
/// with a deadline (issue #900): the periodic watch ticks' path, for
/// the keyring config and the route map alike. The file can live on a
/// network mount (a Kubernetes secret volume is the documented case),
/// and a stalled read must neither wedge the caller's own loop nor
/// outlive graceful shutdown. The judging runs on this thread too, not
/// back on the async side: each reload reads its file UNDER its reload
/// lock — a lock no task can hold across an await — and reading under
/// that lock is what keeps a stale read from ever being swapped in
/// over a newer reload's result.
///
/// `tokio::task::spawn_blocking` cannot do this: it has no way to
/// cancel work already handed to the blocking pool, and
/// `Runtime::drop` waits for that pool unconditionally — a stalled
/// read there would keep the process alive past `SIGTERM`'s drain,
/// task-stop and final flush, all of which can finish while the read
/// is still stuck. A plain `std::thread` is not part of that pool, so
/// process exit tears it down like any other unjoined thread instead
/// of waiting on it.
///
/// A timed-out call's thread is still out there, blocked on the same
/// stuck mount (and, should the mount recover, finishing its reload
/// under that same lock, ordered like any other) — `in_flight` is what
/// stops the next tick from starting a second one behind it: a path
/// still busy returns `None` with no thread spawn at all, and the tick
/// is simply skipped (the next one re-reads the file anyway). Left
/// unchecked, a mount stuck for the life of the process would
/// otherwise accumulate one thread per tick forever. A SIGHUP must not
/// be skipped like that — see [`read_off_worker_queued`].
///
/// `None` covers whatever `work` itself answers `None` for (a failed
/// read among them), a timed-out call, a still-busy path and a thread
/// that panicked — every tick already treats "nothing judged this
/// time" as one outcome.
pub(crate) async fn read_off_worker<T: Send + 'static>(
    in_flight: &Arc<ReadInFlight>,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    if in_flight
        .busy
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return None;
    }
    tokio::time::timeout(CONFIG_READ_TIMEOUT, spawn_holding(in_flight, work))
        .await
        .ok()?
        .ok()
        .flatten()
}

/// SIGHUP's [`read_off_worker`]: an operator's signal must never be
/// dropped, so instead of skipping while earlier work on this path is
/// still in flight it waits for that work to settle, then runs `work`
/// — and awaits it to the end, past any deadline. Waiting wedges
/// nothing: it is an await (graceful shutdown aborts it like any
/// other) and no thread is spawned until the path is free, so a mount
/// stuck for the life of the process still holds exactly one thread.
/// Further signals meanwhile coalesce in the signal stream and run once
/// this returns, against the file as it stands by then.
///
/// `stalled` runs once if all that has not finished within
/// `CONFIG_READ_TIMEOUT` — the caller's chance to say why its SIGHUP
/// has not answered yet. `None` covers whatever `work` itself answers
/// `None` for and a thread that panicked.
pub(crate) async fn read_off_worker_queued<T: Send + 'static>(
    in_flight: &Arc<ReadInFlight>,
    work: impl FnOnce() -> Option<T> + Send + 'static,
    stalled: impl FnOnce(),
) -> Option<T> {
    let mut run = std::pin::pin!(async move {
        // A wakeup landing between the claim attempt and the await is
        // kept as `notify_one`'s stored permit, so none is ever missed;
        // a stale permit costs one extra claim attempt.
        while in_flight
            .busy
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            in_flight.settled.notified().await;
        }
        spawn_holding(in_flight, work).await.ok().flatten()
    });
    if let Ok(outcome) = tokio::time::timeout(CONFIG_READ_TIMEOUT, &mut run).await {
        return outcome;
    }
    stalled();
    run.await
}

/// Arms the keyring hot-reload triggers (issue #134); the reload work
/// itself — source re-read, fail-closed rules, the audit line — is
/// [`auth::reload_keyring`] for SIGHUP and
/// [`auth::reload_keyring_if_changed`] for the file watch. Two
/// triggers, same swap:
///
/// - **SIGHUP** (unix only, registered like [`TerminateSignals`] — a
///   failed registration degrades to "no signal reload" with a
///   warning, never a crash): the nginx convention, for an operator
///   who wants the rotation NOW. Before this handler existed the
///   default disposition made SIGHUP kill the process, so this is
///   strictly an upgrade — but it does mean a foreground server now
///   survives its terminal closing. Its reload runs off the worker
///   like the watch's ([`read_off_worker_queued`]), so a stalled
///   mount wedges neither a worker thread nor graceful shutdown, and
///   a SIGHUP landing mid-tick waits its turn instead of being lost.
/// - **The `--config` file watch** (every platform, only when a file
///   was given): a poll of the file's content digest — NOT `(mtime,
///   len)` alone (issue #309), which misses a same-length rotation
///   that lands on an unchanged mtime (a fixed-width token swap, a
///   metadata-preserving copy, or a filesystem whose clock is too
///   coarse to move between two ticks) — so a Kubernetes secret-volume
///   rotation, an atomic symlink swap the kubelet performs on its own
///   cadence with no way to signal the process, is picked up by
///   itself, and so non-unix platforms, which have no SIGHUP at all,
///   still rotate. Without `--config` nothing can change at runtime (a
///   live process's environment is immutable from outside), so there
///   is nothing to watch; SIGHUP then just logs its no-op.
fn spawn_keyring_reload_tasks(
    keyring: auth::SharedKeyring,
    source: auth::AuthSource,
    state: AppState,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut tasks = Vec::new();
    let source = Arc::new(source);
    // Both triggers read the same file, so they share one flag: a
    // mount stuck under a tick's read never gets a SIGHUP's thread
    // piled behind it — the SIGHUP queues instead.
    let in_flight = Arc::new(ReadInFlight::default());
    #[cfg(unix)]
    {
        let keyring = keyring.clone();
        let source = Arc::clone(&source);
        let state = state.clone();
        let in_flight = Arc::clone(&in_flight);
        // Registered before the task is spawned, for the same reason
        // `shutdown_signal` installs at construction (#892): a SIGHUP
        // landing before the spawned task's first poll would be the
        // default action — termination — not a reload.
        let hangup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
            Ok(stream) => Some(stream),
            Err(error) => {
                warn!(%error, "could not register the SIGHUP keyring-reload handler");
                None
            }
        };
        if let Some(mut hangup) = hangup {
            tasks.push(tokio::spawn(async move {
                while hangup.recv().await.is_some() {
                    let (keyring, source, state) =
                        (keyring.clone(), Arc::clone(&source), state.clone());
                    let reload = move || {
                        let outcome = auth::reload_keyring(&keyring, &source, "sighup");
                        state.metrics().record_keyring_reload(outcome.succeeded());
                        Some(())
                    };
                    let _ = read_off_worker_queued(&in_flight, reload, || {
                        warn!(
                            "SIGHUP keyring reload is waiting on a config-file read that has \
                             not returned yet — it runs once that read does; the current table \
                             stays armed meanwhile"
                        );
                    })
                    .await;
                }
            }));
        }
    }
    if source.config_path().is_none() {
        return tasks;
    }
    tasks.push(tokio::spawn(async move {
        // Change detection is a content digest (#309), and lives with
        // the reload itself — `auth::reload_keyring_if_changed` — where
        // the SIGHUP handler shares it. `std::fs::read` already follows
        // the symlink hop a Kubernetes secret volume performs, so the
        // swapped target's bytes are what get hashed either way.
        let mut ticker = tokio::time::interval(CONFIG_WATCH_INTERVAL);
        ticker.tick().await; // fires immediately; boot already read the file
        loop {
            ticker.tick().await;
            let (keyring, source, state) = (keyring.clone(), Arc::clone(&source), state.clone());
            // The whole reload runs off the worker, not just its read:
            // the file is read under the keyring's reload lock, which
            // is what keeps this tick from ever arming bytes a SIGHUP
            // reload already superseded. Counted on that thread too, so
            // a reload that finishes past the deadline still counts.
            let _ = read_off_worker(&in_flight, move || {
                let outcome = auth::reload_keyring_if_changed(&keyring, &source)?;
                state.metrics().record_keyring_reload(outcome.succeeded());
                Some(())
            })
            .await;
        }
    }));
    tasks
}

/// Stops the periodic tasks a server spawned — the flusher, the
/// keyring watch and its SIGHUP listener, a router's map watch — and
/// waits for each to finish. Called between axum's drain and the
/// final flush (#898): a flusher tick that outlived the drain would
/// race the final flush, and a task still polling its interval while
/// the runtime is dropped trips tokio's own shutdown assert on a
/// worker thread (`A Tokio 1.x context was found, but it is being
/// shutdown`) — the runtime closes its time driver without waiting
/// for the workers' current polls. Abort cancels at the task's next
/// await; the join waits for a tick already inside its synchronous
/// work to finish it, so nothing here is left mid-write.
pub(crate) async fn stop_background_tasks(tasks: Vec<tokio::task::JoinHandle<()>>) {
    for task in tasks {
        task.abort();
        // A cancelled task's join is `Err(Cancelled)`; a finished
        // one's is `Ok` — both mean "not running", which is all this
        // waits for.
        let _ = task.await;
    }
}

/// The periodic flusher: every `flush_secs`, persist what is dirty —
/// and, when auto embedding is on, refresh what just flushed; when
/// auto-compaction is on, rebuild the worst dead-ratio `context` past
/// its trigger (at most one per tick, behind a `heavy_ops` permit).
/// Best effort: a failed refresh is retried the next time a write
/// dirties the `context` (the gloss diff is idempotent), and the manual
/// endpoint always remains.
fn spawn_flusher(
    state: AppState,
    flush_secs: usize,
    auto_embed: bool,
    heavy_ops: limits::HeavyOpsLimiter,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(flush_secs as u64));
        ticker.tick().await; // the first tick fires immediately; skip it
        // Contexts whose auto-compaction blew AUTO_COMPACT_BUDGET —
        // never re-selected (see `run_flush_tick`); a restart retries.
        let mut oversized: HashSet<String> = HashSet::new();
        loop {
            ticker.tick().await;
            // A maintenance sweep is already rewriting images under its
            // own lock discipline; skip this tick rather than race it.
            // Safe either way (the entry's `image_generation` guards a
            // stale republish), but skipping avoids flushing an entry
            // mid-compaction for nothing.
            if state.metrics().maintenance_active() {
                continue;
            }
            // Guarded: this loop's `JoinHandle` is discarded above, so
            // an unguarded panic here (a bug, not a disk fault) would
            // silently kill the flusher forever — no log, no crash,
            // and `/health` stuck reporting whatever it last saw since
            // the loop that was supposed to keep disproving it is gone.
            // Catching it keeps the loop alive for the next tick and
            // lets `record_flusher_tick` turn it into a 503 instead.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_flush_tick(&state, auto_embed, &heavy_ops, &mut oversized)
            }));
            state.metrics().record_flusher_tick(outcome.is_ok());
            if let Err(payload) = outcome {
                let message = if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else {
                    "flusher tick panicked with a non-string payload".to_string()
                };
                error!(
                    %message,
                    "flusher tick panicked; /health will report unhealthy until the next clean tick"
                );
            }
        }
    })
}

/// Ceiling on one auto-compaction inside the flusher tick. A rebuild
/// is proportional to a single `context`'s footprint and normally
/// finishes in seconds; this is a backstop an order of magnitude
/// above that (and above the request timeout manual compaction runs
/// under), so hitting it means the `context` genuinely does not fit the
/// background path — not that the box was briefly busy.
const AUTO_COMPACT_BUDGET: Duration = Duration::from_secs(60);

/// One flusher tick's actual work, split out of `spawn_flusher` so it
/// can run behind `catch_unwind` as a plain synchronous call — the
/// guarded closure must not straddle an `.await`, which rules out
/// wrapping the loop body in place. `oversized` accumulates the
/// `contexts` whose auto-compaction blew [`AUTO_COMPACT_BUDGET`]; they
/// are never re-selected for the life of the process.
fn run_flush_tick(
    state: &AppState,
    auto_embed: bool,
    heavy_ops: &limits::HeavyOpsLimiter,
    oversized: &mut HashSet<String>,
) {
    // Serialization and fsyncs are blocking work; keep the
    // async workers free while images land on disk.
    let flushed = tokio::task::block_in_place(|| state.flush_dirty_contexts());
    // Opt-in: a flushed context just changed on disk, so its
    // glosses may have changed too — re-embed the difference.
    let gloss_stale = if auto_embed {
        state.gloss_refresh_candidates(flushed)
    } else {
        Vec::new()
    };
    if !gloss_stale.is_empty() {
        // Each context refreshes under its own `entry.vectors_refresh`
        // lock, so the provider round trips for different contexts
        // never contend with each other — `parallel_map` pays for them
        // in parallel the same way it does for the boot scan. Capped
        // at `embed_parallel`, not the core count: that many contexts
        // can each still fan out that many chunks internally, but
        // `embed_provider_slots` (registry.rs) is the actual global
        // ceiling behind both pools, so the two never multiply past
        // the one knob an operator sized to the provider's rate limit
        // — and 1 (the default) reproduces the old strictly-sequential
        // tick exactly.
        let workers = state.embed_parallel();
        tokio::task::block_in_place(|| {
            parallel_map(gloss_stale, workers, |(id, name)| {
                // By id: the refresh looks the `context` up by id, and a
                // display name is neither one nor unique.
                match state.auto_refresh_embeddings(&id, Deadline::unbounded()) {
                    None | Some(Ok((0, _))) => {}
                    Some(Ok((embedded, _))) => {
                        info!(context = %id, name = %name, embedded, "auto-embedded glosses");
                    }
                    Some(Err(error)) => {
                        warn!(context = %id, name = %name, error, "auto embedding refresh failed");
                    }
                }
            });
        });
    }
    // Passages ride their own dirty flag: storing text never
    // marks the GRAPH dirty, so the flush list alone would
    // miss passage-only ingest.
    if auto_embed && state.passage_embedding_enabled() {
        let stale = state.passage_embed_dirty_contexts();
        if !stale.is_empty() {
            // Same independence — and the same `embed_parallel` cap,
            // for the same reason — as the gloss refresh above, under
            // `entry.passage_refresh` instead.
            let workers = state.embed_parallel();
            tokio::task::block_in_place(|| {
                parallel_map(stale, workers, |(id, name)| {
                    match state.auto_refresh_passage_embeddings(&id, Deadline::unbounded()) {
                        None => {}
                        Some(Ok(outcome)) if outcome.embedded == 0 => {}
                        Some(Ok(outcome)) => {
                            info!(
                                context = %id,
                                name = %name,
                                embedded = outcome.embedded,
                                "auto-embedded paragraphs"
                            );
                        }
                        Some(Err(error)) => {
                            warn!(
                                context = %id,
                                name = %name,
                                error,
                                "auto passage embedding failed"
                            );
                        }
                    }
                });
            });
        }
    }
    // Ratio-triggered auto-compaction (issue #135), last: the flush
    // above already landed, and `compact_context` persists its own
    // rebuilt image. At most one context per tick — the worst dead
    // ratio past the trigger — so the policy stays amortized like the
    // passages store's own; the next tick takes the next-worst. The
    // permit comes from the same pool manual heavy calls contend on:
    // when they hold every slot, the candidate simply waits for a
    // later tick, so auto-compaction can never stampede the server.
    if let Some((name, dead_ratio)) = state.auto_compact_candidate(oversized)
        && let Ok(_permit) = heavy_ops.try_acquire()
    {
        // Bounded, unlike the flush above: a rebuild normally finishes
        // in seconds (it is proportional to one context's footprint,
        // which the cache budget caps), but this loop is also the only
        // thing persisting every OTHER context, and manual compaction
        // already lives under the request timeout — the background
        // path should not be the one place a rebuild may stall
        // housekeeping without limit.
        let deadline = Deadline::after(AUTO_COMPACT_BUDGET);
        match tokio::task::block_in_place(|| state.compact_context(&name, deadline)) {
            Ok(outcome) => {
                // Saturating: a rebuild of a context with nothing to
                // shed can come out marginally larger (container
                // growth thresholds), and a negative wrap would poison
                // the lifetime counter.
                let reclaimed = outcome.bytes_before.saturating_sub(outcome.bytes_after) as u64;
                state.metrics().record_auto_compaction(Some(reclaimed));
                // The same audit line a manual compaction leaves — one
                // grep finds every image rewrite — with the trigger
                // named where a request would name its key.
                tracing::info!(
                    target: "taguru::audit",
                    trigger = "auto",
                    context = %name,
                    dead_ratio,
                    bytes_before = outcome.bytes_before,
                    bytes_after = outcome.bytes_after,
                    dead_edges = outcome.dead_edges,
                    aliases_dropped = outcome.aliases_dropped,
                    image_persisted = outcome.image_persisted,
                    "context compacted",
                );
            }
            Err(AccessError::DeadlineExceeded) => {
                // Retrying cannot heal this one — the context only
                // grows — so re-selecting it would burn a budget's
                // worth of CPU every tick forever. Set it aside for
                // the process's lifetime and say how to finish the
                // job; a restart offers the retry.
                oversized.insert(name.clone());
                state.metrics().record_auto_compaction(None);
                warn!(
                    context = %name,
                    budget_secs = AUTO_COMPACT_BUDGET.as_secs(),
                    "auto-compaction exceeded the tick budget; leaving this context to \
                     POST /maintenance/compact or offline `taguru compact`"
                );
            }
            Err(error) => {
                state.metrics().record_auto_compaction(None);
                warn!(
                    context = %name,
                    ?error,
                    "auto-compaction failed; retrying while the dead ratio holds"
                );
            }
        }
    }
}

/// Installs the global tracing subscriber: `RUST_LOG` filtering
/// (default `info`), human-readable or JSON lines per
/// `TAGURU_LOG_FORMAT`, written to stderr — stdout stays reserved for
/// the bootstrap contract lines tests parse. When an OTLP endpoint is
/// configured, an export layer rides alongside; `RUST_LOG` shapes only
/// the stderr log, never what is exported.
pub(crate) fn init_telemetry() -> Option<opentelemetry_sdk::trace::SdkTracerProvider> {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let (filter, unparseable_log_filter) = crate::env::log_filter("info");
    let (json, unrecognized_log_format) = match std::env::var("TAGURU_LOG_FORMAT") {
        Ok(value) if value.eq_ignore_ascii_case("json") => (true, None),
        Ok(value) => (false, Some(value)),
        Err(_) => (false, None),
    };

    let (provider, exporter_error) = trace::provider();
    let otel_layer = provider.as_ref().map(trace::otel_layer);

    let registry = tracing_subscriber::registry().with(otel_layer);
    let stderr_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    if json {
        registry
            .with(stderr_layer.json().with_filter(filter))
            .init();
    } else {
        let text_layer = stderr_layer.fmt_fields(log_text::SingleLineFields::default());
        registry.with(text_layer.with_filter(filter)).init();
    }

    // Deferred from the RUST_LOG and TAGURU_LOG_FORMAT reads above:
    // logging works only now.
    if let Some(warning) = unparseable_log_filter {
        warn!("{warning}");
    }
    if let Some(value) = unrecognized_log_format {
        warn!(
            "ignoring TAGURU_LOG_FORMAT={value}: not a recognized format (json); using human-readable"
        );
    }
    // Deferred from trace::provider(): logging works only now.
    if let Some(export_error) = exporter_error {
        warn!(
            export_error,
            "span export disabled: the OTLP exporter failed to build"
        );
    }
    if provider.is_some() {
        info!("OTLP span export enabled");
    }
    provider
}

/// Resolves on the first SIGINT (Ctrl+C) or SIGTERM — the signal that
/// starts axum's graceful drain — and, before returning, arms a one-shot
/// task that force-exits on the SECOND such signal. The drain waits on
/// in-flight requests; if one hangs, an impatient operator's second
/// Ctrl+C would otherwise be swallowed (tokio's installed handler
/// overrides the default terminate disposition, and nothing awaits it),
/// leaving SIGKILL as the only way out. The re-armed listener restores
/// the familiar escape hatch: press again to quit now. A forced exit
/// skips the final image flush, but every write is already in the WAL and
/// replays on the next boot — only unwritten usage counters are lost,
/// the price the operator chose by not waiting for the clean stop.
///
/// The signal streams are registered ONCE and the second wait reuses
/// them. Re-registering per wait (the old shape) dropped the SIGTERM
/// stream when the first signal fired and installed a new one only after
/// the spawn — a window in which a second signal would land on no handler
/// and be lost, defeating the very escape hatch this arms.
pub(crate) fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    // Installed HERE, when the future is built — not on its first
    // poll. axum spawns the graceful-shutdown future as its own task,
    // and the accept loop does not wait for that task to run: under
    // load a request can be served, and a SIGTERM sent, before the
    // handler exists — and a SIGTERM with no handler is the default
    // action, the process dying with no drain and no trace flush
    // (#892: a tracing test saw an empty collector after a graceful
    // stop). `tokio::signal::unix::signal` registers synchronously,
    // so by the time this function returns the signal is ours.
    let mut signals = TerminateSignals::install();
    async move {
        signals.recv().await;
        tokio::spawn(async move {
            signals.recv().await;
            warn!("second shutdown signal received — forcing an immediate exit");
            // 128 + SIGINT(2), the shell convention for signal-terminated.
            std::process::exit(130);
        });
    }
}

/// The SIGINT/SIGTERM streams axum's graceful drain listens on, held for
/// the whole shutdown sequence so [`recv`](Self::recv) can be awaited
/// again for a second signal without a re-registration gap.
struct TerminateSignals {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    /// Windows (issue #730, same fix as extract's `StopSignals`):
    /// `tokio::signal::ctrl_c()` only delivers to a live listener, so
    /// a fresh future per recv would drop a Ctrl+C landing between the
    /// first delivery and the second await — held instead.
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
}

impl TerminateSignals {
    /// Registers the terminate signals once. A stream that fails to
    /// register degrades to one that never fires — the other signal (and
    /// a second Ctrl+C) still works — rather than crashing the server as
    /// it starts serving.
    fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let register = |kind: SignalKind| match signal(kind) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    warn!(%error, "could not register a shutdown signal handler");
                    None
                }
            };
            Self {
                interrupt: register(SignalKind::interrupt()),
                terminate: register(SignalKind::terminate()),
            }
        }
        #[cfg(windows)]
        {
            Self {
                ctrl_c: tokio::signal::windows::ctrl_c().ok(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {}
        }
    }

    /// Completes on the next SIGINT or SIGTERM (Ctrl+C on non-Unix).
    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            let Self {
                interrupt,
                terminate,
            } = self;
            let interrupt = wait_signal(interrupt.as_mut());
            let terminate = wait_signal(terminate.as_mut());
            tokio::select! {
                () = interrupt => {}
                () = terminate => {}
            }
        }
        #[cfg(windows)]
        {
            // Held like the unix streams: the OS handler is global, but
            // delivery needs a LIVE listener — re-awaiting a fresh
            // ctrl_c() future would drop a signal landing in the gap
            // between two awaits (issue #730).
            match &mut self.ctrl_c {
                Some(stream) => {
                    stream.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Awaits an optional signal stream, or pends forever when its
/// registration failed so the surrounding select falls to the other arm.
#[cfg(unix)]
async fn wait_signal(stream: Option<&mut tokio::signal::unix::Signal>) {
    match stream {
        Some(stream) => {
            stream.recv().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    /// #892: the terminate handlers are installed when `shutdown_signal`
    /// is CALLED, not when its future is first polled — a SIGTERM that
    /// lands in between must be ours (with no handler it is the
    /// default action, and this test process would simply die).
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn shutdown_signal_owns_sigterm_before_it_is_first_polled() {
        let signal = super::shutdown_signal();
        // Built, not polled. Delivered to this very process.
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .expect("kill must run");
        assert!(status.success(), "{status}");
        tokio::time::timeout(std::time::Duration::from_secs(5), signal)
            .await
            .expect("the SIGTERM sent before the first poll completes the future");
    }

    /// #898: every task handed to `stop_background_tasks` has finished
    /// when it returns — an interval loop included, which is exactly
    /// the task shape that tripped tokio's shutdown assert.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_background_tasks_finishes_every_task_before_returning() {
        let tasks: Vec<tokio::task::JoinHandle<()>> = (0..3)
            .map(|_| {
                tokio::spawn(async {
                    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(1));
                    loop {
                        ticker.tick().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let probes: Vec<tokio::task::AbortHandle> = tasks
            .iter()
            .map(tokio::task::JoinHandle::abort_handle)
            .collect();
        assert!(probes.iter().all(|probe| !probe.is_finished()));
        super::stop_background_tasks(tasks).await;
        assert!(probes.iter().all(tokio::task::AbortHandle::is_finished));
    }

    /// A SIGHUP landing while a tick's reload still holds the path is
    /// queued, not dropped: nothing of it starts while that work is in
    /// flight (a tick arriving meanwhile is skipped, as ever), and it
    /// runs the moment the path settles.
    #[tokio::test]
    async fn a_sighup_reload_queues_behind_in_flight_work_instead_of_being_dropped() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let in_flight = Arc::new(super::ReadInFlight::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let tick = tokio::spawn({
            let in_flight = Arc::clone(&in_flight);
            async move {
                super::read_off_worker(&in_flight, move || {
                    let _ = started_tx.send(());
                    release_rx.recv().unwrap();
                    Some("tick")
                })
                .await
            }
        });
        started_rx.await.unwrap();

        assert_eq!(
            super::read_off_worker(&in_flight, || Some("next tick")).await,
            None,
            "a tick finding the path busy is skipped"
        );
        let ran = Arc::new(AtomicBool::new(false));
        let sighup = super::read_off_worker_queued(
            &in_flight,
            {
                let ran = Arc::clone(&ran);
                move || {
                    ran.store(true, Ordering::SeqCst);
                    Some("sighup")
                }
            },
            || {},
        );
        let mut sighup = std::pin::pin!(sighup);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut sighup)
                .await
                .is_err(),
            "the SIGHUP must wait for the in-flight work, not answer without it"
        );
        assert!(
            !ran.load(Ordering::SeqCst),
            "the SIGHUP's reload started while the path was still busy"
        );

        release_tx.send(()).unwrap();
        assert_eq!(sighup.await, Some("sighup"));
        assert!(ran.load(Ordering::SeqCst));
        assert_eq!(tick.await.unwrap(), Some("tick"));
    }

    /// A reload that panics still releases its path — otherwise every
    /// later tick would be skipped, and every later SIGHUP queued, for
    /// the life of the process.
    #[tokio::test]
    async fn a_panicking_reload_still_releases_its_path() {
        let in_flight = std::sync::Arc::new(super::ReadInFlight::default());
        let panicked =
            super::read_off_worker(&in_flight, || -> Option<()> { panic!("reload bug") }).await;
        assert_eq!(panicked, None);
        assert_eq!(
            super::read_off_worker(&in_flight, || Some(1)).await,
            Some(1)
        );
        assert_eq!(
            super::read_off_worker_queued(&in_flight, || Some(2), || {}).await,
            Some(2)
        );
    }

    /// Whether `handlers` calls axum's `name` method router: the token
    /// followed by an open paren, not preceded by an identifier byte —
    /// so `get(` matches in `get(api::get_context)` but never inside
    /// `get_context(`.
    fn calls_method(handlers: &str, name: &str) -> bool {
        let token = format!("{name}(");
        let bytes = handlers.as_bytes();
        let mut start = 0;
        while let Some(offset) = handlers[start..].find(&token) {
            let index = start + offset;
            if index == 0 || !(bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_')
            {
                return true;
            }
            start = index + 1;
        }
        false
    }

    /// Whether the manual documents `method` on `path`: a prose code
    /// span naming both (`` `GET /protocol` ``), or a table row whose
    /// method cell names the method and whose text holds the
    /// backticked path.
    fn documented(protocol: &str, method: &str, path: &str) -> bool {
        if protocol.contains(&format!("`{method} {path}`")) {
            return true;
        }
        let path_span = format!("`{path}`");
        protocol.lines().any(|line| {
            line.starts_with('|')
                && line.contains(&path_span)
                && line
                    .split('|')
                    .nth(1)
                    .is_some_and(|cell| cell.split('/').any(|m| m.trim() == method))
        })
    }

    /// Every HTTP route registered in this file must appear in
    /// src/llm-protocol.md — method included — the wire contract
    /// integrators read: the rename endpoints shipped undocumented
    /// because nothing tied the router to the doc. Scanning this
    /// file's source for route registrations keeps the two in sync
    /// without a hand-maintained route list that could itself drift.
    #[test]
    fn every_registered_route_is_documented_in_the_protocol() {
        // Built by concatenation so this test's own source (part of
        // the scanned file) does not contain the needle literally.
        let needle = concat!(".route", "(");
        let source = include_str!("main.rs");
        let protocol = include_str!("llm-protocol.md");
        let mut routes = Vec::new();
        let mut rest = source;
        while let Some(found) = rest.find(needle) {
            rest = &rest[found + needle.len()..];
            // Capture the registration's full argument text by walking
            // its balanced parens, so multi-line handler chains stay
            // inside; the path is the first string literal, and the
            // method routers (`get(...)`, chained `.put(...)`, ...)
            // follow it.
            let mut depth = 1usize;
            let mut end = rest.len();
            for (index, c) in rest.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = index;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let args = &rest[..end];
            rest = &rest[end..];
            let Some(open) = args.find('"') else { continue };
            let after = &args[open + 1..];
            let Some(close) = after.find('"') else {
                continue;
            };
            let path = &after[..close];
            let handlers = &after[close + 1..];
            let methods: Vec<&str> = [
                ("GET", "get"),
                ("POST", "post"),
                ("PUT", "put"),
                ("PATCH", "patch"),
                ("DELETE", "delete"),
            ]
            .into_iter()
            .filter(|(_, router)| calls_method(handlers, router))
            .map(|(method, _)| method)
            .collect();
            assert!(!methods.is_empty(), "no method router parsed for {path}");
            routes.push((path, methods));
        }
        // An empty scan would vacuously pass; pin a floor well under
        // the real count (~50) but far above a broken parse.
        assert!(
            routes.len() > 30,
            "route scan looks broken: found only {} routes",
            routes.len()
        );
        for (path, methods) in routes {
            for method in methods {
                assert!(
                    documented(protocol, method, path),
                    "{method} {path} is registered in main.rs \
                     but not documented in llm-protocol.md"
                );
            }
        }
    }
}
