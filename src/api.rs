//! HTTP surface of the retrieval service: thin JSON adapters, one per
//! `Context` operation. The server adds transport, naming, and lifecycle
//! around the library — never retrieval semantics of its own — so each
//! handler is a lock, a library call, and a serialized reply.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use axum::Json;
use axum::RequestExt as _;
use axum::body::HttpBody as _;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, Request};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use taguru::context::{Activation, Association, Attribution, Recollection, Trail};

use crate::groups::{MAX_GROUP_DEPTH, MAX_GROUP_MEMBERS, NestingViolation};
use crate::metrics::ErrorKind;
use crate::registry::{
    AccessError, AppState, CachedRetrieval, PartialWrite, RetrievalKey, SemanticFill,
};

#[path = "api/aliases.rs"]
mod aliases;
#[path = "api/annotations.rs"]
mod annotations;
#[path = "api/associations.rs"]
mod associations;
#[path = "api/changes.rs"]
mod changes;
// pub(crate): `taguru communities` (the CLI) shares the manifest
// shape and the artifact naming/label constants with the verbs.
#[path = "api/communities.rs"]
pub(crate) mod communities;
// pub(crate): `taguru consolidation` (the CLI judge) deserializes
// audit responses into the real response types instead of hand-copied
// mirrors that would drift silently — the same rule resolve/evaluate
// follow.
#[path = "api/consolidation.rs"]
pub(crate) mod consolidation;
#[path = "api/contexts.rs"]
mod contexts;
#[path = "api/coverage.rs"]
mod coverage;
// pub(crate): #304 (budgeted selection) and #305 (the `evidence`
// endpoint handler) are this module's first real callers — see
// src/api/evidence.rs's own module doc for what it does and does not
// cover yet.
#[path = "api/evidence.rs"]
pub(crate) mod evidence;
#[path = "api/explore.rs"]
mod explore;
#[path = "api/groups.rs"]
mod groups;
#[path = "api/import.rs"]
mod import;
#[path = "api/promote.rs"]
mod promote;
#[path = "api/recall.rs"]
mod recall;
#[path = "api/schema.rs"]
mod schema;
// pub(crate): `taguru evaluate` (the CLI) deserializes resolve
// responses into the real `TieredResolution` instead of a hand-copied
// mirror that would drift silently.
#[path = "api/resolve.rs"]
pub(crate) mod resolve;
// pub(crate): `taguru benchmark search` (the CLI) deserializes search
// responses into the real `SearchPlan`/`PassageLanes`/`LaneEvidence`
// types instead of hand-copied mirrors that would drift silently.
#[path = "api/sources.rs"]
pub(crate) mod sources;
#[path = "api/vocabulary.rs"]
mod vocabulary;

pub use aliases::{add_aliases, list_aliases, remove_aliases};
pub use annotations::{annotate, delete_annotation, list_annotations};
pub use associations::{add_associations, retract_association};
pub use changes::changes;
pub use communities::{analyze_communities, search_communities};
pub use consolidation::audit_consolidation;
pub use contexts::{
    create_context, delete_context, flush_all, get_context, list_contexts, maintenance_compact,
    protocol, protocol_text, protocol_trailer, rename_context, update_context,
};
pub use coverage::{embeddings_status, labels, refresh_embeddings, unreachable_from};
pub use evidence::assemble::assemble_evidence;
pub use explore::{activate, describe, explore, paths};
pub(crate) use groups::{CreateGroupRequest, UpdateGroupRequest};
pub use groups::{create_group, delete_group, get_group, list_groups, rename_group, update_group};
pub use import::{
    GroupImportOutcome, ImportOutcome, ImportStreamOutcome, SchemaImportOutcome, compact_context,
    export_context, export_group, import_batch,
};
// `import_outcome`/`schema_import_outcome` are `pub(crate)` (import
// --json, issue #371/#384, is the only crate-internal reuse of a
// handler's helper — everything else in this module is `pub` for the
// handler wiring above).
pub(crate) use import::{import_outcome, schema_import_outcome};
pub use promote::promote_sources;
pub use recall::{cross_query, cross_recall, query, recall};
pub use resolve::{explain_resolve, explain_resolve_label, resolve, resolve_label};
pub use schema::{audit_schema, get_schema, put_schema, validate_schema};
pub use sources::{
    citation, cross_search_passages, explain_search_passages, list_sources, lookup_passages,
    retract_source, search_passages, store_passages,
};
pub use vocabulary::{audit_drift, audit_vocabulary};

// The router mode's imports: the wire shapes it re-serializes when
// merging shard pages, the exact merge comparator, and the query
// shapes it pre-parses (`crate::route`).
pub(crate) use contexts::{ContextPage, ListContextsQuery};
pub(crate) use groups::{GroupEntry, GroupPage, ListGroupsQuery, list_groups_query_refusal};
pub(crate) use import::ImportQuery;
pub(crate) use recall::{CrossQueryRequest, CrossRecallRequest, cross_rank};
pub(crate) use sources::{
    CrossPassagePage, CrossSearchPassagesRequest, PassageHit, SearchContextPlan, SearchPlan,
};

#[derive(Serialize)]
pub struct ApiResponse<T> {
    result: T,
    status: &'static str,
    time: f64,
    /// ADR 0009 §8.3's `warn`-mode carrier: the same [`Issue`] values a
    /// `strict` refusal would have listed, present here instead because
    /// the write went ahead. Absent on every response with nothing to
    /// say — `off` mode, and all traffic before this field existed — so
    /// adding it is not a wire-shape break ([`HTTP_CONTRACT`] unchanged).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    issues: Vec<Issue>,
    /// The true count behind `issues` once [`MAX_LISTED_ISSUES`] has
    /// truncated it — mirrors why `Applied.association_paragraphs_dropped`
    /// (`src/ingest.rs`) turns a silent loss into a reported number.
    /// Zero (the overwhelming common case) is omitted rather than sent
    /// as `0`.
    #[serde(skip_serializing_if = "is_zero")]
    schema_violations: usize,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

impl<T> ApiResponse<T> {
    fn ok(result: T, started_at: Instant) -> Self {
        Self {
            result,
            status: "ok",
            time: started_at.elapsed().as_secs_f64(),
            issues: Vec::new(),
            schema_violations: 0,
        }
    }

    /// [`Self::ok`] plus ADR 0009 §8.3's `warn`-mode envelope fields —
    /// `issues` already truncated to [`MAX_LISTED_ISSUES`] by the
    /// caller (via [`truncate_issues`]), `total` the count before that
    /// truncation.
    fn ok_with_issues(result: T, issues: Vec<Issue>, total: usize, started_at: Instant) -> Self {
        Self {
            result,
            status: "ok",
            time: started_at.elapsed().as_secs_f64(),
            issues,
            schema_violations: total,
        }
    }
}

/// The wire-shape version every enveloped and non-enveloped HTTP
/// response/request/error shape in this file and `src/api/*.rs`
/// conforms to (ADR 0005 §3.2, §6). Bump only alongside a change
/// this crate's own compat/break table (ADR 0005 §4) classifies
/// breaking, landing in the same PR as a CHANGELOG "Changed" entry
/// and a migration note (ADR 0005 §7). 2 since ADR 0044: the #937
/// series changed the schema document's body (ADR 0043) and folded
/// `GET /version`'s three format dimensions into `record_formats`.
pub(crate) const HTTP_CONTRACT: u64 = 2;

/// The MCP-owned wire shape version (ADR 0005 §3.3): the 47-tool
/// name/`inputSchema` table, `retrieve`'s composed output shape (the
/// one tool result with no HTTP counterpart to inherit from), the
/// `isError`/`structuredContent` convention, and the JSON-RPC
/// error-code vocabulary. A pure HTTP-shape change is classified
/// under [`HTTP_CONTRACT`] even though it is also visible over MCP —
/// there is no double bump for the same change. 2 since 0.10.0's id
/// cutover (#958): `retrieve`'s `citations[].source` became
/// `citations[].source_id`, and required tool arguments were renamed
/// (`context` → `context_id`, `name` → `group_id`, `sources` →
/// `source_ids`) — both breaking under ADR 0005 §4.
pub(crate) const MCP_CONTRACT: u64 = 2;

/// The eight version dimensions ADR 0005 §3 names, gathered in one
/// place: the body of `GET /version` (ADR 0005 §6) and the trailer
/// [`crate::api::contexts::protocol_trailer`] folds into `GET
/// /protocol` and every MCP `initialize`'s `instructions`, so both
/// surfaces state identical facts from one source instead of two
/// that could drift apart. Bare JSON, not the [`ApiResponse`]
/// envelope — matching `GET /health`'s own precedent.
///
/// `supported` ships as an array from day one, even though each one
/// is a single-element array today: it gives a caller something to
/// intersect its own supported range against, without a shape change
/// to `/version` itself once a dual-serving window exists.
///
/// Every field is a compile-time constant, so the value is identical
/// for the life of the process — built once, on the first call
/// (`GET /version` or the `/protocol` trailer, whichever a given
/// process sees first), not re-serialized from scratch on every one
/// of them.
pub(crate) fn version_facts() -> &'static serde_json::Value {
    static FACTS: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(|| {
        serde_json::json!({
            "server": env!("CARGO_PKG_VERSION"),
            "http_contract": {"current": HTTP_CONTRACT, "supported": [HTTP_CONTRACT]},
            "mcp_contract": {"current": MCP_CONTRACT, "supported": [MCP_CONTRACT]},
            "mcp_protocol": {"supported": crate::mcp::SUPPORTED_PROTOCOL_VERSIONS},
            // The one `version` date every JSON / JSONL record this build
            // reads and writes carries (ADR 0042, ADR 0044) — equality-
            // checked, so a single element, unlike `image_formats`.
            "record_formats": [crate::format::FORMAT_VERSION],
            // Every version from 1 through the current one still loads
            // (`src/context/image.rs`'s range-acceptance check), unlike
            // `record_formats`, which is checked for equality — so this
            // dimension is the full range, not just the current value.
            "image_formats": (1..=u64::from(taguru::context::IMAGE_VERSION)).collect::<Vec<_>>(),
        })
    });
    &FACTS
}

/// The machine-readable failure kind riding every JSON error response
/// as `code` — a STABLE vocabulary (documented in llm-protocol.md) for
/// clients that must branch without parsing the human `error` text.
/// The status stays the transport truth; the code names what the
/// status alone leaves ambiguous (which 400, which 404, which 409,
/// which 503). Renaming or repurposing a variant is a breaking change
/// and belongs in the CHANGELOG like a response-shape change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ErrorCode {
    /// The request never parsed: broken JSON, wrong media type,
    /// well-formed JSON of the wrong shape, an unreadable query
    /// string, or an import stream that fails line validation.
    MalformedRequest,
    /// The request parsed, but a value was refused: an empty or
    /// oversized name, a non-finite or over-cap weight, a malformed
    /// cursor, a question with no passage to attach to.
    InvalidArgument,
    /// A batch or list-shaped input over its per-request cap — the
    /// one refusal where splitting the same content and resending it
    /// works.
    OverLimit,
    Unauthorized,
    Forbidden,
    NoContext,
    NoSource,
    NoParagraph,
    NoGroup,
    /// `GET /contexts/{id}/schema` on a `context` that exists but never
    /// installed one — distinct from `NoContext` (ADR 0009 §6.3
    /// deliberately keeps "never had a schema" and "`context` itself is
    /// missing" apart, the way `NoGroup` already stays apart from
    /// `NoContext`).
    NoSchema,
    UnknownPath,
    MethodNotAllowed,
    Timeout,
    /// `PUT` on a resource — `context` or `group` — that already exists.
    AlreadyExists,
    /// Every other 409: alias conflicts, non-capacity partial writes,
    /// a real source colliding with a reserved export id.
    Conflict,
    PayloadTooLarge,
    RateLimited,
    Internal,
    EmbeddingsUnconfigured,
    EmbeddingsFailed,
    /// 503 shed at the in-flight ceiling — `Retry-After` rides along.
    Overloaded,
    /// 503 from the readiness probe: the write path is degraded.
    Unhealthy,
    StorageFull,
    /// 503 while a `POST /maintenance/compact` sweep holds the server
    /// closed to ordinary traffic — an intentional pause, not a fault.
    Maintenance,
    /// 403 from a read replica for any mutating verb: writes go to the
    /// writer, which the message names as precisely as the replica can
    /// (`TAGURU_WRITER_URL`, plus the bucket's fence holder). A 4xx on
    /// purpose — a deliberate refusal that retrying cannot change, so
    /// no SDK or client retry loop ever forms around it.
    ReadOnlyReplica,
    /// 502 from `taguru router` when a shard the request needs cannot
    /// be REACHED (connect, timeout, torn body) — distinct from a
    /// shard that answered an error, which passes through with the
    /// shard's own code. Retryable once the shard (or its LB) answers.
    ShardUnreachable,
    /// 410 from the change feed (#422): the `since` cursor names
    /// another ring epoch (a restart, a delete-and-recreate) or
    /// history already evicted from the bounded ring. Deliberately not
    /// `InvalidArgument` — the cursor was once perfectly valid, and
    /// the client's correct move is specific: full resync, then tail
    /// from a fresh cursor. Retrying unchanged can never succeed, so
    /// 4xx keeps every retry loop away, like `ReadOnlyReplica`.
    StaleCursor,
}

impl ErrorCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MalformedRequest => "malformed_request",
            Self::InvalidArgument => "invalid_argument",
            Self::OverLimit => "over_limit",
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NoContext => "no_context",
            Self::NoSource => "no_source",
            Self::NoParagraph => "no_paragraph",
            Self::NoGroup => "no_group",
            Self::NoSchema => "no_schema",
            Self::UnknownPath => "unknown_path",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Timeout => "timeout",
            Self::AlreadyExists => "already_exists",
            Self::Conflict => "conflict",
            Self::PayloadTooLarge => "payload_too_large",
            Self::RateLimited => "rate_limited",
            Self::Internal => "internal",
            Self::EmbeddingsUnconfigured => "embeddings_unconfigured",
            Self::EmbeddingsFailed => "embeddings_failed",
            Self::Overloaded => "overloaded",
            Self::Unhealthy => "unhealthy",
            Self::StorageFull => "storage_full",
            Self::Maintenance => "maintenance",
            Self::ReadOnlyReplica => "read_only_replica",
            Self::ShardUnreachable => "shard_unreachable",
            Self::StaleCursor => "stale_cursor",
        }
    }

    /// The status each code answers with — the code is the single
    /// source of truth at every error site, so a site cannot pair a
    /// code with a contradicting status. Codes sharing a status
    /// (`no_context`/`no_source`/..., `overloaded`/`unhealthy`) are
    /// exactly why the code exists. The extractor rejections are the
    /// one exception: they keep axum's own status (400/413/415/422)
    /// and pick the code FROM it — see [`AppJson`].
    fn status(self) -> StatusCode {
        match self {
            Self::MalformedRequest | Self::InvalidArgument | Self::OverLimit => {
                StatusCode::BAD_REQUEST
            }
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden | Self::ReadOnlyReplica => StatusCode::FORBIDDEN,
            Self::NoContext
            | Self::NoSource
            | Self::NoParagraph
            | Self::NoGroup
            | Self::NoSchema
            | Self::UnknownPath => StatusCode::NOT_FOUND,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::Timeout => StatusCode::REQUEST_TIMEOUT,
            Self::AlreadyExists | Self::Conflict => StatusCode::CONFLICT,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::EmbeddingsUnconfigured => StatusCode::NOT_IMPLEMENTED,
            Self::EmbeddingsFailed | Self::ShardUnreachable => StatusCode::BAD_GATEWAY,
            Self::Overloaded | Self::Unhealthy | Self::Maintenance => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::StorageFull => StatusCode::INSUFFICIENT_STORAGE,
            Self::StaleCursor => StatusCode::GONE,
        }
    }

    /// The code an extractor rejection maps to, keyed on the status
    /// axum chose: the body cap breach is its own kind (chunk the
    /// payload); everything else is a request that never parsed.
    fn for_rejection(status: StatusCode) -> Self {
        if status == StatusCode::PAYLOAD_TOO_LARGE {
            Self::PayloadTooLarge
        } else {
            Self::MalformedRequest
        }
    }
}

/// One path-addressed validation failure inside a rejected ingestion
/// call (issue #182) — the machine-actionable twin of one clause in
/// the accompanying prose `error`, so an MCP host corrects exactly the
/// named fields and resends the complete write instead of guessing
/// from text alone. Shape and `kind` vocabulary mirror ADR 0001 §8's
/// corrective-issue contract (`extract.rs`'s lenient walk builds the
/// same four fields for a retrying LLM); this is the twin for a caller
/// that can never itself retry the model — the MCP host.
#[derive(Debug, Serialize, Clone)]
pub(crate) struct Issue {
    pub path: String,
    pub kind: &'static str,
    pub expected: String,
    pub actual: String,
}

impl Issue {
    pub(crate) fn missing(path: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: "missing",
            expected: expected.into(),
            actual: "absent".to_string(),
        }
    }

    pub(crate) fn wrong_type(
        path: impl Into<String>,
        expected: impl Into<String>,
        value: &serde_json::Value,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "type",
            expected: expected.into(),
            actual: type_name(value).to_string(),
        }
    }

    pub(crate) fn empty(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: "empty",
            expected: "a non-empty string".to_string(),
            actual: "an empty string".to_string(),
        }
    }

    pub(crate) fn too_long(path: impl Into<String>, cap: usize, actual_bytes: usize) -> Self {
        Self {
            path: path.into(),
            kind: "too_long",
            expected: format!("at most {cap} bytes"),
            actual: format!("{actual_bytes} bytes"),
        }
    }

    pub(crate) fn range(
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "range",
            expected: expected.into(),
            actual: actual.into(),
        }
    }

    pub(crate) fn over_limit(
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "over_limit",
            expected: expected.into(),
            actual: actual.into(),
        }
    }

    pub(crate) fn unknown_reference(path: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: "unknown_reference",
            expected: expected.into(),
            actual: "not present in this request".to_string(),
        }
    }

    /// The `closed_labels` (ADR 0009 §6.4) twin of [`Issue::unknown_reference`]:
    /// same `kind` token (the wire vocabulary §8.1 fixes is the token, not
    /// the constructor), but a truthful `actual` — the label was never
    /// declared in this `context`'s schema, which is a different fact from
    /// "not present in this request."
    pub(crate) fn undeclared_label(path: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: "unknown_reference",
            expected: expected.into(),
            actual: "not declared in this context's schema".to_string(),
        }
    }

    /// ADR 0009 §8.1's `"domain"` kind: the subject's asserted types are
    /// disjoint from a relation's declared `domain`.
    pub(crate) fn domain(
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "domain",
            expected: expected.into(),
            actual: actual.into(),
        }
    }

    /// ADR 0009 §8.1's `"range"` kind: the object's asserted types are
    /// disjoint from a relation's declared `range`. Named `range_type`
    /// rather than `range` because [`Issue::range`] already owns that
    /// identifier for a numeric-range failure — the two `kind` values
    /// happen to share the wire string `"range"` (ADR 0009 §8.1 fixes the
    /// token), but `path` always tells them apart: `.weight` for the
    /// numeric case, `.subject`/`.object` for this one.
    pub(crate) fn range_type(
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "range",
            expected: expected.into(),
            actual: actual.into(),
        }
    }

    pub(crate) fn conflict(
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            kind: "conflict",
            expected: expected.into(),
            actual: actual.into(),
        }
    }
}

/// The empty/too_long half of every bounded-string field check (issue
/// #622 finding 2), shared by every site that has already resolved a
/// JSON value's presence and type down to `text` — missing/null and
/// wrong-type stay with each caller, since sites genuinely disagree on
/// them (a required field's absence is `Issue::missing`; an optional
/// field's is silently valid; an array element can never be absent at
/// all). Returns whether `text` passed, so a caller decides for itself
/// what to do with a rejected value (return a placeholder, drop the
/// element, skip inserting it).
pub(crate) fn check_bounded_len(
    text: &str,
    path: String,
    cap: usize,
    issues: &mut Vec<Issue>,
) -> bool {
    if text.is_empty() {
        issues.push(Issue::empty(path));
        false
    } else if text.len() > cap {
        issues.push(Issue::too_long(path, cap, text.len()));
        false
    } else {
        true
    }
}

/// A required, non-empty, within-cap string field read from a JSON
/// object — the raw-JSON twin of what a `Deserialize<String>` plus the
/// old post-hoc `oversized`/`empty` checks did together. Working from
/// `Value` (issue #182) instead of a typed struct means a wrong-typed
/// field is diagnosed alongside every other item's issues in one pass,
/// rather than rejecting the whole batch at the JSON-extractor layer
/// before the handler ever runs. Shared by associations (`subject`/
/// `label`/`object`) and passage store fields (question text, section
/// labels, locator kind/value) — issue #622 finding 2 collapsed what
/// used to be two byte-identical copies of this, one per module.
pub(crate) fn interpret_bounded_text(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &str,
    cap: usize,
    issues: &mut Vec<Issue>,
) -> String {
    let full_path = format!("{path}.{key}");
    match obj.get(key) {
        None | Some(serde_json::Value::Null) => {
            issues.push(Issue::missing(full_path, "a non-empty string"));
            String::new()
        }
        Some(serde_json::Value::String(text)) => {
            if check_bounded_len(text, full_path, cap, issues) {
                text.clone()
            } else {
                String::new()
            }
        }
        Some(other) => {
            issues.push(Issue::wrong_type(full_path, "a non-empty string", other));
            String::new()
        }
    }
}

/// The bare JSON type name for an [`Issue::wrong_type`]'s `actual`
/// field — a one-word answer distinct from [`describe_value`]'s
/// human-readable preview, which still carries the value itself for
/// the prose `error` message.
fn type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Renders a JSON value's type and, for scalars, a bounded preview of
/// its content, for the human-readable "got …" half of a validation
/// message — the prose counterpart to [`Issue::wrong_type`]'s bare
/// `actual`. Independently mirrors (a different module, validating a
/// different input) the vocabulary `extract.rs::describe_value` uses
/// for the model answer's own lenient walk.
pub(crate) fn describe_value(value: &serde_json::Value) -> String {
    const MAX_ISSUE_VALUE_CHARS: usize = 64;
    match value {
        serde_json::Value::Null => "null".to_string(),
        serde_json::Value::Bool(flag) => format!("boolean {flag}"),
        serde_json::Value::Number(number) => format!("number {number}"),
        serde_json::Value::String(text) => {
            let preview: String = text.chars().take(MAX_ISSUE_VALUE_CHARS).collect();
            if preview.chars().count() < text.chars().count() {
                format!("string {preview:?}…")
            } else {
                format!("string {preview:?}")
            }
        }
        serde_json::Value::Array(_) => "an array".to_string(),
        serde_json::Value::Object(_) => "an object".to_string(),
    }
}

/// How many [`Issue`]s a rejected call's prose enumerates before
/// simply counting the rest — the canonical definition
/// `extract::chunking`'s own corrective-message cap re-exports (issue
/// #622 finding 8), so neither surface can be made to balloon a
/// response by sending a batch with thousands of bad items.
pub(crate) const MAX_LISTED_ISSUES: usize = 20;

/// The structured detail of a rejected ingestion write (issue #182):
/// the path-addressed [`Issue`]s an MCP host corrects before the
/// complete resend, whether the write's integrity is provably
/// `"nothing_written"` or a `"durable_prefix"` of earlier-landed
/// batches, and whether the refusal is one a correction can resolve at
/// all. `Default` so a call site names only the fields it has.
#[derive(Default)]
pub(crate) struct RefusalDetail {
    pub issues: Vec<Issue>,
    /// `issues`' true count before a caller trims it to
    /// [`MAX_LISTED_ISSUES`] itself (issue #623 finding 5) —
    /// [`collected_validation_message`]'s callers ([`truncate_issues`])
    /// already truncate before building their own prose, so by the time
    /// `issues` reaches [`validation_error`] the true total is gone from
    /// `issues.len()`. `None` (the common case: a handful of issues,
    /// caller does no truncation of its own) means `validation_error`
    /// derives it — and truncates — itself.
    pub issues_total: Option<usize>,
    pub integrity: Option<&'static str>,
    pub durable_batches: Option<usize>,
    pub retryable_after_correction: Option<bool>,
}

#[derive(Serialize)]
pub struct ApiError {
    status: &'static str,
    code: &'static str,
    error: String,
    time: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    issues: Vec<Issue>,
    /// `issues`' true count before [`validation_error`] truncates it to
    /// [`MAX_LISTED_ISSUES`] (issue #623 finding 5) — the failure side's
    /// counterpart to `ApiResponse::schema_violations`, which ADR 0009
    /// §8.3 requires mirror `ApiError.issues` field-for-field "because
    /// `MAX_LISTED_ISSUES` truncates the list and the tally must survive
    /// truncation." Before this field, a refusal's true count lived only
    /// in `validation_error`'s prose ("N issues total; showing the first
    /// 20") — human-readable, but nothing a client could parse the way
    /// `schema_violations` already let a `warn`-mode success respond.
    /// Not named `schema_violations`: an `Issue` here need not be a
    /// schema violation at all (a missing name, a wrong type, an
    /// over-length field, …), so the shared name would mislabel most of
    /// what this field actually counts.
    #[serde(skip_serializing_if = "is_zero")]
    issues_total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    integrity: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    durable_batches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retryable_after_correction: Option<bool>,
}

impl ApiError {
    fn new(
        code: ErrorCode,
        error: impl Into<String>,
        started_at: Instant,
        detail: RefusalDetail,
        issues_total: usize,
    ) -> Self {
        Self {
            status: "error",
            code: code.as_str(),
            error: error.into(),
            time: started_at.elapsed().as_secs_f64(),
            issues: detail.issues,
            issues_total,
            integrity: detail.integrity,
            durable_batches: detail.durable_batches,
            retryable_after_correction: detail.retryable_after_correction,
        }
    }
}

pub(crate) fn ok<T: Serialize>(result: T, started_at: Instant) -> Response {
    (StatusCode::OK, Json(ApiResponse::ok(result, started_at))).into_response()
}

/// [`ok`], plus ADR 0009 §8.3's `warn`-mode `issues`: the write already
/// went ahead, and these ride out in the success envelope rather than
/// refusing anything. `issues` is truncated to [`MAX_LISTED_ISSUES`]
/// here, the same cap [`validation_error`] applies to a `strict`
/// refusal's list, so a `warn` `context` sending a huge batch cannot
/// balloon the response either.
pub(crate) fn ok_with_issues<T: Serialize>(
    result: T,
    issues: Vec<Issue>,
    started_at: Instant,
) -> Response {
    let (issues, total) = truncate_issues(issues);
    ok_with_issues_total(result, issues, total, started_at)
}

/// [`ok_with_issues`] for a caller that has already capped `issues`
/// itself and tracked the true count separately — `POST /import`'s
/// multi-batch stream, where `issues` is accumulated (and capped) one
/// batch at a time as it streams, so re-deriving the total from
/// `issues.len()` after the fact would undercount once the cap has
/// trimmed some batch's contribution. `issues` is NOT re-truncated
/// here — the caller's own cap already applies.
pub(crate) fn ok_with_issues_total<T: Serialize>(
    result: T,
    issues: Vec<Issue>,
    total: usize,
    started_at: Instant,
) -> Response {
    (
        StatusCode::OK,
        Json(ApiResponse::ok_with_issues(
            result, issues, total, started_at,
        )),
    )
        .into_response()
}

/// The one constructor every JSON error response goes through, status
/// derived from the code. The extractor reshapes ([`AppJson`],
/// [`AppQuery`], [`AppBytes`]) call [`coded`] instead, keeping axum's
/// own rejection status.
pub(crate) fn error(code: ErrorCode, message: impl Into<String>, started_at: Instant) -> Response {
    coded(code.status(), code, message, started_at)
}

/// [`error`], extended with issue #182's structured [`RefusalDetail`]
/// for the ingestion refusals an MCP host must correct-and-resend
/// rather than blindly retry. `detail.issues` past [`MAX_LISTED_ISSUES`]
/// are counted into the prose, not silently dropped.
pub(crate) fn validation_error(
    code: ErrorCode,
    message: impl Into<String>,
    mut detail: RefusalDetail,
    started_at: Instant,
) -> Response {
    // `issues_total` set means the caller already truncated `issues`
    // and accounted for the true count in its own message (issue #623
    // finding 5) — this function must not truncate (a no-op on an
    // already-short list) or append a second, redundant "N issues
    // total" notice on top of the caller's own.
    let pre_truncated = detail.issues_total.is_some();
    let total = detail.issues_total.unwrap_or(detail.issues.len());
    let message = if !pre_truncated && total > MAX_LISTED_ISSUES {
        detail.issues.truncate(MAX_LISTED_ISSUES);
        format!(
            "{} ({total} issues total; showing the first {MAX_LISTED_ISSUES})",
            message.into()
        )
    } else {
        message.into()
    };
    let status = code.status();
    (
        status,
        Json(ApiError::new(code, message, started_at, detail, total)),
    )
        .into_response()
}

/// Splits a collect-all validation pass's issues at [`MAX_LISTED_ISSUES`]
/// — the issues to list, and the true total — so a batch with hundreds
/// of bad items cannot make the response balloon without bound; the
/// caller's own prose (via [`collected_validation_message`]) names the
/// true total regardless.
pub(crate) fn truncate_issues(mut issues: Vec<Issue>) -> (Vec<Issue>, usize) {
    let total = issues.len();
    issues.truncate(MAX_LISTED_ISSUES);
    (issues, total)
}

/// Formats one collect-all ingestion refusal's prose (issue #182): one
/// bullet per listed issue, a remainder count past the cap, then a
/// final "nothing was applied" — the REST analogue of
/// `extract.rs::corrective_validation_message`, naming every offending
/// path instead of stopping at the first so a caller fixes the whole
/// write in one round trip.
pub(crate) fn collected_validation_message(what: &str, issues: &[Issue], total: usize) -> String {
    let mut message = format!("{what} refused {total} issue(s):");
    for issue in issues {
        message.push_str(&format!(
            "\n- {}: expected {}, got {}",
            issue.path, issue.expected, issue.actual
        ));
    }
    let remainder = total.saturating_sub(issues.len());
    if remainder > 0 {
        message.push_str(&format!("\n… and {remainder} more issue(s)"));
    }
    message.push_str("; nothing was applied");
    message
}

/// Refuses every mutating verb on a read replica (issue #129), crisply
/// and with the writer named — a no-op layer on a writer. Layered
/// inside `routes()` on purpose: the `/mcp` in-process dispatch clones
/// that router, so a write TOOL call is judged here exactly like the
/// raw HTTP verb it dispatches into, while `/mcp` itself (Role::Read —
/// the transport, not a mutation) passes and its read tools work
/// unchanged.
///
/// What passes: GET/HEAD (this API keeps them side-effect-free — the
/// probes, the listings, the exports, OAuth discovery), plus every
/// route [`crate::auth::required_role`] classifies `Read` (the
/// retrieval POSTs). Everything else — the ingest loop, the operator
/// verbs, OAuth's grant endpoints, and any FUTURE unclassified POST —
/// refuses, which is the same deny-by-default posture the role table
/// itself keeps. Requests no route matched fall through to the
/// ordinary 404/405 shapes: "unknown path" is a more useful answer
/// than "read only".
pub(crate) async fn replica_gate(
    axum::extract::State(state): axum::extract::State<crate::registry::AppState>,
    matched: Option<axum::extract::MatchedPath>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(replica) = state.replica() else {
        return next.run(request).await;
    };
    let Some(matched) = matched else {
        return next.run(request).await;
    };
    let method = request.method();
    if method == Method::GET
        || method == Method::HEAD
        || crate::auth::required_role(method, matched.as_str()) == crate::auth::Role::Read
    {
        return next.run(request).await;
    }
    error(
        ErrorCode::ReadOnlyReplica,
        replica.refusal(),
        Instant::now(),
    )
}

fn coded(
    status: StatusCode,
    code: ErrorCode,
    message: impl Into<String>,
    started_at: Instant,
) -> Response {
    (
        status,
        Json(ApiError::new(
            code,
            message,
            started_at,
            RefusalDetail::default(),
            0,
        )),
    )
        .into_response()
}

/// `CatchPanicLayer`'s panic handler: a handler that unwinds still owes
/// the caller the same one JSON error shape every other failure returns
/// — and, just as importantly, an ordinary [`Response`] handed back to
/// `next.run` is what lets the metrics/access-log/trace middleware
/// wrapping the router see this request at all. Without it, a panic
/// unwinds straight through them and the request vanishes from every
/// signal at once.
///
/// Takes `state` to record `ErrorKind::Panic` here too: `record_error`
/// is how every other 500 cause reaches `taguru_errors_total`, and a
/// panic is as legitimate a cause as `Load` or `Io` — omitting it would
/// leave the one 500 cause that is always a bug invisible in the metric
/// meant to surface exactly that. This also covers panics from a tool
/// call dispatched through `/mcp`: `routes()` layers this same handler
/// as its innermost layer specifically so a dispatched call's panic is
/// caught here (see that function's doc comment), even though the
/// resulting 500 never becomes the outer HTTP response — the JSON-RPC
/// envelope answers 200 either way, so `taguru_errors_total` is the
/// only signal that call ever left behind.
///
/// The payload's text goes to the log only. A panic message is
/// whatever the failing code formatted — an `expect` string, an
/// index and a length, an `assert!` that interpolated the request's
/// own data — and an HTTP client is not the audience for any of it;
/// the router's `router_panic_response` and `cross_job_panic` below
/// already answer a fixed sentence for the same reason.
pub(crate) fn panic_response(payload: Box<dyn std::any::Any + Send>, state: &AppState) -> Response {
    let message = panic_payload_message(payload);
    // A bug surfacing at runtime, not one of the foreseen degraded
    // states this codebase otherwise logs with warn! — worth the same
    // loud signal as a boot-time fatal.
    tracing::error!(%message, "handler panicked; responding 500 instead of dropping the connection");
    state.metrics().record_error(ErrorKind::Panic);
    coded(
        StatusCode::INTERNAL_SERVER_ERROR,
        ErrorCode::Internal,
        PANIC_RESPONSE_MESSAGE,
        Instant::now(),
    )
}

/// What a panicking handler answers — fixed text, never the payload
/// (shared with the router's own panic handler).
pub(crate) const PANIC_RESPONSE_MESSAGE: &str =
    "internal error: the handler panicked (this is a bug worth reporting) — see server logs";

/// Recovers a panic payload's text the same way `std::panic`'s default
/// hook does (a `String` or `&str` payload, which covers
/// `panic!`/`.expect`/`.unwrap`); anything else names itself
/// generically rather than silently losing the panic. Shared by
/// [`panic_response`] and [`bounded_parallel_map`]'s own caught-panic
/// path — the same downcast idiom this codebase already repeats in
/// `replica.rs`'s `catch_and_describe_panic` and
/// `registry/wal_replay.rs`'s `replay_panic_line`.
fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "panicked with a non-string payload".to_string()
    }
}

fn not_found(name: &str, started_at: Instant) -> Response {
    error(
        ErrorCode::NoContext,
        format!("context '{name}' not found"),
        started_at,
    )
}

/// The entry guard every `block_in_place` site checks before paying
/// for its blocking work: a budget already spent (queueing, an
/// earlier retry, a slow body read) means the operation would run
/// past `enforce_timeout`'s race anyway, so refuse now instead of
/// starting work nobody will read the result of.
fn deadline_exceeded(started_at: Instant) -> Response {
    error(
        ErrorCode::Timeout,
        "request exceeded its budget before this operation could start; narrow the query or raise TAGURU_REQUEST_TIMEOUT_SECS",
        started_at,
    )
}

fn group_not_found(id: &str, started_at: Instant) -> Response {
    error(
        ErrorCode::NoGroup,
        format!("group '{id}' not found"),
        started_at,
    )
}

/// The one place the two nesting violations map onto the error
/// vocabulary: a cycle is a malformed request (`invalid_argument`)
/// while a too-tall stack trips a cap (`over_limit`) — depth is
/// policy, not syntax. [`nesting_refusal`] and the import restore's
/// refusal both read it here, so the two paths cannot drift onto
/// different codes for the same condition.
fn nesting_error_code(violation: &NestingViolation) -> ErrorCode {
    match violation {
        NestingViolation::Cycle(_) => ErrorCode::InvalidArgument,
        NestingViolation::TooDeep(_) => ErrorCode::OverLimit,
    }
}

/// The two shape refusals a nesting write can hear, one wire response
/// each; both name a group on the offending path.
fn nesting_refusal(violation: NestingViolation, started_at: Instant) -> Response {
    let code = nesting_error_code(&violation);
    let message = match violation {
        NestingViolation::Cycle(group) => {
            format!("the nesting would loop back into group '{group}'; nothing was applied")
        }
        NestingViolation::TooDeep(group) => format!(
            "the nesting would stack more than {MAX_GROUP_DEPTH} groups \
             (through group '{group}'); nothing was applied"
        ),
    };
    error(code, message, started_at)
}

/// A `group` write whose RESULT would bundle more than
/// [`MAX_GROUP_MEMBERS`] names in one set — `field` says which
/// ("member `contexts`" / "child `groups`"). The delta caps already bound
/// each request; this bounds what the deltas accumulate to.
fn over_cap_refusal(field: &'static str, started_at: Instant) -> Response {
    error(
        ErrorCode::OverLimit,
        format!(
            "the group would bundle more than {MAX_GROUP_MEMBERS} {field}; nothing was \
             applied — split into nested child groups"
        ),
        started_at,
    )
}

/// The credential behind a request, for the `taguru::audit` lines —
/// "-" when auth is off, mirroring the access log's key column. The
/// auth layer stamps [`crate::auth::AuthKey`] onto the request
/// extensions, so any handler that must say WHO can take it as an
/// optional `Extension`.
pub(crate) fn key_name(key: &Option<axum::Extension<crate::auth::AuthKey>>) -> &str {
    key.as_ref().map_or("-", |extension| extension.0.0.as_ref())
}

/// Pulls a named path parameter out of request parts by hand — a
/// route's params can't ride a handler's signature as an ordinary
/// extractor the way `MatchedPath` (which supports optional
/// extraction) does. Shared by the auth middleware's per-`context` grant
/// check and the access-log middleware's logged name, both of which
/// run ahead of routing proper and so must extract by hand from the
/// parts they hold. Goes through [`axum::extract::Path`] (the same
/// extractor [`AppPath`] wraps for handlers) rather than
/// `RawPathParams`, so a percent-encoded segment decodes here exactly
/// as it would in a handler — `RawPathParams` hands back the raw,
/// still-encoded bytes, which would compare unequal to a handler's
/// decoded value for a `context` name containing a percent-encoded
/// character.
pub(crate) async fn path_param(
    parts: &mut axum::http::request::Parts,
    name: &str,
) -> Option<String> {
    use axum::extract::FromRequestParts as _;
    // A `Vec` of pairs decodes every route's (typically one or two)
    // segments the same way a `HashMap` would, without paying for a
    // map allocation on every call just to look up a single key.
    axum::extract::Path::<Vec<(String, String)>>::from_request_parts(parts, &())
        .await
        .ok()
        .and_then(|axum::extract::Path(params)| {
            params
                .into_iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        })
}

/// axum's Json extractor with its rejections reshaped into the
/// [`ApiError`] body: a machine client parses ONE error shape on every
/// axis, malformed JSON included. The status codes stay axum's — 400
/// for broken syntax, 415 for the wrong media type, 422 for
/// well-formed JSON of the wrong type — only the body changes.
pub struct AppJson<T>(pub T);

impl<S, T> FromRequest<S> for AppJson<T>
where
    Json<T>: FromRequest<S, Rejection = JsonRejection>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(json_refusal(rejection)),
        }
    }
}

impl<T: serde::de::DeserializeOwned> AppJson<T> {
    pub(crate) fn from_bytes(body: &[u8]) -> Result<Self, Box<Response>> {
        match Json::<T>::from_bytes(body) {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(Box::new(json_refusal(rejection))),
        }
    }
}

fn json_refusal(rejection: JsonRejection) -> Response {
    coded(
        rejection.status(),
        ErrorCode::for_rejection(rejection.status()),
        rejection.body_text(),
        Instant::now(),
    )
}

/// axum's Bytes extractor with its rejection reshaped into the
/// [`ApiError`] body: the raw-body routes (import, and the
/// optional-body handlers) answer a body-cap breach in the same one
/// shape every other axis speaks, instead of axum's plain-text 413.
pub struct AppBytes(pub axum::body::Bytes);

impl<S> FromRequest<S> for AppBytes
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let awaits_continue = request
            .headers()
            .get(axum::http::header::EXPECT)
            .is_some_and(|expect| expect.as_bytes().eq_ignore_ascii_case(b"100-continue"));
        let declared = request.body().size_hint().lower();
        let request = request.with_limited_body();
        let admitted = request.body().size_hint().upper();
        if refused_before_its_body_is_invited(awaits_continue, declared, admitted) {
            return Err(coded(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::PayloadTooLarge,
                "Failed to buffer the request body: length limit exceeded",
                Instant::now(),
            ));
        }
        match axum::body::Bytes::from_request(request, state).await {
            Ok(bytes) => Ok(Self(bytes)),
            Err(rejection) => Err(coded(
                rejection.status(),
                ErrorCode::for_rejection(rejection.status()),
                rejection.body_text(),
                Instant::now(),
            )),
        }
    }
}

/// A client that sent `Expect: 100-continue` holds its body back until
/// it is invited or answered (RFC 9110 §10.1.1), so a 413 that comes
/// before the body is read spares it the upload. A client that sent no
/// `Expect` is already writing, and reads the 413 more reliably when
/// the server has taken the body up to the cap first.
fn refused_before_its_body_is_invited(
    awaits_continue: bool,
    declared: u64,
    admitted: Option<u64>,
) -> bool {
    awaits_continue && admitted.is_some_and(|admitted| declared > admitted)
}

/// axum's Query extractor with rejections reshaped into the
/// [`ApiError`] body, exactly as [`AppJson`] does for request bodies.
pub struct AppQuery<T>(pub T);

impl<S, T> axum::extract::FromRequestParts<S> for AppQuery<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match axum::extract::Query::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(coded(
                rejection.status(),
                ErrorCode::for_rejection(rejection.status()),
                rejection.body_text(),
                Instant::now(),
            )),
        }
    }
}

/// axum's Path extractor with rejections reshaped into the
/// [`ApiError`] body, exactly as [`AppQuery`] does. A percent-encoded
/// path segment that decodes to invalid UTF-8 is the one client-driven
/// Path rejection; without this wrapper it would answer axum's
/// plain-text 400 — the lone axis still off the shared error shape.
pub struct AppPath<T>(pub T);

impl<S, T> axum::extract::FromRequestParts<S> for AppPath<T>
where
    T: serde::de::DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(value)) => Ok(Self(value)),
            Err(rejection) => Err(coded(
                rejection.status(),
                ErrorCode::for_rejection(rejection.status()),
                rejection.body_text(),
                Instant::now(),
            )),
        }
    }
}

/// The `{id}` segment of every `/contexts/{id}/…` route: a `context`
/// id in the canonical text form ADR 0045 mints (lowercase hyphenated
/// UUID). Validated by parse plus exact round-trip, so an alternate
/// spelling of the same UUID (braced, uppercase, un-hyphenated —
/// all of which `uuid` parses) cannot address one `context` under
/// several path strings; anything else answers 400 in the shared
/// error shape, before any registry lookup. Group routes take
/// [`GroupIdPath`], the same rule for a `group` id.
pub struct ContextIdPath(pub String);

impl<S> axum::extract::FromRequestParts<S> for ContextIdPath
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let AppPath(id) = AppPath::<String>::from_request_parts(parts, state).await?;
        match invalid_context_id_path(&id, Instant::now()) {
            None => Ok(Self(id)),
            Some(refusal) => Err(refusal),
        }
    }
}

/// The 400 for a `/contexts/{id}` path segment that is not a context
/// id — [`ContextIdPath`]'s rejection, shared with `taguru router`,
/// which checks the decoded id before probing any shard with it.
/// `None` when it is one.
pub(crate) fn invalid_context_id_path(id: &str, started_at: Instant) -> Option<Response> {
    if crate::registry::is_context_id(id) {
        return None;
    }
    Some(coded(
        axum::http::StatusCode::BAD_REQUEST,
        ErrorCode::InvalidArgument,
        format!(
            "'{id}' is not a context id: paths take the id column of GET /contexts \
             (a lowercase hyphenated UUID), not the context's name"
        ),
        started_at,
    ))
}

/// The `{id}` segment of every `/groups/{id}/…` route (#995): a
/// `group` id, held to [`ContextIdPath`]'s canonical-UUID rule, so a
/// `group`'s name in the path answers 400 instead of a 404 that would
/// read as "no such group".
pub struct GroupIdPath(pub String);

impl<S> axum::extract::FromRequestParts<S> for GroupIdPath
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let AppPath(id) = AppPath::<String>::from_request_parts(parts, state).await?;
        match invalid_group_id("the path", &id, Instant::now()) {
            None => Ok(Self(id)),
            Some(refusal) => Err(refusal),
        }
    }
}

/// The 400 for a `group` id that is not the canonical UUID spelling —
/// in the path, or in `POST /groups`' `id` field. `None` when it is.
pub(crate) fn invalid_group_id(field: &str, id: &str, started_at: Instant) -> Option<Response> {
    if crate::groups::is_group_id(id) {
        return None;
    }
    Some(coded(
        axum::http::StatusCode::BAD_REQUEST,
        ErrorCode::InvalidArgument,
        format!(
            "{field}'s '{}' is not a group id: it takes the id column of GET /groups \
             (a lowercase hyphenated UUID), not the group's name",
            id.chars().take(MAX_CONTEXT_NAME_BYTES).collect::<String>()
        ),
        started_at,
    ))
}

/// The 400 for a body list (`context_ids`, `add_context_ids`, …) that
/// carries a value that is not a context id — the same canonical-UUID
/// test the path extractor applies, so a name in a member list is
/// refused by name, never half-resolved (#965). `None` when every
/// value passes. Checked before any lookup: the refusal must not
/// depend on what exists.
pub(crate) fn invalid_context_ids<'a>(
    field: &str,
    ids: impl IntoIterator<Item = &'a String>,
    started_at: Instant,
) -> Option<Response> {
    let value = ids
        .into_iter()
        .find(|id| !crate::registry::is_context_id(id))?;
    Some(coded(
        axum::http::StatusCode::BAD_REQUEST,
        ErrorCode::InvalidArgument,
        format!(
            "'{field}' value '{}' is not a context id: it takes the id column of GET /contexts \
             (a lowercase hyphenated UUID), not the context's name",
            value
                .chars()
                .take(MAX_CONTEXT_NAME_BYTES)
                .collect::<String>()
        ),
        started_at,
    ))
}

/// [`invalid_context_ids`]' twin for the lists that name `groups` —
/// child `group_ids`, their add/remove deltas, and the cross-search
/// targets (#996): a name where an id belongs is refused by name, never
/// looked up. `None` when every value passes.
pub(crate) fn invalid_group_ids<'a>(
    field: &str,
    ids: impl IntoIterator<Item = &'a String>,
    started_at: Instant,
) -> Option<Response> {
    let value = ids.into_iter().find(|id| !crate::groups::is_group_id(id))?;
    Some(coded(
        axum::http::StatusCode::BAD_REQUEST,
        ErrorCode::InvalidArgument,
        format!(
            "'{field}' value '{}' is not a group id: it takes the id column of GET /groups \
             (a lowercase hyphenated UUID), not the group's name",
            value
                .chars()
                .take(MAX_CONTEXT_NAME_BYTES)
                .collect::<String>()
        ),
        started_at,
    ))
}

/// The router-wide 404: paths outside the API answer in the error
/// shape too, with a pointer at the self-describing endpoint.
pub async fn unknown_path(method: Method, uri: Uri) -> Response {
    error(
        ErrorCode::UnknownPath,
        format!("no route for {method} {uri}; GET /protocol lists the API"),
        Instant::now(),
    )
}

/// A known path hit with the wrong verb — same story, 405.
pub async fn method_not_allowed(method: Method, uri: Uri) -> Response {
    error(
        ErrorCode::MethodNotAllowed,
        format!("{method} is not supported on {uri}; GET /protocol lists the API"),
        Instant::now(),
    )
}

/// Whether each retrieval emits a `taguru::search` event line
/// (`TAGURU_LOG_SEARCHES=1`). Off by default ON PURPOSE: cues are the
/// user's memory content, and until now the log stream carried no
/// content at all — copying queries into the log pipeline is a data
/// decision the operator must make, not inherit. When on, the lines
/// feed keyword/phrase analysis downstream (what do clients actually
/// ask, and which cues come back empty) — aggregation belongs to the
/// log system, which is why there is no in-server top-K. A line
/// served from the retrieval cache carries an extra `cached=true`
/// field; the ask is just as real, the search path just didn't run.
/// A semantic-tier serve additionally carries `similarity` and
/// `matched` (the canonical query it was judged equivalent to) — the
/// two numbers threshold tuning reads.
fn search_log_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::env::env_bool("TAGURU_LOG_SEARCHES", false))
}

/// Replays a retrieval-cache hit's observable side effects: the same
/// `note_search` per target (usage counters and the searches family)
/// and the same passage-lane contributions the fresh path recorded
/// when it computed the entry. Metrics describe served responses; the
/// cache only changes how a response was computed, so a hit must not
/// read as a quiet server. The hit/miss split itself lives in its own
/// family (`taguru_retrieval_cache_total`), recorded at lookup.
fn replay_cached_search(state: &AppState, key: &RetrievalKey, found: &CachedRetrieval) {
    let op = key.op.search_op();
    for (target, empty) in key.targets.iter().zip(found.target_empty.iter()) {
        state.note_search(op, &target.id, *empty);
    }
    let [bm25_only, both_lanes, vector_only] = found.lane_hits;
    if bm25_only > 0 || both_lanes > 0 || vector_only > 0 {
        state
            .metrics()
            .record_passage_hit_counts(bm25_only, both_lanes, vector_only);
    }
}

/// The retrieval fill path's tail: serialize the payload exactly once,
/// file those bytes under `key` when one was minted, and serve them —
/// so a later hit is byte-identical to the fill that produced it
/// (round-tripping through `serde_json::Value` instead would widen
/// `f32` scores to `f64` and change the wire text). `target_empty`,
/// `lane_hits`, and the two log numbers are what a hit replays; see
/// [`replay_cached_search`]. `semantic` is the passage handlers'
/// equivalence-claim material — registered right beside the exact
/// store so a claim can never point at a fill that didn't happen.
#[allow(clippy::too_many_arguments)] // one call-shape per cached surface, not an API
fn cache_and_serve<T: Serialize>(
    state: &AppState,
    key: Option<RetrievalKey>,
    payload: &T,
    target_empty: Vec<bool>,
    lane_hits: [u64; 3],
    log_hits: usize,
    log_top_score: f32,
    semantic: Option<SemanticFill>,
    started_at: Instant,
) -> Response {
    let Ok(raw) = serde_json::value::to_raw_value(payload) else {
        // Unreachable today (issue #623 finding 4): `to_raw_value` only
        // fails on a non-string map key (serde_json's
        // `MapKeySerializer::serialize_*`), and none of the seven
        // payload types this function ever serializes
        // (`MatchPage`/`CrossMatchPage`/`CommunityPage`/`PassagePage`/
        // `CrossPassagePage` and their transitive fields) contain a map
        // at all. A non-finite float is NOT a failure mode here —
        // serde_json writes one as `null` in value position instead of
        // erroring; only a non-string MAP KEY errors. `error!`, not
        // `warn!`: this would mean a payload type gained a field this
        // comment's premise no longer covers — a bug surfacing at
        // runtime, the same class `panic_response` logs this loudly for,
        // not one of the foreseen degraded states `warn!` is for
        // elsewhere in this file. No `record_error` counter: unlike
        // `panic_response`, this path still answers 200 (uncached, not
        // 500), so `ErrorKind` — documented as classifying "why a
        // request answered 500" — would not fit.
        tracing::error!(
            "cache_and_serve: payload failed to serialize as a raw JSON \
             value; serving it uncached instead of failing the response"
        );
        return ok(payload, started_at);
    };
    let raw: Arc<serde_json::value::RawValue> = raw.into();
    if let Some(key) = key {
        if let Some(fill) = semantic {
            state.semantic_register(&key, fill);
        }
        state.retrieval_store(
            key,
            CachedRetrieval {
                payload: Arc::clone(&raw),
                target_empty: target_empty.into(),
                lane_hits,
                log_hits,
                log_top_score,
            },
        );
    }
    ok(raw.as_ref(), started_at)
}

fn access_error(
    state: &AppState,
    failure: AccessError,
    name: &str,
    started_at: Instant,
) -> Response {
    access_error_noted(state, failure, name, "", started_at)
}

/// [`access_error`] with a leading `note` — the one place the five
/// `AccessError` arms map to statuses and metrics, so the per-batch
/// import path (which prefixes each refusal with which batch failed)
/// shares them instead of hand-copying the mapping. `note` is empty
/// for every ordinary caller.
fn access_error_noted(
    state: &AppState,
    failure: AccessError,
    name: &str,
    note: &str,
    started_at: Instant,
) -> Response {
    match failure {
        AccessError::NotFound => error(
            ErrorCode::NoContext,
            format!("{note}context '{name}' not found"),
            started_at,
        ),
        AccessError::Load(message) => {
            state.metrics().record_error(ErrorKind::Load);
            error(ErrorCode::Internal, format!("{note}{message}"), started_at)
        }
        AccessError::Unpersisted(message) => {
            state.metrics().record_error(ErrorKind::WalRefused);
            error(
                ErrorCode::Internal,
                format!("{note}write not persisted (nothing was applied): {message}"),
                started_at,
            )
        }
        AccessError::DeadlineExceeded => error(
            ErrorCode::Timeout,
            format!(
                "{note}request exceeded its budget; narrow the query \
                 (TAGURU_REQUEST_TIMEOUT_SECS tunes this)"
            ),
            started_at,
        ),
        // No error-kind counter here: a refusal at the declared
        // ceiling is the policy working, not the server failing —
        // the gate that produced this already counted it on
        // `taguru_storage_quota_refusals_total`.
        AccessError::QuotaExceeded(message) => error(
            ErrorCode::StorageFull,
            format!("{note}{message}"),
            started_at,
        ),
    }
}

/// The capacity/conflict split every batch write reports on a partial
/// failure, plus the write-counter bump for whatever landed before it —
/// shared by `add_associations`, `add_aliases`, and `remove_aliases`.
/// `describe` renders the applied count and the library's own message
/// into each caller's phrasing.
fn partial_write_error(
    state: &AppState,
    name: &str,
    partial: PartialWrite,
    started_at: Instant,
    describe: impl FnOnce(usize, String) -> String,
) -> Response {
    if partial.applied > 0 {
        state.note_write(name);
    }
    let code = if partial.full {
        ErrorCode::StorageFull
    } else {
        ErrorCode::Conflict
    };
    error(code, describe(partial.applied, partial.message), started_at)
}

/// Cap applied to recall/query matches when the request names no limit:
/// a hub concept must not flood an LLM client's prompt by default.
pub(crate) const DEFAULT_MATCH_LIMIT: usize = 100;

/// The hard ceiling every per-request result limit is clamped to,
/// whatever the request asks for — result sizing is a server
/// protection, not a client entitlement.
pub(crate) const MAX_MATCH_LIMIT: usize = 1000;

/// Hop ceiling for explore, applied even when `max_depth` is omitted:
/// the walk's cost is bounded by depth, so the depth is what the
/// server caps. Ten hops of association-following covers any sane
/// retrieval; audits that truly need the whole component use
/// unreachable_from.
const MAX_EXPLORE_DEPTH: usize = 10;

/// Result cap for paths, tighter than [`MAX_MATCH_LIMIT`]: each trail
/// is a whole chain of associations with full attributions — up to
/// [`MAX_EXPLORE_DEPTH`] of them — so a page of trails weighs an order
/// of magnitude more than a page of single matches.
const MAX_PATHS_LIMIT: usize = 100;

/// Per-request association batch cap — one document's facts arrive as
/// one request; anything past this is asked to split. (`pub(crate)`:
/// the offline import chunks its applies at the same size.)
pub(crate) const MAX_ASSOCIATIONS_PER_REQUEST: usize = 10_000;

/// Per-request cap on list-shaped read inputs: origins, query terms,
/// source lists. The per-item work happens under the `context`'s lock,
/// and for `lookup_passages` the response body scales with the list
/// too — the output-side clamps cannot bound what the request itself
/// carries, so the input is refused up front like an oversized
/// association batch. Matches [`MAX_MATCH_LIMIT`], the largest page
/// any read endpoint serves, so a paged bulk workflow
/// (list_sources → lookup_passages) fits exactly (issue #622 finding 7:
/// a compiler-linked equality, not just matching literals).
/// (`pub(crate)`: `taguru communities` chunks its lookups by it.)
pub(crate) const MAX_INPUT_ITEMS: usize = MAX_MATCH_LIMIT;

/// Refuses a list-shaped input field longer than [`MAX_INPUT_ITEMS`],
/// before any lock is taken. `None` means the length is fine.
pub(crate) fn overlong(field: &str, len: usize, started_at: Instant) -> Option<Response> {
    (len > MAX_INPUT_ITEMS).then(|| {
        error(
            ErrorCode::OverLimit,
            format!(
                "{field} carries {len} items, past the per-request limit of \
                 {MAX_INPUT_ITEMS}; split the request"
            ),
            started_at,
        )
    })
}

/// Per-op weight ceiling (absolute value). Weights accumulate on an
/// edge across writes and floats saturate: two f64::MAX writes made an
/// edge +Infinity, and a later retract minted Inf − Inf = NaN — an
/// unreadable, unresettable fact. At ±1e6 per op, saturating would
/// take ~1.8e302 acknowledged writes. (`pub(crate)`: the offline
/// import enforces the same caps, file lines instead of requests.)
pub(crate) const MAX_ASSOCIATION_WEIGHT: f64 = 1e6;

/// Byte cap on every name-shaped write: subject/label/object, source
/// ids, aliases. Names are entry keys, not documents — the graph
/// interns every distinct spelling forever, and the top-concepts
/// snapshot carries them into every directory listing (one 4 MB
/// subject made every GET /contexts response 4 MB, resident outside
/// the cache budget).
pub(crate) const MAX_NAME_BYTES: usize = 1024;

/// Byte cap on a `context` display name. File stems are server-minted
/// ids now (#964, ADR 0045), so the old 3×-percent-encoding filesystem
/// bound no longer applies — the cap survives because the name rides
/// in every directory row, group projection, and grant allow-list.
pub(crate) const MAX_CONTEXT_NAME_BYTES: usize = 64;

/// Byte cap on a `context` description — it too rides in every
/// directory listing.
pub(crate) const MAX_DESCRIPTION_BYTES: usize = 4096;

/// Byte cap on one doc2query question — a search phrase, not a
/// document; anything longer is misuse of the field.
pub(crate) const MAX_QUESTION_BYTES: usize = 512;

/// How many stored questions one paragraph may carry (shared with
/// `taguru extract --questions`, whose N cannot exceed it). Each
/// question is an embedded row spending the vector-limit budget;
/// past a handful they stop adding recall and start crowding it out.
pub(crate) const MAX_QUESTIONS_PER_PARAGRAPH: usize = 8;

/// Byte cap on one section label — a heading, not a document; same
/// bound as a question since both are short strings riding a
/// paragraph index. Unlike questions, sections are never embedded, so
/// there is no per-paragraph cap to match `MAX_QUESTIONS_PER_PARAGRAPH`.
pub(crate) const MAX_SECTION_BYTES: usize = 512;

/// Byte cap on one annotation's body (#1208): a reader's note on a
/// paragraph, never a second copy of the document.
pub(crate) const MAX_ANNOTATION_BYTES: usize = 4096;

/// How many annotations one hit, citation, or looked-up source carries
/// (#1208), newest first; the rest are counted, and `list_annotations`
/// returns them all.
pub(crate) const MAX_ANNOTATIONS_SHOWN: usize = 10;

/// Byte cap on a locator's `kind` (ADR 0007 §7.1) — an open but short
/// tag like `"page"`/`"slide"`/`"sheet"`, never a document.
pub(crate) const MAX_LOCATOR_KIND_BYTES: usize = 64;

/// Byte cap on a locator's `value` — same bound as a section label,
/// since both are short strings riding a paragraph index (`"12"`,
/// `"A1:C4"`).
pub(crate) const MAX_LOCATOR_VALUE_BYTES: usize = 512;

/// Byte cap on one source tag (#167) — a label a filter selects on,
/// not a description; anything longer is misuse of the field.
pub(crate) const MAX_TAG_BYTES: usize = 128;

/// How many tags one source may carry, and how many one search filter
/// may name — tags are resident metadata riding every list_sources
/// page and every filter's eligibility pass, so both sides share one
/// small bound.
pub(crate) const MAX_TAGS_PER_SOURCE: usize = 32;

/// Per-request cap on the number of passage sources one store may
/// carry. Each source is a whole document tokenized and folded into the
/// resident index under the `context`'s lock — heavier per item than an
/// association, so a tenth of [`MAX_ASSOCIATIONS_PER_REQUEST`] (issue
/// #622 finding 7: a compiler-linked ratio, not just a matching
/// literal). The body cap bounds the request's total bytes; this
/// bounds how many documents do that per-item work in a single
/// lock-hold, the same reason an association batch is refused up
/// front. (The offline import calls the registry's `store_passages`
/// directly and is not bound by this.)
pub(crate) const MAX_PASSAGES_PER_REQUEST: usize = MAX_ASSOCIATIONS_PER_REQUEST / 10;

/// The optional-body contract of create and audit: an ABSENT body
/// means defaults, but a PRESENT body must parse as JSON — whatever
/// the Content-Type header says. `Option<Json<T>>` answered a
/// missing or mismatched header with `None` even when a body was
/// present, so a client that forgot the header (Python's
/// `requests.put(url, data=...)` territory) had its whole payload
/// silently replaced by defaults, under a 200.
pub(crate) fn optional_body<T: Default + serde::de::DeserializeOwned>(
    body: &axum::body::Bytes,
    started_at: Instant,
) -> Result<T, Box<Response>> {
    if body.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(body).map_err(|parse| {
        Box::new(error(
            ErrorCode::MalformedRequest,
            format!("the request body is not valid JSON: {parse}"),
            started_at,
        ))
    })
}

/// The one gate every persisted name goes through: `Some(400)` when
/// `value` runs over `cap`, with `what` naming the offender precisely
/// enough to fix the request. The value itself is never echoed — it
/// is the oversized thing.
fn oversized(what: &str, value: &str, cap: usize, started_at: Instant) -> Option<Response> {
    (value.len() > cap).then(|| {
        error(
            ErrorCode::InvalidArgument,
            format!(
                "{what} is {} bytes, over the {cap}-byte cap; nothing was applied",
                value.len()
            ),
            started_at,
        )
    })
}

/// Companion to `oversized`, at the other end of the range: `Some(400)`
/// when `value` is empty. An empty subject/label/object is not a
/// degenerate name, it is no name — silently interning it would seed
/// the graph with an unaddressable concept that every future listing
/// and export carries but no query can usefully name.
fn empty(what: &str, value: &str, started_at: Instant) -> Option<Response> {
    value.is_empty().then(|| {
        error(
            ErrorCode::InvalidArgument,
            format!("{what} must not be empty; nothing was applied"),
            started_at,
        )
    })
}

/// A request key 0.10.0 renamed: the struct field that catches it.
/// Presence is the whole signal, so the value is never parsed — a
/// wrong-typed old value must not turn into a type error that hides
/// the rename — and an explicit `null` counts as present: an
/// `Option` would read `"contexts": null` as absent and let the old
/// key through. Every field of this type needs `#[serde(default)]`
/// (field or container), which is what absence reads as.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RenamedField(bool);

impl RenamedField {
    /// Whether the request carried the key, whatever its value.
    pub(crate) fn is_present(self) -> bool {
        self.0
    }
}

impl<'de> Deserialize<'de> for RenamedField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|_| Self(true))
    }
}

/// Refuses a request that still carries a key 0.10.0 renamed (#958's
/// id cutover), naming its replacement — the precedent is the
/// associations walk's `source` refusal (#1039). The structs behind
/// these routes default every field, so an old caller's key would
/// otherwise be dropped without a word: a membership write that does
/// nothing, or a search against a different target, under a 200.
/// `renamed` lists `(caught value, old key, replacement)` — the
/// replacement as the message names it, quoted (`"'add_context_ids'"`,
/// or two keys for an old field with no single successor); the first
/// old key present refuses, and nothing has been applied by then.
pub(crate) fn renamed_field_refusal(
    renamed: &[(&RenamedField, &str, &str)],
    started_at: Instant,
) -> Option<Response> {
    let (_, old, new) = renamed.iter().find(|(caught, _, _)| caught.is_present())?;
    Some(error(
        ErrorCode::InvalidArgument,
        format!(
            "'{old}' is no longer read: send {new} instead (0.10.0 renamed these fields \
             when they began taking ids — the id column of GET /contexts or GET /groups — \
             never names); nothing was applied"
        ),
        started_at,
    ))
}

/// The cross-`context` verbs' (`/recall`, `/query`, `/sources/search`)
/// pre-0.10.0 target keys, which held names. Unlike their successors
/// they are not required, so a request still sending `contexts` beside
/// the new `group_ids` would search the groups alone under a 200 — the
/// silent narrowing [`renamed_field_refusal`] exists to stop. Shared by
/// the server's handlers and the router's, which re-serializes the
/// request (dropping these keys) before any shard could refuse them.
pub(crate) fn cross_target_rename_refusal(
    contexts: &RenamedField,
    groups: &RenamedField,
    started_at: Instant,
) -> Option<Response> {
    renamed_field_refusal(
        &[
            (contexts, "contexts", "'context_ids'"),
            (groups, "groups", "'group_ids'"),
        ],
        started_at,
    )
}

/// The one clamp every numeric cap in this file goes through: an
/// omitted value takes the default, and nothing exceeds the ceiling.
/// `?limit=0` is left alone here — a search endpoint's `0` is a
/// legitimate "just tell me `total`" query, not a page request. Keyset
/// listings want a floor instead; see [`clamp_page`].
pub(crate) fn clamp(value: Option<usize>, default: usize, ceiling: usize) -> usize {
    value.unwrap_or(default).min(ceiling)
}

/// [`clamp`] with a floor of one, for every `KeysetQuery`-driven
/// listing (`GET /contexts`, `/groups`, `/contexts/{id}/labels`,
/// `/sources`, `/aliases`). Those endpoints define "no more pages" as
/// an empty response, a contract the SDKs' `iter` helpers rely on
/// (`AsyncIterator`/`Iterator` loops that stop the first time a page
/// comes back empty) — so a page SIZE of zero must never look like the
/// end of the collection. `directory_page`/`group_page`'s own paging
/// loop only guarantees a non-empty page for a non-zero `limit`; the
/// floor belongs here, before that promise is asked to keep.
pub(crate) fn clamp_page(value: Option<usize>, default: usize, ceiling: usize) -> usize {
    clamp(value, default, ceiling).max(1)
}

fn deserialize_unit_floor<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f32>, D::Error> {
    let floor = Option::<f64>::deserialize(deserializer)?;
    Ok(floor.map(|floor| floor.clamp(0.0, 1.0) as f32))
}

/// A bounded set of matches. `total` is the full match count before the
/// limit was applied, so a client can see that it is looking at a
/// truncated view and narrow the query (or raise the limit).
#[derive(Serialize, Deserialize)]
pub struct MatchPage {
    pub total: usize,
    pub matches: Vec<AssociationOut>,
    /// The execution plan (#151) — recall/query fill it; the other
    /// `MatchPage` producers leave it off the wire entirely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<MatchPlan>,
}

/// The response-level execution plan of a graph search: the `contexts`
/// actually consulted, in effective order. For the cross variants that
/// is the RESOLVED target list — groups expanded, the key's grants
/// applied — which the tagged matches alone cannot reconstruct when a
/// target came up empty. It exposes nothing a caller cannot already
/// see: the list is exactly the grant-filtered slice `GET /groups`
/// shows. Graph searches have no lanes; the passage search's richer
/// plan lives in [`sources::SearchPlan`].
#[derive(Serialize, Deserialize)]
pub struct MatchPlan {
    /// The searched `context` ids, in effective order (#965).
    pub context_ids: Vec<String>,
}

/// One cross-`context` result: the per-`context` wire shape, tagged with
/// the `context` it came from — the tag is what makes the result
/// actionable, since every follow-up (citations, lookups, activate)
/// is a per-`context` call. The tag is the id (#965: what every
/// follow-up path takes) beside the display name (what a reader
/// recognizes).
#[derive(Serialize, Deserialize)]
pub struct CrossMatch<T> {
    pub context_id: String,
    pub context_name: String,
    #[serde(flatten)]
    pub inner: T,
}

/// [`MatchPage`], cross-`context`: same `total`-above-count truncation
/// contract, every match tagged.
#[derive(Serialize, Deserialize)]
pub struct CrossMatchPage {
    pub total: usize,
    pub matches: Vec<CrossMatch<AssociationOut>>,
    /// See [`MatchPlan`]. `Option` so the router tolerates a shard
    /// one release behind; the handlers always fill it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<MatchPlan>,
}

/// A match page's resume point: the rank key of the last item on the
/// previous page. `(subject, label, object)` alone already uniquely
/// identifies an edge within one `context` (the `edge_ids` bijection),
/// so `weight` plus that triple is a total order with no possible tie
/// — a client can always build the next `after` from the last match it
/// received. (`Serialize` is for the retrieval cache's key, where the
/// cursor is a result-affecting parameter like any other.)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchCursor {
    pub weight: f64,
    pub subject: String,
    pub label: String,
    pub object: String,
}

/// The total order every match page sorts by: strongest |weight| first
/// (the same magnitude-ranks philosophy as activate), ties broken
/// lexicographically on `(subject, label, object)` — deliberately NOT
/// insertion order, since a cursor can only resume a client-visible
/// order.
fn rank(a: (f64, &str, &str, &str), b: (f64, &str, &str, &str)) -> std::cmp::Ordering {
    b.0.abs()
        .total_cmp(&a.0.abs())
        .then_with(|| a.1.cmp(b.1))
        .then_with(|| a.2.cmp(b.2))
        .then_with(|| a.3.cmp(b.3))
}

/// Bounds a match list to one page: past `after` when given, ranked by
/// [`rank`], cut at the limit. Returns the raw library `Association`s,
/// not yet resolved to their wire shape — callers still need to run
/// them through `resolve_markers`/`association_out`, and `page` itself
/// has no `context` name to resolve against.
fn page(
    matches: Vec<Association>,
    limit: Option<usize>,
    after: Option<&MatchCursor>,
) -> (usize, Vec<Association>) {
    page_by(matches, limit, after, |association| {
        (
            association.weight,
            association.subject.as_str(),
            association.label.as_str(),
            association.object.as_str(),
        )
    })
}

/// [`page`]'s bound over any match shape, the rank key read through an
/// accessor — the cross-`context` pages carry `(context, association)`
/// pairs rather than bare associations. `total` is captured before the
/// cursor filter and the truncate: it names the query's whole result
/// set, not what remains past `after`, so it stays constant across
/// every page (the same convention `labels`/`ContextPage` use).
fn page_by<T>(
    mut matches: Vec<T>,
    limit: Option<usize>,
    after: Option<&MatchCursor>,
    key: impl Fn(&T) -> (f64, &str, &str, &str),
) -> (usize, Vec<T>) {
    let total = matches.len();
    let limit = clamp(limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT);
    if let Some(cursor) = after {
        let seat = (
            cursor.weight,
            cursor.subject.as_str(),
            cursor.label.as_str(),
            cursor.object.as_str(),
        );
        matches.retain(|item| {
            let k = key(item);
            // The cursor names an edge by identity — `weight` only
            // ranks it, and a concurrent `associate` call can re-average
            // that weight between pages. Comparing on the current
            // weight alone would then be able to rank this exact edge
            // as still ahead of the cursor it itself produced, handing
            // it back a second time. The triple alone already uniquely
            // identifies an edge (the `edge_ids` bijection this
            // module's docs describe), so that exact edge is always
            // excluded regardless of what its weight now reads.
            if (k.1, k.2, k.3) == (seat.1, seat.2, seat.3) {
                return false;
            }
            rank(k, seat) == std::cmp::Ordering::Greater
        });
    }
    matches.sort_by(|a, b| rank(key(a), key(b)));
    matches.truncate(limit);
    (total, matches)
}

/// [`explore`]'s resume point: `Context::explore` already produces a
/// full deterministic order via `(distance, edge_id)`, but `edge_id` is
/// internal and never reaches the client — `(subject, label, object)`
/// (the same externally-visible triple [`MatchCursor`] uses) stands in
/// for it. `distance` stays in the key even though the triple alone
/// already disambiguates the row: dropping it would let "ranks after
/// the cursor" compare across distance bands incorrectly.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExploreCursor {
    pub distance: usize,
    pub subject: String,
    pub label: String,
    pub object: String,
}

/// [`ExploreCursor`]'s rank key for one [`Recollection`]: nearest hop
/// first, ties broken lexicographically on `(subject, label, object)`
/// — `path` needs no part in it, since `Context::explore`'s
/// first-write-wins `reached.entry(edge_id)` already guarantees exactly
/// one `Recollection` per `(subject, label, object)`.
fn explore_rank(recollection: &Recollection) -> (usize, &str, &str, &str) {
    let association = &recollection.association;
    (
        recollection.distance,
        association.subject.as_str(),
        association.label.as_str(),
        association.object.as_str(),
    )
}

/// [`page`], for `Context::explore`'s output: same cursor-then-cut
/// contract, ranked by [`explore_rank`] instead of [`rank`]. The
/// re-sort is NOT optional — `Context::explore` orders by
/// `(distance, edge_id)`, and `edge_id` tracks roughly insertion order,
/// not the lexicographic order the cursor resumes, so a same-distance
/// tie's insertion order commonly differs from `explore_rank`'s.
fn explore_page(
    mut matches: Vec<Recollection>,
    after: Option<&ExploreCursor>,
    limit: Option<usize>,
) -> (usize, Vec<Recollection>) {
    let total = matches.len();
    if let Some(cursor) = after {
        let seat = (
            cursor.distance,
            cursor.subject.as_str(),
            cursor.label.as_str(),
            cursor.object.as_str(),
        );
        matches.retain(|recollection| {
            let k = explore_rank(recollection);
            // The cursor names a row by identity — `distance` only ranks
            // it, and it's recomputed by a fresh BFS on every call, so a
            // concurrent structural change (e.g. retracting a bridging
            // edge) can change the distance this same edge gets between
            // pages. Comparing on the current distance alone would then
            // be able to rank this exact edge as still ahead of the
            // cursor it itself produced, handing it back a second time —
            // the same hazard page_by guards against for weight.
            if (k.1, k.2, k.3) == (seat.1, seat.2, seat.3) {
                return false;
            }
            k > seat
        });
    }
    matches.sort_by(|a, b| explore_rank(a).cmp(&explore_rank(b)));
    matches.truncate(clamp(limit, DEFAULT_MATCH_LIMIT, MAX_MATCH_LIMIT));
    (total, matches)
}

/// One [`bounded_parallel_map`] job's panic, caught rather than left
/// to unwind into `CatchPanicLayer`'s anonymous 500 (issue #620): the
/// index it broke at, so a caller can name the target it belongs to.
/// `payload` is the recovered panic text — kept for this module's own
/// tests to assert on, but never logged by [`cross_job_panic`] itself
/// (it can carry arbitrary caller-controlled text; Rust's own default
/// panic hook already puts it on stderr ahead of `catch_unwind`
/// catching it). `index` is always the SMALLEST panicking index —
/// [`bounded_parallel_map`] drains every job before reporting one, so
/// this matches the "first failure in target-list order" contract its
/// callers already document for the ordinary error case.
#[derive(Debug)]
struct PanickedJob {
    index: usize,
    #[allow(dead_code)] // asserted on by bounded_parallel_map's own tests only
    payload: String,
}

/// Runs `job` for every index in `0..count` on the blocking thread
/// pool, at most `permits` at once, and returns the results in index
/// order (not completion order) — so callers can zip them back against
/// whatever list `count` came from. Built for cross-`context` fan-out:
/// each `job` call is one `context`'s blocking read, and bounding
/// concurrency keeps a large `contexts`/`groups` list from opening one
/// blocking thread per target at once.
///
/// A panicking `job` is caught here, not left to unwind: every other
/// job still runs to completion (their results would otherwise be
/// discarded even though nothing was wrong with them), and the
/// [`PanickedJob`] this returns lets the caller name which target
/// broke instead of surfacing as `CatchPanicLayer`'s generic 500.
async fn bounded_parallel_map<R: Send + 'static>(
    count: usize,
    permits: usize,
    job: impl Fn(usize) -> R + Send + Sync + 'static,
) -> Result<Vec<R>, PanickedJob> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let permits = permits.clamp(1, count);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(permits));
    let job = Arc::new(job);
    let mut set = tokio::task::JoinSet::new();
    for index in 0..count {
        let permit = Arc::clone(&semaphore)
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        let job = Arc::clone(&job);
        set.spawn_blocking(move || {
            let _permit = permit;
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(index)))
                .map_err(panic_payload_message);
            (index, outcome)
        });
    }
    let mut slots: Vec<Option<Result<R, String>>> = (0..count).map(|_| None).collect();
    while let Some(outcome) = set.join_next().await {
        let (index, value) =
            outcome.expect("bounded_parallel_map job neither panicked nor was cancelled");
        slots[index] = Some(value);
    }
    let mut results = Vec::with_capacity(count);
    for (index, slot) in slots.into_iter().enumerate() {
        match slot.expect("every index was joined") {
            Ok(value) => results.push(value),
            Err(payload) => return Err(PanickedJob { index, payload }),
        }
    }
    Ok(results)
}

/// Turns a [`bounded_parallel_map`] job's caught [`PanickedJob`] into
/// the structured 500 every cross-`context` caller answers with — the
/// target the panic came from is named in the response body (never on
/// the span: ADR 0008 §8 forbids recording `context` names on any span,
/// not just the `error`-named field §7 forbids), and the recovered
/// panic payload is dropped rather than logged — it can carry
/// arbitrary caller-controlled text, including the forbidden data ADR
/// 0008 §8 lists. `PanickedJob.index` already pins the panic to a
/// specific job in `bounded_parallel_map`'s own unit tests; a fixed
/// `op`/`outcome` pair is all the span needs.
pub(crate) fn cross_job_panic(state: &AppState, name: &str, started_at: Instant) -> Response {
    tracing::error!(op = "cross_context_search", outcome = "job_panic");
    state.metrics().record_error(ErrorKind::Panic);
    error(
        ErrorCode::Internal,
        format!("context '{name}' search job panicked — see server logs"),
        started_at,
    )
}

/// Concurrency ceiling for [`bounded_parallel_map`]'s cross-`context` fan
/// out, `TAGURU_CROSS_SEARCH_CONCURRENCY`-overridable (default 4) —
/// read once and cached, the same `OnceLock` shape as
/// [`search_log_enabled`], since it governs a fan-out shape, not a
/// per-request value.
fn cross_search_concurrency() -> usize {
    static CONCURRENCY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CONCURRENCY.get_or_init(|| {
        let value = crate::env::env_number("TAGURU_CROSS_SEARCH_CONCURRENCY", 4);
        if value == 0 {
            tracing::warn!("TAGURU_CROSS_SEARCH_CONCURRENCY=0 would fan out no work; using 4");
            4
        } else {
            value
        }
    })
}

// Test-only deterministic fault injection for the "deadline expired
// exactly when a passage read's io::Error also surfaced" race several
// `search_passages`-callers' match guards must classify correctly
// (issue #620). Real wall-clock expiry landing in that exact window is
// not something a test can race reliably — mirrors `api::groups`'s own
// `expire_fingerprint_loop_after` for the same reason, but shared
// across every caller of `search_passages` rather than reimplemented
// per file.
#[cfg(test)]
thread_local! {
    static EXPIRE_DEADLINE_RACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Arms the fault: the next [`injected_deadline_race`] consult reports
/// expired regardless of `deadline`'s own real state, then clears
/// itself — one arm never leaks into an unrelated later test on a
/// reused thread.
#[cfg(test)]
pub(crate) fn expire_deadline_race() {
    EXPIRE_DEADLINE_RACE.with(|cell| cell.set(true));
}

#[cfg(test)]
pub(crate) fn injected_deadline_race() -> bool {
    EXPIRE_DEADLINE_RACE.with(|cell| cell.replace(false))
}

#[cfg(not(test))]
#[mutants::skip] // dead under cfg(test) — the test binary always compiles the OTHER arm above, so no test build ever reaches this body to tell "false" from a mutant
pub(crate) fn injected_deadline_race() -> bool {
    false
}

/// `Attribution`'s wire shape: everything the library exposes, plus the
/// section label and typed citation locator (ADR 0007 §7) the server
/// resolves from `paragraph` via `AppState::resolve_markers`. Each is
/// `null` when the attribution carries no paragraph locator, or when
/// the locator falls outside every section/locator marker the ingest
/// batch recorded for that source — never a fabricated value.
#[derive(Debug, Serialize, Deserialize)]
pub struct AttributionOut {
    /// The attributed source's id (the caller-chosen string, ADR 0054).
    pub source_id: String,
    /// This source's raw cumulative contribution, NOT averaged — divide
    /// by `count` for its per-assertion average. Contrast with the
    /// enclosing [`AssociationOut::weight`], which is averaged.
    pub weight: f64,
    pub count: u64,
    pub paragraph: Option<u32>,
    pub section: Option<String>,
    pub locator: Option<crate::passages::Locator>,
}

/// `Association`'s wire shape: identical, except its attributions carry
/// resolved section/locator markers (see [`AttributionOut`]).
#[derive(Debug, Serialize, Deserialize)]
pub struct AssociationOut {
    pub subject: String,
    pub label: String,
    pub object: String,
    /// The averaged weight per assertion (`sum / count`) — unlike
    /// [`AttributionOut::weight`], which is each source's raw sum.
    pub weight: f64,
    pub count: u64,
    pub attributions: Vec<AttributionOut>,
}

fn attribution_out(
    attribution: Attribution,
    markers: &HashMap<(String, u32), crate::registry::Markers>,
) -> AttributionOut {
    let found = attribution
        .paragraph
        .and_then(|paragraph| markers.get(&(attribution.source.clone(), paragraph)));
    let section = found.and_then(|found| found.section.clone());
    let locator = found.and_then(|found| found.locator.clone());
    AttributionOut {
        source_id: attribution.source,
        weight: attribution.weight,
        count: attribution.count,
        paragraph: attribution.paragraph,
        section,
        locator,
    }
}

fn association_out(
    association: Association,
    markers: &HashMap<(String, u32), crate::registry::Markers>,
) -> AssociationOut {
    AssociationOut {
        subject: association.subject,
        label: association.label,
        object: association.object,
        weight: association.weight,
        count: association.count,
        attributions: association
            .attributions
            .into_iter()
            .map(|attribution| attribution_out(attribution, markers))
            .collect(),
    }
}

/// `Recollection`'s wire shape: identical, with `association` reshaped
/// to carry resolved section/locator markers (see [`AssociationOut`]).
#[derive(Serialize)]
pub struct RecollectionOut {
    pub distance: usize,
    pub path: Vec<String>,
    pub association: AssociationOut,
}

fn recollection_out(
    recollection: Recollection,
    markers: &HashMap<(String, u32), crate::registry::Markers>,
) -> RecollectionOut {
    RecollectionOut {
        distance: recollection.distance,
        path: recollection.path,
        association: association_out(recollection.association, markers),
    }
}

/// `Activation`'s wire shape: identical, with `association` reshaped to
/// carry resolved section/locator markers (see [`AssociationOut`]).
#[derive(Serialize)]
pub struct ActivationOut {
    pub strength: f64,
    pub path: Vec<String>,
    pub association: AssociationOut,
}

fn activation_out(
    activation: Activation,
    markers: &HashMap<(String, u32), crate::registry::Markers>,
) -> ActivationOut {
    ActivationOut {
        strength: activation.strength,
        path: activation.path,
        association: association_out(activation.association, markers),
    }
}

/// Every `(source, paragraph)` locator across a batch of associations'
/// attributions — the key set for one `resolve_markers` call, so a
/// page of N matches loads the passage store once rather than once per
/// attribution. Attributions without a paragraph locator contribute
/// nothing; they can never resolve to a section or citation locator.
/// (Note: "locator" here is the `(source, paragraph)` sense already
/// used throughout this module, distinct from the typed citation
/// [`crate::passages::Locator`] `resolve_markers` resolves each key
/// to.)
fn locator_keys<'a>(
    associations: impl Iterator<Item = &'a Association> + 'a,
) -> impl Iterator<Item = (String, u32)> + 'a {
    associations.flat_map(|association| {
        association.attributions.iter().filter_map(|attribution| {
            attribution
                .paragraph
                .map(|paragraph| (attribution.source.clone(), paragraph))
        })
    })
}

/// Resolve section/locator markers for a page of associations and
/// convert each to its wire shape — the `resolve_markers` +
/// `locator_keys` + map sequence every association-returning endpoint
/// needs.
fn associations_out(state: &AppState, id: &str, matches: Vec<Association>) -> Vec<AssociationOut> {
    let markers = state.resolve_markers(id, locator_keys(matches.iter()));
    matches
        .into_iter()
        .map(|association| association_out(association, &markers))
        .collect()
}

/// Same as [`associations_out`], for recollections (explore's results).
fn recollections_out(
    state: &AppState,
    id: &str,
    matches: Vec<Recollection>,
) -> Vec<RecollectionOut> {
    let markers = state.resolve_markers(
        id,
        locator_keys(matches.iter().map(|recollection| &recollection.association)),
    );
    matches
        .into_iter()
        .map(|recollection| recollection_out(recollection, &markers))
        .collect()
}

/// [`associations_out`] for a cross-`context` page: section/locator
/// markers resolve against the `context` each match came from — one
/// `resolve_markers` call per distinct `context` on the page, not one
/// per match. A `context` whose page entries carry no paragraph locator
/// still gets called (every distinct `context` is registered in
/// `locators` up front), but `resolve_markers` short-circuits on the
/// resulting empty key set, so that call costs nothing.
fn cross_associations_out(
    state: &AppState,
    name_of_id: &BTreeMap<&str, &str>,
    page: Vec<(String, Association)>,
) -> Vec<CrossMatch<AssociationOut>> {
    let mut locators: BTreeMap<String, Vec<(String, u32)>> = BTreeMap::new();
    for (context, association) in &page {
        locators
            .entry(context.clone())
            .or_default()
            .extend(locator_keys(std::iter::once(association)));
    }
    let markers: BTreeMap<String, HashMap<(String, u32), crate::registry::Markers>> = locators
        .into_iter()
        .map(|(context_id, keys)| {
            let resolved = state.resolve_markers(&context_id, keys.into_iter());
            (context_id, resolved)
        })
        .collect();
    page.into_iter()
        .map(|(context_id, association)| {
            let inner = association_out(association, &markers[&context_id]);
            // A target deleted mid-response keeps its id and loses its
            // name — the aligned map is the response's own snapshot.
            let context_name = name_of_id
                .get(context_id.as_str())
                .map_or_else(|| context_id.clone(), |name| (*name).to_string());
            CrossMatch {
                context_id,
                context_name,
                inner,
            }
        })
        .collect()
}

/// `Trail`'s wire shape: identical, with each association reshaped to
/// carry resolved section/locator markers (see [`AssociationOut`]).
#[derive(Serialize)]
pub struct TrailOut {
    pub distance: usize,
    pub path: Vec<String>,
    pub strength: f64,
    pub associations: Vec<AssociationOut>,
}

/// Same as [`associations_out`], for trails (paths' results) — one
/// `resolve_markers` call across every association of every trail on
/// the page, not one per trail.
fn trails_out(state: &AppState, id: &str, matches: Vec<Trail>) -> Vec<TrailOut> {
    let markers = state.resolve_markers(
        id,
        locator_keys(matches.iter().flat_map(|trail| trail.associations.iter())),
    );
    matches
        .into_iter()
        .map(|trail| TrailOut {
            distance: trail.distance,
            path: trail.path,
            strength: trail.strength,
            associations: trail
                .associations
                .into_iter()
                .map(|association| association_out(association, &markers))
                .collect(),
        })
        .collect()
}

/// Same as [`associations_out`], for activations (activate's results).
fn activations_out(state: &AppState, id: &str, matches: Vec<Activation>) -> Vec<ActivationOut> {
    let markers = state.resolve_markers(
        id,
        locator_keys(matches.iter().map(|activation| &activation.association)),
    );
    matches
        .into_iter()
        .map(|activation| activation_out(activation, &markers))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use taguru::context::{MatchKind, Resolution};
    use taguru::deadline::Deadline;

    use crate::limits::HeavyOpsLimiter;
    use crate::metrics::ResolveTier;

    use super::coverage::*;
    use super::import::*;
    use super::recall::*;
    use super::resolve::*;

    /// Absent halves of the refresh response shape must OMIT their
    /// keys, never serialize as null: older clients of
    /// /embeddings/refresh keep the exact historical two-key body.
    #[test]
    fn refresh_shapes_omit_absent_keys_rather_than_nulling_them() {
        let legacy = serde_json::to_value(RefreshOutcome {
            embedded: 3,
            total: 9,
            glosses: None,
            passages: None,
        })
        .unwrap();
        assert_eq!(
            legacy,
            serde_json::json!({"embedded": 3, "total": 9}),
            "passage lane off = the historical shape, byte for byte"
        );

        let broken_down = serde_json::to_value(RefreshOutcome {
            embedded: 5,
            total: 12,
            glosses: Some(RefreshBreakdown {
                embedded: 2,
                total: 4,
                skipped_over_limit: None,
            }),
            passages: Some(RefreshBreakdown {
                embedded: 3,
                total: 8,
                skipped_over_limit: Some(1),
            }),
        })
        .unwrap();
        assert_eq!(
            broken_down["glosses"],
            serde_json::json!({"embedded": 2, "total": 4}),
            "a gloss breakdown never grows a skipped_over_limit key"
        );
        assert_eq!(broken_down["passages"]["skipped_over_limit"], 1);
    }

    #[test]
    fn protocol_trailer_names_the_model_and_the_refresh_owner() {
        // No provider means no semantic-tier paragraph, but the
        // version block (ADR 0005 §6) is unconditional.
        let bare = protocol_trailer(None, false);
        assert!(!bare.contains("Semantic entry is ON"));
        assert!(bare.contains("\"http_contract\""));
        let bare_auto = protocol_trailer(None, true);
        assert!(!bare_auto.contains("Semantic entry is ON"));

        let manual = protocol_trailer(Some("test-model"), false);
        assert!(manual.contains("`test-model`"));
        assert!(manual.contains("calling `refresh_embeddings`"));
        assert!(manual.contains("\"http_contract\""));

        let auto = protocol_trailer(Some("test-model"), true);
        assert!(auto.contains("auto-refreshes"));
    }

    /// The version block folded into the trailer (ADR 0005 §6) states
    /// exactly the same facts `GET /version` does — an MCP client
    /// learns them from `initialize` without a second connection.
    #[test]
    fn protocol_trailer_version_block_matches_version_facts() {
        let trailer = protocol_trailer(None, false);
        let fenced = trailer
            .split("```json\n")
            .nth(1)
            .and_then(|rest| rest.split("\n```").next())
            .expect("trailer carries a fenced json block");
        let parsed: serde_json::Value = serde_json::from_str(fenced).unwrap();
        assert_eq!(&parsed, version_facts());
    }

    #[test]
    fn only_a_body_still_held_back_and_over_the_cap_is_refused_before_it_is_invited() {
        assert!(refused_before_its_body_is_invited(true, 1001, Some(1000)));
        assert!(!refused_before_its_body_is_invited(true, 1000, Some(1000)));
        assert!(!refused_before_its_body_is_invited(true, 999, Some(1000)));
        assert!(!refused_before_its_body_is_invited(false, 1001, Some(1000)));
        assert!(!refused_before_its_body_is_invited(true, 1001, None));
    }

    /// A percent-encoded path segment that decodes to invalid UTF-8 is
    /// the one client-reachable `Path` rejection (`%ff` → the lone byte
    /// 0xFF). `AppPath` must answer it in the shared [`ApiError`] JSON
    /// shape — a 400 carrying `status: "error"` — not axum's bare
    /// `text/plain` "Invalid URL", which was the last off-shape axis.
    #[tokio::test]
    async fn apppath_reshapes_an_invalid_utf8_segment_into_the_api_error_body() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::get;
        use tower::util::ServiceExt;

        async fn echo(AppPath(name): AppPath<String>) -> String {
            name
        }
        let app = Router::new().route("/x/{name}", get(echo));

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/x/%ff")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error");
        assert_eq!(body["code"], ErrorCode::MalformedRequest.as_str());
        assert!(
            body["error"].is_string() && body["time"].is_number(),
            "{body}"
        );
    }

    /// The happy path is untouched: a well-formed segment still reaches
    /// the handler decoded, so wrapping every route in `AppPath` only
    /// changes the error axis, never a valid request.
    #[tokio::test]
    async fn apppath_passes_a_valid_segment_through_decoded() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::get;
        use tower::util::ServiceExt;

        async fn echo(AppPath(name): AppPath<String>) -> String {
            name
        }
        let app = Router::new().route("/x/{name}", get(echo));

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/x/hello%20world")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), "hello world");
    }

    /// `CatchPanicLayer::custom(panic_response)` is the exact wiring
    /// `routes()` uses in `main.rs` — exercised together, not
    /// `panic_response` in isolation, since the bug this guards
    /// against is the request vanishing from the metrics/access-log/
    /// trace middleware wrapping the router, not the response shape
    /// on its own.
    #[tokio::test]
    async fn a_panicking_handler_still_answers_with_the_shared_api_error_shape() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::get;
        use tower::util::ServiceExt;
        use tower_http::catch_panic::CatchPanicLayer;

        async fn boom() -> &'static str {
            panic!("kaboom")
        }

        let dir = std::env::temp_dir().join(format!(
            "taguru-api-panic-response-shape-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let app = Router::new().route("/boom", get(boom)).layer({
            let state = state.clone();
            CatchPanicLayer::custom(move |payload| panic_response(payload, &state))
        });

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/boom")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "error");
        assert_eq!(body["code"], ErrorCode::Internal.as_str());
        // The payload stays in the log: a client gets the fixed sentence.
        assert_eq!(body["error"], PANIC_RESPONSE_MESSAGE, "{body}");
        assert!(
            !body["error"].as_str().unwrap().contains("kaboom"),
            "{body}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real layer order (CatchPanicLayer inside metrics::track_http,
    /// exactly as main.rs's routes()/serve() wire it) must let a
    /// panic-induced 500 land in BOTH the RED metrics (by status code,
    /// via `track_http`, which never needed this fix) AND
    /// `taguru_errors_total{kind="panic"}` (via `record_error`, which
    /// `panic_response` used to skip entirely — see its doc comment).
    #[tokio::test]
    async fn a_panicking_handler_is_visible_in_both_the_red_metrics_and_the_error_counter() {
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::get;
        use tower::util::ServiceExt;
        use tower_http::catch_panic::CatchPanicLayer;

        async fn boom() -> &'static str {
            panic!("kaboom")
        }

        let dir = std::env::temp_dir().join(format!(
            "taguru-api-panic-metrics-visibility-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let app = Router::new()
            .route("/boom", get(boom))
            .layer({
                let state = state.clone();
                CatchPanicLayer::custom(move |payload| panic_response(payload, &state))
            })
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                crate::metrics::track_http,
            ))
            .with_state(state.clone());

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/boom")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let rendered = state.metrics().render_prometheus(&state.gauge_snapshot());
        assert!(
            rendered.contains(
                "taguru_http_requests_total{method=\"GET\",route=\"/boom\",status=\"500\"} 1"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("taguru_errors_total{kind=\"panic\"} 1"),
            "{rendered}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn assoc(object: &str, weight: f64) -> Association {
        Association {
            subject: "s".to_string(),
            label: "l".to_string(),
            object: object.to_string(),
            weight,
            count: 1,
            attributions: Vec::new(),
        }
    }

    #[test]
    fn resolve_tier_classification_reads_the_served_payload() {
        let candidate = |score: f64, tier: &'static str| TieredResolution {
            name: "n".to_string(),
            score,
            tier: tier.to_string(),
            kind: None,
            gloss: None,
            types: None,
        };

        assert_eq!(resolve_tier_of(&[]), ResolveTier::Miss);
        // Any semantic candidate marks the whole answer semantic, even
        // behind weak lexical ones (lexical always keeps the front).
        assert_eq!(
            resolve_tier_of(&[candidate(0.2, "lexical"), candidate(0.55, "semantic")]),
            ResolveTier::Semantic
        );
        assert_eq!(
            resolve_tier_of(&[candidate(0.9, "lexical"), candidate(0.2, "lexical")]),
            ResolveTier::Lexical
        );
        // The confidence boundary itself counts as confident.
        assert_eq!(
            resolve_tier_of(&[candidate(LEXICAL_CONFIDENCE, "lexical")]),
            ResolveTier::Lexical
        );
        assert_eq!(
            resolve_tier_of(&[candidate(0.11, "lexical")]),
            ResolveTier::WeakLexical
        );
    }

    #[test]
    fn trim_to_limit_spends_overflow_on_the_lexical_tail_never_the_semantic_one() {
        let candidate = |name: &str, tier: &'static str| TieredResolution {
            name: name.to_string(),
            score: 0.2,
            tier: tier.to_string(),
            kind: None,
            gloss: None,
            types: None,
        };
        let names = |served: &[TieredResolution]| -> Vec<String> {
            served.iter().map(|c| c.name.clone()).collect()
        };

        // Overflow comes out of the weak lexical tail; the semantic
        // candidates the fallback earned all survive.
        let served = vec![
            candidate("l1", "lexical"),
            candidate("l2", "lexical"),
            candidate("l3", "lexical"),
            candidate("s1", "semantic"),
            candidate("s2", "semantic"),
        ];
        assert_eq!(names(&trim_to_limit(served, 3)), vec!["l1", "s1", "s2"]);

        // A limit under the semantic tier itself: the lexical segment
        // goes first, then semantic trims from its own (best-first)
        // tail.
        let served = vec![
            candidate("l1", "lexical"),
            candidate("s1", "semantic"),
            candidate("s2", "semantic"),
            candidate("s3", "semantic"),
        ];
        assert_eq!(names(&trim_to_limit(served, 2)), vec!["s1", "s2"]);

        // Under the limit nothing moves.
        let served = vec![candidate("l1", "lexical"), candidate("s1", "semantic")];
        assert_eq!(names(&trim_to_limit(served, 2)), vec!["l1", "s1"]);
    }

    #[test]
    fn clamp_fills_the_default_and_never_exceeds_the_ceiling() {
        assert_eq!(clamp(None, 100, 1000), 100);
        assert_eq!(clamp(Some(5), 100, 1000), 5);
        assert_eq!(clamp(Some(1_000_000_000), 100, 1000), 1000);
        // explore's exact case: an UNBOUNDED default is itself capped.
        assert_eq!(clamp(None, usize::MAX, 10), 10);
        // A search endpoint's `?limit=0` is a legitimate "total only"
        // query — plain `clamp` must let it through unfloored.
        assert_eq!(clamp(Some(0), 100, 1000), 0);
    }

    #[test]
    fn clamp_page_floors_an_explicit_zero_to_one_but_otherwise_matches_clamp() {
        assert_eq!(clamp_page(Some(0), 100, 1000), 1, "0 must not read as EOF");
        assert_eq!(
            clamp_page(None, 100, 1000),
            100,
            "omitted still takes the default"
        );
        assert_eq!(clamp_page(Some(5), 100, 1000), 5);
        assert_eq!(
            clamp_page(Some(1_000_000_000), 100, 1000),
            1000,
            "ceiling still applies"
        );
    }

    #[test]
    fn page_clamps_an_explicit_limit_to_the_hard_ceiling() {
        let matches: Vec<Association> = (0..MAX_MATCH_LIMIT + 5)
            .map(|i| assoc(&format!("o{i}"), 1.0))
            .collect();
        let (total, matches) = page(matches, Some(1_000_000_000), None);
        assert_eq!(total, MAX_MATCH_LIMIT + 5);
        assert_eq!(matches.len(), MAX_MATCH_LIMIT);
    }

    #[test]
    fn page_orders_by_magnitude_then_lexicographic_tiebreak_never_insertion_order() {
        // Equal |weight|: (subject, label, object) breaks the tie, not
        // the order matches arrived in — insertion here is c, a, b.
        let matches = vec![assoc("c", 2.0), assoc("a", 2.0), assoc("b", 2.0)];
        let (total, ranked) = page(matches, Some(3), None);
        assert_eq!(total, 3);
        let objects: Vec<&str> = ranked.iter().map(|m| m.object.as_str()).collect();
        assert_eq!(objects, vec!["a", "b", "c"]);

        // Past the limit, magnitude ranks first — the negative fact is
        // the strongest knowledge — and total still reports the
        // untruncated count.
        let matches = vec![assoc("a", 1.0), assoc("b", -3.0), assoc("c", 2.0)];
        let (total, truncated) = page(matches, Some(2), None);
        assert_eq!(total, 3);
        let objects: Vec<&str> = truncated.iter().map(|m| m.object.as_str()).collect();
        assert_eq!(objects, vec!["b", "c"]);
    }

    #[test]
    fn page_resumes_past_a_cursor_and_keeps_total_constant() {
        let matches = vec![
            assoc("a", 3.0),
            assoc("b", 2.0),
            assoc("c", 1.0),
            assoc("d", 1.0),
        ];
        let (total, first) = page(matches.clone(), Some(2), None);
        assert_eq!(total, 4);
        let objects: Vec<&str> = first.iter().map(|m| m.object.as_str()).collect();
        assert_eq!(objects, vec!["a", "b"]);

        let last = first.last().unwrap();
        let cursor = MatchCursor {
            weight: last.weight,
            subject: last.subject.clone(),
            label: last.label.clone(),
            object: last.object.clone(),
        };
        let (total, second) = page(matches, Some(2), Some(&cursor));
        assert_eq!(total, 4, "total is the pre-cursor, pre-truncate count");
        let objects: Vec<&str> = second.iter().map(|m| m.object.as_str()).collect();
        assert_eq!(objects, vec!["c", "d"]);
    }

    #[test]
    fn page_never_returns_the_cursors_own_edge_even_if_its_weight_moved() {
        // The cursor names "b" at weight 2.0. Between pages, a
        // concurrent `associate` call re-averages b's weight down to
        // 0.5. Ranking on that new weight alone would place b's
        // current record ahead of the cursor it itself produced (its
        // magnitude no longer matches what the cursor recorded), and
        // hand the same edge back a second time.
        let matches = vec![
            assoc("a", 3.0),
            assoc("b", 2.0),
            assoc("c", 1.0),
            assoc("d", 1.0),
        ];
        let (_, first) = page(matches, Some(2), None);
        let last = first.last().unwrap();
        assert_eq!(last.object, "b");
        let cursor = MatchCursor {
            weight: last.weight,
            subject: last.subject.clone(),
            label: last.label.clone(),
            object: last.object.clone(),
        };

        let mutated = vec![
            assoc("a", 3.0),
            assoc("b", 0.5),
            assoc("c", 1.0),
            assoc("d", 1.0),
        ];
        let (_, second) = page(mutated, Some(10), Some(&cursor));
        let objects: Vec<&str> = second.iter().map(|m| m.object.as_str()).collect();
        assert!(
            !objects.contains(&"b"),
            "b must never come back just because its own weight moved: got {objects:?}"
        );
    }

    fn serde_json_dependency(manifest: &str) -> &str {
        let normal = manifest.split("[dev-dependencies").next().unwrap();
        if let Some(inline) = normal
            .lines()
            .find(|line| line.starts_with("serde_json = "))
        {
            return inline;
        }
        let table = normal
            .split_once("[dependencies.serde_json]")
            .expect("Cargo.toml declares serde_json as a dependency")
            .1;
        table.split("\n[").next().unwrap()
    }

    #[test]
    fn a_shipped_binary_parses_a_cursor_weight_to_the_value_it_was_printed_from() {
        let manifest = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
        let dependency = serde_json_dependency(manifest);
        assert!(
            dependency.contains("\"float_roundtrip\""),
            "without float_roundtrip a build that leaves out the dev-dependencies parses \
             0.39999999999999997 as 0.4, and a page resumed from that cursor repeats or \
             skips every edge tied on the weight (#1292): {dependency}"
        );

        for (low, high) in [(0.1, 0.7), (0.05, 0.8)] {
            let averaged: f64 = (low + high) / 2.0;
            let cursor: MatchCursor = serde_json::from_str(&format!(
                r#"{{"weight":{},"subject":"s","label":"l","object":"o"}}"#,
                serde_json::to_string(&averaged).unwrap()
            ))
            .unwrap();
            assert_eq!(cursor.weight.to_bits(), averaged.to_bits());
        }
    }

    fn recollection(object: &str, distance: usize) -> Recollection {
        Recollection {
            distance,
            path: vec!["origin".to_string()],
            association: assoc(object, 1.0),
        }
    }

    #[test]
    fn explore_page_resorts_same_distance_ties_lexicographically_not_by_arrival() {
        // `Context::explore` orders same-distance ties by internal
        // edge_id, which tracks arrival order (c, a, b here) — a
        // retain-only cut would keep this exact wrong order.
        let matches = vec![
            recollection("c", 1),
            recollection("a", 1),
            recollection("b", 1),
        ];
        let (total, ranked) = explore_page(matches, None, Some(3));
        assert_eq!(total, 3);
        let objects: Vec<&str> = ranked
            .iter()
            .map(|r| r.association.object.as_str())
            .collect();
        assert_eq!(objects, vec!["a", "b", "c"]);
    }

    #[test]
    fn explore_page_resumes_past_a_cursor_and_keeps_total_constant() {
        let matches = vec![
            recollection("a", 1),
            recollection("b", 1),
            recollection("z", 2),
        ];
        let (total, first) = explore_page(matches.clone(), None, Some(2));
        assert_eq!(total, 3);
        let objects: Vec<&str> = first
            .iter()
            .map(|r| r.association.object.as_str())
            .collect();
        assert_eq!(objects, vec!["a", "b"]);

        let last = first.last().unwrap();
        let cursor = ExploreCursor {
            distance: last.distance,
            subject: last.association.subject.clone(),
            label: last.association.label.clone(),
            object: last.association.object.clone(),
        };
        let (total, second) = explore_page(matches, Some(&cursor), Some(2));
        assert_eq!(total, 3, "total is the pre-cursor, pre-truncate count");
        let objects: Vec<&str> = second
            .iter()
            .map(|r| r.association.object.as_str())
            .collect();
        assert_eq!(objects, vec!["z"]);
    }

    #[test]
    fn explore_page_never_returns_the_cursors_own_edge_even_if_its_distance_moved() {
        // The cursor names "b" at distance 1. Between pages, a
        // concurrent structural change (e.g. a bridging edge appearing
        // or being retracted) moves b's distance to 2 in the fresh BFS.
        // Ranking on that new distance alone would place b's current
        // record ahead of the cursor it itself produced, and hand the
        // same edge back a second time.
        let matches = vec![
            recollection("a", 1),
            recollection("b", 1),
            recollection("z", 2),
        ];
        let (_, first) = explore_page(matches, None, Some(2));
        let last = first.last().unwrap();
        assert_eq!(last.association.object, "b");
        let cursor = ExploreCursor {
            distance: last.distance,
            subject: last.association.subject.clone(),
            label: last.association.label.clone(),
            object: last.association.object.clone(),
        };

        let mutated = vec![
            recollection("a", 1),
            recollection("b", 2),
            recollection("z", 2),
        ];
        let (_, second) = explore_page(mutated, Some(&cursor), Some(10));
        let objects: Vec<&str> = second
            .iter()
            .map(|r| r.association.object.as_str())
            .collect();
        assert!(
            !objects.contains(&"b"),
            "b must never come back just because its own distance moved: got {objects:?}"
        );
    }

    #[test]
    fn cross_page_by_breaks_a_same_triple_tie_on_context() {
        // Two different target contexts each hold an edge with the
        // identical (subject, label, object) and weight — (subject,
        // label, object) alone cannot order them, so `context` must.
        let targets = vec!["zeta".to_string(), "alpha".to_string()];
        let matches = vec![(0, assoc("青嶺", 1.0)), (1, assoc("青嶺", 1.0))];
        let (total, ranked) = cross_page_by(matches, Some(2), None, &targets);
        assert_eq!(total, 2);
        let contexts: Vec<&str> = ranked.iter().map(|(i, _)| targets[*i].as_str()).collect();
        assert_eq!(
            contexts,
            vec!["alpha", "zeta"],
            "context breaks the tie lexicographically, not target-list order"
        );
    }

    #[test]
    fn cross_page_by_resumes_past_a_cursor_and_keeps_total_constant() {
        let targets = vec!["alpha".to_string(), "zeta".to_string()];
        let matches = vec![(0, assoc("青嶺", 1.0)), (1, assoc("青嶺", 1.0))];
        let (total, first) = cross_page_by(matches.clone(), Some(1), None, &targets);
        assert_eq!(total, 2);
        assert_eq!(targets[first[0].0], "alpha");

        let last = &first[0].1;
        let cursor = CrossMatchCursor {
            weight: last.weight,
            context_id: targets[first[0].0].clone(),
            subject: last.subject.clone(),
            label: last.label.clone(),
            object: last.object.clone(),
        };
        let (total, second) = cross_page_by(matches, Some(1), Some(&cursor), &targets);
        assert_eq!(total, 2, "total is the pre-cursor, pre-truncate count");
        assert_eq!(second.len(), 1);
        assert_eq!(targets[second[0].0], "zeta");
    }

    #[test]
    fn cross_page_by_never_returns_the_cursors_own_edge_even_if_its_weight_moved() {
        let targets = vec!["alpha".to_string(), "zeta".to_string()];
        let matches = vec![(0, assoc("青嶺", 1.0)), (1, assoc("青嶺", 1.0))];
        let (_, first) = cross_page_by(matches, Some(1), None, &targets);
        let (index, last) = &first[0];
        assert_eq!(targets[*index], "alpha");
        let cursor = CrossMatchCursor {
            weight: last.weight,
            context_id: targets[*index].clone(),
            subject: last.subject.clone(),
            label: last.label.clone(),
            object: last.object.clone(),
        };

        // alpha's edge re-averages down between pages — same edge,
        // moved weight, must not rank ahead of the cursor it produced.
        let mutated = vec![(0, assoc("青嶺", 0.2)), (1, assoc("青嶺", 1.0))];
        let (_, second) = cross_page_by(mutated, Some(10), Some(&cursor), &targets);
        let contexts: Vec<&str> = second.iter().map(|(i, _)| targets[*i].as_str()).collect();
        assert!(
            !contexts.contains(&"alpha"),
            "alpha's edge must never come back just because its own weight moved: got {contexts:?}"
        );
    }

    #[test]
    fn merge_keeps_lexical_first_and_deduplicates_names() {
        let lexical = vec![
            Resolution {
                name: "杜氏の職".to_string(),
                score: 0.33,
                kind: MatchKind::Containment,
            },
            Resolution {
                name: "蔵".to_string(),
                score: 0.25,
                kind: MatchKind::Fuzzy,
            },
        ];
        let semantic = vec![
            ("蔵人".to_string(), 0.55_f32),
            ("蔵".to_string(), 0.48),
            ("杜氏の職".to_string(), 0.41),
        ];
        let merged = merge_tiers(lexical, &semantic);
        let view: Vec<(&str, &str)> = merged
            .iter()
            .map(|candidate| (candidate.name.as_str(), candidate.tier.as_str()))
            .collect();
        assert_eq!(
            view,
            vec![
                ("杜氏の職", "lexical"),
                ("蔵", "lexical"),
                ("蔵人", "semantic"),
            ]
        );
    }

    #[tokio::test]
    async fn restore_refusal_frames_a_spent_budget_as_a_resumable_timeout() {
        use crate::registry::RestoreGroupsError;

        // A group restore that runs out of budget is a resumable prefix, not
        // a rejected set: it answers with the Timeout code and a message
        // naming the durable batch count and the timeout knob — distinct from
        // the generic "every batch landed" refusal the validation arms emit.
        // Guards the Timeout arm of the message match against deletion, which
        // would fall the Timeout case through to that generic wording.
        let dir =
            std::env::temp_dir().join(format!("taguru-api-restore-refusal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = restore_refusal(
            &state,
            RestoreGroupsError::Timeout {
                applied: 2,
                trimmed: 0,
            },
            2,
            0,
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str());
        let message = body["error"].as_str().expect("error is a string");
        assert!(
            message.contains("group restore exceeded its budget with 2 source file(s) durable"),
            "{message}"
        );
        // The same machine-readable claim the batch loop's own timeout
        // makes: an importer resuming on `durable_batches` must not
        // have to parse it out of the message on this arm alone.
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 2, "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group record that fails to persist after some source files
    /// landed is a resumable prefix too: the Io arm reports the same
    /// `durable_batches` count the Timeout arm does, so a resuming
    /// client knows how many batches to skip without parsing prose.
    #[tokio::test]
    async fn restore_refusal_reports_durable_batches_when_a_group_fails_to_persist() {
        use crate::registry::RestoreGroupsError;

        let dir = std::env::temp_dir().join(format!(
            "taguru-api-restore-io-detail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = restore_refusal(
            &state,
            RestoreGroupsError::Io {
                group: "00000000-0000-4000-9000-00000000000a".to_string(),
                applied: 1,
                trimmed: 0,
                error: std::io::Error::other("disk full"),
            },
            3,
            0,
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Internal.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error is a string")
                .contains("group restore failed to persist with 3 source file(s) durable"),
            "{body}"
        );
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 3, "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A render refusal while the budget still stands is the conflict
    /// it says it is — a reserved export id colliding with a real
    /// source answers 409 wording the client can act on, not a timeout
    /// inviting a pointless retry.
    #[tokio::test]
    async fn export_frames_a_render_refusal_as_conflict_while_the_budget_stands() {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-export-conflict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = export_response(
            &state,
            "sake",
            Ok(Err(
                "source id 'export:empty' is reserved by export — rename the source and re-export"
                    .to_string(),
            )),
            Deadline::unbounded(),
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Conflict.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error is a string")
                .contains("reserved by export"),
            "{body}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same render failure with the budget spent is a timeout, not
    /// a conflict: render() gives up mid-walk once its deadline checks
    /// trip, and the response must re-ask the deadline to say so —
    /// the export equivalent of search_passages' reclassification.
    #[tokio::test]
    async fn export_reclassifies_a_render_failure_as_timeout_once_the_budget_is_spent() {
        use taguru::deadline::DeadlineExceeded;

        let dir =
            std::env::temp_dir().join(format!("taguru-api-export-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        // Mirrors deadline.rs's `a_zero_budget_is_already_expired`: the
        // clock advances between construction and observation, so a
        // zero budget cannot be observed as anything but expired.
        let deadline = Deadline::after(std::time::Duration::ZERO);
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert!(deadline.expired(), "a zero budget must read as expired");

        let response = export_response(
            &state,
            "sake",
            Ok(Err(DeadlineExceeded.to_string())),
            deadline,
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A group-restore refusal on a validation arm carries issue #182's
    /// full durable-prefix accounting: every batch landed before the
    /// group phase refused, and the structured fields must say exactly
    /// that — not just the prose.
    #[tokio::test]
    async fn restore_refusal_carries_the_durable_prefix_fields_on_a_validation_arm() {
        use crate::registry::RestoreGroupsError;

        let dir =
            std::env::temp_dir().join(format!("taguru-api-restore-detail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = restore_refusal(
            &state,
            RestoreGroupsError::Duplicate("kura".to_string()),
            2,
            0,
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::InvalidArgument.as_str(), "{body}");
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 2, "{body}");
        assert_eq!(body["retryable_after_correction"], true, "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refused schema record reports the stream's durable prefix the
    /// same way (issue #182): the batches landed, the record did not,
    /// and a corrected resend resolves it — each claim a structured
    /// field, not prose.
    #[tokio::test]
    async fn schema_import_refusal_carries_the_durable_prefix_fields() {
        let dir = std::env::temp_dir().join(format!(
            "taguru-api-schema-refusal-detail-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = schema_import_refusal(
            &state,
            "sake",
            crate::ingest::SchemaApplyError::ReservedAlias("蔵".to_string()),
            1,
            0,
            Instant::now(),
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::InvalidArgument.as_str(), "{body}");
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 1, "{body}");
        assert_eq!(body["retryable_after_correction"], true, "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A budget spent mid-stream answers the timeout with the same
    /// accounting: the note names the resumable position and the
    /// structured fields carry the durable-prefix claim — one batch
    /// landed, this one was not attempted.
    #[tokio::test]
    async fn import_budget_refusal_carries_the_durable_prefix_fields() {
        let stream = crate::ingest::parse_stream(
            concat!(
                "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"a.md\", ",
                "\"create\": {\"name\": \"sake\", \"description\": \"d\"}}\n",
                "{\"type\": \"source\", \"context_id\": \"cef2e28b-43f0-4b6c-8201-abab0785399f\", \"id\": \"b.md\"}\n",
            )
            .as_bytes(),
        )
        .expect("a well-formed two-batch stream parses");

        let response = import_budget_refusal(1, 2, &stream.batches[1], 1, false, Instant::now());
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Timeout.as_str(), "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error is a string")
                .contains("source file 2 of 2"),
            "{body}"
        );
        assert_eq!(body["integrity"], "durable_prefix", "{body}");
        assert_eq!(body["durable_batches"], 1, "{body}");
    }

    /// `include_twins` is the only expensive branch `audit_drift` runs
    /// — the unsourced/alias sweeps ahead of it are a cheap O(n) pass.
    /// The heavy-ops permit must therefore only be spent on that
    /// branch: a plain drift audit succeeds even with the limiter's
    /// sole permit held elsewhere, and an `include_twins: true` audit
    /// sheds once that permit is unavailable rather than running the
    /// pairwise scan unpermitted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audit_drift_only_spends_a_heavy_ops_permit_for_include_twins() {
        use crate::registry::ContextMeta;
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::post;
        use tower::util::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "taguru-api-audit-drift-permit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();
        let sake = state.create("sake", ContextMeta::default()).unwrap();

        let limiter = HeavyOpsLimiter::new(1);
        let held = limiter.try_acquire().unwrap();

        let app = Router::new()
            .route("/contexts/{id}/drift/audit", post(audit_drift))
            .layer(axum::Extension(limiter))
            .layer(axum::Extension(Deadline::unbounded()))
            .with_state(state);

        let uri = format!("/contexts/{sake}/drift/audit");
        let request = move |body: &'static str| {
            HttpRequest::builder()
                .method("POST")
                .uri(uri.clone())
                .body(Body::from(body))
                .unwrap()
        };

        let cheap = app.clone().oneshot(request("{}")).await.unwrap();
        assert_eq!(
            cheap.status(),
            StatusCode::OK,
            "the sole permit was never touched"
        );

        let heavy = app
            .clone()
            .oneshot(request(r#"{"include_twins": true}"#))
            .await
            .unwrap();
        assert_eq!(
            heavy.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "include_twins needs the permit the cheap audit above left untouched"
        );

        drop(held);
        let recovered = app
            .oneshot(request(r#"{"include_twins": true}"#))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `limit_to_reach` must be the smallest limit VERIFIED to serve the
    /// canonical, not just the first one a doubling search from
    /// `merged_at + 1` happens to hit. This reproduces the exact shape
    /// the fix at `limit_to_reach`'s definition targets: a canonical
    /// that ties every decoy's lexical (containment) score — so
    /// alphabetical order buries it last in the lexical tier — while
    /// ALSO being the semantic tier's rank-1 hit. At `limit = 12`
    /// (one past its lexical-only rank 12), `trim_to_limit` drops the
    /// canonical's OWN lexical occurrence to make room, and the
    /// dedup in `merge_tiers` means no semantic duplicate is left to
    /// carry it — a below_cutoff verdict whose true `limit_to_reach`
    /// is 1 (semantic tier alone already serves it), not the 13 an
    /// unconditional doubling search from 12 would report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn limit_to_reach_reports_the_smallest_verified_limit_not_a_stale_doubling_hit() {
        use crate::embedding::{EmbedPurpose, EmbeddingProvider};
        use crate::registry::ContextMeta;
        use axum::Router;
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use axum::routing::post;
        use tower::util::ServiceExt;

        struct PurposeSplitEmbeddings {
            index: Vec<(&'static str, Vec<f32>)>,
            query: Vec<(&'static str, Vec<f32>)>,
        }
        impl EmbeddingProvider for PurposeSplitEmbeddings {
            fn model(&self) -> &str {
                "mock-purpose-split"
            }
            fn embed(
                &self,
                texts: &[&str],
                purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                let keys = match purpose {
                    EmbedPurpose::Index => &self.index,
                    EmbedPurpose::Query => &self.query,
                };
                Ok(texts
                    .iter()
                    .map(|text| {
                        keys.iter()
                            .find(|(key, _)| text.starts_with(key))
                            .map(|(_, vector)| vector.clone())
                            .unwrap_or_else(|| vec![0.0, 0.0, 1.0])
                    })
                    .collect())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "taguru-api-limit-to-reach-nonmonotonic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        // rank-1 cosine 1.0 for the canonical, rank-2 cosine 0.9 for a
        // decoy that never touches the lexical tier — two semantic
        // candidates are what actually produce the post-merged_at dip
        // (one alone would leave nothing behind after the dedup drops
        // it, per the comment at the fix site).
        let embedder = Some(Arc::new(PurposeSplitEmbeddings {
            index: vec![
                ("AAA0012", vec![1.0, 0.0, 0.0]),
                (
                    "ZZZ_SEMANTIC_ONLY",
                    vec![0.9, (1.0f32 - 0.81f32).sqrt(), 0.0],
                ),
            ],
            query: vec![("AAA", vec![1.0, 0.0, 0.0])],
        }) as Arc<dyn EmbeddingProvider>);
        let state = AppState::boot(dir.clone(), 1 << 20, embedder).unwrap();
        state.create("ctx", ContextMeta::default()).unwrap();
        state
            .write_context("ctx", |context| {
                // 12 names all containing "AAA", all the same length, so
                // containment scores them identically and alphabetical
                // order (sort_resolutions's tiebreak) puts AAA0012 dead
                // last in the lexical tier.
                for i in 1..=12 {
                    let name = format!("AAA{i:04}");
                    context.associate(&name, "分類", "何か", 1.0).unwrap();
                }
                context
                    .associate("ZZZ_SEMANTIC_ONLY", "分類", "何か", 1.0)
                    .unwrap();
            })
            .unwrap();
        state
            .refresh_embeddings(&state.id_of("ctx"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let ctx = state.id_of("ctx");
        let app = Router::new()
            .route("/contexts/{id}/resolve/explain", post(explain_resolve))
            .layer(axum::Extension(Deadline::unbounded()))
            .with_state(state);

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri(format!("/contexts/{ctx}/resolve/explain"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"cue": "AAA", "expected": "AAA0012", "limit": 12}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let result = &body["result"];

        assert_eq!(result["verdict"], "below_cutoff", "{result}");
        assert_eq!(result["ranking"]["rank"], 12, "{result}");
        assert_eq!(result["ranking"]["served"], false, "{result}");
        assert_eq!(
            result["ranking"]["limit_to_reach"], 1,
            "the canonical is ALSO the top semantic hit, so limit 1 already \
             serves it in semantic-only mode; a doubling search that starts \
             past merged_at and never looks back would report 13 — {result}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// issue #620: `bounded_parallel_map` must not let one job's panic
    /// discard every sibling's already-computed result — these exercise
    /// the caught-panic path directly, since driving a real panic
    /// through a cross-`context` HTTP handler isn't otherwise reachable
    /// deterministically.
    #[tokio::test]
    async fn bounded_parallel_map_returns_results_in_index_order() {
        let result = bounded_parallel_map(5, 3, |index| index * 10).await;
        assert_eq!(result.unwrap(), vec![0, 10, 20, 30, 40]);
    }

    #[tokio::test]
    async fn bounded_parallel_map_reports_a_single_panicking_job() {
        let result = bounded_parallel_map(4, 2, |index| {
            if index == 2 {
                panic!("job {index} exploded");
            }
            index
        })
        .await;
        let panicked = result.expect_err("job 2 panicked");
        assert_eq!(panicked.index, 2);
        assert!(
            panicked.payload.contains("job 2 exploded"),
            "{}",
            panicked.payload
        );
    }

    #[tokio::test]
    async fn bounded_parallel_map_reports_the_smallest_panicking_index() {
        let result = bounded_parallel_map(5, 5, |index| {
            if index == 1 || index == 3 {
                panic!("job {index} exploded");
            }
            index
        })
        .await;
        let panicked = result.expect_err("two jobs panicked");
        assert_eq!(
            panicked.index, 1,
            "the SMALLEST panicking index must be reported, matching the \
             \"first failure in target-list order\" contract callers document"
        );
    }

    #[tokio::test]
    async fn bounded_parallel_map_drains_every_job_even_after_one_panics() {
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&completed);
        let result = bounded_parallel_map(6, 2, move |index| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if index == 4 {
                panic!("job 4 exploded");
            }
            index
        })
        .await;
        assert!(result.is_err());
        assert_eq!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            6,
            "every job must still run to completion even though one panicked \
             — their results would otherwise be discarded for nothing"
        );
    }

    /// issue #620: `cross_job_panic`'s response must name the target
    /// and read as an ordinary 500, not the shared `Response` default
    /// — a caller matching on status/body must see a real refusal.
    #[tokio::test]
    async fn cross_job_panic_names_the_target_and_answers_a_500() {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-cross-job-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();

        let response = cross_job_panic(&state, "ghost", Instant::now());

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "application/json"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], ErrorCode::Internal.as_str());
        assert!(body["error"].as_str().unwrap().contains("ghost"), "{body}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// issue #622 finding 2: `check_bounded_len`'s three outcomes
    /// (valid / empty / too_long), each with its `Issue` fields pinned.
    #[test]
    fn check_bounded_len_reports_valid_empty_and_too_long() {
        let mut issues = Vec::new();
        assert!(check_bounded_len("ok", "p".to_string(), 10, &mut issues));
        assert!(issues.is_empty(), "{issues:?}");

        let mut issues = Vec::new();
        assert!(!check_bounded_len(
            "",
            "p.field".to_string(),
            10,
            &mut issues
        ));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "p.field");
        assert_eq!(issues[0].kind, "empty");

        let mut issues = Vec::new();
        assert!(!check_bounded_len(
            "toolong",
            "p.field".to_string(),
            3,
            &mut issues
        ));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "p.field");
        assert_eq!(issues[0].kind, "too_long");
        assert_eq!(issues[0].expected, "at most 3 bytes");
        assert_eq!(issues[0].actual, "7 bytes");
    }

    /// issue #622 finding 2 (review): the cap is a BYTE count, not a
    /// character count — exactly at the cap must pass, one byte over
    /// must not, and a multibyte string's byte length (not its char
    /// count) is what gets measured either way.
    #[test]
    fn check_bounded_len_compares_bytes_not_chars_at_the_exact_boundary() {
        let mut issues = Vec::new();
        assert!(check_bounded_len("abc", "p".to_string(), 3, &mut issues));
        assert!(
            issues.is_empty(),
            "exactly at the cap must pass: {issues:?}"
        );

        let mut issues = Vec::new();
        assert!(!check_bounded_len("abcd", "p".to_string(), 3, &mut issues));
        assert_eq!(issues[0].kind, "too_long", "one byte over must fail");

        // "酒" is 3 bytes in UTF-8, 1 char — a char-counting bug would
        // pass this at cap 2; the byte count correctly rejects it.
        let mut issues = Vec::new();
        assert!(!check_bounded_len("酒", "p".to_string(), 2, &mut issues));
        assert_eq!(issues[0].kind, "too_long");
        assert_eq!(issues[0].actual, "3 bytes");

        let mut issues = Vec::new();
        assert!(
            check_bounded_len("酒", "p".to_string(), 3, &mut issues),
            "a 3-byte character must pass at cap 3: {issues:?}"
        );
    }

    /// issue #622 finding 2: `interpret_bounded_text`'s missing/wrong_type
    /// arms, which `check_bounded_len` does not cover on its own since
    /// they fire before a string value even exists to measure.
    #[test]
    fn interpret_bounded_text_reports_missing_and_wrong_type() {
        let obj = serde_json::json!({"key": 5});
        let obj = obj.as_object().unwrap();
        let mut issues = Vec::new();
        let text = interpret_bounded_text(obj, "missing_key", "p", 10, &mut issues);
        assert_eq!(text, "");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "p.missing_key");
        assert_eq!(issues[0].kind, "missing");

        let mut issues = Vec::new();
        let text = interpret_bounded_text(obj, "key", "p", 10, &mut issues);
        assert_eq!(text, "");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "p.key");
        assert_eq!(issues[0].kind, "type");
    }

    /// issue #622 finding 2 (review): an explicit JSON `null` value
    /// (as opposed to the key being altogether absent) must fold into
    /// the same `missing` arm, not `wrong_type` — `None | Some(Value::Null)`
    /// is one match arm in the source, but nothing pinned the `Some(Null)`
    /// half specifically.
    #[test]
    fn interpret_bounded_text_treats_explicit_null_as_missing() {
        let obj = serde_json::json!({"key": null});
        let obj = obj.as_object().unwrap();
        let mut issues = Vec::new();
        let text = interpret_bounded_text(obj, "key", "p", 10, &mut issues);
        assert_eq!(text, "");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].path, "p.key");
        assert_eq!(issues[0].kind, "missing");
    }

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn fixture_issues(count: usize) -> Vec<Issue> {
        (0..count)
            .map(|i| Issue::missing(format!("x[{i}]"), "a value"))
            .collect()
    }

    /// `validation_error`'s own truncate-and-annotate only fires past
    /// [`MAX_LISTED_ISSUES`] (issue #623 finding 5's `>`, not `>=`/`==`)
    /// and only when the caller hasn't already truncated — pins both
    /// the exact boundary and the `issues_total` field it now sets
    /// either way.
    #[tokio::test]
    async fn validation_error_truncates_and_annotates_only_past_the_cap() {
        let response = validation_error(
            ErrorCode::InvalidArgument,
            "refused",
            RefusalDetail {
                issues: fixture_issues(MAX_LISTED_ISSUES),
                issues_total: None,
                ..Default::default()
            },
            Instant::now(),
        );
        let body = body_json(response).await;
        assert_eq!(body["issues"].as_array().unwrap().len(), MAX_LISTED_ISSUES);
        assert_eq!(
            body["issues_total"],
            serde_json::json!(MAX_LISTED_ISSUES),
            "{body}"
        );
        assert!(
            !body["error"]
                .as_str()
                .unwrap()
                .contains("showing the first"),
            "exactly at the cap must not append the truncation notice: {body}"
        );

        let response = validation_error(
            ErrorCode::InvalidArgument,
            "refused",
            RefusalDetail {
                issues: fixture_issues(MAX_LISTED_ISSUES + 1),
                issues_total: None,
                ..Default::default()
            },
            Instant::now(),
        );
        let body = body_json(response).await;
        assert_eq!(body["issues"].as_array().unwrap().len(), MAX_LISTED_ISSUES);
        assert_eq!(
            body["issues_total"],
            serde_json::json!(MAX_LISTED_ISSUES + 1),
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("showing the first 20"),
            "one past the cap must append the truncation notice: {body}"
        );
    }

    /// A caller that already truncated (`issues_total: Some(...)`,
    /// `associations_refusal`/`store_passages`/promote's unknown-source
    /// refusal) must not get a second truncation pass or a duplicate
    /// notice appended on top of its own message.
    #[tokio::test]
    async fn validation_error_does_not_re_truncate_a_pre_truncated_caller() {
        let response = validation_error(
            ErrorCode::InvalidArgument,
            "refused",
            RefusalDetail {
                issues: fixture_issues(MAX_LISTED_ISSUES),
                issues_total: Some(999),
                ..Default::default()
            },
            Instant::now(),
        );
        let body = body_json(response).await;
        assert_eq!(body["issues"].as_array().unwrap().len(), MAX_LISTED_ISSUES);
        assert_eq!(body["issues_total"], serde_json::json!(999), "{body}");
        assert!(
            !body["error"]
                .as_str()
                .unwrap()
                .contains("showing the first"),
            "the caller's own message must not get a second notice appended: {body}"
        );
    }

    /// The prose half of a wrong-type issue names the JSON type and,
    /// for scalars, the value itself; a string preview is cut at 64
    /// chars and only a string actually longer than that gets the `…`.
    #[test]
    fn describe_value_names_the_type_and_marks_only_a_cut_string_preview() {
        use serde_json::json;
        assert_eq!(describe_value(&json!(null)), "null");
        assert_eq!(describe_value(&json!(true)), "boolean true");
        assert_eq!(describe_value(&json!(1.5)), "number 1.5");
        assert_eq!(describe_value(&json!("sake")), "string \"sake\"");
        assert_eq!(describe_value(&json!([1])), "an array");
        assert_eq!(describe_value(&json!({"a": 1})), "an object");

        let exactly_64 = "蔵".repeat(64);
        assert_eq!(
            describe_value(&json!(exactly_64)),
            format!("string {exactly_64:?}"),
            "a string exactly at the preview cap is shown whole, unmarked"
        );
        let past_64 = "蔵".repeat(65);
        assert_eq!(
            describe_value(&json!(past_64)),
            format!("string {:?}…", "蔵".repeat(64)),
            "one char past the cap is cut to 64 and marked"
        );
    }

    /// The remainder line appears only when the caller listed fewer
    /// issues than the true total, and names exactly how many it left out.
    #[test]
    fn collected_validation_message_counts_the_unlisted_remainder_only_when_there_is_one() {
        let listed = fixture_issues(2);
        let message = collected_validation_message("the batch", &listed, 5);
        assert_eq!(
            message,
            "the batch refused 5 issue(s):\
             \n- x[0]: expected a value, got absent\
             \n- x[1]: expected a value, got absent\
             \n… and 3 more issue(s); nothing was applied"
        );

        let message = collected_validation_message("the batch", &listed, 2);
        assert!(!message.contains("more issue(s)"), "{message}");
        assert!(message.ends_with("; nothing was applied"), "{message}");
    }

    /// A partial batch write counts as a write against the `context`
    /// only when something actually landed before the failure; a
    /// refusal that applied nothing leaves the usage counter alone. The
    /// capacity/conflict split is the `full` flag's alone.
    #[tokio::test]
    async fn partial_write_error_counts_a_write_only_when_something_landed() {
        let dir =
            std::env::temp_dir().join(format!("taguru-api-partial-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();
        let id = state
            .create("sake", crate::registry::ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let writes = || state.directory_entry("sake").unwrap().usage.writes;

        let response = partial_write_error(
            &state,
            &id,
            PartialWrite {
                applied: 0,
                message: "conflict".into(),
                full: false,
            },
            Instant::now(),
            |applied, message| format!("{applied} applied: {message}"),
        );
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = body_json(response).await;
        assert_eq!(body["error"], "0 applied: conflict", "{body}");
        assert_eq!(writes(), 0, "nothing landed, so no write is counted");

        let response = partial_write_error(
            &state,
            &id,
            PartialWrite {
                applied: 2,
                message: "full".into(),
                full: true,
            },
            Instant::now(),
            |applied, message| format!("{applied} applied: {message}"),
        );
        assert_eq!(
            body_json(response).await["code"],
            ErrorCode::StorageFull.as_str()
        );
        assert_eq!(writes(), 1, "two ops landed, so the write is counted");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cache hit replays its passage lane contributions whichever
    /// single lane carried them — a hit whose hits all came from both
    /// lanes, or all from the vector lane alone, must still show on
    /// `taguru_passage_lane_contributions_total`.
    #[test]
    fn replay_cached_search_replays_lane_hits_carried_by_any_single_lane() {
        let dir = std::env::temp_dir().join(format!(
            "taguru-api-replay-lane-hits-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let state = AppState::boot(dir.clone(), 1 << 20, None).unwrap();
        let key = RetrievalKey {
            op: crate::metrics::RetrievalCacheOp::SearchPassages,
            targets: Box::new([]),
            params: String::new(),
        };
        let hit = |lane_hits: [u64; 3]| CachedRetrieval {
            payload: serde_json::value::to_raw_value(&serde_json::json!({}))
                .unwrap()
                .into(),
            target_empty: Box::new([]),
            lane_hits,
            log_hits: 0,
            log_top_score: 0.0,
        };
        let lane = |name: &str| {
            let rendered = state.metrics().render_prometheus(&state.gauge_snapshot());
            let prefix = format!("taguru_passage_lane_contributions_total{{lane=\"{name}\"}} ");
            rendered
                .lines()
                .find_map(|line| line.strip_prefix(prefix.as_str()))
                .unwrap_or_else(|| panic!("{name} not rendered: {rendered}"))
                .parse::<u64>()
                .unwrap()
        };

        replay_cached_search(&state, &key, &hit([0, 3, 0]));
        assert_eq!(lane("both_lanes"), 3);
        replay_cached_search(&state, &key, &hit([0, 0, 5]));
        assert_eq!(lane("vector_only"), 5);
        replay_cached_search(&state, &key, &hit([7, 0, 0]));
        assert_eq!(
            (lane("bm25_only"), lane("both_lanes"), lane("vector_only")),
            (7, 3, 5)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
