use std::time::{Duration, Instant};

use axum::extract::State;
use axum::response::{IntoResponse, Response};

use serde::{Deserialize, Serialize};

use taguru::deadline::Deadline;

use crate::metrics::ErrorKind;
use crate::registry::{AppState, ContextMeta, CreateError, DeleteError, RenameContextError};

use super::{
    AppBytes, AppJson, AppQuery, ContextIdPath, ErrorCode, MAX_CONTEXT_NAME_BYTES,
    MAX_DESCRIPTION_BYTES, MAX_MATCH_LIMIT, clamp_page, deadline_exceeded, error, key_name,
    not_found, ok, optional_body, oversized,
};

/// Keyset paging over the name-sorted directory.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListContextsQuery {
    /// Page size; omitted means the ceiling (1000) — the directory is
    /// the routing surface, and a sane deployment fits one page.
    pub limit: Option<usize>,
    /// Only `contexts` sorting strictly after this name. Alone it
    /// means "past every row with this name"; with `after_id` the
    /// cursor lands inside a group of same-named `contexts` (names
    /// are not unique — issue #961 decision 1), which is what lets a
    /// page break fall between duplicates without losing any.
    pub after: Option<String>,
    /// The id half of the `(name, id)` cursor — the previous page's
    /// last row's `id`, beside its `name` in `after`. Requires
    /// `after`.
    pub after_id: Option<String>,
    /// Only `contexts` with this pinned state. Defines the population of
    /// interest rather than a cursor, so — unlike `after`/`limit` — it
    /// is applied before `total` is counted.
    pub pinned: Option<bool>,
}

/// A bounded directory page. `total` names the whole directory's
/// count, deliberately cursor-independent — "how many `contexts` exist",
/// not "how many remain past `after`" — so a truncated view is visible
/// and the figure is stable across pages. (The search endpoints' `total`
/// counts post-filter matches instead: there the query itself defines
/// the population of interest.)
#[derive(Serialize, Deserialize)]
pub struct ContextPage {
    pub total: usize,
    pub contexts: Vec<crate::registry::DirectoryEntry>,
}

/// The routing directory, skills-style: name, prose description, and
/// stats for every `context`, so an LLM client can decide where to search
/// (and where to ingest) without the server owning that judgement.
/// Paged like every other listing — thousands of `contexts` must not
/// mean a megabytes-large response on every routing decision.
pub async fn list_contexts(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppQuery(query): AppQuery<ListContextsQuery>,
) -> Response {
    let started_at = Instant::now();
    let limit = clamp_page(query.limit, MAX_MATCH_LIMIT, MAX_MATCH_LIMIT);
    let after = query.after.as_deref();
    let after_id = query.after_id.as_deref();
    if after_id.is_some() && after.is_none() {
        return error(
            ErrorCode::InvalidArgument,
            "after_id is the id half of the (after, after_id) cursor and cannot stand alone",
            started_at,
        );
    }
    // world so pagination stays coherent for that caller. An explicit
    // allow-list has no relation to name order, so seeking a page of
    // the full directory and filtering afterward could come back short
    // even when more allowed contexts exist further along — instead,
    // the (typically small, operator-configured) allow-list is paged
    // as its own sorted collection. A key with no grant (or one whose
    // grant covers every context) pages the registry directly — unless
    // `pinned` is set, which (like the allow-list) defines the population
    // rather than a cursor and so also forces the whole-directory path:
    // the BTreeMap-seeking `directory_page` fast path has no way to
    // know in advance how many pinned entries lie within any range.
    let allowed = match &grant {
        Some(axum::Extension(grant)) => grant.contexts.clone(),
        None => None,
    };
    let (total, contexts) = if allowed.is_none() && query.pinned.is_none() {
        state.directory_page(after, after_id, limit)
    } else {
        // An allow-list or `pinned` forces the whole-directory scan
        // below instead of `directory_page`'s O(log n + k) seek — gate
        // it on the deadline like every other handler whose read cost
        // scales with the directory rather than the page (35f5ead).
        if deadline.expired() {
            return deadline_exceeded(started_at);
        }
        // Grant allow-lists hold context ids (#966): the allow-list path
        // walks the directory and keeps the rows whose id the grant
        // lists, then sorts and pages them like the unscoped path.
        let mut directory: Vec<_> = tokio::task::block_in_place(|| state.directory());
        if let Some(allowed) = &allowed {
            directory.retain(|entry| allowed.contains(&entry.id));
        }
        directory.retain(|entry| query.pinned.is_none_or(|pinned| entry.pinned == pinned));
        directory.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        let total = directory.len();
        let contexts = directory
            .into_iter()
            .filter(|entry| {
                after.is_none_or(|after| match after_id {
                    Some(after_id) => (entry.name.as_str(), entry.id.as_str()) > (after, after_id),
                    None => entry.name.as_str() > after,
                })
            })
            .take(limit)
            .collect();
        (total, contexts)
    };
    ok(ContextPage { total, contexts }, started_at)
}

/// POST /flush: persist every dirty `context` NOW and answer with the
/// names that flushed — the quiescing move before a file-level backup,
/// instead of "stop the server or wait out the flush interval".
///
/// Flush is inherently whole-of-server — that IS its job — so it has
/// no `{name}` for the middleware's per-`context` grant to key on, and
/// its response NAMES every flushed `context`. A `context`-scoped key must
/// therefore be refused outright rather than handed the full list
/// (which `GET /contexts` would hide from it): filtering flush would
/// silently defeat its one purpose, quiescing everything before a
/// backup.
pub async fn flush_all(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if let Some(axum::Extension(grant)) = &grant
        && grant.contexts.is_some()
    {
        return error(
            ErrorCode::Forbidden,
            "flush is server-wide (it names every flushed context); a context-scoped \
             key cannot call it",
            started_at,
        );
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let flushed = tokio::task::block_in_place(|| state.flush_dirty());
    ok(flushed, started_at)
}

/// Optional tuning knob for [`maintenance_compact`]: only `contexts` whose
/// live dead ratio strictly exceeds this qualify. Omitted (and `0.0`)
/// means "any dead weight at all".
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MaintenanceCompactQuery {
    pub min_dead_ratio: Option<f64>,
}

/// `POST /maintenance/compact` — closes the server to ordinary traffic
/// just long enough to rebuild every `context` whose dead ratio clears
/// `min_dead_ratio` (`GET /contexts/{id}` and `/metrics` show the
/// live ratios that inform the choice), worst ratio first, then reopens.
/// `/health` answers 503 `maintenance` and `enforce_concurrency` sheds
/// new work early for the duration, but the one real guarantee against
/// two sweeps overlapping is the CAS in [`AppState::try_enter_maintenance`]
/// taken here: a second call while one is running answers 409, not a
/// queued wait. Server-wide like `flush`, so a `context`-scoped key is
/// refused outright rather than silently filtered.
pub async fn maintenance_compact(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    AppQuery(query): AppQuery<MaintenanceCompactQuery>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if let Some(axum::Extension(grant)) = &grant
        && grant.contexts.is_some()
    {
        return error(
            ErrorCode::Forbidden,
            "maintenance is server-wide (it may compact any context); a \
             context-scoped key cannot call it",
            started_at,
        );
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let Some(_guard) = state.try_enter_maintenance() else {
        return error(
            ErrorCode::Conflict,
            "a maintenance compaction sweep is already running",
            started_at,
        );
    };
    // New admissions are already being shed (best effort) now that the
    // flag is set, so this count can only fall — except for our own
    // request, which is why it drains to 1 rather than 0.
    while state.metrics().inflight_count() > 1 {
        if deadline.expired() {
            return deadline_exceeded(started_at);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let min_dead_ratio = query.min_dead_ratio.unwrap_or(0.0).clamp(0.0, 1.0);
    let outcome =
        tokio::task::block_in_place(|| state.run_maintenance_compaction(min_dead_ratio, deadline));
    // Maintenance that rewrites images is audit-worthy even though no
    // knowledge changes (mirrors the per-context compact endpoint).
    tracing::info!(
        target: "taguru::audit",
        key = %key_name(&key),
        contexts_compacted = outcome.contexts.len(),
        contexts_skipped = outcome.skipped.len(),
        deadline_exceeded = outcome.deadline_exceeded,
        "maintenance compaction swept the server",
    );
    ok(outcome, started_at)
}

/// One directory row by id — the cheap existence-and-stats check,
/// without listing anything else.
pub async fn get_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
) -> Response {
    let started_at = Instant::now();
    match state.directory_entry_by_id(&id) {
        Some(entry) => ok(entry, started_at),
        None => not_found(&id, started_at),
    }
}

/// The LLM-facing manual — ingest discipline, retrieval loop, API
/// reference — served by the API itself so a client can learn the
/// protocol at connect time, the way it would read a skill. The static
/// text carries this server's live configuration as a trailer, so the
/// agent also learns which optional tiers are actually on.
pub async fn protocol(trailer: Option<String>) -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/markdown; charset=utf-8",
        )],
        protocol_text(trailer.as_deref()),
    )
        .into_response()
}

/// The manual as served: static text plus the live-configuration
/// trailer. Shared with the MCP transports, whose `initialize` must
/// hand out exactly what GET /protocol serves.
pub fn protocol_text(trailer: Option<&str>) -> String {
    let mut body = include_str!("../llm-protocol.md").to_string();
    if let Some(trailer) = trailer {
        body.push_str(trailer);
    }
    body
}

/// The `## This server` trailer behind [`protocol`]: the runtime facts
/// an agent acts on differently — today, whether the semantic tier is
/// live and who runs the gloss refresh, and (ADR 0005 §6) the same
/// contract-version facts `GET /version` answers, so an MCP client
/// learns them from `initialize` without a second connection. The
/// semantic-tier paragraph is the only part that stays conditional
/// ("servers with embeddings only" — an agent that cannot see
/// embeddings are on never calls `refresh_embeddings`, leaving the
/// tier dark over a fully configured provider); the version block is
/// unconditional, so — unlike before the version block existed —
/// there is no longer an empty-trailer case for callers to handle.
pub fn protocol_trailer(embed_model: Option<&str>, auto_embed: bool) -> String {
    let mut trailer = String::from("\n---\n\n## This server\n\n");
    if let Some(model) = embed_model {
        let refresh_note = if auto_embed {
            "This server auto-refreshes embeddings shortly after each write \
             settles; calling `refresh_embeddings` yourself only buys \
             immediacy."
        } else {
            "Nothing embeds glosses automatically here: finish every ingest \
             and alias fix by calling `refresh_embeddings` on the context \
             you touched, or its new names stay invisible to the semantic \
             tier."
        };
        trailer.push_str(&format!(
            "Semantic entry is ON (embedding model `{model}`): `resolve` falls \
             back to embedded glosses, and `refresh_embeddings` and \
             `audit_vocabulary`'s semantic pass are live. {refresh_note}\n\n"
        ));
    }
    trailer.push_str(
        "Contract versions (also `GET /version`, ADR 0005 §6) — discovery only, \
         not negotiation:\n\n```json\n",
    );
    trailer.push_str(&serde_json::to_string_pretty(super::version_facts()).unwrap_or_default());
    trailer.push_str("\n```\n");
    trailer
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CreateContextRequest {
    /// The display name — free-form and NOT unique (issue #961
    /// decision 1): creating a name already in use mints a second,
    /// distinct `context`. The server mints the id and the response
    /// row carries it.
    pub name: String,
    pub description: String,
    pub pinned: bool,
    /// Per-`context` fuzzy-entry floor for resolve; omitted means the
    /// default (0.3).
    pub dice_floor: Option<f64>,
    /// Per-`context` semantic floor; omitted means the default (0.35).
    pub semantic_floor: Option<f32>,
}

/// `POST /contexts` — mints the id (ADR 0045) and answers with the
/// new `context`'s directory row, `id` included: the caller needs it
/// to build every subsequent path.
///
/// A `context`-scoped key is refused outright, like `flush`: the route
/// carries no `{id}` for the middleware's per-`context` grant check,
/// and the id it would mint is in no grant (grants list ids the
/// operator wrote down). Allowing it would let a key held to one
/// `context` fill the disk and the shared routing directory with
/// `contexts` it can never touch again — the v0.9.7 `PUT
/// /contexts/{name}` path held it to the names its grant listed.
/// MCP's `create_context` dispatches here, so it is covered too.
pub async fn create_context(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppBytes(body): AppBytes,
) -> Response {
    let started_at = Instant::now();
    if let Some(axum::Extension(grant)) = &grant
        && grant.contexts.is_some()
    {
        return error(
            ErrorCode::Forbidden,
            format!(
                "key '{}' is context-scoped: a new context's id is minted by the server, so it \
                 would lie outside the key's grant (TAGURU_KEY_GRANTS lists context ids) — \
                 create it with a key whose grant covers every context",
                key_name(&key)
            ),
            started_at,
        );
    }
    let request: CreateContextRequest = match optional_body(&body, started_at) {
        Ok(request) => request,
        Err(refusal) => return *refusal,
    };
    let name = request.name;
    if let Some(refusal) = oversized(
        "the context name",
        &name,
        MAX_CONTEXT_NAME_BYTES,
        started_at,
    ) {
        return refusal;
    }
    if let Some(refusal) = oversized(
        "the description",
        &request.description,
        MAX_DESCRIPTION_BYTES,
        started_at,
    ) {
        return refusal;
    }
    let meta = ContextMeta {
        description: request.description,
        pinned: request.pinned,
        dice_floor: request.dice_floor.map(|floor| floor.clamp(0.0, 1.0)),
        semantic_floor: request.semantic_floor.map(|floor| floor.clamp(0.0, 1.0)),
    };
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Writes the sidecar (fsync + rename) like every other mutating
    // endpoint; keep it off the async worker.
    match tokio::task::block_in_place(|| state.create(&name, meta)) {
        Ok(id) => match state.directory_entry_by_id(&id) {
            Some(entry) => ok(entry, started_at),
            // Only a delete racing this response can empty the row —
            // the create itself succeeded and was durable.
            None => not_found(&id, started_at),
        },
        Err(CreateError::InvalidName) => error(
            ErrorCode::InvalidArgument,
            "the context name must not be empty".to_string(),
            started_at,
        ),
        Err(CreateError::Io(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("context '{name}' could not be persisted: {io_error}"),
                started_at,
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct UpdateContextRequest {
    pub description: Option<String>,
    pub pinned: Option<bool>,
    pub dice_floor: Option<f64>,
    pub semantic_floor: Option<f32>,
}

pub async fn update_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<UpdateContextRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(description) = &request.description
        && let Some(refusal) = oversized(
            "the description",
            description,
            MAX_DESCRIPTION_BYTES,
            started_at,
        )
    {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Writes the sidecar (fsync + rename) like every other mutating
    // endpoint, and a pin toggle can additionally load the context from
    // disk (`ensure_hot`); keep both off the async worker.
    match tokio::task::block_in_place(|| {
        state.update_meta(
            &id,
            request.description,
            request.pinned,
            request.dice_floor,
            request.semantic_floor,
        )
    }) {
        None => not_found(&id, started_at),
        Some(Ok(meta)) => ok(meta, started_at),
        Some(Err(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("metadata update not persisted: {io_error}"),
                started_at,
            )
        }
    }
}

pub async fn delete_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Writes a durable marker (fsync) then unlinks every sidecar file;
    // keep it off the async worker like every other mutating endpoint.
    //
    // Every destructive operation leaves one self-contained
    // `taguru::audit` line — who, what, to which object — so an
    // incident review greps one target instead of reconstructing
    // objects from route templates. Logged on the failed-unlink arm
    // too: the context is gone from the API either way. Not logged on
    // a mid-rename refusal, which never touches the context.
    let audit = |files_removed: bool| {
        tracing::info!(
            target: "taguru::audit",
            key = %key_name(&key),
            context = %id,
            files_removed,
            "context deleted",
        );
    };
    match tokio::task::block_in_place(|| state.delete(&id)) {
        None => not_found(&id, started_at),
        Some(Ok(())) => {
            audit(true);
            ok(true, started_at)
        }
        Some(Err(DeleteError::Unrecorded(io_error))) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("context '{id}' not deleted: {io_error}"),
                started_at,
            )
        }
        Some(Err(DeleteError::Io(io_error))) => {
            audit(false);
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!(
                    "context '{id}' removed but its files were not: {io_error} \
                     (a deletion marker remains; the next boot resumes the removal)"
                ),
                started_at,
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    pub to: String,
}

/// `POST /contexts/{id}/rename` — a display-name change and nothing
/// else (ADR 0045): the id, the files, and every path stay put. The
/// destination may already be in use (names are not unique — issue
/// #961 decision 1). Admin role (unclassified in
/// [`crate::auth::required_role`], so it fails closed there); `{id}`
/// is covered by the authorization middleware's per-`context` grant
/// check like every other `/contexts/{id}...` route. The DESTINATION
/// name needs no gate of its own: grants list ids (#966), so a new
/// display name can move no context in or out of any grant.
pub async fn rename_context(
    State(state): State<AppState>,
    ContextIdPath(id): ContextIdPath,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<RenameRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = oversized(
        "the destination name",
        &request.to,
        MAX_CONTEXT_NAME_BYTES,
        started_at,
    ) {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Persists the sidecar under the unchanged stem — groups and grants
    // name the id, so nothing else moves; keep it off the async worker
    // like every other mutating endpoint.
    match tokio::task::block_in_place(|| state.rename_context(&id, &request.to)) {
        Ok(()) => {
            tracing::info!(
                target: "taguru::audit",
                key = %key_name(&key),
                context = %id,
                to = %request.to,
                "context renamed",
            );
            ok(true, started_at)
        }
        Err(RenameContextError::NotFound) => not_found(&id, started_at),
        Err(RenameContextError::InvalidName) => error(
            ErrorCode::InvalidArgument,
            "the destination name must not be empty".to_string(),
            started_at,
        ),
        Err(RenameContextError::Io(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            let standing = if crate::storage::is_published_unsynced(&io_error) {
                "the new name stands"
            } else {
                "the previous name still stands"
            };
            error(
                ErrorCode::Internal,
                format!("context '{id}' rename not persisted: {io_error} ({standing})"),
                started_at,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn rename_error(state: &AppState, id: &str, to: &str) -> String {
        let response = rename_context(
            State(state.clone()),
            ContextIdPath(id.to_string()),
            None,
            axum::Extension(Deadline::unbounded()),
            AppJson(RenameRequest { to: to.to_string() }),
        )
        .await;
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        body["error"].as_str().unwrap().to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_rename_names_the_name_that_stands() {
        use crate::storage::{
            clear_persistence_fault, clear_publish_sync_fault, fail_persistence_ops_after,
            fail_publish_syncs,
        };
        let dir = std::env::temp_dir().join(format!(
            "taguru-api-contexts-rename-stands-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let id = state.create("sake", ContextMeta::default()).unwrap();

        fail_persistence_ops_after(0);
        let unpublished = rename_error(&state, &id, "shochu").await;
        assert!(!clear_persistence_fault(), "the sidecar write must fail");
        assert!(
            unpublished.ends_with("(the previous name still stands)"),
            "{unpublished}"
        );
        assert!(state.directory_entry("sake").is_some());

        fail_publish_syncs(0, 2);
        let published = rename_error(&state, &id, "shochu").await;
        assert!(
            !clear_publish_sync_fault(),
            "the sidecar's sync and its retry must fail"
        );
        assert!(published.ends_with("(the new name stands)"), "{published}");
        assert!(state.directory_entry("shochu").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
