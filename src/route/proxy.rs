//! The streaming proxy for `context`-scoped verbs: same method, path,
//! and body streamed straight to the owning shard, headers minus the
//! hop-by-hop set — the response is the shard's own bytes.

use super::*;

/// Strips what must not cross a proxy hop: the RFC 9110 hop-by-hop
/// set, `Host` (reqwest recomputes it for the shard), and the length/
/// framing headers the outbound client re-derives from the body it
/// actually sends.
fn hop_headers(headers: &HeaderMap) -> HeaderMap {
    let mut forwarded = headers.clone();
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
        header::HOST,
        header::CONTENT_LENGTH,
    ] {
        forwarded.remove(name);
    }
    forwarded.remove("keep-alive");
    forwarded
}

/// Whether `path` carries a dot segment — `.` or `..`, raw or with
/// either dot percent-encoded (`%2e`, `%2E`), which the URL parser on
/// the outbound side decodes and resolves alike. The proxy forwards
/// the inbound path verbatim, and the shard-side URL parse applies
/// RFC 3986 dot-segment removal to it: without this check,
/// `POST /contexts/sake/../../import` matches the `{*rest}` wildcard,
/// picks shard-of(`sake`), and reaches that shard as `POST /import` —
/// past the router's own routing of every batch to its owning shard,
/// and onto any endpoint or unmapped context the shard hosts. A dot
/// segment has no legitimate reading here (no context-scoped verb's
/// path contains one), so it is refused whole rather than resolved.
/// A `\` delimits segments too: the outbound URL parser reads it as `/`
/// in an http(s) URL (WHATWG special-scheme parsing), so
/// `/contexts/sake/..\..\import` resolves exactly like the `/` form.
fn has_dot_segment(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| {
        let decoded = segment.replace("%2E", ".").replace("%2e", ".");
        decoded == "." || decoded == ".."
    })
}

/// The refusal for a dot segment: the single-instance `invalid_argument`
/// shape, naming what was refused but never resolving it.
fn dot_segment_refusal(path: &str, started_at: Instant) -> Response {
    api::error(
        ErrorCode::InvalidArgument,
        format!("path '{path}' carries a dot segment ('.' or '..'); not proxied"),
        started_at,
    )
}

pub(super) async fn proxy_context_root(
    State(state): State<RouterState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    request: Request,
) -> Response {
    proxy_context(state, id, None, deadline, request).await
}

pub(super) async fn proxy_context_sub(
    State(state): State<RouterState>,
    axum::extract::Path((id, rest)): axum::extract::Path<(String, String)>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    request: Request,
) -> Response {
    proxy_context(state, id, Some(rest), deadline, request).await
}

/// `POST /contexts` — the one `context` verb with no id in its path
/// (the shard mints the id, ADR 0045). The destination is decided by
/// the create body's display NAME against the route map, which still
/// keys on names: the map keeps deciding where new `contexts` go,
/// exactly as it decided the old name-addressed create.
///
/// A single instance refuses the caller (401, a context-scoped key's
/// 403) before it reads the body, and the router holds no keyring, so
/// it never answers a create refusal of its own ahead of the shards':
/// before refusing a body without a usable name, or a name no shard
/// owns, it puts an empty-name create to a shard
/// ([`create_refused_by_a_shard`]). The caller's body itself is never
/// sent there - serde also reads a struct from a JSON array, so a body
/// the router finds no name in can still create on a shard that does
/// not own it.
pub(super) async fn route_create_context(
    State(state): State<RouterState>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started_at = Instant::now();
    let name = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("name")
                .and_then(|name| name.as_str().map(str::to_string))
        });
    let map = state.map();
    let Some(name) = name else {
        if let Some(refusal) = create_refused_by_a_shard(&state, &map, &headers, deadline).await {
            return refusal;
        }
        return api::error(
            ErrorCode::InvalidArgument,
            "the create body must be JSON carrying the context's name — the router routes \
             a create by it",
            started_at,
        );
    };
    let Some(shard) = map.shard_of(&name) else {
        if let Some(refusal) = create_refused_by_a_shard(&state, &map, &headers, deadline).await {
            return refusal;
        }
        return api::error(
            ErrorCode::InvalidArgument,
            format!(
                "no shard owns context '{name}': add a route-map entry for it, or a \
                 '*' fallback for unmapped contexts (TAGURU_ROUTE_MAP)"
            ),
            started_at,
        );
    };
    match state
        .call_shard(
            &map,
            shard,
            Method::POST,
            "/contexts",
            &hop_headers(&headers),
            Some(body),
            deadline,
        )
        .await
    {
        Ok(answer) => {
            // The shard just told us it owns the id it minted: cached,
            // so a context created through the router never pays a
            // first-touch probe.
            if answer.status.is_success()
                && let Ok(envelope) =
                    serde_json::from_slice::<ShardEnvelope<serde_json::Value>>(&answer.body)
                && let Some(id) = envelope.result.get("id").and_then(|id| id.as_str())
            {
                map.owners.remember(id, shard);
            }
            passthrough(answer)
        }
        Err(error) => api::error(
            ErrorCode::ShardUnreachable,
            format!(
                "shard {} (owning context '{name}') is unreachable: {error}",
                map.url(shard)
            ),
            started_at,
        ),
    }
}

/// The shard's own refusal of the caller for a create, if it has one:
/// a `POST /contexts {"name": ""}` - which no shard can apply, the
/// empty name being refused after the auth and scope checks - whose
/// 401 or 403 is the single instance's first answer. `None` when the
/// shard would let the caller create (its 400 for the empty name) or
/// could not be asked.
async fn create_refused_by_a_shard(
    state: &RouterState,
    map: &RouteMap,
    headers: &HeaderMap,
    deadline: Deadline,
) -> Option<Response> {
    let shard = map.all().next()?;
    let answer = state
        .call_shard(
            map,
            shard,
            Method::POST,
            "/contexts",
            &hop_headers(headers),
            Some(Bytes::from_static(br#"{"name":""}"#)),
            deadline,
        )
        .await
        .ok()?;
    matches!(
        answer.status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    )
    .then(|| passthrough(answer))
}

/// Which shard answers for a path id. The route map still keys on
/// display names — a path that now carries the ID cannot consult it —
/// so ownership is resolved by asking the shards themselves: one
/// probe (`GET /contexts/{id}`, the caller's own credentials) per
/// distinct shard, concurrently. A single-shard map skips the probes
/// outright; so the common deployments (one shard, or one plus a
/// `*` line naming it) pay nothing. Each probe is a request the
/// shard's rate limiter charges to the caller's key, so the verdict
/// is cached per map snapshot ([`config::OwnerCache`]): only the first
/// touch of an id (per router, per map reload) pays the probes. A
/// verdict reached while a shard could not be asked is not cached.
enum Owner {
    Shard(usize),
    Answered(Response),
}

/// [`locate_owner`]'s verdict: the owning shard, a clean "no shard
/// holds it" (every shard answered 404), a response that already is
/// the answer (a refusal passed through, a mid-move stray held by
/// several), or — no reachable shard holds it but some could not be
/// asked — `Unreached`: the ready-made `shard_unreachable` refusal
/// beside the shards it names. Most callers just answer with the
/// refusal; a fan-out search instead sends the id to those shards, so
/// a dead shard degrades to a labeled partial exactly as it did when
/// the route map placed contexts statically. `Unconfirmed`: one shard
/// holds it and another gave the probe no answer (timed out, or under
/// [`config::ProbeSilence`]), so a second copy cannot be ruled out.
/// Reads go to the holder; a write answers with the refusal.
pub(super) enum Located {
    Shard(usize),
    Unconfirmed {
        holder: usize,
        refusal: Response,
    },
    Missing,
    Answered(Response),
    Unreached {
        shards: Vec<usize>,
        refusal: Response,
    },
}

/// The single-instance refusal order over several probed ids: a scope
/// refusal (403) on any id outranks every other refusal, because a
/// single instance checks the key's grant over the whole request
/// before it checks existence; otherwise the first refusal in request
/// order answers. The router holds no keyring, so it learns a scope
/// refusal only from the shard a later id's probe reaches - which is
/// why an earlier id's 404 is held instead of answered.
#[derive(Default)]
pub(super) struct FirstRefusal(Option<Response>);

impl FirstRefusal {
    /// Records one id's refusal; `Err` when it answers at once.
    pub(super) fn note(&mut self, refusal: Response) -> Result<(), Box<Response>> {
        if refusal.status() == StatusCode::FORBIDDEN {
            return Err(Box::new(refusal));
        }
        self.0.get_or_insert(refusal);
        Ok(())
    }

    /// Whether a refusal is held, waiting for every id's probe.
    pub(super) fn holds(&self) -> bool {
        self.0.is_some()
    }

    /// The held refusal, once every id has been probed.
    pub(super) fn finish(self) -> Result<(), Box<Response>> {
        self.0.map_or(Ok(()), |refusal| Err(Box::new(refusal)))
    }
}

/// [`resolve_owner`] for callers that treat "nowhere" as a state, not
/// an error — a fan-out search, which sends an id whose shard is down
/// to that shard so it surfaces as a labeled partial. A cached verdict
/// answers without a probe: the shard it names still refuses an id it
/// no longer holds in its own words (and the proxy forgets the entry
/// on that answer), so a stale hit costs one 404, never a misplaced
/// write. Callers that PLACE data from the verdict use
/// [`probe_owner`] instead.
pub(super) async fn locate_owner(
    state: &RouterState,
    map: &RequestMap,
    id: &str,
    headers: &HeaderMap,
    deadline: Deadline,
    started_at: Instant,
) -> Located {
    if let Some(shard) = map.owners.get(id) {
        return Located::Shard(shard);
    }
    probe_owner(state, map, id, headers, deadline, started_at).await
}

/// [`locate_owner`] that always asks the shards, never the cache —
/// for verdicts that decide where data LANDS: `POST /import`, whose
/// header's `create` block decides where an id that no shard holds
/// yet should land (#965), and `group` writes, which project members
/// per shard and broadcast sequentially. A stale cached owner there
/// would create the context on the wrong shard, or leave a `group`
/// write applied on the shards before the one that refuses the
/// member. The verdict it finds still fills the cache when every
/// shard answered.
pub(super) async fn probe_owner(
    state: &RouterState,
    map: &RequestMap,
    id: &str,
    headers: &HeaderMap,
    deadline: Deadline,
    started_at: Instant,
) -> Located {
    let shards: Vec<usize> = map.all().collect();
    // One shard is the only place any verdict can land, so asking it
    // would only cost a hop. A caller whose verdict depends on whether
    // the id EXISTS (an import `create` block whose name the map does
    // not route) calls [`ask_shards`] directly instead.
    if let [only] = shards.as_slice() {
        return Located::Shard(*only);
    }
    ask_shards(state, map, &shards, id, headers, deadline, started_at).await
}

/// [`probe_owner`] checked against the route map's id line, for the
/// callers that PLACE data by the verdict (ADR 0058 §2.2): an id that
/// one shard holds while the map pins it to another is a move left
/// half-done — the copy should be gone, or the line is stale — and
/// writing to either shard would pick one side silently, so it is
/// refused. A pinned id no shard holds comes back [`Located::Missing`]
/// for the caller to place on [`RouteMap::pinned`].
pub(super) async fn probe_placement(
    state: &RouterState,
    map: &RequestMap,
    id: &str,
    headers: &HeaderMap,
    deadline: Deadline,
    started_at: Instant,
) -> Located {
    let located = probe_owner(state, map, id, headers, deadline, started_at).await;
    match (located, map.pinned(id)) {
        (Located::Shard(holder), Some(pinned)) if holder != pinned => {
            Located::Answered(pin_conflict(map, id, holder, pinned, started_at))
        }
        (located, _) => located,
    }
}

/// The refusal [`probe_placement`] gives an id held away from its
/// id line.
fn pin_conflict(
    map: &RouteMap,
    id: &str,
    holder: usize,
    pinned: usize,
    started_at: Instant,
) -> Response {
    api::error(
        ErrorCode::Conflict,
        format!(
            "context '{id}' is held by shard {}, but the route map pins it to {} — a move \
             left half-done? delete the copy that should not be there, or correct the id's \
             line in TAGURU_ROUTE_MAP; nothing was applied",
            map.url(holder),
            map.url(pinned)
        ),
        started_at,
    )
}

/// [`probe_owner`] without its single-shard shortcut: asks every shard
/// in `shards` whether it holds `id`, so a lone shard's 404 still comes
/// back as [`Located::Missing`]. A shard under
/// [`config::ProbeSilence`] is not asked and counts as unreached.
pub(super) async fn ask_shards(
    state: &RouterState,
    map: &RequestMap,
    shards: &[usize],
    id: &str,
    headers: &HeaderMap,
    deadline: Deadline,
    started_at: Instant,
) -> Located {
    let path = format!("/contexts/{id}");
    let forwarded = hop_headers(headers);
    let probe_deadline = share_of_budget(deadline, PROBE_SHARE.0, PROBE_SHARE.1);
    let asked_at = Instant::now();
    let outcomes = futures_util::future::join_all(shards.iter().map(|&shard| {
        let (path, forwarded) = (&path, &forwarded);
        async move {
            if map.skips_probe_of(shard) {
                return (shard, Err(Unanswered::probe_silent()));
            }
            let asked = state
                .ask_shard(
                    map,
                    shard,
                    Method::GET,
                    path,
                    forwarded,
                    None,
                    probe_deadline,
                )
                .await;
            (shard, asked)
        }
    }))
    .await;
    let waited = asked_at.elapsed();
    let mut owners: Vec<usize> = Vec::new();
    let mut refused: Option<ShardAnswer> = None;
    let mut unreached: Vec<String> = Vec::new();
    let mut unreached_shards: Vec<usize> = Vec::new();
    let mut gave_no_answer: Vec<String> = Vec::new();
    for (shard, outcome) in outcomes {
        if outcome.is_ok() {
            map.probe_answered(shard);
        }
        match outcome {
            Ok(answer) if answer.status.is_success() => owners.push(shard),
            // 404 = "not here"; anything else (a scoped key's 403, a
            // shard's 500) is remembered — with no owner found it IS
            // the answer, in the shard's own shape.
            Ok(answer) if answer.status == StatusCode::NOT_FOUND => {}
            Ok(answer) => refused = refused.or(Some(answer)),
            Err(unanswered) => {
                if unanswered.timed_out {
                    map.probe_timed_out(shard, waited);
                }
                let named = format!("{}: {}", map.url(shard), unanswered.error);
                if unanswered.timed_out || unanswered.probe_silent {
                    gave_no_answer.push(named.clone());
                }
                unreached.push(named);
                unreached_shards.push(shard);
            }
        }
    }
    match owners.as_slice() {
        [owner] => {
            if unreached.is_empty() {
                map.owners.remember(id, *owner);
            } else if map.owners.get(id).is_some_and(|cached| cached != *owner) {
                map.owners.forget(id);
            }
            // An id line, or an earlier verdict every shard answered,
            // already says which shard is the owner.
            if gave_no_answer.is_empty()
                || map.pinned(id) == Some(*owner)
                || map.owners.get(id) == Some(*owner)
            {
                return Located::Shard(*owner);
            }
            Located::Unconfirmed {
                holder: *owner,
                refusal: api::error(
                    ErrorCode::ShardUnreachable,
                    format!(
                        "context '{id}' is held by shard {}, but these gave no answer and may \
                         hold a second copy: {}; nothing was applied",
                        map.url(*owner),
                        gave_no_answer.join("; ")
                    ),
                    started_at,
                ),
            }
        }
        [] => {
            if let Some(answer) = refused {
                return Located::Answered(passthrough(answer));
            }
            if !unreached.is_empty() {
                return Located::Unreached {
                    shards: unreached_shards,
                    refusal: api::error(
                        ErrorCode::ShardUnreachable,
                        format!(
                            "context '{id}' was not found on any reachable shard, and these \
                             could not be asked: {}",
                            unreached.join("; ")
                        ),
                        started_at,
                    ),
                };
            }
            // Every shard said 404: a cached owner (an import's fresh
            // probe can run past one) is stale.
            map.owners.forget(id);
            Located::Missing
        }
        several => {
            // Never cached: the next request must see the conflict too.
            map.owners.forget(id);
            Located::Answered(api::error(
                ErrorCode::Conflict,
                format!(
                    "context '{id}' is held by {} shards ({}) — mid-move stray? the router \
                     refuses every verb on it, DELETE included: delete the stray copy directly \
                     on the shard that should not hold it, then address the context through \
                     the router again",
                    several.len(),
                    several
                        .iter()
                        .map(|&shard| map.url(shard))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                started_at,
            ))
        }
    }
}

async fn resolve_owner(
    state: &RouterState,
    map: &RequestMap,
    id: &str,
    only_reads: bool,
    headers: &HeaderMap,
    deadline: Deadline,
    started_at: Instant,
) -> Owner {
    match locate_owner(state, map, id, headers, deadline, started_at).await {
        Located::Shard(shard) => Owner::Shard(shard),
        Located::Unconfirmed { holder, .. } if only_reads => Owner::Shard(holder),
        Located::Unconfirmed { refusal, .. } => Owner::Answered(refusal),
        Located::Answered(response) => Owner::Answered(response),
        Located::Unreached { refusal, .. } => Owner::Answered(refusal),
        Located::Missing => Owner::Answered(api::error(
            ErrorCode::NoContext,
            format!("context '{id}' not found"),
            started_at,
        )),
    }
}

/// Whether a context verb leaves the context as it is, by the role the
/// shard demands for it (`HEAD` as its `GET`); an unclassified verb
/// counts as a write.
fn only_reads(method: &Method, rest: Option<&str>) -> bool {
    let route = match rest {
        Some(rest) => format!("/contexts/{{id}}/{rest}"),
        None => "/contexts/{id}".to_string(),
    };
    let method = if *method == Method::HEAD {
        &Method::GET
    } else {
        method
    };
    crate::auth::required_role(method, &route) == crate::auth::Role::Read
}

/// The transparent hop: same method, same path and query, headers
/// minus the hop-by-hop set, body streamed out and the shard's answer
/// streamed back — the response is the shard's own bytes, error
/// shapes included. `rest` is the path below `/contexts/{id}`; without
/// one, a successful `DELETE` drops the context.
async fn proxy_context(
    state: RouterState,
    id: String,
    rest: Option<String>,
    deadline: Deadline,
    request: Request,
) -> Response {
    let started_at = Instant::now();
    let root = rest.is_none();
    // Before the map is consulted: a dot segment is refused whatever
    // shard the context name would pick, and the refusal names the
    // path as received, encoded segments included.
    if has_dot_segment(request.uri().path()) {
        return dot_segment_refusal(request.uri().path(), started_at);
    }
    // The id as axum decoded it: a percent-encoded `/` survives the raw
    // dot-segment test above, but `..%2F..%2Fhealth` decodes to a path
    // the probe's URL would resolve onto another shard endpoint. Only a
    // context id is probed - the single instance's own 400 otherwise.
    if let Some(refusal) = api::invalid_context_id_path(&id, started_at) {
        return refusal;
    }
    let map = state.map();
    let shard = match resolve_owner(
        &state,
        &map,
        &id,
        only_reads(request.method(), rest.as_deref()),
        request.headers(),
        deadline,
        started_at,
    )
    .await
    {
        Owner::Shard(shard) => shard,
        Owner::Answered(response) => return response,
    };
    let (parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|paq| paq.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    let url = format!("{}{}", map.url(shard), path_and_query);
    // A causal child of the router's request span, same shape as the
    // fan-out's `call_shard` (issue #696): the shard's BYTES stay
    // untouched, but the trace headers are the router's own outbound
    // call — `inject_current_trace` overwrites the W3C pair so the
    // shard's request span parents under this hop instead of skipping
    // it (and, with no inbound `traceparent`, instead of starting a
    // parentless trace of its own). A no-op with export off, which is
    // what keeps the bare pass-through in that mode. Unlike
    // `call_shard`, the response is streamed, not buffered: this span
    // closes once the shard's status and headers are in, so it times
    // the dispatch, not the body transfer.
    let span = crate::trace::span!(
        "taguru.shard_call",
        otel.kind = "client",
        otel.name = %format!("{} -> shard {shard}", parts.method),
        taguru.shard.index = shard as i64,
        http.request.method = %parts.method,
        http.response.status_code = tracing::field::Empty,
        taguru.shard.outcome = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    // Header injection has to see `span`, and building the request is
    // synchronous — so it happens inside `in_scope`, while the
    // dispatch below rides `.instrument` (same split as `call_shard`).
    let mut outbound = span.in_scope(|| {
        let mut forwarded = hop_headers(&parts.headers);
        inject_current_trace(&mut forwarded);
        state
            .inner
            .client
            .request(parts.method.clone(), url)
            .headers(forwarded)
            .body(reqwest::Body::wrap_stream(body.into_data_stream()))
    });
    if let Some(limit) = budget(deadline) {
        outbound = outbound.timeout(limit);
    }
    match outbound.send().instrument(span.clone()).await {
        Ok(answer) => {
            let shard_outcome = if answer.status().is_success() {
                "ok"
            } else {
                "http_error"
            };
            state
                .inner
                .metrics
                .record_shard(map.url(shard), shard_outcome);
            let status = answer.status();
            span.record("http.response.status_code", i64::from(status.as_u16()));
            // An HTTP error status from the shard is an answer this
            // proxy relays verbatim, not a client-span failure — only
            // the transport arm below marks this span ERROR.
            span.record("taguru.shard.outcome", shard_outcome);
            if forgets_owner(status, root, &parts.method) {
                map.owners.forget(&id);
            }
            let headers = hop_headers(answer.headers());
            let mut response = Response::builder().status(status);
            if let Some(response_headers) = response.headers_mut() {
                *response_headers = headers;
            }
            response
                .body(Body::from_stream(answer.bytes_stream()))
                .unwrap_or_else(|error| {
                    api::error(
                        ErrorCode::Internal,
                        format!("could not assemble the proxied response: {error}"),
                        started_at,
                    )
                })
        }
        Err(error) => {
            state
                .inner
                .metrics
                .record_shard(map.url(shard), "unreached");
            span.record("taguru.shard.outcome", "unreached");
            span.record("otel.status_code", "ERROR");
            // A cached owner that cannot be reached is no longer trusted:
            // the next request re-probes, so a context moved off a dead
            // shard is found where it now lives instead of answering 502
            // until the next map reload.
            map.owners.forget(&id);
            api::error(
                ErrorCode::ShardUnreachable,
                format!(
                    "shard {} (owning context '{id}') is unreachable: {error}",
                    map.url(shard)
                ),
                started_at,
            )
        }
    }
}

/// Whether the owner's answer makes the cached id→shard verdict
/// suspect: a 404 (the shard no longer holds the id — or holds it but
/// not the sub-resource; a re-probe sorts out which), a 409 (a
/// mid-move stray, among others), or a successful `DELETE` of the
/// context itself.
pub(super) fn forgets_owner(status: StatusCode, root: bool, method: &Method) -> bool {
    status == StatusCode::NOT_FOUND
        || status == StatusCode::CONFLICT
        || (root && *method == Method::DELETE && status.is_success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_verb_only_reads_when_the_shard_demands_no_more_than_the_read_role() {
        for (method, rest) in [
            (Method::GET, None),
            (Method::HEAD, None),
            (Method::GET, Some("export")),
            (Method::POST, Some("query")),
            (Method::POST, Some("sources/lookup")),
        ] {
            assert!(only_reads(&method, rest), "{method} {rest:?}");
        }
        for (method, rest) in [
            (Method::PATCH, None),
            (Method::DELETE, None),
            (Method::POST, Some("associations")),
            (Method::POST, Some("sources/retract")),
            (Method::POST, Some("compact")),
            (Method::POST, Some("not-a-verb")),
        ] {
            assert!(!only_reads(&method, rest), "{method} {rest:?}");
        }
    }

    #[test]
    fn the_owner_is_forgotten_on_404_409_and_a_context_delete_only() {
        for status in [StatusCode::NOT_FOUND, StatusCode::CONFLICT] {
            for root in [true, false] {
                assert!(forgets_owner(status, root, &Method::GET), "{status} {root}");
            }
        }
        assert!(forgets_owner(StatusCode::OK, true, &Method::DELETE));
        // A sub-resource delete leaves the context where it is.
        assert!(!forgets_owner(StatusCode::OK, false, &Method::DELETE));
        // A refused delete leaves it too.
        assert!(!forgets_owner(StatusCode::FORBIDDEN, true, &Method::DELETE));
        for status in [
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(!forgets_owner(status, true, &Method::GET), "{status}");
            assert!(!forgets_owner(status, false, &Method::POST), "{status}");
        }
    }

    /// The cache is bounded: a new id past the cap evicts one entry
    /// rather than growing, and re-remembering a known id evicts
    /// nothing.
    #[test]
    fn the_owner_cache_stays_within_its_cap() {
        let map = RouteMap::parse("a = http://a:1\nb = http://b:1\n").unwrap();
        for index in 0..config::OWNER_CACHE_CAPACITY {
            map.owners.remember(&format!("id-{index}"), index % 2);
        }
        assert_eq!(map.owners.len(), config::OWNER_CACHE_CAPACITY);
        map.owners.remember("id-0", 1);
        assert_eq!(map.owners.len(), config::OWNER_CACHE_CAPACITY);
        assert_eq!(map.owners.get("id-0"), Some(1));
        map.owners.remember("fresh", 0);
        assert_eq!(map.owners.len(), config::OWNER_CACHE_CAPACITY);
        assert_eq!(map.owners.get("fresh"), Some(0));
        map.owners.forget("fresh");
        assert_eq!(map.owners.get("fresh"), None);
    }

    #[test]
    fn a_share_of_the_budget_is_that_fraction_of_what_the_deadline_leaves() {
        let quarter = share_of_budget(Deadline::after(Duration::from_secs(80)), 1, 4);
        assert!(quarter.remaining() <= Duration::from_secs(20));
        assert!(quarter.remaining() > Duration::from_secs(19));
        let most = share_of_budget(Deadline::after(Duration::from_secs(80)), 9, 10);
        assert!(most.remaining() <= Duration::from_secs(72));
        assert!(most.remaining() > Duration::from_secs(71));
        assert_eq!(
            share_of_budget(Deadline::unbounded(), 1, 4).remaining(),
            Duration::MAX
        );
    }

    #[test]
    fn a_probe_silence_lasts_as_long_as_the_wait_it_was_kept_for() {
        let map = RouteMap::parse("a = http://a:1\nb = http://b:1\n").unwrap();
        assert!(!map.probe_silence.holds(0));
        map.probe_silence.keep_for(0, Duration::from_millis(300));
        assert!(map.probe_silence.holds(0));
        assert!(!map.probe_silence.holds(1));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!map.probe_silence.holds(0));
    }

    #[test]
    fn a_shorter_wait_never_cuts_a_probe_silence_short() {
        let map = RouteMap::parse("a = http://a:1\nb = http://b:1\n").unwrap();
        map.probe_silence.keep_for(0, Duration::from_secs(60));
        map.probe_silence.keep_for(0, Duration::ZERO);
        assert!(map.probe_silence.holds(0));
        map.probe_silence.keep_for(1, Duration::ZERO);
        map.probe_silence.keep_for(1, Duration::from_secs(60));
        assert!(map.probe_silence.holds(1));
    }

    fn two_shard_map() -> Arc<RouteMap> {
        Arc::new(RouteMap::parse("a = http://a:1\nb = http://b:1\n").unwrap())
    }

    #[test]
    fn a_request_gives_up_on_a_shard_its_probe_skipped_or_timed_out_on_after_the_silence_ends() {
        let map = two_shard_map();
        let skipped = RequestMap::new(Arc::clone(&map));
        let timed_out = RequestMap::new(Arc::clone(&map));
        timed_out.probe_timed_out(0, Duration::from_millis(300));
        assert!(skipped.skips_probe_of(0));
        std::thread::sleep(Duration::from_millis(400));
        for request in [&skipped, &timed_out] {
            assert!(request.gives_up_on(0));
            assert!(!request.gives_up_on(1));
            assert!(!request.skips_probe_of(0));
        }
        assert!(!RequestMap::new(map).gives_up_on(0));
    }

    #[test]
    fn a_request_asks_a_shard_again_whose_later_probe_answered() {
        let request = RequestMap::new(two_shard_map());
        request.probe_timed_out(0, Duration::ZERO);
        assert!(request.gives_up_on(0));
        request.probe_answered(0);
        assert!(!request.gives_up_on(0));
    }

    #[test]
    fn a_request_whose_probes_met_no_silence_gives_up_only_while_one_holds() {
        let map = two_shard_map();
        let bystander = RequestMap::new(Arc::clone(&map));
        RequestMap::new(map).probe_timed_out(0, Duration::from_millis(300));
        assert!(bystander.gives_up_on(0));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!bystander.gives_up_on(0));
    }

    /// A hot reload builds a new map, and the new map's cache starts
    /// empty: no verdict learned against the old shard list survives.
    #[test]
    fn a_reloaded_map_starts_with_an_empty_owner_cache() {
        let state = RouterState {
            inner: Arc::new(RouterInner {
                map: parking_lot::RwLock::new(Arc::new(
                    RouteMap::parse("a = http://a:1\nb = http://b:1\n").unwrap(),
                )),
                client: reqwest::Client::new(),
                metrics: RouterMetrics::default(),
                instructions: OnceLock::new(),
            }),
        };
        state.map().owners.remember("ctx", 1);
        assert_eq!(state.map().owners.get("ctx"), Some(1));
        state.swap_map(RouteMap::parse("b = http://b:1\na = http://a:1\n").unwrap());
        assert_eq!(state.map().owners.get("ctx"), None);
    }

    /// A dot segment, raw or percent-encoded in either case, is one;
    /// a segment that merely contains dots (`.well-known`, `a..b`,
    /// `..foo`) is not.
    #[test]
    fn a_dot_segment_is_a_whole_segment_raw_or_percent_encoded() {
        for path in [
            "/contexts/sake/..",
            "/contexts/sake/../../import",
            "/contexts/../x",
            "/contexts/sake/./recall",
            "/contexts/sake/%2e%2e/flush",
            "/contexts/sake/%2E%2E/flush",
            "/contexts/sake/.%2e/flush",
            "/contexts/%2e/x",
            "/contexts/sake/associations/..",
            "/contexts/sake/..\\..\\import",
            "/contexts/sake/..\\flush",
            "/contexts/sake/x\\%2e%2e\\%2e%2e\\import",
        ] {
            assert!(has_dot_segment(path), "{path}");
        }
        for path in [
            "/contexts/sake",
            "/contexts/sake/recall",
            "/contexts/.well-known/x",
            "/contexts/a..b/recall",
            "/contexts/..foo/recall",
            "/contexts/foo../recall",
            "/contexts/sake/associations",
            "/contexts/sake//recall",
            "/contexts/%E6%97%A5%E6%9C%AC%E9%85%92/recall",
        ] {
            assert!(!has_dot_segment(path), "{path}");
        }
    }

    #[tokio::test]
    async fn the_refusal_is_the_invalid_argument_shape_naming_the_path() {
        let response = dot_segment_refusal("/contexts/sake/../../import", Instant::now());
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error");
        assert_eq!(body["code"], "invalid_argument");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("/contexts/sake/../../import"),
            "{body}"
        );
    }
}
