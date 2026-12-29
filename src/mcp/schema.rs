use serde_json::{Value, json};

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

/// [`object_schema`] for the search tools, which target one `context` or
/// several: `context_id`, `context_ids`, and `group_ids` join the given
/// properties, and an `anyOf` demands at least one (the `cite_passage`
/// precedent). `context_ids` and `group_ids` combine — both are the
/// cross-`context` form — but `context_id` beside either is refused by
/// `route_tool`, where the message can say so; a schema can only say
/// "invalid".
pub(super) fn search_target_schema(properties: Value, required: &[&str]) -> Value {
    let mut schema = object_schema(properties, required);
    schema["properties"]["context_id"] = json!({ "type": "string", "description": "Context id: a UUID — the id column of list_contexts (look a name up there)" });
    schema["properties"]["context_ids"] = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "several contexts at once — ids (the id column of list_contexts); every match comes back tagged with its context_id and context_name. Combines with group_ids; don't pass context_id beside it."
    });
    schema["properties"]["group_ids"] = json!({
        "type": "array",
        "items": { "type": "string" },
        "description": "several groups at once — ids (the id column of list_groups; look a name up there) — each resolves to every context it reaches, nested children included, deduped against context_ids and each other. Combines with context_ids; don't pass context_id beside it."
    });
    schema["anyOf"] = json!([
        { "required": ["context_id"] },
        { "required": ["context_ids"] },
        { "required": ["group_ids"] },
    ]);
    schema
}

/// Layers a second `anyOf` onto a [`search_target_schema`] result via
/// `allOf`, so both constraints hold at once — assigning straight into
/// `schema["anyOf"]` would silently replace the target-selection one
/// instead of adding to it.
fn require_any_of(mut schema: Value, alternatives: Value) -> Value {
    let target_any_of = schema.as_object_mut().unwrap().remove("anyOf").unwrap();
    schema["allOf"] = json!([{ "anyOf": target_any_of }, { "anyOf": alternatives }]);
    schema
}

/// Schema property `description` policy (#51): add one when a caller
/// cannot get the fact from the property's name, its own `type`, or
/// the tool's own `description` — a non-obvious default/ceiling
/// applied on omission, an `additionalProperties` map's key → value
/// shape, a deprecated-alias relationship, or a divergence from a
/// same-named property on a sibling tool (e.g. create vs update
/// semantics). Skip it when it would only restate the type or repeat
/// what the tool description already says. The same property, same
/// meaning, on two tools gets the same text; a real behavioral
/// difference gets stated, not silently dropped.
pub(super) fn tool_definitions() -> Vec<Value> {
    let context = json!({ "type": "string", "description": "Context id: a UUID — the id column of list_contexts (look a name up there)" });
    let group = json!({ "type": "string", "description": "Group id: a UUID — the id column of list_groups (look a name up there)" });
    let match_after = json!({
        "type": "object",
        "description": "resume past the previous page's last match: copy {weight, subject, label, object} verbatim from it, plus context_id too when targeting several contexts. total stays constant across pages",
        "properties": {
            "weight": { "type": "number" },
            "subject": { "type": "string" },
            "label": { "type": "string" },
            "object": { "type": "string" },
            "context_id": { "type": "string", "description": "required when targeting several contexts (context_ids/group_ids); omit for a single context" }
        },
        "required": ["weight", "subject", "label", "object"]
    });
    let tools = vec![
        (
            "list_contexts",
            "Routing directory: every `context`'s id, name, description, stats (counts, top concepts, label sample), and usage counters (reads/empty_reads/writes, last-used times). Pick the search/ingest target here yourself; the row's id is what every other tool's context argument takes.",
            object_schema(
                json!({
                    "limit": { "type": "integer", "minimum": 0, "description": "page size, keyset-paged by (name, id) (default/ceiling 1000)" },
                    "after": { "type": "string", "description": "only contexts sorting strictly after this name; pass the previous page's last row's name (with after_id) to resume exactly" },
                    "after_id": { "type": "string", "description": "the previous page's last row's id, beside after — names are not unique, so the id breaks ties" },
                    "pinned": { "type": "boolean", "description": "only contexts with this pinned state" }
                }),
                &[],
            ),
        ),
        (
            "create_context",
            "Create a `context`; the response row carries the server-minted id every other tool takes. One `context` = one 文脈: one spelling, one referent — different things sharing a spelling get separate `contexts`. The description drives routing; say concretely what the `context` covers. Names are display strings, not unique — creating a name again mints a second, distinct context.",
            object_schema(
                json!({
                    "name": { "type": "string", "description": "display name (free-form, not unique)" },
                    "description": { "type": "string" },
                    "pinned": { "type": "boolean", "description": "keep resident (always-hot contexts like glossaries)" },
                    "dice_floor": { "type": "number", "description": "fuzzy-entry floor (default 0.3)" },
                    "semantic_floor": { "type": "number", "description": "semantic-entry floor (default 0.35)" }
                }),
                &["name"],
            ),
        ),
        (
            "update_context",
            "Update description / pinned / dice_floor / semantic_floor.",
            object_schema(
                json!({
                    "context_id": { "type": "string", "description": "Context id: a UUID — the id column of list_contexts (look a name up there)" },
                    "description": { "type": "string" },
                    "pinned": { "type": "boolean", "description": "omit to leave unchanged" },
                    "dice_floor": { "type": "number", "description": "omit to leave unchanged" },
                    "semantic_floor": { "type": "number", "description": "omit to leave unchanged" }
                }),
                &["context_id"],
            ),
        ),
        (
            "delete_context",
            "Delete a `context` and its files (irreversible).",
            object_schema(
                json!({ "context_id": { "type": "string", "description": "Context id: a UUID — the id column of list_contexts (look a name up there)" } }),
                &["context_id"],
            ),
        ),
        (
            "rename_context",
            "Rename a `context` (admin role): a display-name change and nothing else — the id, the files, every path, every `group` membership, and every grant stay put (they all hold the id, never the name). Names are not unique, so the destination may already be in use.",
            object_schema(
                json!({
                    "context_id": { "type": "string", "description": "Context id: a UUID — the id column of list_contexts (look a name up there)" },
                    "to": { "type": "string", "description": "the new display name" }
                }),
                &["context_id", "to"],
            ),
        ),
        (
            "list_groups",
            "Group directory: every `group`'s id, name, description, member `context` ids, and child `group` ids. A `group` bundles `contexts` (many-to-many) and may nest child `groups` up to 3 levels (cycles refused) — organize related `contexts` under one name. The row's id is what every other group tool's group_id argument takes; names are labels and need not be unique. A `group` and a `context` may share the same name without conflict.",
            object_schema(
                json!({
                    "limit": { "type": "integer", "minimum": 0, "description": "page size, keyset-paged by (name, id) (default/ceiling 1000)" },
                    "after": { "type": "string", "description": "only groups sorting strictly after this name; pass the previous page's last row's name (with after_id) to resume exactly" },
                    "after_id": { "type": "string", "description": "the previous page's last row's id, beside after — names are not unique, so the id breaks ties" }
                }),
                &[],
            ),
        ),
        (
            "create_group",
            "Create a `group` bundling `contexts` (by id) and, optionally, child `groups` (nesting: at most 3 `groups` tall, never cyclic; each set holds at most 1000 entries — past that, split into nested child `groups`). Answers the new row, whose id the other group tools take. The name need not be unique. Every listed `context` and child `group` must already exist; membership never dangles — deleting a `context` or a `group` drops it from every `group`.",
            object_schema(
                json!({
                    "name": { "type": "string", "description": "the group's display name" },
                    "description": { "type": "string" },
                    "context_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "initial member context ids (the id column of list_contexts)"
                    },
                    "group_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "initial child group ids (the id column of list_groups)"
                    }
                }),
                &["name"],
            ),
        ),
        (
            "update_group",
            "Update a `group`'s description and/or membership. add_context_ids/remove_context_ids and add_group_ids/remove_group_ids are deltas against the current members, not a replacement list; an id in both ends up a member. Added `contexts` and child `groups` must exist; removing a non-member is a no-op; nesting stays at most 3 `groups` tall and acyclic, and the resulting membership at most 1000 member `contexts` and 1000 child `groups` (removals apply first, so one request can trade members within the cap).",
            object_schema(
                json!({
                    "group_id": group,
                    "description": { "type": "string", "description": "omit to leave unchanged" },
                    "add_context_ids": { "type": "array", "items": { "type": "string" }, "description": "context ids (the id column of list_contexts) to add" },
                    "remove_context_ids": { "type": "array", "items": { "type": "string" }, "description": "context ids to remove" },
                    "add_group_ids": { "type": "array", "items": { "type": "string" }, "description": "child group ids (the id column of list_groups) to add" },
                    "remove_group_ids": { "type": "array", "items": { "type": "string" }, "description": "child group ids to remove" }
                }),
                &["group_id"],
            ),
        ),
        (
            "delete_group",
            "Delete a `group` (irreversible). Only the bundling goes; the member `contexts`, the child `groups`, and their data are untouched — parents naming the `group` just drop the child.",
            object_schema(json!({ "group_id": group }), &["group_id"]),
        ),
        (
            "rename_group",
            "Rename a `group` (admin role): a display-name change and nothing else — the id, the file, and every parent bundling it stay put. Names are not unique, so the destination may already be in use.",
            object_schema(
                json!({
                    "group_id": group,
                    "to": { "type": "string", "description": "the new name" }
                }),
                &["group_id", "to"],
            ),
        ),
        (
            "add_associations",
            "Write facts as a batch (one document = one call, up to 10,000 associations; split larger documents), a source id on every element; single-fact calls cost a full durable write each, so collect a document's facts first. Discipline: check spellings with resolve/resolve_label and reuse before minting; don't re-assert paraphrases within one document; negation = positive label + negative weight; make implicit membership an explicit edge; weave ordered procedures with the three edges 最初の工程/次の工程/工程 (details in get_protocol). All-or-nothing: a rejected batch writes nothing (`integrity: \"nothing_written\"` in the error), and a rejection lists every offending `associations[i].field` as a path-addressed issue. Correct exactly those fields in your own copy of the batch and resend the COMPLETE batch — never delete an item to work around a rejection, never invent a fact that was not already there, and never call add_associations again for just the fixed items (that would silently omit everything else). If store_passages for the same source also runs, note it is a SEPARATE write — a document's facts can land while its passage store still fails, or vice versa; POST /import is the only all-or-nothing per-source call across both. If this `context` has an installed schema (get_schema) in strict mode, a batch violating a relation's domain/range also refuses this way — issues[].kind is 'domain' or 'range', naming which side; in warn mode the same batch writes and the violations ride along in the success result's issues instead.",
            object_schema(
                json!({
                    "context_id": context,
                    "associations": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "subject": { "type": "string" },
                                "label": { "type": "string" },
                                "object": { "type": "string" },
                                "weight": { "type": "number" },
                                "source_id": { "type": "string", "description": "the source (document) id — the stable string you chose for this document. Re-posting under it adds weight rather than replacing: to replace a document use import with its passage and all its facts (an import without a passage deletes the stored passage and its annotations), or retract_source first, which deletes them too" },
                                "paragraph": { "type": "integer", "description": "zero-based paragraph position" }
                            },
                            "required": ["subject", "label", "object", "weight"]
                        }
                    }
                }),
                &["context_id", "associations"],
            ),
        ),
        (
            "store_passages",
            "Register the original text behind each source id. Always finish an ingest with this; answers ground in originals looked up from attributions. Optionally attach doc2query questions per source ({source: [{paragraph, question}]}, paragraph = 0-based blank-line-separated position in THAT text): questions a user might type whose answer is that paragraph, phrased away from its wording — they embed beside the paragraph and catch question-shaped queries the text's own vector misses. Optionally attach section markers per source ({source: [{paragraph, section}]}, same paragraph numbering): a marker names where its section starts and the section implicitly governs every paragraph after it until the next marker or the passage's end — citation and every association read label their paragraph with the section that governs it. Optionally attach typed citation locators per source ({source: [{paragraph, locator: {kind, value}}]}, same paragraph numbering): a page/slide/sheet/table position — independent of section, and unlike it, naming only that exact paragraph, never extending to the next one. Optionally attach source metadata: tags ({source: [tag]}) and a document date ({source: epoch seconds} in dates) — search_passages can then pre-filter by tag and time; the server stamps stored_at itself. Storage replaces per source wholesale, metadata included. All-or-nothing: a rejected call writes nothing (`integrity: \"nothing_written\"`), and a rejection lists every offending path — `passages['src']`, `questions['src'][i].question`, `sections['src'][i].section`, `locators['src'][i].locator`, `tags['src'][i]`, `dates['src']` — as a path-addressed issue naming the source AND the item index. Correct exactly those fields and resend the COMPLETE call (every source, every question/section/locator/tag) rather than deleting an item or resending only the fixed ones — a partial resend silently drops whatever this call would have replaced wholesale.",
            object_schema(
                json!({
                    "context_id": context,
                    "passages": { "type": "object", "additionalProperties": { "type": "string" }, "description": "source → text" },
                    "questions": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "paragraph": { "type": "integer" },
                                    "question": { "type": "string" }
                                },
                                "required": ["paragraph", "question"]
                            }
                        }
                    },
                    "sections": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "paragraph": { "type": "integer" },
                                    "section": { "type": "string" }
                                },
                                "required": ["paragraph", "section"]
                            }
                        }
                    },
                    "locators": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "paragraph": { "type": "integer" },
                                    "locator": {
                                        "type": "object",
                                        "properties": {
                                            "kind": { "type": "string", "description": "e.g. \"page\", \"slide\", \"sheet\", \"table\"" },
                                            "value": { "type": "string", "description": "e.g. \"12\", \"A1:C4\"" }
                                        },
                                        "required": ["kind", "value"]
                                    }
                                },
                                "required": ["paragraph", "locator"]
                            }
                        }
                    },
                    "tags": {
                        "type": "object",
                        "additionalProperties": { "type": "array", "items": { "type": "string" } },
                        "description": "source → tags (≤32 per source, ≤128 bytes each)"
                    },
                    "dates": {
                        "type": "object",
                        "additionalProperties": { "type": "integer" },
                        "description": "source → the document's own date (epoch seconds) — time filters prefer it over the server's stored_at stamp"
                    }
                }),
                &["context_id", "passages"],
            ),
        ),
        (
            "lookup_passages",
            "Fetch the passages behind attribution source ids — the answer-from-originals half of retrieval. All of each source's readers' notes, on its paragraphs and on the whole source, come back under `annotations`, keyed by source id (newest first, at most 10 per source; `annotations_omitted` counts the rest) — comments, never part of the passage.",
            object_schema(
                json!({
                    "context_id": context,
                    "source_ids": { "type": "array", "items": { "type": "string" }, "description": "source ids — the source_id of an attribution or hit" }
                }),
                &["context_id", "source_ids"],
            ),
        ),
        (
            "list_sources",
            "Source ids with registered passages — targets for retract_source / lookup_passages, inventory for diff sync. Keyset-paged by id; total above the returned count means more pages. Each of `entries` is one source: its id, plus its metadata — stored_at (server-stamped epoch seconds), date (user-supplied), tags — absent keys mean the source has none.",
            object_schema(
                json!({
                    "context_id": context,
                    "limit": { "type": "integer", "minimum": 0, "description": "page size (default/ceiling 1000)" },
                    "after": { "type": "string", "description": "only ids sorting strictly after this one" },
                    "prefix": { "type": "string", "description": "only ids starting with this text" }
                }),
                &["context_id"],
            ),
        ),
        (
            "resolve",
            "Resolve free wording to stored concept names (normalized entry, absorbs typos). The retrieval entry: use the canonical names it returns as origins for explore/activate. Each candidate says how it matched (kind: exact/alias = the cue IS a stored spelling; containment/fuzzy = it merely overlaps one) and carries a gloss of its heaviest facts — read the gloss before adopting a lookalike (京都 scores 0.67 against 東京都; the glosses tell them apart). Top candidates also carry their declared types when the `context` has an installed schema. Empty → reword, or lower dice_floor (e.g. 0.2) and retry.",
            object_schema(
                json!({
                    "context_id": context,
                    "cue": { "type": "string" },
                    "dice_floor": { "type": "number", "description": "one-call override of the fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the semantic floor" },
                    "limit": { "type": "integer", "minimum": 0, "description": "max candidates (default/ceiling 1000)" }
                }),
                &["context_id", "cue"],
            ),
        ),
        (
            "resolve_label",
            "resolve, for relation labels. Use before writes (check before mint) and to pick query labels.",
            object_schema(
                json!({
                    "context_id": context,
                    "cue": { "type": "string" },
                    "dice_floor": { "type": "number", "description": "one-call override of the fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the semantic floor" },
                    "limit": { "type": "integer", "minimum": 0, "description": "max candidates (default/ceiling 1000)" }
                }),
                &["context_id", "cue"],
            ),
        ),
        (
            "explain_resolve",
            "Why didn't (or did) a concept come back for a cue — one call instead of re-running resolve with varied floors and cross-referencing by hand. Name the cue AND the concept you expected; the answer is the first verdict that applies: not_in_vocabulary (nearest stored spellings attached — register an alias?), cue_resolved_exactly (the cue IS another stored spelling; the exact tier answers alone), below_floor (its actual score vs the dice_floor in effect — the floor that would have shown it), below_cutoff (passed the floor, lost on limit), semantic_not_run / semantic_below_floor (whether the fallback tier joined, and its gloss cosine vs the semantic floor when it did), or served. Pass the same overrides as the resolve call being questioned.",
            object_schema(
                json!({
                    "context_id": context,
                    "cue": { "type": "string" },
                    "expected": { "type": "string", "description": "the concept you expected among the candidates" },
                    "dice_floor": { "type": "number", "description": "one-call override of the fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the semantic floor" },
                    "limit": { "type": "integer", "minimum": 0, "description": "max candidates (default/ceiling 1000)" }
                }),
                &["context_id", "cue", "expected"],
            ),
        ),
        (
            "explain_resolve_label",
            "explain_resolve, for relation labels.",
            object_schema(
                json!({
                    "context_id": context,
                    "cue": { "type": "string" },
                    "expected": { "type": "string", "description": "the label you expected among the candidates" },
                    "dice_floor": { "type": "number", "description": "one-call override of the fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the semantic floor" },
                    "limit": { "type": "integer", "minimum": 0, "description": "max candidates (default/ceiling 1000)" }
                }),
                &["context_id", "cue", "expected"],
            ),
        ),
        (
            "describe",
            "A concept's outline: which labels carry how many facts, per role, plus its declared types when the `context` has an installed schema. Check a hub here first, then query just the labels you need — never pull a whole profile blind.",
            object_schema(
                json!({ "context_id": context, "concept": { "type": "string" } }),
                &["context_id", "concept"],
            ),
        ),
        (
            "query",
            "Position-pinned search. subject/label/object each take a string or an array (array = match any); at least one of the three must be given — leaving all three out is refused rather than matching everything. subject_types/object_types further narrow by declared entity type (is_a-expanded) when the `context` has an installed schema — a filter, never a substitute for pinning a position, and an empty result on a schema-free `context`. Outline with describe, then narrow by label. Targets one `context` (`context_id`) or several at once (`context_ids` and/or `group_ids`) — cross-`context` matches carry their `context_id` and `context_name`, and past the limit the strongest |weight| survives (weights share one scale).",
            require_any_of(
                search_target_schema(
                    json!({
                        "subject": { "type": ["string", "array"] },
                        "label": { "type": ["string", "array"] },
                        "object": { "type": ["string", "array"] },
                        "subject_types": { "type": ["string", "array"], "description": "filter: subject's declared type(s), is_a-expanded" },
                        "object_types": { "type": ["string", "array"], "description": "filter: object's declared type(s), is_a-expanded" },
                        "since": { "type": "integer", "minimum": 0, "description": "assertion-time window start, epoch seconds, half-open [since, until): only facts an in-window-dated source attests, weights from those attributions alone. Single context only" },
                        "until": { "type": "integer", "minimum": 0, "description": "assertion-time window end (exclusive), epoch seconds. until alone = as-of (knowledge available by then). Single context only" },
                        "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" },
                        "after": match_after
                    }),
                    &[],
                ),
                json!([
                    { "required": ["subject"] },
                    { "required": ["label"] },
                    { "required": ["object"] },
                ]),
            ),
        ),
        (
            "recall",
            "Every association touching the cue, whatever its position. Use query when the role matters. Targets one `context` (`context_id`) or several at once (`context_ids` and/or `group_ids`) — cross-`context` matches carry their `context_id` and `context_name`, and past the limit the strongest |weight| survives (weights share one scale).",
            search_target_schema(
                json!({
                    "cue": { "type": "string" },
                    "since": { "type": "integer", "minimum": 0, "description": "assertion-time window start, epoch seconds, half-open [since, until). Single context only" },
                    "until": { "type": "integer", "minimum": 0, "description": "assertion-time window end (exclusive), epoch seconds. until alone = as-of. Single context only" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" },
                    "after": match_after
                }),
                &["cue"],
            ),
        ),
        (
            "activate",
            "Spread activation from origins, strongest first (path shows the route). The main tool for gathering related knowledge. strength orders within one call only.",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": { "type": "array", "items": { "type": "string" } },
                    "decay": { "type": "number", "description": "default 0.5" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 20" },
                    "since": { "type": "integer", "minimum": 0, "description": "assertion-time window start, epoch seconds, half-open [since, until): out-of-window evidence neither ranks nor conducts activation" },
                    "until": { "type": "integer", "minimum": 0, "description": "assertion-time window end (exclusive), epoch seconds. until alone = as-of" }
                }),
                &["context_id", "origins"],
            ),
        ),
        (
            "paths",
            "How are two concepts related? Every simple path from an origin to a target, shortest first — the whole concept trail plus each hop's association with its citations. Within one length, the reliablest chain (largest weakest-link |sum|) ranks first. capped=true means enumeration hit the server budget, so total is a lower bound.",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": { "type": "array", "items": { "type": "string" } },
                    "targets": { "type": "array", "items": { "type": "string" } },
                    "max_depth": { "type": "integer", "minimum": 0, "description": "hop ceiling per trail; default and max 10 (larger values are clamped, not refused)" },
                    "limit": { "type": "integer", "minimum": 0, "description": "max trails (default 10, capped at 100)" }
                }),
                &["context_id", "origins", "targets"],
            ),
        ),
        (
            "explore",
            "Exhaustive structural walk with hop distances, for unranked neighborhood views. Truncation keeps the nearest hops (watch total).",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": { "type": "array", "items": { "type": "string" } },
                    "max_depth": { "type": "integer", "minimum": 0, "description": "hop ceiling; default and max 10 (larger values are clamped, not refused)" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" },
                    "since": { "type": "integer", "minimum": 0, "description": "assertion-time window start, epoch seconds, half-open [since, until): an edge no in-window source attests neither reports nor bridges" },
                    "until": { "type": "integer", "minimum": 0, "description": "assertion-time window end (exclusive), epoch seconds. until alone = as-of" },
                    "after": {
                        "type": "object",
                        "description": "resume past the previous page's last recollection — copy every field verbatim from it. total stays constant across pages",
                        "properties": {
                            "distance": { "type": "integer" },
                            "subject": { "type": "string" },
                            "label": { "type": "string" },
                            "object": { "type": "string" }
                        },
                        "required": ["distance", "subject", "label", "object"]
                    }
                }),
                &["context_id", "origins"],
            ),
        ),
        (
            "changes",
            "What changed in this `context` since a cursor? Content-change events (associations_added, source_stored/retracted, aliases, schema_updated), aggregated per write call — a bulk import is one associations_added, never one event per line, though one call can emit several types. Omit since to start tailing (empty page + the cursor to poll from, right after a full sync). more=true means poll again immediately. A 410 stale_cursor means the position is gone (restart, recreate, or too far behind) — full resync, then tail from a fresh cursor.",
            object_schema(
                json!({
                    "context_id": context,
                    "since": { "type": "string", "description": "the opaque cursor a previous page's next handed back" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" }
                }),
                &["context_id"],
            ),
        ),
        (
            "list_labels",
            "The relation vocabulary (canonical only). Read it before extracting to avoid spelling forks. Keyset-paged by label; total above the returned count means more pages.",
            object_schema(
                json!({
                    "context_id": context,
                    "limit": { "type": "integer", "minimum": 0, "description": "page size (default/ceiling 1000)" },
                    "after": { "type": "string", "description": "only labels sorting strictly after this one" },
                    "prefix": { "type": "string", "description": "only labels starting with this text" }
                }),
                &["context_id"],
            ),
        ),
        (
            "get_aliases",
            "Registered aliases (alias → canonical), paged across both namespaces — concepts first, then labels. total above the returned count means more pages; continue with after = 'concept:<alias>' or 'label:<alias>' (the last entry shown).",
            object_schema(
                json!({
                    "context_id": context,
                    "limit": { "type": "integer", "minimum": 0, "description": "page size (default/ceiling 1000)" },
                    "after": { "type": "string", "description": "'concept:<alias>' or 'label:<alias>' — the last entry of the previous page" },
                    "prefix": { "type": "string", "description": "only aliases (in either namespace) starting with this text" }
                }),
                &["context_id"],
            ),
        ),
        (
            "add_aliases",
            "Point alternate spellings at canonical names (entry-only; results always return canonicals). The fix when live wording misses. Cannot join two existing concepts — that would be a merge, which is rebuild territory.",
            object_schema(
                json!({
                    "context_id": context,
                    "concepts": { "type": "object", "additionalProperties": { "type": "string" }, "description": "alias → canonical" },
                    "labels": { "type": "object", "additionalProperties": { "type": "string" }, "description": "alias → canonical" }
                }),
                &["context_id"],
            ),
        ),
        (
            "remove_aliases",
            "Withdraw mis-registered alias spellings (exact spellings, per namespace). The spelling stops resolving and is free to re-register; canonicals and their knowledge are untouched. Canonical names are refused — removal cannot unname a record.",
            object_schema(
                json!({
                    "context_id": context,
                    "concepts": { "type": "array", "items": { "type": "string" }, "description": "alias spellings to withdraw" },
                    "labels": { "type": "array", "items": { "type": "string" }, "description": "alias spellings to withdraw" }
                }),
                &["context_id"],
            ),
        ),
        (
            "get_schema",
            "The installed schema document (entity types, relation domain/range constraints, and enforcement mode), or a 404 distinguishing 'no schema installed' from 'no such `context`'.",
            object_schema(json!({ "context_id": context }), &["context_id"]),
        ),
        (
            "put_schema",
            "Install a schema document wholesale (no delta form; a retry after any failure is always safe). off leaves every write unenforced; warn lets a domain/range-violating write through and reports the violations back (issues[], on add_associations and import alike); strict refuses the whole write before anything lands, the same nothing_written shape a shape-invalid source file already gets. types/relations are keyed by name; a type's is_a names direct parents (cycles and >8-deep chains refuse); a relation's domain/range each cap at 64 type names. The relation label 'schema:type' is reserved for type assertions and refuses here if named directly.",
            object_schema(
                json!({
                    "context_id": context,
                    "type": { "type": "string", "enum": ["schema"], "description": "what this document is — always \"schema\"" },
                    "version": { "type": "string", "description": "the format revision, a date (currently \"2026-11-13\"); omit it to mean the running server's own" },
                    "mode": { "type": "string", "enum": ["off", "warn", "strict"] },
                    "closed_labels": { "type": "boolean", "description": "when true, an association whose label has no relation entry here refuses too, not just a domain/range mismatch" },
                    "types": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "properties": { "is_a": { "type": "array", "items": { "type": "string" }, "description": "direct parent type names" } }
                        },
                        "description": "entity type name -> its declaration"
                    },
                    "relations": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "properties": {
                                "domain": { "type": "array", "items": { "type": "string" }, "description": "types (or a subtype) the subject must have; empty means unconstrained" },
                                "range": { "type": "array", "items": { "type": "string" }, "description": "types (or a subtype) the object must have; empty means unconstrained" }
                            }
                        },
                        "description": "relation label -> its domain/range declaration"
                    }
                }),
                &[
                    "context_id",
                    "type",
                    "mode",
                    "closed_labels",
                    "types",
                    "relations",
                ],
            ),
        ),
        (
            "promote",
            "Graph-path memory promotion (docs/promotion.html, ADR 0018): move the named source ids from this (scratch) `context` into an established destination `context`, WITHOUT re-extraction — the transfer is the export/import round trip in one call. Each source moves whole (passage, date, tags, its share of every association's weight; aliases ride exactly when their canonical is live in the promoted slice, and aliases_dropped counts the rest), source ids survive so promoted citations still name the originating session, and applying is per-source retract-then-apply — re-promoting the same sources is idempotent. The destination must already exist (never created here) and its own schema judges the incoming sources. Every named source must exist in the scratch or the request refuses whole, path-addressed, nothing written. After a real apply the destination's consolidation audit (all three checks, default ceilings) rides back under `audit` — CANDIDATES to judge, never applied; `audit: false` skips it, and `audit_skipped` names why when it could not run (the sources are already durable by then). dry_run=true previews the same response shape (`batches`) with nothing written and no audit. What stays yours: choosing WHICH sources to promote (review first), judging the audit's candidates, and retiring the promoted scratch afterwards (retract_source) — forgetting is always explicit.",
            object_schema(
                json!({
                    "context_id": context,
                    "into": { "type": "string", "description": "the destination context's id (the id column of list_contexts, not its name) — must already exist" },
                    "source_ids": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "the scratch source ids to promote — every one must exist here" },
                    "audit": { "type": "boolean", "description": "run the destination's consolidation audit after the apply (default true; dry_run never audits)" },
                    "dry_run": { "type": "boolean", "description": "preview only — report the same response shape (`batches`), write nothing, no audit" }
                }),
                &["context_id", "into", "source_ids"],
            ),
        ),
        (
            "retract_source",
            "Withdraw one source's (document's) contributions from graph and passage store. Retracting deletes the source's annotations, so to update a document re-import it instead: that replaces it in one call and keeps its annotations when the re-import carries a passage (one without a passage deletes them). Without the admin role import needs, read list_annotations first, retract the old version, re-ingest the new, and re-post the notes that still hold: each becomes your key's note, dated now, and needs the paragraph number its text has in the new passage. Concepts and edges remain; only weights come down. dry_run=true previews the same {associations_touched, passage_removed} with nothing written. Full erasure (the withdrawn bytes physically off disk) is retract, then compact.",
            object_schema(
                json!({
                    "context_id": context,
                    "source_id": { "type": "string" },
                    "dry_run": { "type": "boolean", "description": "preview only — report what would be withdrawn, write nothing" }
                }),
                &["context_id", "source_id"],
            ),
        ),
        (
            "annotate_passage",
            "Leave a note on a stored passage — the whole source, or one paragraph (0-based, as cite_passage and search hits number them) — without changing the passage itself. Use it to record what you learned while reading: that a paragraph is outdated, ambiguous, contradicted elsewhere, or easy to misread, and what the right reading is. The note is your comment, never source text: later readers see it beside the passage in an `annotations` field (cite_passage, search_passages, lookup_passages, retrieve, assemble_evidence) and in list_annotations, and must not cite it as the document. It records the text it was written against; if the source is later re-stored or re-imported with different wording, the note survives and reads back stale: true. Needs write access.",
            object_schema(
                json!({
                    "context_id": context,
                    "source_id": { "type": "string" },
                    "paragraph": { "type": "integer", "minimum": 0, "description": "0-based paragraph; omit to annotate the whole source" },
                    "body": { "type": "string", "description": "the note (at most 4096 bytes)" }
                }),
                &["context_id", "source_id", "body"],
            ),
        ),
        (
            "list_annotations",
            "The annotations on one source: id, paragraph (null = the whole source), body, created_at (epoch seconds), author (the API key that wrote it, null when auth is off), and stale — true when the annotated text has changed since the note was written.",
            object_schema(
                json!({
                    "context_id": context,
                    "source_id": { "type": "string" }
                }),
                &["context_id", "source_id"],
            ),
        ),
        (
            "delete_annotation",
            "Delete one annotation by id (from list_annotations). deleted: false means no annotation had that id and nothing changed. Annotations cannot be edited: to correct one, delete it and annotate again. Needs write access.",
            object_schema(
                json!({
                    "context_id": context,
                    "annotation_id": { "type": "string" }
                }),
                &["context_id", "annotation_id"],
            ),
        ),
        (
            "retract_association",
            "Withdraw one (subject, label, object) association outright — every source's contribution to that one edge, where retract_source would discard a whole document's. The surgical correction for a fact that should never have been asserted (an extraction error, a merge mistake). A fact that is merely CONTESTED wants a negative-weight assertion instead, which preserves the dispute as evidence. Names resolve through aliases; `retracted: false` means the triple named no live edge and nothing changed. The edge row stays visible at weight 0 until compaction; re-asserting the triple later just works.",
            object_schema(
                json!({
                    "context_id": context,
                    "subject": { "type": "string" },
                    "label": { "type": "string" },
                    "object": { "type": "string" }
                }),
                &["context_id", "subject", "label", "object"],
            ),
        ),
        (
            "search_passages",
            "Paragraph search over registered passages: a lexical lane (bigram BM25) fused with a semantic lane (paragraph embeddings) where the server has them. The text lane for knowledge that never fit triples (order, conditions, discourse) — look here too when graph search comes up short. The semantic lane works best on declarative phrasing: rephrase the information need as a plausible ANSWER sentence, not a question (query \"SSO is included in the Enterprise plan\", not \"What plan includes SSO?\") — the guess only has to be shaped like the text you hope to find. Optional source filters run BEFORE the lanes: tags (any-of, on tags stored with the source) and a half-open time window [since, until) in epoch seconds over each source's date ?? stored_at — sources with neither timestamp, or no tags, never match the respective filter kind. The result is {plan, hits}: each hit names its paragraph (source + paragraph) and reports per-lane rank/score in `lanes` (a hit only the vector lane surfaced is exactly the paraphrase case the lexical lane cannot see), and `plan` says per searched `context` whether each lane actually ran — and why not when it did not (embeddings off, nothing embedded yet, model or vector width changed, provider refused) — plus the vector lane's effective cosine floor and, under a filter, how many sources were eligible of how many stored; check it before reading empty hits as \"not in the corpus\". Targets one `context` (`context_id`) or several at once (`context_ids` and/or `group_ids`) — cross-`context` hits carry their `context_id` and `context_name` and interleave by per-`context` rank; scores compare within one `context` only. On each hit, readers' notes on the paragraph or its whole source ride beside the text in `annotations` (newest first, at most 10; `annotations_omitted` counts the rest) — comments, never part of the citation.",
            search_target_schema(
                json!({
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 5" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the vector lane's cosine floor (0-1); floors only the semantic lane — BM25-only hits still return" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "only sources carrying at least one of these tags may answer" },
                    "since": { "type": "integer", "minimum": 0, "description": "only sources whose date ?? stored_at is at or after this (epoch seconds)" },
                    "until": { "type": "integer", "minimum": 0, "description": "only sources whose date ?? stored_at is strictly before this (epoch seconds)" }
                }),
                &["query"],
            ),
        ),
        (
            "search_communities",
            "Global search over a `context`'s community-summary artifact (built offline by `taguru communities`): ranked LLM summaries of densely connected concept clusters — for corpus-overview questions (\"what are the main themes?\") that passage and graph search answer poorly. Each hit names its community_id, the matched summary paragraph, hierarchy level (0 = finest), member concepts with strengths, concept_count, and fingerprint. community_id (L0-3) is valid only within the analysis that built the artifact — a re-run can give it to a different cluster — so compare fingerprint to recognize a community across re-runs. The response's `stale` flag means the source graph moved since derivation — the summaries describe an older graph, served honestly rather than withheld. The artifact is an ordinary `context` (by default the id derived from `context`'s own id, named '{name}::communities'; `derived_id` overrides, for artifacts built with --into — a scoped key needs the artifact's id in its grant too); a missing artifact is a refusal naming the build command, never an empty result. One `context` per call.",
            object_schema(
                json!({
                    "context_id": context,
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 5" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the artifact's vector-lane cosine floor (0-1)" },
                    "derived_id": { "type": "string", "description": "the artifact context's id (the id column of list_contexts); omitted means the default artifact of `context`" }
                }),
                &["context_id", "query"],
            ),
        ),
        (
            "assemble_evidence",
            "Opt-in evidence assembly: runs the same resolve/query/activate/search_passages/cite_passage fan-out `retrieve` runs, then normalizes every graph association, graph activation, passage hit, and (opt-in) community hit into one ranked, deduplicated, citation-complete package under an explicit byte/token/item budget — for a caller that will hand the result to an external answer model with a bounded context window, unlike `retrieve`'s raw, unranked results. `origins` and `labels` share `retrieve`'s own contract; the passage/community lanes search `text_fallback_query` when given, otherwise `origins` joined with '; '. Contradictory and corroborating evidence are both preserved intentionally — never silently collapsed to a majority view or a single opaque count. `budget` bounds the response (defaults: 40 items, 64 KiB, ~4000 estimated tokens); a budget too small for even the smallest candidate still answers 200 with an empty package and every candidate accounted for under `omitted`/`omitted_total`/`omitted_by_reason`, never an error. `plan` reports which lanes ran and why not when they did not, plus the selection/reranker trace. `rerank` optionally reorders the pool through a server-configured reranker (may only reorder — never adds, drops, or edits a candidate); with no `TAGURU_RERANK_URL`/`_MODEL` configured, or on any provider failure, selection stays fully deterministic and `plan.reranker.reason` names why in a fixed, machine-readable vocabulary — never a call-ending error. Does not change `retrieve` or any direct endpoint's behavior. Passage items and citations carry readers' notes in `annotations`, as search_passages and cite_passage do, and the notes count toward the budget.",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": {
                        "type": ["string", "array"],
                        "items": { "type": "string" },
                        "description": "cue(s) to resolve into anchors"
                    },
                    "labels": {
                        "type": ["string", "array"],
                        "items": { "type": "string" },
                        "description": "relation labels to query on, alongside the always-run activate"
                    },
                    "dice_floor": { "type": "number", "description": "one-call override of the resolve fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the resolve/search/communities semantic floor" },
                    "resolve_limit": { "type": "integer", "minimum": 0, "description": "max resolve candidates per origin (default/ceiling 1000)" },
                    "activate_decay": { "type": "number", "description": "activate's decay (default 0.5)" },
                    "activate_limit": { "type": "integer", "minimum": 0, "description": "activate's limit (default 20)" },
                    "text_fallback_query": { "type": "string", "description": "passage/community lanes' query text; omitted means 'origins' joined with '; '" },
                    "search_limit": { "type": "integer", "minimum": 0, "description": "the passage/community search calls' limit (default 5, ceiling 200)" },
                    "include_communities": { "type": "boolean", "description": "also search the context's derived community-summary artifact (default false); no artifact is a degrade (plan.lanes.communities.ran = false), never a refusal" },
                    "budget": {
                        "type": "object",
                        "description": "three independent hard ceilings on the returned package; an omitted field takes its own default",
                        "properties": {
                            "max_items": { "type": "integer", "minimum": 0, "description": "default 40, ceiling 1000" },
                            "max_bytes": { "type": "integer", "minimum": 0, "description": "default 65536 (64 KiB), ceiling 1048576 (1 MiB)" },
                            "max_tokens": { "type": "integer", "minimum": 0, "description": "default 4000, an estimate — no separate ceiling beyond max_items/max_bytes" }
                        }
                    },
                    "rerank": {
                        "type": "object",
                        "description": "opts into reordering the pool through a configured reranker (ADR 0006 §12); when absent, when no provider is configured, or on any failure, selection stays fully deterministic and plan.reranker.reason names why",
                        "properties": {
                            "model": { "type": "string", "description": "pins the call to this exact model; a mismatch with the configured provider degrades with reason 'model_mismatch'" }
                        }
                    }
                }),
                &["context_id", "origins"],
            ),
        ),
        (
            "explain_search",
            "Why didn't (or did) a source appear in search_passages — one call instead of orchestrating search, citations, and lowered limits by hand. Name the query AND the source (optionally which paragraph) you expected; the answer is the first verdict that applies: not_stored (never ingested here, or retracted), filtered_out (the request's tags/since/until filter excludes the source — the search never considered it), no_term_overlap (the query's terms and the paragraph's terms side by side, as strings — the spelling-mismatch case: stored under 酒蔵, you searched 酒造 — register an alias or reword), below_cutoff (its actual rank, the score cutoff at your limit, and a verified limit that reaches it), or served (its rank — it WAS there). Evidence carries per-term tf/df/BM25 contributions and the vector lane's cosine or the reason that lane never ran. Pass the SAME tags/since/until as the search being explained, or the explanation accounts for a call nobody made. One `context` per call.",
            object_schema(
                json!({
                    "context_id": context,
                    "query": { "type": "string" },
                    "source_id": { "type": "string", "description": "the source you expected among the hits" },
                    "paragraph": { "type": "integer", "description": "zero-based paragraph position; omitted picks the source's best showing" },
                    "limit": { "type": "integer", "minimum": 0, "description": "the search call being explained (default 5)" },
                    "semantic_floor": { "type": "number", "description": "the floor override of the search call being explained — pass the same value" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "the tag filter of the search call being explained — pass the same values" },
                    "since": { "type": "integer", "minimum": 0, "description": "the time window's inclusive start (epoch seconds) of the search call being explained" },
                    "until": { "type": "integer", "minimum": 0, "description": "the time window's exclusive end (epoch seconds) of the search call being explained" }
                }),
                &["context_id", "query", "source_id"],
            ),
        ),
        (
            "cite_passage",
            "Fetch one located, verbatim excerpt from a registered source by paragraph position: the citation counterpart of lookup_passages' whole-document dereference. Returns the exact paragraph text plus source_id, section, and typed locator (page/slide/sheet/table position) provenance; readers' notes on the paragraph or its whole source ride beside the text in `annotations` (newest first, at most 10; `annotations_omitted` counts the rest) — comments, never part of the citation.",
            json!({
                "type": "object",
                "properties": {
                    "context_id": context,
                    "source_id": { "type": "string", "description": "the source id — an attribution's or hit's source_id" },
                    "paragraph": { "type": "integer", "description": "zero-based paragraph position" },
                    "index": { "type": "integer", "description": "deprecated alias for `paragraph`; kept for pre-#35 callers, prefer `paragraph`" }
                },
                "required": ["context_id", "source_id"],
                "anyOf": [
                    { "required": ["paragraph"] },
                    { "required": ["index"] }
                ]
            }),
        ),
        (
            "retrieve",
            "The composed retrieval loop the SDKs' Context.retrieve() runs, as one call: resolve each origin cue to an anchor (auto-picking the top candidate; every candidate, gloss included, still comes back under resolved so a bad auto-pick is visible), describe each anchor, gather associations (query when labels pins the facets, activate always), fetch a citation for every located attribution, and optionally fall back to passage search. origins must already be extracted entity names, not a question — decomposing a question and phrasing a declarative text_fallback_query are the caller's job. citations rides back as a list of {source_id, paragraph, citation} (paragraphs missing a stored passage are silently skipped, same as the SDKs). When the fallback search ran, its hits land in passage_hits and its execution plan in search_plan (null when no fallback ran). Citations and passage hits carry readers' notes in `annotations`, as cite_passage and search_passages do.",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": {
                        "type": ["string", "array"],
                        "items": { "type": "string" },
                        "description": "cue(s) to resolve into anchors"
                    },
                    "labels": {
                        "type": ["string", "array"],
                        "items": { "type": "string" },
                        "description": "relation labels to query on, alongside the always-run activate"
                    },
                    "dice_floor": { "type": "number", "description": "one-call override of the resolve fuzzy floor" },
                    "semantic_floor": { "type": "number", "description": "one-call override of the resolve semantic floor" },
                    "resolve_limit": { "type": "integer", "minimum": 0, "description": "max resolve candidates per origin (default/ceiling 1000)" },
                    "auto_pick": { "type": "boolean", "description": "adopt each origin's top resolve candidate as its anchor; false uses the cue itself verbatim (default true)" },
                    "describe_first": { "type": "boolean", "description": "describe every anchor before gathering associations (default true)" },
                    "activate_decay": { "type": "number", "description": "activate's decay (default 0.5)" },
                    "activate_limit": { "type": "integer", "minimum": 0, "description": "activate's limit (default 20)" },
                    "fetch_citations": { "type": "boolean", "description": "resolve every located attribution into a cited passage (default true)" },
                    "text_fallback_query": { "type": "string", "description": "declarative-phrasing query for a search_passages fallback pass; omitted runs no fallback" },
                    "text_fallback_only_if_empty": { "type": "boolean", "description": "only run the fallback when no associations were gathered (default true)" },
                    "search_limit": { "type": "integer", "minimum": 0, "description": "the fallback search_passages call's limit (default 5)" }
                }),
                &["context_id", "origins"],
            ),
        ),
        (
            "refresh_embeddings",
            "After ingesting, re-embed what changed (servers with embeddings only): the glosses (name + graph `context`) of new or changed concepts and labels, and — where the server opted in — the stored paragraphs. Makes paraphrases and question-shaped cues land through resolve's semantic fallback and search_passages' vector lane.",
            object_schema(json!({ "context_id": context }), &["context_id"]),
        ),
        (
            "audit_vocabulary",
            "Vocabulary health check: lexical fork candidates (青嶺酒蔵/青嶺酒造) and semantic ones (創業年/設立年; needs embeddings). Candidates, not verdicts — same referent → alias onto one canonical; different things that will keep colliding → record one ordinary 別物/distinct_from fact (one direction suffices; it lands in both glosses and warns future resolves). Run at ingest milestones.",
            object_schema(
                json!({
                    "context_id": context,
                    "dice_floor": { "type": "number", "description": "lexical floor (default 0.6)" },
                    "cosine_floor": { "type": "number", "description": "semantic floor (default 0.6)" }
                }),
                &["context_id"],
            ),
        ),
        (
            "audit_consolidation",
            "Consolidation candidates (ADR 0012), one result per check named by `checks`: merge (spelling/synonym twins corroborated by shared live structure, types attached when a schema exists), contradiction (multiple live objects under one subject+label, ranked by how one-object the label usually is, rows dated; plus sign-contested edges with both sides' sources), staleness (facts whose latest assertion trails their own subject's newest, with an honest undatable count). CANDIDATES for review, never verdicts — judge each, then apply through ordinary writes (alias / retract / negative weight / re-import). Every candidate carries a `fingerprint` over its own evidence: judge once per fingerprint and reuse the judgment until it moves.",
            object_schema(
                json!({
                    "context_id": context,
                    "checks": { "type": "array", "minItems": 1, "items": { "type": "string", "enum": ["merge", "contradiction", "staleness"] }, "description": "required, non-empty: each check is a full-graph pass" },
                    "limit": { "type": "integer", "minimum": 0, "description": "per-check candidate ceiling (default 100, capped at 1000); totals stay exact" },
                    "after": { "type": "object", "additionalProperties": false, "properties": { "merge": { "type": "string" }, "contradiction": { "type": "string" }, "staleness": { "type": "string" } }, "description": "walk EVERY candidate of a check instead of taking its ranked first `limit`: per check, the `fingerprint` of the last candidate you received, or \"\" to start. A check given one answers in ascending fingerprint order; repeat with each page's last fingerprint until you hold `total` candidates" },
                    "evidence_cap": { "type": "integer", "minimum": 0, "description": "per-list merge evidence ceiling (default 20)" },
                    "dice_floor": { "type": "number", "description": "merge: lexical floor (default 0.6)" },
                    "cosine_floor": { "type": "number", "description": "merge: semantic floor (default 0.6)" },
                    "floor_secs": { "type": "integer", "minimum": 0, "description": "staleness: minimum gap in seconds (default 0)" }
                }),
                &["context_id", "checks"],
            ),
        ),
        (
            "audit_coverage",
            "Post-ingest audit: associations unreachable from origins (the document's main entities). Non-empty = membership edges are missing — add them before finishing.",
            object_schema(
                json!({
                    "context_id": context,
                    "origins": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" },
                    "after": {
                        "type": "object",
                        "description": "resume past the previous page's last match — copy every field verbatim from it. total stays constant across pages",
                        "properties": {
                            "weight": { "type": "number" },
                            "subject": { "type": "string" },
                            "label": { "type": "string" },
                            "object": { "type": "string" }
                        },
                        "required": ["weight", "subject", "label", "object"]
                    }
                }),
                &["context_id", "origins"],
            ),
        ),
        (
            "audit_drift",
            "Graph-vs-archive drift audit: three read-only checks in one call. Unsourced weight — edges carrying weight no named source explains, the residue plain associate() calls or an export/import round trip leave behind — worst-first, paginated, filterable with unsourced_floor. Dead-canonical aliases — alias spellings whose canonical concept or label has zero live edges left. Optionally (include_twins) the same lexical/semantic fork candidates audit_vocabulary finds. Run periodically to catch drift audit_coverage and audit_vocabulary don't: weight nothing ingested explains, and aliases pointing at names nothing uses anymore.",
            object_schema(
                json!({
                    "context_id": context,
                    "unsourced_floor": { "type": "number", "description": "minimum unsourced weight (by magnitude) to include; default: any amount at all" },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000" },
                    "after": {
                        "type": "object",
                        "description": "resume past the previous page's last unsourced match — copy every field verbatim from it. total stays constant across pages",
                        "properties": {
                            "weight": { "type": "number" },
                            "subject": { "type": "string" },
                            "label": { "type": "string" },
                            "object": { "type": "string" }
                        },
                        "required": ["weight", "subject", "label", "object"]
                    },
                    "include_twins": { "type": "boolean", "description": "also run the lexical/semantic fork-candidate sweep and include it as `twins` (default false — it's the same CPU-bound pairwise scan audit_vocabulary runs)" },
                    "dice_floor": { "type": "number", "description": "lexical floor (default 0.6); only used when include_twins is set" },
                    "cosine_floor": { "type": "number", "description": "semantic floor (default 0.6); only used when include_twins is set" }
                }),
                &["context_id"],
            ),
        ),
        (
            "audit_schema",
            "ADR 0009 schema audit: judges every live association against the installed schema document, surfacing what a `strict` flip would refuse without waiting for one — the pre-existing violations `strict` itself can never show (it only judges a write as it happens). Five candidates-not-verdicts lists in one call: violations (domain/range mismatches, paginated, worst-first), untyped_concepts (asserted no schema:type of their own), undeclared_types (asserted type names absent from `types`, always reported), unknown_labels (relation labels absent from `relations`, only when closed_labels is set), and reserved_alias_conflicts (a persisted label alias resolving to the reserved schema:type label). Never auto-applies a fix. 404 if the `context` has no installed schema.",
            object_schema(
                json!({
                    "context_id": context,
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000 — pages violations only" },
                    "after": {
                        "type": "object",
                        "description": "resume past the previous page's last violation — copy every field verbatim from it. total stays constant across pages",
                        "properties": {
                            "weight": { "type": "number" },
                            "subject": { "type": "string" },
                            "label": { "type": "string" },
                            "object": { "type": "string" }
                        },
                        "required": ["weight", "subject", "label", "object"]
                    }
                }),
                &["context_id"],
            ),
        ),
        (
            "validate_schema",
            "Dry-run of a PROPOSED schema document (same shape as put_schema's own arguments) against the live graph — never persisted, and reads the installed schema for no purpose (the proposed document alone drives the judgment, even in a `context` with none installed yet). The pre-flight before flipping mode to strict: run this first with the intended document to see every violations()/untyped_concepts/undeclared_types/unknown_labels finding it would produce once installed. Same response shape as audit_schema.",
            object_schema(
                json!({
                    "context_id": context,
                    "document": {
                        "type": "object",
                        "description": "the proposed schema document, same shape as put_schema's own arguments (type, version, mode, closed_labels, types, relations), never installed",
                        "properties": {
                            "type": { "type": "string", "enum": ["schema"], "description": "what this document is — always \"schema\"" },
                            "version": { "type": "string", "description": "the format revision, a date (currently \"2026-11-13\"); omit it to mean the running server's own" },
                            "mode": { "type": "string", "enum": ["off", "warn", "strict"] },
                            "closed_labels": { "type": "boolean" },
                            "types": {
                                "type": "object",
                                "additionalProperties": {
                                    "type": "object",
                                    "properties": { "is_a": { "type": "array", "items": { "type": "string" } } }
                                }
                            },
                            "relations": {
                                "type": "object",
                                "additionalProperties": {
                                    "type": "object",
                                    "properties": {
                                        "domain": { "type": "array", "items": { "type": "string" } },
                                        "range": { "type": "array", "items": { "type": "string" } }
                                    }
                                }
                            }
                        },
                        "required": ["type", "mode", "closed_labels", "types", "relations"]
                    },
                    "limit": { "type": "integer", "minimum": 0, "description": "default 100, capped at 1000 — pages violations only" },
                    "after": {
                        "type": "object",
                        "description": "resume past the previous page's last violation — copy every field verbatim from it. total stays constant across pages",
                        "properties": {
                            "weight": { "type": "number" },
                            "subject": { "type": "string" },
                            "label": { "type": "string" },
                            "object": { "type": "string" }
                        },
                        "required": ["weight", "subject", "label", "object"]
                    }
                }),
                &["context_id", "document"],
            ),
        ),
        (
            "flush",
            "Persist every dirty `context` to disk now; answers the flushed names (admin role). The backup handshake's first half: flush, then snapshot the data directory — the same discipline the operator docs describe, reachable by an agent tending its own memory.",
            object_schema(json!({}), &[]),
        ),
        (
            "export_context",
            "The whole `context` as a source stream (JSON Lines text) — one source file per source, create block first, aliases last; `taguru import` or POST /import restores it (per-source retract-then-apply, idempotent). The portable, version-independent backup of one `context`. The stream rides back as one text block: for very large `contexts` prefer GET /contexts/{id}/export over plain HTTP, or `taguru export` offline.",
            object_schema(json!({ "context_id": context }), &["context_id"]),
        ),
        (
            "export_group",
            "One `group` as its import-stream record (a single `group` JSON line — the `group`'s complete truth); importing it restores the `group` as a whole-record replace. A `context`-scoped key exports exactly the slice its grant can read.",
            object_schema(json!({ "group_id": group }), &["group_id"]),
        ),
        (
            "get_context",
            "One directory row by id — the cheap existence-and-stats check, without listing everything else.",
            object_schema(json!({ "context_id": context }), &["context_id"]),
        ),
        (
            "get_group",
            "One `group`'s name, description, member `contexts`, and child `groups`.",
            object_schema(json!({ "group_id": group }), &["group_id"]),
        ),
        (
            "compact",
            "Rebuild one `context`'s on-disk image without the dead weight the append-only format accumulates (retracted edges, unlinked attributions, arena slack); answers what was shed and the resulting footprint (admin role). Content is preserved — this is maintenance, not a knowledge change.",
            object_schema(json!({ "context_id": context }), &["context_id"]),
        ),
        (
            "import",
            "Apply (or, with dry_run: true, preview) an NDJSON import stream — the same format `taguru import`/POST /import accept: a create block, associations, aliases, and passage per source, retract-then-apply and idempotent (admin role). A dry run writes nothing; its `associations`/`aliases` counts are optimistic previews, every other field exact. `group` records in the stream are not applied through this tool (their outcome is likewise not previewed) — use POST /import directly for a stream that carries any. Bounded by the server's request body cap (TAGURU_MAX_BODY_BYTES, 8 MiB by default) — and smaller over the /mcp HTTP transport, where the stream is escaped into the JSON-RPC envelope that must itself fit that cap — with a hard 32 MiB tool ceiling above it; a larger stream needs POST /import or `taguru import` directly. This is the ONE all-or-nothing call across facts+aliases+passage for a source; a rejection identifies the failing source file/line/path and reports write integrity explicitly: `nothing_written` when no source landed yet, or a `durable_prefix` naming exactly how many earlier sources in this stream already did (never implying any part of the REJECTED source file itself was accepted — each source file is whole-or-none). Correct exactly the named path and resend the COMPLETE remaining stream (every source from the failure point on, unless already fixed and durable) — never delete the offending line, never resend only a subset.",
            object_schema(
                json!({
                    "stream": { "type": "string", "description": "NDJSON import stream (one source header/group/schema/fact/alias/passage line per row)" },
                    "dry_run": { "type": "boolean", "description": "preview without writing anything (default false)" }
                }),
                &["stream"],
            ),
        ),
        (
            "get_protocol",
            "The complete manual: ingest discipline and retrieval loop.",
            object_schema(json!({}), &[]),
        ),
    ];

    tools
        .into_iter()
        .map(|(name, description, schema)| {
            json!({ "name": name, "description": description, "inputSchema": schema })
        })
        .collect()
}
