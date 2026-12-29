use serde_json::{Value, json};

use super::args::{need, need_present, pick, pick_with_alias, query_string, segment};

/// Hard ceiling on the `import` tool's `stream` argument, checked
/// before the stream ever leaves the process — `taguru-mcp` does not
/// link `ingest.rs` (its only path to the server is HTTP), so
/// `ingest::MAX_LINE_BYTES` is unreachable here and this stands in for
/// it. It is an upper bound, NOT the effective cap: the server's own
/// request body cap (`TAGURU_MAX_BODY_BYTES`, 8 MiB default) binds
/// first at that default. The bridge POSTs the raw stream to `/import`
/// under that cap, and over the `/mcp` HTTP transport the stream is
/// JSON-quoted into the *outer* envelope (every newline escaped to
/// `\n`, close to double its raw size) which must itself fit the body
/// cap — so a stream between the body cap and this ceiling passes here
/// only to be 413'd by the server. This 32 MiB becomes the binding
/// limit solely once an operator raises `TAGURU_MAX_BODY_BYTES` above
/// it. That same doubling is why `taguru-mcp`'s per-line frame cap
/// (`TAGURU_MCP_MAX_LINE_BYTES`) defaults to ~2× this value: a line
/// under the frame cap must still be able to carry a full-size stream.
pub(super) const MAX_IMPORT_STREAM_BYTES: usize = 32 * 1024 * 1024;

/// Maps one tool call onto (method, path, body) — pure, so the mapping
/// from advertised tools to HTTP requests is testable without a server.
pub fn route_tool(
    name: &str,
    arguments: &Value,
) -> Result<(&'static str, String, Option<Value>), String> {
    // A missing or non-string `params.name` classifies as "" (the
    // protocol layer keeps `Call::Tool` infallible) — name that
    // precisely here instead of answering the baffling "unknown tool
    // ''" (issue #732).
    if name.is_empty() {
        return Err(
            "tool name is required — params.name was missing, empty, or not a string".to_string(),
        );
    }
    let context_path = |key: &str| -> Result<String, String> {
        Ok(format!("/contexts/{}", segment(need(arguments, key)?)))
    };
    let group_path = |key: &str| -> Result<String, String> {
        Ok(format!("/groups/{}", segment(need(arguments, key)?)))
    };
    // The search tools target one context or several: `context_id`
    // prefixes the per-context path; `context_ids` and/or `group_ids`
    // (arrays, riding the body) mean the cross-context route — no
    // prefix. `context_id` beside either is ambiguous, and none at all
    // names no target.
    let search_base = || -> Result<String, String> {
        let given = |key: &str| arguments.get(key).is_some_and(|value| !value.is_null());
        match (given("context_id"), given("context_ids") || given("group_ids")) {
            (true, true) => {
                Err("pass either 'context_id' or 'context_ids'/'group_ids', not both".to_string())
            }
            (false, false) => Err(
                "missing required argument 'context_id' (or 'context_ids'/'group_ids', to search several at once)"
                    .to_string(),
            ),
            (true, false) => context_path("context_id"),
            (false, true) => Ok(String::new()),
        }
    };
    Ok(match name {
        "get_protocol" => ("GET", "/protocol".to_string(), None),
        "flush" => ("POST", "/flush".to_string(), None),
        "export_context" => (
            "GET",
            format!("{}/export", context_path("context_id")?),
            None,
        ),
        "export_group" => ("GET", format!("{}/export", group_path("group_id")?), None),
        "get_context" => ("GET", context_path("context_id")?, None),
        "get_group" => ("GET", group_path("group_id")?, None),
        "compact" => (
            "POST",
            format!("{}/compact", context_path("context_id")?),
            None,
        ),
        "import" => {
            let stream = need(arguments, "stream")?;
            if stream.len() > MAX_IMPORT_STREAM_BYTES {
                return Err(format!(
                    "stream argument is {} bytes, over the {MAX_IMPORT_STREAM_BYTES}-byte \
                     tool limit; split the import or POST the stream to /import directly",
                    stream.len()
                ));
            }
            (
                "POST",
                format!("/import{}", query_string(arguments, &["dry_run"])?),
                Some(Value::String(stream.to_string())),
            )
        }
        "list_contexts" => (
            "GET",
            format!(
                "/contexts{}",
                query_string(arguments, &["limit", "after", "after_id", "pinned"])?
            ),
            None,
        ),
        // The one directory tool with no path id: the server mints the
        // id (ADR 0045) and the response row carries it. `name` is
        // required here, not just picked — the schema's required list
        // and this gate must agree.
        "create_context" => {
            need(arguments, "name")?;
            (
                "POST",
                "/contexts".to_string(),
                Some(pick(
                    arguments,
                    &[
                        "name",
                        "description",
                        "pinned",
                        "dice_floor",
                        "semantic_floor",
                    ],
                )),
            )
        }
        "update_context" => (
            "PATCH",
            context_path("context_id")?,
            Some(pick(
                arguments,
                &["description", "pinned", "dice_floor", "semantic_floor"],
            )),
        ),
        "delete_context" => ("DELETE", context_path("context_id")?, None),
        "rename_context" => {
            let path = format!("{}/rename", context_path("context_id")?);
            need(arguments, "to")?;
            ("POST", path, Some(pick(arguments, &["to"])))
        }
        "list_groups" => (
            "GET",
            format!(
                "/groups{}",
                query_string(arguments, &["limit", "after", "after_id"])?
            ),
            None,
        ),
        "create_group" => {
            need(arguments, "name")?;
            (
                "POST",
                "/groups".to_string(),
                // The pre-0.10.0 member keys ride along so the server
                // refuses them by name (`api::renamed_field_refusal`)
                // instead of this pick dropping them without a word.
                Some(pick(
                    arguments,
                    &[
                        "name",
                        "description",
                        "context_ids",
                        "group_ids",
                        "contexts",
                        "groups",
                    ],
                )),
            )
        }
        "update_group" => (
            "PATCH",
            group_path("group_id")?,
            // As in `create_group`, the pre-0.10.0 keys ride along to be
            // refused by name server-side.
            Some(pick(
                arguments,
                &[
                    "description",
                    "add_context_ids",
                    "remove_context_ids",
                    "add_group_ids",
                    "remove_group_ids",
                    "add_contexts",
                    "remove_contexts",
                    "add_groups",
                    "remove_groups",
                    "contexts",
                    "groups",
                ],
            )),
        ),
        "delete_group" => ("DELETE", group_path("group_id")?, None),
        "rename_group" => {
            let path = format!("{}/rename", group_path("group_id")?);
            need(arguments, "to")?;
            ("POST", path, Some(pick(arguments, &["to"])))
        }
        "add_associations" => {
            // Resolve `context` first so a caller who omitted BOTH hears
            // about the primary argument, not the secondary one, in the
            // order the schema lists them.
            let path = format!("{}/associations", context_path("context_id")?);
            // Schema-required: an omitted (or null) argument must
            // refuse, not fall back to an empty batch — that would
            // route a caller's mistake into a silent, do-nothing 200.
            let associations = arguments
                .get("associations")
                .filter(|value| !value.is_null())
                .cloned()
                .ok_or_else(|| "missing required argument 'associations'".to_string())?;
            ("POST", path, Some(associations))
        }
        "store_passages" => {
            let path = format!("{}/sources", context_path("context_id")?);
            need_present(arguments, "passages")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "passages",
                        "questions",
                        "sections",
                        "locators",
                        "tags",
                        "dates",
                    ],
                )),
            )
        }
        "lookup_passages" => {
            let path = format!("{}/sources/lookup", context_path("context_id")?);
            need_present(arguments, "source_ids")?;
            ("POST", path, Some(pick(arguments, &["source_ids"])))
        }
        "list_sources" => (
            "GET",
            format!(
                "{}/sources{}",
                context_path("context_id")?,
                query_string(arguments, &["limit", "after", "prefix"])?
            ),
            None,
        ),
        "resolve" => {
            let path = format!("{}/resolve", context_path("context_id")?);
            need(arguments, "cue")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["cue", "dice_floor", "semantic_floor", "limit"],
                )),
            )
        }
        "resolve_label" => {
            let path = format!("{}/resolve_label", context_path("context_id")?);
            need(arguments, "cue")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["cue", "dice_floor", "semantic_floor", "limit"],
                )),
            )
        }
        "explain_resolve" => {
            let path = format!("{}/resolve/explain", context_path("context_id")?);
            need(arguments, "cue")?;
            need(arguments, "expected")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["cue", "expected", "dice_floor", "semantic_floor", "limit"],
                )),
            )
        }
        "explain_resolve_label" => {
            let path = format!("{}/resolve_label/explain", context_path("context_id")?);
            need(arguments, "cue")?;
            need(arguments, "expected")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["cue", "expected", "dice_floor", "semantic_floor", "limit"],
                )),
            )
        }
        "describe" => {
            let path = format!("{}/describe", context_path("context_id")?);
            need(arguments, "concept")?;
            ("POST", path, Some(pick(arguments, &["concept"])))
        }
        "query" => (
            "POST",
            format!("{}/query", search_base()?),
            Some(pick(
                arguments,
                &[
                    "context_ids",
                    "group_ids",
                    "subject",
                    "label",
                    "object",
                    "subject_types",
                    "object_types",
                    "limit",
                    "after",
                    "since",
                    "until",
                ],
            )),
        ),
        "recall" => {
            let path = format!("{}/recall", search_base()?);
            need(arguments, "cue")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "context_ids",
                        "group_ids",
                        "cue",
                        "limit",
                        "after",
                        "since",
                        "until",
                    ],
                )),
            )
        }
        "activate" => {
            let path = format!("{}/activate", context_path("context_id")?);
            need_present(arguments, "origins")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["origins", "decay", "limit", "since", "until"],
                )),
            )
        }
        "explore" => {
            let path = format!("{}/explore", context_path("context_id")?);
            need_present(arguments, "origins")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["origins", "max_depth", "limit", "after", "since", "until"],
                )),
            )
        }
        "paths" => {
            let path = format!("{}/paths", context_path("context_id")?);
            need_present(arguments, "origins")?;
            need_present(arguments, "targets")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &["origins", "targets", "max_depth", "limit"],
                )),
            )
        }
        "changes" => (
            "GET",
            format!(
                "{}/changes{}",
                context_path("context_id")?,
                query_string(arguments, &["since", "limit"])?
            ),
            None,
        ),
        "list_labels" => (
            "GET",
            format!(
                "{}/labels{}",
                context_path("context_id")?,
                query_string(arguments, &["limit", "after", "prefix"])?
            ),
            None,
        ),
        "get_aliases" => (
            "GET",
            format!(
                "{}/aliases{}",
                context_path("context_id")?,
                query_string(arguments, &["limit", "after", "prefix"])?
            ),
            None,
        ),
        "add_aliases" => (
            "POST",
            format!("{}/aliases", context_path("context_id")?),
            Some(pick(arguments, &["concepts", "labels"])),
        ),
        "remove_aliases" => (
            "DELETE",
            format!("{}/aliases", context_path("context_id")?),
            Some(pick(arguments, &["concepts", "labels"])),
        ),
        "get_schema" => (
            "GET",
            format!("{}/schema", context_path("context_id")?),
            None,
        ),
        "put_schema" => {
            let path = format!("{}/schema", context_path("context_id")?);
            // Schema-required (ADR 0009 §5): `version` is the
            // document's one optional top-level field (ADR 0043 — absent
            // means the running server's own), so an omission of any
            // other would only be caught downstream by `AppJson`'s
            // missing-field rejection rather than this tool's own
            // "missing argument" message — check each up front instead.
            for field in ["type", "mode", "closed_labels", "types", "relations"] {
                need_present(arguments, field)?;
            }
            (
                "PUT",
                path,
                Some(pick(
                    arguments,
                    &[
                        "type",
                        "version",
                        "mode",
                        "closed_labels",
                        "types",
                        "relations",
                    ],
                )),
            )
        }
        "promote" => {
            let path = format!(
                "{}/promote{}",
                context_path("context_id")?,
                query_string(arguments, &["dry_run"])?
            );
            need(arguments, "into")?;
            need_present(arguments, "source_ids")?;
            (
                "POST",
                path,
                Some(pick(arguments, &["into", "source_ids", "audit"])),
            )
        }
        "retract_source" => {
            let path = format!(
                "{}/sources/retract{}",
                context_path("context_id")?,
                query_string(arguments, &["dry_run"])?
            );
            need(arguments, "source_id")?;
            ("POST", path, Some(pick(arguments, &["source_id"])))
        }
        "annotate_passage" => {
            let path = format!("{}/annotations", context_path("context_id")?);
            need(arguments, "source_id")?;
            need(arguments, "body")?;
            (
                "POST",
                path,
                Some(pick(arguments, &["source_id", "paragraph", "body"])),
            )
        }
        "list_annotations" => {
            need(arguments, "source_id")?;
            (
                "GET",
                format!(
                    "{}/annotations{}",
                    context_path("context_id")?,
                    query_string(arguments, &["source_id"])?
                ),
                None,
            )
        }
        "delete_annotation" => {
            let path = format!("{}/annotations/delete", context_path("context_id")?);
            need(arguments, "annotation_id")?;
            ("POST", path, Some(pick(arguments, &["annotation_id"])))
        }
        "retract_association" => {
            let path = format!("{}/associations/retract", context_path("context_id")?);
            need(arguments, "subject")?;
            need(arguments, "label")?;
            need(arguments, "object")?;
            (
                "POST",
                path,
                Some(pick(arguments, &["subject", "label", "object"])),
            )
        }
        "search_passages" => {
            let path = format!("{}/sources/search", search_base()?);
            need(arguments, "query")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "context_ids",
                        "group_ids",
                        "query",
                        "limit",
                        "semantic_floor",
                        "tags",
                        "since",
                        "until",
                    ],
                )),
            )
        }
        "search_communities" => {
            let path = format!("{}/communities/search", context_path("context_id")?);
            need(arguments, "query")?;
            (
                "POST",
                path,
                // `derived` (pre-0.10.0) rides along to be refused by
                // name server-side, not silently search the default.
                Some(pick(
                    arguments,
                    &["query", "limit", "semantic_floor", "derived_id", "derived"],
                )),
            )
        }
        "assemble_evidence" => {
            let path = format!("{}/evidence", context_path("context_id")?);
            need_present(arguments, "origins")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "origins",
                        "labels",
                        "dice_floor",
                        "semantic_floor",
                        "resolve_limit",
                        "activate_decay",
                        "activate_limit",
                        "text_fallback_query",
                        "search_limit",
                        "include_communities",
                        "budget",
                        "rerank",
                    ],
                )),
            )
        }
        "explain_search" => {
            let path = format!("{}/sources/search/explain", context_path("context_id")?);
            need(arguments, "query")?;
            need(arguments, "source_id")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "query",
                        "source_id",
                        "paragraph",
                        "limit",
                        "semantic_floor",
                        "tags",
                        "since",
                        "until",
                    ],
                )),
            )
        }
        "cite_passage" => {
            let path = format!("{}/citations", context_path("context_id")?);
            need(arguments, "source_id")?;
            let has_paragraph = arguments
                .get("paragraph")
                .is_some_and(|value| !value.is_null());
            let has_index = arguments.get("index").is_some_and(|value| !value.is_null());
            if !has_paragraph && !has_index {
                return Err(
                    "missing required argument 'paragraph' (or its deprecated alias 'index')"
                        .to_string(),
                );
            }
            (
                "POST",
                path,
                Some(pick_with_alias(
                    arguments,
                    &["source_id", "paragraph"],
                    "paragraph",
                    "index",
                )),
            )
        }
        "refresh_embeddings" => (
            "POST",
            format!("{}/embeddings/refresh", context_path("context_id")?),
            Some(json!({})),
        ),
        "audit_vocabulary" => (
            "POST",
            format!("{}/vocabulary/audit", context_path("context_id")?),
            Some(pick(arguments, &["dice_floor", "cosine_floor"])),
        ),
        "audit_consolidation" => {
            // Context first, like every sibling: a caller who omitted
            // BOTH hears about the primary argument (see
            // `add_associations`).
            let path = format!("{}/consolidation/audit", context_path("context_id")?);
            need_present(arguments, "checks")?;
            (
                "POST",
                path,
                Some(pick(
                    arguments,
                    &[
                        "checks",
                        "limit",
                        "after",
                        "evidence_cap",
                        "dice_floor",
                        "cosine_floor",
                        "floor_secs",
                    ],
                )),
            )
        }
        "audit_coverage" => {
            let path = format!("{}/unreachable_from", context_path("context_id")?);
            need_present(arguments, "origins")?;
            (
                "POST",
                path,
                Some(pick(arguments, &["origins", "limit", "after"])),
            )
        }
        "audit_drift" => (
            "POST",
            format!("{}/drift/audit", context_path("context_id")?),
            Some(pick(
                arguments,
                &[
                    "unsourced_floor",
                    "limit",
                    "after",
                    "include_twins",
                    "dice_floor",
                    "cosine_floor",
                ],
            )),
        ),
        "audit_schema" => (
            "POST",
            format!("{}/schema/audit", context_path("context_id")?),
            Some(pick(arguments, &["limit", "after"])),
        ),
        "validate_schema" => {
            // Context first, like every sibling: a caller who omitted
            // BOTH hears about the primary argument (see
            // `add_associations`).
            let path = format!("{}/schema/validate", context_path("context_id")?);
            need_present(arguments, "document")?;
            (
                "POST",
                path,
                Some(pick(arguments, &["document", "limit", "after"])),
            )
        }
        _ => return Err(format!("unknown tool '{name}'")),
    })
}
