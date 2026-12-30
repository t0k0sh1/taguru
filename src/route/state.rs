//! Router process state: metrics counters, the shared inner handle, and
//! the per-shard dispatch primitives (`call_shard`, `fan_out`) every
//! other verb builds on.

use super::*;

/// Router-mode counters, rendered at `GET /metrics` as
/// `taguru_router_*` — deliberately router-shaped, not server-shaped:
/// a stateless proxy has no flusher, no WAL, no cache to report on.
/// Per-shard counters key on the shard URL, not its map index: a map
/// reload renumbers indices, and a counter that silently switched
/// shards mid-series would misattribute every request before the swap.
#[derive(Default)]
pub(super) struct RouterMetrics {
    pub(super) http: Mutex<BTreeMap<(String, u16), u64>>,
    pub(super) shard: Mutex<BTreeMap<(String, &'static str), u64>>,
    pub(super) map_reloads: Mutex<BTreeMap<&'static str, u64>>,
}

impl RouterMetrics {
    pub(super) fn record_http(&self, route: &str, status: u16) {
        *self
            .http
            .lock()
            .entry((route.to_string(), status))
            .or_insert(0) += 1;
    }

    pub(super) fn record_shard(&self, url: &str, outcome: &'static str) {
        *self
            .shard
            .lock()
            .entry((url.to_string(), outcome))
            .or_insert(0) += 1;
    }

    pub(super) fn record_map_reload(&self, applied: bool) {
        let outcome = if applied { "applied" } else { "refused" };
        *self.map_reloads.lock().entry(outcome).or_insert(0) += 1;
    }
}

pub(super) struct RouterInner {
    /// Swapped whole by a hot reload (SIGHUP, or the map-file watch —
    /// issue #515); read as one snapshot per request via
    /// [`RouterState::map`].
    pub(super) map: parking_lot::RwLock<Arc<RouteMap>>,
    pub(super) client: reqwest::Client,
    pub(super) metrics: RouterMetrics,
    /// The MCP `initialize` manual, fetched once from the first shard
    /// that answers `GET /protocol` with no bearer — a cache of
    /// immutable-per-deploy text, not state (shards are homogeneous, so
    /// a map reload does not invalidate it). Only a keyless fetch is
    /// cached: a manual a shard gave one caller's key is that caller's
    /// to read, not every later caller's (#1239). Until a shard
    /// answers, initialize falls back to the local manual without the
    /// shard's configuration trailer.
    pub(super) instructions: OnceLock<Arc<String>>,
}

#[derive(Clone)]
pub(crate) struct RouterState {
    pub(super) inner: Arc<RouterInner>,
}

impl RouterState {
    /// The current map, as a snapshot. Take it ONCE at the top of a
    /// request and thread it through everything that request does:
    /// shard indices are positions in one map's shard list, so mixing
    /// two snapshots inside one request could route a resolved index
    /// to a different shard's URL after a hot reload swaps the map.
    pub(super) fn map(&self) -> RequestMap {
        RequestMap::new(Arc::clone(&self.inner.map.read()))
    }

    /// The hot-reload swap: requests already in flight keep the
    /// snapshot they took; new requests see the new map.
    pub(super) fn swap_map(&self, map: RouteMap) {
        *self.inner.map.write() = Arc::new(map);
    }
}

/// Request headers a NON-proxy (fan-out) call forwards: the caller's
/// identity and trace context; everything else is the router's own
/// call.
fn forward_headers(headers: &HeaderMap) -> HeaderMap {
    let mut forwarded = HeaderMap::new();
    for name in [
        header::AUTHORIZATION,
        header::HeaderName::from_static("traceparent"),
        // Vendor sampling/routing state: a shard that gets
        // `traceparent` without it loses whatever the upstream tracer
        // decided about this trace (ADR 0008 §10).
        header::HeaderName::from_static("tracestate"),
        header::HeaderName::from_static("x-amzn-trace-id"),
    ] {
        if let Some(value) = headers.get(&name) {
            forwarded.insert(name, value.clone());
        }
    }
    // The router's OWN current span — `taguru.shard_call`, entered by
    // the caller before this runs — not the inbound header: a shard
    // must parent under the span that dispatched it, or the fan-out
    // collapses into one flat level and the router's own time vanishes
    // from the trace. Overwrites the two W3C headers copied above; the
    // AWS form is left as the caller sent it, since Taguru never mints
    // that spelling. A no-op with export off, which is what keeps the
    // copy above meaningful in that mode (ADR 0008 §10).
    inject_current_trace(&mut forwarded);
    forwarded
}

/// Overwrites `traceparent`/`tracestate` with the router's current
/// span via [`crate::trace::inject_current`], then drops the
/// empty-but-present `tracestate` that
/// `TraceContextPropagator::inject_context` always sets alongside
/// `traceparent` even when it has nothing to carry — a shard that got
/// no inbound `tracestate` must not receive an empty one just because
/// export happens to be on. Shared by the fan-out's
/// [`forward_headers`] and the transparent proxy's outbound hop
/// (issue #696) — the two places the router speaks to a shard.
pub(super) fn inject_current_trace(forwarded: &mut HeaderMap) {
    crate::trace::inject_current(forwarded);
    if forwarded
        .get(header::HeaderName::from_static("tracestate"))
        .is_some_and(|value| value.is_empty())
    {
        forwarded.remove(header::HeaderName::from_static("tracestate"));
    }
}

pub(super) struct Unanswered {
    pub(super) error: String,
    pub(super) timed_out: bool,
    pub(super) probe_silent: bool,
}

impl Unanswered {
    pub(super) fn probe_silent() -> Self {
        Self {
            error: "gave an earlier probe no answer, not asked again yet".to_string(),
            timed_out: false,
            probe_silent: true,
        }
    }
}

impl RouterState {
    /// One buffered round trip to a shard — the fan-out building
    /// block. `Err` is TRANSPORT failure only (connect, timeout, torn
    /// body); an HTTP error status is an answer, not an `Err`. `map`
    /// is the caller's request-scoped snapshot — `shard` indexes into
    /// IT, not into whatever the live map has become.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_shard(
        &self,
        map: &RouteMap,
        shard: usize,
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Option<Bytes>,
        deadline: Deadline,
    ) -> Result<ShardAnswer, String> {
        self.ask_shard(map, shard, method, path_and_query, headers, body, deadline)
            .await
            .map_err(|unanswered| unanswered.error)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn ask_shard(
        &self,
        map: &RouteMap,
        shard: usize,
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: Option<Bytes>,
        deadline: Deadline,
    ) -> Result<ShardAnswer, Unanswered> {
        // A causal CHILD of one router request with a fully contained
        // lifetime — not a span link, which would lose that
        // containment (ADR 0008 §3, §7). Created before
        // `forward_headers` so `inject_current` picks up this span,
        // not whatever the router's own request span happens to be.
        let span = crate::trace::span!(
            "taguru.shard_call",
            otel.kind = "client",
            otel.name = %format!("{method} -> shard {shard}"),
            taguru.shard.index = shard as i64,
            http.request.method = %method,
            http.response.status_code = tracing::field::Empty,
            taguru.shard.outcome = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let url = format!("{}{}", map.url(shard), path_and_query);
        // Header injection has to see `span`, and building the request
        // is synchronous — so it happens inside `in_scope`, while the
        // round trip below rides `.instrument` instead (a thread-local
        // guard cannot survive `fan_out`'s `join_all` interleaving).
        let mut request = span.in_scope(|| {
            self.inner
                .client
                .request(method, url)
                .headers(forward_headers(headers))
        });
        let limit = budget(deadline);
        if let Some(limit) = limit {
            request = request.timeout(limit);
        }
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        let outcome = async {
            let response = request.send().await?;
            let status = response.status();
            let body = response.bytes().await?;
            Ok::<ShardAnswer, reqwest::Error>(ShardAnswer { status, body })
        }
        .instrument(span.clone())
        .await;
        match outcome {
            Ok(answer) => {
                let shard_outcome = if answer.status.is_success() {
                    "ok"
                } else {
                    "http_error"
                };
                self.inner
                    .metrics
                    .record_shard(map.url(shard), shard_outcome);
                span.record(
                    "http.response.status_code",
                    i64::from(answer.status.as_u16()),
                );
                span.record("taguru.shard.outcome", shard_outcome);
                // An HTTP error status from a shard is an answer, not
                // a client-span failure — only the transport (`Err`)
                // arm below marks this span ERROR.
                Ok(answer)
            }
            Err(error) => {
                self.inner.metrics.record_shard(map.url(shard), "unreached");
                span.record("taguru.shard.outcome", "unreached");
                span.record("otel.status_code", "ERROR");
                let timed_out = error.is_timeout();
                Err(Unanswered {
                    error: match limit.filter(|_| timed_out) {
                        Some(limit) => {
                            format!("{error}: no answer within {:.1}s", limit.as_secs_f64())
                        }
                        None => error.to_string(),
                    },
                    timed_out,
                    probe_silent: false,
                })
            }
        }
    }

    /// [`Self::call_shard`] across a shard set, concurrently and
    /// within [`FAN_OUT_SHARE`] of what `deadline` leaves; answers
    /// come back labeled by shard index (into `map`, the caller's
    /// request-scoped snapshot). A shard the request gives up on
    /// ([`RequestMap`]) is not called and comes back `Err`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn fan_out<F>(
        &self,
        map: &RequestMap,
        shards: &[usize],
        method: Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body_for: F,
        deadline: Deadline,
    ) -> Vec<(usize, Result<ShardAnswer, String>)>
    where
        F: Fn(usize) -> Option<Bytes>,
    {
        let deadline = share_of_budget(deadline, FAN_OUT_SHARE.0, FAN_OUT_SHARE.1);
        let calls = shards.iter().map(|&shard| {
            let method = method.clone();
            let body = body_for(shard);
            async move {
                if map.gives_up_on(shard) {
                    return (shard, Err(Unanswered::probe_silent().error));
                }
                (
                    shard,
                    self.call_shard(map, shard, method, path_and_query, headers, body, deadline)
                        .await,
                )
            }
        });
        futures_util::future::join_all(calls).await
    }

    /// The MCP manual: the first shard's `GET /protocol`, fetched with
    /// the MCP caller's headers so a shard with keys judges the
    /// caller's bearer, as it does for every dispatched tool call
    /// (#1239). A keyless fetch that succeeds means the shards demand
    /// no key, so it is cached for the process lifetime; a fetch made
    /// with a bearer is answered but not cached, so a caller without
    /// a valid key never reads the manual through another's. Until a
    /// shard answers: the local text with the router's own version
    /// block — the same facts its `GET /version` answers (ADR 0005 §6),
    /// which are the router build's and so do not depend on any shard —
    /// and no semantic-tier paragraph, since that is a shard fact this
    /// router cannot know without one answering.
    pub(super) async fn mcp_instructions(
        &self,
        headers: &HeaderMap,
        deadline: Deadline,
    ) -> Arc<String> {
        if let Some(cached) = self.inner.instructions.get() {
            return Arc::clone(cached);
        }
        let keyless = !headers.contains_key(header::AUTHORIZATION);
        let map = self.map();
        for shard in map.all() {
            let fetch = self
                .call_shard(
                    &map,
                    shard,
                    Method::GET,
                    "/protocol",
                    headers,
                    None,
                    deadline,
                )
                .await;
            if let Ok(answer) = fetch
                && answer.status.is_success()
                && let Ok(text) = std::str::from_utf8(&answer.body)
            {
                let manual = Arc::new(text.to_string());
                if !keyless {
                    return manual;
                }
                let _ = self.inner.instructions.set(Arc::clone(&manual));
                return Arc::clone(self.inner.instructions.get().unwrap_or(&manual));
            }
        }
        Arc::new(api::protocol_text(Some(&api::protocol_trailer(
            None, false,
        ))))
    }
}
