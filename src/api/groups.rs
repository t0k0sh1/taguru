use std::collections::BTreeSet;
use std::time::Instant;

use axum::extract::State;
use axum::response::Response;

use serde::{Deserialize, Serialize};

use taguru::deadline::{Deadline, DeadlineExceeded};

use crate::groups::GroupWriteRefusal;
use crate::metrics::ErrorKind;
use crate::registry::{
    AppState, CreateGroupError, DeleteError, GroupView, RenameGroupError, UpdateGroupError,
};

use super::aliases::MAX_CURSOR_BYTES;
use super::contexts::RenameRequest;
use super::{
    AppBytes, AppJson, AppQuery, ErrorCode, GroupIdPath, MAX_CONTEXT_NAME_BYTES,
    MAX_DESCRIPTION_BYTES, MAX_MATCH_LIMIT, RenamedField, clamp_page, deadline_exceeded, error,
    group_not_found, invalid_context_ids, invalid_group_id, invalid_group_ids, key_name,
    nesting_refusal, ok, optional_body, over_cap_refusal, overlong, oversized,
    renamed_field_refusal,
};

/// Keyset paging over the name-ordered `group` directory, the
/// `GET /contexts` cursor's twin: names are not unique (ADR 0050), so
/// the cursor is `(after, after_id)` — the previous page's last row's
/// `name` and `id`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ListGroupsQuery {
    /// Page size; omitted means the ceiling (1000).
    pub limit: Option<usize>,
    /// Only `groups` sorting strictly after this name. Alone it means
    /// "past every `group` with this name"; with `after_id` the cursor
    /// lands inside a run of same-named `groups`.
    pub after: Option<String>,
    /// The id half of the `(name, id)` cursor. Requires `after`.
    pub after_id: Option<String>,
}

/// A bounded `group`-directory page; `total` counts the whole directory,
/// cursor-independent, exactly as [`ContextPage`]'s does.
#[derive(Serialize, Deserialize)]
pub struct GroupPage {
    pub total: usize,
    pub groups: Vec<GroupEntry>,
}

/// One `group` as served — the directory row, the single GET, and the
/// PATCH response are all this one shape, as with [`DirectoryEntry`].
#[derive(Serialize, Deserialize)]
pub struct GroupEntry {
    /// The `group`'s id — the minted UUID every `/groups/{id}` path takes
    /// (#995).
    pub id: String,
    /// The `group`'s display name — a label, not unique (ADR 0050).
    pub name: String,
    pub description: String,
    /// Member `context` ids, sorted (#965). For a `context`-scoped key
    /// this carries only the members its grant allows.
    pub context_ids: Vec<String>,
    /// Child `group` ids, sorted (#996) — never grant-filtered (so the
    /// set moves straight from the record): like the row itself, a child
    /// `group` is an organizational label, not `context` content, and the
    /// `context_ids` BEHIND a child stay filtered wherever they are served.
    pub group_ids: BTreeSet<String>,
    /// Change token over the `group`'s transitive member `contexts`: a
    /// stable hash of each visible member's id and revision counters
    /// (see `ContextRevision`), so a `group`-level cache invalidates
    /// exactly when a relevant member changed — a member write, an
    /// embedding refresh, or a membership edit all move it (a rename
    /// does not: members are ids, #965);
    /// anything else leaves it alone. Computed over the slice the
    /// caller's key can see, so it leaks no change-signal about
    /// `contexts` beyond a scoped grant. Compare for equality only, and
    /// only against the same server process — the member revisions
    /// behind it carry the same restart caveats they do individually.
    /// `serde(default)` so a router merging rows from an older shard
    /// reads an empty token instead of refusing the row.
    #[serde(default)]
    pub fingerprint: String,
}

/// Whether the key's grant lets it see the `context` with this id — no
/// grant means everything is visible (grants list ids, #966; a member
/// the registry no longer holds is simply not in the grant, so it is
/// filtered out). The one predicate behind every place
/// that FILTERS to the grant rather than refusing ([`group_entry`],
/// [`cross_targets`]'s `group` resolution), so "the slice a context-scoped key
/// sees" is defined exactly once and the two surfaces cannot drift.
pub(super) fn scope_allows(
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    id: &str,
) -> bool {
    grant
        .as_ref()
        .is_none_or(|axum::Extension(grant)| grant.allows_context(id))
}

/// The grant-filtered view of one `group` row. Deliberately different from
/// `list_contexts`, which hides whole rows: a `group` is an
/// organizational label over `contexts`, not `context` content, and hiding
/// the row would also hide it from the very key that may still add or
/// remove its own `contexts` there. The members are what a grant is
/// about, so the members are what gets filtered.
///
/// Propagates [`DeadlineExceeded`] straight from [`group_fingerprint`]:
/// the fingerprint walk is the only expensive part of assembling a
/// row, so there is nothing left worth finishing once it gives up.
fn group_entry(
    state: &AppState,
    view: GroupView,
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    deadline: &Deadline,
) -> Result<GroupEntry, DeadlineExceeded> {
    let fingerprint = group_fingerprint(state, &view.id, grant, deadline)?;
    Ok(GroupEntry {
        id: view.id,
        name: view.name,
        description: view.record.description,
        context_ids: scoped_member_contexts(view.record.context_ids, grant),
        group_ids: view.record.group_ids,
        fingerprint,
    })
}

/// A single `group`'s [`group_entry`] response, gated on the deadline and
/// kept off the async worker — the fingerprint walks the `group`'s
/// transitive member closure, cost that scales with nesting/membership
/// rather than with this being a single row. Shared by every handler
/// that returns one `group`'s entry after `list_groups`' own inline
/// (page-of-many) version of the same gate.
fn deadline_gated_group_entry(
    state: &AppState,
    view: GroupView,
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    deadline: &Deadline,
    started_at: Instant,
) -> Response {
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    match tokio::task::block_in_place(|| group_entry(state, view, grant, deadline)) {
        Ok(entry) => ok(entry, started_at),
        Err(DeadlineExceeded) => deadline_exceeded(started_at),
    }
}

/// The change token on one `group` row (the `group` by id, so two that
/// share a name never share a token): FNV-1a over the grant-visible
/// transitive `context` closure, each member as its length-prefixed id
/// followed by the three revision counters — structurally unambiguous,
/// so distinct closures cannot collide by concatenation. The closure
/// (not the direct members) because a `group` search fans out through
/// nested children, and sorted iteration (the closure is a `BTreeSet`)
/// makes the hash deterministic. A member registered but mid-delete
/// contributes nothing, exactly as it answers no search.
///
/// `deadline` is checked on EVERY iteration of the closure walk, not
/// only once before the walk starts: each iteration takes a
/// per-`context` revision lock, so cost scales with the `group`'s nesting
/// and membership rather than with this being "one row" — a deeply
/// nested or large `group` could otherwise run well past the point
/// where the HTTP client's own timeout gave up on the response,
/// burning worker capacity on a result nobody will read (#318). A
/// caller that must finish regardless (`update_group`, after its
/// write already committed) passes `Deadline::unbounded()`.
fn group_fingerprint(
    state: &AppState,
    id: &str,
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    deadline: &Deadline,
) -> Result<String, DeadlineExceeded> {
    let mut digest = crate::hash::FNV1A_OFFSET;
    for context in state.group_context_closure_of(id) {
        if deadline.expired() || injected_fingerprint_loop_expiry() {
            return Err(DeadlineExceeded);
        }
        if !scope_allows(grant, &context) {
            continue;
        }
        let Some(revision) = state.context_revision(&context) else {
            continue;
        };
        digest = crate::hash::fnv1a_fold(digest, (context.len() as u64).to_le_bytes());
        digest = crate::hash::fnv1a_fold(digest, context.bytes());
        digest = crate::hash::fnv1a_fold(digest, revision.graph.to_le_bytes());
        digest = crate::hash::fnv1a_fold(digest, revision.passages.to_le_bytes());
        digest = crate::hash::fnv1a_fold(digest, revision.config.to_le_bytes());
    }
    Ok(format!("{digest:016x}"))
}

// Test-only deterministic fault injection for `group_fingerprint`'s
// per-iteration deadline check.
#[cfg(test)]
thread_local! {
    static EXPIRE_FINGERPRINT_LOOP_AFTER: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

/// Test-only deterministic fault injection for [`group_fingerprint`]'s
/// per-iteration deadline check: mirrors
/// [`crate::storage::injected_persistence_failure`]'s "counted successes,
/// then fire" shape, but for a `Deadline` instead of an `io::Error`.
/// Real wall-clock expiry inside a fingerprint walk is hard to land
/// deterministically (each iteration is an in-memory lock read, done
/// in well under a microsecond), so a regression test that needs the
/// check to fire partway through — not before the walk starts, not
/// after it finishes — arms this instead of racing a `Duration`.
/// Thread-local, so parallel tests stay independent; self-clearing
/// once it fires, so one arm never leaks into an unrelated later test
/// on a reused thread.
///
/// Arms the fault: the next `remaining` per-iteration checks report
/// "not yet expired" as usual, and the one after that reports expired.
#[cfg(test)]
fn expire_fingerprint_loop_after(remaining: u32) {
    EXPIRE_FINGERPRINT_LOOP_AFTER.with(|cell| cell.set(Some(remaining)));
}

#[cfg(test)]
fn injected_fingerprint_loop_expiry() -> bool {
    EXPIRE_FINGERPRINT_LOOP_AFTER.with(|cell| match cell.get() {
        Some(0) => {
            cell.set(None);
            true
        }
        Some(remaining) => {
            cell.set(Some(remaining - 1));
            false
        }
        None => false,
    })
}

#[cfg(not(test))]
fn injected_fingerprint_loop_expiry() -> bool {
    false
}

/// [`group_entry`]'s member filter on its own — the one loop behind
/// every surface that serves a `group`'s members (the row, the export),
/// generic over the collection each output shape wants, so the
/// surfaces cannot drift in what a context-scoped key sees.
pub(super) fn scoped_member_contexts<C: FromIterator<String>>(
    context_ids: BTreeSet<String>,
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
) -> C {
    context_ids
        .into_iter()
        .filter(|id| scope_allows(grant, id))
        .collect()
}

/// The gate for a context-scoped key on any operation whose `context` ids
/// ride the body or the stored record rather than the path — `group` writes
/// (the ids they send here, the `groups` they involve under the write's
/// own lock by [`AppState::group_write_within`]; the import gate's
/// pre-apply judgement) and the cross-`context` searches:
/// one involved `context` beyond the grant refuses the request whole.
/// Checked BEFORE existence on purpose: existence-first would answer
/// 404 for an id the grant excludes and 403 for a live one, handing
/// a context-scoped key an oracle for which `context` ids exist beyond
/// its grant. For the same reason the refusal never names a context's
/// display name — a name would tell the key both that the id is live
/// and what it is called.
///
/// The involved ids come in two kinds, and only one is ever echoed:
/// `sent` are the ids the caller itself put in the request, named back
/// as given; `reached` are the ids a `group` closure contributes (the
/// standing members of an addressed or named `group`, transitively).
/// Those are exactly what `GET /groups` hides from a scoped key
/// ([`scoped_member_contexts`]), so a refusal reached through them
/// names no id at all — only that some `group` the operation involves
/// reaches beyond the grant. `sent` is judged first, so an id the
/// caller sent is named even when a closure reaches it too.
pub(super) fn scope_refusal<'s, 'r>(
    grant: &Option<axum::Extension<crate::auth::KeyGrant>>,
    key: &Option<axum::Extension<crate::auth::AuthKey>>,
    sent: impl IntoIterator<Item = &'s String>,
    reached: impl IntoIterator<Item = &'r String>,
    started_at: Instant,
) -> Option<Response> {
    let Some(axum::Extension(grant)) = grant else {
        return None;
    };
    let message = if let Some(refused) = sent
        .into_iter()
        .find(|context| !grant.allows_context(context))
    {
        format!(
            "key '{}' has no grant on context '{refused}'; nothing was applied",
            key_name(key),
        )
    } else if reached
        .into_iter()
        .any(|context| !grant.allows_context(context))
    {
        format!("{}; nothing was applied", beyond_grant_text(key))
    } else {
        return None;
    };
    Some(error(ErrorCode::Forbidden, message, started_at))
}

pub(super) fn beyond_grant_text(key: &Option<axum::Extension<crate::auth::AuthKey>>) -> String {
    format!(
        "key '{}' has no grant on every context a group this request involves reaches \
         (members beyond the grant stay unnamed, as GET /groups shows them)",
        key_name(key),
    )
}

fn group_write_refusal(
    refusal: GroupWriteRefusal,
    key: &Option<axum::Extension<crate::auth::AuthKey>>,
    started_at: Instant,
) -> Response {
    match refusal {
        GroupWriteRefusal::BeyondGrant => error(
            ErrorCode::Forbidden,
            format!("{}; nothing was applied", beyond_grant_text(key)),
            started_at,
        ),
        GroupWriteRefusal::DeadlineExceeded => deadline_exceeded(started_at),
    }
}

/// The `group` directory: every `group`'s name, description, member
/// `contexts`, and child `groups`, name-ordered and paged like
/// `GET /contexts`. `groups` bundle `contexts` and may nest child `groups` —
/// a shallow DAG, at most [`MAX_GROUP_DEPTH`] storeys and never cyclic
/// — as the addressing unit that cross-`context` retrieval will build
/// on.
pub async fn list_groups(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppQuery(query): AppQuery<ListGroupsQuery>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = list_groups_query_refusal(&query, started_at) {
        return refusal;
    }
    let (total, page) = state.group_page(
        query.after.as_deref(),
        query.after_id.as_deref(),
        clamp_page(query.limit, MAX_MATCH_LIMIT, MAX_MATCH_LIMIT),
    );
    // Each row's fingerprint walks its transitive member closure and
    // takes a per-context revision lock — cost that scales with group
    // nesting/membership, not with the page size alone. This upfront
    // check (like `list_contexts`' whole-directory path, 35f5ead) only
    // catches a budget already spent before the page loop starts; the
    // per-ROW gate lives inside `group_entry`/`group_fingerprint` now
    // (#318), so a page of many groups stops promptly at whichever row
    // is in flight when the deadline lands instead of finishing every
    // row that happened to be queued first. Kept off the async worker,
    // the same shape as every other fsync/scan-bearing handler here.
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    let groups: Result<Vec<_>, DeadlineExceeded> = tokio::task::block_in_place(|| {
        page.into_iter()
            .map(|view| group_entry(&state, view, &grant, &deadline))
            .collect()
    });
    match groups {
        Ok(groups) => ok(GroupPage { total, groups }, started_at),
        Err(DeadlineExceeded) => deadline_exceeded(started_at),
    }
}

/// The `GET /groups` cursor's own gates, shared with the router's merge
/// so both refuse the same query the same way: each half within one
/// cursor's bytes, and `after_id` never alone (the `GET /contexts`
/// rule).
pub fn list_groups_query_refusal(query: &ListGroupsQuery, started_at: Instant) -> Option<Response> {
    for (field, value) in [("after", &query.after), ("after_id", &query.after_id)] {
        if let Some(value) = value
            && let Some(refusal) = oversized(field, value, MAX_CURSOR_BYTES, started_at)
        {
            return Some(refusal);
        }
    }
    if query.after_id.is_some() && query.after.is_none() {
        return Some(error(
            ErrorCode::InvalidArgument,
            "after_id is the id half of the (after, after_id) cursor and cannot stand alone",
            started_at,
        ));
    }
    None
}

pub async fn get_group(
    State(state): State<AppState>,
    GroupIdPath(id): GroupIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    match state.group(&id) {
        Some(view) => deadline_gated_group_entry(&state, view, &grant, &deadline, started_at),
        None => group_not_found(&id, started_at),
    }
}

/// `POST /groups`. `name` is required; `id` is optional (#995 decision
/// 1): absent, the server mints one; present, it must be a canonical
/// UUID, and a create under an id that already stands answers that
/// `group` when the record is identical (a retry) and 409 when not.
/// A router passes the id it minted, so every shard holds the `group`
/// under the same id.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CreateGroupRequest {
    pub name: String,
    pub id: Option<String>,
    pub description: String,
    /// Initial member `context` ids (#965); every one must already exist.
    pub context_ids: Vec<String>,
    /// Initial child `group` ids (#996); every one must already exist,
    /// and the nesting that results must stay acyclic and at most
    /// [`MAX_GROUP_DEPTH`] `groups` tall.
    pub group_ids: Vec<String>,
    /// The pre-0.10.0 member keys, which held names; caught only to be
    /// refused by name ([`renamed_field_refusal`]).
    pub contexts: RenamedField,
    pub groups: RenamedField,
}

pub async fn create_group(
    State(state): State<AppState>,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppBytes(body): AppBytes,
) -> Response {
    let started_at = Instant::now();
    let request: CreateGroupRequest = match optional_body(&body, started_at) {
        Ok(request) => request,
        Err(refusal) => return *refusal,
    };
    if let Some(refusal) = renamed_field_refusal(
        &[
            (&request.contexts, "contexts", "'context_ids'"),
            (&request.groups, "groups", "'group_ids'"),
        ],
        started_at,
    ) {
        return refusal;
    }
    let name = request.name;
    if let Some(refusal) = oversized("the group name", &name, MAX_CONTEXT_NAME_BYTES, started_at) {
        return refusal;
    }
    if let Some(id) = &request.id
        && let Some(refusal) = invalid_group_id("id", id, started_at)
    {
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
    if let Some(refusal) = overlong("context_ids", request.context_ids.len(), started_at) {
        return refusal;
    }
    if let Some(refusal) = overlong("group_ids", request.group_ids.len(), started_at) {
        return refusal;
    }
    if let Some(refusal) = invalid_context_ids("context_ids", &request.context_ids, started_at) {
        return refusal;
    }
    if let Some(refusal) = invalid_group_ids("group_ids", &request.group_ids, started_at) {
        return refusal;
    }
    if let Some(refusal) = scope_refusal(
        &grant,
        &key,
        &request.context_ids,
        std::iter::empty(),
        started_at,
    ) {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Writes the group file (fsync + rename) like every other mutating
    // endpoint; keep it off the async worker.
    let requested_id = request.id;
    let written = tokio::task::block_in_place(|| {
        let children = request.group_ids.iter().map(String::as_str);
        let groups = state.group_write_within(grant.as_deref(), children, deadline)?;
        Ok(groups.create(
            requested_id.as_deref(),
            &name,
            request.description,
            request.context_ids.into_iter().collect(),
            request.group_ids.into_iter().collect(),
        ))
    });
    let created = match written {
        Ok(created) => created,
        Err(refusal) => return group_write_refusal(refusal, &key, started_at),
    };
    match created {
        // The create already committed; the row's fingerprint must not
        // turn it into an apparent failure (`update_group`'s reasoning).
        Ok(view) => match tokio::task::block_in_place(|| {
            group_entry(&state, view, &grant, &Deadline::unbounded())
        }) {
            Ok(entry) => ok(entry, started_at),
            Err(DeadlineExceeded) => deadline_exceeded(started_at),
        },
        Err(CreateGroupError::IdTaken) => error(
            ErrorCode::AlreadyExists,
            format!(
                "group id '{}' is taken by a group whose record differs; nothing was applied",
                requested_id.unwrap_or_default()
            ),
            started_at,
        ),
        Err(CreateGroupError::InvalidName) => error(
            ErrorCode::InvalidArgument,
            "the group name must not be empty".to_string(),
            started_at,
        ),
        Err(CreateGroupError::NoSuchContext(context)) => error(
            ErrorCode::NoContext,
            format!("context '{context}' not found; nothing was applied"),
            started_at,
        ),
        Err(CreateGroupError::NoSuchGroup(group)) => error(
            ErrorCode::NoGroup,
            format!("group '{group}' not found; nothing was applied"),
            started_at,
        ),
        Err(CreateGroupError::Nesting(violation)) => nesting_refusal(violation, started_at),
        Err(CreateGroupError::OverCap(field)) => over_cap_refusal(field, started_at),
        Err(CreateGroupError::Io(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("group '{name}' could not be persisted: {io_error}"),
                started_at,
            )
        }
    }
}

/// Membership updates are DELTAS, not a replacement list: two clients
/// adding different `contexts` concurrently must both land, and "add
/// this `context` here" is the natural operation for an LLM client —
/// the add/remove split aliases already use. An id in both lists ends
/// up a member (removals apply first). Removing a non-member is an
/// idempotent no-op; only additions demand the `context` — or, for
/// `add_group_ids`, the child `group` — exists. Child additions must also
/// leave the nesting acyclic and within [`MAX_GROUP_DEPTH`] storeys.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct UpdateGroupRequest {
    pub description: Option<String>,
    pub add_context_ids: Vec<String>,
    pub remove_context_ids: Vec<String>,
    pub add_group_ids: Vec<String>,
    pub remove_group_ids: Vec<String>,
    /// The pre-0.10.0 delta keys, which held names, plus the row's own
    /// membership keys a caller might echo back from a v0.9.7 `GET`;
    /// caught only to be refused by name ([`renamed_field_refusal`]).
    pub add_contexts: RenamedField,
    pub remove_contexts: RenamedField,
    pub add_groups: RenamedField,
    pub remove_groups: RenamedField,
    pub contexts: RenamedField,
    pub groups: RenamedField,
}

pub async fn update_group(
    State(state): State<AppState>,
    GroupIdPath(id): GroupIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
    AppJson(request): AppJson<UpdateGroupRequest>,
) -> Response {
    let started_at = Instant::now();
    if let Some(refusal) = renamed_field_refusal(
        &[
            (&request.add_contexts, "add_contexts", "'add_context_ids'"),
            (
                &request.remove_contexts,
                "remove_contexts",
                "'remove_context_ids'",
            ),
            (&request.add_groups, "add_groups", "'add_group_ids'"),
            (
                &request.remove_groups,
                "remove_groups",
                "'remove_group_ids'",
            ),
            (
                &request.contexts,
                "contexts",
                "'add_context_ids' / 'remove_context_ids'",
            ),
            (
                &request.groups,
                "groups",
                "'add_group_ids' / 'remove_group_ids'",
            ),
        ],
        started_at,
    ) {
        return refusal;
    }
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
    if let Some(refusal) = overlong("add_context_ids", request.add_context_ids.len(), started_at) {
        return refusal;
    }
    if let Some(refusal) = overlong(
        "remove_context_ids",
        request.remove_context_ids.len(),
        started_at,
    ) {
        return refusal;
    }
    for (field, ids) in [
        ("add_context_ids", &request.add_context_ids),
        ("remove_context_ids", &request.remove_context_ids),
    ] {
        if let Some(refusal) = invalid_context_ids(field, ids, started_at) {
            return refusal;
        }
    }
    if let Some(refusal) = overlong("add_group_ids", request.add_group_ids.len(), started_at) {
        return refusal;
    }
    if let Some(refusal) = overlong(
        "remove_group_ids",
        request.remove_group_ids.len(),
        started_at,
    ) {
        return refusal;
    }
    for (field, ids) in [
        ("add_group_ids", &request.add_group_ids),
        ("remove_group_ids", &request.remove_group_ids),
    ] {
        if let Some(refusal) = invalid_group_ids(field, ids, started_at) {
            return refusal;
        }
    }
    if let Some(refusal) = scope_refusal(
        &grant,
        &key,
        request
            .add_context_ids
            .iter()
            .chain(&request.remove_context_ids),
        std::iter::empty(),
        started_at,
    ) {
        return refusal;
    }
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Writes the group file (fsync + rename); keep it off the async
    // worker.
    let written = tokio::task::block_in_place(|| {
        let involved = request
            .add_group_ids
            .iter()
            .chain(&request.remove_group_ids)
            .chain([&id])
            .map(String::as_str);
        let groups = state.group_write_within(grant.as_deref(), involved, deadline)?;
        Ok(groups.update(
            &id,
            request.description,
            request.add_context_ids.into_iter().collect(),
            request.remove_context_ids.into_iter().collect(),
            request.add_group_ids.into_iter().collect(),
            request.remove_group_ids.into_iter().collect(),
        ))
    });
    let updated = match written {
        Ok(updated) => updated,
        Err(refusal) => return group_write_refusal(refusal, &key, started_at),
    };
    match updated {
        Ok(view) => {
            // The write above already committed (fsync + rename) — a
            // deadline expiring from here on must not turn a durable
            // mutation into an apparent failure. Returning a timeout
            // here (as `deadline_gated_group_entry` would) invites a
            // client to retry a write that already landed; finish
            // computing the fingerprint and report success instead,
            // same as `get_group` would for the record `update_group`
            // just wrote. `group_fingerprint`'s per-iteration deadline
            // check (#318) would otherwise cut this short on the
            // caller's now-possibly-spent request budget, so this
            // deliberately hands it a fresh, unbounded one instead of
            // the request's own — the only caller in this file that
            // does, and only because the mutation is already durable.
            let entry = tokio::task::block_in_place(|| {
                group_entry(&state, view, &grant, &Deadline::unbounded())
            });
            match entry {
                Ok(entry) => ok(entry, started_at),
                // `Deadline::unbounded()` never expires; kept for
                // exhaustiveness (same shape as `compact.rs`'s
                // `report_outcome`).
                Err(DeadlineExceeded) => deadline_exceeded(started_at),
            }
        }
        Err(UpdateGroupError::NotFound) => group_not_found(&id, started_at),
        Err(UpdateGroupError::NoSuchContext(context)) => error(
            ErrorCode::NoContext,
            format!("context '{context}' not found; nothing was applied"),
            started_at,
        ),
        Err(UpdateGroupError::NoSuchGroup(group)) => error(
            ErrorCode::NoGroup,
            format!("group '{group}' not found; nothing was applied"),
            started_at,
        ),
        Err(UpdateGroupError::Nesting(violation)) => nesting_refusal(violation, started_at),
        Err(UpdateGroupError::OverCap(field)) => over_cap_refusal(field, started_at),
        Err(UpdateGroupError::Io(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("group update not persisted (nothing was applied): {io_error}"),
                started_at,
            )
        }
    }
}

pub async fn delete_group(
    State(state): State<AppState>,
    GroupIdPath(id): GroupIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
    key: Option<axum::Extension<crate::auth::AuthKey>>,
    axum::Extension(deadline): axum::Extension<Deadline>,
) -> Response {
    let started_at = Instant::now();
    if deadline.expired() {
        return deadline_exceeded(started_at);
    }
    // Unlinks the group file; keep it off the async worker.
    let written = tokio::task::block_in_place(|| {
        let groups = state.group_write_within(grant.as_deref(), [id.as_str()], deadline)?;
        Ok(groups.delete(&id))
    });
    let removed = match written {
        Ok(removed) => removed,
        Err(refusal) => return group_write_refusal(refusal, &key, started_at),
    };
    match removed {
        None => group_not_found(&id, started_at),
        Some((_, Err(DeleteError::Unrecorded(io_error)))) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("group '{id}' not deleted: {io_error}"),
                started_at,
            )
        }
        Some((name, outcome)) => {
            // Destructive, so it leaves a `taguru::audit` line like
            // delete_context — the member contexts themselves are
            // untouched and say so via their own lines only when THEY
            // are deleted.
            tracing::info!(
                target: "taguru::audit",
                key = %key_name(&key),
                group = %name,
                group_id = %id,
                file_removed = outcome.is_ok(),
                "group deleted",
            );
            match outcome {
                Ok(()) => ok(true, started_at),
                Err(DeleteError::Io(io_error) | DeleteError::Unrecorded(io_error)) => {
                    state.metrics().record_error(ErrorKind::Io);
                    error(
                        ErrorCode::Internal,
                        format!(
                            "group '{id}' removed but its file was not: {io_error} \
                             (if the file survives, the group reappears at the next restart)"
                        ),
                        started_at,
                    )
                }
            }
        }
    }
}

/// `POST /groups/{id}/rename` — the `group`'s recorded name becomes
/// `to`; nothing else moves (its file is stemmed by id, and parents
/// bundle it by id). `to` may be another `group`'s name: names are
/// labels (ADR 0050).
/// Unlike `rename_context`, `{id}` here is a GROUP id, so it is one of
/// the routes the authorization middleware exempts from its
/// per-`context` grant check — the grant gate belongs to this handler,
/// exactly as `delete_group`'s does.
pub async fn rename_group(
    State(state): State<AppState>,
    GroupIdPath(id): GroupIdPath,
    grant: Option<axum::Extension<crate::auth::KeyGrant>>,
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
    // Writes the group file (fsync + rename); keep it off the async
    // worker.
    let written = tokio::task::block_in_place(|| {
        let groups = state.group_write_within(grant.as_deref(), [id.as_str()], deadline)?;
        Ok(groups.rename(&id, &request.to))
    });
    let renamed = match written {
        Ok(renamed) => renamed,
        Err(refusal) => return group_write_refusal(refusal, &key, started_at),
    };
    match renamed {
        Ok(from) => {
            tracing::info!(
                target: "taguru::audit",
                key = %key_name(&key),
                group_id = %id,
                from = %from,
                to = %request.to,
                "group renamed",
            );
            ok(true, started_at)
        }
        Err(RenameGroupError::NotFound) => group_not_found(&id, started_at),
        Err(RenameGroupError::InvalidName) => error(
            ErrorCode::InvalidArgument,
            "the destination name must not be empty".to_string(),
            started_at,
        ),
        Err(RenameGroupError::Io(io_error)) => {
            state.metrics().record_error(ErrorKind::Io);
            error(
                ErrorCode::Internal,
                format!("group '{id}' rename not persisted (nothing changed): {io_error}"),
                started_at,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::registry::ContextMeta;

    use super::*;

    /// A fresh, on-disk-backed [`AppState`] — same construction
    /// [`crate::api`]'s own `restore_refusal_frames_a_spent_budget_as_a_resumable_timeout`
    /// test uses, kept local rather than reaching into
    /// `crate::registry::test_support` (a private module of `registry`
    /// that this file, outside that module tree, cannot name).
    fn scratch_state(tag: &str) -> AppState {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-groups-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        AppState::boot(dir, usize::MAX, None).unwrap()
    }

    /// A one-`context` `group`, ready for the deadline tests below.
    fn one_context_group(state: &AppState, group: &str, context: &str) {
        state.create(context, ContextMeta::default()).unwrap();
        state
            .create_group(
                None,
                group,
                "d".to_string(),
                BTreeSet::from([state.id_of(context)]),
                BTreeSet::new(),
            )
            .unwrap();
    }

    /// A deadline that has already elapsed by the time it is checked —
    /// mirrors `deadline.rs`'s own `a_zero_budget_is_already_expired`:
    /// the clock advances between construction and observation even
    /// under load, so a zero budget cannot be observed as anything but
    /// expired.
    fn already_expired_deadline() -> Deadline {
        let deadline = Deadline::after(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(1));
        assert!(deadline.expired(), "a zero budget must read as expired");
        deadline
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_group_write_that_waited_past_its_deadline_for_the_lock_applies_nothing() {
        let state = scratch_state("waited-past-deadline");
        one_context_group(&state, "kura", "sake");
        let group = state.group_named("kura").unwrap().id;

        let held = state
            .group_write_within(None, [], Deadline::unbounded())
            .unwrap();
        let deadline = Deadline::after(Duration::from_millis(300));
        let delete = tokio::spawn(delete_group(
            State(state.clone()),
            GroupIdPath(group.clone()),
            None,
            None,
            axum::Extension(deadline),
        ));
        while !deadline.expired() {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(held);

        let response = delete.await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::REQUEST_TIMEOUT);
        assert!(state.group(&group).is_some());
    }

    /// Regression for #318: a deadline spent before `group_fingerprint`
    /// is ever called must refuse without walking a single `context` —
    /// covers both `list_groups`' and `deadline_gated_group_entry`'s
    /// pre-loop gate (unchanged by this fix) and `group_fingerprint`
    /// itself now returning the same `Err` a caller that skipped the
    /// pre-check would need.
    #[test]
    fn group_fingerprint_refuses_immediately_once_the_deadline_has_already_expired() {
        let state = scratch_state("fp-expired");
        one_context_group(&state, "kura", "sake");

        let deadline = already_expired_deadline();
        let result = group_fingerprint(
            &state,
            &state.group_named("kura").unwrap().id,
            &None,
            &deadline,
        );
        assert_eq!(result, Err(DeadlineExceeded));
    }

    /// Regression for #318: the per-`context` deadline check inside
    /// `group_fingerprint`'s loop must fire on a LATER iteration, not
    /// only once before the whole walk starts. A real
    /// `Deadline::after(tiny duration)` cannot land this
    /// deterministically — each iteration is an in-memory lock read
    /// that completes in well under a microsecond, so a real clock
    /// would need to race an unpredictable number of iterations. The
    /// test instead arms `expire_fingerprint_loop_after`, the
    /// thread-local fault this file defines for exactly this shape
    /// (mirroring `crate::storage`'s `fail_persistence_ops_after`):
    /// the deadline passed here never actually expires, so this can
    /// only return `Err` if the loop consults the hook on more than
    /// one iteration — the "before the pre-#318 fix, this hook did not
    /// even exist" case that would otherwise return `Ok`.
    #[test]
    fn group_fingerprint_checks_the_deadline_on_a_later_iteration_not_only_before_the_walk_starts()
    {
        let state = scratch_state("fp-mid-loop");
        for context in ["sake", "bunko", "cha"] {
            state.create(context, ContextMeta::default()).unwrap();
        }
        state
            .create_group(
                None,
                "kura",
                "d".to_string(),
                BTreeSet::from([
                    state.id_of("sake"),
                    state.id_of("bunko"),
                    state.id_of("cha"),
                ]),
                BTreeSet::new(),
            )
            .unwrap();

        // The first per-iteration check reports "not yet expired"; the
        // second reports expired — proof the check runs more than
        // once across the three-context closure.
        expire_fingerprint_loop_after(1);
        let result = group_fingerprint(
            &state,
            &state.group_named("kura").unwrap().id,
            &None,
            &Deadline::unbounded(),
        );
        assert_eq!(result, Err(DeadlineExceeded));
    }

    /// Regression for #318: `get_group` with an already-expired
    /// deadline answers the standard timeout envelope instead of
    /// computing a fingerprint — the HTTP-handler-level twin of the
    /// unit test above, exercised the same way `api.rs`'s own
    /// `restore_refusal_frames_a_spent_budget_as_a_resumable_timeout`
    /// calls a handler function directly and inspects the JSON body.
    #[tokio::test]
    async fn get_group_with_an_already_expired_deadline_answers_timeout() {
        let state = scratch_state("get-expired");
        one_context_group(&state, "kura", "sake");
        let deadline = already_expired_deadline();

        let id = state.group_named("kura").unwrap().id;
        let response = get_group(
            State(state),
            GroupIdPath(id),
            None,
            axum::Extension(deadline),
        )
        .await;
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error", "{body}");
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
    }

    /// Regression for #318: on a page of several `groups`, a deadline
    /// that lands MID-PAGE — after the first row's fingerprint has
    /// already run to completion, before the second row's has even
    /// started — must answer the standard timeout envelope rather than
    /// a partial or a complete page. `list_groups`' own `Deadline`
    /// never actually expires here; the injected fault fires inside
    /// the second row's `group_fingerprint` call, standing in for a
    /// real deadline landing between two rows of the same page — the
    /// scenario the pre-#318 code (one check before the whole loop)
    /// could not detect at all.
    // `list_groups` runs its work under `tokio::task::block_in_place`,
    // which panics off a single-threaded runtime — unlike the
    // already-expired-deadline tests above, this one's deadline never
    // actually expires, so it reaches that call.
    #[tokio::test(flavor = "multi_thread")]
    async fn list_groups_answers_timeout_not_a_partial_or_complete_page_when_the_deadline_lands_mid_page()
     {
        let state = scratch_state("list-mid-page");
        // Name order matters: "aaa" must be paged before "bbb" so its
        // fingerprint is the one that completes before the fault
        // fires on the row after it.
        one_context_group(&state, "aaa", "ctx-a");
        one_context_group(&state, "bbb", "ctx-b");

        expire_fingerprint_loop_after(1);
        let response = list_groups(
            State(state),
            None,
            axum::Extension(Deadline::unbounded()),
            AppQuery(ListGroupsQuery::default()),
        )
        .await;
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error", "{body}");
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
    }

    /// A scoped key refused through a standing `group`'s closure must not
    /// learn the out-of-grant member's id — the one `GET /groups` filters
    /// from its view — while an id the caller itself sent is still named
    /// back as given.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closure_reached_refusal_names_no_member_beyond_the_grant() {
        let state = scratch_state("scope-closure-leak");
        let sake = state.create("sake", ContextMeta::default()).unwrap();
        let bunko = state.create("bunko", ContextMeta::default()).unwrap();
        let group = state
            .create_group(
                None,
                "mixed",
                String::new(),
                BTreeSet::from([sake.clone(), bunko.clone()]),
                BTreeSet::new(),
            )
            .unwrap()
            .id;
        let grant = Some(axum::Extension(crate::auth::KeyGrant {
            role: crate::auth::Role::Admin,
            contexts: Some(std::sync::Arc::new(std::collections::HashSet::from([
                sake.clone()
            ]))),
        }));

        let response = delete_group(
            State(state.clone()),
            GroupIdPath(group.clone()),
            grant.clone(),
            None,
            axum::Extension(Deadline::unbounded()),
        )
        .await;
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Forbidden.as_str(), "{body}");
        assert!(
            !body["error"].as_str().unwrap().contains(&bunko),
            "the hidden member's id must not leak: {body}"
        );
        assert!(
            state.group(&group).is_some(),
            "the refused delete applied nothing"
        );

        // The id the caller sent is its own to hear back.
        let refusal = scope_refusal(
            &grant,
            &None,
            [&bunko],
            &BTreeSet::from([bunko.clone()]),
            Instant::now(),
        )
        .expect("an out-of-grant sent id refuses");
        let bytes = axum::body::to_bytes(refusal.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains(&format!("no grant on context '{bunko}'")),
            "{body}"
        );
    }
}
